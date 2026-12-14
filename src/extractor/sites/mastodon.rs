//! Mastodon extractor via the public per-instance API (no auth for public posts).
use super::base_info;
use crate::extractor::player::{parse_i64_str, parse_rfc3339_approx};
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

pub fn parse_status(raw: &str) -> Result<(String, String)> {
    // Returns (instance_host, status_id).
    let url =
        url::Url::parse(raw.trim()).with_context(|| format!("invalid Mastodon URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_string();
    if host.is_empty() {
        bail!("Mastodon URL has no instance host: {raw}");
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    // /@{user}/{id} and /users/{user}/statuses/{id}
    if segments.len() == 2
        && segments[0].starts_with('@')
        && segments[1].chars().all(|c| c.is_ascii_digit())
        && !segments[1].is_empty()
    {
        return Ok((host, segments[1].to_string()));
    }
    if segments.len() == 4
        && segments[0] == "users"
        && segments[2] == "statuses"
        && segments[3].chars().all(|c| c.is_ascii_digit())
    {
        return Ok((host, segments[3].to_string()));
    }
    bail!("could not find a Mastodon status ID in {raw}")
}

pub fn looks_like_mastodon(raw: &str) -> bool {
    parse_status(raw).is_ok()
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let (instance, status_id) = parse_status(raw)?;
    let api = format!("https://{instance}/api/v1/statuses/{status_id}");
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "yt-dlp-rs/0.2 (Mastodon extractor)".to_string(),
    );
    headers.insert("Accept".to_string(), "application/json".to_string());
    let cookie = extractor.cookie_header_for_url(&api);
    let text = get_text_with_retries(
        &extractor.http,
        &api,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching Mastodon status {status_id} from {instance}"))?;
    let status: Value = serde_json::from_str(&text).context("parsing Mastodon status JSON")?;
    build_info(&status, raw)
}

pub fn build_info(status: &Value, raw: &str) -> Result<Info> {
    // Boosts wrap the original status; unwrap one level.
    let effective = status
        .get("reblog")
        .filter(|r| !r.is_null())
        .unwrap_or(status);
    let media = effective
        .get("media_attachments")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if media.is_empty() {
        bail!("Mastodon status has no media attachments");
    }
    if media.len() > 1 {
        let mut playlist = Info::default();
        playlist.typ = Some("playlist".to_string());
        playlist.id = effective
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        playlist.title = caption_text(effective).map(|s| shorten(&s, 80));
        playlist.playlist_title = playlist.title.clone();
        playlist.playlist_id = Some(playlist.id.clone());
        playlist.extractor = Some("mastodon".to_string());
        playlist.extractor_key = Some("Mastodon".to_string());
        playlist.webpage_url = Some(raw.to_string());
        playlist.original_url = Some(raw.to_string());
        playlist.playlist_count = Some(media.len() as i64);
        for (i, attachment) in media.iter().enumerate() {
            let mut entry = attachment_info(effective, attachment, raw)?;
            entry.playlist = playlist.title.clone();
            entry.playlist_id = Some(playlist.id.clone());
            entry.playlist_title = playlist.title.clone();
            entry.playlist_index = Some((i + 1) as i64);
            entry.playlist_count = Some(media.len() as i64);
            entry.id = format!("{}-{}", playlist.id, i);
            playlist.entries.push(entry);
        }
        return Ok(playlist);
    }
    attachment_info(effective, &media[0], raw)
}

fn attachment_info(status: &Value, attachment: &Value, raw: &str) -> Result<Info> {
    let status_id = status
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut info = base_info(&status_id, "mastodon", "Mastodon");
    info.description = caption_text(status);
    info.title = info.description.as_ref().map(|s| shorten(s, 120));
    let account = status.get("account");
    info.uploader = account
        .and_then(|a| a.get("display_name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            account
                .and_then(|a| a.get("username"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
    info.uploader_id = account
        .and_then(|a| a.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel = account
        .and_then(|a| a.get("acct"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| info.uploader.clone());
    info.channel_id = info.uploader_id.clone();
    if let Some(u) = account.and_then(|a| a.get("url")).and_then(|v| v.as_str()) {
        info.uploader_url = Some(u.to_string());
        info.channel_url = Some(u.to_string());
    }
    info.like_count = parse_i64_str(status.get("favourites_count"));
    info.comment_count = parse_i64_str(status.get("replies_count"));
    info.view_count = parse_i64_str(status.get("reblogs_count"));
    if let Some(created) = status.get("created_at").and_then(|v| v.as_str()) {
        info.timestamp = parse_rfc3339_approx(created);
        if let Some(ts) = info.timestamp {
            let d = epoch_to_yyyymmdd(ts);
            info.upload_date = Some(d.clone());
            info.release_date = Some(d);
        }
    }
    info.webpage_url = status
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| Some(raw.to_string()));
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(preview) = attachment.get("preview_url").and_then(|v| v.as_str()) {
        info.thumbnails.push(Thumbnail {
            url: preview.to_string(),
            ..Default::default()
        });
    }
    let url = attachment
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if url.is_empty() {
        bail!("Mastodon attachment has no URL");
    }
    let meta = attachment.get("meta").and_then(|m| m.get("original"));
    let width = meta.and_then(|m| m.get("width")).and_then(|v| v.as_i64());
    let height = meta.and_then(|m| m.get("height")).and_then(|v| v.as_i64());
    if let Some(d) = meta
        .and_then(|m| m.get("duration"))
        .and_then(|v| v.as_f64())
    {
        info.duration = Some(d);
        info.duration_string = Some(crate::model::format_duration_string(d));
    }
    let fps = meta
        .and_then(|m| m.get("frame_rate"))
        .and_then(|v| v.as_str())
        .and_then(parse_frame_rate);
    let atype = attachment
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mut fmt = Format::new("media", ext_from_url(&url, atype));
    fmt.url = Some(url.clone());
    fmt.width = width;
    fmt.height = height;
    fmt.fps = fps;
    match atype {
        "video" | "gifv" => {
            fmt.vcodec = "avc1.640028".to_string();
            fmt.acodec = "mp4a.40.2".to_string();
            fmt.tbr = meta
                .and_then(|m| m.get("bitrate"))
                .and_then(|v| v.as_f64())
                .map(|b| b / 1000.0);
        }
        "audio" => {
            fmt.vcodec = "none".to_string();
            fmt.acodec = "mp4a.40.2".to_string();
            fmt.abr = meta
                .and_then(|m| m.get("bitrate"))
                .and_then(|v| v.as_f64())
                .map(|b| b / 1000.0);
            fmt.tbr = fmt.abr;
        }
        _ => {
            fmt.vcodec = "none".to_string();
            fmt.acodec = "none".to_string();
            fmt.format_note = Some("image".to_string());
        }
    }
    if let Some(desc) = attachment.get("description").and_then(|v| v.as_str()) {
        if !desc.is_empty() {
            fmt.format_note = Some(desc.to_string());
        }
    }
    info.formats = vec![fmt];
    Ok(info)
}

fn parse_frame_rate(s: &str) -> Option<f64> {
    if let Some((a, b)) = s.split_once('/') {
        let n: f64 = a.trim().parse().ok()?;
        let d: f64 = b.trim().parse().ok()?;
        if d != 0.0 {
            return Some(n / d);
        }
    }
    s.trim().parse().ok()
}

fn caption_text(status: &Value) -> Option<String> {
    let content = status.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let spoiler = status
        .get("spoiler_text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let text = strip_html(content);
    let combined = if spoiler.is_empty() {
        text
    } else if text.is_empty() {
        spoiler.to_string()
    } else {
        format!("{spoiler}\n\n{text}")
    };
    if combined.trim().is_empty() {
        None
    } else {
        Some(combined)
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
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

fn ext_from_url(url: &str, atype: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "webm" | "mov" | "m4a" | "mp3" | "ogg" | "jpg" | "jpeg" | "png" | "webp"
        | "gif" => {
            if ext == "jpeg" {
                "jpg".to_string()
            } else {
                ext
            }
        }
        _ => match atype {
            "audio" => "m4a".to_string(),
            "video" | "gifv" => "mp4".to_string(),
            _ => "jpg".to_string(),
        },
    }
}

fn shorten(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        let mut o: String = chars[..max.saturating_sub(1)].iter().collect();
        o.push('…');
        o
    }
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
    fn parses_status_urls() {
        assert_eq!(
            parse_status("https://mastodon.social/@Gargron/12345").unwrap(),
            ("mastodon.social".to_string(), "12345".to_string())
        );
        assert_eq!(
            parse_status("https://fosstodon.org/users/test/statuses/999").unwrap(),
            ("fosstodon.org".to_string(), "999".to_string())
        );
        assert!(parse_status("https://example.com/@channel/videos").is_err());
    }
    #[test]
    fn builds_video_info() {
        let status = serde_json::json!({
            "id": "117785316543499753", "content": "<p>hello <a>link</a></p>", "created_at": "2026-01-01T12:00:00.000Z",
            "favourites_count": 3,
            "account": {"id": "1", "username": "a", "acct": "a@x", "display_name": "A", "url": "https://mastodon.social/@a"},
            "media_attachments": [{"type": "video", "url": "https://files.example/v.mp4", "preview_url": "https://files.example/p.png", "meta": {"original": {"width": 720, "height": 536, "frame_rate": "30/1", "duration": 33.5, "bitrate": 1052117}}}]
        });
        let info = build_info(&status, "https://mastodon.social/@a/117785316543499753").unwrap();
        assert_eq!(info.formats[0].height, Some(536));
        assert_eq!(info.formats[0].fps, Some(30.0));
        assert_eq!(info.duration, Some(33.5));
        assert_eq!(info.description.as_deref(), Some("hello link"));
    }
}
