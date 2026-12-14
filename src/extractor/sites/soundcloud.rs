//! SoundCloud extractor via the public api-v2 endpoints.
use super::base_info;
use crate::extractor::player::parse_rfc3339_approx;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Mutex;

static CLIENT_ID_CACHE: Mutex<Option<String>> = Mutex::new(None);

const API: &str = "https://api-v2.soundcloud.com";
const UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";

pub fn is_soundcloud_host(host: &str) -> bool {
    host == "soundcloud.com" || host.ends_with(".soundcloud.com") || host == "m.soundcloud.com"
}

async fn discover_client_id(extractor: &crate::extractor::Extractor) -> Result<String> {
    if let Some(cid) = CLIENT_ID_CACHE.lock().ok().and_then(|g| g.clone()) {
        return Ok(cid);
    }
    let headers = ua_headers();
    let html = get_text_with_retries(
        &extractor.http,
        "https://soundcloud.com/",
        &headers,
        None,
        extractor.opts.retries.max(1),
    )
    .await
    .context("fetching SoundCloud homepage for client_id")?;
    let src_re = Regex::new(r#"<script[^>]+src="([^"]+)""#).unwrap();
    let cid_re = Regex::new(r#"client_id\s*:\s*"([0-9a-zA-Z]{32})""#).unwrap();
    let mut srcs: Vec<String> = src_re
        .captures_iter(&html)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect();
    srcs.reverse();
    for src in srcs.iter().take(20) {
        let full = if src.starts_with("http") {
            src.clone()
        } else {
            format!("https://soundcloud.com{src}")
        };
        if let Ok(script) = get_text_with_retries(&extractor.http, &full, &headers, None, 0).await {
            if let Some(m) = cid_re.captures(&script) {
                let cid = m.get(1).unwrap().as_str().to_string();
                if let Ok(mut g) = CLIENT_ID_CACHE.lock() {
                    *g = Some(cid.clone());
                }
                return Ok(cid);
            }
        }
    }
    bail!("could not extract SoundCloud client_id from homepage scripts")
}

fn ua_headers() -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert("User-Agent".to_string(), UA.to_string());
    h
}

async fn api_get(
    extractor: &crate::extractor::Extractor,
    path: &str,
    client_id: &str,
) -> Result<Value> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let url = format!("{API}/{path}{sep}client_id={client_id}");
    let headers = ua_headers();
    let cookie = extractor.cookie_header_for_url(&url);
    let text = get_text_with_retries(
        &extractor.http,
        &url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await?;
    serde_json::from_str(&text).context("parsing SoundCloud API JSON")
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let mut client_id = discover_client_id(extractor).await?;
    let encoded =
        percent_encoding::utf8_percent_encode(raw.trim(), percent_encoding::NON_ALPHANUMERIC);
    let resolved = match api_get(extractor, &format!("resolve?url={encoded}"), &client_id).await {
        Ok(v) => v,
        Err(e) => {
            // Stale client_id: forget and rediscover once.
            if let Ok(mut g) = CLIENT_ID_CACHE.lock() {
                *g = None;
            }
            client_id = discover_client_id(extractor).await?;
            api_get(extractor, &format!("resolve?url={encoded}"), &client_id)
                .await
                .context(format!("resolving SoundCloud URL (first error: {e})"))?
        }
    };
    let kind = resolved
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    match kind.as_str() {
        "track" => build_track_info(extractor, &resolved, &client_id, raw).await,
        "playlist" => build_playlist_info(extractor, &resolved, &client_id, raw).await,
        "user" => build_user_playlist(extractor, &resolved, &client_id, raw).await,
        _ => bail!("unsupported SoundCloud URL kind: {kind}"),
    }
}

pub async fn build_track_info(
    extractor: &crate::extractor::Extractor,
    track: &Value,
    client_id: &str,
    raw: &str,
) -> Result<Info> {
    let id = track
        .get("id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string())
        .unwrap_or_default();
    let mut info = base_info(&id, "soundcloud", "SoundCloud");
    info.title = track
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.description = track
        .get("description")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    info.duration = track
        .get("duration")
        .and_then(|v| v.as_f64())
        .map(|d| d / 1000.0);
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    let user = track.get("user");
    info.uploader = user
        .and_then(|u| u.get("username"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel = info.uploader.clone();
    info.uploader_id = user
        .and_then(|u| u.get("id"))
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string());
    info.channel_id = info.uploader_id.clone();
    if let Some(u) = user
        .and_then(|u| u.get("permalink_url"))
        .and_then(|v| v.as_str())
    {
        info.uploader_url = Some(u.to_string());
        info.channel_url = Some(u.to_string());
    }
    info.view_count = track.get("playback_count").and_then(|v| v.as_i64());
    info.like_count = track.get("favoritings_count").and_then(|v| v.as_i64());
    info.comment_count = track.get("comment_count").and_then(|v| v.as_i64());
    if let Some(created) = track.get("created_at").and_then(|v| v.as_str()) {
        info.timestamp = parse_rfc3339_approx(created);
        if let Some(ts) = info.timestamp {
            let d = epoch_to_yyyymmdd(ts);
            info.upload_date = Some(d.clone());
            info.release_date = Some(d);
        }
    }
    if let Some(genre) = track
        .get("genre")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        info.categories = vec![genre.to_string()];
    }
    if let Some(tags) = track.get("tag_list").and_then(|v| v.as_str()) {
        info.tags = tags
            .split_whitespace()
            .map(|s| s.trim_matches('"').to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    info.webpage_url = track
        .get("permalink_url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| Some(raw.to_string()));
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(art) = track.get("artwork_url").and_then(|v| v.as_str()) {
        let url = art.replace("-large", "-t500x500");
        info.thumbnails.push(Thumbnail {
            url,
            ..Default::default()
        });
    }
    let mut formats = Vec::new();
    let headers = ua_headers();
    if let Some(transcodings) = track
        .get("media")
        .and_then(|m| m.get("transcodings"))
        .and_then(|v| v.as_array())
    {
        for t in transcodings {
            let preset = t
                .get("preset")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let protocol = t
                .get("format")
                .and_then(|f| f.get("protocol"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mime = t
                .get("format")
                .and_then(|f| f.get("mime_type"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if protocol.starts_with("ctr-")
                || protocol.starts_with("cbc-")
                || protocol.contains("encrypted")
            {
                continue;
            }
            let transcoding_url = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
            if transcoding_url.is_empty() {
                continue;
            }
            let stream_api = format!("{transcoding_url}?client_id={client_id}");
            let cookie = extractor.cookie_header_for_url(&stream_api);
            let stream_text = match get_text_with_retries(
                &extractor.http,
                &stream_api,
                &headers,
                cookie.as_deref(),
                1,
            )
            .await
            {
                Ok(t) => t,
                Err(e) => {
                    extractor.warn(&format!("SoundCloud transcoding {preset} unavailable: {e}"));
                    continue;
                }
            };
            let stream_json: Value = match serde_json::from_str(&stream_text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let stream_url = stream_json
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if stream_url.is_empty() {
                continue;
            }
            let is_hls = protocol == "hls" || stream_url.contains(".m3u8");
            let ext = ext_for_mime(&mime, is_hls);
            let mut f = Format::new(
                if preset.is_empty() {
                    "stream".to_string()
                } else {
                    preset.clone()
                },
                ext,
            );
            f.vcodec = "none".to_string();
            f.acodec = codec_for_mime(&mime);
            f.abr = abr_from_preset(&preset);
            f.tbr = f.abr;
            if is_hls {
                f.protocol = "m3u8".to_string();
                f.manifest_url = Some(stream_url.to_string());
            }
            f.url = Some(stream_url.to_string());
            f.source_preference = Some(50);
            formats.push(f);
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no downloadable formats for SoundCloud track {id}");
    }
    info.formats = formats;
    Ok(info)
}

async fn build_playlist_info(
    extractor: &crate::extractor::Extractor,
    playlist: &Value,
    client_id: &str,
    raw: &str,
) -> Result<Info> {
    let mut info = Info::default();
    info.typ = Some("playlist".to_string());
    info.id = playlist
        .get("id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string())
        .unwrap_or_default();
    info.title = playlist
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.description = playlist
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.playlist_title = info.title.clone();
    info.playlist_id = Some(info.id.clone());
    info.extractor = Some("soundcloud".to_string());
    info.extractor_key = Some("SoundCloudSet".to_string());
    info.webpage_url = playlist
        .get("permalink_url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| Some(raw.to_string()));
    info.original_url = Some(raw.to_string());
    let user = playlist.get("user");
    info.uploader = user
        .and_then(|u| u.get("username"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel = info.uploader.clone();
    let mut entries = Vec::new();
    if let Some(tracks) = playlist.get("tracks").and_then(|v| v.as_array()) {
        for track in tracks {
            match build_track_info(extractor, track, client_id, raw).await {
                Ok(mut e) => {
                    e.playlist = info.title.clone();
                    e.playlist_id = Some(info.id.clone());
                    e.playlist_title = info.title.clone();
                    entries.push(e);
                }
                Err(e) => extractor.warn(&format!("skipping SoundCloud playlist track: {e}")),
            }
        }
    }
    let count = entries.len() as i64;
    for (i, e) in entries.iter_mut().enumerate() {
        e.playlist_index = Some((i + 1) as i64);
        e.playlist_count = Some(count);
    }
    info.playlist_count = Some(count);
    info.entries = entries;
    Ok(info)
}

async fn build_user_playlist(
    extractor: &crate::extractor::Extractor,
    user: &Value,
    client_id: &str,
    raw: &str,
) -> Result<Info> {
    let user_id = user
        .get("id")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| anyhow::anyhow!("SoundCloud user has no id"))?;
    let mut info = Info::default();
    info.typ = Some("playlist".to_string());
    info.id = user_id.to_string();
    info.channel_id = Some(user_id.to_string());
    info.uploader = user
        .get("username")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel = info.uploader.clone();
    info.title = Some(format!(
        "{} (SoundCloud)",
        info.uploader.clone().unwrap_or_else(|| user_id.to_string())
    ));
    info.playlist_title = info.title.clone();
    info.playlist_id = Some(user_id.to_string());
    info.extractor = Some("soundcloud".to_string());
    info.extractor_key = Some("SoundCloudUser".to_string());
    info.webpage_url = user
        .get("permalink_url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| Some(raw.to_string()));
    info.original_url = Some(raw.to_string());
    let mut entries = Vec::new();
    let mut next_href: Option<String> = Some(format!(
        "users/{user_id}/tracks?limit=100&linked_partitioning=true"
    ));
    for _ in 0..20 {
        let Some(href) = next_href.take() else { break };
        let path = href
            .trim_start_matches('/')
            .trim_start_matches(&format!("{API}/"));
        let v = match api_get(extractor, path, client_id).await {
            Ok(v) => v,
            Err(e) => {
                extractor.warn(&format!("SoundCloud user tracks page failed: {e}"));
                break;
            }
        };
        let Some(collection) = v.get("collection").and_then(|c| c.as_array()) else {
            break;
        };
        for track in collection {
            if let Ok(mut e) = build_track_info(extractor, track, client_id, raw).await {
                e.playlist_id = Some(user_id.to_string());
                entries.push(e);
            }
        }
        next_href = v
            .get("next_href")
            .and_then(|n| n.as_str())
            .map(|s| s.to_string());
    }
    let count = entries.len() as i64;
    for (i, e) in entries.iter_mut().enumerate() {
        e.playlist_index = Some((i + 1) as i64);
        e.playlist_count = Some(count);
        e.playlist_id = Some(user_id.to_string());
    }
    info.playlist_count = Some(count);
    info.entries = entries;
    Ok(info)
}

fn abr_from_preset(preset: &str) -> Option<f64> {
    // aac_160k -> 160, mp3_0_1 -> None (unknown), opus_0_0 -> None
    let parts: Vec<&str> = preset.split('_').collect();
    for part in parts.iter().rev() {
        if let Some(num) = part.strip_suffix('k') {
            if let Ok(v) = num.parse::<f64>() {
                if v > 0.0 {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn ext_for_mime(mime: &str, is_hls: bool) -> String {
    if mime.contains("mpeg") && !mime.contains("url") {
        return "mp3".to_string();
    }
    if mime.contains("ogg") || mime.contains("opus") {
        return "opus".to_string();
    }
    if mime.contains("mp4") || mime.contains("aac") {
        return if is_hls {
            "m4a".to_string()
        } else {
            "m4a".to_string()
        };
    }
    "m4a".to_string()
}

fn codec_for_mime(mime: &str) -> String {
    if mime.contains("opus") || mime.contains("ogg") {
        return "opus".to_string();
    }
    if mime.contains("mpeg") && !mime.contains("url") {
        return "mp3".to_string();
    }
    "mp4a.40.2".to_string()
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
    fn preset_abr() {
        assert_eq!(abr_from_preset("aac_160k"), Some(160.0));
        assert_eq!(abr_from_preset("mp3_0_1"), None);
    }
    #[test]
    fn hosts() {
        assert!(is_soundcloud_host("soundcloud.com"));
        assert!(is_soundcloud_host("m.soundcloud.com"));
        assert!(!is_soundcloud_host("example.com"));
    }
}
