//! Rumble extractor via the embedJS player endpoint.
use super::base_info;
use crate::extractor::parse_hls_variants;
use crate::model::{Format, Info, SubtitleFormat, Thumbnail};
use crate::net::{curl_fetch, get_text_with_retries};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

pub fn is_rumble_host(host: &str) -> bool {
    host == "rumble.com" || host.ends_with(".rumble.com")
}

#[derive(Debug, Clone, PartialEq)]
pub enum RumbleKind {
    Watch(String), // full page URL slug segment e.g. vdmum1-...
    Embed(String), // embed id e.g. vb0ofn
}

pub fn parse_kind(raw: &str) -> Result<RumbleKind> {
    let url = url::Url::parse(raw.trim()).with_context(|| format!("invalid Rumble URL: {raw}"))?;
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() >= 2 && segments[0] == "embed" {
        return Ok(RumbleKind::Embed(segments[1].to_string()));
    }
    if let Some(first) = segments.first() {
        if first.starts_with('v') && first.len() > 4 && first.ends_with(".html") {
            return Ok(RumbleKind::Watch(first.to_string()));
        }
    }
    bail!("unsupported Rumble URL: {raw}")
}

fn browser_headers() -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert("User-Agent".to_string(), "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string());
    h.insert(
        "Accept".to_string(),
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
    );
    h.insert("Accept-Language".to_string(), "en-US,en;q=0.9".to_string());
    h.insert(
        "Sec-CH-UA".to_string(),
        "\"Chromium\";v=\"131\", \"Google Chrome\";v=\"131\", \"Not_A Brand\";v=\"99\"".to_string(),
    );
    h.insert("Sec-CH-UA-Mobile".to_string(), "?0".to_string());
    h.insert("Sec-CH-UA-Platform".to_string(), "\"Linux\"".to_string());
    h.insert("Sec-Fetch-Site".to_string(), "none".to_string());
    h.insert("Sec-Fetch-Mode".to_string(), "navigate".to_string());
    h.insert("Sec-Fetch-Dest".to_string(), "document".to_string());
    h.insert("Upgrade-Insecure-Requests".to_string(), "1".to_string());
    h
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let embed_id = match parse_kind(raw)? {
        RumbleKind::Embed(id) => id,
        RumbleKind::Watch(slug) => resolve_embed_id(extractor, &slug, raw.trim()).await?,
    };
    let api = format!("https://rumble.com/embedJS/u3/?request=video&ver=2&v={embed_id}");
    let headers = browser_headers();
    let cookie = extractor.cookie_header_for_url(&api);
    let text = match get_text_with_retries(
        &extractor.http,
        &api,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => curl_fetch(&api, &headers, None)
            .await
            .ok_or(e)
            .with_context(|| format!("fetching Rumble embedJS for {embed_id}"))?,
    };
    let player: Value = serde_json::from_str(&text).context("parsing Rumble embedJS JSON")?;
    build_info(extractor, &player, &embed_id, raw, &headers).await
}

async fn resolve_embed_id(
    extractor: &crate::extractor::Extractor,
    slug: &str,
    _raw: &str,
) -> Result<String> {
    let headers = browser_headers();
    let page_url = format!("https://rumble.com/{slug}");
    // Seed Cloudflare cookies from the homepage first (shared client jar).
    let _ = get_text_with_retries(&extractor.http, "https://rumble.com/", &headers, None, 0).await;
    let cookie = extractor.cookie_header_for_url(&page_url);
    let html =
        match get_text_with_retries(&extractor.http, &page_url, &headers, cookie.as_deref(), 1)
            .await
        {
            Ok(t) => t,
            Err(_) => {
                // Curl with a cookie jar: homepage then watch page.
                let jar = std::env::temp_dir()
                    .join(format!("yt-dlp-rs-rumble-{}.cookies", std::process::id()));
                let _ = curl_with_jar("https://rumble.com/", &headers, &jar, true).await;
                let fetched = curl_with_jar(&page_url, &headers, &jar, false).await;
                let _ = std::fs::remove_file(&jar);
                fetched.ok_or_else(|| {
                    anyhow::anyhow!(
                        "failed to fetch Rumble watch page (Cloudflare may be blocking)"
                    )
                })?
            }
        };
    find_embed_id(&html).ok_or_else(|| anyhow::anyhow!("no embed id found on Rumble watch page"))
}

async fn curl_with_jar(
    url: &str,
    headers: &BTreeMap<String, String>,
    jar: &std::path::Path,
    write: bool,
) -> Option<String> {
    let mut cmd = tokio::process::Command::new("curl");
    cmd.arg("-sL").arg("--max-time").arg("30");
    if write {
        cmd.arg("-c").arg(jar);
    } else {
        cmd.arg("-b").arg(jar).arg("-c").arg(jar);
    }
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

pub fn find_embed_id(html: &str) -> Option<String> {
    // ld+json VideoObject embedUrl first.
    if let Some(ld) = crate::extractor::sites::snapchat::find_video_object(html) {
        if let Some(u) = ld.get("embedUrl").and_then(|v| v.as_str()) {
            if let Some(pos) = u.find("/embed/") {
                let rest = &u[pos + "/embed/".len()..];
                let id: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect();
                if !id.is_empty() {
                    return Some(id);
                }
            }
        }
    }
    let re = regex::Regex::new(r"/embed/([a-z0-9]+)/").ok()?;
    re.captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

pub async fn build_info(
    extractor: &mut crate::extractor::Extractor,
    player: &Value,
    embed_id: &str,
    raw: &str,
    headers: &BTreeMap<String, String>,
) -> Result<Info> {
    let mut info = base_info(embed_id, "rumble", "Rumble");
    info.title = player
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.duration = player.get("duration").and_then(|v| v.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    let author = player.get("author");
    info.uploader = author
        .and_then(|a| a.get("name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.channel = info.uploader.clone();
    if let Some(u) = author.and_then(|a| a.get("url")).and_then(|v| v.as_str()) {
        info.uploader_url = Some(u.to_string());
        info.channel_url = Some(u.to_string());
    }
    let live = player.get("live").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
    info.is_live = Some(live);
    info.live_status = Some(if live {
        "is_live".to_string()
    } else {
        "not_live".to_string()
    });
    info.webpage_url = Some(raw.to_string());
    info.original_url = Some(raw.to_string());
    if let Some(thumb) = player.get("i").and_then(|v| v.as_str()) {
        if thumb.starts_with("http") {
            info.thumbnails.push(Thumbnail {
                url: thumb.to_string(),
                ..Default::default()
            });
        }
    }

    let mut formats = Vec::new();
    // ua maps: mp4/webm qualities and hls (live) renditions.
    if let Some(ua) = player.get("ua").and_then(|v| v.as_object()) {
        for (container, renditions) in ua {
            let Some(renditions) = renditions.as_object() else {
                continue;
            };
            for (label, entry) in renditions {
                let url = entry.get("url").and_then(|v| v.as_str()).unwrap_or("");
                if url.is_empty() {
                    continue;
                }
                let meta = entry.get("meta");
                let w = meta
                    .and_then(|m| m.get("w"))
                    .and_then(|v| v.as_i64())
                    .filter(|x| *x > 0);
                let h = meta
                    .and_then(|m| m.get("h"))
                    .and_then(|v| v.as_i64())
                    .filter(|x| *x > 0)
                    .or_else(|| label.parse::<i64>().ok());
                if container == "hls" {
                    let cookie = extractor.cookie_header_for_url(url);
                    let fetched = match get_text_with_retries(
                        &extractor.http,
                        url,
                        headers,
                        cookie.as_deref(),
                        1,
                    )
                    .await
                    {
                        Ok(t) => Ok(t),
                        Err(e) => curl_fetch(url, headers, None).await.ok_or(e),
                    };
                    match fetched {
                        Ok(manifest) => match parse_hls_variants(&manifest, url) {
                            Ok(mut fs) => {
                                for f in &mut fs {
                                    f.source_preference = Some(50);
                                }
                                formats.append(&mut fs);
                            }
                            Err(e) => extractor.warn(&format!("failed to parse Rumble HLS: {e}")),
                        },
                        Err(e) => extractor.warn(&format!("failed to fetch Rumble HLS: {e}")),
                    }
                    continue;
                }
                let is_audio_only = label.eq_ignore_ascii_case("audio");
                let mut f = Format::new(label.clone(), container.clone());
                f.vcodec = if is_audio_only {
                    "none".to_string()
                } else if container == "webm" {
                    "vp9".to_string()
                } else {
                    "avc1.640028".to_string()
                };
                f.acodec = if container == "webm" {
                    "opus".to_string()
                } else {
                    "mp4a.40.2".to_string()
                };
                f.width = w;
                f.height = h;
                f.filesize = meta.and_then(|m| m.get("size")).and_then(|v| v.as_u64());
                f.filesize_approx = f.filesize;
                let bitrate = meta
                    .and_then(|m| m.get("bitrate"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                f.tbr = if bitrate > 10000 {
                    Some(bitrate as f64 / 1000.0)
                } else if bitrate > 0 {
                    Some(bitrate as f64)
                } else {
                    None
                };
                f.resolution = match (w, h) {
                    (Some(a), Some(b)) => Some(format!("{a}x{b}")),
                    (_, Some(b)) => Some(format!("{b}p")),
                    _ => None,
                };
                f.url = Some(url.to_string());
                f.source_preference = Some(50);
                formats.push(f);
            }
        }
    }
    // Default rendition fallback (u.mp4).
    if formats.is_empty() {
        if let Some(u) = player
            .get("u")
            .and_then(|x| x.get("mp4"))
            .and_then(|m| m.get("url"))
            .and_then(|v| v.as_str())
        {
            let mut f = Format::new("default", "mp4");
            f.vcodec = "avc1.640028".to_string();
            f.acodec = "mp4a.40.2".to_string();
            f.url = Some(u.to_string());
            formats.push(f);
        }
    }
    // Subtitles from cc map.
    if let Some(cc) = player.get("cc").and_then(|v| v.as_object()) {
        for (lang, entry) in cc {
            if let Some(path) = entry.get("path").and_then(|v| v.as_str()) {
                let url = if path.starts_with("http") {
                    path.to_string()
                } else {
                    format!("https://rumble.com{path}")
                };
                info.subtitles
                    .entry(lang.clone())
                    .or_default()
                    .push(SubtitleFormat {
                        ext: "vtt".to_string(),
                        url,
                        name: None,
                        client: Some("rumble".to_string()),
                    });
            }
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no downloadable formats in Rumble embed {embed_id}");
    }
    info.formats = formats;
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_kinds() {
        assert_eq!(
            parse_kind("https://rumble.com/vdmum1-moose.html").unwrap(),
            RumbleKind::Watch("vdmum1-moose.html".into())
        );
        assert_eq!(
            parse_kind("https://rumble.com/embed/vb0ofn/").unwrap(),
            RumbleKind::Embed("vb0ofn".into())
        );
    }
    #[test]
    fn embed_id_from_ldjson() {
        let html = "<script type=\"application/ld+json\">[{\"@type\":\"VideoObject\",\"embedUrl\":\"https://rumble.com/embed/vb0ofn/\"}]</script>";
        assert_eq!(find_embed_id(html).as_deref(), Some("vb0ofn"));
    }
}
