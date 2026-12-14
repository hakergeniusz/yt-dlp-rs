//! Audius extractor via the public discovery API.
use super::base_info;
use crate::extractor::player::parse_rfc3339_approx;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

const API: &str = "https://discoveryprovider.audius.co/v1";
const APP_NAME: &str = "yt-dlp-rs";

pub fn is_audius_host(host: &str) -> bool {
    host == "audius.co" || host.ends_with(".audius.co")
}

pub fn is_audius_url(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw.trim()) else {
        return false;
    };
    is_audius_host(url.host_str().unwrap_or(""))
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        format!("yt-dlp-rs/0.6 ({APP_NAME})"),
    );
    let encoded =
        percent_encoding::utf8_percent_encode(raw.trim(), percent_encoding::NON_ALPHANUMERIC);
    let resolve_url = format!("{API}/resolve?url={encoded}&app_name={APP_NAME}");
    let cookie = extractor.cookie_header_for_url(&resolve_url);
    let text = get_text_with_retries(
        &extractor.http,
        &resolve_url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("resolving Audius URL {raw}"))?;
    let v: Value = serde_json::from_str(&text).context("parsing Audius resolve JSON")?;
    let data = v
        .get("data")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Audius resolve returned no data"))?;
    // Resolve returns the object directly (no "kind" discriminator):
    // tracks carry track_cid/slug, playlists playlist_name, users handle+track_count.
    if data.get("track_cid").is_some()
        || data.get("orig_file_cid").is_some()
        || data.get("slug").is_some() && data.get("title").is_some()
    {
        build_track(extractor, &data, raw).await
    } else if data.get("playlist_name").is_some() || data.get("is_album").is_some() {
        build_playlist(extractor, &data, raw).await
    } else if data.get("id").is_some()
        && (data.get("track_count").is_some() || data.get("handle").is_some())
    {
        build_user(extractor, &data, raw).await
    } else {
        bail!("unsupported Audius URL (unrecognized resolve payload)")
    }
}

async fn track_info(
    extractor: &crate::extractor::Extractor,
    track: &Value,
    raw: &str,
) -> Result<Info> {
    let id = track
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut info = base_info(&id, "audius", "Audius");
    info.title = track
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.description = track
        .get("description")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    info.duration = track.get("duration").and_then(|v| v.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    if let Some(user) = track.get("user") {
        info.uploader = user
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                user.get("handle")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            });
        info.channel = info.uploader.clone();
        info.uploader_id = user
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        info.channel_id = info.uploader_id.clone();
        if let Some(u) = user
            .get("profile_picture")
            .and_then(|p| p.get("150x150"))
            .and_then(|v| v.as_str())
        {
            info.thumbnails.push(Thumbnail {
                url: u.to_string(),
                ..Default::default()
            });
        }
    }
    info.view_count = track.get("play_count").and_then(|v| v.as_i64());
    info.like_count = track.get("favorite_count").and_then(|v| v.as_i64());
    info.comment_count = track.get("comment_count").and_then(|v| v.as_i64());
    // (repost count has no Info field; omitted)
    if let Some(created) = track
        .get("release_date")
        .and_then(|v| v.as_str())
        .or_else(|| track.get("created_at").and_then(|v| v.as_str()))
    {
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
    let handle = track
        .get("user")
        .and_then(|u| u.get("handle"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let slug = track.get("slug").and_then(|v| v.as_str()).unwrap_or("");
    if !handle.is_empty() && !slug.is_empty() {
        info.webpage_url = Some(format!("https://audius.co/{handle}/{slug}"));
    }
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(art) = track
        .get("artwork")
        .and_then(|a| a.get("1000x1000"))
        .and_then(|v| v.as_str())
    {
        info.thumbnails.push(Thumbnail {
            url: art.to_string(),
            ..Default::default()
        });
    }
    if !track
        .get("is_streamable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && track
            .get("is_stream_gated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        bail!("Audius track {id} is stream-gated and cannot be downloaded anonymously");
    }
    let mut formats = Vec::new();
    // Primary: the discovery stream endpoint (serves the audio file).
    let mut primary = Format::new("stream", "mp3");
    primary.vcodec = "none".to_string();
    primary.acodec = "mp3".to_string();
    primary.url = Some(format!("{API}/tracks/{id}/stream?app_name={APP_NAME}"));
    primary.source_preference = Some(60);
    formats.push(primary);
    // Direct signed stream URL from the track payload, when present.
    if let Some(su) = track
        .get("stream")
        .and_then(|s| s.get("url"))
        .and_then(|v| v.as_str())
    {
        if !su.is_empty() {
            let mut f = Format::new("direct", "mp3");
            f.vcodec = "none".to_string();
            f.acodec = "mp3".to_string();
            f.url = Some(su.to_string());
            f.source_preference = Some(50);
            formats.push(f);
        }
    }
    // Note: orig_file_cid content nodes live on separate hosts that
    // require discovery-node selection; the stream endpoint above is
    // the reliable path, so no original-file format is emitted.
    formats.sort_by_key(crate::format_select::rank_key);
    info.formats = formats;
    let _ = extractor;
    Ok(info)
}

pub async fn build_track(
    extractor: &crate::extractor::Extractor,
    track: &Value,
    raw: &str,
) -> Result<Info> {
    track_info(extractor, track, raw).await
}

async fn build_playlist(
    extractor: &crate::extractor::Extractor,
    playlist: &Value,
    raw: &str,
) -> Result<Info> {
    let mut info = Info::default();
    info.typ = Some("playlist".to_string());
    info.id = playlist
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    info.title = playlist
        .get("playlist_name")
        .and_then(|v| v.as_str())
        .or_else(|| playlist.get("title").and_then(|v| v.as_str()))
        .map(|s| s.to_string());
    info.playlist_title = info.title.clone();
    info.playlist_id = Some(info.id.clone());
    info.description = playlist
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.extractor = Some("audius".to_string());
    info.extractor_key = Some("AudiusPlaylist".to_string());
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    let mut entries = Vec::new();
    if let Some(tracks) = playlist.get("tracks").and_then(|v| v.as_array()) {
        for t in tracks {
            if let Ok(mut e) = track_info(extractor, t, raw).await {
                e.playlist = info.title.clone();
                e.playlist_id = Some(info.id.clone());
                e.playlist_title = info.title.clone();
                entries.push(e);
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

async fn build_user(
    extractor: &crate::extractor::Extractor,
    user: &Value,
    raw: &str,
) -> Result<Info> {
    let user_id = user
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if user_id.is_empty() {
        bail!("Audius user has no id");
    }
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        format!("yt-dlp-rs/0.6 ({APP_NAME})"),
    );
    let url = format!("{API}/users/{user_id}/tracks?app_name={APP_NAME}&limit=100&sort=date");
    let cookie = extractor.cookie_header_for_url(&url);
    let text = get_text_with_retries(
        &extractor.http,
        &url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching Audius user tracks for {user_id}"))?;
    let v: Value = serde_json::from_str(&text).context("parsing Audius user tracks")?;
    let mut entries = Vec::new();
    if let Some(tracks) = v.get("data").and_then(|d| d.as_array()) {
        for t in tracks {
            if let Ok(mut e) = track_info(extractor, t, raw).await {
                e.playlist_id = Some(user_id.clone());
                entries.push(e);
            }
        }
    }
    let count = entries.len() as i64;
    for (i, e) in entries.iter_mut().enumerate() {
        e.playlist_index = Some((i + 1) as i64);
        e.playlist_count = Some(count);
    }
    let mut info = Info::default();
    info.typ = Some("playlist".to_string());
    info.id = user_id.clone();
    info.channel_id = Some(user_id.clone());
    info.uploader = user
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel = info.uploader.clone();
    info.title = Some(format!(
        "{} (Audius)",
        info.uploader.clone().unwrap_or_else(|| user_id.clone())
    ));
    info.playlist_title = info.title.clone();
    info.playlist_id = Some(user_id);
    info.extractor = Some("audius".to_string());
    info.extractor_key = Some("AudiusUser".to_string());
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    info.playlist_count = Some(count);
    info.entries = entries;
    Ok(info)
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
    fn hosts() {
        assert!(is_audius_host("audius.co"));
        assert!(!is_audius_host("example.com"));
    }
}
