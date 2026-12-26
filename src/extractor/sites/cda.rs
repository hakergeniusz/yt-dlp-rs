//! CDA (cda.pl) extractor via the vfilm web player page and its JSON-RPC
//! quality endpoint. Mirrors upstream CDAIE/CDAFolderIE behaviour: player
//! data is decrypted/parsed from the page, non-current qualities are
//! resolved through `videoGetLink` (MPD/HLS/direct), and folder pages are
//! exposed as flat playlists.
use super::base_info;
use crate::extractor::dash::{parse_iso_duration, parse_mpd_formats};
use crate::extractor::player::parse_rfc3339_approx;
use crate::extractor::sites::snapchat::{html_unescape, meta_content};
use crate::extractor::{parse_hls_variants, Extractor};
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

const BASE_URL: &str = "https://www.cda.pl";
const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MAX_FOLDER_PAGES: usize = 500;

pub fn is_cda_host(host: &str) -> bool {
    host == "cda.pl" || host.ends_with(".cda.pl")
}

/// Whether a page URL stays on CDA's own HTTPS hosts. Follow-up requests
/// must not leave CDA, even if the page itself links or redirects elsewhere.
fn is_cda_page_url(url: &str) -> bool {
    is_cda_https_url(url)
}

fn is_cda_https_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    if u.scheme() != "https" {
        return false;
    }
    is_cda_host(&u.host_str().unwrap_or("").to_ascii_lowercase())
}

/// Upgrade an HTTP CDA URL to HTTPS so cookies are never sent in
/// plaintext; reject non-CDA hosts and other schemes.
fn normalize_cda_https(url: &str) -> Result<String> {
    let mut u = url::Url::parse(url.trim()).with_context(|| format!("invalid CDA URL: {url}"))?;
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if !is_cda_host(&host) {
        bail!("not a CDA host: {url}");
    }
    if u.scheme() == "http" {
        u.set_scheme("https")
            .map_err(|_| anyhow!("could not upgrade CDA URL to HTTPS: {url}"))?;
    }
    if u.scheme() != "https" {
        bail!("unsupported CDA URL scheme: {url}");
    }
    Ok(u.to_string())
}

fn valid_video_id(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
}

fn valid_channel(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Extract the video id from a CDA video, embed or mobile URL.
pub fn parse_video_id(raw: &str) -> Result<String> {
    let url = url::Url::parse(raw.trim()).with_context(|| format!("invalid CDA URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if host == "ebd.cda.pl" {
        let is_size = segments.first().is_some_and(|s| match s.split_once('x') {
            Some((w, h)) => {
                !w.is_empty()
                    && !h.is_empty()
                    && w.chars().all(|c| c.is_ascii_digit())
                    && h.chars().all(|c| c.is_ascii_digit())
            }
            None => false,
        });
        if is_size {
            if let Some(id) = segments.get(1).filter(|id| valid_video_id(id)) {
                return Ok((*id).to_string());
            }
        }
        bail!("could not find a CDA video ID in {raw}");
    }
    if is_cda_host(&host) && segments.first() == Some(&"video") {
        if let Some(id) = segments.get(1).filter(|id| valid_video_id(id)) {
            return Ok((*id).to_string());
        }
    }
    bail!("could not find a CDA video ID in {raw}")
}

/// Extract `(channel, folder_id)` from a CDA folder URL.
pub fn parse_folder(raw: &str) -> Option<(String, String)> {
    let url = url::Url::parse(raw.trim()).ok()?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host != "cda.pl" && host != "www.cda.pl" && host != "m.cda.pl" {
        return None;
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() >= 3
        && segments[1] == "folder"
        && valid_channel(segments[0])
        && segments[0] != "video"
        && !segments[2].is_empty()
        && segments[2].chars().all(|c| c.is_ascii_digit())
    {
        return Some((segments[0].to_string(), segments[2].to_string()));
    }
    None
}

pub async fn extract(extractor: &mut Extractor, raw: &str) -> Result<Info> {
    if parse_video_id(raw).is_err() && parse_folder(raw).is_some() {
        return extract_folder(extractor, raw).await;
    }
    extract_video(extractor, raw).await
}

fn page_headers() -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert("User-Agent".to_string(), UA.to_string());
    h.insert(
        "Accept".to_string(),
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
    );
    h.insert("Accept-Language".to_string(), "pl,en;q=0.8".to_string());
    h
}

/// Jar cookies for CDA's own HTTPS hosts only. A page or JSON-RPC response
/// must never make the extractor authenticate to an unrelated service with
/// that service's imported cookies.
fn cda_jar_cookie(extractor: &Extractor, url: &str) -> Option<String> {
    if !is_cda_https_url(url) {
        return None;
    }
    extractor.cookie_header_for_url(url)
}

fn cda_cookie(extractor: &Extractor, url: &str) -> String {
    let mut parts = Vec::new();
    if let Some(c) = cda_jar_cookie(extractor, url) {
        if !c.split(';').any(|p| p.trim().starts_with("cda.player=")) {
            parts.push(c);
        } else {
            return c;
        }
    }
    parts.push("cda.player=html5".to_string());
    parts.join("; ")
}

fn preview(text: &str) -> String {
    let cleaned: String = text.chars().take(200).collect();
    cleaned.replace(['\r', '\n'], " ")
}

/// Error recording the HTTP status of a failed response, so callers can
/// classify it without string matching.
#[derive(Debug)]
struct HttpStatus {
    status: u16,
    message: String,
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP Error {}: {}", self.status, self.message)
    }
}

impl std::error::Error for HttpStatus {}

async fn http_get_page(
    extractor: &Extractor,
    url: &str,
    headers: &BTreeMap<String, String>,
    cookie: &str,
) -> Result<(String, String)> {
    let retries = extractor.opts.retries;
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..=retries {
        let mut req = extractor.http.get(url).header("Cookie", cookie);
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        match req.send().await {
            Ok(resp) => {
                let final_url = resp.url().to_string();
                let status = resp.status().as_u16();
                if status < 400 {
                    match resp.text().await {
                        Ok(text) => return Ok((text, final_url)),
                        Err(e) => {
                            last_err = Some(anyhow!("body read failed: {e}"));
                            if attempt < retries {
                                tokio::time::sleep(Duration::from_millis(
                                    500 * (attempt as u64 + 1),
                                ))
                                .await;
                            }
                            continue;
                        }
                    }
                }
                let msg = match resp.text().await {
                    Ok(t) => preview(&t),
                    Err(_) => "<body read failed>".to_string(),
                };
                last_err = Some(anyhow!(HttpStatus {
                    status,
                    message: msg
                }));
                if status < 500 && status != 429 {
                    break;
                }
            }
            Err(e) => last_err = Some(e.into()),
        }
        if attempt < retries {
            tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("request failed")))
}

async fn confirm_age(
    extractor: &Extractor,
    url: &str,
    headers: &BTreeMap<String, String>,
    cookie: &str,
) -> Result<String> {
    let boundary = format!("----ytdlprsCDA{}", std::process::id());
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"age_confirm\"\r\n\r\n\r\n--{boundary}--\r\n"
    );
    let retries = extractor.opts.retries;
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..=retries {
        let mut req = extractor
            .http
            .post(url)
            .header("Cookie", cookie)
            .header("Referer", url)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body.clone());
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if status < 400 {
                    match resp.text().await {
                        Ok(text) => return Ok(text),
                        Err(e) => {
                            last_err = Some(anyhow!("body read failed: {e}"));
                            if attempt < retries {
                                tokio::time::sleep(Duration::from_millis(
                                    500 * (attempt as u64 + 1),
                                ))
                                .await;
                            }
                            continue;
                        }
                    }
                }
                let msg = match resp.text().await {
                    Ok(t) => preview(&t),
                    Err(_) => "<body read failed>".to_string(),
                };
                last_err = Some(anyhow!(HttpStatus {
                    status,
                    message: msg
                }));
                if status < 500 && status != 429 {
                    break;
                }
            }
            Err(e) => last_err = Some(e.into()),
        }
        if attempt < retries {
            tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("request failed")))
}

pub async fn extract_video(extractor: &mut Extractor, raw: &str) -> Result<Info> {
    let id = parse_video_id(raw)?;
    let headers = page_headers();
    let page_url = format!("{BASE_URL}/video/{id}/vfilm");
    let cookie = cda_cookie(extractor, &page_url);
    let (mut html, final_url) = http_get_page(extractor, &page_url, &headers, &cookie)
        .await
        .with_context(|| format!("fetching CDA video page for {id}"))?;
    if !is_cda_page_url(&final_url) {
        bail!("CDA page redirected to unsupported destination: {final_url}");
    }
    if html.contains("Ten film jest dostępny dla użytkowników premium") {
        bail!("CDA video {id} is only available for premium users");
    }
    if is_geo_restricted(&html) {
        bail!("CDA video {id} is geo-restricted in your country");
    }
    let age_re = Regex::new(r#"<button[^>]+name="[^"]*age_confirm[^"]*""#).unwrap();
    let need_confirm_age = age_re.is_match(&html);
    if need_confirm_age {
        // Age confirmation goes to the redirect destination: the synthetic
        // player cookie plus any jar cookies valid there, selected per
        // destination, so follow-ups never leak cookies to another host.
        html = confirm_age(
            extractor,
            &final_url,
            &headers,
            &cda_cookie(extractor, &final_url),
        )
        .await
        .with_context(|| format!("confirming age for CDA video {id}"))?;
    }

    let mut info = build_metadata(&html, &id, raw, need_confirm_age);
    let mut formats = Vec::new();
    let mut duration = info.duration;
    extract_formats_from_page(
        extractor,
        &html,
        &id,
        &final_url,
        &headers,
        "default",
        &mut formats,
        &mut duration,
    )
    .await;
    for (href, resolution) in find_quality_links(&html) {
        let url = match normalize_cda_https(&urljoin(BASE_URL, &href)) {
            Ok(u) => u,
            Err(_) => {
                extractor.warn(&format!(
                    "Skipping quality {resolution} with non-CDA destination: {href}"
                ));
                continue;
            }
        };
        let page_cookie = cda_cookie(extractor, &url);
        let page = if need_confirm_age {
            confirm_age(extractor, &url, &headers, &page_cookie).await
        } else {
            http_get_page(extractor, &url, &headers, &page_cookie)
                .await
                .map(|(h, _)| h)
        };
        match page {
            Ok(page_html) => {
                extract_formats_from_page(
                    extractor,
                    &page_html,
                    &id,
                    &url,
                    &headers,
                    &resolution,
                    &mut formats,
                    &mut duration,
                )
                .await;
            }
            Err(_) => extractor.warn(&format!(
                "Unable to download {resolution} version information"
            )),
        }
    }
    if info.duration.is_none() {
        info.duration = duration;
        info.duration_string = duration.map(crate::model::format_duration_string);
    }
    if formats.is_empty() {
        bail!("CDA video {id} has no downloadable formats (premium or unavailable)");
    }
    info.formats = formats;
    Ok(info)
}

fn is_geo_restricted(html: &str) -> bool {
    Regex::new(r"niedostępn[ey] w(?:&nbsp;|\s+)Twoim kraju\s*<")
        .map(|re| re.is_match(html))
        .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
async fn extract_formats_from_page(
    extractor: &mut Extractor,
    html: &str,
    video_id: &str,
    page_url: &str,
    headers: &BTreeMap<String, String>,
    version: &str,
    formats: &mut Vec<Format>,
    duration: &mut Option<f64>,
) {
    let Some(player_data) = parse_player_data(html) else {
        return;
    };
    let Some(video) = player_data.get("video") else {
        return;
    };
    if video.get("file").is_none() {
        extractor.warn(&format!("Unable to extract {version} version information"));
        return;
    }
    let qualities = video
        .get("qualities")
        .and_then(|q| q.as_object())
        .cloned()
        .unwrap_or_default();
    let current_quality = video.get("quality").and_then(|q| q.as_str()).unwrap_or("");
    let video_quality = qualities
        .iter()
        .find_map(|(k, v)| (v.as_str() == Some(current_quality)).then(|| k.clone()))
        .unwrap_or_else(|| current_quality.to_string());
    if let Some(file) = video
        .get("file")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        let url = decode_cda_file(file);
        add_url_formats(extractor, formats, &video_quality, &url, headers).await;
    }
    let ts = video.get("ts").cloned().unwrap_or(Value::Null);
    let hash2 = video.get("hash2").cloned().unwrap_or(Value::Null);
    for (quality, cda_quality_val) in &qualities {
        if quality == &video_quality {
            continue;
        }
        let Some(cda_quality) = cda_quality_val.as_str() else {
            continue;
        };
        let Some(resp_url) = cda_get_link(
            extractor,
            video_id,
            cda_quality,
            &ts,
            &hash2,
            page_url,
            headers,
        )
        .await
        else {
            continue;
        };
        add_url_formats(extractor, formats, quality, &resp_url, headers).await;
    }
    if duration.is_none() {
        if let Some(d) = video.get("duration").and_then(parse_duration_value) {
            *duration = Some(d);
        }
    }
}

async fn add_url_formats(
    extractor: &mut Extractor,
    formats: &mut Vec<Format>,
    quality: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
) {
    match ext_from_url(url).as_str() {
        "mpd" => match fetch_manifest(extractor, url, headers).await {
            Ok(mpd) => {
                let mut fs = parse_mpd_formats(&mpd, url, 45);
                for f in &mut fs {
                    if !f.format_id.starts_with("dash-") {
                        f.format_id = format!("dash-{}", f.format_id);
                    }
                    f.format = Some(f.describe());
                }
                formats.extend(fs);
            }
            Err(e) => extractor.warn(&format!(
                "failed to fetch CDA DASH manifest for {quality}: {e}"
            )),
        },
        "m3u8" => match fetch_manifest(extractor, url, headers).await {
            Ok(m3u) => match parse_hls_variants(&m3u, url) {
                Ok(fs) => {
                    if fs.is_empty() {
                        // A media playlist has no variants; keep the
                        // manifest URL as a single format rather than a
                        // silent failure.
                        let mut f = Format::new(quality.to_string(), "ts");
                        f.protocol = "m3u8".to_string();
                        f.url = Some(url.to_string());
                        f.manifest_url = Some(url.to_string());
                        // Codecs are not known without parsing the segments,
                        // but the streams are present: mark them as
                        // video+audio so the format selectors accept this
                        // fallback (H.264/AAC TS is CDA's HLS output).
                        f.vcodec = "avc1".to_string();
                        f.acodec = "mp4a.40.2".to_string();
                        f.format = Some(f.describe());
                        formats.push(f);
                    } else {
                        formats.extend(fs);
                    }
                }
                Err(e) => extractor.warn(&format!(
                    "failed to parse CDA HLS manifest for {quality}: {e}"
                )),
            },
            Err(e) => extractor.warn(&format!(
                "failed to fetch CDA HLS manifest for {quality}: {e}"
            )),
        },
        _ => push_direct_format(formats, quality, url),
    }
}

async fn fetch_manifest(
    extractor: &Extractor,
    url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<String> {
    let mut hdrs = BTreeMap::new();
    if let Some(ua) = headers.get("User-Agent") {
        hdrs.insert("User-Agent".to_string(), ua.clone());
    }
    let cookie = cda_jar_cookie(extractor, url);
    get_text_with_retries(
        &extractor.http,
        url,
        &hdrs,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn cda_get_link(
    extractor: &Extractor,
    video_id: &str,
    cda_quality: &str,
    ts: &Value,
    hash2: &Value,
    page_url: &str,
    headers: &BTreeMap<String, String>,
) -> Option<String> {
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "videoGetLink",
        "id": 2,
        "params": [video_id, cda_quality, ts, hash2, {}],
    });
    let body = serde_json::to_string(&payload).ok()?;
    let url = format!("{BASE_URL}/video/{video_id}");
    let cookie = cda_cookie(extractor, &url);
    let mut hdrs = headers.clone();
    hdrs.insert("Content-Type".to_string(), "application/json".to_string());
    hdrs.insert("X-Requested-With".to_string(), "XMLHttpRequest".to_string());
    hdrs.insert("Referer".to_string(), page_url.to_string());
    hdrs.insert("Origin".to_string(), BASE_URL.to_string());
    let retries = extractor.opts.retries;
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..=retries {
        let mut req = extractor
            .http
            .post(&url)
            .header("Cookie", &cookie)
            .body(body.clone());
        for (k, v) in &hdrs {
            req = req.header(k.as_str(), v.as_str());
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if status < 400 {
                    let text = match resp.text().await {
                        Ok(t) => t,
                        Err(e) => {
                            last_err = Some(anyhow!("body read failed: {e}"));
                            if attempt < retries {
                                tokio::time::sleep(Duration::from_millis(
                                    500 * (attempt as u64 + 1),
                                ))
                                .await;
                            }
                            continue;
                        }
                    };
                    let v: Value = serde_json::from_str(&text).ok()?;
                    if v.pointer("/result/status").and_then(|s| s.as_str()) != Some("ok") {
                        return None;
                    }
                    return v
                        .pointer("/result/resp")
                        .and_then(|u| u.as_str())
                        .filter(|u| u.starts_with("http"))
                        .map(|u| u.to_string());
                }
                let msg = match resp.text().await {
                    Ok(t) => preview(&t),
                    Err(_) => "<body read failed>".to_string(),
                };
                last_err = Some(anyhow!(HttpStatus {
                    status,
                    message: msg
                }));
                if status < 500 && status != 429 {
                    break;
                }
            }
            Err(e) => last_err = Some(e.into()),
        }
        if attempt < retries {
            tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
    }
    if let Some(e) = last_err {
        extractor.warn(&format!("Failed to fetch {cda_quality} url: {e}"));
    }
    None
}

fn push_direct_format(formats: &mut Vec<Format>, quality: &str, url: &str) {
    let mut ext = ext_from_url(url);
    if ext.is_empty() {
        ext = "mp4".to_string();
    }
    let format_id = if quality.is_empty() {
        "default".to_string()
    } else {
        quality.to_string()
    };
    let mut f = Format::new(format_id, ext);
    f.url = Some(url.to_string());
    f.height = parse_quality_height(quality);
    f.resolution = f.height.map(|h| format!("{h}p"));
    // Progressive CDA files are muxed H.264+AAC MP4s.
    f.vcodec = "avc1".to_string();
    f.acodec = "mp4a.40.2".to_string();
    f.format = Some(f.describe());
    formats.push(f);
}

fn parse_quality_height(quality: &str) -> Option<i64> {
    let h = quality.strip_suffix('p')?;
    if !h.is_empty() && h.chars().all(|c| c.is_ascii_digit()) {
        h.parse().ok()
    } else {
        None
    }
}

fn parse_duration_value(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(n);
    }
    v.as_str().and_then(|s| s.trim().parse::<f64>().ok())
}

fn ext_from_url(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.rsplit('/').next().unwrap_or(path);
    last.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn urljoin(base: &str, href: &str) -> String {
    if href.starts_with("http") {
        return href.to_string();
    }
    url::Url::parse(base)
        .and_then(|b| b.join(href))
        .map(|u| u.to_string())
        .unwrap_or_else(|_| href.to_string())
}

fn attr_value(attrs: &str, name: &str) -> Option<String> {
    let re = Regex::new(&format!(
        r#"(?:^|\s){}\s*=\s*["']([^"']*)["']"#,
        regex::escape(name)
    ))
    .ok()?;
    re.captures(attrs)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// Extract the video ids of the folder listing anchors (thumbnail-link /
/// link-title-visit), skipping promos and other sidebar links. Handles both
/// attribute orders.
pub fn folder_video_ids(html: &str) -> Vec<String> {
    let re = Regex::new(r"(?s)<a\b([^>]*)>").unwrap();
    let mut ids = Vec::new();
    for cap in re.captures_iter(html) {
        let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        if !attrs.contains("/video/") {
            continue;
        }
        let class = attr_value(attrs, "class").unwrap_or_default();
        let listing = class
            .split([' ', '\t', '\n', '\r', '"', '\''])
            .any(|t| t == "thumbnail-link" || t == "link-title-visit");
        if !listing {
            continue;
        }
        let Some(href) = attr_value(attrs, "href") else {
            continue;
        };
        if let Some(rest) = href.strip_prefix("/video/") {
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
                .collect();
            if !id.is_empty() {
                ids.push(id);
            }
        }
    }
    ids
}

/// Collect `(href, "NNNp")` quality buttons from an older-style player page.
pub fn find_quality_links(html: &str) -> Vec<(String, String)> {
    let link_re = Regex::new(r"(?s)<a\b([^>]*)>(.*?)</a>").unwrap();
    let text_re = Regex::new(r"([0-9]+p)").unwrap();
    let mut out = Vec::new();
    for cap in link_re.captures_iter(html) {
        let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        if !attrs.contains("quality-btn") || !attrs.contains("data-quality") {
            continue;
        }
        let Some(href) = attr_value(attrs, "href") else {
            continue;
        };
        let text = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let Some(res) = text_re
            .captures(text)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
        else {
            continue;
        };
        out.push((href, res));
    }
    out
}

/// Extract the raw JSON text of the `player_data` attribute.
pub fn find_player_data(html: &str) -> Option<String> {
    let idx = html.find("player_data=")?;
    let rest = &html[idx + "player_data=".len()..];
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let rest = &rest[quote.len_utf8()..];
    let end = rest.find(quote)?;
    Some(rest[..end].to_string())
}

pub fn parse_player_data(html: &str) -> Option<Value> {
    let raw = find_player_data(html)?;
    serde_json::from_str(&html_unescape(&raw)).ok()
}

/// Decrypt a non-URL `video.file` value produced by CDA's player.js.
pub fn decrypt_file(input: &str) -> String {
    let mut a = input.to_string();
    for p in ["_XDDD", "_CDA", "_ADC", "_CXD", "_QWE", "_Q5", "_IKSDE"] {
        a = a.replace(p, "");
    }
    let decoded = percent_encoding::percent_decode_str(&a)
        .decode_utf8_lossy()
        .into_owned();
    let transformed: String = decoded
        .chars()
        .map(|c| {
            let f = c as u32;
            if (33..=126).contains(&f) {
                char::from_u32(33 + (f + 14) % 94).unwrap_or(c)
            } else {
                c
            }
        })
        .collect();
    let mut a = transformed.replace(".cda.mp4", "");
    for p in [".2cda.pl", ".3cda.pl"] {
        a = a.replace(p, ".cda.pl");
    }
    if a.contains("/upstream") {
        a = a.replace("/upstream", ".mp4/upstream");
        return format!("https://{a}");
    }
    format!("https://{a}.mp4")
}

fn rot13(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'a'..='z' => char::from(b'a' + (c as u8 - b'a' + 13) % 26),
            'A'..='Z' => char::from(b'A' + (c as u8 - b'A' + 13) % 26),
            _ => c,
        })
        .collect()
}

/// Decode `video.file`: rot13 for `uggc...` values, the player.js cipher
/// for bare tokens, or pass through an absolute URL.
pub fn decode_cda_file(file: &str) -> String {
    if file.starts_with("uggc") {
        let decoded = rot13(file);
        if decoded.ends_with("adc.mp4") {
            return decoded.replace("adc.mp4", ".mp4");
        }
        return decoded;
    }
    if !file.starts_with("http") {
        return decrypt_file(file);
    }
    file.to_string()
}

pub fn find_ld_video(html: &str) -> Option<Value> {
    let re = Regex::new(r#"(?s)<script[^>]*type=["']application/ld\+json["'][^>]*>(.*?)</script>"#)
        .ok()?;
    for cap in re.captures_iter(html) {
        let text = cap.get(1).map(|m| m.as_str()).unwrap_or("").trim();
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if let Some(obj) = find_video_object(&v) {
            return Some(obj);
        }
    }
    None
}

fn find_video_object(v: &Value) -> Option<Value> {
    match v {
        Value::Array(a) => a.iter().find_map(find_video_object),
        Value::Object(map) => {
            let is_video = map
                .get("@type")
                .and_then(|t| t.as_str())
                .is_some_and(|t| t.contains("VideoObject"));
            if is_video {
                return Some(v.clone());
            }
            map.values().find_map(find_video_object)
        }
        _ => None,
    }
}

fn ld_uploader(ld: &Value) -> Option<String> {
    let author = ld.get("author")?;
    if let Some(a) = author.as_array() {
        return a.iter().find_map(ld_person_name);
    }
    if let Some(s) = author.as_str().filter(|s| !s.trim().is_empty()) {
        return Some(s.trim().to_string());
    }
    ld_person_name(author)
}

fn ld_person_name(v: &Value) -> Option<String> {
    v.get("name")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            v.get("additionalName")
                .and_then(|x| x.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .map(|s| s.trim().to_string())
}

fn html_uploader(html: &str) -> Option<String> {
    for marker in ["itemprop=\"author\"", "itemprop='author'"] {
        let Some(pos) = html.find(marker) else {
            continue;
        };
        let mut end = html.len().min(pos + 4000);
        while !html.is_char_boundary(end) {
            end -= 1;
        }
        let tail = &html[pos..end];
        if let Some(gt) = tail.find('>') {
            let tag = &tail[..gt];
            if let Some(c) = attr_value(tag, "content") {
                return Some(html_unescape(&c));
            }
        }
        for nm in ["itemprop=\"name\"", "itemprop='name'"] {
            let Some(np) = tail.find(nm) else {
                continue;
            };
            let after = &tail[np + nm.len()..];
            if let Some(gt) = after.find('>') {
                let tag = &after[..gt];
                if let Some(c) = attr_value(tag, "content") {
                    return Some(html_unescape(&c));
                }
                let rest = &after[gt + 1..];
                let text = rest.split('<').next().unwrap_or("").trim();
                if !text.is_empty() {
                    return Some(html_unescape(text));
                }
            }
        }
    }
    None
}

fn find_title(html: &str) -> Option<String> {
    let re = Regex::new(r"(?is)<title[^>]*>(.*?)</title>").ok()?;
    re.captures(html)
        .and_then(|c| c.get(1))
        .map(|m| html_unescape(m.as_str().trim()))
        .filter(|s| !s.is_empty())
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

/// Build the metadata portion of an `Info` from the web player page,
/// merging JSON-LD over OpenGraph like upstream's `merge_dicts`.
pub fn build_metadata(html: &str, id: &str, raw: &str, need_confirm_age: bool) -> Info {
    let mut info = base_info(id, "cda", "CDA");
    info.webpage_url = Some(format!("{BASE_URL}/video/{id}"));
    info.original_url = Some(raw.trim().to_string());
    info.title = meta_content(html, "og:title").or_else(|| find_title(html));
    info.description = meta_content(html, "og:description");
    info.uploader = html_uploader(html);
    info.age_limit = Some(if need_confirm_age { 18 } else { 0 });
    let mut thumb_url = meta_content(html, "og:image");
    let thumb_w = meta_content(html, "og:image:width").and_then(|s| s.trim().parse::<i64>().ok());
    let thumb_h = meta_content(html, "og:image:height").and_then(|s| s.trim().parse::<i64>().ok());
    if let Some(ld) = find_ld_video(html) {
        if let Some(t) = ld
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            info.title = Some(t.trim().to_string());
        }
        if let Some(d) = ld
            .get("description")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            info.description = Some(d.to_string());
        }
        if let Some(u) = ld_uploader(&ld) {
            info.uploader = Some(u);
        }
        if let Some(u) = ld
            .get("author")
            .and_then(|a| a.get("url"))
            .and_then(|v| v.as_str())
        {
            info.uploader_url = Some(u.to_string());
            info.channel_url = Some(u.to_string());
        }
        if let Some(t) = ld
            .get("thumbnailUrl")
            .and_then(|v| v.as_str())
            .or_else(|| ld.get("image").and_then(|v| v.as_str()))
        {
            thumb_url = Some(t.to_string());
        }
        if let Some(d) = ld.get("duration").and_then(|v| v.as_str()) {
            let secs = parse_iso_duration(d);
            if secs > 0.0 {
                info.duration = Some(secs);
                info.duration_string = Some(crate::model::format_duration_string(secs));
            }
        }
        if let Some(date) = ld.get("uploadDate").and_then(|v| v.as_str()) {
            if let Some(ts) = parse_rfc3339_approx(date) {
                info.timestamp = Some(ts);
                info.upload_date = Some(epoch_to_yyyymmdd(ts));
            }
        }
    }
    info.channel = info.uploader.clone();
    if let Some(t) = thumb_url.filter(|s| !s.is_empty()) {
        info.thumbnails.push(Thumbnail {
            url: t,
            width: thumb_w,
            height: thumb_h,
            ..Default::default()
        });
    }
    info
}

async fn extract_folder(extractor: &mut Extractor, raw: &str) -> Result<Info> {
    let (channel, folder_id) =
        parse_folder(raw).ok_or_else(|| anyhow!("could not find a CDA folder in {raw}"))?;
    let folder_url = normalize_cda_https(raw)?;
    let headers = page_headers();
    let cookie = cda_cookie(extractor, &folder_url);
    let (first_html, first_final_url) = http_get_page(extractor, &folder_url, &headers, &cookie)
        .await
        .with_context(|| format!("fetching CDA folder {channel}/{folder_id}"))?;
    if !is_cda_page_url(&first_final_url) {
        bail!("CDA folder redirected to unsupported destination: {first_final_url}");
    }
    let title = meta_content(&first_html, "og:title").or_else(|| find_title(&first_html));
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for page in 1..=MAX_FOLDER_PAGES {
        let page_url = format!("{BASE_URL}/{channel}/folder/{folder_id}/vfilm/{page}");
        let html = match http_get_page(
            extractor,
            &page_url,
            &headers,
            &cda_cookie(extractor, &page_url),
        )
        .await
        {
            Ok((h, _)) => h,
            Err(e) => {
                let status = e.downcast_ref::<HttpStatus>().map(|h| h.status);
                // A missing page means the end of the folder, not a failure:
                // normal termination. Any other error propagates.
                if matches!(status, Some(404 | 410 | 451)) {
                    break;
                }
                return Err(e).with_context(|| {
                    format!("fetching CDA folder {channel}/{folder_id} page {page}")
                });
            }
        };
        let mut new_count = 0;
        for id in folder_video_ids(&html) {
            if seen.insert(id.clone()) {
                ids.push(id);
                new_count += 1;
            }
        }
        if new_count == 0 {
            break;
        }
    }
    if ids.is_empty() {
        for id in folder_video_ids(&first_html) {
            if seen.insert(id.clone()) {
                ids.push(id);
            }
        }
    }
    let count = ids.len() as i64;
    let mut playlist = Info {
        typ: Some("playlist".to_string()),
        id: folder_id.clone(),
        title: title.clone(),
        playlist_title: title,
        playlist_id: Some(folder_id),
        extractor: Some("cda".to_string()),
        extractor_key: Some("CDAFolder".to_string()),
        webpage_url: Some(raw.trim().to_string()),
        original_url: Some(raw.trim().to_string()),
        playlist_count: Some(count),
        ..Default::default()
    };
    for (i, vid) in ids.into_iter().enumerate() {
        let url = format!("{BASE_URL}/video/{vid}");
        let mut e = base_info(&vid, "cda", "CDA");
        e.webpage_url = Some(url.clone());
        e.original_url = Some(url.clone());
        e.flat_url = Some(url);
        e.is_flat = true;
        e.playlist_index = Some((i + 1) as i64);
        e.playlist_count = Some(count);
        playlist.entries.push(e);
    }
    Ok(playlist)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cda_video_urls() {
        assert_eq!(
            parse_video_id("http://www.cda.pl/video/5749950c").unwrap(),
            "5749950c"
        );
        assert_eq!(
            parse_video_id("http://ebd.cda.pl/0x0/5749950c").unwrap(),
            "5749950c"
        );
        assert_eq!(
            parse_video_id("https://m.cda.pl/video/617297677").unwrap(),
            "617297677"
        );
        assert!(parse_video_id("https://example.com/video/5749950c").is_err());
        assert!(parse_video_id("https://www.cda.pl/video/UPPER").is_err());
        assert!(parse_video_id("https://ebd.cda.pl/abc/5749950c").is_err());
    }

    #[test]
    fn parses_cda_folder_urls() {
        assert_eq!(
            parse_folder("https://www.cda.pl/domino264/folder/31188385"),
            Some(("domino264".to_string(), "31188385".to_string()))
        );
        assert_eq!(
            parse_folder("https://m.cda.pl/smiechawaTV/folder/2664592/vfilm"),
            Some(("smiechawaTV".to_string(), "2664592".to_string()))
        );
        assert_eq!(parse_folder("https://www.cda.pl/video/5749950c"), None);
        assert_eq!(parse_folder("https://example.com/x/folder/1"), None);
    }

    #[test]
    fn decrypts_player_file() {
        assert_eq!(
            decrypt_file("_XDDDG4K6a_%60%5D452%5DA%3D%5E234%5E567_CDA"),
            "https://vcze201.cda.pl/abc/def.mp4"
        );
        assert_eq!(
            decode_cda_file("uggcf://rknzcyr.pbz/nq.zc4"),
            "https://example.com/ad.mp4"
        );
        assert_eq!(
            decode_cda_file("https://example.com/v.mp4"),
            "https://example.com/v.mp4"
        );
    }

    #[test]
    fn parses_player_data_attribute() {
        let html = r#"<div id="p" player_data='{"video":{"id":"abc","file":"","quality":"auto","qualities":{"480p":"lq","auto":"auto"},"duration":"137","ts":123,"hash2":"h"}}'></div>"#;
        let v = parse_player_data(html).unwrap();
        let video = v.get("video").unwrap();
        assert_eq!(video.get("duration").and_then(|d| d.as_str()), Some("137"));
        assert_eq!(
            video
                .get("qualities")
                .and_then(|q| q.get("480p"))
                .and_then(|q| q.as_str()),
            Some("lq")
        );
    }

    #[test]
    fn extracts_metadata_from_og_and_json_ld() {
        let html = r#"<html><head>
<meta property="og:title" content="Fallback title" />
<meta property="og:description" content="Wrażenia murowane!" />
<meta property="og:image" content="https://icdn.2cda.pl/thumb.jpg" />
<script type="application/ld+json">
[{"@type":"VideoObject","name":"Lądowanie na lotnisku na Maderze","description":"Wrażenia murowane!","uploadDate":"2016-02-20T11:36:58+01:00","duration":"T2M17S","thumbnailUrl":"https://icdn.2cda.pl/ld.jpg","author":{"@type":"Person","url":"https://www.cda.pl/crash404","additionalName":"crash404","name":"crash404"}}]
</script></head></html>"#;
        let info = build_metadata(html, "57413289", "https://www.cda.pl/video/57413289", false);
        assert_eq!(info.id, "57413289");
        assert_eq!(
            info.title.as_deref(),
            Some("Lądowanie na lotnisku na Maderze")
        );
        assert_eq!(info.description.as_deref(), Some("Wrażenia murowane!"));
        assert_eq!(info.uploader.as_deref(), Some("crash404"));
        assert_eq!(
            info.uploader_url.as_deref(),
            Some("https://www.cda.pl/crash404")
        );
        assert_eq!(info.duration, Some(137.0));
        assert_eq!(info.upload_date.as_deref(), Some("20160220"));
        assert_eq!(info.timestamp, Some(1455964618));
        assert_eq!(info.age_limit, Some(0));
        assert_eq!(
            info.thumbnails.first().map(|t| t.url.as_str()),
            Some("https://icdn.2cda.pl/ld.jpg")
        );
    }

    #[test]
    fn folder_ids_skip_promo_bar_links() {
        let html = r#"<a class="cda-bar__link cda-bar__media cda-bar__media--photo" href="/video/33595679fc">promo</a><a href="/video/2898153ad" class="thumbnail-link">a</a><a class="link-title-visit" href="/video/56262642">b</a>"#;
        let ids = folder_video_ids(html);
        assert_eq!(ids, vec!["2898153ad".to_string(), "56262642".to_string()]);
    }

    #[test]
    fn html_uploader_does_not_panic_on_multibyte_boundary() {
        let mut html = String::from("<span itemprop=\"author\">");
        html.push_str(&"x".repeat(3900));
        html.push('ą');
        html.push_str("tail");
        let _ = html_uploader(&html);
    }

    #[test]
    fn finds_quality_buttons() {
        let html = r#"<a data-quality="480p" href="/video/abc/vfilm?q=480" class="quality-btn">480p</a><a href="/x" class="other">720p</a>"#;
        let links = find_quality_links(html);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].0, "/video/abc/vfilm?q=480");
        assert_eq!(links[0].1, "480p");
    }

    #[test]
    fn direct_formats_are_muxed_and_sized() {
        let mut formats = Vec::new();
        push_direct_format(&mut formats, "480p", "https://cdn.example/video.mp4");
        assert_eq!(formats.len(), 1);
        let f = &formats[0];
        assert_eq!(f.format_id, "480p");
        assert_eq!(f.height, Some(480));
        assert!(f.is_muxed());
        assert_eq!(f.ext, "mp4");
    }

    #[test]
    fn cookies_only_attach_to_cda_https_hosts() {
        assert!(is_cda_https_url("https://www.cda.pl/video/abc"));
        assert!(is_cda_https_url("https://vcze201.cda.pl/a/b.mp4"));
        // HTTP is rejected so cookies are never sent in plaintext.
        assert!(!is_cda_https_url("http://www.cda.pl/video/abc"));
        // Third-party hosts never qualify for jar cookies from CDA code.
        assert!(!is_cda_https_url("https://example.com/manifest.mpd"));
        assert!(!is_cda_https_url("https://notcda.pl/x"));
    }

    #[test]
    fn normalizes_cda_urls_to_https() {
        assert_eq!(
            normalize_cda_https("http://www.cda.pl/alice/folder/1/vfilm").unwrap(),
            "https://www.cda.pl/alice/folder/1/vfilm"
        );
        assert_eq!(
            normalize_cda_https("https://m.cda.pl/video/abc").unwrap(),
            "https://m.cda.pl/video/abc"
        );
        assert!(normalize_cda_https("https://example.com/folder/1").is_err());
        assert!(normalize_cda_https("ftp://www.cda.pl/file").is_err());
    }
}
