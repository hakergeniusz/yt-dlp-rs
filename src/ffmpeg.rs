//! ffmpeg/ffprobe glue: merging separate audio+video, audio extraction,
//! thumbnail/metadata/subtitle embedding, section trimming, SponsorBlock
//! chapter marking/removal. Everything degrades to a clear error when
//! ffmpeg is missing (matching upstream's behaviour of warning and
//! keeping the unmerged files when possible - callers decide).

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

pub fn which(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(binary);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn ffmpeg_path() -> Option<PathBuf> {
    std::env::var_os("YTDLPRS_FFMPEG")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| which("ffmpeg"))
}

pub fn ffprobe_path() -> Option<PathBuf> {
    which("ffprobe")
}

pub async fn require_ffmpeg(custom: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = custom {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        anyhow::bail!("ffmpeg binary not found at {}", p.display());
    }
    ffmpeg_path().ok_or_else(|| anyhow::anyhow!("ffmpeg not found in PATH (required for merging/postprocessing; install ffmpeg, set --ffmpeg-location, or download formats separately)"))
}

async fn run(cmd: &mut Command, what: &str) -> Result<String> {
    let out = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .with_context(|| format!("running ffmpeg for {what}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        bail!(
            "ffmpeg failed during {what}: {}",
            String::from_utf8_lossy(&out.stderr)
                .trim()
                .lines()
                .last()
                .unwrap_or("unknown error")
        );
    }
}

fn base_cmd(ffmpeg: &Path) -> Command {
    let mut c = Command::new(ffmpeg);
    c.arg("-hide_banner").arg("-y");
    c
}

/// Merge video-only + audio-only files with stream copy into `dest`.
pub async fn merge(bin: &Path, video: &Path, audio: &Path, dest: &Path) -> Result<()> {
    let mut cmd = base_cmd(bin);
    cmd.arg("-i").arg(video).arg("-i").arg(audio);
    // map all streams from both, video from first, audio from second
    cmd.arg("-map")
        .arg("0:v:0")
        .arg("-map")
        .arg("1:a:0")
        .arg("-c")
        .arg("copy")
        .arg(dest);
    run(&mut cmd, "merging video+audio").await?;
    Ok(())
}

/// Extract/convert audio. `audio_format`: mp3/m4a/opus/wav/flac/vorbis/aac/best.
pub async fn extract_audio(
    bin: &Path,
    src: &Path,
    dest: &Path,
    audio_format: &str,
    quality: Option<&str>,
) -> Result<()> {
    let mut cmd = base_cmd(bin);
    cmd.arg("-i").arg(src).arg("-vn");
    match audio_format {
        "mp3" => {
            cmd.arg("-c:a").arg("libmp3lame");
            match quality {
                Some(q) if !q.is_empty() => {
                    cmd.arg("-b:a").arg(q);
                }
                _ => {
                    cmd.arg("-q:a").arg("2");
                }
            }
        }
        "m4a" | "aac" => {
            cmd.arg("-c:a").arg("aac");
            if let Some(q) = quality {
                if !q.is_empty() && q != "0" && q.parse::<u32>().map(|v| v > 5).unwrap_or(false) {
                    cmd.arg("-b:a").arg(q);
                }
            }
        }
        "opus" => {
            cmd.arg("-c:a").arg("libopus");
            if let Some(q) = quality {
                if !q.is_empty() {
                    cmd.arg("-b:a").arg(q);
                }
            }
        }
        "vorbis" => {
            cmd.arg("-c:a").arg("libvorbis");
            if let Some(q) = quality {
                if !q.is_empty() {
                    cmd.arg("-b:a").arg(q);
                }
            }
        }
        "flac" => {
            cmd.arg("-c:a").arg("flac");
        }
        "wav" => {
            cmd.arg("-c:a").arg("pcm_s16le");
        }
        "best" => {
            cmd.arg("-c:a").arg("copy");
        }
        other => bail!("unsupported audio format: {other}"),
    }
    cmd.arg(dest);
    run(&mut cmd, "extracting audio").await?;
    Ok(())
}

pub fn audio_ext_for_format(fmt: &str, src_ext: &str) -> String {
    match fmt {
        "best" => src_ext.to_string(),
        "m4a" => "m4a".to_string(),
        "vorbis" => "ogg".to_string(),
        other => other.to_string(),
    }
}

/// Embed a thumbnail as cover art (video) - ffmpeg attached_pic.
pub async fn embed_thumbnail(bin: &Path, src: &Path, thumb: &Path, dest: &Path) -> Result<()> {
    let mut cmd = base_cmd(bin);
    cmd.arg("-i")
        .arg(src)
        .arg("-i")
        .arg(thumb)
        .arg("-map")
        .arg("0")
        .arg("-map")
        .arg("1")
        .arg("-c")
        .arg("copy")
        .arg("-disposition:v:1")
        .arg("attached_pic")
        .arg(dest);
    run(&mut cmd, "embedding thumbnail").await?;
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct Metadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub date: Option<String>,
    pub description: Option<String>,
    pub comment: Option<String>,
}

/// Embed basic metadata (and optionally chapters from an ffmetadata file).
pub async fn embed_metadata(
    bin: &Path,
    src: &Path,
    dest: &Path,
    meta: &Metadata,
    chapters_file: Option<&Path>,
) -> Result<()> {
    let mut cmd = base_cmd(bin);
    cmd.arg("-i").arg(src);
    if let Some(ch) = chapters_file {
        cmd.arg("-i").arg(ch);
    }
    cmd.arg("-map").arg("0").arg("-c").arg("copy");
    if chapters_file.is_some() {
        cmd.arg("-map_chapters").arg("1");
    }
    let mut add = |k: &str, v: &Option<String>| {
        if let Some(v) = v {
            if !v.is_empty() {
                cmd.arg("-metadata").arg(format!("{k}={v}"));
            }
        }
    };
    add("title", &meta.title);
    add("artist", &meta.artist);
    add("album", &meta.album);
    add("date", &meta.date);
    add("description", &meta.description);
    add("comment", &meta.comment);
    cmd.arg(dest);
    run(&mut cmd, "embedding metadata").await?;
    Ok(())
}

/// Embed subtitle files (already downloaded to disk paths with languages).
pub async fn embed_subtitles(
    bin: &Path,
    src: &Path,
    subs: &[(PathBuf, String)],
    dest: &Path,
) -> Result<()> {
    let mut cmd = base_cmd(bin);
    cmd.arg("-i").arg(src);
    for (path, _lang) in subs {
        cmd.arg("-i").arg(path);
    }
    cmd.arg("-map").arg("0").arg("-c").arg("copy");
    // subtitle codec depends on container; mov_text for mp4/mov, srt else.
    let ext = dest
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let scodec = if matches!(ext.as_str(), "mp4" | "mov" | "m4a") {
        "mov_text"
    } else {
        "srt"
    };
    cmd.arg("-c:s").arg(scodec);
    for (i, (_path, lang)) in subs.iter().enumerate() {
        cmd.arg(format!("-metadata:s:s:{}:language={}", i, lang));
    }
    cmd.arg(dest);
    run(&mut cmd, "embedding subtitles").await?;
    Ok(())
}

/// Trim `src` to [start,end] seconds (stream copy; keyframe-accurate).
pub async fn trim_section(bin: &Path, src: &Path, dest: &Path, start: f64, end: f64) -> Result<()> {
    let mut cmd = base_cmd(bin);
    cmd.arg("-ss")
        .arg(format!("{start:.3}"))
        .arg("-to")
        .arg(format!("{end:.3}"))
        .arg("-i")
        .arg(src)
        .arg("-c")
        .arg("copy")
        .arg(dest);
    run(&mut cmd, "trimming section").await?;
    Ok(())
}

/// Write an ffmetadata chapters file for SponsorBlock mark.
pub fn write_chapters_file(path: &Path, chapters: &[(f64, f64, String)]) -> Result<()> {
    let mut s = String::from(";FFMETADATA1\n");
    for (start, end, title) in chapters {
        s.push_str(&format!(
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle={}\n",
            (start * 1000.0) as i64,
            (end * 1000.0) as i64,
            title.replace('\n', " ").replace('=', "\\=")
        ));
    }
    std::fs::write(path, s).with_context(|| format!("writing chapters {}", path.display()))?;
    Ok(())
}

/// Remove segments (SponsorBlock remove) via trim/concat filtergraph.
/// Re-encodes; requires libx264/aac encoders in ffmpeg.
pub async fn remove_segments(
    bin: &Path,
    src: &Path,
    dest: &Path,
    segments: &[(f64, f64)],
) -> Result<()> {
    if segments.is_empty() {
        tokio::fs::copy(src, dest).await?;
        return Ok(());
    }
    // Build keep-intervals from segments (assumed sorted).
    let mut keep: Vec<(f64, f64)> = Vec::new();
    let mut cursor = 0.0f64;
    for (s, e) in segments {
        if *s > cursor {
            keep.push((cursor, *s));
        }
        cursor = cursor.max(*e);
    }
    keep.push((cursor, f64::INFINITY));
    let mut filter = String::new();
    for (i, (s, e)) in keep.iter().enumerate() {
        if e.is_finite() {
            filter.push_str(&format!(
                "[0:v]trim=start={s}:end={e},setpts=PTS-STARTPTS[v{i}];"
            ));
            filter.push_str(&format!(
                "[0:a]atrim=start={s}:end={e},asetpts=PTS-STARTPTS[a{i}];"
            ));
        } else {
            filter.push_str(&format!("[0:v]trim=start={s},setpts=PTS-STARTPTS[v{i}];"));
            filter.push_str(&format!("[0:a]atrim=start={s},asetpts=PTS-STARTPTS[a{i}];"));
        }
    }
    let n = keep.len();
    for i in 0..n {
        filter.push_str(&format!("[v{i}][a{i}]"));
    }
    filter.push_str(&format!("concat=n={n}:v=1:a=1[vout][aout]"));
    let mut cmd = base_cmd(bin);
    cmd.arg("-i")
        .arg(src)
        .arg("-filter_complex")
        .arg(&filter)
        .arg("-map")
        .arg("[vout]")
        .arg("-map")
        .arg("[aout]")
        .arg("-c:v")
        .arg("libx264")
        .arg("-c:a")
        .arg("aac")
        .arg(dest);
    run(&mut cmd, "removing SponsorBlock segments").await?;
    Ok(())
}

/// Merge 3+ files (video + multiple audios) by mapping each input.
pub async fn merge_many(bin: &Path, inputs: &[PathBuf], dest: &Path) -> Result<()> {
    let mut cmd = base_cmd(bin);
    for inp in inputs {
        cmd.arg("-i").arg(inp);
    }
    for (i, inp) in inputs.iter().enumerate() {
        let _ = inp;
        if i == 0 {
            cmd.arg("-map").arg("0:v:0");
        } else {
            cmd.arg("-map").arg(format!("{i}:a:0"));
        }
    }
    cmd.arg("-c").arg("copy").arg(dest);
    run(&mut cmd, "merging formats").await?;
    Ok(())
}

/// Remux (stream copy) into dest's container (chosen by dest extension).
pub async fn remux(bin: &Path, src: &Path, dest: &Path) -> Result<()> {
    let mut cmd = base_cmd(bin);
    cmd.arg("-i").arg(src).arg("-c").arg("copy").arg(dest);
    run(&mut cmd, "remuxing video").await?;
    Ok(())
}

/// Re-encode into dest's container family.
pub async fn recode_video(bin: &Path, src: &Path, dest: &Path, target: &str) -> Result<()> {
    let mut cmd = base_cmd(bin);
    cmd.arg("-i").arg(src);
    match target {
        "mp4" | "mov" | "m4a" | "mka" | "mkv" => {
            cmd.arg("-c:v").arg("libx264").arg("-c:a").arg("aac");
        }
        "webm" => {
            cmd.arg("-c:v")
                .arg("libvpx-vp9")
                .arg("-b:v")
                .arg("0")
                .arg("-c:a")
                .arg("libopus");
        }
        "gif" => {
            cmd.arg("-vf").arg("fps=15,scale=-1:-1:flags=lanczos");
        }
        _ => {
            cmd.arg("-c:v").arg("libx264").arg("-c:a").arg("aac");
        }
    }
    cmd.arg(dest);
    run(&mut cmd, "re-encoding video").await?;
    Ok(())
}

/// Concatenate files with the concat demuxer (stream copy).
pub async fn concat_files(bin: &Path, inputs: &[PathBuf], dest: &Path) -> Result<()> {
    let list_path = dest.with_extension("concat.txt");
    let mut list = String::new();
    for inp in inputs {
        let abs = if inp.is_absolute() {
            inp.to_string_lossy().into_owned()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(inp)
                .to_string_lossy()
                .into_owned()
        };
        list.push_str(&format!("file '{}'\n", abs.replace('\'', "'\\''")));
    }
    tokio::fs::write(&list_path, list).await?;
    let mut cmd = base_cmd(bin);
    cmd.arg("-f")
        .arg("concat")
        .arg("-safe")
        .arg("0")
        .arg("-i")
        .arg(&list_path)
        .arg("-c")
        .arg("copy")
        .arg(dest);
    let res = run(&mut cmd, "concatenating sections").await;
    let _ = tokio::fs::remove_file(&list_path).await;
    res?;
    Ok(())
}

pub async fn probe_duration(path: &Path) -> Result<f64> {
    let Some(ffprobe) = ffprobe_path() else {
        bail!("ffprobe not found");
    };
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    s.parse::<f64>()
        .with_context(|| format!("parsing ffprobe duration {s:?}"))
}

/// Decide merged container extension (upstream's compat logic).
pub fn merge_output_ext(parts_exts: &[String], preferred: Option<&str>) -> String {
    if let Some(p) = preferred {
        if !p.is_empty() && p != "none" {
            return p.to_string();
        }
    }
    let exts: Vec<&str> = parts_exts.iter().map(|s| s.as_str()).collect();
    let has = |e: &str| exts.contains(&e);
    if exts.len() >= 2 {
        if has("mp4") && exts.iter().all(|e| matches!(*e, "mp4" | "m4a")) {
            return "mp4".to_string();
        }
        if has("webm") && exts.iter().all(|e| *e == "webm") {
            return "webm".to_string();
        }
        if has("mov") && exts.iter().all(|e| matches!(*e, "mov" | "mp4" | "m4a")) {
            return "mov".to_string();
        }
    }
    exts.first()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "mkv".to_string())
}

/// Choose a container that actually holds the selected codecs. WebM
/// accepts VP8/VP9/AV1 + Vorbis/Opus only; AAC audio (m4a) forces MKV,
/// which is what upstream does for the common `251+140` / `313+140` case.
pub fn merge_ext_for(sel: &crate::model::SelectedFormat, preferred: Option<&str>) -> String {
    if let Some(p) = preferred {
        if !p.is_empty() && p != "none" {
            return p.to_string();
        }
    }
    let fs = sel.formats();
    let has_webm = fs.iter().any(|f| f.ext == "webm");
    let incompatible_audio = fs.iter().any(|f| {
        f.has_audio()
            && !f.has_video()
            && (f.acodec.starts_with("mp4a") || f.acodec.starts_with("aac"))
    });
    if has_webm && incompatible_audio {
        return "mkv".to_string();
    }
    let has_mp4 = fs.iter().any(|f| f.ext == "mp4" || f.ext == "m4a");
    if has_mp4 && has_webm {
        // MP4 cannot hold Opus/Vorbis audio. WebM can hold AV1/VP9 + Opus,
        // which is the common `399+251` mix; everything else goes to MKV.
        let webm_safe = fs.iter().all(|f| {
            (!f.has_video()
                || f.vcodec.starts_with("av01")
                || f.vcodec.starts_with("vp9")
                || f.vcodec.starts_with("vp8"))
                && (!f.has_audio()
                    || f.acodec.starts_with("opus")
                    || f.acodec.starts_with("vorbis"))
        });
        return if webm_safe { "webm" } else { "mkv" }.to_string();
    }
    merge_output_ext(&sel.exts(), preferred)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Format, SelectedFormat};

    #[test]
    fn mixed_mp4_video_and_opus_webm_audio_use_webm() {
        let mut video = Format::new("399", "mp4");
        video.vcodec = "av01.0.09M.08".into();
        video.acodec = "none".into();
        let mut audio = Format::new("251", "webm");
        audio.vcodec = "none".into();
        audio.acodec = "opus".into();
        let sel = SelectedFormat::Merged(vec![video, audio]);
        assert_eq!(merge_ext_for(&sel, None), "webm");
    }

    #[test]
    fn vp9_webm_and_aac_m4a_use_mkv() {
        let mut video = Format::new("303", "webm");
        video.vcodec = "vp9".into();
        video.acodec = "none".into();
        let mut audio = Format::new("140", "m4a");
        audio.vcodec = "none".into();
        audio.acodec = "mp4a.40.2".into();
        let sel = SelectedFormat::Merged(vec![video, audio]);
        assert_eq!(merge_ext_for(&sel, None), "mkv");
    }
}
