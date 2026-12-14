//! NicoNico (nicovideo.jp) extractor via the guest watch API + domand HLS.
use super::base_info;
use crate::extractor::parse_hls_variants;
use crate::extractor::player::parse_rfc3339_approx;
use crate::model::{Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub fn is_niconico_host(host: &str) -> bool {
    host == "nicovideo.jp" || host.ends_with(".nicovideo.jp")
}

pub fn parse_video_id(raw: &str) -> Result<String> {
    let url =
        url::Url::parse(raw.trim()).with_context(|| format!("invalid NicoNico URL: {raw}"))?;
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() >= 2 && (segments[0] == "watch" || segments[0] == "shorts") {
        return Ok(segments[1].to_string());
    }
    bail!("could not find a NicoNico video ID in {raw}")
}

fn api_headers() -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36"
            .to_string(),
    );
    h.insert("X-Frontend-Id".to_string(), "6".to_string());
    h.insert("X-Frontend-Version".to_string(), "0".to_string());
    h
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let video_id = parse_video_id(raw)?;
    // Seed the nicosid session cookie the domand delivery checks.
    let headers = api_headers();
    let _ = get_text_with_retries(
        &extractor.http,
        &format!("https://www.nicovideo.jp/watch/{video_id}"),
        &headers,
        None,
        0,
    )
    .await;
    let logged_in = extractor
        .jar
        .cookies
        .iter()
        .any(|c| c.name == "user_session" && c.domain.contains("nicovideo"));
    let path = if logged_in { "v3" } else { "v3_guest" };
    let track = format!(
        "AAAAAAAAAA_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let api_url =
        format!("https://www.nicovideo.jp/api/watch/{path}/{video_id}?actionTrackId={track}");
    let cookie = extractor.cookie_header_for_url(&api_url);
    let text = get_text_with_retries(
        &extractor.http,
        &api_url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching NicoNico watch API for {video_id}"))?;
    let api_resp: Value = serde_json::from_str(&text).context("parsing NicoNico watch API JSON")?;
    let status = api_resp
        .get("meta")
        .and_then(|m| m.get("status"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let data = api_resp.get("data").cloned().unwrap_or(Value::Null);
    if status != 200 {
        let reason = data
            .get("reasonCode")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let err_code = api_resp
            .get("meta")
            .and_then(|m| m.get("errorCode"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return Err(match reason {
            "DOMESTIC_VIDEO" | "HIGH_RISK_COUNTRY_VIDEO" => {
                anyhow::anyhow!("NicoNico video {video_id} is geo-restricted to Japan")
            }
            "CHANNEL_MEMBER_ONLY" | "PPV_VIDEO" | "PREMIUM_ONLY" => anyhow::anyhow!(
                "NicoNico video {video_id} requires login/subscription ({err_code}/{reason})"
            ),
            _ => anyhow::anyhow!("NicoNico API error {err_code} for {video_id}"),
        });
    }
    build_info(extractor, &data, &video_id, raw, &headers).await
}

pub async fn build_info(
    extractor: &mut crate::extractor::Extractor,
    data: &Value,
    video_id: &str,
    raw: &str,
    headers: &BTreeMap<String, String>,
) -> Result<Info> {
    let video = data.get("video").cloned().unwrap_or(Value::Null);
    let mut info = base_info(video_id, "niconico", "Niconico");
    info.title = video
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    info.description = video
        .get("description")
        .and_then(|v| v.as_str())
        .map(strip_html);
    info.duration = video.get("duration").and_then(|v| v.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    let owner = data.get("owner");
    let channel = data.get("channel");
    info.uploader = owner
        .and_then(|o| o.get("nickname"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            channel
                .and_then(|c| c.get("name"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
    info.channel = channel
        .and_then(|c| c.get("name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| info.uploader.clone());
    info.uploader_id = owner
        .and_then(|o| o.get("id"))
        .and_then(|v| {
            v.as_i64()
                .map(|i| i.to_string())
                .or_else(|| v.as_str().map(|s| s.to_string()))
        })
        .or_else(|| {
            channel
                .and_then(|c| c.get("id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
    info.channel_id = channel
        .and_then(|c| c.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| info.uploader_id.clone());
    if let Some(genre) = data
        .get("genre")
        .and_then(|g| g.get("label"))
        .and_then(|v| v.as_str())
    {
        info.categories = vec![genre.to_string()];
    }
    if let Some(count) = video.get("count") {
        info.view_count = count.get("view").and_then(|v| v.as_i64());
        info.like_count = count.get("like").and_then(|v| v.as_i64());
        info.comment_count = count.get("comment").and_then(|v| v.as_i64());
    }
    if let Some(tags) = data
        .get("tag")
        .and_then(|t| t.get("items"))
        .and_then(|v| v.as_array())
    {
        info.tags = tags
            .iter()
            .filter_map(|t| {
                t.get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .collect();
    }
    for key in ["registeredAt", "publishedAt", "createdAt", "uploadDate"] {
        if let Some(c) = video.get(key).and_then(|v| v.as_str()) {
            info.timestamp = parse_rfc3339_approx(c);
            if let Some(ts) = info.timestamp {
                let d = epoch_to_yyyymmdd(ts);
                info.upload_date = Some(d.clone());
                info.release_date = Some(d);
            }
            break;
        }
    }
    info.webpage_url = Some(format!("https://www.nicovideo.jp/watch/{video_id}"));
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(thumb_obj) = video.get("thumbnail") {
        for key in ["largeUrl", "url", "middleUrl", "ogpUrl"] {
            if let Some(u) = thumb_obj.get(key).and_then(|v| v.as_str()) {
                info.thumbnails.push(Thumbnail {
                    url: u.to_string(),
                    ..Default::default()
                });
                break;
            }
        }
    }

    let domand = data
        .get("media")
        .and_then(|m| m.get("domand"))
        .cloned()
        .unwrap_or(Value::Null);
    let videos = domand
        .get("videos")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let audios = domand
        .get("audios")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let access_key = domand
        .get("accessRightKey")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let track_id = data
        .get("client")
        .and_then(|c| c.get("watchTrackId"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let video_ids: Vec<String> = videos
        .iter()
        .filter(|v| {
            v.get("isAvailable")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
        })
        .filter_map(|v| v.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()))
        .collect();
    let audio_ids: Vec<String> = audios
        .iter()
        .filter(|a| {
            a.get("isAvailable")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
        })
        .filter_map(|a| a.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()))
        .collect();
    if video_ids.is_empty() || audio_ids.is_empty() || access_key.is_empty() || track_id.is_empty()
    {
        bail!(
            "NicoNico video {video_id} is not available for guest playback (login may be required)"
        );
    }
    let mut outputs = Vec::new();
    for vid in &video_ids {
        for aid in &audio_ids {
            outputs.push(json!([vid, aid]));
        }
    }
    let rights_url = format!(
        "https://nvapi.nicovideo.jp/v1/watch/{video_id}/access-rights/hls?actionTrackId={track_id}"
    );
    let mut post_headers = headers.clone();
    post_headers.insert(
        "Accept".to_string(),
        "application/json;charset=utf-8".to_string(),
    );
    post_headers.insert("Content-Type".to_string(), "application/json".to_string());
    post_headers.insert("X-Access-Right-Key".to_string(), access_key);
    post_headers.insert(
        "X-Request-With".to_string(),
        "https://www.nicovideo.jp".to_string(),
    );
    let body = json!({"outputs": outputs}).to_string();
    let master_url = fetch_master_url(extractor, &rights_url, &post_headers, &body).await?;
    let mut referer_headers = headers.clone();
    referer_headers.insert(
        "Referer".to_string(),
        format!("https://www.nicovideo.jp/watch/{video_id}"),
    );
    let cookie = extractor.cookie_header_for_url(&master_url);
    let manifest = match get_text_with_retries(
        &extractor.http,
        &master_url,
        &referer_headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => crate::net::curl_fetch(&master_url, &referer_headers, None)
            .await
            .ok_or(e)
            .context("fetching NicoNico HLS manifest")?,
    };
    let mut formats = parse_hls_variants(&manifest, &master_url)?;
    for f in &mut formats {
        f.source_preference = Some(50);
        f.http_headers.insert(
            "Referer".to_string(),
            format!("https://www.nicovideo.jp/watch/{video_id}"),
        );
        if f.format_id.starts_with("audio-audio-") {
            f.format_id = f.format_id.trim_start_matches("audio-").to_string();
        }
        if !f.has_video() {
            if let Some(a) = audios.iter().find(|a| {
                a.get("id")
                    .and_then(|v| v.as_str())
                    .map(|id| f.format_id.contains(id) || id.contains(&f.format_id))
                    .unwrap_or(false)
            }) {
                f.format_id = a
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&f.format_id)
                    .to_string();
                f.abr = a
                    .get("bitRate")
                    .and_then(|v| v.as_f64())
                    .map(|b| b / 1000.0)
                    .or(f.abr);
                f.tbr = f.abr;
            }
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no formats returned by NicoNico HLS for {video_id}");
    }
    info.formats = formats;
    Ok(info)
}

async fn fetch_master_url(
    extractor: &crate::extractor::Extractor,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: &str,
) -> Result<String> {
    let cookie = extractor.cookie_header_for_url(url);
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut req = extractor.http.post(url).body(body.to_string());
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(c) = &cookie {
            req = req.header("Cookie", c.as_str());
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                let text = resp.text().await.unwrap_or_default();
                let v: Value =
                    serde_json::from_str(&text).context("parsing NicoNico access-rights JSON")?;
                let content_url = v
                    .get("data")
                    .and_then(|d| d.get("contentUrl"))
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                return content_url.ok_or_else(|| {
                    anyhow::anyhow!("NicoNico access-rights response had no contentUrl")
                });
            }
            Ok(resp) => {
                if attempt == 2 {
                    if let Some(text) = crate::net::curl_fetch(url, headers, Some(body)).await {
                        let v: Value = serde_json::from_str(&text)
                            .context("parsing NicoNico access-rights JSON")?;
                        return v
                            .get("data")
                            .and_then(|d| d.get("contentUrl"))
                            .and_then(|x| x.as_str())
                            .map(|s| s.to_string())
                            .ok_or_else(|| {
                                anyhow::anyhow!("NicoNico access-rights response had no contentUrl")
                            });
                    }
                }
                if attempt > extractor.opts.retries {
                    bail!(
                        "NicoNico access-rights returned HTTP {}",
                        resp.status().as_u16()
                    );
                }
            }
            Err(e) => {
                if attempt > extractor.opts.retries {
                    return Err(e.into());
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(400 * attempt as u64)).await;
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
            parse_video_id("https://www.nicovideo.jp/watch/sm8628149").unwrap(),
            "sm8628149"
        );
        assert_eq!(
            parse_video_id("https://www.nicovideo.jp/watch/1173108780").unwrap(),
            "1173108780"
        );
        assert_eq!(
            parse_video_id("https://www.nicovideo.jp/shorts/ss46441082").unwrap(),
            "ss46441082"
        );
    }
}
