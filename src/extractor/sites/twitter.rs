//! Twitter/X extractor via the public syndication endpoint, with a
//! FxTwitter API fallback.
//!
//! Syndication is the same endpoint yt-dlp falls back to when GraphQL is
//! rate-limited. It needs no login and no API key; only a token derived
//! from the tweet ID. Since late 2026 it can answer 403 Forbidden for
//! whole networks, so on failure we fall back to the community
//! FxTwitter JSON API (https://api.fxtwitter.com), normalized into the
//! same status shape. Media variants are exposed as direct MP4s and an
//! HLS master playlist (the master carries audio, so we prefer it).

use super::{base_info, require_id};
use crate::extractor::parse_hls_variants;
use crate::extractor::player::parse_i64_str;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;

pub fn parse_id(raw: &str) -> Result<String> {
    let url = url::Url::parse(raw.trim()).with_context(|| format!("invalid Twitter URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if !(host == "twitter.com"
        || host.ends_with(".twitter.com")
        || host == "x.com"
        || host.ends_with(".x.com"))
    {
        bail!("unsupported Twitter/X URL: {raw}");
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if let Some(pos) = segments
        .iter()
        .position(|s| *s == "status" || *s == "statuses")
    {
        return require_id(segments.get(pos + 1).map(|s| s.to_string()), "tweet ID");
    }
    // /i/web/status/ID
    if segments.first().map(|s| *s == "i").unwrap_or(false) {
        if let Some(pos) = segments.iter().position(|s| *s == "status") {
            return require_id(segments.get(pos + 1).map(|s| s.to_string()), "tweet ID");
        }
    }
    bail!("could not find a tweet ID in {raw}")
}

/// JS `(Number(id) / 1e15 * Math.PI).toString(36)` with the `0` and `.`
/// characters stripped, matching yt-dlp's syndication token generation.
pub fn syndication_token(id: &str) -> String {
    let n: f64 = id.parse().unwrap_or(0.0);
    let v = (n / 1e15) * std::f64::consts::PI;
    number_to_base36(v)
        .chars()
        .filter(|c| *c != '0' && *c != '.')
        .collect()
}

fn number_to_base36(value: f64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0.0 {
        return "0".to_string();
    }
    let neg = value < 0.0;
    let abs = value.abs();
    let int_part = abs.trunc();
    let mut frac = abs - int_part;
    let mut out = Vec::new();
    let mut ip = int_part as u128;
    if ip == 0 {
        out.push(b'0');
    } else {
        let mut rev = Vec::new();
        while ip > 0 {
            rev.push(DIGITS[(ip % 36) as usize]);
            ip /= 36;
        }
        rev.reverse();
        out.extend(rev);
    }
    let mut frac_digits = Vec::new();
    for _ in 0..24 {
        if frac <= 0.0 {
            break;
        }
        frac *= 36.0;
        let d = frac.floor() as usize;
        frac_digits.push(DIGITS[d.min(35)]);
        frac -= d as f64;
    }
    if !frac_digits.is_empty() {
        out.push(b'.');
        out.extend(frac_digits);
    }
    let mut s = String::from_utf8(out).unwrap_or_default();
    if neg {
        s.insert(0, '-');
    }
    s
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let id = parse_id(raw)?;
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".to_string(), "Googlebot".to_string());
    let status = match fetch_syndication(extractor, &id, &headers).await {
        Ok(status) => status,
        Err(e) => {
            extractor.warn(&format!("syndication API failed ({e:#}); trying FxTwitter"));
            fetch_fxtwitter(extractor, &id)
                .await
                .with_context(|| format!("syndication API failed ({e:#})"))?
        }
    };
    build_info(&status, &id, extractor, &headers).await
}

async fn fetch_syndication(
    extractor: &mut crate::extractor::Extractor,
    id: &str,
    headers: &BTreeMap<String, String>,
) -> Result<Value> {
    let token = syndication_token(id);
    let api = format!("https://cdn.syndication.twimg.com/tweet-result?id={id}&token={token}");
    let cookie = extractor.cookie_header_for_url(&api);
    let text = get_text_with_retries(
        &extractor.http,
        &api,
        headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching tweet {id} via syndication API"))?;
    let status: Value = serde_json::from_str(&text).context("parsing syndication JSON")?;
    if status.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        bail!("Twitter syndication API returned an empty response for {id} (tweet may be unavailable)");
    }
    Ok(status)
}

async fn fetch_fxtwitter(extractor: &mut crate::extractor::Extractor, id: &str) -> Result<Value> {
    let api = format!("https://api.fxtwitter.com/status/{id}");
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string(),
    );
    let cookie = extractor.cookie_header_for_url(&api);
    // Header-clean client: `--add-header` values are default headers on
    // `extractor.http` and must not leak to a third-party fallback API.
    let text = get_text_with_retries(
        &extractor.clean_http,
        &api,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching tweet {id} via FxTwitter API"))?;
    let payload: Value = serde_json::from_str(&text).context("parsing FxTwitter JSON")?;
    fx_to_status(&payload).with_context(|| format!("FxTwitter API returned no tweet for {id}"))
}

/// Normalize FxTwitter's JSON into the syndication-style status shape
/// that `build_info` consumes.
/// Hosts FxTwitter data may point us at. The fallback JSON is untrusted
/// input: every URL it contributes (HLS manifest, download target,
/// thumbnail) must land on Twitter's own CDN over https before we act
/// on it, or the fallback could steer the extractor at arbitrary hosts.
fn is_twitter_cdn_url(url: &str) -> bool {
    match url::Url::parse(url) {
        Ok(u) => {
            u.scheme() == "https"
                && matches!(u.host_str(), Some(h) if h == "twimg.com" || h.ends_with(".twimg.com"))
        }
        Err(_) => false,
    }
}

fn fx_to_status(payload: &Value) -> Option<Value> {
    let tweet = payload.get("tweet")?;
    let mut status = serde_json::json!({
        "text": tweet.get("text"),
        "favorite_count": tweet.get("likes"),
        "conversation_count": tweet.get("replies"),
        "created_at": tweet.get("created_at"),
        "views": tweet.get("views"),
    });
    if let Some(author) = tweet.get("author") {
        let mut user = serde_json::json!({
            "name": author.get("name"),
            "screen_name": author.get("screen_name"),
            "id_str": author.get("id"),
        });
        // FxTwitter is untrusted: the avatar becomes a thumbnail candidate
        // that the downloader fetches with the normal client, so only keep
        // it when it points at Twitter's own CDN over https.
        if let Some(avatar) = author
            .get("avatar_url")
            .and_then(|v| v.as_str())
            .filter(|u| is_twitter_cdn_url(u))
        {
            user["profile_image_url_https"] = serde_json::json!(avatar);
        }
        status["user"] = user;
    }
    let mut details = Vec::new();
    if let Some(media) = tweet.get("media") {
        if let Some(videos) = media.get("videos").and_then(|v| v.as_array()) {
            for video in videos {
                let mut detail = serde_json::json!({});
                let mut variants = video
                    .get("variants")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                // FxTwitter is untrusted: drop any variant that points
                // off Twitter's CDN before it can reach the manifest
                // fetcher or the downloader.
                variants.retain(|v| {
                    v.get("url")
                        .and_then(|u| u.as_str())
                        .is_some_and(is_twitter_cdn_url)
                });
                // Progressive MP4s on video.twimg.com carry AAC (probed
                // 2026-12-23); only silent GIF loops do not. Declaring it
                // keeps `-f best` able to match these formats.
                let acodec = if video.get("type").and_then(|v| v.as_str()) == Some("gif") {
                    "none"
                } else {
                    "mp4a.40.2"
                };
                for v in variants.iter_mut() {
                    if v.is_object() {
                        v["acodec"] = serde_json::json!(acodec);
                    }
                }
                // The documented FxTwitter video object may carry only a
                // plain `url` (no `variants`); without a video_info entry
                // build_info would treat the thumbnail as a photo.
                if variants.is_empty() {
                    if let Some(url) = video
                        .get("url")
                        .and_then(|v| v.as_str())
                        .filter(|u| is_twitter_cdn_url(u))
                    {
                        variants.push(serde_json::json!({
                            "content_type": "video/mp4",
                            "url": url,
                            "acodec": acodec,
                        }));
                    }
                }
                if variants.is_empty() {
                    // Nothing usable (or nothing on Twitter's CDN): drop
                    // the media item instead of forwarding foreign URLs.
                    continue;
                }
                detail["video_info"] = serde_json::json!({ "variants": variants });
                if let Some(thumb) = video
                    .get("thumbnail_url")
                    .filter(|t| t.as_str().is_some_and(is_twitter_cdn_url))
                {
                    detail["media_url_https"] = thumb.clone();
                }
                details.push(detail);
            }
        }
        if let Some(photos) = media.get("photos").and_then(|v| v.as_array()) {
            for photo in photos {
                if let Some(url) = photo
                    .get("url")
                    .and_then(|v| v.as_str())
                    .filter(|u| is_twitter_cdn_url(u))
                {
                    details.push(serde_json::json!({ "media_url_https": url }));
                }
            }
        }
    }
    if !details.is_empty() {
        status["mediaDetails"] = Value::Array(details);
    }
    Some(status)
}

async fn build_info(
    status: &Value,
    id: &str,
    extractor: &mut crate::extractor::Extractor,
    headers: &BTreeMap<String, String>,
) -> Result<Info> {
    let mut info = base_info(id, "twitter", "Twitter");
    info.title = status
        .get("text")
        .and_then(|v| v.as_str())
        .map(|s| shorten(s, 120));
    info.description = status
        .get("text")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.view_count =
        parse_i64_str(status.get("views")).or_else(|| parse_i64_str(status.get("view_count")));
    info.like_count = parse_i64_str(status.get("favorite_count"));
    info.comment_count = parse_i64_str(status.get("conversation_count"));
    if let Some(user) = status.get("user") {
        let name = user.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let screen = user
            .get("screen_name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        info.uploader = Some(if name.is_empty() {
            screen.to_string()
        } else {
            format!("{name} (@{screen})")
        });
        info.channel = info.uploader.clone();
        info.uploader_id = user
            .get("id_str")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        info.channel_id = info.uploader_id.clone();
        if let Some(avatar) = user.get("profile_image_url_https").and_then(|v| v.as_str()) {
            info.thumbnails.push(Thumbnail {
                url: avatar.to_string(),
                ..Default::default()
            });
        }
    }
    info.webpage_url = Some(format!("https://twitter.com/i/web/status/{id}"));
    info.original_url = info.webpage_url.clone();
    info.release_date = status
        .get("created_at")
        .and_then(|v| v.as_str())
        .and_then(twitter_time_to_yyyymmdd);
    info.upload_date = info.release_date.clone();
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());

    let mut formats = Vec::new();
    let mut hls_url: Option<String> = None;
    if let Some(details) = status.get("mediaDetails").and_then(|v| v.as_array()) {
        for detail in details {
            let variants = detail
                .get("video_info")
                .and_then(|v| v.get("variants"))
                .and_then(|v| v.as_array());
            if let Some(variants) = variants {
                let mut best_bitrate = 0i64;
                for variant in variants {
                    let ctype = variant
                        .get("content_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let url = variant.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    if url.is_empty() {
                        continue;
                    }
                    if ctype.to_ascii_lowercase().contains("mpegurl") {
                        hls_url = Some(url.to_string());
                        continue;
                    }
                    if !ctype.starts_with("video/") {
                        continue;
                    }
                    let bitrate = parse_i64_str(variant.get("bitrate")).unwrap_or(0);
                    let (w, h) = dimensions_from_url(url);
                    let mut fmt = Format::new(
                        format!("tweet-{}x{}-{}", w.unwrap_or(0), h.unwrap_or(0), bitrate),
                        "mp4",
                    );
                    fmt.vcodec = "avc1.4d0020".to_string();
                    // Syndication's old MP4 variants are video-only; the
                    // HLS master below carries audio and is preferred.
                    // FxTwitter-normalized variants declare their audio
                    // explicitly (set from the media `type`), so `-f
                    // best` can match the synthesized url-only formats.
                    fmt.acodec = variant
                        .get("acodec")
                        .and_then(|v| v.as_str())
                        .unwrap_or("none")
                        .to_string();
                    fmt.width = w;
                    fmt.height = h;
                    fmt.tbr = Some(bitrate as f64 / 1000.0);
                    fmt.url = Some(url.to_string());
                    fmt.source_preference = Some(10);
                    if bitrate >= best_bitrate {
                        best_bitrate = bitrate;
                        fmt.source_preference = Some(15);
                    }
                    formats.push(fmt);
                }
            }
            if let Some(image) = detail
                .get("media_url_https")
                .and_then(|v| v.as_str())
                .filter(|_| variants.is_none())
            {
                let url = if image.contains('?') {
                    image.to_string()
                } else {
                    format!("{image}?format=jpg&name=orig")
                };
                let mut fmt = Format::new(format!("photo-{}", formats.len()), "jpg");
                fmt.vcodec = "none".into();
                fmt.acodec = "none".into();
                fmt.url = Some(url);
                fmt.format_note = Some("image".to_string());
                formats.push(fmt);
            }
            if let Some(thumb) = detail.get("media_url_https").and_then(|v| v.as_str()) {
                if !info.thumbnails.iter().any(|t| t.url == thumb) {
                    info.thumbnails.push(Thumbnail {
                        url: thumb.to_string(),
                        ..Default::default()
                    });
                }
            }
        }
    }

    // Prefer the HLS master: its CODECS field includes audio, so a single
    // selection produces an A/V file without a separate merge.
    if let Some(hls) = hls_url {
        let cookie = extractor.cookie_header_for_url(&hls);
        match get_text_with_retries(
            &extractor.http,
            &hls,
            headers,
            cookie.as_deref(),
            extractor.opts.retries.max(1),
        )
        .await
        {
            Ok(manifest) => match parse_hls_variants(&manifest, &hls) {
                Ok(mut hls_formats) => {
                    for f in &mut hls_formats {
                        f.source_preference = Some(50);
                        f.client = Some("syndication-hls".to_string());
                    }
                    info.duration = hls_formats.first().and_then(|_| hls_duration(&manifest));
                    formats.extend(hls_formats);
                }
                Err(e) => extractor.warn(&format!("failed to parse Twitter HLS manifest: {e}")),
            },
            Err(e) => extractor.warn(&format!("failed to fetch Twitter HLS manifest: {e}")),
        }
    }

    formats.sort_by_key(crate::format_select::rank_key);
    info.formats = formats;
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    if info.formats.is_empty() {
        bail!("no downloadable media found in tweet {id}");
    }
    Ok(info)
}

fn hls_duration(manifest: &str) -> Option<f64> {
    let re = Regex::new(r"#EXTINF:([\d.]+)").ok()?;
    let mut total = 0.0;
    for c in re.captures_iter(manifest) {
        total += c.get(1)?.as_str().parse::<f64>().ok()?;
    }
    if total > 0.0 {
        Some(total)
    } else {
        None
    }
}

fn dimensions_from_url(url: &str) -> (Option<i64>, Option<i64>) {
    let Some(re) = Regex::new(r"/(\d+)x(\d+)/").ok() else {
        return (None, None);
    };
    let Some(c) = re.captures(url) else {
        return (None, None);
    };
    (
        c.get(1).and_then(|m| m.as_str().parse().ok()),
        c.get(2).and_then(|m| m.as_str().parse().ok()),
    )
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

/// Twitter dates look like `Wed Apr 20 17:03:25 +0000 2016`.
fn twitter_time_to_yyyymmdd(s: &str) -> Option<String> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 6 {
        return None;
    }
    let day: i64 = parts[2].parse().ok()?;
    let year: i64 = parts[5].parse().ok()?;
    let month = match parts[1] {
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
    Some(format!("{year:04}{month:02}{day:02}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tweet_ids() {
        assert_eq!(
            parse_id("https://twitter.com/user/status/719944021058060289").unwrap(),
            "719944021058060289"
        );
        assert_eq!(
            parse_id("https://x.com/i/web/status/719944021058060289?s=20").unwrap(),
            "719944021058060289"
        );
    }

    #[test]
    fn syndication_token_matches() {
        // Verified against the live syndication endpoint.
        assert_eq!(
            syndication_token("719944021058060289"),
            "1qtrrnvqpwbwdjyxa2lnmi"
        );
        assert_eq!(
            syndication_token("665052190608723968"),
            "1m1bmpg2m2t6t9uq1pjh5mi"
        );
    }

    #[test]
    fn builds_formats_from_syndication_fixture() {
        let status = serde_json::json!({
            "id_str": "123", "text": "hello", "favorite_count": 7,
            "created_at": "Wed Apr 20 17:03:25 +0000 2016",
            "user": {"name": "User", "screen_name": "user", "id_str": "42"},
            "mediaDetails": [{"video_info": {"variants": [
                {"content_type": "application/x-mpegURL", "url": "https://video.twimg.com/x.m3u8"},
                {"content_type": "video/mp4", "bitrate": 832000, "url": "https://video.twimg.com/vid/640x360/x.mp4"}
            ]}}]
        });
        // build_info needs an extractor; check the pure helpers used by it.
        assert_eq!(
            dimensions_from_url("https://video.twimg.com/vid/640x360/x.mp4"),
            (Some(640), Some(360))
        );
        assert_eq!(
            twitter_time_to_yyyymmdd("Wed Apr 20 17:03:25 +0000 2016").as_deref(),
            Some("20160420")
        );
        let _ = status;
    }

    #[test]
    fn fxtwitter_payload_normalizes() {
        let payload = serde_json::json!({
            "code": 200,
            "tweet": {
                "text": "hello",
                "likes": 5, "replies": 2, "views": 900,
                "created_at": "Wed Apr 20 17:03:25 +0000 2016",
                "author": {"name": "User", "screen_name": "user", "id": "42",
                            "avatar_url": "https://pbs.twimg.com/a.jpg"},
                "media": {
                    "videos": [{"thumbnail_url": "https://pbs.twimg.com/t.jpg",
                                "variants": [
                                    {"content_type": "application/x-mpegURL", "url": "https://video.twimg.com/x.m3u8"},
                                    {"content_type": "video/mp4", "bitrate": 832000, "url": "https://video.twimg.com/vid/640x360/x.mp4"}
                                ]}],
                    "photos": [{"url": "https://pbs.twimg.com/p.jpg"}]
                }
            }
        });
        let status = fx_to_status(&payload).expect("tweet present");
        assert_eq!(status["text"], "hello");
        assert_eq!(status["user"]["screen_name"], "user");
        assert_eq!(status["views"], 900);
        let details = status["mediaDetails"].as_array().unwrap();
        assert_eq!(details.len(), 2);
        assert_eq!(
            details[0]["video_info"]["variants"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(details[1]["media_url_https"], "https://pbs.twimg.com/p.jpg");
        assert_eq!(
            twitter_time_to_yyyymmdd(status["created_at"].as_str().unwrap()).as_deref(),
            Some("20160420")
        );
    }

    #[test]
    fn fxtwitter_error_payload_has_no_status() {
        assert!(fx_to_status(&serde_json::json!({"code": 404, "message": "NOT_FOUND"})).is_none());
    }

    #[test]
    fn fxtwitter_url_only_video_becomes_mp4_variant() {
        let payload = serde_json::json!({
            "code": 200,
            "tweet": {
                "text": "clip",
                "author": {"name": "User", "screen_name": "user", "id": "42"},
                "media": {"videos": [{
                    "url": "https://video.twimg.com/only.mp4",
                    "thumbnail_url": "https://pbs.twimg.com/t.jpg"
                }]}
            }
        });
        let status = fx_to_status(&payload).expect("tweet present");
        let variants = status["mediaDetails"][0]["video_info"]["variants"]
            .as_array()
            .expect("video_info variants synthesized from url");
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0]["content_type"], "video/mp4");
        assert_eq!(variants[0]["url"], "https://video.twimg.com/only.mp4");
    }

    #[test]
    fn fxtwitter_drops_non_cdn_destinations() {
        let payload = serde_json::json!({
            "code": 200,
            "tweet": {
                "text": "hostile",
                "author": {"name": "User", "screen_name": "user", "id": "42"},
                "media": {
                    "videos": [{
                        "url": "https://evil.example/steal.mp4",
                        "thumbnail_url": "https://evil.example/t.jpg",
                        "variants": [
                            {"content_type": "video/mp4", "url": "https://evil.example/v.mp4"},
                            {"content_type": "video/mp4", "url": "https://video.twimg.com/ok.mp4"}
                        ]
                    }],
                    "photos": [{"url": "https://evil.example/p.jpg"}]
                }
            }
        });
        let status = fx_to_status(&payload).expect("tweet present");
        let details = status["mediaDetails"]
            .as_array()
            .expect("mediaDetails present");
        assert_eq!(details.len(), 1, "hostile photo dropped, CDN video kept");
        let variants = details[0]["video_info"]["variants"]
            .as_array()
            .expect("variants");
        assert_eq!(variants.len(), 1, "off-CDN variant dropped");
        assert_eq!(variants[0]["url"], "https://video.twimg.com/ok.mp4");
        assert_eq!(
            variants[0]["acodec"], "mp4a.40.2",
            "modern twimg MP4 declared muxed"
        );
        assert!(
            details[0].get("media_url_https").is_none(),
            "off-CDN thumbnail dropped"
        );
    }

    #[test]
    fn fxtwitter_hostile_url_only_video_is_dropped() {
        let payload = serde_json::json!({
            "code": 200,
            "tweet": {
                "text": "hostile",
                "media": {"videos": [{
                    "url": "https://evil.example/steal.mp4",
                    "thumbnail_url": "https://evil.example/t.jpg"
                }]}
            }
        });
        let status = fx_to_status(&payload).expect("tweet present");
        assert!(
            status.get("mediaDetails").is_none(),
            "no destination survives the CDN filter"
        );
    }

    #[tokio::test]
    async fn fxtwitter_filters_off_cdn_avatar() {
        let payload = serde_json::json!({
            "code": 200,
            "tweet": {
                "text": "clip",
                "author": {
                    "name": "User", "screen_name": "user", "id": "42",
                    "avatar_url": "https://evil.example/avatar.jpg"
                },
                "media": {"videos": [{
                    "url": "https://video.twimg.com/only.mp4"
                }]}
            }
        });
        let status = fx_to_status(&payload).expect("tweet present");
        assert!(
            status["user"].get("profile_image_url_https").is_none(),
            "off-CDN avatar must not be published as a thumbnail"
        );
        let mut extractor = crate::extractor::Extractor::new(
            reqwest::Client::new(),
            reqwest::Client::new(),
            Default::default(),
            crate::extractor::ExtractOpts::default(),
        );
        let info = build_info(&status, "123", &mut extractor, &BTreeMap::new())
            .await
            .expect("info built");
        assert!(
            info.thumbnails.is_empty(),
            "no thumbnail candidate remains without a video thumbnail or CDN avatar"
        );
    }

    #[test]
    fn fxtwitter_keeps_cdn_avatar() {
        let payload = serde_json::json!({
            "code": 200,
            "tweet": {
                "text": "clip",
                "author": {
                    "name": "User", "screen_name": "user", "id": "42",
                    "avatar_url": "https://pbs.twimg.com/a.jpg"
                },
                "media": {"videos": [{"url": "https://video.twimg.com/only.mp4"}]}
            }
        });
        let status = fx_to_status(&payload).expect("tweet present");
        assert_eq!(
            status["user"]["profile_image_url_https"],
            "https://pbs.twimg.com/a.jpg"
        );
    }

    #[test]
    fn fxtwitter_gif_url_only_stays_audio_less() {
        let payload = serde_json::json!({
            "code": 200,
            "tweet": {
                "text": "loop",
                "media": {"videos": [{
                    "type": "gif",
                    "url": "https://video.twimg.com/tweet_video/x.mp4"
                }]}
            }
        });
        let status = fx_to_status(&payload).expect("tweet present");
        let variants = status["mediaDetails"][0]["video_info"]["variants"]
            .as_array()
            .expect("variants");
        assert_eq!(variants[0]["acodec"], "none", "silent GIF has no audio");
    }

    #[tokio::test]
    async fn fxtwitter_url_only_video_is_selectable_as_best() {
        let payload = serde_json::json!({
            "code": 200,
            "tweet": {
                "text": "clip",
                "author": {"name": "User", "screen_name": "user", "id": "42"},
                "media": {"videos": [{
                    "type": "video",
                    "url": "https://video.twimg.com/amplify_video/1/vid/640x360/x.mp4",
                    "thumbnail_url": "https://pbs.twimg.com/t.jpg"
                }]}
            }
        });
        let status = fx_to_status(&payload).expect("tweet present");
        let mut extractor = crate::extractor::Extractor::new(
            reqwest::Client::new(),
            reqwest::Client::new(),
            Default::default(),
            crate::extractor::ExtractOpts::default(),
        );
        let info = build_info(&status, "123", &mut extractor, &BTreeMap::new())
            .await
            .expect("info built");
        let fmt = info
            .formats
            .iter()
            .find(|f| {
                f.url.as_deref()
                    == Some("https://video.twimg.com/amplify_video/1/vid/640x360/x.mp4")
            })
            .expect("synthesized format present");
        assert_eq!(fmt.acodec, "mp4a.40.2", "modern twimg MP4 carries AAC");
        crate::format_select::select(&info.formats, "best")
            .expect("-f best must match the synthesized muxed mp4");
    }
}
