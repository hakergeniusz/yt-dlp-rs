//! Twitch extractor: VODs, clips and live channels via GraphQL + Usher HLS.
use super::base_info;
use crate::extractor::parse_hls_variants;
use crate::extractor::player::parse_rfc3339_approx;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const CLIENT_ID: &str = "ue6666qo983tsx6so1t0vnawi233wa";
const GQL_URL: &str = "https://gql.twitch.tv/gql";
const USHER: &str = "https://usher.ttvnw.net";
const HASH_VIDEO_METADATA: &str =
    "45111672eea2e507f8ba44d101a61862f9c56b11dee09a15634cb75cb9b9084d";
const HASH_SHARE_CLIP: &str = "2db6a3b20eabf510bd3cf465ae2408834b59eb6b8af89ca73ab1486cacecfb63";

#[derive(Debug, Clone, PartialEq)]
pub enum TwitchKind {
    Vod(String),
    Clip(String),
    Live(String),
}

pub fn parse_kind(raw: &str) -> Result<TwitchKind> {
    let url = url::Url::parse(raw.trim()).with_context(|| format!("invalid Twitch URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if !(host == "twitch.tv" || host.ends_with(".twitch.tv") || host == "clips.twitch.tv") {
        bail!("unsupported Twitch URL: {raw}");
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if host == "clips.twitch.tv" {
        if let Some(slug) = segments.first() {
            return Ok(TwitchKind::Clip(slug.to_string()));
        }
        bail!("could not find clip slug in {raw}");
    }
    if let Some(pos) = segments.iter().position(|s| *s == "clip" || *s == "clips") {
        if let Some(slug) = segments.get(pos + 1) {
            return Ok(TwitchKind::Clip(slug.to_string()));
        }
    }
    if let Some(pos) = segments.iter().position(|s| *s == "videos") {
        if let Some(id) = segments.get(pos + 1) {
            return Ok(TwitchKind::Vod(id.to_string()));
        }
    }
    if let Some(v) = url.query_pairs().find(|(k, _)| k == "vodID") {
        return Ok(TwitchKind::Vod(v.1.into_owned()));
    }
    if segments.len() == 1 {
        let reserved = [
            "videos",
            "clips",
            "directory",
            "following",
            "downloads",
            "settings",
            "subscriptions",
            "login",
            "signup",
            "p",
            "popout",
            "embed",
            "jobs",
            "turbo",
            "drops",
            "prime",
            "bits",
            "esports",
            "store",
            "team",
            "watch",
        ];
        if !reserved.contains(&segments[0].to_ascii_lowercase().as_str()) {
            return Ok(TwitchKind::Live(segments[0].to_string()));
        }
    }
    bail!("unsupported Twitch URL: {raw}")
}

async fn gql(extractor: &crate::extractor::Extractor, ops: &Value) -> Result<Value> {
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36"
            .to_string(),
    );
    headers.insert("Client-Id".to_string(), CLIENT_ID.to_string());
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    if let Some(auth) = extractor
        .jar
        .cookies
        .iter()
        .find(|c| c.name == "auth-token" && c.domain.contains("twitch"))
    {
        headers.insert("Authorization".to_string(), format!("OAuth {}", auth.value));
    }
    let cookie = extractor.cookie_header_for_url(GQL_URL);
    let body = serde_json::to_string(ops)?;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut req = extractor.http.post(GQL_URL);
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(c) = &cookie {
            req = req.header("Cookie", c.as_str());
        }
        let resp = req
            .body(body.clone())
            .send()
            .await
            .context("Twitch GraphQL request")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status.is_success() {
            let v: Value =
                serde_json::from_str(&text).context("parsing Twitch GraphQL response")?;
            if let Some(errs) = v
                .as_array()
                .and_then(|a| a.first())
                .and_then(|x| x.get("errors"))
                .or_else(|| v.get("errors"))
            {
                let msg = errs.to_string();
                if attempt <= extractor.opts.retries {
                    continue;
                }
                bail!("Twitch GraphQL error: {msg}");
            }
            return Ok(v);
        }
        if attempt > extractor.opts.retries {
            bail!("Twitch GraphQL returned HTTP {}", status.as_u16());
        }
        tokio::time::sleep(std::time::Duration::from_millis(400 * attempt as u64)).await;
    }
}

async fn access_token(
    extractor: &crate::extractor::Extractor,
    method: &str,
    param: &str,
    id: &str,
) -> Result<(String, String)> {
    let query = format!(
        r#"{{ {method}({param}: "{id}", params: {{platform: "web", playerBackend: "mediaplayer", playerType: "site"}}) {{ value signature }} }}"#
    );
    let v = gql(extractor, &json!({"query": query})).await?;
    let tok = v
        .get("data")
        .and_then(|d| d.get(method))
        .ok_or_else(|| anyhow::anyhow!("no {method} in Twitch response"))?;
    let value = tok
        .get("value")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let signature = tok
        .get("signature")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if value.is_empty() || signature.is_empty() {
        bail!("Twitch returned an empty playback token");
    }
    Ok((value, signature))
}

fn usher_url(path: &str, token: &str, signature: &str) -> String {
    let p_rand = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_nanos() % 9000000 + 1000000) as u64)
        .unwrap_or(1234567);
    let mut u = format!("{USHER}/{path}?allow_source=true&allow_audio_only=true&allow_spectre=true&p={p_rand}&platform=web&player=twitchweb&supported_codecs=av1,h265,h264&playlist_include_framerate=true&sig={signature}&token=");
    u.push_str(
        &percent_encoding::utf8_percent_encode(token, percent_encoding::NON_ALPHANUMERIC)
            .to_string(),
    );
    u
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    match parse_kind(raw)? {
        TwitchKind::Vod(id) => extract_vod(extractor, &id, raw).await,
        TwitchKind::Clip(slug) => extract_clip(extractor, &slug, raw).await,
        TwitchKind::Live(login) => extract_live(extractor, &login, raw).await,
    }
}

async fn extract_vod(
    extractor: &mut crate::extractor::Extractor,
    id: &str,
    raw: &str,
) -> Result<Info> {
    let ops = json!([{"operationName": "VideoMetadata", "variables": {"channelLogin": "", "videoID": id}, "extensions": {"persistedQuery": {"version": 1, "sha256Hash": HASH_VIDEO_METADATA}}}]);
    let v = gql(extractor, &ops).await?;
    let video = v
        .as_array()
        .and_then(|a| a.first())
        .and_then(|x| x.get("data"))
        .and_then(|d| d.get("video"))
        .cloned();
    let Some(video) = video.filter(|x| !x.is_null()) else {
        bail!("Twitch video {id} does not exist");
    };
    let (token, signature) = access_token(extractor, "videoPlaybackAccessToken", "id", id).await?;
    let master_url = usher_url(&format!("vod/{id}.m3u8"), &token, &signature);
    let mut info = base_info(id, "twitch", "Twitch");
    fill_meta(&mut info, &video);
    info.webpage_url = Some(format!("https://www.twitch.tv/videos/{id}"));
    info.original_url = Some(raw.to_string());
    info.formats = fetch_master_formats(extractor, &master_url).await?;
    Ok(info)
}

async fn extract_clip(
    extractor: &mut crate::extractor::Extractor,
    slug: &str,
    raw: &str,
) -> Result<Info> {
    let ops = json!([{"operationName": "ShareClipRenderStatus", "variables": {"slug": slug}, "extensions": {"persistedQuery": {"version": 1, "sha256Hash": HASH_SHARE_CLIP}}}]);
    let v = gql(extractor, &ops).await?;
    let clip = v
        .as_array()
        .and_then(|a| a.first())
        .and_then(|x| x.get("data"))
        .and_then(|d| d.get("clip"))
        .cloned();
    let Some(clip) = clip.filter(|x| !x.is_null()) else {
        bail!("Twitch clip {slug} is no longer available");
    };
    let tok = clip.get("playbackAccessToken");
    let signature = tok
        .and_then(|t| t.get("signature"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let token = tok
        .and_then(|t| t.get("value"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let clip_id = clip
        .get("id")
        .and_then(|x| x.as_str())
        .unwrap_or(slug)
        .to_string();
    let mut info = base_info(&clip_id, "twitch", "TwitchClip");
    info.title = clip
        .get("title")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    info.duration = clip.get("durationSeconds").and_then(|x| x.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    info.view_count = clip.get("viewCount").and_then(|x| x.as_i64());
    if let Some(c) = clip.get("createdAt").and_then(|x| x.as_str()) {
        set_created(&mut info, c);
    }
    let broadcaster = clip.get("broadcaster");
    info.uploader = clip
        .get("curator")
        .and_then(|c| c.get("displayName"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            broadcaster
                .and_then(|b| b.get("displayName"))
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
        });
    info.channel = broadcaster
        .and_then(|b| b.get("displayName"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| info.uploader.clone());
    info.channel_id = broadcaster
        .and_then(|b| b.get("id"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    info.uploader_id = clip
        .get("curator")
        .and_then(|c| c.get("id"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| info.channel_id.clone());
    if let Some(game) = clip
        .get("game")
        .and_then(|g| g.get("displayName"))
        .and_then(|x| x.as_str())
    {
        info.categories = vec![game.to_string()];
    }
    info.webpage_url = Some(format!("https://clips.twitch.tv/{slug}"));
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(thumb) = clip.get("thumbnailURL").and_then(|x| x.as_str()) {
        info.thumbnails.push(Thumbnail {
            url: thumb.to_string(),
            ..Default::default()
        });
    }
    let mut formats = Vec::new();
    if let Some(assets) = clip.get("assets").and_then(|x| x.as_array()) {
        for (ai, asset) in assets.iter().enumerate() {
            let prefix = if ai == 0 { "" } else { "portrait-" };
            if let Some(vqs) = asset.get("videoQualities").and_then(|x| x.as_array()) {
                for vq in vqs {
                    let source = vq.get("sourceURL").and_then(|x| x.as_str()).unwrap_or("");
                    if source.is_empty() {
                        continue;
                    }
                    let quality = vq.get("quality").and_then(|x| x.as_str()).unwrap_or("auto");
                    let mut f = Format::new(format!("{prefix}{quality}"), "mp4");
                    f.vcodec = codec_from_name(
                        vq.get("videoCodec").and_then(|x| x.as_str()),
                        vq.get("codecs").and_then(|x| x.as_str()),
                    );
                    f.acodec = "mp4a.40.2".to_string();
                    f.width = vq.get("width").and_then(|x| x.as_i64());
                    f.height = vq
                        .get("height")
                        .and_then(|x| x.as_i64())
                        .or_else(|| quality.parse().ok());
                    let fps = vq
                        .get("frameRate")
                        .and_then(|x| x.as_f64())
                        .filter(|v| *v > 0.0);
                    f.fps = fps;
                    f.url = Some(append_sig_token(source, &signature, &token));
                    if ai > 0 {
                        f.quality = Some(-2.0);
                    }
                    formats.push(f);
                }
            }
            if let Some(thumb) = asset.get("thumbnailURL").and_then(|x| x.as_str()) {
                if !info.thumbnails.iter().any(|t| t.url == thumb) {
                    info.thumbnails.push(Thumbnail {
                        url: thumb.to_string(),
                        ..Default::default()
                    });
                }
            }
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no downloadable formats for Twitch clip {slug}");
    }
    info.formats = formats;
    Ok(info)
}

async fn extract_live(
    extractor: &mut crate::extractor::Extractor,
    login: &str,
    raw: &str,
) -> Result<Info> {
    let query = format!(
        r#"{{ stream(login: "{login}") {{ id createdAt previewImageURL type broadcastType owner {{ login displayName id }} }} }}"#
    );
    let v = gql(extractor, &json!({"query": query})).await?;
    let stream = v.get("data").and_then(|d| d.get("stream")).cloned();
    let Some(stream) = stream.filter(|x| !x.is_null()) else {
        bail!("Twitch channel {login} is not live");
    };
    let (token, signature) =
        access_token(extractor, "streamPlaybackAccessToken", "login", login).await?;
    let master_url = usher_url(&format!("api/channel/hls/{login}.m3u8"), &token, &signature);
    let mut info = base_info(login, "twitch", "Twitch");
    info.title = Some(format!("{login} - live on Twitch"));
    if let Some(c) = stream.get("createdAt").and_then(|x| x.as_str()) {
        set_created(&mut info, c);
    }
    if let Some(owner) = stream.get("owner") {
        info.uploader = owner
            .get("displayName")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        info.channel = info.uploader.clone();
        info.uploader_id = owner
            .get("id")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        info.channel_id = info.uploader_id.clone();
    }
    if let Some(thumb) = stream.get("previewImageURL").and_then(|x| x.as_str()) {
        info.thumbnails.push(Thumbnail {
            url: thumb.to_string(),
            ..Default::default()
        });
    }
    info.webpage_url = Some(format!("https://www.twitch.tv/{login}"));
    info.original_url = Some(raw.to_string());
    info.is_live = Some(true);
    info.live_status = Some("is_live".to_string());
    match fetch_master_formats(extractor, &master_url).await {
        Ok(fmts) if !fmts.is_empty() => {
            info.formats = fmts;
        }
        Ok(_) => bail!("no live formats for {login}"),
        Err(e) => return Err(e),
    }
    Ok(info)
}

async fn fetch_master_formats(
    extractor: &crate::extractor::Extractor,
    master_url: &str,
) -> Result<Vec<Format>> {
    let mut headers = BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36"
            .to_string(),
    );
    let cookie = extractor.cookie_header_for_url(master_url);
    let text = get_text_with_retries(
        &extractor.http,
        master_url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| "fetching Twitch Usher manifest")?;
    if text.contains("vod_manifest_restricted") || text.contains("unauthorized_entitlements") {
        bail!("access to this Twitch content requires a subscription or login");
    }
    let mut formats = parse_hls_variants(&text, master_url)?;
    for f in &mut formats {
        f.source_preference = Some(50);
    }
    if formats.is_empty() {
        bail!("no formats in Twitch manifest");
    }
    Ok(formats)
}

fn fill_meta(info: &mut Info, video: &Value) {
    info.title = video
        .get("title")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    info.description = video
        .get("description")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    info.duration = video.get("lengthSeconds").and_then(|x| x.as_f64());
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    info.view_count = video.get("viewCount").and_then(|x| x.as_i64());
    if let Some(c) = video
        .get("createdAt")
        .and_then(|x| x.as_str())
        .or_else(|| video.get("publishedAt").and_then(|x| x.as_str()))
    {
        set_created(info, c);
    }
    if let Some(owner) = video.get("owner") {
        info.uploader = owner
            .get("displayName")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        info.channel = info.uploader.clone();
        info.uploader_id = owner
            .get("id")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        info.channel_id = info.uploader_id.clone();
    }
    if let Some(game) = video
        .get("game")
        .and_then(|g| g.get("displayName"))
        .and_then(|x| x.as_str())
    {
        info.categories = vec![game.to_string()];
    }
    if let Some(thumb) = video.get("previewThumbnailURL").and_then(|x| x.as_str()) {
        info.thumbnails.push(Thumbnail {
            url: thumb.to_string(),
            ..Default::default()
        });
    }
    info.is_live = Some(
        video
            .get("broadcastType")
            .and_then(|x| x.as_str())
            .map(|b| b == "LIVE")
            .unwrap_or(false),
    );
    info.live_status = Some(if info.is_live == Some(true) {
        "is_live".to_string()
    } else {
        "not_live".to_string()
    });
}

fn set_created(info: &mut Info, created: &str) {
    info.timestamp = parse_rfc3339_approx(created);
    if let Some(ts) = info.timestamp {
        let d = epoch_to_yyyymmdd(ts);
        info.upload_date = Some(d.clone());
        info.release_date = Some(d);
    }
}

fn append_sig_token(url: &str, signature: &str, token: &str) -> String {
    if signature.is_empty() {
        return url.to_string();
    }
    let sep = if url.contains('?') { "&" } else { "?" };
    format!(
        "{url}{sep}sig={signature}&token={}",
        percent_encoding::utf8_percent_encode(token, percent_encoding::NON_ALPHANUMERIC)
    )
}

fn codec_from_name(name: Option<&str>, codecs: Option<&str>) -> String {
    if let Some(c) = codecs.filter(|s| !s.is_empty()) {
        return c.to_string();
    }
    match name.map(|s| s.to_ascii_uppercase()).as_deref() {
        Some("AVC") => "avc1.640028".to_string(),
        Some("HEVC") => "hvc1.640028".to_string(),
        Some("AV1") => "av01.0.05M.08".to_string(),
        _ => "avc1.640028".to_string(),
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
    fn parses_kinds() {
        assert_eq!(
            parse_kind("https://www.twitch.tv/videos/635475444").unwrap(),
            TwitchKind::Vod("635475444".into())
        );
        assert_eq!(
            parse_kind("https://clips.twitch.tv/FaintLightGullWholeWheat").unwrap(),
            TwitchKind::Clip("FaintLightGullWholeWheat".into())
        );
        assert_eq!(
            parse_kind("https://www.twitch.tv/shroud/clip/SomeSlug").unwrap(),
            TwitchKind::Clip("SomeSlug".into())
        );
        assert_eq!(
            parse_kind("https://www.twitch.tv/shroud").unwrap(),
            TwitchKind::Live("shroud".into())
        );
        assert!(parse_kind("https://www.twitch.tv/videos").is_err());
    }
    #[test]
    fn usher_url_shape() {
        let u = usher_url("vod/123.m3u8", "tok{\"x\":1}", "sig123");
        assert!(u.starts_with("https://usher.ttvnw.net/vod/123.m3u8?"));
        assert!(u.contains("sig=sig123"));
        assert!(u.contains("token=tok%7B"));
    }
}
