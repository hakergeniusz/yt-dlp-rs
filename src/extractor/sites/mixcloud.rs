//! Mixcloud extractor via the public GraphQL API (XOR-obfuscated stream URLs).
use super::base_info;
use crate::extractor::parse_hls_variants;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::Value;
use std::collections::BTreeMap;

const GQL: &str = "https://app.mixcloud.com/graphql";
const DECRYPTION_KEY: &[u8] = b"IFYOUWANTTHEARTISTSTOGETPAIDDONOTDOWNLOADFROMMIXCLOUD";

pub fn is_mixcloud_host(host: &str) -> bool {
    host == "mixcloud.com" || host.ends_with(".mixcloud.com")
}

pub fn parse_cloudcast(raw: &str) -> Result<(String, String)> {
    let url =
        url::Url::parse(raw.trim()).with_context(|| format!("invalid Mixcloud URL: {raw}"))?;
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() >= 2 {
        let (user, slug) = (segments[0].to_string(), segments[1].to_string());
        let reserved = [
            "stream",
            "uploads",
            "favorites",
            "listens",
            "playlists",
            "discover",
            "search",
            "login",
            "signup",
            "settings",
            "notifications",
        ];
        if !reserved.contains(&user.as_str()) {
            return Ok((user, slug));
        }
    }
    bail!("could not find a Mixcloud cloudcast in {raw}")
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let (username, slug) = parse_cloudcast(raw)?;
    let query = format!(
        r#"{{ cloudcastLookup(lookup: {{username: "{username}", slug: "{slug}"}}) {{ audioLength description favorites {{ totalCount }} featuringArtistList name owner {{ displayName url username }} picture(width: 1024, height: 1024) {{ url }} plays publishDate reposts {{ totalCount }} streamInfo {{ dashUrl hlsUrl url }} tags {{ tag {{ name }} }} restrictedReason id }} }}"#
    );
    let api = format!(
        "{GQL}?query={}",
        percent_encoding::utf8_percent_encode(&query, percent_encoding::NON_ALPHANUMERIC)
    );
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36"
            .to_string(),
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
    .with_context(|| format!("fetching Mixcloud cloudcast {username}/{slug}"))?;
    let v: Value = serde_json::from_str(&text).context("parsing Mixcloud GraphQL JSON")?;
    let cloudcast = v
        .get("data")
        .and_then(|d| d.get("cloudcastLookup"))
        .cloned();
    let Some(cloudcast) = cloudcast.filter(|c| !c.is_null()) else {
        let msg = v
            .get("errors")
            .and_then(|e| e.as_array())
            .and_then(|a| a.first())
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("not found");
        bail!("Mixcloud cloudcast not found: {msg}");
    };
    build_info(extractor, &cloudcast, raw, &headers).await
}

pub fn xor_decrypt_stream_url(encoded_b64: &str) -> Option<String> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded_b64)
        .ok()?;
    let plain: Vec<u8> = decoded
        .iter()
        .zip(DECRYPTION_KEY.iter().cycle())
        .map(|(c, k)| c ^ k)
        .collect();
    let s = String::from_utf8_lossy(&plain).trim().to_string();
    if s.starts_with("http") {
        Some(s)
    } else {
        None
    }
}

pub async fn build_info(
    extractor: &mut crate::extractor::Extractor,
    cloudcast: &Value,
    raw: &str,
    headers: &BTreeMap<String, String>,
) -> Result<Info> {
    if let Some(reason) = cloudcast
        .get("restrictedReason")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        bail!("Mixcloud track is restricted: {reason}");
    }
    let track_key = cloudcast
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut info = base_info(
        if track_key.is_empty() {
            "mixcloud".to_string()
        } else {
            slug_id(raw)
        },
        "mixcloud",
        "Mixcloud",
    );
    info.id = track_key.clone();
    info.title = cloudcast
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.description = cloudcast
        .get("description")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    info.duration = cloudcast.get("audioLength").and_then(|v| v.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    info.view_count = cloudcast.get("plays").and_then(|v| v.as_i64());
    info.like_count = cloudcast
        .get("favorites")
        .and_then(|f| f.get("totalCount"))
        .and_then(|v| v.as_i64());
    info.uploader = cloudcast
        .get("owner")
        .and_then(|o| o.get("displayName"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            cloudcast
                .get("owner")
                .and_then(|o| o.get("username"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
    info.channel = info.uploader.clone();
    if let Some(u) = cloudcast
        .get("owner")
        .and_then(|o| o.get("url"))
        .and_then(|v| v.as_str())
    {
        info.uploader_url = Some(u.to_string());
        info.channel_url = Some(u.to_string());
    }
    if let Some(tags) = cloudcast.get("tags").and_then(|v| v.as_array()) {
        info.tags = tags
            .iter()
            .filter_map(|t| {
                t.get("tag")
                    .and_then(|x| x.get("name"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .collect();
    }
    if let Some(date) = cloudcast.get("publishDate").and_then(|v| v.as_str()) {
        info.timestamp = crate::extractor::player::parse_rfc3339_approx(date);
        if let Some(ts) = info.timestamp {
            let d = epoch_to_yyyymmdd(ts);
            info.upload_date = Some(d.clone());
            info.release_date = Some(d);
        }
    }
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(pic) = cloudcast
        .get("picture")
        .and_then(|p| p.get("url"))
        .and_then(|v| v.as_str())
    {
        info.thumbnails.push(Thumbnail {
            url: pic.to_string(),
            ..Default::default()
        });
    }
    let stream_info = cloudcast.get("streamInfo").cloned().unwrap_or(Value::Null);
    let mut formats = Vec::new();
    if let Some(hls_enc) = stream_info.get("hlsUrl").and_then(|v| v.as_str()) {
        if let Some(manifest_url) = xor_decrypt_stream_url(hls_enc) {
            let cookie = extractor.cookie_header_for_url(&manifest_url);
            match get_text_with_retries(
                &extractor.http,
                &manifest_url,
                headers,
                cookie.as_deref(),
                extractor.opts.retries.max(1),
            )
            .await
            {
                Ok(manifest) => match parse_hls_variants(&manifest, &manifest_url) {
                    Ok(mut fs) => {
                        for f in &mut fs {
                            f.source_preference = Some(50);
                        }
                        formats.append(&mut fs);
                    }
                    Err(e) => extractor.warn(&format!("failed to parse Mixcloud HLS: {e}")),
                },
                Err(e) => extractor.warn(&format!("failed to fetch Mixcloud HLS: {e}")),
            }
        }
    }
    if let Some(dash_enc) = stream_info.get("dashUrl").and_then(|v| v.as_str()) {
        if let Some(mpd_url) = xor_decrypt_stream_url(dash_enc) {
            let cookie = extractor.cookie_header_for_url(&mpd_url);
            match get_text_with_retries(
                &extractor.http,
                &mpd_url,
                headers,
                cookie.as_deref(),
                extractor.opts.retries.max(1),
            )
            .await
            {
                Ok(mpd) => formats.extend(crate::extractor::dash::parse_mpd_formats(
                    &mpd, &mpd_url, 45,
                )),
                Err(e) => extractor.warn(&format!("failed to fetch Mixcloud DASH: {e}")),
            }
        }
    }
    if let Some(http_enc) = stream_info.get("url").and_then(|v| v.as_str()) {
        if let Some(direct) = xor_decrypt_stream_url(http_enc) {
            let mut f = Format::new("http", ext_from_url(&direct));
            f.vcodec = "none".to_string();
            f.acodec = if f.ext == "m4a" {
                "mp4a.40.2".to_string()
            } else {
                "mp3".to_string()
            };
            f.url = Some(direct);
            f.source_preference = Some(60);
            formats.push(f);
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!(
            "no streams available for Mixcloud cloudcast (may require login or be geo-restricted)"
        );
    }
    info.formats = formats;
    Ok(info)
}

fn slug_id(raw: &str) -> String {
    let Ok((user, slug)) = parse_cloudcast(raw) else {
        return "mixcloud".to_string();
    };
    format!("{user}_{slug}")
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
        "m4a" => "m4a".into(),
        "mp3" => "mp3".into(),
        "aac" => "m4a".into(),
        _ => "m4a".into(),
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
    fn parses_cloudcasts() {
        assert_eq!(
            parse_cloudcast("https://www.mixcloud.com/dholbach/cryptkeeper/").unwrap(),
            ("dholbach".to_string(), "cryptkeeper".to_string())
        );
    }
    #[test]
    fn xor_roundtrip() {
        // Encrypt a dummy URL with the same scheme and confirm decryption.
        use base64::Engine as _;
        let plain = "https://stream.example.com/audio.m4a";
        let enc: Vec<u8> = plain
            .bytes()
            .zip(DECRYPTION_KEY.iter().cycle())
            .map(|(c, k)| c ^ k)
            .collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&enc);
        assert_eq!(xor_decrypt_stream_url(&b64).as_deref(), Some(plain));
    }
}
