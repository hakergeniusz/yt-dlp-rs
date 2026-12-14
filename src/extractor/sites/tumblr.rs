//! Tumblr extractor via post-page OpenGraph video metatags and the video iframe.
use super::base_info;
use crate::model::{Format, Info, Thumbnail};
use crate::net::{curl_fetch, get_text_with_retries};
use anyhow::{bail, Context, Result};
use regex::Regex;
use std::collections::BTreeMap;

pub fn is_tumblr_host(host: &str) -> bool {
    host == "tumblr.com" || host.ends_with(".tumblr.com")
}

pub fn parse_post(raw: &str) -> Result<(String, String)> {
    // Returns (blog, post_id).
    let url = url::Url::parse(raw.trim()).with_context(|| format!("invalid Tumblr URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    // Classic: {blog}.tumblr.com/post/{id}/...
    if let Some(pos) = segments.iter().position(|s| *s == "post") {
        let id = segments.get(pos + 1).copied().unwrap_or("");
        let blog = host.split('.').next().unwrap_or("").to_string();
        if !id.is_empty()
            && id.chars().all(|c| c.is_ascii_digit())
            && !blog.is_empty()
            && blog != "www"
        {
            return Ok((blog, id.to_string()));
        }
    }
    // New: www.tumblr.com/{blog}/{id}/...
    if segments.len() >= 2
        && segments[1].chars().all(|c| c.is_ascii_digit())
        && segments[1].len() >= 6
    {
        return Ok((segments[0].to_string(), segments[1].to_string()));
    }
    bail!("could not find a Tumblr post in {raw}")
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let (blog, post_id) = parse_post(raw)?;
    let mut headers = BTreeMap::new();
    // Tumblr serves direct og:video metatags to WhatsApp's crawler UA.
    headers.insert("User-Agent".to_string(), "WhatsApp/2.0".to_string());
    let cookie = extractor.cookie_header_for_url(raw.trim());
    let html = match get_text_with_retries(
        &extractor.http,
        raw.trim(),
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => curl_fetch(raw.trim(), &headers, None)
            .await
            .ok_or(e)
            .with_context(|| format!("fetching Tumblr post {blog}/{post_id}"))?,
    };
    build_info(extractor, &html, &blog, &post_id, raw, &headers).await
}

pub async fn build_info(
    extractor: &mut crate::extractor::Extractor,
    html: &str,
    blog: &str,
    post_id: &str,
    raw: &str,
    headers: &BTreeMap<String, String>,
) -> Result<Info> {
    let mut info = base_info(post_id, "tumblr", "Tumblr");
    info.title = meta_content(html, "og:title");
    info.description = meta_content(html, "og:description");
    info.uploader = Some(format!("{blog}.tumblr.com"));
    info.channel = info.uploader.clone();
    info.channel_url = Some(format!("https://{blog}.tumblr.com"));
    info.uploader_url = info.channel_url.clone();
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(img) = meta_content(html, "og:image") {
        info.thumbnails.push(Thumbnail {
            url: img,
            ..Default::default()
        });
    }
    let mut formats = Vec::new();
    let mut seen_urls = std::collections::HashSet::new();
    let mut add_video = |url: &str, formats: &mut Vec<Format>| {
        if url.is_empty() || !seen_urls.insert(url.to_string()) {
            return;
        }
        let height = height_from_url(url);
        let mut f = Format::new(
            height
                .map(|h| format!("{h}p"))
                .unwrap_or_else(|| "video".to_string()),
            ext_from_url(url),
        );
        f.vcodec = "avc1.640028".to_string();
        f.acodec = "mp4a.40.2".to_string();
        f.height = height;
        f.url = Some(url.to_string());
        f.http_headers
            .insert("Referer".to_string(), "https://www.tumblr.com/".to_string());
        formats.push(f);
    };
    if let Some(v) =
        meta_content(html, "og:video:secure_url").or_else(|| meta_content(html, "og:video"))
    {
        add_video(&v, &mut formats);
    }
    // Video iframe carries 480p source + hdUrl in data-crt-options.
    let iframe_url = format!("https://www.tumblr.com/video/{blog}/{post_id}/500/");
    let mut iframe_headers = headers.clone();
    iframe_headers.insert("Referer".to_string(), raw.to_string());
    let iframe_cookie = extractor.cookie_header_for_url(&iframe_url);
    let iframe_html = match get_text_with_retries(
        &extractor.http,
        &iframe_url,
        &iframe_headers,
        iframe_cookie.as_deref(),
        1,
    )
    .await
    {
        Ok(t) => Ok(t),
        Err(_) => curl_fetch(&iframe_url, &iframe_headers, None)
            .await
            .ok_or_else(|| anyhow::anyhow!("iframe fetch failed")),
    };
    if let Ok(ifhtml) = iframe_html {
        if let Some(hd) = crt_hd_url(&ifhtml) {
            add_video(&hd, &mut formats);
        }
        let src_re = Regex::new(r#"<source[^>]+src="([^"]+)""#).unwrap();
        for cap in src_re.captures_iter(&ifhtml) {
            let u = html_unescape(cap.get(1).unwrap().as_str());
            add_video(&u, &mut formats);
        }
        if let Some(d) = crt_duration(&ifhtml) {
            info.duration = Some(d);
            info.duration_string = Some(crate::model::format_duration_string(d));
        }
    }
    if formats.is_empty() {
        // Photo post fallback via og:image.
        if let Some(img) = meta_content(html, "og:image") {
            let mut f = Format::new("image", ext_from_url(&img));
            f.vcodec = "none".to_string();
            f.acodec = "none".to_string();
            f.format_note = Some("image".to_string());
            f.url = Some(img);
            formats.push(f);
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no downloadable media in Tumblr post {blog}/{post_id}");
    }
    info.formats = formats;
    Ok(info)
}

fn crt_hd_url(html: &str) -> Option<String> {
    let re = Regex::new(r#"data-crt-options="([^"]+)""#).ok()?;
    let raw = re.captures(html)?.get(1)?.as_str();
    let json: serde_json::Value = serde_json::from_str(&html_unescape(raw)).ok()?;
    json.get("hdUrl")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn crt_duration(html: &str) -> Option<f64> {
    let re = Regex::new(r#"data-crt-options="([^"]+)""#).ok()?;
    let raw = re.captures(html)?.get(1)?.as_str();
    let json: serde_json::Value = serde_json::from_str(&html_unescape(raw)).ok()?;
    json.get("duration").and_then(|v| v.as_f64())
}

fn height_from_url(url: &str) -> Option<i64> {
    let re = Regex::new(r"_(\d+)\.(?:mp4|webm)(?:\?|$)").ok()?;
    re.captures(url)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

pub fn meta_content(html: &str, property: &str) -> Option<String> {
    for m in Regex::new(r"(?s)<meta\b[^>]*>").unwrap().find_iter(html) {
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
    s.replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&#39;", "'")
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
        "jpg" | "jpeg" => "jpg".into(),
        "png" => "png".into(),
        "gif" => "gif".into(),
        _ => "mp4".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_posts() {
        assert_eq!(
            parse_post("https://blog.tumblr.com/post/176123456789/title").unwrap(),
            ("blog".to_string(), "176123456789".to_string())
        );
        assert_eq!(
            parse_post("https://www.tumblr.com/blogname/176123456789").unwrap(),
            ("blogname".to_string(), "176123456789".to_string())
        );
    }
    #[test]
    fn crt_options_parse() {
        let html = "<video data-crt-options=\"{&quot;duration&quot;:7,&quot;hdUrl&quot;:&quot;https://va.media.tumblr.com/x_720.mp4&quot;}\">";
        assert_eq!(
            crt_hd_url(html).as_deref(),
            Some("https://va.media.tumblr.com/x_720.mp4")
        );
        assert_eq!(crt_duration(html), Some(7.0));
        assert_eq!(
            height_from_url("https://va.media.tumblr.com/x_720.mp4"),
            Some(720)
        );
    }
}
