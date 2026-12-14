//! Bluesky extractor via the public AT Protocol API (no auth needed).
use super::{base_info, require_id};
use crate::extractor::parse_hls_variants;
use crate::extractor::player::parse_rfc3339_approx;
use crate::model::{Format, Info, SubtitleFormat, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

const API: &str = "https://public.api.bsky.app/xrpc";

pub fn parse_bsky_url(raw: &str) -> Result<(String, String)> {
    // Returns (handle, rkey) for bsky.app/profile/{handle}/post/{rkey}.
    let url = url::Url::parse(raw.trim())?;
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() >= 4 && segments[0] == "profile" && segments[2] == "post" {
        return Ok((segments[1].to_string(), segments[3].to_string()));
    }
    bail!("could not find a Bluesky post in {raw}")
}

pub fn parse_profile_handle(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() == 2 && segments[0] == "profile" {
        return Some(segments[1].to_string());
    }
    None
}

async fn api_get(extractor: &crate::extractor::Extractor, path: &str) -> Result<Value> {
    let url = format!("{API}/{path}");
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "yt-dlp-rs/0.2 (Bluesky extractor)".to_string(),
    );
    let cookie = extractor.cookie_header_for_url(&url);
    let text = get_text_with_retries(
        &extractor.http,
        &url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await?;
    serde_json::from_str(&text).context("parsing Bluesky API JSON")
}

async fn resolve_handle(extractor: &crate::extractor::Extractor, handle: &str) -> Result<String> {
    if handle.starts_with("did:") {
        return Ok(handle.to_string());
    }
    let v = api_get(
        extractor,
        &format!("com.atproto.identity.resolveHandle?handle={handle}"),
    )
    .await?;
    require_id(
        v.get("did").and_then(|d| d.as_str()).map(|s| s.to_string()),
        "DID",
    )
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let raw_trim = raw.trim();
    // at:// URIs already carry the DID.
    if let Some(rest) = raw_trim.strip_prefix("at://") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() >= 3 && parts[1] == "app.bsky.feed.post" {
            let uri = format!("at://{rest}");
            return extract_post(extractor, &uri).await;
        }
        bail!("unsupported AT URI: {raw}");
    }
    // Profile feed as a playlist when the URL has no /post/ segment.
    if let Some(handle) = parse_profile_handle(raw_trim) {
        return extract_profile(extractor, &handle, raw_trim).await;
    }
    let (handle, rkey) = parse_bsky_url(raw_trim)?;
    let did = resolve_handle(extractor, &handle).await?;
    let uri = format!("at://{did}/app.bsky.feed.post/{rkey}");
    extract_post(extractor, &uri).await
}

async fn extract_post(extractor: &mut crate::extractor::Extractor, uri: &str) -> Result<Info> {
    let encoded = percent_encoding::utf8_percent_encode(uri, percent_encoding::NON_ALPHANUMERIC);
    let v = api_get(
        extractor,
        &format!("app.bsky.feed.getPostThread?uri={encoded}"),
    )
    .await?;
    let post = v
        .get("thread")
        .and_then(|t| t.get("post"))
        .ok_or_else(|| anyhow::anyhow!("Bluesky post not found: {uri}"))?;
    build_post_info(extractor, post).await
}

async fn extract_profile(
    extractor: &mut crate::extractor::Extractor,
    handle: &str,
    raw: &str,
) -> Result<Info> {
    let did = resolve_handle(extractor, handle).await?;
    let mut entries = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..10 {
        let mut path =
            format!("app.bsky.feed.getAuthorFeed?actor={did}&filter=posts_with_media&limit=50");
        if let Some(c) = &cursor {
            path.push_str(&format!("&cursor={c}"));
        }
        let v = api_get(extractor, &path).await?;
        let Some(feed) = v.get("feed").and_then(|f| f.as_array()) else {
            break;
        };
        if feed.is_empty() {
            break;
        }
        for item in feed {
            if let Some(post) = item.get("post") {
                if let Ok(info) = build_post_info(extractor, post).await {
                    if !info.formats.is_empty() {
                        entries.push(info);
                    }
                }
            }
        }
        cursor = v
            .get("cursor")
            .and_then(|c| c.as_str())
            .map(|s| s.to_string());
        if cursor.is_none() {
            break;
        }
    }
    let mut info = Info::default();
    info.typ = Some("playlist".to_string());
    info.id = did.clone();
    info.channel_id = Some(did.clone());
    info.channel = Some(handle.to_string());
    info.title = Some(format!("{handle} (Bluesky)"));
    info.playlist_title = info.title.clone();
    info.playlist_id = Some(did);
    info.extractor = Some("bluesky".to_string());
    info.extractor_key = Some("Bluesky".to_string());
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    info.playlist_count = Some(entries.len() as i64);
    let count = entries.len() as i64;
    for (i, e) in entries.iter_mut().enumerate() {
        e.playlist_index = Some((i + 1) as i64);
        e.playlist_count = Some(count);
        e.playlist_id = info.playlist_id.clone();
    }
    info.entries = entries;
    Ok(info)
}

pub async fn build_post_info(
    extractor: &mut crate::extractor::Extractor,
    post: &Value,
) -> Result<Info> {
    let uri = post
        .get("uri")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let rkey = uri.rsplit('/').next().unwrap_or("").to_string();
    let record = post.get("record");
    let author = post.get("author");
    let handle = author
        .and_then(|a| a.get("handle"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let did = author
        .and_then(|a| a.get("did"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut info = base_info(
        if rkey.is_empty() {
            uri.clone()
        } else {
            rkey.clone()
        },
        "bluesky",
        "Bluesky",
    );
    let text = record
        .and_then(|r| r.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    info.description = if text.is_empty() {
        None
    } else {
        Some(text.clone())
    };
    info.title = if text.is_empty() {
        None
    } else {
        Some(shorten(&text, 120))
    };
    info.uploader = author
        .and_then(|a| a.get("displayName"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            if handle.is_empty() {
                None
            } else {
                Some(handle.clone())
            }
        });
    info.channel = info.uploader.clone();
    info.uploader_id = if did.is_empty() {
        None
    } else {
        Some(did.clone())
    };
    info.channel_id = info.uploader_id.clone();
    if !handle.is_empty() {
        info.uploader_url = Some(format!("https://bsky.app/profile/{handle}"));
        info.channel_url = info.uploader_url.clone();
    }
    info.like_count = post.get("likeCount").and_then(|v| v.as_i64());
    info.comment_count = post.get("replyCount").and_then(|v| v.as_i64());
    if let Some(created) = record
        .and_then(|r| r.get("createdAt"))
        .and_then(|v| v.as_str())
    {
        info.timestamp = parse_rfc3339_approx(created);
        if let Some(ts) = info.timestamp {
            info.upload_date = Some(epoch_to_yyyymmdd(ts));
            info.release_date = info.upload_date.clone();
        }
    }
    if !handle.is_empty() && !rkey.is_empty() {
        let url = format!("https://bsky.app/profile/{handle}/post/{rkey}");
        info.webpage_url = Some(url.clone());
        info.original_url = Some(url);
    }
    if let Some(avatar) = author
        .and_then(|a| a.get("avatar"))
        .and_then(|v| v.as_str())
    {
        info.thumbnails.push(Thumbnail {
            url: avatar.to_string(),
            ..Default::default()
        });
    }
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());

    let embed = post.get("embed");
    // Video views appear as embed.video (feed), embed itself
    // (getPostThread flattens it), or embed.media.video (recordWithMedia).
    let video_view = embed
        .and_then(|e| e.get("video"))
        .or_else(|| {
            embed
                .and_then(|e| e.get("media"))
                .and_then(|m| m.get("video"))
        })
        .or_else(|| embed.filter(|e| e.get("playlist").is_some()));
    let mut formats = Vec::new();
    if let Some(video) = video_view {
        if let Some(thumb) = video.get("thumbnail").and_then(|v| v.as_str()) {
            info.thumbnails.push(Thumbnail {
                url: thumb.to_string(),
                ..Default::default()
            });
        }
        let playlist = video.get("playlist").and_then(|v| v.as_str()).unwrap_or("");
        if !playlist.is_empty() {
            match fetch_playlist_formats(extractor, playlist).await {
                Ok(mut fs) => formats.append(&mut fs),
                Err(e) => {
                    extractor.warn(&format!("failed to parse Bluesky playlist: {e}"));
                    let mut f = Format::new("hls", "mp4");
                    f.protocol = "m3u8".to_string();
                    f.vcodec = "avc1".to_string();
                    f.acodec = "mp4a.40.2".to_string();
                    f.url = Some(playlist.to_string());
                    f.manifest_url = Some(playlist.to_string());
                    formats.push(f);
                }
            }
        }
        // Captions (WebVTT blobs).
        if let Some(captions) = video.get("captions").and_then(|v| v.as_array()) {
            for cap in captions {
                let lang = cap
                    .get("lang")
                    .and_then(|v| v.as_str())
                    .unwrap_or("und")
                    .to_string();
                if let Some(cid) = cap
                    .get("file")
                    .and_then(|f| f.get("ref"))
                    .and_then(|r| r.get("$link"))
                    .and_then(|v| v.as_str())
                {
                    let url = format!(
                        "https://bsky.social/xrpc/com.atproto.sync.getBlob?did={did}&cid={cid}"
                    );
                    info.subtitles
                        .entry(lang)
                        .or_default()
                        .push(SubtitleFormat {
                            ext: "vtt".to_string(),
                            url,
                            name: None,
                            client: Some("bluesky".to_string()),
                        });
                }
            }
        }
    }
    let images_view = embed.and_then(|e| e.get("images")).or_else(|| {
        embed
            .and_then(|e| e.get("media"))
            .and_then(|m| m.get("images"))
    });
    if let Some(images) = images_view.and_then(|v| v.as_array()) {
        for (i, image) in images.iter().enumerate() {
            let url = image
                .get("fullsize")
                .and_then(|v| v.as_str())
                .or_else(|| image.get("thumb").and_then(|v| v.as_str()))
                .unwrap_or("");
            if url.is_empty() {
                continue;
            }
            let mut f = Format::new(format!("image{i}"), "jpg");
            f.vcodec = "none".to_string();
            f.acodec = "none".to_string();
            f.url = Some(url.to_string());
            f.format_note = Some("image".to_string());
            if let Some(thumb) = image.get("thumb").and_then(|v| v.as_str()) {
                info.thumbnails.push(Thumbnail {
                    url: thumb.to_string(),
                    ..Default::default()
                });
            }
            formats.push(f);
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no downloadable media in Bluesky post {uri}");
    }
    info.formats = formats;
    Ok(info)
}

async fn fetch_playlist_formats(
    extractor: &crate::extractor::Extractor,
    playlist: &str,
) -> Result<Vec<Format>> {
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".to_string(), "Mozilla/5.0".to_string());
    let cookie = extractor.cookie_header_for_url(playlist);
    let text = get_text_with_retries(
        &extractor.http,
        playlist,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await?;
    let mut formats = parse_hls_variants(&text, playlist)?;
    if formats.is_empty() {
        let mut f = Format::new("hls", "mp4");
        f.protocol = "m3u8".to_string();
        f.vcodec = "avc1".to_string();
        f.acodec = "mp4a.40.2".to_string();
        f.url = Some(playlist.to_string());
        f.manifest_url = Some(playlist.to_string());
        formats.push(f);
    }
    for f in &mut formats {
        f.source_preference = Some(50);
    }
    // Bluesky's video service muxes audio into the variant segments even
    // though CODECS lists only the video codec, and there is no separate
    // audio rendition. When no audio format was parsed, mark variants
    // muxed so default selection can pick one directly. Segment type
    // (.ts vs fMP4) decides the container extension.
    let has_audio = formats.iter().any(|f| f.has_audio());
    if !has_audio {
        let mut seg_ext: Option<String> = None;
        if let Some(first) = formats.first() {
            if let Some(first_url) = &first.url {
                let c2 = extractor.cookie_header_for_url(first_url);
                if let Ok(vtext) =
                    get_text_with_retries(&extractor.http, first_url, &headers, c2.as_deref(), 1)
                        .await
                {
                    seg_ext = if vtext.contains(".ts") {
                        Some("ts".to_string())
                    } else {
                        Some("mp4".to_string())
                    };
                }
            }
        }
        for f in &mut formats {
            if f.has_video() {
                f.acodec = "mp4a.40.2".to_string();
                if let Some(ext) = &seg_ext {
                    f.ext = ext.clone();
                }
            }
        }
    }
    Ok(formats)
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
    fn parses_bsky_urls() {
        assert_eq!(
            parse_bsky_url("https://bsky.app/profile/alice.example.com/post/3l123").unwrap(),
            ("alice.example.com".to_string(), "3l123".to_string())
        );
        assert_eq!(
            parse_profile_handle("https://bsky.app/profile/alice.example.com").as_deref(),
            Some("alice.example.com")
        );
        assert_eq!(
            parse_profile_handle("https://bsky.app/profile/alice.example.com/post/3l123"),
            None
        );
    }
}
