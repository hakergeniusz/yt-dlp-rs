//! PeerTube extractor via the public per-instance API (any instance host).
use super::base_info;
use crate::extractor::parse_hls_variants;
use crate::extractor::player::parse_rfc3339_approx;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

const UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";

pub fn parse_peertube_url(raw: &str) -> Option<(String, String)> {
    // Returns (host, video_id) for /videos/watch/{id}, /w/{id}, /videos/embed/{id}.
    let url = url::Url::parse(raw.trim()).ok()?;
    let host = url.host_str()?.to_string();
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    let id = match segments.as_slice() {
        ["videos", "watch", id] | ["videos", "embed", id] => *id,
        ["w", id] => *id,
        _ => return None,
    };
    if id.len() >= 10
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Some((host, id.to_string()))
    } else {
        None
    }
}

pub fn looks_like_peertube(raw: &str) -> bool {
    parse_peertube_url(raw).is_some()
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let (host, video_id) = parse_peertube_url(raw)
        .ok_or_else(|| anyhow::anyhow!("could not find a PeerTube video ID in {raw}"))?;
    let api = format!("https://{host}/api/v1/videos/{video_id}");
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".to_string(), UA.to_string());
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
    .with_context(|| {
        format!("fetching PeerTube video {video_id} from {host} (is this a PeerTube instance?")
    })?;
    let video: Value = serde_json::from_str(&text).context("parsing PeerTube API JSON")?;
    if video.get("uuid").is_none() && video.get("name").is_none() {
        bail!("PeerTube instance {host} returned no video data");
    }
    build_info(extractor, &video, raw, &headers).await
}

pub async fn build_info(
    extractor: &mut crate::extractor::Extractor,
    video: &Value,
    raw: &str,
    headers: &BTreeMap<String, String>,
) -> Result<Info> {
    let id = video
        .get("uuid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut info = base_info(&id, "peertube", "PeerTube");
    info.title = video
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.description = video
        .get("description")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    info.duration = video.get("duration").and_then(|v| v.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    info.view_count = video.get("views").and_then(|v| v.as_i64());
    info.like_count = video.get("likes").and_then(|v| v.as_i64());
    info.dislike_count = video.get("dislikes").and_then(|v| v.as_i64());
    let account = video.get("account");
    let channel = video.get("channel");
    info.uploader = account
        .and_then(|a| a.get("displayName"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            channel
                .and_then(|c| c.get("displayName"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
    info.channel = channel
        .and_then(|c| c.get("displayName"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| info.uploader.clone());
    info.uploader_id = account
        .and_then(|a| a.get("name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel_id = channel
        .and_then(|c| c.get("name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    if let Some(u) = account.and_then(|a| a.get("url")).and_then(|v| v.as_str()) {
        info.uploader_url = Some(u.to_string());
    }
    if let Some(created) = video
        .get("publishedAt")
        .and_then(|v| v.as_str())
        .or_else(|| video.get("createdAt").and_then(|v| v.as_str()))
    {
        info.timestamp = parse_rfc3339_approx(created);
        if let Some(ts) = info.timestamp {
            let d = epoch_to_yyyymmdd(ts);
            info.upload_date = Some(d.clone());
            info.release_date = Some(d);
        }
    }
    if video.get("nsfw").and_then(|v| v.as_bool()).unwrap_or(false) {
        info.age_limit = Some(18);
    } else {
        info.age_limit = Some(0);
    }
    if let Some(tags) = video.get("tags").and_then(|v| v.as_array()) {
        info.tags = tags
            .iter()
            .filter_map(|t| t.as_str().map(|s| s.to_string()))
            .collect();
    }
    let is_live = video
        .get("isLive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    info.is_live = Some(is_live);
    info.live_status = Some(if is_live {
        "is_live".to_string()
    } else {
        "not_live".to_string()
    });
    info.webpage_url = video
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| Some(raw.to_string()));
    info.original_url = Some(raw.to_string());
    if let Some(thumbs) = video.get("thumbnails").and_then(|v| v.as_array()) {
        for t in thumbs {
            if let Some(u) = t.get("fileUrl").and_then(|v| v.as_str()) {
                info.thumbnails.push(Thumbnail {
                    url: u.to_string(),
                    width: t.get("width").and_then(|v| v.as_i64()),
                    height: t.get("height").and_then(|v| v.as_i64()),
                    ..Default::default()
                });
            }
        }
    }
    let mut formats = Vec::new();
    let mut direct_heights = std::collections::HashSet::new();
    if let Some(files) = video.get("files").and_then(|v| v.as_array()) {
        for f in files {
            let url = f.get("fileUrl").and_then(|v| v.as_str()).unwrap_or("");
            if url.is_empty() {
                continue;
            }
            let res_id = f
                .get("resolution")
                .and_then(|r| r.get("id"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let has_video = f
                .get("hasVideo")
                .and_then(|v| v.as_bool())
                .unwrap_or(res_id > 0);
            let has_audio = f.get("hasAudio").and_then(|v| v.as_bool()).unwrap_or(true);
            let ext = ext_from_url(url, has_video);
            let mut fmt = Format::new(res_id.to_string(), ext.clone());
            fmt.vcodec = if has_video {
                if ext == "webm" {
                    "vp9".to_string()
                } else {
                    "avc1.640028".to_string()
                }
            } else {
                "none".to_string()
            };
            fmt.acodec = if has_audio {
                "mp4a.40.2".to_string()
            } else {
                "none".to_string()
            };
            fmt.width = f.get("width").and_then(|v| v.as_i64()).filter(|w| *w > 0);
            fmt.height = f.get("height").and_then(|v| v.as_i64()).filter(|h| *h > 0);
            if let Some(h) = fmt.height {
                direct_heights.insert(h);
            }
            fmt.fps = f.get("fps").and_then(|v| v.as_f64()).filter(|v| *v > 0.0);
            fmt.filesize = f.get("size").and_then(|v| v.as_u64());
            fmt.filesize_approx = fmt.filesize;
            fmt.format_note = f
                .get("resolution")
                .and_then(|r| r.get("label"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            fmt.url = Some(url.to_string());
            fmt.source_preference = Some(50);
            formats.push(fmt);
        }
    }
    if let Some(playlists) = video.get("streamingPlaylists").and_then(|v| v.as_array()) {
        for pl in playlists {
            let playlist_url = pl.get("playlistUrl").and_then(|v| v.as_str()).unwrap_or("");
            if playlist_url.is_empty() {
                continue;
            }
            let cookie = extractor.cookie_header_for_url(playlist_url);
            match get_text_with_retries(
                &extractor.http,
                playlist_url,
                headers,
                cookie.as_deref(),
                extractor.opts.retries.max(1),
            )
            .await
            {
                Ok(manifest) => match parse_hls_variants(&manifest, playlist_url) {
                    Ok(mut fs) => {
                        for f in &mut fs {
                            f.source_preference = Some(40);
                        }
                        // Prefer exact direct files over HLS at same height.
                        fs.retain(|f| {
                            f.height
                                .map(|h| !direct_heights.contains(&h))
                                .unwrap_or(true)
                        });
                        formats.append(&mut fs);
                    }
                    Err(e) => extractor.warn(&format!("failed to parse PeerTube HLS: {e}")),
                },
                Err(e) => extractor.warn(&format!("failed to fetch PeerTube HLS: {e}")),
            }
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no downloadable formats for PeerTube video {id}");
    }
    info.formats = formats;
    Ok(info)
}

fn ext_from_url(url: &str, has_video: bool) -> String {
    let path = url.split('?').next().unwrap_or(url);
    match path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" => "mp4".into(),
        "webm" => "webm".into(),
        "mov" => "mov".into(),
        _ => {
            if has_video {
                "mp4".into()
            } else {
                "m4a".into()
            }
        }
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
    fn parses_urls() {
        assert_eq!(
            parse_peertube_url(
                "https://video.blender.org/videos/watch/a68561e6-c9b8-4f42-8830-54ce3ee8c2a7"
            )
            .unwrap()
            .1,
            "a68561e6-c9b8-4f42-8830-54ce3ee8c2a7"
        );
        assert!(looks_like_peertube(
            "https://peertube.example/w/AbC123xYzAbC123xYz1"
        ));
        assert!(!looks_like_peertube("https://www.youtube.com/watch?v=abc"));
    }
}
