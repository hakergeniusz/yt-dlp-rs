//! Kick extractor: live channels, VODs and clips via the web.kick.com/kick.com APIs.
use super::base_info;
use crate::extractor::parse_hls_variants;
use crate::extractor::player::parse_rfc3339_approx;
use crate::model::{Format, Info, Thumbnail};
use crate::net::{curl_fetch, get_text_with_retries};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq)]
pub enum KickKind {
    Live(String),
    Vod(String),
    Clip(String),
    Videos(String),
    Clips(String),
}

pub fn parse_kind(raw: &str) -> Result<KickKind> {
    let url = url::Url::parse(raw.trim()).with_context(|| format!("invalid Kick URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if !(host == "kick.com" || host.ends_with(".kick.com")) {
        bail!("unsupported Kick URL: {raw}");
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if let Some(clip) = url
        .query_pairs()
        .find(|(k, _)| k == "clip")
        .map(|(_, v)| v.into_owned())
    {
        return Ok(KickKind::Clip(clip));
    }
    if segments.len() >= 3 && segments[1] == "clips" {
        return Ok(KickKind::Clip(segments[2].to_string()));
    }
    if segments.len() >= 3 && segments[1] == "videos" {
        return Ok(KickKind::Vod(segments[2].to_string()));
    }
    if segments.len() == 2 && segments[1] == "videos" {
        return Ok(KickKind::Videos(segments[0].to_string()));
    }
    if segments.len() == 2 && segments[1] == "clips" {
        return Ok(KickKind::Clips(segments[0].to_string()));
    }
    if segments.len() == 1 {
        let reserved = [
            "videos",
            "clips",
            "categories",
            "search",
            "auth",
            "login",
            "signup",
            "settings",
            "subscriptions",
            "following",
            "dashboard",
        ];
        if !reserved.contains(&segments[0].to_ascii_lowercase().as_str()) {
            return Ok(KickKind::Live(segments[0].to_string()));
        }
    }
    bail!("unsupported Kick URL: {raw}")
}

fn api_headers(extractor: &crate::extractor::Extractor) -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert("User-Agent".to_string(), UA.to_string());
    if let Some(c) = extractor
        .jar
        .cookies
        .iter()
        .find(|c| c.name == "session_token" && c.domain.contains("kick"))
    {
        let decoded = percent_encoding::percent_decode_str(&c.value)
            .decode_utf8_lossy()
            .into_owned();
        h.insert("Authorization".to_string(), format!("Bearer {decoded}"));
    }
    h
}

async fn api_get(
    extractor: &crate::extractor::Extractor,
    version: &str,
    path: &str,
) -> Result<Value> {
    let host = if version == "v1" {
        "web.kick.com"
    } else {
        "kick.com"
    };
    let url = format!("https://{host}/api/{version}/{path}");
    let headers = api_headers(extractor);
    let cookie = extractor.cookie_header_for_url(&url);
    let text = match get_text_with_retries(
        &extractor.http,
        &url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => curl_fetch(&url, &headers, None)
            .await
            .ok_or(e)
            .with_context(|| format!("fetching Kick {version}/{path}"))?,
    };
    serde_json::from_str(&text).context("parsing Kick API JSON")
}

async fn api_post_json(
    extractor: &crate::extractor::Extractor,
    version: &str,
    path: &str,
    body: &Value,
) -> Result<Value> {
    let host = if version == "v1" {
        "web.kick.com"
    } else {
        "kick.com"
    };
    let url = format!("https://{host}/api/{version}/{path}");
    let mut headers = api_headers(extractor);
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    let cookie = extractor.cookie_header_for_url(&url);
    let body_text = serde_json::to_string(body)?;
    let mut attempt = 0;
    loop {
        attempt += 1;
        if attempt == 2 {
            // Kick's API rejects rustls fingerprints (403); curl works.
            if let Some(text) = curl_fetch(&url, &headers, Some(&body_text)).await {
                let v: Value = serde_json::from_str(&text).context("parsing Kick API JSON")?;
                if let Some(data) = v.get("data").filter(|d| d.is_object()) {
                    let msg = data
                        .get("details")
                        .and_then(|x| x.as_str())
                        .unwrap_or("Kick API error");
                    bail!("{msg}");
                }
                return Ok(v);
            }
        }
        let mut req = extractor.http.post(&url).body(body_text.clone());
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(c) = &cookie {
            req = req.header("Cookie", c.as_str());
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("POST Kick {version}/{path}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status.is_success() {
            let v: Value = serde_json::from_str(&text).context("parsing Kick API JSON")?;
            if let Some(data) = v.get("data").filter(|d| d.is_object()) {
                let msg = data
                    .get("details")
                    .and_then(|x| x.as_str())
                    .unwrap_or("Kick API error");
                bail!("{msg}");
            }
            return Ok(v);
        }
        if attempt > extractor.opts.retries {
            bail!("Kick API returned HTTP {}", status.as_u16());
        }
        tokio::time::sleep(std::time::Duration::from_millis(400 * attempt as u64)).await;
    }
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    match parse_kind(raw)? {
        KickKind::Live(slug) => extract_live(extractor, &slug, raw).await,
        KickKind::Vod(id) => extract_vod(extractor, &id, raw).await,
        KickKind::Clip(id) => extract_clip(extractor, &id, raw).await,
        KickKind::Videos(slug) => extract_videos_list(extractor, &slug, raw).await,
        KickKind::Clips(slug) => bail!(
            "Kick clip listing ({slug}/clips) is not supported yet; individual clip URLs work"
        ),
    }
}

async fn fetch_master_formats(
    extractor: &crate::extractor::Extractor,
    master_url: &str,
) -> Result<Vec<Format>> {
    let headers = api_headers(extractor);
    let cookie = extractor.cookie_header_for_url(master_url);
    let text = match get_text_with_retries(
        &extractor.http,
        master_url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => curl_fetch(master_url, &headers, None)
            .await
            .ok_or(e)
            .with_context(|| "fetching Kick HLS manifest")?,
    };
    let mut formats = parse_hls_variants(&text, master_url)?;
    for f in &mut formats {
        f.source_preference = Some(50);
    }
    if formats.is_empty() {
        bail!("no formats in Kick manifest");
    }
    Ok(formats)
}

async fn extract_live(
    extractor: &mut crate::extractor::Extractor,
    slug: &str,
    raw: &str,
) -> Result<Info> {
    let data = api_get(extractor, "v2", &format!("channels/{slug}")).await?;
    let livestream = data.get("livestream").filter(|v| v.is_object()).cloned();
    let Some(livestream) = livestream else {
        bail!("Kick channel {slug} is not live");
    };
    let playback_url = data
        .get("playback_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if playback_url.is_empty() {
        bail!("Kick channel {slug} has no playback URL");
    }
    let mut info = base_info(slug, "kick", "Kick");
    info.title = livestream
        .get("session_title")
        .and_then(|v| v.as_str())
        .map(strip_html);
    info.description = data
        .get("user")
        .and_then(|u| u.get("bio"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.uploader = data
        .get("user")
        .and_then(|u| u.get("username"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| Some(slug.to_string()));
    info.channel = info.uploader.clone();
    info.uploader_id = data
        .get("id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string());
    info.channel_id = info.uploader_id.clone();
    info.view_count = livestream.get("viewer_count").and_then(|v| v.as_i64());
    if let Some(c) = livestream
        .get("start_time")
        .and_then(|v| v.as_str())
        .or_else(|| livestream.get("created_at").and_then(|v| v.as_str()))
    {
        set_created(&mut info, c);
    }
    if let Some(cats) = livestream.get("categories").and_then(|v| v.as_array()) {
        info.categories = cats
            .iter()
            .filter_map(|c| {
                c.get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .collect();
    }
    if let Some(thumb) = livestream
        .get("thumbnail")
        .and_then(|t| t.get("url"))
        .and_then(|v| v.as_str())
    {
        info.thumbnails.push(Thumbnail {
            url: thumb.to_string(),
            ..Default::default()
        });
    }
    info.webpage_url = Some(format!("https://kick.com/{slug}"));
    info.original_url = Some(raw.to_string());
    info.is_live = Some(true);
    info.live_status = Some("is_live".to_string());
    info.age_limit = Some(
        if livestream
            .get("is_mature")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            18
        } else {
            0
        },
    );
    info.formats = fetch_master_formats(extractor, &playback_url).await?;
    Ok(info)
}

async fn extract_vod(
    extractor: &mut crate::extractor::Extractor,
    id: &str,
    raw: &str,
) -> Result<Info> {
    let playback = api_post_json(extractor, "v1", &format!("stream/{id}/playback"), &json!({"video_player": {"player": {}}, "video_session": {}, "user_session": {"non_personalised_ads": true}})).await?;
    let creator_id = playback
        .get("video_session")
        .and_then(|s| s.get("creator_id"))
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string());
    let pu = playback.get("playback_url");
    let master_url = pu
        .and_then(|p| p.get("vod"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| pu.and_then(|p| p.get("live")).and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();
    if master_url.is_empty() {
        bail!("Kick VOD {id} has no playback URL (may require a subscription)");
    }
    let mut info = base_info(id, "kick", "KickVOD");
    info.channel_id = creator_id.clone();
    info.uploader_id = creator_id.clone();
    // Metadata from the creator video list when available.
    if let Some(creator) = &creator_id {
        if let Ok(listing) = api_get(extractor, "v1", &format!("channels/{creator}/videos")).await {
            if let Some(item) = listing
                .get("data")
                .and_then(|d| d.as_array())
                .and_then(|a| {
                    a.iter()
                        .find(|v| v.get("id").and_then(|x| x.as_str()) == Some(id))
                })
            {
                fill_vod_meta(&mut info, item);
            }
        }
    }
    if info.title.is_none() {
        info.title = Some(format!("Kick VOD {id}"));
    }
    info.webpage_url = Some(format!("https://kick.com/videos/{id}"));
    info.original_url = Some(raw.to_string());
    if info.is_live.is_none() {
        info.is_live = Some(false);
        info.live_status = Some("not_live".to_string());
    }
    info.formats = fetch_master_formats(extractor, &master_url).await?;
    Ok(info)
}

async fn extract_clip(
    extractor: &mut crate::extractor::Extractor,
    id: &str,
    raw: &str,
) -> Result<Info> {
    let data = api_get(extractor, "v2", &format!("clips/{id}")).await?;
    let clip = data.get("clip").cloned().unwrap_or(data);
    if let Some(msg) = clip.get("message").and_then(|v| v.as_str()) {
        bail!("Kick clip: {msg}");
    }
    let clip_url = ["clip_url", "playback_url", "video_url"]
        .iter()
        .find_map(|k| {
            clip.get(k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();
    if clip_url.is_empty() {
        bail!("Kick clip {id} has no media URL");
    }
    let mut info = base_info(id, "kick", "KickClip");
    info.title = clip
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.duration = clip.get("duration").and_then(|v| v.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    info.view_count = clip
        .get("views")
        .and_then(|v| v.as_i64())
        .or_else(|| clip.get("view_count").and_then(|v| v.as_i64()));
    info.like_count = clip
        .get("likes_count")
        .and_then(|v| v.as_i64())
        .or_else(|| clip.get("likes").and_then(|v| v.as_i64()));
    if let Some(c) = clip
        .get("created_at")
        .and_then(|v| v.as_str())
        .or_else(|| clip.get("started_at").and_then(|v| v.as_str()))
    {
        set_created(&mut info, c);
    }
    info.channel_id = clip
        .get("channel_id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string());
    info.uploader_id = clip
        .get("user_id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string());
    if let Some(thumb) = clip.get("thumbnail_url").and_then(|v| v.as_str()) {
        info.thumbnails.push(Thumbnail {
            url: thumb.to_string(),
            ..Default::default()
        });
    }
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    info.age_limit = Some(
        if clip
            .get("is_mature")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            18
        } else {
            0
        },
    );
    let mut formats = Vec::new();
    if clip_url.contains(".m3u8") {
        formats = fetch_master_formats(extractor, &clip_url).await?;
    } else {
        let mut f = Format::new("clip", ext_from_url(&clip_url));
        f.vcodec = "avc1.640028".to_string();
        f.acodec = "mp4a.40.2".to_string();
        f.url = Some(clip_url.clone());
        formats.push(f);
    }
    info.formats = formats;
    Ok(info)
}

async fn extract_videos_list(
    extractor: &mut crate::extractor::Extractor,
    slug: &str,
    raw: &str,
) -> Result<Info> {
    let channel = api_get(extractor, "v2", &format!("channels/{slug}")).await?;
    let creator_id = channel
        .get("id")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| anyhow::anyhow!("Kick channel {slug} has no id"))?;
    let listing = api_get(extractor, "v1", &format!("channels/{creator_id}/videos")).await?;
    let items = listing
        .get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    let mut entries = Vec::new();
    for item in &items {
        let Some(vid) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let flat_url = format!("https://kick.com/{slug}/videos/{vid}");
        let mut e = base_info(vid, "kick", "KickVOD");
        e.title = item
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        e.webpage_url = Some(flat_url.clone());
        e.original_url = Some(flat_url.clone());
        e.flat_url = Some(flat_url);
        e.is_flat = true;
        entries.push(e);
    }
    let count = entries.len() as i64;
    let mut info = Info::default();
    info.typ = Some("playlist".to_string());
    info.id = slug.to_string();
    info.channel_id = Some(creator_id.to_string());
    info.channel = Some(slug.to_string());
    info.title = Some(format!("{slug} Kick videos"));
    info.playlist_title = info.title.clone();
    info.playlist_id = Some(creator_id.to_string());
    info.extractor = Some("kick".to_string());
    info.extractor_key = Some("KickVideos".to_string());
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    info.playlist_count = Some(count);
    for (i, e) in entries.iter_mut().enumerate() {
        e.playlist_index = Some((i + 1) as i64);
        e.playlist_count = Some(count);
    }
    info.entries = entries;
    Ok(info)
}

fn fill_vod_meta(info: &mut Info, item: &Value) {
    info.title = item
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.description = item
        .get("description")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    info.duration = item.get("duration").and_then(|v| v.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    info.view_count = item
        .get("views")
        .and_then(|v| v.as_i64())
        .or_else(|| item.get("view_count").and_then(|v| v.as_i64()));
    for key in ["created_at", "start_time", "started_at", "published_at"] {
        if let Some(c) = item.get(key).and_then(|v| v.as_str()) {
            set_created(info, c);
            break;
        }
    }
    if let Some(ch) = item.get("channel") {
        info.uploader = ch
            .get("username")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        info.channel = info.uploader.clone();
        info.channel_id = ch
            .get("id")
            .and_then(|v| v.as_i64())
            .map(|i| i.to_string())
            .or_else(|| info.channel_id.clone());
    }
    if let Some(cat) = item
        .get("category")
        .and_then(|c| c.get("name"))
        .and_then(|v| v.as_str())
    {
        info.categories = vec![cat.to_string()];
    }
    if let Some(thumb) = item
        .get("thumbnail")
        .and_then(|v| v.as_str())
        .or_else(|| item.get("thumbnail_url").and_then(|v| v.as_str()))
    {
        info.thumbnails.push(Thumbnail {
            url: thumb.to_string(),
            ..Default::default()
        });
    }
    if item
        .get("is_mature")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        info.age_limit = Some(18);
    }
    let live = item
        .get("is_live")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    info.is_live = Some(live);
    info.live_status = Some(if live {
        "is_live".to_string()
    } else {
        "not_live".to_string()
    });
}

fn set_created(info: &mut Info, created: &str) {
    info.timestamp = parse_rfc3339_approx(created);
    if let Some(ts) = info.timestamp {
        let d = epoch_to_yyyymmdd(ts);
        info.upload_date = Some(d.clone());
        info.release_date = Some(d);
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
}

fn ext_from_url(url: &str) -> String {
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
        "m3u8" => "mp4".into(),
        _ => "mp4".into(),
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
    fn parses_kinds() {
        assert_eq!(
            parse_kind("https://kick.com/xqc/videos/01a0251f-ef48-702d-9289-d66922da0e84").unwrap(),
            KickKind::Vod("01a0251f-ef48-702d-9289-d66922da0e84".into())
        );
        assert_eq!(
            parse_kind("https://kick.com/mxddy?clip=clip_01GYXVB5Y8PWAPWCWMSBCFB05X").unwrap(),
            KickKind::Clip("clip_01GYXVB5Y8PWAPWCWMSBCFB05X".into())
        );
        assert_eq!(
            parse_kind("https://kick.com/xqc").unwrap(),
            KickKind::Live("xqc".into())
        );
        assert_eq!(
            parse_kind("https://kick.com/xqc/videos").unwrap(),
            KickKind::Videos("xqc".into())
        );
    }
}
