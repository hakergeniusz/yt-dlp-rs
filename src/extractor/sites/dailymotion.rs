//! Dailymotion extractor via the player metadata endpoint.
use super::base_info;
use crate::extractor::parse_hls_variants;
use crate::model::{Format, Info, SubtitleFormat, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

pub fn parse_id(raw: &str) -> Result<String> {
    let url =
        url::Url::parse(raw.trim()).with_context(|| format!("invalid Dailymotion URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host != "dailymotion.com" && !host.ends_with(".dailymotion.com") && host != "dai.ly" {
        bail!("unsupported Dailymotion URL: {raw}");
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if let Some(pos) = segments.iter().position(|s| *s == "video") {
        if let Some(id) = segments.get(pos + 1) {
            return Ok(id.to_string());
        }
    }
    if host == "dai.ly" {
        if let Some(id) = segments.first() {
            return Ok(id.to_string());
        }
    }
    bail!("could not find a Dailymotion video ID in {raw}")
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let id = parse_id(raw)?;
    let api = format!("https://www.dailymotion.com/player/metadata/video/{id}");
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36"
            .to_string(),
    );
    headers.insert(
        "Referer".to_string(),
        format!("https://www.dailymotion.com/video/{id}"),
    );
    // Seed session cookies (ts/v1st, then dmvk from metadata): the CDN
    // rejects manifest requests without them.
    let _ = get_text_with_retries(
        &extractor.http,
        "https://www.dailymotion.com/",
        &headers,
        None,
        0,
    )
    .await;
    let cookie = extractor.cookie_header_for_url(&api);
    let text = get_text_with_retries(
        &extractor.http,
        &api,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching Dailymotion metadata for {id}"))?;
    let metadata: Value = serde_json::from_str(&text).context("parsing Dailymotion metadata")?;
    build_info(extractor, &metadata, &id, raw, &headers).await
}

pub async fn build_info(
    extractor: &mut crate::extractor::Extractor,
    metadata: &Value,
    id: &str,
    raw: &str,
    headers: &BTreeMap<String, String>,
) -> Result<Info> {
    if let Some(err) = metadata.get("error") {
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        let code = err.get("code").and_then(|v| v.as_str()).unwrap_or("");
        if code == "DM007" {
            bail!("Dailymotion geo-restricted: {msg}");
        }
        bail!("Dailymotion said: {msg}");
    }
    let mut info = base_info(id, "dailymotion", "Dailymotion");
    info.title = metadata
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.description = metadata
        .get("description")
        .and_then(|v| v.as_str())
        .map(strip_html);
    info.duration = metadata.get("duration").and_then(|v| v.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    if let Some(ts) = metadata.get("created_time").and_then(|v| v.as_i64()) {
        info.timestamp = Some(ts);
        info.upload_date = Some(epoch_to_yyyymmdd(ts));
        info.release_date = info.upload_date.clone();
    }
    let owner = metadata.get("owner");
    info.uploader = owner
        .and_then(|o| o.get("screenname"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            owner
                .and_then(|o| o.get("username"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
    info.channel = info.uploader.clone();
    info.uploader_id = owner
        .and_then(|o| o.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel_id = info.uploader_id.clone();
    if let Some(u) = owner.and_then(|o| o.get("url")).and_then(|v| v.as_str()) {
        info.uploader_url = Some(u.to_string());
        info.channel_url = Some(u.to_string());
    }
    if let Some(tags) = metadata.get("tags").and_then(|v| v.as_array()) {
        info.tags = tags
            .iter()
            .filter_map(|t| t.as_str().map(|s| s.to_string()))
            .collect();
    }
    if metadata
        .get("explicit")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        info.age_limit = Some(18);
    } else {
        info.age_limit = Some(0);
    }
    let stream_type = metadata
        .get("stream_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let is_live = stream_type.eq_ignore_ascii_case("live");
    info.is_live = Some(is_live);
    info.live_status = Some(if is_live {
        "is_live".to_string()
    } else {
        "not_live".to_string()
    });
    info.webpage_url = Some(format!("https://www.dailymotion.com/video/{id}"));
    info.original_url = Some(raw.to_string());
    if let Some(thumbs) = metadata.get("thumbnails").and_then(|v| v.as_object()) {
        let mut list: Vec<Thumbnail> = thumbs
            .iter()
            .filter_map(|(label, url)| {
                let url = url.as_str()?;
                let size: i64 = label.parse().unwrap_or(0);
                Some(Thumbnail {
                    url: url.to_string(),
                    width: if size > 0 { Some(size) } else { None },
                    ..Default::default()
                })
            })
            .collect();
        list.sort_by_key(|t| t.width.unwrap_or(0));
        info.thumbnails = list;
    }
    // Subtitles.
    if let Some(subs) = metadata
        .get("subtitles")
        .and_then(|s| s.get("data"))
        .and_then(|v| v.as_object())
    {
        for (lang, sub) in subs {
            if let Some(urls) = sub.get("urls").and_then(|v| v.as_array()) {
                let formats: Vec<SubtitleFormat> = urls
                    .iter()
                    .filter_map(|u| u.as_str())
                    .map(|u| SubtitleFormat {
                        ext: ext_from_url(u),
                        url: u.to_string(),
                        name: None,
                        client: Some("dailymotion".to_string()),
                    })
                    .collect();
                if !formats.is_empty() {
                    info.subtitles.insert(lang.clone(), formats);
                }
            }
        }
    }
    let mut formats = Vec::new();
    if let Some(qualities) = metadata.get("qualities").and_then(|v| v.as_object()) {
        for (quality, media_list) in qualities {
            let Some(media_list) = media_list.as_array() else {
                continue;
            };
            for m in media_list {
                let media_url = m.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let media_type = m.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if media_url.is_empty() || media_type.contains("lumberjack") {
                    continue;
                }
                if media_type.contains("mpegURL") || media_url.contains(".m3u8") {
                    let cookie = extractor.cookie_header_for_url(media_url);
                    let fetched = match get_text_with_retries(
                        &extractor.http,
                        media_url,
                        headers,
                        cookie.as_deref(),
                        extractor.opts.retries.max(1),
                    )
                    .await
                    {
                        Ok(text) => Ok(text),
                        Err(e) => fetch_via_curl(media_url, headers).await.ok_or(e),
                    };
                    match fetched {
                        Ok(manifest) => match parse_hls_variants(&manifest, media_url) {
                            Ok(mut fs) => {
                                for f in &mut fs {
                                    f.source_preference = Some(50);
                                    f.http_headers.insert(
                                        "Referer".to_string(),
                                        format!("https://www.dailymotion.com/video/{id}"),
                                    );
                                }
                                formats.append(&mut fs);
                            }
                            Err(e) => {
                                extractor.warn(&format!("failed to parse Dailymotion HLS: {e}"))
                            }
                        },
                        Err(e) => extractor.warn(&format!("failed to fetch Dailymotion HLS: {e}")),
                    }
                } else {
                    let (width, height, fps) = dims_from_url(media_url);
                    let mut f = Format::new(format!("http-{quality}"), ext_from_url(media_url));
                    f.vcodec = "avc1.640028".to_string();
                    f.acodec = "mp4a.40.2".to_string();
                    f.width = width;
                    f.height = height;
                    f.fps = fps;
                    f.url = Some(media_url.split('#').next().unwrap_or(media_url).to_string());
                    f.source_preference = Some(40);
                    formats.push(f);
                }
            }
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no downloadable formats found for Dailymotion {id}");
    }
    info.formats = formats;
    Ok(info)
}

/// The Dailymotion manifest CDN rejects rustls TLS fingerprints (403)
/// while accepting curl/OpenSSL from the same host. Fall back to curl
/// for the master playlist only; segment hosts accept our client.
async fn fetch_via_curl(url: &str, headers: &BTreeMap<String, String>) -> Option<String> {
    let mut cmd = tokio::process::Command::new("curl");
    cmd.arg("-fsSL").arg("--max-time").arg("30");
    for (k, v) in headers {
        cmd.arg("-H").arg(format!("{k}: {v}"));
    }
    cmd.arg(url);
    let out = cmd.output().await.ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

fn dims_from_url(url: &str) -> (Option<i64>, Option<i64>, Option<f64>) {
    let re = regex::Regex::new(r"/H\d+-(\d+)x(\d+)(?:-(60))?").ok();
    if let Some(re) = re {
        if let Some(c) = re.captures(url) {
            return (
                c.get(1).and_then(|m| m.as_str().parse().ok()),
                c.get(2).and_then(|m| m.as_str().parse().ok()),
                c.get(3).and_then(|m| m.as_str().parse::<f64>().ok()),
            );
        }
    }
    (None, None, None)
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
        "srt" => "srt".into(),
        "vtt" => "vtt".into(),
        "mp4" => "mp4".into(),
        "webm" => "webm".into(),
        _ => "mp4".into(),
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
    fn parses_ids() {
        assert_eq!(
            parse_id("https://www.dailymotion.com/video/x3z49k").unwrap(),
            "x3z49k"
        );
        assert_eq!(parse_id("https://dai.ly/x3z49k").unwrap(), "x3z49k");
    }
    #[test]
    fn dims_parse() {
        assert_eq!(
            dims_from_url("https://x/H264-1280x720-60/index.mp4"),
            (Some(1280), Some(720), Some(60.0))
        );
    }
}
