//! Instagram extractor using the public post page's Relay JSON.
//!
//! The post page embeds `xig_polaris_media` product data inside
//! `<script type="application/json">` blocks. No login is needed for
//! public posts/reels; private or age-restricted content requires the
//! user's cookies via `--cookies`.

use super::{base_info, require_id};
use crate::extractor::player::parse_i64_str;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;

const GOOGLEBOT: &str = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";

pub fn parse_shortcode(raw: &str) -> Result<String> {
    let url =
        url::Url::parse(raw.trim()).with_context(|| format!("invalid Instagram URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if !(host == "instagram.com" || host.ends_with(".instagram.com") || host == "instagr.am") {
        bail!("unsupported Instagram URL: {raw}");
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    for (i, seg) in segments.iter().enumerate() {
        if matches!(*seg, "p" | "reel" | "reels" | "tv") {
            return require_id(segments.get(i + 1).map(|s| s.to_string()), "shortcode");
        }
    }
    bail!("could not find post/reel shortcode in {raw}")
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let shortcode = parse_shortcode(raw)?;
    // /p/<code>/ serves posts, reels and IGTV alike.
    let url = format!("https://www.instagram.com/p/{shortcode}/");
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".to_string(), GOOGLEBOT.to_string());
    headers.insert("Accept-Language".to_string(), "en".to_string());
    let cookie = extractor.cookie_header_for_url(&url);
    let html = get_text_with_retries(
        &extractor.http,
        &url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching Instagram post page for {shortcode}"))?;
    let product = parse_polaris_product(&html)
        .with_context(|| format!("parsing Instagram post page for {shortcode}"))?;
    build_info(&product, &shortcode, raw)
}

/// Find `xig_polaris_media.if_not_gated_logged_out` in the page's JSON
/// script blocks (the Relay prefetch cache).
pub fn parse_polaris_product(html: &str) -> Result<Value> {
    let re = Regex::new(r#"(?s)<script[^>]*type="application/json"[^>]*>(.*?)</script>"#)?;
    for cap in re.captures_iter(html) {
        let Ok(value) = serde_json::from_str::<Value>(&cap[1]) else {
            continue;
        };
        if let Some(product) = find_polaris_product(&value) {
            return Ok(product);
        }
    }
    bail!("no xig_polaris_media JSON in post page")
}

fn find_polaris_product(value: &Value) -> Option<Value> {
    match value {
        Value::Object(map) => {
            if let Some(media) = map.get("xig_polaris_media").and_then(|m| m.as_object()) {
                if let Some(product) = media
                    .get("if_not_gated_logged_out")
                    .filter(|p| !p.is_null())
                {
                    return Some(product.clone());
                }
            }
            map.values().find_map(find_polaris_product)
        }
        Value::Array(list) => list.iter().find_map(find_polaris_product),
        _ => None,
    }
}

fn build_info(product: &Value, shortcode: &str, raw_url: &str) -> Result<Info> {
    // Carousels become a playlist of full entries.
    if let Some(children) = product
        .get("carousel_media")
        .and_then(|v| v.as_array())
        .filter(|a| a.len() > 1)
    {
        let mut playlist = Info::default();
        playlist.typ = Some("playlist".to_string());
        playlist.id = shortcode.to_string();
        playlist.title = caption_text(product).map(|s| shorten(&s, 80));
        playlist.playlist_title = playlist.title.clone();
        playlist.playlist_id = Some(shortcode.to_string());
        playlist.extractor = Some("instagram".to_string());
        playlist.extractor_key = Some("Instagram".to_string());
        playlist.webpage_url = Some(raw_url.to_string());
        playlist.original_url = Some(raw_url.to_string());
        playlist.playlist_count = Some(children.len() as i64);
        for (i, child) in children.iter().enumerate() {
            let mut merged = child.clone();
            if merged.get("user").is_none() {
                merged["user"] = product.get("user").cloned().unwrap_or(Value::Null);
            }
            if merged.get("caption").is_none() {
                merged["caption"] = product.get("caption").cloned().unwrap_or(Value::Null);
            }
            let mut entry = node_to_info(&merged, shortcode, raw_url)?;
            entry.playlist = playlist.title.clone();
            entry.playlist_id = Some(shortcode.to_string());
            entry.playlist_title = playlist.title.clone();
            entry.playlist_index = Some((i + 1) as i64);
            entry.playlist_count = Some(children.len() as i64);
            playlist.entries.push(entry);
        }
        return Ok(playlist);
    }
    node_to_info(product, shortcode, raw_url)
}

fn node_to_info(node: &Value, shortcode: &str, raw_url: &str) -> Result<Info> {
    let id = node
        .get("pk")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_else(|| shortcode.to_string());
    let mut info = base_info(id, "instagram", "Instagram");
    info.title = caption_text(node).map(|s| shorten(&s, 120));
    info.description = caption_text(node);
    info.webpage_url = Some(raw_url.to_string());
    info.original_url = Some(raw_url.to_string());
    let user = node.get("user");
    let username = user
        .and_then(|u| u.get("username"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.uploader = user
        .and_then(|u| u.get("full_name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| username.clone());
    info.channel = username;
    info.uploader_id = user.and_then(|u| u.get("pk")).map(|v| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    info.channel_id = info.uploader_id.clone();
    info.like_count = parse_i64_str(node.get("like_count"));
    info.comment_count = parse_i64_str(node.get("comment_count"));
    info.view_count = parse_i64_str(node.get("view_count"));
    info.timestamp = parse_i64_str(node.get("taken_at"));
    if let Some(ts) = info.timestamp {
        info.upload_date = Some(epoch_to_yyyymmdd(ts));
        info.release_date = info.upload_date.clone();
    }
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());

    let width = node.get("original_width").and_then(|v| v.as_i64());
    let height = node.get("original_height").and_then(|v| v.as_i64());

    let mut formats = Vec::new();
    if let Some(versions) = node.get("video_versions").and_then(|v| v.as_array()) {
        let has_audio = node
            .get("has_audio")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let video_codec = node
            .get("video_codec")
            .and_then(|v| v.as_str())
            .unwrap_or("avc1");
        for (i, version) in versions.iter().enumerate() {
            let Some(url) = version.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            let variant = version
                .get("type")
                .map(|t| match t {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_else(|| (i + 1).to_string());
            let mut fmt = Format::new(format!("mp4-{variant}"), "mp4");
            fmt.vcodec = video_codec.to_string();
            fmt.acodec = if has_audio {
                "mp4a.40.2".to_string()
            } else {
                "none".to_string()
            };
            fmt.width = version.get("width").and_then(|v| v.as_i64()).or(width);
            fmt.height = version.get("height").and_then(|v| v.as_i64()).or(height);
            fmt.url = Some(url.to_string());
            fmt.http_headers.insert(
                "Referer".to_string(),
                "https://www.instagram.com/".to_string(),
            );
            formats.push(fmt);
        }
        if let Some(duration) = node.get("video_duration").and_then(|v| v.as_f64()) {
            info.duration = Some(duration);
            info.duration_string = Some(crate::model::format_duration_string(duration));
        }
        // The mp4 renditions are usually video-only; the inline DASH
        // manifest carries the audio (and combined) representations.
        if let Some(dash) = node.get("video_dash_manifest").and_then(|v| v.as_str()) {
            let mut dash_formats = crate::extractor::dash::parse_mpd_formats(dash, raw_url, 45);
            for fmt in &mut dash_formats {
                fmt.http_headers.insert(
                    "Referer".to_string(),
                    "https://www.instagram.com/".to_string(),
                );
            }
            formats.extend(dash_formats);
        }
    } else if let Some(url) = best_image(node) {
        let mut fmt = Format::new("image", ext_from_url(&url));
        fmt.vcodec = "none".into();
        fmt.acodec = "none".into();
        fmt.width = width;
        fmt.height = height;
        fmt.url = Some(url.clone());
        fmt.format_note = Some("image".to_string());
        formats.push(fmt);
        info.thumbnails.push(Thumbnail {
            url,
            width,
            height,
            ..Default::default()
        });
    }
    if formats.is_empty() {
        bail!("no downloadable media found for Instagram post {shortcode}");
    }
    formats.sort_by_key(crate::format_select::rank_key);
    info.formats = formats;
    Ok(info)
}

fn best_image(node: &Value) -> Option<String> {
    // Candidates only carry URLs (no dimensions); the product's
    // original_width/original_height describe the media itself.
    let mut best: Option<(i64, String)> = None;
    if let Some(candidates) = node
        .get("image_versions2")
        .and_then(|v| v.get("candidates"))
        .and_then(|v| v.as_array())
    {
        for candidate in candidates {
            let Some(url) = candidate.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            let w = candidate.get("width").and_then(|v| v.as_i64()).unwrap_or(0);
            let h = candidate
                .get("height")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let area = w * h;
            if best.as_ref().map(|(a, _)| area > *a).unwrap_or(true) {
                best = Some((area, url.to_string()));
            }
        }
    }
    if let Some((_, url)) = best {
        return Some(url);
    }
    node.get("display_uri")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn caption_text(node: &Value) -> Option<String> {
    node.get("caption")
        .and_then(|c| c.get("text"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn ext_from_url(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    match path
        .rsplit('.')
        .next()
        .unwrap_or("jpg")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpeg" => "jpg".into(),
        e @ ("jpg" | "png" | "webp" | "gif") => e.into(),
        _ => "jpg".into(),
    }
}

fn shorten(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        let mut out: String = chars[..max.saturating_sub(1)].iter().collect();
        out.push('…');
        out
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
    fn parses_shortcodes() {
        assert_eq!(
            parse_shortcode("https://www.instagram.com/p/BQ0eAlwhDrw/").unwrap(),
            "BQ0eAlwhDrw"
        );
        assert_eq!(
            parse_shortcode("https://instagram.com/reel/Chunk8-jurw/").unwrap(),
            "Chunk8-jurw"
        );
    }

    #[test]
    fn parses_polaris_page() {
        let html = r#"<html><script type="application/json">{"require":[["ScheduledServerJS","handle",null,[{"__bbox":{"result":{"data":{"xig_polaris_media":{"if_not_gated_logged_out":{"pk":"123","media_type":2,"video_versions":[{"url":"https://cdn.example/v.mp4","type":101}],"user":{"username":"u"}}}}}}}]]]}</script></html>"#;
        let product = parse_polaris_product(html).unwrap();
        assert_eq!(product["pk"], "123");
        assert_eq!(
            product["video_versions"][0]["url"],
            "https://cdn.example/v.mp4"
        );
    }

    #[test]
    fn builds_image_info() {
        let node = serde_json::json!({
            "pk": "123", "media_type": 1,
            "image_versions2": {"candidates": [
                {"url": "https://x/320.jpg", "width": 320, "height": 240},
                {"url": "https://x/1080.jpg", "width": 1080, "height": 810}
            ]},
            "caption": {"text": "hello"},
            "taken_at": 1700000000
        });
        let info = node_to_info(&node, "abc", "https://instagram.com/p/abc/").unwrap();
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].url.as_deref(), Some("https://x/1080.jpg"));
        assert!(info.formats[0].is_image());
        assert_eq!(info.upload_date.as_deref(), Some("20231114"));
    }

    #[test]
    fn builds_video_info_with_referer() {
        let node = serde_json::json!({
            "pk": "456", "media_type": 2, "has_audio": true,
            "original_width": 640, "original_height": 640,
            "video_versions": [
                {"url": "https://cdn/lo.mp4", "type": 101},
                {"url": "https://cdn/hi.mp4", "type": 103}
            ],
            "user": {"username": "someone", "pk": 42, "full_name": "Some One"},
            "video_duration": 12.5
        });
        let info = node_to_info(&node, "abc", "https://instagram.com/p/abc/").unwrap();
        assert_eq!(info.formats.len(), 2);
        assert_eq!(
            info.formats[0]
                .http_headers
                .get("Referer")
                .map(|s| s.as_str()),
            Some("https://www.instagram.com/")
        );
        assert_eq!(info.uploader.as_deref(), Some("Some One"));
        assert_eq!(info.channel.as_deref(), Some("someone"));
        assert_eq!(info.duration, Some(12.5));
    }
}
