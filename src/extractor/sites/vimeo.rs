//! Vimeo extractor via the player config JSON.
use super::base_info;
use crate::extractor::dash::parse_mpd_formats;
use crate::extractor::parse_hls_variants;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

pub fn parse_id(raw: &str) -> Result<String> {
    let url = url::Url::parse(raw.trim()).with_context(|| format!("invalid Vimeo URL: {raw}"))?;
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    for seg in segments.iter().rev() {
        if !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()) {
            return Ok(seg.to_string());
        }
    }
    bail!("could not find a Vimeo video ID in {raw}")
}

fn parse_hash(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    url.query_pairs()
        .find(|(k, _)| k == "h")
        .map(|(_, v)| v.into_owned())
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let id = parse_id(raw)?;
    let mut config_url = format!("https://player.vimeo.com/video/{id}/config");
    if let Some(h) = parse_hash(raw) {
        config_url.push_str(&format!("?h={h}"));
    }
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36"
            .to_string(),
    );
    headers.insert("Referer".to_string(), format!("https://vimeo.com/{id}"));
    let cookie = extractor.cookie_header_for_url(&config_url);
    let text = get_text_with_retries(
        &extractor.http,
        &config_url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching Vimeo config for {id}"))?;
    let config: Value = serde_json::from_str(&text).context("parsing Vimeo config")?;
    build_info(extractor, &config, &id, raw, &headers).await
}

pub async fn build_info(
    extractor: &mut crate::extractor::Extractor,
    config: &Value,
    id: &str,
    raw: &str,
    headers: &BTreeMap<String, String>,
) -> Result<Info> {
    let video = config.get("video").cloned().unwrap_or(Value::Null);
    if video.get("title").is_none() && config.get("request").is_none() {
        bail!("Vimeo video {id} is unavailable or private");
    }
    let mut info = base_info(id, "vimeo", "Vimeo");
    info.title = video
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.description = video
        .get("description")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    info.duration = video.get("duration").and_then(|v| v.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    if let Some(user) = video.get("user") {
        info.uploader = user
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        info.channel = info.uploader.clone();
        info.uploader_id = user
            .get("id")
            .and_then(|v| v.as_i64())
            .map(|i| i.to_string())
            .or_else(|| {
                user.get("uri")
                    .and_then(|v| v.as_str())
                    .map(|s| s.rsplit('/').next().unwrap_or(s).to_string())
            });
        info.channel_id = info.uploader_id.clone();
        if let Some(u) = user.get("url").and_then(|v| v.as_str()) {
            info.uploader_url = Some(u.to_string());
            info.channel_url = Some(u.to_string());
        }
    }
    info.webpage_url = Some(format!("https://vimeo.com/{id}"));
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(base) = video
        .get("thumbs")
        .and_then(|t| t.get("base"))
        .and_then(|v| v.as_str())
    {
        info.thumbnails.push(Thumbnail {
            url: base.to_string(),
            width: video.get("width").and_then(|v| v.as_i64()),
            height: video.get("height").and_then(|v| v.as_i64()),
            ..Default::default()
        });
    }
    let files = config
        .get("request")
        .and_then(|r| r.get("files"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut formats = Vec::new();
    if let Some(prog) = files.get("progressive").and_then(|v| v.as_array()) {
        for entry in prog {
            let url = entry.get("url").and_then(|v| v.as_str()).unwrap_or("");
            if url.is_empty() {
                continue;
            }
            let quality = entry.get("quality").and_then(|v| v.as_str()).unwrap_or("");
            let mut f = Format::new(
                if quality.is_empty() {
                    "progressive".to_string()
                } else {
                    quality.to_string()
                },
                "mp4",
            );
            f.vcodec = "avc1.640028".to_string();
            f.acodec = "mp4a.40.2".to_string();
            f.width = entry.get("width").and_then(|v| v.as_i64());
            f.height = entry.get("height").and_then(|v| v.as_i64());
            f.fps = entry.get("fps").and_then(|v| v.as_f64());
            f.url = Some(url.to_string());
            f.source_preference = Some(50);
            formats.push(f);
        }
    }
    if let Some(hls_url) = first_cdn_url(&files, "hls") {
        let cookie = extractor.cookie_header_for_url(&hls_url);
        match get_text_with_retries(
            &extractor.http,
            &hls_url,
            headers,
            cookie.as_deref(),
            extractor.opts.retries.max(1),
        )
        .await
        {
            Ok(manifest) => match parse_hls_variants(&manifest, &hls_url) {
                Ok(mut fs) => {
                    for f in &mut fs {
                        f.source_preference = Some(40);
                    }
                    formats.append(&mut fs);
                }
                Err(e) => extractor.warn(&format!("failed to parse Vimeo HLS: {e}")),
            },
            Err(e) => extractor.warn(&format!("failed to fetch Vimeo HLS: {e}")),
        }
    }
    if let Some(dash_url) = first_cdn_url(&files, "dash") {
        let cookie = extractor.cookie_header_for_url(&dash_url);
        match get_text_with_retries(
            &extractor.http,
            &dash_url,
            headers,
            cookie.as_deref(),
            extractor.opts.retries.max(1),
        )
        .await
        {
            Ok(mpd) => formats.extend(parse_mpd_formats(&mpd, &dash_url, 45)),
            Err(e) => extractor.warn(&format!("failed to fetch Vimeo DASH: {e}")),
        }
    }
    for f in &mut formats {
        f.http_headers
            .insert("Referer".to_string(), format!("https://vimeo.com/{id}"));
        f.http_headers.insert(
            "User-Agent".to_string(),
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36"
                .to_string(),
        );
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no downloadable formats found for Vimeo {id}");
    }
    info.formats = formats;
    Ok(info)
}

fn first_cdn_url(files: &Value, kind: &str) -> Option<String> {
    let cdns = files.get(kind)?.get("cdns")?.as_object()?;
    let mut keys: Vec<&String> = cdns.keys().collect();
    keys.sort();
    let preferred = keys
        .iter()
        .find(|k| k.contains("akfire"))
        .copied()
        .or_else(|| keys.first().copied())?;
    let entry = cdns.get(preferred)?;
    entry
        .get("url")
        .and_then(|v| v.as_str())
        .or_else(|| entry.get("avc_url").and_then(|v| v.as_str()))
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_ids_and_hash() {
        assert_eq!(parse_id("https://vimeo.com/76979871").unwrap(), "76979871");
        assert_eq!(
            parse_id("https://player.vimeo.com/video/76979871?h=abc").unwrap(),
            "76979871"
        );
        assert_eq!(
            parse_hash("https://vimeo.com/123?h=deadbeef").as_deref(),
            Some("deadbeef")
        );
    }
    #[test]
    fn cdn_url_pick() {
        let files = serde_json::json!({"hls": {"cdns": {"zzz": {"url": "https://x/z.m3u8"}, "akfire_interconnect_quic": {"url": "https://x/a.m3u8"}}}});
        assert_eq!(
            first_cdn_url(&files, "hls").as_deref(),
            Some("https://x/a.m3u8")
        );
    }
}
