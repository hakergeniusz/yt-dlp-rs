//! Internet Archive extractor via the public metadata API.
use super::base_info;
use crate::extractor::player::parse_rfc3339_approx;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

pub fn parse_id(raw: &str) -> Result<String> {
    let url = url::Url::parse(raw.trim())
        .with_context(|| format!("invalid Internet Archive URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host != "archive.org" && !host.ends_with(".archive.org") {
        bail!("unsupported Internet Archive URL: {raw}");
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    match segments.first().copied() {
        Some("details") | Some("embed") | Some("download") => segments
            .get(1)
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow::anyhow!("could not find archive identifier in {raw}")),
        _ => bail!("unsupported Internet Archive URL: {raw}"),
    }
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let id = parse_id(raw)?;
    let api = format!("https://archive.org/metadata/{id}");
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "yt-dlp-rs/0.5 (Internet Archive extractor)".to_string(),
    );
    let cookie = extractor.cookie_header_for_url(&api);
    let text = get_text_with_retries(
        &extractor.http,
        &api,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching Internet Archive metadata for {id}"))?;
    let metadata_root: Value =
        serde_json::from_str(&text).context("parsing Internet Archive metadata")?;
    build_info(&metadata_root, &id, raw)
}

pub fn build_info(root: &Value, fallback_id: &str, raw: &str) -> Result<Info> {
    let meta = root.get("metadata").cloned().unwrap_or(Value::Null);
    let id = meta
        .get("identifier")
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_id)
        .to_string();
    let mut info = base_info(&id, "archive.org", "ArchiveOrg");
    info.title = meta_str(&meta, "title");
    info.description = meta_str(&meta, "description").map(|s| strip_html(&s));
    info.uploader = meta_str(&meta, "creator").or_else(|| meta_str(&meta, "uploader"));
    info.channel = info.uploader.clone();
    if let Some(date) = meta_str(&meta, "date").or_else(|| meta_str(&meta, "publicdate")) {
        info.timestamp = parse_date_value(&date);
        if let Some(ts) = info.timestamp {
            let d = epoch_to_yyyymmdd(ts);
            info.upload_date = Some(d.clone());
            info.release_date = Some(d);
        }
    }
    if let Some(collections) = meta.get("collection").and_then(|v| v.as_array()) {
        info.categories = collections
            .iter()
            .filter_map(|c| c.as_str().map(|s| s.to_string()))
            .collect();
    }
    if let Some(tags) = meta.get("tags").and_then(|v| v.as_array()) {
        info.tags = tags
            .iter()
            .filter_map(|t| t.as_str().map(|s| s.to_string()))
            .collect();
    } else if let Some(subject) = meta_str(&meta, "subject") {
        info.tags = subject
            .split(';')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    let server = root.get("server").and_then(|v| v.as_str()).unwrap_or("");
    let dir = root.get("dir").and_then(|v| v.as_str()).unwrap_or("");
    let download_base = if !server.is_empty() && !dir.is_empty() {
        format!("https://{server}{dir}")
    } else {
        format!("https://archive.org/download/{id}")
    };
    info.webpage_url = Some(format!("https://archive.org/details/{id}"));
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    // Item image (usually {id}_...jpg in files or services endpoint cover).
    let files = root
        .get("files")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for f in &files {
        let name = f.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if name.ends_with("__ia_thumb.jpg")
            || name == format!("{id}_cover.jpg")
            || name == format!("{id}.jpg")
        {
            let url = format!("{download_base}/{}", encode_path(name));
            info.thumbnails.push(Thumbnail {
                url,
                ..Default::default()
            });
        }
    }
    let mut formats = Vec::new();
    let mut duration: Option<f64> = None;
    for f in &files {
        let name = f.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let ext = ext_of(name);
        let kind = classify(name, f.get("format").and_then(|v| v.as_str()).unwrap_or(""));
        if kind.is_none() {
            continue;
        }
        let kind = kind.unwrap();
        if duration.is_none() {
            duration = f
                .get("length")
                .and_then(|v| v.as_f64())
                .or_else(|| f.get("duration").and_then(|v| v.as_f64()));
        }
        let url = format!("{download_base}/{}", encode_path(name));
        let size: Option<u64> = f
            .get("size")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
            .or_else(|| f.get("size").and_then(|v| v.as_u64()));
        let width = f.get("width").and_then(|v| v.as_i64()).filter(|w| *w > 0);
        let height = f
            .get("height")
            .and_then(|v| v.as_i64())
            .filter(|h| *h > 0)
            // Fall back to NxNNNp naming, common in archive.org filenames.
            .or_else(|| {
                let re = regex::Regex::new(r"(\d{3,4})p").ok()?;
                re.captures(name)
                    .and_then(|c| c.get(1))
                    .and_then(|m| m.as_str().parse::<i64>().ok())
            });
        let format_id = f
            .get("id")
            .and_then(|v| v.as_i64())
            .map(|i| i.to_string())
            .unwrap_or_else(|| name.to_string());
        let mut fmt = Format::new(format_id, ext.clone());
        match kind {
            MediaKind::Video => {
                fmt.vcodec = codec_for_ext(&ext, true);
                fmt.acodec = "mp4a.40.2".to_string();
            }
            MediaKind::Audio => {
                fmt.vcodec = "none".to_string();
                fmt.acodec = codec_for_ext(&ext, false);
            }
            MediaKind::Image => {
                fmt.vcodec = "none".to_string();
                fmt.acodec = "none".to_string();
                fmt.format_note = Some("image".to_string());
            }
        }
        fmt.width = width;
        fmt.height = height;
        fmt.filesize = size;
        fmt.filesize_approx = size;
        fmt.resolution = match (width, height) {
            (Some(w), Some(h)) => Some(format!("{w}x{h}")),
            (_, Some(h)) => Some(format!("{h}p")),
            _ => None,
        };
        fmt.url = Some(url);
        fmt.format_note = fmt.format_note.or_else(|| {
            f.get("format")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
        formats.push(fmt);
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no downloadable media files in Internet Archive item {id}");
    }
    info.duration = duration;
    info.duration_string = duration.map(crate::model::format_duration_string);
    info.formats = formats;
    Ok(info)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum MediaKind {
    Video,
    Audio,
    Image,
}

fn classify(name: &str, format_field: &str) -> Option<MediaKind> {
    let ext = ext_of(name);
    let fmt = format_field.to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "m4v" | "mpg" | "mpeg" | "ogv" | "3gp"
    ) || fmt.contains("mpeg4")
        || fmt.contains("h.264")
        || fmt.contains("matroska")
        || fmt.contains("webm")
        || fmt.contains("quicktime")
        || fmt.contains("theora")
        || fmt.contains("vp8")
        || fmt.contains("vp9")
        || fmt.contains("av1")
        || fmt.contains("h.265")
        || fmt.contains("hevc")
    {
        return Some(MediaKind::Video);
    }
    if matches!(
        ext.as_str(),
        "mp3" | "ogg" | "oga" | "flac" | "m4a" | "wav" | "aac" | "opus"
    ) || fmt.contains("mpeg audio")
        || fmt.contains("ogg vorbis")
        || fmt.contains("flac")
    {
        return Some(MediaKind::Audio);
    }
    if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "gif" | "webp")
        && !name.contains("thumbnail")
        && !name.contains("thumb")
        && !name.ends_with("__ia_thumb.jpg")
    {
        return Some(MediaKind::Image);
    }
    None
}

fn codec_for_ext(ext: &str, video: bool) -> String {
    if video {
        return match ext {
            "webm" => "vp9".to_string(),
            "ogg" | "ogv" => "theora".to_string(),
            _ => "avc1.640028".to_string(),
        };
    }
    match ext {
        "ogg" | "oga" | "opus" => "opus".to_string(),
        "mp3" => "mp3".to_string(),
        "flac" => "flac".to_string(),
        _ => "mp4a.40.2".to_string(),
    }
}

fn ext_of(name: &str) -> String {
    match name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpeg" => "jpg".to_string(),
        e @ ("mp4" | "mkv" | "webm" | "avi" | "mov" | "m4v" | "mpg" | "mpeg" | "ogv" | "3gp"
        | "mp3" | "ogg" | "oga" | "flac" | "m4a" | "wav" | "aac" | "opus" | "jpg" | "png"
        | "gif" | "webp") => e.to_string(),
        other => other.to_string(),
    }
}

fn encode_path(name: &str) -> String {
    name.split('/')
        .map(|seg| {
            let mut out = String::with_capacity(seg.len());
            for &b in seg.as_bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn meta_str(meta: &Value, key: &str) -> Option<String> {
    match meta.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Array(a)) => a.first().and_then(|v| v.as_str()).map(|s| s.to_string()),
        _ => None,
    }
}

pub fn strip_html(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ => {
                if !in_tag {
                    out.push(c);
                }
            }
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

pub fn parse_date_value(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() >= 10 && s.as_bytes().get(4) == Some(&b'-') {
        return parse_rfc3339_approx(s);
    }
    // YYYY or YYYY-MM style dates.
    let parts: Vec<&str> = s.split('-').collect();
    let y: i64 = parts.first()?.parse().ok()?;
    let m: i64 = parts.get(1).and_then(|x| x.parse().ok()).unwrap_or(1);
    let d: i64 = parts.get(2).and_then(|x| x.parse().ok()).unwrap_or(1);
    let days = days_from_civil(y, m, d);
    Some(days * 86400)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn epoch_to_yyyymmdd(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}{m:02}{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_ids() {
        assert_eq!(
            parse_id("https://archive.org/details/commongood").unwrap(),
            "commongood"
        );
        assert_eq!(
            parse_id("https://archive.org/embed/BigBuckBunny").unwrap(),
            "BigBuckBunny"
        );
    }
    #[test]
    fn builds_from_fixture() {
        let root = serde_json::json!({
            "server": "ia.example.org", "dir": "/items/test1",
            "metadata": {"identifier": "test1", "title": "Test Item", "creator": "Someone", "date": "2020-01-02", "collection": ["movies"]},
            "files": [
                {"name": "test1.mp4", "format": "h.264", "size": "12345", "width": 640, "height": 360, "length": "62.5"},
                {"name": "test1_archive.torrent", "format": "Archive BitTorrent"},
                {"name": "test1_derived.m3u8", "format": "M3U"}
            ]
        });
        let info = build_info(&root, "test1", "https://archive.org/details/test1").unwrap();
        assert_eq!(info.title.as_deref(), Some("Test Item"));
        assert_eq!(info.formats.len(), 1);
        assert_eq!(
            info.formats[0].url.as_deref(),
            Some("https://ia.example.org/items/test1/test1.mp4")
        );
        assert_eq!(info.upload_date.as_deref(), Some("20200102"));
    }
}
