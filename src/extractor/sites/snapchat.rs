//! Snapchat Spotlight extractor via og:video / JSON-LD VideoObject.
use super::base_info;
use crate::extractor::dash::parse_iso_duration;
use crate::extractor::player::parse_rfc3339_approx;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

pub fn is_snapchat_host(host: &str) -> bool {
    host == "snapchat.com" || host.ends_with(".snapchat.com")
}

pub fn parse_spotlight_id(raw: &str) -> Result<String> {
    let url =
        url::Url::parse(raw.trim()).with_context(|| format!("invalid Snapchat URL: {raw}"))?;
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if let Some(pos) = segments.iter().position(|s| *s == "spotlight") {
        if let Some(id) = segments.get(pos + 1) {
            return Ok(id.to_string());
        }
    }
    bail!("could not find a Snapchat Spotlight ID in {raw}")
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let id = parse_spotlight_id(raw)?;
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36"
            .to_string(),
    );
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
    .with_context(|| format!("fetching Snapchat Spotlight {id}"))?;
    build_info(&html, &id, raw)
}

pub fn build_info(html: &str, id: &str, raw: &str) -> Result<Info> {
    let ld = find_video_object(html);
    let og_video =
        meta_content(html, "og:video").or_else(|| meta_content(html, "og:video:secure_url"));
    let video_url = ld
        .as_ref()
        .and_then(|v| v.get("contentUrl"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or(og_video.clone())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no video URL found on Snapchat Spotlight page (may require login or be removed)"
            )
        })?;
    let mut info = base_info(id, "snapchat", "SnapchatSpotlight");
    let name = ld
        .as_ref()
        .and_then(|v| v.get("name"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| meta_content(html, "og:title"));
    info.title = name.clone();
    info.description = ld
        .as_ref()
        .and_then(|v| v.get("description"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| meta_content(html, "og:description"));
    let creator = ld.as_ref().and_then(|v| v.get("creator"));
    info.uploader = creator
        .and_then(|c| c.get("name"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    info.channel = creator
        .and_then(|c| c.get("alternateName"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| info.uploader.clone());
    if let Some(u) = creator.and_then(|c| c.get("url")).and_then(|x| x.as_str()) {
        info.uploader_url = Some(u.to_string());
        info.channel_url = Some(u.to_string());
    }
    if let Some(date) = ld
        .as_ref()
        .and_then(|v| v.get("uploadDate"))
        .and_then(|x| x.as_str())
    {
        info.timestamp = parse_rfc3339_approx(date);
        if let Some(ts) = info.timestamp {
            let d = epoch_to_yyyymmdd(ts);
            info.upload_date = Some(d.clone());
            info.release_date = Some(d);
        }
    }
    if let Some(dur) = ld
        .as_ref()
        .and_then(|v| v.get("duration"))
        .and_then(|x| x.as_str())
    {
        let secs = parse_iso_duration(dur);
        if secs > 0.0 {
            info.duration = Some(secs);
            info.duration_string = Some(crate::model::format_duration_string(secs));
        }
    }
    let width = ld
        .as_ref()
        .and_then(|v| v.get("width"))
        .and_then(|x| x.as_i64());
    let height = ld
        .as_ref()
        .and_then(|v| v.get("height"))
        .and_then(|x| x.as_i64());
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    let thumb = ld
        .as_ref()
        .and_then(|v| v.get("thumbnailUrl"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| meta_content(html, "og:image"));
    if let Some(t) = thumb {
        info.thumbnails.push(Thumbnail {
            url: t,
            width,
            height,
            ..Default::default()
        });
    }
    let mut f = Format::new("spotlight", "mp4");
    f.vcodec = "avc1.640028".to_string();
    f.acodec = "mp4a.40.2".to_string();
    f.width = width;
    f.height = height;
    f.resolution = match (width, height) {
        (Some(w), Some(h)) => Some(format!("{w}x{h}")),
        _ => None,
    };
    f.url = Some(video_url);
    f.format_note = Some("video".to_string());
    info.formats = vec![f];
    Ok(info)
}

pub fn find_video_object(html: &str) -> Option<Value> {
    // application/ld+json VideoObject (possibly inside an array).
    let marker = "application/ld+json";
    let mut search = 0;
    while let Some(rel) = html[search..].find(marker) {
        let pos = search + rel;
        if let Some(gt) = html[pos..].find('>') {
            let rest = &html[pos + gt + 1..];
            let mut de = serde_json::Deserializer::from_str(rest.trim_start()).into_iter::<Value>();
            if let Some(Ok(v)) = de.next() {
                if let Some(obj) = find_video_in(&v) {
                    return Some(obj);
                }
            }
        }
        search = pos + marker.len();
    }
    None
}

fn find_video_in(v: &Value) -> Option<Value> {
    match v {
        Value::Array(a) => a.iter().find_map(find_video_in),
        Value::Object(_) => {
            let is_video = v
                .get("@type")
                .and_then(|x| x.as_str())
                .map(|t| t.contains("VideoObject"))
                .unwrap_or(false);
            if is_video && v.get("contentUrl").is_some() {
                return Some(v.clone());
            }
            v.as_object()?.values().find_map(find_video_in)
        }
        _ => None,
    }
}

pub fn meta_content(html: &str, property: &str) -> Option<String> {
    // <meta property="og:video" content="..."> in either attribute order.
    for m in regex::Regex::new(r"(?s)<meta\b[^>]*>")
        .unwrap()
        .find_iter(html)
    {
        let tag = m.as_str();
        if tag.contains(property) {
            if let Some(c) = tag.find("content=\"") {
                let rest = &tag[c + "content=\"".len()..];
                if let Some(end) = rest.find('"') {
                    return Some(html_unescape(&rest[..end]));
                }
            }
        }
    }
    None
}

pub fn html_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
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
            parse_spotlight_id("https://www.snapchat.com/spotlight/ABC123").unwrap(),
            "ABC123"
        );
        assert_eq!(
            parse_spotlight_id("https://www.snapchat.com/@user/spotlight/XYZ9").unwrap(),
            "XYZ9"
        );
    }
    #[test]
    fn builds_from_ldjson() {
        let html = r#"<script type="application/ld+json">[{"@type":"VideoObject","name":"Hi","contentUrl":"https://cf.example/v.mp4","width":540,"height":960,"duration":"PT5S","uploadDate":"2021-11-24T18:17:11.369Z","creator":{"name":"Shrey"}}]</script>"#;
        let info = build_info(html, "ABC", "https://www.snapchat.com/spotlight/ABC").unwrap();
        assert_eq!(
            info.formats[0].url.as_deref(),
            Some("https://cf.example/v.mp4")
        );
        assert_eq!(info.duration, Some(5.0));
        assert_eq!(info.upload_date.as_deref(), Some("20211124"));
    }
}
