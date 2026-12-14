//! Bilibili extractor via the public web-interface APIs (unauthenticated).
use super::base_info;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;

const UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";

pub fn is_bilibili_host(host: &str) -> bool {
    host == "bilibili.com" || host.ends_with(".bilibili.com") || host == "b23.tv"
}

#[derive(Debug, Clone, PartialEq)]
pub struct BiliRef {
    pub bvid: Option<String>,
    pub aid: Option<String>,
    pub page: usize,
}

pub fn parse_ref(raw: &str) -> Result<BiliRef> {
    let trimmed = raw.trim();
    // Bare BV ids are accepted as a convenience.
    if trimmed.starts_with("BV") && !trimmed.contains('/') && !trimmed.contains(' ') {
        return Ok(BiliRef {
            bvid: Some(trimmed.to_string()),
            aid: None,
            page: 1,
        });
    }
    let url = url::Url::parse(trimmed).with_context(|| format!("invalid Bilibili URL: {raw}"))?;
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    let page_param = url
        .query_pairs()
        .find(|(k, _)| k == "p")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(1);
    let bv_re = Regex::new(r"(BV[0-9A-Za-z]{10})").unwrap();
    for seg in &segments {
        if let Some(bv) = bv_re
            .captures(seg)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
        {
            return Ok(BiliRef {
                bvid: Some(bv),
                aid: None,
                page: page_param,
            });
        }
        if let Some(rest) = seg.strip_prefix("av") {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                return Ok(BiliRef {
                    bvid: None,
                    aid: Some(rest.to_string()),
                    page: page_param,
                });
            }
            if seg.chars().all(|c| c.is_ascii_digit()) && seg.len() >= 6 {
                return Ok(BiliRef {
                    bvid: None,
                    aid: Some(seg.to_string()),
                    page: page_param,
                });
            }
        }
    }
    bail!("could not find a Bilibili BV/av id in {raw}")
}

fn headers() -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert("User-Agent".to_string(), UA.to_string());
    h.insert(
        "Referer".to_string(),
        "https://www.bilibili.com/".to_string(),
    );
    h
}

async fn api_get(extractor: &crate::extractor::Extractor, path: &str) -> Result<Value> {
    let url = format!("https://api.bilibili.com/{path}");
    let h = headers();
    let cookie = extractor.cookie_header_for_url(&url);
    let text = get_text_with_retries(
        &extractor.http,
        &url,
        &h,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching Bilibili {path}"))?;
    let v: Value = serde_json::from_str(&text).context("parsing Bilibili API JSON")?;
    let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
    if code != 0 {
        let msg = v
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        bail!("Bilibili API error {code}: {msg} (login cookies via --cookies may be required)");
    }
    v.get("data")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Bilibili API response had no data"))
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let bref = parse_ref(raw)?;
    // Seed buvid cookies the playurl endpoint expects.
    let _ = get_text_with_retries(
        &extractor.http,
        "https://www.bilibili.com/",
        &headers(),
        None,
        0,
    )
    .await;
    let id_param = match (&bref.bvid, &bref.aid) {
        (Some(bv), _) => format!("bvid={bv}"),
        (None, Some(aid)) => format!("aid={aid}"),
        _ => bail!("missing Bilibili id"),
    };
    let view = api_get(extractor, &format!("x/web-interface/view?{id_param}")).await?;
    let pages = view
        .get("pages")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();
    let bvid = view
        .get("bvid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if pages.len() > 1 && bref.page == 1 && !raw.contains("?p=") && !raw.contains("&p=") {
        // Multi-part: playlist of full per-page infos.
        let mut entries = Vec::new();
        for page in &pages {
            if let Ok(e) = build_page_info(extractor, &view, page, raw).await {
                entries.push(e);
            }
        }
        let count = entries.len() as i64;
        let mut playlist = Info::default();
        playlist.typ = Some("playlist".to_string());
        playlist.id = bvid.clone();
        playlist.title = view
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        playlist.playlist_title = playlist.title.clone();
        playlist.playlist_id = Some(bvid.clone());
        playlist.extractor = Some("bilibili".to_string());
        playlist.extractor_key = Some("Bilibili".to_string());
        playlist.webpage_url = Some(format!("https://www.bilibili.com/video/{bvid}"));
        playlist.original_url = Some(raw.to_string());
        playlist.playlist_count = Some(count);
        for (i, e) in entries.iter_mut().enumerate() {
            e.playlist_index = Some((i + 1) as i64);
            e.playlist_count = Some(count);
            e.playlist_id = Some(bvid.clone());
            e.playlist_title = playlist.title.clone();
        }
        playlist.entries = entries;
        return Ok(playlist);
    }
    let page = pages
        .iter()
        .find(|p| p.get("page").and_then(|x| x.as_i64()).unwrap_or(1) == bref.page as i64)
        .or_else(|| pages.first())
        .ok_or_else(|| anyhow::anyhow!("Bilibili video has no pages"))?;
    build_page_info(extractor, &view, page, raw).await
}

async fn build_page_info(
    extractor: &mut crate::extractor::Extractor,
    view: &Value,
    page: &Value,
    raw: &str,
) -> Result<Info> {
    let bvid = view
        .get("bvid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let cid = page
        .get("cid")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| anyhow::anyhow!("Bilibili page has no cid"))?;
    let page_no = page.get("page").and_then(|v| v.as_i64()).unwrap_or(1);
    let play = api_get(
        extractor,
        &format!("x/player/playurl?bvid={bvid}&cid={cid}&qn=64&fnval=16&fourk=1"),
    )
    .await?;
    let mut info = base_info(&bvid, "bilibili", "BiliBili");
    let part_title = page.get("part").and_then(|v| v.as_str()).unwrap_or("");
    let base_title = view
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    info.title = Some(
        if page_no > 1 || !part_title.is_empty() && part_title != base_title {
            if part_title.is_empty() {
                base_title.clone()
            } else {
                part_title.to_string()
            }
        } else {
            base_title.clone()
        },
    );
    info.description = view
        .get("desc")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    info.duration = page
        .get("duration")
        .and_then(|v| v.as_f64())
        .or_else(|| view.get("duration").and_then(|v| v.as_f64()));
    info.duration_string = info.duration.map(crate::model::format_duration_string);
    if let Some(owner) = view.get("owner") {
        info.uploader = owner
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        info.channel = info.uploader.clone();
        info.uploader_id = owner
            .get("mid")
            .and_then(|v| v.as_i64())
            .map(|i| i.to_string());
        info.channel_id = info.uploader_id.clone();
    }
    if let Some(ts) = view.get("pubdate").and_then(|v| v.as_i64()) {
        info.timestamp = Some(ts);
        let d = epoch_to_yyyymmdd(ts);
        info.upload_date = Some(d.clone());
        info.release_date = Some(d);
    }
    if let Some(stats) = view.get("stat") {
        info.view_count = stats.get("view").and_then(|v| v.as_i64());
        info.like_count = stats.get("like").and_then(|v| v.as_i64());
        info.comment_count = stats.get("reply").and_then(|v| v.as_i64());
        info.dislike_count = stats.get("dislike").and_then(|v| v.as_i64());
    }
    info.webpage_url = Some(if page_no > 1 {
        format!("https://www.bilibili.com/video/{bvid}?p={page_no}")
    } else {
        format!("https://www.bilibili.com/video/{bvid}")
    });
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(pic) = view.get("pic").and_then(|v| v.as_str()) {
        info.thumbnails.push(Thumbnail {
            url: pic.to_string(),
            ..Default::default()
        });
    }
    let mut formats = Vec::new();
    let dash = play.get("dash");
    if let Some(videos) = dash.and_then(|d| d.get("video")).and_then(|v| v.as_array()) {
        for v in videos {
            let url = v
                .get("baseUrl")
                .and_then(|x| x.as_str())
                .or_else(|| v.get("base_url").and_then(|x| x.as_str()))
                .unwrap_or("");
            if url.is_empty() {
                continue;
            }
            let qid = v.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
            let mut f = Format::new(qid.to_string(), "mp4");
            f.vcodec = v
                .get("codecs")
                .and_then(|x| x.as_str())
                .unwrap_or("avc1.640028")
                .to_string();
            f.acodec = "none".to_string();
            f.width = v.get("width").and_then(|x| x.as_i64()).filter(|x| *x > 0);
            f.height = v.get("height").and_then(|x| x.as_i64()).filter(|x| *x > 0);
            f.fps = v
                .get("frameRate")
                .and_then(|x| x.as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| v.get("frameRate").and_then(|x| x.as_f64()));
            f.tbr = v
                .get("bandwidth")
                .and_then(|x| x.as_i64())
                .map(|b| b as f64 / 1000.0);
            f.resolution = match (f.width, f.height) {
                (Some(w), Some(h)) => Some(format!("{w}x{h}")),
                (_, Some(h)) => Some(format!("{h}p")),
                _ => None,
            };
            f.url = Some(url.to_string());
            f.http_headers.insert(
                "Referer".to_string(),
                "https://www.bilibili.com/".to_string(),
            );
            f.source_preference = Some(50);
            formats.push(f);
        }
    }
    if let Some(audios) = dash.and_then(|d| d.get("audio")).and_then(|v| v.as_array()) {
        for a in audios {
            let url = a
                .get("baseUrl")
                .and_then(|x| x.as_str())
                .or_else(|| a.get("base_url").and_then(|x| x.as_str()))
                .unwrap_or("");
            if url.is_empty() {
                continue;
            }
            let aid_q = a.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
            let mut f = Format::new(aid_q.to_string(), "m4a");
            f.vcodec = "none".to_string();
            f.acodec = a
                .get("codecs")
                .and_then(|x| x.as_str())
                .unwrap_or("mp4a.40.2")
                .to_string();
            f.abr = a
                .get("bandwidth")
                .and_then(|x| x.as_i64())
                .map(|b| b as f64 / 1000.0);
            f.tbr = f.abr;
            f.url = Some(url.to_string());
            f.http_headers.insert(
                "Referer".to_string(),
                "https://www.bilibili.com/".to_string(),
            );
            f.source_preference = Some(40);
            formats.push(f);
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no playable formats for Bilibili {bvid} (anonymous quality may be restricted; try --cookies)");
    }
    info.formats = formats;
    Ok(info)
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
    fn parses_refs() {
        assert_eq!(
            parse_ref("https://www.bilibili.com/video/BV13x41117TL")
                .unwrap()
                .bvid
                .as_deref(),
            Some("BV13x41117TL")
        );
        assert_eq!(
            parse_ref("https://www.bilibili.com/video/BV13x41117TL?p=2")
                .unwrap()
                .page,
            2
        );
        assert_eq!(parse_ref("BV13x41117TL").unwrap().page, 1);
        assert_eq!(
            parse_ref("https://www.bilibili.com/video/av8903802")
                .unwrap()
                .aid
                .as_deref(),
            Some("8903802")
        );
    }
}
