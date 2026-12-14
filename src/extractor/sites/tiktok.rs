//! TikTok extractor via the page rehydration JSON (no API key needed).
use super::base_info;
use crate::extractor::player::parse_i64_str;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

pub fn is_tiktok_host(host: &str) -> bool {
    host == "tiktok.com" || host.ends_with(".tiktok.com")
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let _parsed =
        url::Url::parse(raw.trim()).with_context(|| format!("invalid TikTok URL: {raw}"))?;
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".to_string(), "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string());
    headers.insert("Accept-Language".to_string(), "en-US,en;q=0.9".to_string());
    let cookie = extractor.cookie_header_for_url(raw.trim());
    let html = get_text_with_retries(
        &extractor.http,
        raw.trim(),
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| "fetching TikTok page")?;
    let item = parse_rehydration(&html).ok_or_else(|| {
        anyhow::anyhow!("no video data found in TikTok page (region/captcha may be blocking)")
    })?;
    build_info(&item, raw.trim())
}

pub fn parse_rehydration(html: &str) -> Option<Value> {
    // __UNIVERSAL_DATA_FOR_REHYDRATION__ script JSON.
    if let Some(pos) = html.find("__UNIVERSAL_DATA_FOR_REHYDRATION__") {
        if let Some(gt) = html[pos..].find('>') {
            let rest = &html[pos + gt + 1..];
            let trimmed = rest.trim_start();
            let mut de = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
            if let Some(Ok(v)) = de.next() {
                let item = v
                    .get("__DEFAULT_SCOPE__")
                    .and_then(|s| s.get("webapp.video-detail"))
                    .and_then(|d| d.get("itemInfo"))
                    .and_then(|i| i.get("itemStruct"))
                    .cloned();
                if item.is_some() {
                    return item;
                }
            }
        }
    }
    // Legacy SIGI_STATE shape: ItemModule keyed by video id.
    if let Some(pos) = html.find("SIGI_STATE") {
        if let Some(gt) = html[pos..].find('>') {
            let rest = &html[pos + gt + 1..];
            let mut de = serde_json::Deserializer::from_str(rest.trim_start()).into_iter::<Value>();
            if let Some(Ok(v)) = de.next() {
                let item = v
                    .get("ItemModule")
                    .and_then(|m| m.as_object())
                    .and_then(|o| o.values().next())
                    .cloned();
                if item.is_some() {
                    return item;
                }
            }
        }
    }
    None
}

pub fn build_info(item: &Value, raw: &str) -> Result<Info> {
    let video = item.get("video").cloned().unwrap_or(Value::Null);
    let id = item
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if id.is_empty() {
        bail!("TikTok item has no id");
    }
    let mut info = base_info(&id, "tiktok", "TikTok");
    info.title = item
        .get("desc")
        .and_then(|v| v.as_str())
        .map(|s| shorten(s, 120));
    info.description = item
        .get("desc")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let author = item.get("author");
    info.uploader = author
        .and_then(|a| a.get("nickname"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            author
                .and_then(|a| a.get("uniqueId"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
    info.uploader_id = author
        .and_then(|a| a.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel = author
        .and_then(|a| a.get("uniqueId"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| info.uploader.clone());
    if let Some(uid) = author
        .and_then(|a| a.get("uniqueId"))
        .and_then(|v| v.as_str())
    {
        let u = format!("https://www.tiktok.com/@{uid}");
        info.uploader_url = Some(u.clone());
        info.channel_url = Some(u);
    }
    if let Some(stats) = item.get("stats") {
        info.view_count = parse_i64_str(stats.get("playCount"));
        info.like_count = parse_i64_str(stats.get("diggCount"));
        info.comment_count = parse_i64_str(stats.get("commentCount"));
    }
    if let Some(ts) = parse_i64_str(item.get("createTime")) {
        info.timestamp = Some(ts);
        info.upload_date = Some(epoch_to_yyyymmdd(ts));
        info.release_date = info.upload_date.clone();
    }
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    for key in [
        "cover",
        "originCover",
        "dynamicCover",
        "zoomCover",
        "shareCover",
    ] {
        if let Some(u) = video.get(key).and_then(|v| v.as_str()) {
            if !u.is_empty() {
                info.thumbnails.push(Thumbnail {
                    url: u.to_string(),
                    width: video.get("width").and_then(|v| v.as_i64()),
                    height: video.get("height").and_then(|v| v.as_i64()),
                    ..Default::default()
                });
            }
        }
    }
    info.duration = video.get("duration").and_then(|v| v.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);

    let mut formats = Vec::new();
    // Preferred: per-bitrate unwatermarked URLs.
    if let Some(infos) = video.get("bitrateInfo").and_then(|v| v.as_array()) {
        for entry in infos {
            let url = entry
                .get("PlayAddr")
                .and_then(|p| p.get("UrlList"))
                .and_then(|u| u.as_array())
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if url.is_empty() {
                continue;
            }
            let bitrate = parse_i64_str(entry.get("Bitrate")).unwrap_or(0);
            let gear = entry.get("GearName").and_then(|v| v.as_str()).unwrap_or("");
            let mut f = Format::new(
                if gear.is_empty() {
                    format!("bitrate-{bitrate}")
                } else {
                    gear.to_string()
                },
                "mp4",
            );
            f.vcodec = codec_name(video.get("codecType").and_then(|v| v.as_str()));
            f.acodec = "mp4a.40.2".to_string();
            f.width = entry
                .get("PlayAddr")
                .and_then(|p| p.get("Width"))
                .and_then(|v| v.as_i64())
                .or_else(|| video.get("width").and_then(|v| v.as_i64()));
            f.height = entry
                .get("PlayAddr")
                .and_then(|p| p.get("Height"))
                .and_then(|v| v.as_i64())
                .or_else(|| video.get("height").and_then(|v| v.as_i64()));
            f.fps = entry.get("BitrateFPS").and_then(|v| v.as_f64());
            f.tbr = if bitrate > 0 {
                Some(bitrate as f64 / 1000.0)
            } else {
                None
            };
            f.url = Some(url.to_string());
            f.source_preference = Some(60);
            f.http_headers
                .insert("Referer".to_string(), "https://www.tiktok.com/".to_string());
            formats.push(f);
        }
    }
    if formats.is_empty() {
        for key in ["playAddr", "downloadAddr"] {
            if let Some(url) = video.get(key).and_then(|v| v.as_str()) {
                if url.is_empty() {
                    continue;
                }
                let mut f = Format::new(key, "mp4");
                f.vcodec = codec_name(video.get("codecType").and_then(|v| v.as_str()));
                f.acodec = "mp4a.40.2".to_string();
                f.width = video.get("width").and_then(|v| v.as_i64());
                f.height = video.get("height").and_then(|v| v.as_i64());
                f.tbr = video
                    .get("bitrate")
                    .and_then(|v| v.as_f64())
                    .map(|b| b / 1000.0);
                f.url = Some(url.to_string());
                f.source_preference = Some(50);
                f.http_headers
                    .insert("Referer".to_string(), "https://www.tiktok.com/".to_string());
                formats.push(f);
                break;
            }
        }
    }
    // Music track as an audio-only format.
    if let Some(music) = item.get("music") {
        if let Some(url) = music.get("playUrl").and_then(|v| v.as_str()) {
            if !url.is_empty() {
                let mut f = Format::new("music", "m4a");
                f.vcodec = "none".to_string();
                f.acodec = "mp4a.40.2".to_string();
                f.url = Some(url.to_string());
                f.format_note = music
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                f.source_preference = Some(10);
                formats.push(f);
            }
        }
    }
    // Photo posts (imagePost) -> image formats.
    if formats.is_empty() {
        if let Some(images) = item
            .get("imagePost")
            .and_then(|i| i.get("images"))
            .and_then(|v| v.as_array())
        {
            for (i, image) in images.iter().enumerate() {
                let url = image
                    .get("imageURL")
                    .and_then(|x| x.get("urlList"))
                    .and_then(|u| u.as_array())
                    .and_then(|a| a.first())
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if url.is_empty() {
                    continue;
                }
                let mut f = Format::new(format!("image{i}"), "jpg");
                f.vcodec = "none".to_string();
                f.acodec = "none".to_string();
                f.url = Some(url.to_string());
                f.format_note = Some("image".to_string());
                formats.push(f);
            }
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no downloadable media in TikTok {id}");
    }
    info.formats = formats;
    Ok(info)
}

fn codec_name(c: Option<&str>) -> String {
    match c.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("h264") | Some("avc1") => "avc1.640028".to_string(),
        Some("h265") | Some("hevc") => "hvc1.640028".to_string(),
        _ => "avc1.640028".to_string(),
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
    fn builds_from_fixture() {
        let item = serde_json::json!({
            "id": "7039716639834656002", "desc": "hello", "createTime": "1700000000",
            "author": {"uniqueId": "someone", "nickname": "Someone", "id": "42"},
            "stats": {"playCount": 100, "diggCount": 5, "commentCount": 2},
            "video": {"duration": 11, "width": 1080, "height": 1920, "codecType": "h264",
                "cover": "https://x/cover.jpg",
                "bitrateInfo": [{"Bitrate": 1538711, "GearName": "adapt_lowest_1080_1", "BitrateFPS": 30, "PlayAddr": {"Width": 1080, "Height": 1920, "UrlList": ["https://v.example/v.mp4"]}}]}
        });
        let info = build_info(
            &item,
            "https://www.tiktok.com/@someone/video/7039716639834656002",
        )
        .unwrap();
        assert_eq!(info.id, "7039716639834656002");
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].format_id, "adapt_lowest_1080_1");
        assert_eq!(info.view_count, Some(100));
        assert_eq!(info.duration, Some(11.0));
    }
}
