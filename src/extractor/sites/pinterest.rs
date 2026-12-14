//! Pinterest extractor via the public `PinResource`/`BoardResource`/
//! `BoardFeedResource` JSON endpoints used by the website itself.

use super::{base_info, require_id};
use crate::extractor::player::parse_i64_str;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum PinKind {
    Pin(String),
    Board { username: String, slug: String },
}

pub fn parse_kind(raw: &str) -> Result<PinKind> {
    let url =
        url::Url::parse(raw.trim()).with_context(|| format!("invalid Pinterest URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if !host.contains("pinterest.") {
        bail!("unsupported Pinterest URL: {raw}");
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if let Some(pos) = segments.iter().position(|s| *s == "pin") {
        let seg = segments.get(pos + 1).copied().unwrap_or("");
        let id = if !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()) {
            Some(seg.to_string())
        } else if let Some((_, digits)) = seg.rsplit_once('-') {
            if !digits.is_empty()
                && digits.chars().all(|c| c.is_ascii_digit())
                && seg.contains("--")
            {
                Some(digits.to_string())
            } else {
                Some(seg.to_string())
            }
        } else {
            Some(seg.to_string())
        };
        return Ok(PinKind::Pin(require_id(id, "pin ID")?));
    }
    if segments.len() >= 2 {
        return Ok(PinKind::Board {
            username: segments[0].to_string(),
            slug: segments[1].to_string(),
        });
    }
    bail!("unsupported Pinterest URL: {raw}")
}

async fn call_api(
    extractor: &mut crate::extractor::Extractor,
    resource: &str,
    source_url: &str,
    options: Value,
) -> Result<Value> {
    let data_param = serde_json::to_string(&json!({"options": options}))?;
    let encoded =
        percent_encoding::utf8_percent_encode(&data_param, percent_encoding::NON_ALPHANUMERIC);
    let api = format!(
        "https://www.pinterest.com/resource/{resource}Resource/get/?source_url={}&data={}",
        percent_encoding::utf8_percent_encode(source_url, percent_encoding::NON_ALPHANUMERIC),
        encoded
    );
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
            .to_string(),
    );
    headers.insert(
        "X-Pinterest-PWS-Handler".to_string(),
        "www/[username].js".to_string(),
    );
    headers.insert("X-Requested-With".to_string(), "XMLHttpRequest".to_string());
    headers.insert(
        "Accept".to_string(),
        "application/json, text/javascript, */*; q=0.01".to_string(),
    );
    headers.insert(
        "Referer".to_string(),
        format!("https://www.pinterest.com{source_url}"),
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
    .with_context(|| format!("fetching Pinterest {resource} resource"))?;
    let v: Value = serde_json::from_str(&text).context("parsing Pinterest JSON")?;
    let response = v.get("resource_response").cloned().unwrap_or(Value::Null);
    if response.get("status").and_then(|s| s.as_str()) != Some("success") {
        let msg = response
            .get("message")
            .and_then(|s| s.as_str())
            .unwrap_or("unknown error");
        bail!("Pinterest {resource} request failed: {msg}");
    }
    Ok(response)
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    match parse_kind(raw)? {
        PinKind::Pin(id) => extract_pin(extractor, &id, raw).await,
        PinKind::Board { username, slug } => extract_board(extractor, &username, &slug, raw).await,
    }
}

async fn extract_pin(
    extractor: &mut crate::extractor::Extractor,
    id: &str,
    raw: &str,
) -> Result<Info> {
    let source = format!("/pin/{id}/");
    let response = call_api(
        extractor,
        "Pin",
        &source,
        json!({"field_set_key": "unauth_react_main_pin", "id": id}),
    )
    .await?;
    let data = response
        .get("data")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Pinterest Pin response had no data"))?;

    // External embeddings (YouTube/Vimeo/...): delegate to that site.
    let domain = data.get("domain").and_then(|v| v.as_str()).unwrap_or("");
    if !domain.eq_ignore_ascii_case("uploaded by user") {
        if let Some(embed) = data
            .get("embed")
            .and_then(|e| e.get("src"))
            .and_then(|v| v.as_str())
        {
            if embed.starts_with("http") {
                let mut info = extractor.extract(embed).await?;
                // Pin metadata wins where the embedded site has none.
                pin_metadata(&data, &mut info);
                return Ok(info);
            }
        }
    }

    let info = build_info(&data, raw);
    Ok(info)
}

async fn extract_board(
    extractor: &mut crate::extractor::Extractor,
    username: &str,
    slug: &str,
    raw: &str,
) -> Result<Info> {
    let source = format!("/{username}/{slug}/");
    let board_response = call_api(
        extractor,
        "Board",
        &source,
        json!({"slug": slug, "username": username}),
    )
    .await?;
    let board = board_response.get("data").cloned().unwrap_or(Value::Null);
    let board_id = board
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if board_id.is_empty() {
        bail!("Pinterest board {username}/{slug} not found");
    }
    let mut options = json!({"board_id": board_id, "page_size": 250});
    let mut entries = Vec::new();
    let mut bookmark: Option<String> = None;
    for _ in 0..20 {
        if let Some(bm) = &bookmark {
            options["bookmarks"] = json!([bm]);
        }
        let feed = call_api(extractor, "BoardFeed", &source, options.clone()).await?;
        let Some(items) = feed.get("data").and_then(|v| v.as_array()) else {
            break;
        };
        for item in items {
            if item.get("type").and_then(|v| v.as_str()) != Some("pin") {
                continue;
            }
            let Some(pin_id) = item.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            // BoardFeed items are full pin objects (videos/images included);
            let pin_url = format!("https://www.pinterest.com/pin/{pin_id}/");
            entries.push(build_info(item, &pin_url));
        }
        bookmark = feed
            .get("bookmark")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        if bookmark.is_none() {
            break;
        }
    }
    let mut info = Info::default();
    info.typ = Some("playlist".to_string());
    info.id = board_id.clone();
    info.title = board
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.playlist_title = info.title.clone();
    info.playlist_id = Some(board_id);
    info.extractor = Some("pinterest".to_string());
    info.extractor_key = Some("PinterestBoard".to_string());
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    info.playlist_count = Some(entries.len() as i64);
    let entry_count = entries.len() as i64;
    for (i, e) in entries.iter_mut().enumerate() {
        e.playlist_index = Some((i + 1) as i64);
        e.playlist_count = Some(entry_count);
    }
    info.entries = entries;
    Ok(info)
}

fn pin_metadata(data: &Value, info: &mut Info) {
    if info.description.is_none() {
        info.description = data
            .get("description")
            .and_then(|v| v.as_str())
            .or_else(|| data.get("seo_description").and_then(|v| v.as_str()))
            .map(|s| s.to_string());
    }
    if let Some(ts) = parse_pinterest_time(
        data.get("created_at")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    ) {
        if info.timestamp.is_none() {
            info.timestamp = Some(ts);
            info.upload_date = Some(epoch_to_yyyymmdd(ts));
            info.release_date = info.upload_date.clone();
        }
    }
}

fn build_info(data: &Value, raw: &str) -> Info {
    let id = data
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut info = base_info(&id, "pinterest", "Pinterest");
    info.title = non_empty(data.get("title")).or_else(|| non_empty(data.get("grid_title")));
    info.description =
        non_empty(data.get("description")).or_else(|| non_empty(data.get("seo_description")));
    info.webpage_url = Some(format!("https://www.pinterest.com/pin/{id}/"));
    info.original_url = Some(raw.to_string());
    if let Some(ts) = parse_pinterest_time(
        data.get("created_at")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    ) {
        info.timestamp = Some(ts);
        info.upload_date = Some(epoch_to_yyyymmdd(ts));
        info.release_date = info.upload_date.clone();
    }
    // uploader: closeup_attribution, then pinner
    for key in ["closeup_attribution", "pinner", "origin_pinner"] {
        if let Some(u) = data.get(key) {
            info.uploader = u
                .get("full_name")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    u.get("username")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                });
            info.uploader_id = u.get("id").and_then(|v| v.as_str()).map(|s| s.to_string());
            if let Some(url) = u.get("profile_url").and_then(|v| v.as_str()) {
                info.uploader_url = Some(url.to_string());
            }
            if info.uploader.is_some() {
                break;
            }
        }
    }
    info.channel = info.uploader.clone();
    info.channel_id = info.uploader_id.clone();
    info.channel_url = info.uploader_url.clone();
    info.comment_count = parse_i64_str(data.get("comment_count"));
    if let Some(tags) = data.get("hashtags").and_then(|v| v.as_array()) {
        info.tags = tags
            .iter()
            .filter_map(|t| t.as_str().map(|s| s.to_string()))
            .collect();
    }
    // thumbnails from every image size
    if let Some(images) = data.get("images").and_then(|v| v.as_object()) {
        let mut thumbs: Vec<Thumbnail> = images
            .values()
            .filter_map(|im| {
                let url = im.get("url").and_then(|v| v.as_str())?;
                Some(Thumbnail {
                    url: url.to_string(),
                    width: im.get("width").and_then(|v| v.as_i64()),
                    height: im.get("height").and_then(|v| v.as_i64()),
                    ..Default::default()
                })
            })
            .collect();
        thumbs.sort_by_key(|t| t.width.unwrap_or(0) * t.height.unwrap_or(0));
        info.thumbnails = thumbs;
    }

    let mut formats = Vec::new();
    let mut duration: Option<f64> = None;
    // Direct videos (pin videos + story pin pages)
    for list in video_lists(data) {
        for (format_id, fd) in list {
            let Some(url) = fd.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            if url.ends_with(".m3u8") || format_id.to_ascii_lowercase().contains("hls") {
                // keep the master URL as an m3u8 format; expanded by caller
                let mut f = Format::new(format_id.clone(), "mp4");
                f.protocol = "m3u8".to_string();
                f.url = Some(url.to_string());
                f.manifest_url = Some(url.to_string());
                f.vcodec = "avc1".to_string();
                f.acodec = "mp4a.40.2".to_string();
                f.source_preference = Some(80);
                formats.push(f);
                continue;
            }
            let fd_duration = fd
                .get("duration")
                .and_then(|v| v.as_f64())
                .map(|d| d / 1000.0);
            if fd_duration.is_some() {
                duration = fd_duration;
            }
            let mut f = Format::new(format_id.clone(), ext_from_url(url));
            f.vcodec = "avc1.640028".to_string();
            f.acodec = "mp4a.40.2".to_string();
            f.width = fd.get("width").and_then(|v| v.as_i64());
            f.height = fd.get("height").and_then(|v| v.as_i64());
            f.url = Some(url.to_string());
            f.format_note = fd
                .get("tag")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            f.source_preference = Some(50);
            formats.push(f);
        }
    }
    // Image fallback: largest image
    if formats.is_empty() {
        if let Some(th) = info.thumbnails.last().cloned() {
            let mut f = Format::new("image", ext_from_url(&th.url));
            f.vcodec = "none".into();
            f.acodec = "none".into();
            f.width = th.width;
            f.height = th.height;
            f.url = Some(th.url.clone());
            f.format_note = Some("image".to_string());
            formats.push(f);
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    info.formats = formats;
    info.duration = duration;
    info.duration_string = duration.map(crate::model::format_duration_string);
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    info
}

fn video_lists(data: &Value) -> Vec<BTreeMap<String, Value>> {
    let mut out = Vec::new();
    if let Some(list) = data
        .get("videos")
        .and_then(|v| v.get("video_list"))
        .and_then(|v| v.as_object())
    {
        out.push(list.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
    }
    if let Some(pages) = data
        .get("story_pin_data")
        .and_then(|v| v.get("pages"))
        .and_then(|v| v.as_array())
    {
        for page in pages {
            if let Some(blocks) = page.get("blocks").and_then(|v| v.as_array()) {
                for block in blocks {
                    if let Some(list) = block
                        .get("video")
                        .and_then(|v| v.get("video_list"))
                        .and_then(|v| v.as_object())
                    {
                        out.push(list.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
                    }
                }
            }
        }
    }
    out
}

fn non_empty(v: Option<&Value>) -> Option<String> {
    v.and_then(|x| x.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn ext_from_url(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    match path
        .rsplit('.')
        .next()
        .unwrap_or("mp4")
        .to_ascii_lowercase()
        .as_str()
    {
        "m3u8" => "mp4".into(),
        "jpeg" => "jpg".into(),
        "htm" | "html" => "mp4".into(),
        e @ ("mp4" | "webm" | "mov" | "jpg" | "png" | "webp" | "gif" | "m4a") => e.into(),
        _ => "mp4".into(),
    }
}

/// Parses `Thu, 25 Jun 2020 08:27:02 +0000` (RFC 2822 style) to epoch.
pub fn parse_pinterest_time(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    // ["Thu,", "25", "Jun", "2020", "08:27:02", "+0000"]
    if parts.len() < 6 {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let mut tit = parts[4].split(':');
    let hh: i64 = tit.next()?.parse().ok()?;
    let mm: i64 = tit.next()?.parse().ok()?;
    let ss: i64 = tit.next()?.parse().ok()?;
    let days = days_from_civil(year, month, day);
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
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
    fn parses_pins_and_boards() {
        assert_eq!(
            parse_kind("https://www.pinterest.com/pin/664281013778109217/").unwrap(),
            PinKind::Pin("664281013778109217".into())
        );
        assert_eq!(
            parse_kind("https://pinterest.com/pin/dive-into-serenity--2885187256207927").unwrap(),
            PinKind::Pin("2885187256207927".into())
        );
        assert_eq!(
            parse_kind("https://www.pinterest.ca/mashal0407/cool-diys/").unwrap(),
            PinKind::Board {
                username: "mashal0407".into(),
                slug: "cool-diys".into()
            }
        );
    }

    #[test]
    fn parses_times() {
        assert_eq!(
            parse_pinterest_time("Thu, 25 Jun 2020 08:27:02 +0000"),
            Some(1593073622)
        );
        assert_eq!(epoch_to_yyyymmdd(1593073622), "20200625");
    }

    #[test]
    fn builds_video_pin_info() {
        let data = serde_json::json!({
            "id": "123", "title": "Origami", "description": "d",
            "domain": "Uploaded by user",
            "created_at": "Thu, 25 Jun 2020 08:27:02 +0000",
            "images": {"orig": {"url": "https://i.pinimg.com/originals/x.jpg", "width": 1080, "height": 1920}},
            "videos": {"video_list": {
                "V_720P": {"url": "https://v1.pinimg.com/videos/x.mp4", "width": 1080, "height": 1920, "duration": 57700}
            }}
        });
        let info = build_info(&data, "https://www.pinterest.com/pin/123/");
        assert_eq!(info.title.as_deref(), Some("Origami"));
        assert_eq!(info.upload_date.as_deref(), Some("20200625"));
        assert_eq!(info.duration, Some(57.7));
        assert!(info.formats.iter().any(|f| f.format_id == "V_720P"));
    }
}
