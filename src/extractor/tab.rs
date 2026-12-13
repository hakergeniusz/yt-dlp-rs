//! Playlist / channel-tab / search extraction via the Innertube browse
//! and search APIs. Response shapes keep changing (legacy `*Renderer`
//! trees and the newer `lockupViewModel` trees), so entries are collected
//! by a generic recursive walk that understands both.

use super::{duration_text_to_seconds, web_context, Extractor};
use crate::model::Info;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;

pub async fn extract_playlist(extractor: &mut Extractor, playlist_id: &str) -> Result<Info> {
    // Music playlists PL.../OLAK... and normal playlists both browse as VL<id>,
    // except UU (uploads) and RD (mix) which also work with the VL prefix in
    // current API behaviour; fall back to bare id on empty result.
    let mut entries = Vec::new();
    let mut title: Option<String> = None;
    let mut continuation: Option<String> = None;
    let mut first = true;
    let mut seen: HashSet<String> = HashSet::new();
    let mut guard = 0;
    loop {
        guard += 1;
        if guard > 100 {
            break;
        }
        let body = if first {
            json!({
                "context": web_context(extractor),
                "browseId": format!("VL{playlist_id}"),
            })
        } else {
            let Some(tok) = &continuation else { break };
            json!({
                "context": web_context(extractor),
                "continuation": tok,
            })
        };
        let resp = extractor
            .innertube_post("browse", &body, super::clients::by_key("web").as_ref())
            .await
            .context("extracting playlist")?;
        if title.is_none() {
            title = playlist_title(&resp);
        }
        let page = collect_entries(&resp);
        let mut added = 0usize;
        for e in page {
            if seen.insert(e.id.clone()) {
                entries.push(e);
                added += 1;
            }
        }
        first = false;
        continuation = find_continuation(&resp);
        if continuation.is_none() || added == 0 {
            break;
        }
    }
    if entries.is_empty() {
        // Try bare browseId (some special playlists)
        let body = json!({
            "context": web_context(extractor),
            "browseId": playlist_id,
        });
        if let Ok(resp) = extractor
            .innertube_post("browse", &body, super::clients::by_key("web").as_ref())
            .await
        {
            let page = collect_entries(&resp);
            for e in page {
                if seen.insert(e.id.clone()) {
                    entries.push(e);
                }
            }
            if title.is_none() {
                title = playlist_title(&resp);
            }
        }
    }
    if entries.is_empty() {
        bail!("playlist {playlist_id} is empty or unavailable");
    }
    let mut info = Info::default();
    info.typ = Some("playlist".to_string());
    info.id = playlist_id.to_string();
    info.title = title;
    info.playlist_id = Some(playlist_id.to_string());
    info.playlist_title = info.title.clone();
    info.extractor = Some("youtube:tab".to_string());
    info.extractor_key = Some("YoutubeTab".to_string());
    info.webpage_url = Some(format!(
        "https://www.youtube.com/playlist?list={playlist_id}"
    ));
    info.original_url = info.webpage_url.clone();
    info.playlist_count = Some(entries.len() as i64);
    let entry_count = entries.len() as i64;
    for (i, e) in entries.iter_mut().enumerate() {
        e.playlist = info.title.clone();
        e.playlist_id = Some(playlist_id.to_string());
        e.playlist_title = info.title.clone();
        e.playlist_index = Some((i + 1) as i64);
        e.playlist_count = Some(entry_count);
    }
    info.entries = entries;
    Ok(info)
}

pub async fn extract_channel_tab(
    extractor: &mut Extractor,
    channel: &str,
    tab: &str,
    query: Option<&str>,
) -> Result<Info> {
    // Resolve channel handle -> UC id via the channel page HTML.
    let browse_id = resolve_channel_browse_id(extractor, channel).await?;
    let tab_path = match tab {
        "videos" | "shorts" | "streams" | "live" | "playlists" | "search" | "featured"
        | "community" => tab,
        other => other,
    };
    let page_url = if tab_path == "search" {
        match query {
            Some(q) => format!(
                "https://www.youtube.com/{}/search?query={}",
                channel_page_slug(channel, &browse_id),
                percent_encoding::utf8_percent_encode(q, percent_encoding::NON_ALPHANUMERIC)
            ),
            None => format!(
                "https://www.youtube.com/{}/{}",
                channel_page_slug(channel, &browse_id),
                tab_path
            ),
        }
    } else if channel.starts_with('@') || channel.starts_with("byname:") {
        format!(
            "https://www.youtube.com/{}/{}",
            channel_page_slug(channel, &browse_id),
            tab_path
        )
    } else {
        format!("https://www.youtube.com/channel/{browse_id}/{tab_path}")
    };

    // Fetch the tab page HTML (works for all tabs incl. search-with-query),
    // walk ytInitialData, then follow continuations via browse API.
    let html = extractor
        .get_text_pub(&page_url)
        .await
        .with_context(|| format!("fetching channel tab {page_url}"))?;
    let Some(initial) = super::player::extract_json_after(&html, "ytInitialData") else {
        bail!("could not parse channel page for {channel}");
    };
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for e in collect_entries(&initial) {
        if seen.insert(e.id.clone()) {
            entries.push(e);
        }
    }
    let mut continuation = find_continuation(&initial);
    let mut guard = 0;
    while let Some(tok) = continuation.take() {
        guard += 1;
        if guard > 50 {
            break;
        }
        let body = json!({
            "context": web_context(extractor),
            "continuation": tok,
        });
        let Ok(resp) = extractor
            .innertube_post("browse", &body, super::clients::by_key("web").as_ref())
            .await
        else {
            break;
        };
        let page = collect_entries(&resp);
        let mut added = 0;
        for e in page {
            if seen.insert(e.id.clone()) {
                entries.push(e);
                added += 1;
            }
        }
        continuation = find_continuation(&resp);
        if added == 0 {
            break;
        }
    }
    if entries.is_empty() {
        bail!("no entries found for channel {channel} tab {tab}");
    }
    let mut info = Info::default();
    info.typ = Some("playlist".to_string());
    info.id = browse_id.clone();
    info.channel_id = Some(browse_id.clone());
    info.channel_url = Some(format!("https://www.youtube.com/channel/{browse_id}"));
    info.title = Some(format!("{channel} - {tab}"));
    info.playlist_title = info.title.clone();
    info.playlist_id = Some(browse_id.clone());
    info.extractor = Some("youtube:tab".to_string());
    info.extractor_key = Some("YoutubeTab".to_string());
    info.webpage_url = Some(page_url.clone());
    info.original_url = Some(page_url);
    info.playlist_count = Some(entries.len() as i64);
    let entry_count = entries.len() as i64;
    for (i, e) in entries.iter_mut().enumerate() {
        e.playlist_index = Some((i + 1) as i64);
        e.playlist_count = Some(entry_count);
        e.channel_id = Some(browse_id.clone());
    }
    info.entries = entries;
    Ok(info)
}

fn channel_page_slug(channel: &str, browse_id: &str) -> String {
    if channel.starts_with('@') {
        channel.to_string()
    } else if let Some(name) = channel.strip_prefix("byname:") {
        format!("c/{name}")
    } else {
        format!("channel/{browse_id}")
    }
}

async fn resolve_channel_browse_id(extractor: &Extractor, channel: &str) -> Result<String> {
    if channel.starts_with("UC") && channel.len() >= 10 && !channel.starts_with('@') {
        return Ok(channel.to_string());
    }
    let slug = if channel.starts_with('@') {
        channel.to_string()
    } else if let Some(name) = channel.strip_prefix("byname:") {
        format!("c/{name}")
    } else {
        channel.to_string()
    };
    let url = format!("https://www.youtube.com/{slug}/videos");
    let html = extractor
        .get_text_pub(&url)
        .await
        .with_context(|| format!("resolving channel {channel}"))?;
    // `"channelId":"UC..."` appears in microformat/ytcfg data.
    if let Some(cid) = find_channel_id(&html) {
        return Ok(cid);
    }
    bail!("could not resolve channel ID for {channel}")
}

fn find_channel_id(html: &str) -> Option<String> {
    let re = regex::Regex::new(r#""channelId":"(UC[A-Za-z0-9_-]{20,})""#).ok()?;
    re.captures(html)?.get(1).map(|m| m.as_str().to_string())
}

pub async fn extract_search(
    extractor: &mut Extractor,
    query: &str,
    count: usize,
    all: bool,
    music: bool,
) -> Result<Info> {
    let host = "www.youtube.com";
    let mut body = json!({
        "context": web_context(extractor),
        "query": query,
    });
    if !all {
        // videos-only filter params (EgIQAQ%3D%3D == feature: videos)
        body["params"] = json!("EgIQAQ%3D%3D");
    }
    if music {
        body["params"] = json!("EgWKAQIIAWoKEAoQARDQEBAQ2AEB");
    }
    let url_endpoint = "search";
    let _ = host;
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut continuation: Option<String> = None;
    let mut guard = 0;
    loop {
        guard += 1;
        if guard > 20 || (entries.len() >= count && !all) {
            break;
        }
        let cur_body = if let Some(tok) = &continuation {
            json!({"context": web_context(extractor), "continuation": tok})
        } else {
            body.clone()
        };
        let resp = extractor
            .innertube_post(
                url_endpoint,
                &cur_body,
                super::clients::by_key("web").as_ref(),
            )
            .await
            .context("searching YouTube")?;
        let page = collect_entries(&resp);
        let mut added = 0;
        for e in page {
            if seen.insert(e.id.clone()) {
                entries.push(e);
                added += 1;
                if !all && entries.len() >= count {
                    break;
                }
            }
        }
        continuation = find_continuation(&resp);
        if continuation.is_none() || added == 0 {
            break;
        }
        if all && entries.len() >= 1000 {
            break;
        }
    }
    if entries.is_empty() {
        bail!("no search results for {query:?}");
    }
    if !all {
        entries.truncate(count.max(1));
    }
    let count_str = entries.len();
    let mut info = Info::default();
    info.typ = Some("playlist".to_string());
    info.id = query.to_string();
    info.title = Some(format!("{query} (#{count_str})"));
    info.playlist_title = info.title.clone();
    info.extractor = Some("youtube:search".to_string());
    info.extractor_key = Some("YoutubeSearch".to_string());
    let entry_count = entries.len() as i64;
    for (i, e) in entries.iter_mut().enumerate() {
        e.playlist_index = Some((i + 1) as i64);
        e.playlist_count = Some(entry_count);
    }
    info.entries = entries;
    Ok(info)
}

/// Recursively collect video entries from a browse/search/initialdata tree.
pub fn collect_entries(root: &Value) -> Vec<Info> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    walk(root, &mut |node| {
        if let Some(entry) = entry_from_node(node) {
            if seen.insert(entry.id.clone()) {
                out.push(entry);
            }
        }
    });
    out
}

fn walk<F: FnMut(&Value)>(v: &Value, f: &mut F) {
    f(v);
    match v {
        Value::Object(map) => {
            for child in map.values() {
                walk(child, f);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                walk(child, f);
            }
        }
        _ => {}
    }
}

fn entry_from_node(node: &Value) -> Option<Info> {
    let obj = node.as_object()?;
    // Legacy renderers
    for key in [
        "playlistVideoRenderer",
        "videoRenderer",
        "compactVideoRenderer",
    ] {
        if let Some(r) = obj.get(key) {
            let vid = r.get("videoId").and_then(|v| v.as_str())?;
            if !super::is_video_id(vid) {
                return None;
            }
            let title = r.get("title").and_then(super::player::text_of);
            let duration = r
                .get("lengthText")
                .and_then(super::player::text_of)
                .and_then(|t| duration_text_to_seconds(&t));
            let channel = r
                .get("ownerText")
                .and_then(super::player::text_of)
                .or_else(|| r.get("shortBylineText").and_then(super::player::text_of));
            return Some(flat_entry(vid, title, duration, channel));
        }
    }
    // Shorts / reel / grid video renderers
    for key in ["gridVideoRenderer", "reelItemRenderer"] {
        if let Some(r) = obj.get(key) {
            let vid = r.get("videoId").and_then(|v| v.as_str())?;
            if !super::is_video_id(vid) {
                return None;
            }
            let title = r
                .get("title")
                .and_then(super::player::text_of)
                .or_else(|| r.get("headline").and_then(super::player::text_of));
            return Some(flat_entry(vid, title, None, None));
        }
    }
    // New lockupViewModel
    if let Some(lv) = obj.get("lockupViewModel") {
        let vid = lv.get("contentId").and_then(|v| v.as_str())?;
        if !super::is_video_id(vid) {
            return None;
        }
        let ctype = lv.get("contentType").and_then(|v| v.as_str()).unwrap_or("");
        if !ctype.is_empty() && !ctype.contains("VIDEO") {
            return None;
        }
        let title = find_lockup_title(lv);
        let duration = find_lockup_duration(lv);
        return Some(flat_entry(vid, title, duration, None));
    }
    // watchEndpoint directly (generic fallback)
    if let Some(we) = obj.get("watchEndpoint") {
        if let Some(vid) = we.get("videoId").and_then(|v| v.as_str()) {
            if super::is_video_id(vid) {
                return Some(flat_entry(vid, None, None, None));
            }
        }
    }
    None
}

fn flat_entry(
    vid: &str,
    title: Option<String>,
    duration: Option<f64>,
    channel: Option<String>,
) -> Info {
    let mut info = Info::new_video(vid);
    info.title = title;
    info.duration = duration;
    info.duration_string = duration.map(crate::model::format_duration_string);
    info.channel = channel.clone();
    info.uploader = channel;
    info.webpage_url = Some(format!("https://www.youtube.com/watch?v={vid}"));
    info.original_url = info.webpage_url.clone();
    info.is_flat = true;
    info.flat_url = info.webpage_url.clone();
    info
}

fn find_lockup_title(lv: &Value) -> Option<String> {
    // metadata -> lockupMetadataViewModel -> title -> content
    let mut found: Option<String> = None;
    walk(lv, &mut |node| {
        if found.is_some() {
            return;
        }
        if let Some(t) = node.get("title") {
            if let Some(c) = t.get("content").and_then(|v| v.as_str()) {
                if !c.is_empty() {
                    found = Some(c.to_string());
                }
            }
        }
    });
    found
}

fn find_lockup_duration(lv: &Value) -> Option<f64> {
    let mut found: Option<f64> = None;
    walk(lv, &mut |node| {
        if found.is_some() {
            return;
        }
        if let Some(t) = node.get("text").and_then(|v| v.as_str()) {
            if let Some(d) = duration_text_to_seconds(t) {
                // `text` like "10:35" (badge) - accept colon format only
                if t.contains(':') {
                    found = Some(d);
                }
            }
        }
    });
    found
}

pub fn find_continuation(root: &Value) -> Option<String> {
    let mut found: Option<String> = None;
    walk(root, &mut |node| {
        if found.is_some() {
            return;
        }
        if let Some(cc) = node.get("continuationCommand") {
            if let Some(tok) = cc.get("token").and_then(|v| v.as_str()) {
                found = Some(tok.to_string());
            }
        }
    });
    found
}

fn playlist_title(root: &Value) -> Option<String> {
    let mut found: Option<String> = None;
    walk(root, &mut |node| {
        if found.is_some() {
            return;
        }
        if let Some(pm) = node.get("playlistMetadataRenderer") {
            if let Some(t) = pm.get("title").and_then(|v| v.as_str()) {
                found = Some(t.to_string());
            }
        }
    });
    if found.is_some() {
        return found;
    }
    walk(root, &mut |node| {
        if found.is_some() {
            return;
        }
        if let Some(pt) = node.get("pageTitle") {
            if let Some(t) = pt.as_str() {
                found = Some(t.to_string());
            }
        }
    });
    found
}
