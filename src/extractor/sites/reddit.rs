//! Reddit extractor: posts, comments permalinks and galleries.
//!
//! Reddit blocks anonymous JSON requests from some networks (including the
//! development host). We try several public JSON endpoints with a browser
//! User-Agent and the user's cookies, and return a clear error when all
//! fail rather than fabricating formats.

use super::{base_info, require_id};
use crate::extractor::player::parse_i64_str;
use crate::model::{Format, Info, Thumbnail};
use crate::net::{get_text_with_retries, get_with_retries};
use anyhow::{bail, Context, Result};
use regex::Regex;
use serde_json::Value;

pub fn parse_id(raw: &str) -> Result<String> {
    let url = url::Url::parse(raw.trim()).with_context(|| format!("invalid Reddit URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if host == "redd.it" {
        return require_id(segments.first().map(|s| s.to_string()), "post ID");
    }
    if let Some(pos) = segments
        .iter()
        .position(|s| *s == "comments" || *s == "gallery")
    {
        if let Some(id) = segments.get(pos + 1) {
            return Ok(id.to_string());
        }
    }
    // /comments/ID without subreddit, e.g. reddit.com/comments/abc
    if segments.first().map(|s| *s == "comments").unwrap_or(false) {
        return require_id(segments.get(1).map(|s| s.to_string()), "post ID");
    }
    bail!("unsupported Reddit URL: {raw}")
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let id = parse_id(raw)?;
    let mut last_error = None;
    for endpoint in [
        format!("https://www.reddit.com/comments/{id}.json?raw_json=1"),
        format!("https://www.reddit.com/comments/{id}/.json?raw_json=1"),
        format!("https://api.reddit.com/comments/{id}"),
        format!("https://old.reddit.com/comments/{id}/.json?raw_json=1"),
    ] {
        let parsed = url::Url::parse(&endpoint)?;
        let cookie = extractor.cookie_header_for_url(&endpoint);
        let mut headers = std::collections::BTreeMap::new();
        headers.insert(
            "User-Agent".to_string(),
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
                .to_string(),
        );
        headers.insert(
            "Accept".to_string(),
            "application/json, text/plain, */*".to_string(),
        );
        let _ = &parsed;
        match fetch_listing_text(&extractor.http, &endpoint, &headers, cookie.as_deref()).await {
            Ok(text) => match parse_listing(&text, &id) {
                Ok(mut info) => {
                    // Replace heuristic formats with real DASH representations
                    // (separate video+audio tracks) when a manifest exists.
                    if let Ok(listing) = serde_json::from_str::<Value>(&text) {
                        let dash_url = listing
                            .get(0)
                            .and_then(|l| l.get("data"))
                            .and_then(|d| d.get("children"))
                            .and_then(|c| c.as_array())
                            .and_then(|a| a.first())
                            .and_then(|c| c.get("data"))
                            .and_then(|post| post.get("secure_media"))
                            .and_then(|m| m.get("reddit_video"))
                            .and_then(|rv| rv.get("dash_url"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        if let Some(dash_url) = dash_url {
                            let cookie = extractor.cookie_header_for_url(&dash_url);
                            if let Ok(mpd) = get_text_with_retries(
                                &extractor.http,
                                &dash_url,
                                &headers,
                                cookie.as_deref(),
                                0,
                            )
                            .await
                            {
                                let dash_fmts =
                                    crate::extractor::dash::parse_mpd_formats(&mpd, &dash_url, 60);
                                if dash_fmts.len() >= 2 {
                                    let dash_urls: std::collections::HashSet<String> = dash_fmts
                                        .iter()
                                        .filter_map(|f| f.url.clone())
                                        .map(|u| {
                                            u.split('?')
                                                .next()
                                                .unwrap_or(&u)
                                                .rsplit('/')
                                                .next()
                                                .unwrap_or(&u)
                                                .to_string()
                                        })
                                        .collect();
                                    let mut kept: Vec<_> = info
                                        .formats
                                        .clone()
                                        .into_iter()
                                        .filter(|f| {
                                            f.url
                                                .as_ref()
                                                .map(|u| {
                                                    let base = u
                                                        .split('?')
                                                        .next()
                                                        .unwrap_or(u)
                                                        .rsplit('/')
                                                        .next()
                                                        .unwrap_or(u);
                                                    !dash_urls.contains(base)
                                                })
                                                .unwrap_or(true)
                                        })
                                        .collect();
                                    for f in &mut kept {
                                        if f.source_preference.unwrap_or(0) >= 40 {
                                            f.source_preference = Some(5);
                                        }
                                    }
                                    let mut all = dash_fmts;
                                    all.extend(kept);
                                    all.sort_by_key(crate::format_select::rank_key);
                                    info.formats = all;
                                }
                            }
                        }
                    }
                    return Ok(info);
                }
                Err(e) => last_error = Some(e),
            },
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("could not fetch Reddit post {id}")))
}

fn http_status_error(status: u32) -> anyhow::Error {
    if status == 401 || status == 403 || status == 429 {
        anyhow::anyhow!(
            "Reddit refused the anonymous request (HTTP {status}); it requires a signed-in session from this network - retry with --cookies cookies.txt (or --cookies-from-browser firefox when built with the browser-cookies feature)"
        )
    } else {
        anyhow::anyhow!("Reddit returned HTTP {status}")
    }
}

/// Reddit answers anonymous `.json` requests with a login or block page (HTTP
/// 200 HTML) on some networks. Report that instead of a JSON parse error.
fn classify_non_json(text: &str) -> Option<String> {
    let t = text.trim_start();
    if t.starts_with('[') || t.starts_with('{') {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    let msg = if lower.contains("reason=lor2")
        || lower.contains("/login")
        || lower.contains("welcome to reddit")
    {
        "Reddit requires a signed-in session from this network (it served the login page instead of JSON); retry with --cookies cookies.txt (or --cookies-from-browser firefox when built with the browser-cookies feature)"
    } else if lower.contains("whoa there")
        || lower.contains("blocked")
        || lower.contains("rate limit")
    {
        "Reddit blocked the anonymous request; retry later or with --cookies cookies.txt from a logged-in browser"
    } else {
        "Reddit returned a non-JSON response (likely a login or block page); retry with --cookies cookies.txt from a logged-in browser"
    };
    Some(msg.to_string())
}

async fn fetch_listing_text(
    client: &reqwest::Client,
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    cookie: Option<&str>,
) -> Result<String> {
    let (status, _, bytes) = get_with_retries(client, url, headers, cookie, 0).await?;
    if status >= 400 {
        return Err(http_status_error(status));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if let Some(msg) = classify_non_json(&text) {
        bail!("{msg}");
    }
    Ok(text)
}

fn parse_listing(text: &str, fallback_id: &str) -> Result<Info> {
    let listing: Value = serde_json::from_str(text).context("parsing Reddit JSON")?;
    let child = listing
        .get(0)
        .and_then(|l| l.get("data"))
        .and_then(|d| d.get("children"))
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("data"))
        .ok_or_else(|| anyhow::anyhow!("Reddit response contained no post"))?;
    build_info(child, fallback_id)
}

pub fn build_info(post: &Value, fallback_id: &str) -> Result<Info> {
    let id = post
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_id)
        .to_string();
    let subreddit = post
        .get("subreddit")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut info = base_info(&id, "reddit", "Reddit");
    info.title = post
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.description = post
        .get("selftext")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    info.uploader = post
        .get("author")
        .and_then(|v| v.as_str())
        .map(|s| format!("u/{s}"));
    info.channel = info.uploader.clone();
    info.channel_id = post
        .get("author_fullname")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.uploader_id = info.channel_id.clone();
    info.view_count = parse_i64_str(post.get("score"));
    info.like_count = parse_i64_str(post.get("ups"));
    info.comment_count = parse_i64_str(post.get("num_comments"));
    let created = post
        .get("created_utc")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if created > 0.0 {
        info.timestamp = Some(created as i64);
        info.upload_date = Some(epoch_to_yyyymmdd(created as i64));
        info.release_date = info.upload_date.clone();
    }
    if let Some(permalink) = post.get("permalink").and_then(|v| v.as_str()) {
        let url = format!("https://www.reddit.com{permalink}");
        info.webpage_url = Some(url.clone());
        info.original_url = Some(url);
    }
    if !subreddit.is_empty() {
        info.categories = vec![format!("r/{subreddit}")];
    }
    if let Some(thumb) = post
        .get("thumbnail")
        .and_then(|v| v.as_str())
        .filter(|s| s.starts_with("http"))
    {
        info.thumbnails.push(Thumbnail {
            url: thumb.to_string(),
            ..Default::default()
        });
    }

    let mut formats = Vec::new();
    // Reddit-hosted video (v.redd.it)
    let rv = post
        .get("secure_media")
        .or_else(|| post.get("media"))
        .and_then(|m| m.get("reddit_video"));
    if let Some(rv) = rv {
        add_reddit_video(&mut formats, rv);
    }
    // Gallery / image posts
    if let Some(metadata) = post.get("media_metadata").and_then(|v| v.as_object()) {
        for (key, item) in metadata {
            add_media_metadata(&mut formats, key, item);
        }
    }
    if formats.is_empty() {
        if let Some(url) = preview_image_url(post) {
            let mut fmt = Format::new("image", ext_from_url(&url));
            fmt.url = Some(url);
            fmt.vcodec = "none".into();
            fmt.acodec = "none".into();
            fmt.format_note = Some("image".to_string());
            formats.push(fmt);
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    info.formats = formats;
    info.duration = rv
        .and_then(|r| r.get("duration").and_then(|v| v.as_f64()))
        .or_else(|| {
            post.get("media_metadata")
                .and_then(|m| m.as_object())
                .and_then(|m| {
                    m.values()
                        .find_map(|i| i.get("duration").and_then(|v| v.as_f64()))
                })
        });
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    Ok(info)
}

fn add_reddit_video(formats: &mut Vec<Format>, rv: &Value) {
    let fallback = rv
        .get("fallback_url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if fallback.is_empty() {
        return;
    }
    let height = rv.get("height").and_then(|v| v.as_i64()).or_else(|| {
        Regex::new(r"DASH_(\d+)")
            .ok()
            .and_then(|re| re.captures(fallback))
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<i64>().ok())
    });
    let width = rv
        .get("width")
        .and_then(|v| v.as_i64())
        .or_else(|| height.map(|h| h * 16 / 9));
    let mut fmt = Format::new(
        height
            .map(|h| format!("DASH_{h}"))
            .unwrap_or_else(|| "video".to_string()),
        "mp4",
    );
    fmt.vcodec = "avc1.640028".to_string();
    fmt.acodec = "none".to_string();
    fmt.height = height;
    fmt.width = width;
    fmt.url = Some(fallback.to_string());
    fmt.protocol = "https".to_string();
    fmt.format_note = height.map(|h| format!("{h}p"));
    fmt.source_preference = Some(20);
    formats.push(fmt);
    // Some posts expose a separate audio stream.
    if let Some(audio_url) = rv
        .get("audio")
        .and_then(|a| a.get("url"))
        .and_then(|v| v.as_str())
    {
        let mut audio = Format::new("audio", "m4a");
        audio.vcodec = "none".to_string();
        audio.acodec = "mp4a.40.2".to_string();
        audio.abr = Some(128.0);
        audio.url = Some(audio_url.to_string());
        audio.source_preference = Some(10);
        formats.push(audio);
    }
    if let Some(hls) = rv.get("hls_url").and_then(|v| v.as_str()) {
        let mut hls_fmt = Format::new("hls", "mp4");
        hls_fmt.vcodec = "avc1".to_string();
        hls_fmt.acodec = "mp4a.40.2".to_string();
        hls_fmt.protocol = "m3u8".to_string();
        hls_fmt.url = Some(hls.to_string());
        hls_fmt.manifest_url = Some(hls.to_string());
        hls_fmt.source_preference = Some(30);
        formats.push(hls_fmt);
    }
}

fn add_media_metadata(formats: &mut Vec<Format>, key: &str, item: &Value) {
    let Some(s) = item.get("s") else { return };
    let height = s.get("h").and_then(|v| v.as_i64());
    let width = s.get("w").and_then(|v| v.as_i64());
    let url = s
        .get("mp4")
        .and_then(|v| v.as_str())
        .or_else(|| s.get("gifv").and_then(|v| v.as_str()))
        .or_else(|| s.get("u").and_then(|v| v.as_str()))
        .or_else(|| s.get("url").and_then(|v| v.as_str()));
    let Some(url) = url else { return };
    let is_video = matches!(
        item.get("e").and_then(|v| v.as_str()),
        Some("Video" | "AnimatedImage")
    );
    let mut fmt = Format::new(
        format!("{key}{}", if is_video { "v" } else { "i" }),
        ext_from_url(url),
    );
    fmt.url = Some(url.to_string());
    fmt.width = width;
    fmt.height = height;
    if is_video {
        fmt.vcodec = "avc1".to_string();
        fmt.acodec = "none".to_string();
    } else {
        fmt.vcodec = "none".to_string();
        fmt.acodec = "none".to_string();
        fmt.format_note = Some("image".to_string());
    }
    formats.push(fmt);
}

fn preview_image_url(post: &Value) -> Option<String> {
    post.get("preview")
        .and_then(|p| p.get("images"))
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|i| i.get("source"))
        .and_then(|s| s.get("url"))
        .and_then(|v| v.as_str())
        .map(|s| s.replace("&amp;", "&"))
}

pub fn ext_from_url(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    let ext = path
        .rsplit('.')
        .next()
        .unwrap_or("jpg")
        .trim()
        .to_ascii_lowercase();
    match ext.as_str() {
        "jpeg" => "jpg".to_string(),
        "jpg" | "png" | "webp" | "gif" | "mp4" | "m4a" | "webm" => ext,
        _ => "jpg".to_string(),
    }
}

fn epoch_to_yyyymmdd(secs: i64) -> String {
    // days -> civil, Howard Hinnant's algorithm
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
            parse_id("https://www.reddit.com/r/videos/comments/6rrwyj/title/").unwrap(),
            "6rrwyj"
        );
        assert_eq!(parse_id("https://redd.it/6rrwyj").unwrap(), "6rrwyj");
        assert_eq!(
            parse_id("https://old.reddit.com/r/videos/comments/6rrwyj/").unwrap(),
            "6rrwyj"
        );
    }

    #[test]
    fn builds_video_info_from_fixture() {
        let post = serde_json::json!({
            "id": "abc123", "title": "Test video", "author": "someone", "score": 42,
            "created_utc": 1700000000.0, "permalink": "/r/test/comments/abc123/test_video/",
            "thumbnail": "https://thumb.example/x.jpg",
            "secure_media": {"reddit_video": {
                "fallback_url": "https://v.redd.it/abc/DASH_720.mp4?source=fallback",
                "duration": 12.0,
                "audio": {"url": "https://v.redd.it/abc/DASH_audio.mp4"}
            }}
        });
        let info = build_info(&post, "fallback").unwrap();
        assert_eq!(info.id, "abc123");
        assert_eq!(info.title.as_deref(), Some("Test video"));
        assert_eq!(info.formats.len(), 2);
        assert!(info
            .formats
            .iter()
            .any(|f| f.format_id == "DASH_720" && f.height == Some(720)));
        assert!(info.formats.iter().any(|f| f.format_id == "audio"));
    }

    #[test]
    fn builds_gallery_info() {
        let post = serde_json::json!({
            "id": "gal1", "title": "Gallery",
            "media_metadata": {"abc": {"e": "Image", "s": {"u": "https://i.redd.it/x.jpg", "w": 640, "h": 480}}}
        });
        let info = build_info(&post, "gal1").unwrap();
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].ext, "jpg");
        assert!(info.formats[0].is_image());
    }

    #[test]
    fn classifies_login_and_block_pages() {
        let login = "<!DOCTYPE html>\n<html><head><title>Welcome to Reddit</title></head></html>";
        let msg = classify_non_json(login).expect("login page classified");
        assert!(msg.contains("signed-in session"), "{msg}");
        assert!(msg.contains("--cookies"), "{msg}");

        let blocked = "<html><body>whoa there, pardner! request blocked</body></html>";
        let msg = classify_non_json(blocked).expect("block page classified");
        assert!(msg.contains("blocked"), "{msg}");

        assert!(classify_non_json(r#"[{"data":{}}]"#).is_none());
        assert!(classify_non_json("  {\"error\": 403}").is_none());
    }

    #[test]
    fn auth_status_errors_are_actionable() {
        for status in [401, 403, 429] {
            let msg = http_status_error(status).to_string();
            assert!(msg.contains("signed-in session"), "{status}: {msg}");
            assert!(msg.contains("--cookies"), "{status}: {msg}");
        }
        let msg = http_status_error(500).to_string();
        assert!(msg.contains("HTTP 500"), "{msg}");
    }
}
