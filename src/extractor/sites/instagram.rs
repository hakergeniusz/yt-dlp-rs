//! Instagram extractor using public embed pages. No login is needed for
//! public posts/reels; private or age-restricted content requires the
//! user's cookies via `--cookies`.

use super::{base_info, require_id};
use crate::extractor::player::parse_i64_str;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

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
    // Reels accept /p/<code>/embed too; it is the most reliable public form.
    let url = format!("https://www.instagram.com/p/{shortcode}/embed/captioned/?cr=1&v=14&wp=540");
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".to_string(), "curl/8.0".to_string());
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
    .with_context(|| format!("fetching Instagram embed page for {shortcode}"))?;
    let mut node = parse_embed_node(&html)
        .with_context(|| format!("parsing Instagram embed page for {shortcode}"))?;
    // Reels/clips often omit video_url in the embed JSON. The public main
    // page served to Googlebot carries `video_versions`; graft the first
    // (highest-quality) URL in as video_url.
    let needs_video = node
        .get("is_video")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && node.get("video_url").is_none()
        && node
            .get("video_versions")
            .and_then(|v| v.as_array())
            .map(|a| a.is_empty())
            .unwrap_or(true);
    if needs_video {
        for kind in ["reel", "p"] {
            let main_url = format!("https://www.instagram.com/{kind}/{shortcode}/");
            let mut gh = BTreeMap::new();
            gh.insert(
                "User-Agent".to_string(),
                "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)"
                    .to_string(),
            );
            let gcookie = extractor.cookie_header_for_url(&main_url);
            if let Ok(main) = get_text_with_retries(
                &extractor.http,
                &main_url,
                &gh,
                gcookie.as_deref(),
                extractor.opts.retries.max(1),
            )
            .await
            {
                if let Some(vurl) = find_video_versions_url(&main) {
                    if let Value::Object(ref mut m) = node {
                        m.insert("video_url".to_string(), Value::String(vurl));
                    }
                    break;
                }
            }
        }
    }
    build_info(&node, &shortcode, raw)
}

/// The embed page carries a JSON blob inside a JS string. Unescape the
/// common sequences, then find `"shortcode_media":` and decode that value.
pub fn parse_embed_node(html: &str) -> Result<Value> {
    // Primary shape: a `"contextJSON":"<escaped JSON>"` script string whose
    // inner JSON carries `gql_data.shortcode_media`.
    if let Some(pos) = html.find("\"contextJSON\":\"") {
        let rest = &html[pos + "\"contextJSON\":".len()..];
        let mut de = serde_json::Deserializer::from_str(rest).into_iter::<String>();
        if let Some(Ok(inner)) = de.next() {
            if let Ok(v) = serde_json::from_str::<Value>(&inner) {
                if let Some(node) = v
                    .get("gql_data")
                    .and_then(|g| g.get("shortcode_media"))
                    .cloned()
                {
                    return Ok(node);
                }
            }
        }
    }
    // Fallback: shortcode_media object embedded directly (test fixtures).
    let unescaped = html
        .replace("\\\"", "\"")
        .replace("\\\\/", "/")
        .replace("\\/", "/")
        .replace("\\u0026", "&")
        .replace("\\u0025", "%");
    let marker = "\"shortcode_media\":";
    let pos = unescaped
        .find(marker)
        .ok_or_else(|| anyhow::anyhow!("no shortcode_media JSON in embed page"))?;
    let rest = &unescaped[pos + marker.len()..];
    let mut de = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
    match de.next() {
        Some(Ok(v)) => Ok(v),
        Some(Err(e)) => Err(e.into()),
        None => bail!("empty shortcode_media JSON"),
    }
}

/// Find the first `video_versions[0].url` in a main-page HTML blob.
pub fn find_video_versions_url(html: &str) -> Option<String> {
    let pos = html.find("\"video_versions\":")?;
    let rest = &html[pos + "\"video_versions\":".len()..];
    let mut de = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
    let arr = de.next()?.ok()?;
    let first = arr.as_array()?.first()?;
    first
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn build_info(node: &Value, shortcode: &str, raw_url: &str) -> Result<Info> {
    // Sidecar galleries become a playlist of full entries.
    if let Some(edges) = node
        .get("edge_sidecar_to_children")
        .and_then(|v| v.get("edges"))
        .and_then(|v| v.as_array())
    {
        if edges.len() > 1 {
            let mut playlist = Info::default();
            playlist.typ = Some("playlist".to_string());
            playlist.id = shortcode.to_string();
            playlist.title = caption_text(node).map(|s| shorten(&s, 80));
            playlist.playlist_title = playlist.title.clone();
            playlist.playlist_id = Some(shortcode.to_string());
            playlist.extractor = Some("instagram".to_string());
            playlist.extractor_key = Some("Instagram".to_string());
            playlist.webpage_url = Some(raw_url.to_string());
            playlist.original_url = Some(raw_url.to_string());
            playlist.playlist_count = Some(edges.len() as i64);
            for (i, edge) in edges.iter().enumerate() {
                let child = edge.get("node").unwrap_or(&Value::Null);
                let mut entry = node_to_info(child, shortcode, raw_url)?;
                entry.playlist = playlist.title.clone();
                entry.playlist_id = Some(shortcode.to_string());
                entry.playlist_title = playlist.title.clone();
                entry.playlist_index = Some((i + 1) as i64);
                entry.playlist_count = Some(edges.len() as i64);
                playlist.entries.push(entry);
            }
            return Ok(playlist);
        }
    }
    node_to_info(node, shortcode, raw_url)
}

fn node_to_info(node: &Value, shortcode: &str, raw_url: &str) -> Result<Info> {
    let id = node
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or(shortcode)
        .to_string();
    let mut info = base_info(id, "instagram", "Instagram");
    info.title = caption_text(node).map(|s| shorten(&s, 120));
    info.description = caption_text(node);
    info.webpage_url = Some(raw_url.to_string());
    info.original_url = Some(raw_url.to_string());
    let owner = node.get("owner");
    info.uploader = owner
        .and_then(|o| o.get("username"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel = info.uploader.clone();
    info.uploader_id = owner
        .and_then(|o| o.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel_id = info.uploader_id.clone();
    info.like_count = parse_i64_str(node.get("edge_liked_by").and_then(|v| v.get("count")));
    info.comment_count = parse_i64_str(
        node.get("edge_media_to_comment")
            .and_then(|v| v.get("count")),
    );
    info.timestamp = parse_i64_str(node.get("taken_at_timestamp"));
    if let Some(ts) = info.timestamp {
        info.upload_date = Some(epoch_to_yyyymmdd(ts));
        info.release_date = info.upload_date.clone();
    }
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());

    let dims = node.get("dimensions");
    let width = dims.and_then(|d| d.get("width")).and_then(|v| v.as_i64());
    let height = dims.and_then(|d| d.get("height")).and_then(|v| v.as_i64());

    let mut formats = Vec::new();
    // Video (post/reel) - Instagram's mp4 carries audio in one file.
    if let Some(url) = node.get("video_url").and_then(|v| v.as_str()).or_else(|| {
        node.get("video_versions")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|x| x.get("url"))
            .and_then(|v| v.as_str())
    }) {
        let mut fmt = Format::new("video", "mp4");
        fmt.vcodec = "avc1".to_string();
        fmt.acodec = "mp4a.40.2".to_string();
        fmt.width = width;
        fmt.height = height;
        fmt.url = Some(url.to_string());
        fmt.format_note = Some("video".to_string());
        formats.push(fmt);
    } else {
        // Image: use the largest display resource available.
        if let Some((url, w, h)) = best_image(node) {
            let mut fmt = Format::new("image", ext_from_url(&url));
            fmt.vcodec = "none".into();
            fmt.acodec = "none".into();
            fmt.width = Some(w);
            fmt.height = Some(h);
            fmt.url = Some(url.clone());
            fmt.format_note = Some("image".to_string());
            formats.push(fmt);
            info.thumbnails.push(Thumbnail {
                url,
                width: Some(w),
                height: Some(h),
                ..Default::default()
            });
        }
    }
    if formats.is_empty() {
        bail!("no downloadable media found for Instagram post {shortcode}");
    }
    formats.sort_by_key(crate::format_select::rank_key);
    info.formats = formats;
    Ok(info)
}

fn best_image(node: &Value) -> Option<(String, i64, i64)> {
    let mut best: Option<(i64, String, i64, i64)> = None;
    if let Some(resources) = node.get("display_resources").and_then(|v| v.as_array()) {
        for r in resources {
            let url = r.get("src").and_then(|v| v.as_str())?;
            let w = r.get("config_width").and_then(|v| v.as_i64()).unwrap_or(0);
            let h = r.get("config_height").and_then(|v| v.as_i64()).unwrap_or(0);
            let area = w * h;
            if best.as_ref().map(|(a, _, _, _)| area > *a).unwrap_or(true) {
                best = Some((area, url.to_string(), w, h));
            }
        }
    }
    if let Some((_, url, w, h)) = best {
        return Some((url, w, h));
    }
    let url = node.get("display_url").and_then(|v| v.as_str())?;
    let dims = node.get("dimensions");
    Some((
        url.to_string(),
        dims.and_then(|d| d.get("width"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0),
        dims.and_then(|d| d.get("height"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0),
    ))
}

fn caption_text(node: &Value) -> Option<String> {
    node.get("edge_media_to_caption")
        .and_then(|v| v.get("edges"))
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|e| e.get("node"))
        .and_then(|n| n.get("text"))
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
    fn parses_escaped_embed_json() {
        let html = r#"<script>{"x":{"shortcode_media\":{\"id\":\"123\",\"is_video\":true,\"video_url\":\"https:\\\/\\\/cdn.example\\\/v.mp4\",\"dimensions\":{\"width\":640,\"height\":480}}}}</script>"#;
        let node = parse_embed_node(html).unwrap();
        assert_eq!(node["video_url"], "https://cdn.example/v.mp4");
        assert_eq!(node["dimensions"]["width"], 640);
    }

    #[test]
    fn builds_image_info() {
        let node = serde_json::json!({
            "id": "123", "is_video": false,
            "display_resources": [
                {"src": "https://x/320.jpg", "config_width": 320, "config_height": 240},
                {"src": "https://x/1080.jpg", "config_width": 1080, "config_height": 810}
            ],
            "edge_media_to_caption": {"edges": [{"node": {"text": "hello"}}]},
            "taken_at_timestamp": 1700000000
        });
        let info = node_to_info(&node, "abc", "https://instagram.com/p/abc/").unwrap();
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].url.as_deref(), Some("https://x/1080.jpg"));
        assert!(info.formats[0].is_image());
        assert_eq!(info.upload_date.as_deref(), Some("20231114"));
    }
}
