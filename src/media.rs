//! Media postprocessing backend abstraction.
//!
//! yt-dlp-rs is built to be Rust-only eventually: merging/remuxing does
//! not have to shell out to an external `ffmpeg` binary forever. All
//! postprocessing operations the downloader needs go through the
//! [`MediaBackend`] trait, so a native Rust muxer/encoder (for example a
//! Rust port of FFmpeg under development) can implement the same trait
//! and be selected without touching extractor/downloader code.
//!
//! For v0.1 the only backend is [`FfmpegBackend`], which drives an
//! ffmpeg-compatible binary (`--ffmpeg-location`, `$YTDLPRS_FFMPEG`, or
//! `ffmpeg` on `PATH`). Pointing `--ffmpeg-location` at a compatible
//! Rust-built ffmpeg binary works today with no code changes.

use crate::ffmpeg::{self, Metadata};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[async_trait::async_trait]
pub trait MediaBackend: Send + Sync {
    fn name(&self) -> &'static str;
    /// Human hint for missing-tool errors.
    fn is_available(&self) -> bool;

    async fn merge(&self, video: &Path, audio: &Path, dest: &Path) -> Result<()>;
    async fn merge_many(&self, inputs: &[PathBuf], dest: &Path) -> Result<()>;
    async fn remux(&self, src: &Path, dest: &Path) -> Result<()>;
    async fn recode_video(&self, src: &Path, dest: &Path, target: &str) -> Result<()>;
    async fn concat_files(&self, inputs: &[PathBuf], dest: &Path) -> Result<()>;
    async fn extract_audio(
        &self,
        src: &Path,
        dest: &Path,
        audio_format: &str,
        quality: Option<&str>,
    ) -> Result<()>;
    async fn embed_thumbnail(&self, src: &Path, thumb: &Path, dest: &Path) -> Result<()>;
    async fn embed_metadata(
        &self,
        src: &Path,
        dest: &Path,
        meta: &Metadata,
        chapters_file: Option<&Path>,
    ) -> Result<()>;
    async fn embed_subtitles(
        &self,
        src: &Path,
        subs: &[(PathBuf, String)],
        dest: &Path,
    ) -> Result<()>;
    async fn trim_section(&self, src: &Path, dest: &Path, start: f64, end: f64) -> Result<()>;
    async fn remove_segments(&self, src: &Path, dest: &Path, segments: &[(f64, f64)])
        -> Result<()>;
    async fn convert_image(&self, src: &Path, dest: &Path) -> Result<()>;
    async fn convert_subs(&self, src: &Path, dest: &Path) -> Result<()>;
}

/// Default backend: an external ffmpeg-compatible binary.
#[derive(Debug, Clone, Default)]
pub struct FfmpegBackend {
    pub binary: Option<PathBuf>,
}

impl FfmpegBackend {
    pub fn new(binary: Option<PathBuf>) -> Self {
        Self { binary }
    }
    async fn bin(&self) -> Result<PathBuf> {
        ffmpeg::require_ffmpeg(self.binary.as_deref()).await
    }
}

#[async_trait::async_trait]
impl MediaBackend for FfmpegBackend {
    fn name(&self) -> &'static str {
        "ffmpeg (external binary)"
    }
    fn is_available(&self) -> bool {
        if let Some(p) = &self.binary {
            if p.is_file() {
                return true;
            }
        }
        ffmpeg::ffmpeg_path().is_some()
    }
    async fn merge(&self, video: &Path, audio: &Path, dest: &Path) -> Result<()> {
        ffmpeg::merge(&self.bin().await?, video, audio, dest).await
    }
    async fn merge_many(&self, inputs: &[PathBuf], dest: &Path) -> Result<()> {
        ffmpeg::merge_many(&self.bin().await?, inputs, dest).await
    }
    async fn remux(&self, src: &Path, dest: &Path) -> Result<()> {
        ffmpeg::remux(&self.bin().await?, src, dest).await
    }
    async fn recode_video(&self, src: &Path, dest: &Path, target: &str) -> Result<()> {
        ffmpeg::recode_video(&self.bin().await?, src, dest, target).await
    }
    async fn concat_files(&self, inputs: &[PathBuf], dest: &Path) -> Result<()> {
        ffmpeg::concat_files(&self.bin().await?, inputs, dest).await
    }
    async fn extract_audio(
        &self,
        src: &Path,
        dest: &Path,
        audio_format: &str,
        quality: Option<&str>,
    ) -> Result<()> {
        ffmpeg::extract_audio(&self.bin().await?, src, dest, audio_format, quality).await
    }
    async fn embed_thumbnail(&self, src: &Path, thumb: &Path, dest: &Path) -> Result<()> {
        ffmpeg::embed_thumbnail(&self.bin().await?, src, thumb, dest).await
    }
    async fn embed_metadata(
        &self,
        src: &Path,
        dest: &Path,
        meta: &Metadata,
        chapters_file: Option<&Path>,
    ) -> Result<()> {
        ffmpeg::embed_metadata(&self.bin().await?, src, dest, meta, chapters_file).await
    }
    async fn embed_subtitles(
        &self,
        src: &Path,
        subs: &[(PathBuf, String)],
        dest: &Path,
    ) -> Result<()> {
        ffmpeg::embed_subtitles(&self.bin().await?, src, subs, dest).await
    }
    async fn trim_section(&self, src: &Path, dest: &Path, start: f64, end: f64) -> Result<()> {
        ffmpeg::trim_section(&self.bin().await?, src, dest, start, end).await
    }
    async fn remove_segments(
        &self,
        src: &Path,
        dest: &Path,
        segments: &[(f64, f64)],
    ) -> Result<()> {
        ffmpeg::remove_segments(&self.bin().await?, src, dest, segments).await
    }
    async fn convert_image(&self, src: &Path, dest: &Path) -> Result<()> {
        run_simple(&self.bin().await?, src, dest).await
    }
    async fn convert_subs(&self, src: &Path, dest: &Path) -> Result<()> {
        run_simple(&self.bin().await?, src, dest).await
    }
}

async fn run_simple(bin: &Path, src: &Path, dest: &Path) -> Result<()> {
    let out = tokio::process::Command::new(bin)
        .arg("-hide_banner")
        .arg("-y")
        .arg("-i")
        .arg(src)
        .arg(dest)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await?;
    if out.status.success() {
        Ok(())
    } else {
        anyhow::bail!(
            "media conversion failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .trim()
                .lines()
                .last()
                .unwrap_or("unknown error")
        )
    }
}

/// Backend that always errors - useful for `--ffmpeg-location none`
/// style debugging and tests of the no-ffmpeg paths.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableBackend;
#[async_trait::async_trait]
impl MediaBackend for UnavailableBackend {
    fn name(&self) -> &'static str {
        "none (unavailable)"
    }
    fn is_available(&self) -> bool {
        false
    }
    async fn merge(&self, _video: &Path, _audio: &Path, _dest: &Path) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn merge_many(&self, _inputs: &[PathBuf], _dest: &Path) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn remux(&self, _src: &Path, _dest: &Path) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn recode_video(&self, _src: &Path, _dest: &Path, _target: &str) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn concat_files(&self, _inputs: &[PathBuf], _dest: &Path) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn extract_audio(
        &self,
        _src: &Path,
        _dest: &Path,
        _f: &str,
        _q: Option<&str>,
    ) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn embed_thumbnail(&self, _src: &Path, _thumb: &Path, _dest: &Path) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn embed_metadata(
        &self,
        _src: &Path,
        _dest: &Path,
        _m: &Metadata,
        _c: Option<&Path>,
    ) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn embed_subtitles(
        &self,
        _src: &Path,
        _subs: &[(PathBuf, String)],
        _dest: &Path,
    ) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn trim_section(&self, _src: &Path, _dest: &Path, _s: f64, _e: f64) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn remove_segments(&self, _src: &Path, _dest: &Path, _segs: &[(f64, f64)]) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn convert_image(&self, _src: &Path, _dest: &Path) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
    async fn convert_subs(&self, _src: &Path, _dest: &Path) -> Result<()> {
        anyhow::bail!("no media backend available")
    }
}

/// Select the backend: env `YTDLPRS_MEDIA_BACKEND` (`ffmpeg` default,
/// `none`), overridden by an explicit `--ffmpeg-location` binary path
/// (which selects the ffmpeg backend with that binary).
pub fn pick_backend(ffmpeg_location: Option<&str>) -> Arc<dyn MediaBackend> {
    if let Some(loc) = ffmpeg_location {
        if loc == "none" {
            return Arc::new(UnavailableBackend);
        }
        return Arc::new(FfmpegBackend::new(Some(PathBuf::from(loc))));
    }
    match std::env::var("YTDLPRS_MEDIA_BACKEND").as_deref() {
        Ok("none") => Arc::new(UnavailableBackend),
        Ok("ffmpeg") | Err(_) | Ok(_) => Arc::new(FfmpegBackend::new(None)),
    }
}
