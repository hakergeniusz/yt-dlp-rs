//! Wikimedia Commons extractor via the MediaWiki Action API.
use super::base_info;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

const API: &str = "https://commons.wikimedia.org/w/api.php";
const UA: &str =
    "yt-dlp-rs/0.5 (Wikimedia Commons extractor; https://github.com/hakergeniusz/yt-dlp-rs)";

pub fn is_wikimedia_host(host: &str) -> bool {
    host == "commons.wikimedia.org" || host == "upload.wikimedia.org"
}

pub fn parse_file_title(raw: &str) -> Result<String> {
    let url = url::Url::parse(raw.trim())
        .with_context(|| format!("invalid Wikimedia Commons URL: {raw}"))?;
    let path = url.path();
    if let Some(pos) = path.find("/wiki/File:") {
        let title = &path[pos + "/wiki/File:".len()..];
        let decoded = percent_encoding::percent_decode_str(title)
            .decode_utf8_lossy()
            .replace('_', " ");
        return Ok(format!("File:{decoded}"));
    }
    if url.host_str() == Some("upload.wikimedia.org") {
        if let Some(name) = path.rsplit('/').next() {
            let decoded = percent_encoding::percent_decode_str(name)
                .decode_utf8_lossy()
                .replace('_', " ");
            return Ok(format!("File:{decoded}"));
        }
    }
    bail!("could not find a Commons file title in {raw}")
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let title = parse_file_title(raw)?;
    let encoded = percent_encoding::utf8_percent_encode(&title, percent_encoding::NON_ALPHANUMERIC);
    let api = format!("{API}?action=query&format=json&prop=imageinfo%7Cvideoinfo&iiprop=url%7Csize%7Cmime%7Cextmetadata&viprop=url%7Csize%7Cderivatives&iiurlwidth=640&titles={encoded}");
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".to_string(), UA.to_string());
    let cookie = extractor.cookie_header_for_url(&api);
    let text = get_text_with_retries(
        &extractor.http,
        &api,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching Commons file info for {title}"))?;
    let root: Value = serde_json::from_str(&text).context("parsing Commons API JSON")?;
    build_info(&root, raw)
}

pub fn build_info(root: &Value, raw: &str) -> Result<Info> {
    let pages = root
        .get("query")
        .and_then(|q| q.get("pages"))
        .and_then(|p| p.as_object())
        .ok_or_else(|| anyhow::anyhow!("Commons API returned no pages"))?;
    let page = pages
        .values()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Commons file not found"))?;
    if page.get("missing").is_some() {
        bail!("Commons file does not exist");
    }
    let imageinfo = page
        .get("imageinfo")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Commons file has no imageinfo"))?;
    let file_title = page
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let id = file_title.trim_start_matches("File:").to_string();
    let mut info = base_info(&id, "wikimedia", "WikimediaCommons");
    info.title = Some(file_title.trim_start_matches("File:").replace('_', " "));
    let extmeta = imageinfo.get("extmetadata");
    info.description = extmeta
        .and_then(|m| m.get("ImageDescription"))
        .and_then(|d| d.get("value"))
        .and_then(|v| v.as_str())
        .map(strip_html);
    info.uploader = extmeta
        .and_then(|m| m.get("Artist"))
        .and_then(|d| d.get("value"))
        .and_then(|v| v.as_str())
        .map(|s| strip_html(s).trim().to_string())
        .filter(|s| !s.is_empty());
    info.channel = info.uploader.clone();
    if let Some(date) = extmeta
        .and_then(|m| m.get("DateTimeOriginal"))
        .and_then(|d| d.get("value"))
        .and_then(|v| v.as_str())
    {
        info.timestamp = parse_iso_like(date);
        if let Some(ts) = info.timestamp {
            let d = epoch_to_yyyymmdd(ts);
            info.upload_date = Some(d.clone());
            info.release_date = Some(d);
        }
    }
    info.webpage_url = Some(format!(
        "https://commons.wikimedia.org/wiki/{}",
        file_title.replace(' ', "_")
    ));
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(thumb) = imageinfo.get("thumburl").and_then(|v| v.as_str()) {
        info.thumbnails.push(Thumbnail {
            url: thumb.to_string(),
            width: imageinfo.get("thumbwidth").and_then(|v| v.as_i64()),
            height: imageinfo.get("thumbheight").and_then(|v| v.as_i64()),
            ..Default::default()
        });
    }
    let mime = imageinfo
        .get("mime")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let orig_url = imageinfo
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let orig_width = imageinfo
        .get("width")
        .and_then(|v| v.as_i64())
        .filter(|w| *w > 0);
    let orig_height = imageinfo
        .get("height")
        .and_then(|v| v.as_i64())
        .filter(|h| *h > 0);
    let orig_size = imageinfo.get("size").and_then(|v| v.as_u64());
    let mut formats = Vec::new();
    // Derivatives first (transcoded sizes from TimedMediaHandler), then original.
    let derivs_owned = page
        .get("videoinfo")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|vi| vi.get("derivatives"))
        .cloned();
    if let Some(derivs) = derivs_owned.as_ref().and_then(|v| v.as_array()) {
        for d in derivs {
            let src = d.get("src").and_then(|v| v.as_str()).unwrap_or("");
            if src.is_empty() {
                continue;
            }
            let w = d.get("width").and_then(|v| v.as_i64()).filter(|x| *x > 0);
            let h = d.get("height").and_then(|v| v.as_i64()).filter(|x| *x > 0);
            let dtype = d.get("type").and_then(|v| v.as_str()).unwrap_or("");
            // Skip DASH manifest derivatives (not plain files).
            if dtype.contains("dash") || src.ends_with(".mpd") {
                continue;
            }
            let dmime = dtype.split(';').next().unwrap_or("").trim();
            let mut f = Format::new(
                h.map(|v| format!("{v}p"))
                    .unwrap_or_else(|| "derivative".to_string()),
                ext_from_url(src, dmime),
            );
            apply_mime(&mut f, if dmime.is_empty() { &mime } else { dmime }, dtype);
            f.width = w;
            f.height = h;
            f.resolution = match (w, h) {
                (Some(a), Some(b)) => Some(format!("{a}x{b}")),
                (_, Some(b)) => Some(format!("{b}p")),
                _ => None,
            };
            f.url = Some(src.to_string());
            f.source_preference = Some(40);
            formats.push(f);
        }
    }
    if !orig_url.is_empty() && mime != "application/pdf" {
        let mut f = Format::new("original", ext_from_url(&orig_url, &mime));
        apply_mime(&mut f, &mime, "");
        f.width = orig_width;
        f.height = orig_height;
        f.filesize = orig_size;
        f.filesize_approx = orig_size;
        f.resolution = match (orig_width, orig_height) {
            (Some(w), Some(h)) => Some(format!("{w}x{h}")),
            (_, Some(h)) => Some(format!("{h}p")),
            _ => None,
        };
        f.url = Some(orig_url.clone());
        f.source_preference = Some(50);
        formats.push(f);
    }
    if mime.starts_with("video/") || mime.starts_with("audio/") {
        if let Some(d) = extmeta
            .and_then(|m| m.get("Duration"))
            .and_then(|x| x.get("value"))
            .and_then(|v| v.as_f64())
        {
            info.duration = Some(d);
            info.duration_string = Some(crate::model::format_duration_string(d));
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    // Dedupe identical URLs (derivative may equal original).
    let mut seen = std::collections::HashSet::new();
    formats.retain(|f| {
        f.url
            .as_ref()
            .map(|u| seen.insert(u.clone()))
            .unwrap_or(true)
    });
    if formats.is_empty() {
        bail!("no downloadable file for Commons {file_title}");
    }
    info.formats = formats;
    Ok(info)
}

fn apply_mime(f: &mut Format, mime: &str, dtype: &str) {
    match mime {
        "video/webm" => {
            let _ = dtype;
            f.vcodec = "vp9".to_string();
            f.acodec = "opus".to_string();
        }
        "video/mp4" => {
            f.vcodec = "avc1.640028".to_string();
            f.acodec = "mp4a.40.2".to_string();
        }
        "video/ogg" | "application/ogg" => {
            f.vcodec = "theora".to_string();
            f.acodec = "vorbis".to_string();
        }
        "audio/ogg" => {
            f.vcodec = "none".to_string();
            f.acodec = if dtype.contains("opus") || dtype.contains("Opus") {
                "opus".to_string()
            } else {
                "vorbis".to_string()
            };
        }
        "audio/mpeg" => {
            f.vcodec = "none".to_string();
            f.acodec = "mp3".to_string();
        }
        "audio/mp4" => {
            f.vcodec = "none".to_string();
            f.acodec = "mp4a.40.2".to_string();
        }
        _ => {
            if mime.starts_with("video/") {
                f.vcodec = "avc1".to_string();
                f.acodec = "mp4a.40.2".to_string();
            } else if mime.starts_with("audio/") {
                f.vcodec = "none".to_string();
                f.acodec = "mp4a.40.2".to_string();
            } else {
                f.vcodec = "none".to_string();
                f.acodec = "none".to_string();
                f.format_note = Some("image".to_string());
            }
        }
    }
}

fn ext_from_url(url: &str, mime: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    match path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "webm" => "webm".into(),
        "mp4" => "mp4".into(),
        "ogv" | "ogg" => {
            if mime.starts_with("audio/") {
                "ogg".into()
            } else {
                "ogv".into()
            }
        }
        "mp3" => "mp3".into(),
        "m4a" => "m4a".into(),
        "wav" => "wav".into(),
        "jpg" | "jpeg" => "jpg".into(),
        "png" => "png".into(),
        "gif" => "gif".into(),
        "svg" => "svg".into(),
        "tif" | "tiff" => "tiff".into(),
        _ => {
            if mime.starts_with("video/") {
                "webm".into()
            } else if mime.starts_with("audio/") {
                "ogg".into()
            } else {
                "jpg".into()
            }
        }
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
        .replace("&nbsp;", " ")
}

pub fn parse_iso_like(s: &str) -> Option<i64> {
    crate::extractor::player::parse_rfc3339_approx(s.trim())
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
    fn parses_titles() {
        assert_eq!(
            parse_file_title("https://commons.wikimedia.org/wiki/File:Example.webm").unwrap(),
            "File:Example.webm"
        );
        assert_eq!(
            parse_file_title("https://upload.wikimedia.org/wikipedia/commons/a/ab/Example.webm")
                .unwrap(),
            "File:Example.webm"
        );
    }
    #[test]
    fn builds_from_fixture() {
        let root = serde_json::json!({"query": {"pages": {"1": {
            "title": "File:Example.webm",
            "imageinfo": [{"url": "https://upload.wikimedia.org/example.webm", "width": 1920, "height": 1080, "size": 1234, "mime": "video/webm", "thumburl": "https://upload.wikimedia.org/thumb.jpg",
                "extmetadata": {"ImageDescription": {"value": "<p>desc</p>"}}}],
            "videoinfo": [{"derivatives": [{"src": "https://upload.wikimedia.org/example-480.webm", "width": 854, "height": 480, "type": "video/webm"}]}]
        }}}});
        let info = build_info(
            &root,
            "https://commons.wikimedia.org/wiki/File:Example.webm",
        )
        .unwrap();
        assert_eq!(info.formats.len(), 2);
        assert!(info.formats.iter().any(|f| f.format_id == "original"));
        assert!(info.formats.iter().any(|f| f.format_id == "480p"));
        assert_eq!(info.description.as_deref(), Some("desc"));
    }
}
