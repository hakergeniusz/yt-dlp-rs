//! Telegram extractor for public posts and channel listings (t.me pages).
use super::base_info;
use crate::extractor::player::parse_rfc3339_approx;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use regex::Regex;
use std::collections::BTreeMap;

const UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";

pub fn is_telegram_host(host: &str) -> bool {
    host == "t.me" || host == "telegram.me" || host.ends_with(".t.me")
}

#[derive(Debug, Clone, PartialEq)]
pub enum TgKind {
    Post(String, String), // channel, post id
    Listing(String),      // channel
}

pub fn parse_kind(raw: &str) -> Result<TgKind> {
    let url =
        url::Url::parse(raw.trim()).with_context(|| format!("invalid Telegram URL: {raw}"))?;
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["s", chan] => Ok(TgKind::Listing(chan.to_string())),
        [chan, id] if id.chars().all(|c| c.is_ascii_digit()) && !id.is_empty() => {
            Ok(TgKind::Post(chan.to_string(), id.to_string()))
        }
        ["c", internal, id] if id.chars().all(|c| c.is_ascii_digit()) => {
            Ok(TgKind::Post(format!("c/{internal}"), id.to_string()))
        }
        [chan] if !chan.starts_with('+') => Ok(TgKind::Listing(chan.to_string())),
        _ => bail!("unsupported Telegram URL: {raw}"),
    }
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".to_string(), UA.to_string());
    let cookie = extractor.cookie_header_for_url(raw.trim());
    match parse_kind(raw)? {
        TgKind::Post(channel, post_id) => {
            let page = format!("https://t.me/{channel}/{post_id}?embed=1");
            let html = get_text_with_retries(
                &extractor.http,
                &page,
                &headers,
                cookie.as_deref(),
                extractor.opts.retries.max(1),
            )
            .await
            .with_context(|| format!("fetching Telegram post {channel}/{post_id}"))?;
            let blocks = split_blocks(&html);
            let block = blocks.first().cloned().unwrap_or_else(|| html.clone());
            // Channel display name from the widget header when present.
            let channel_name = channel_display_name(&html).or_else(|| Some(channel.clone()));
            let mut info = block_to_info(&block, &channel, &post_id, raw, channel_name.as_deref())?;
            if info.title.is_none() {
                info.title = meta_content(&html, "og:title");
            }
            if info.description.is_none() {
                info.description = meta_content(&html, "og:description");
            }
            if info.thumbnails.is_empty() {
                if let Some(t) = meta_content(&html, "og:image") {
                    info.thumbnails.push(Thumbnail {
                        url: t,
                        ..Default::default()
                    });
                }
            }
            Ok(info)
        }
        TgKind::Listing(channel) => {
            let page = format!("https://t.me/s/{channel}");
            let html = get_text_with_retries(
                &extractor.http,
                &page,
                &headers,
                cookie.as_deref(),
                extractor.opts.retries.max(1),
            )
            .await
            .with_context(|| format!("fetching Telegram channel {channel}"))?;
            let channel_name = channel_display_name(&html);
            let mut entries = Vec::new();
            for block in split_blocks(&html) {
                let Some(post_id) = data_post_id(&block) else {
                    continue;
                };
                if let Ok(e) =
                    block_to_info(&block, &channel, &post_id, raw, channel_name.as_deref())
                {
                    if !e.formats.is_empty() {
                        entries.push(e);
                    }
                }
            }
            if entries.is_empty() {
                bail!("no media posts found in Telegram channel {channel}");
            }
            let count = entries.len() as i64;
            for (i, e) in entries.iter_mut().enumerate() {
                e.playlist_index = Some((i + 1) as i64);
                e.playlist_count = Some(count);
                e.playlist_id = Some(channel.clone());
            }
            let mut info = Info::default();
            info.typ = Some("playlist".to_string());
            info.id = channel.clone();
            info.title = channel_name
                .clone()
                .or_else(|| Some(format!("Telegram @{channel}")))
                .map(|s| s.trim().to_string());
            info.playlist_title = info.title.clone();
            info.playlist_id = Some(channel.clone());
            info.channel = channel_name.or_else(|| Some(channel.clone()));
            info.channel_id = Some(channel.clone());
            info.channel_url = Some(format!("https://t.me/{channel}"));
            info.extractor = Some("telegram".to_string());
            info.extractor_key = Some("TelegramChannel".to_string());
            info.webpage_url = Some(raw.to_string());
            info.original_url = Some(raw.to_string());
            info.playlist_count = Some(count);
            info.entries = entries;
            Ok(info)
        }
    }
}

pub fn split_blocks(html: &str) -> Vec<String> {
    let marker = "tgme_widget_message_wrap";
    let mut starts = Vec::new();
    let mut from = 0;
    while let Some(rel) = html[from..].find(marker) {
        starts.push(from + rel);
        from += rel + marker.len();
    }
    if starts.is_empty() {
        return vec![html.to_string()];
    }
    let mut out = Vec::new();
    for (i, s) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(html.len());
        out.push(html[*s..end].to_string());
    }
    out
}

fn data_post_id(block: &str) -> Option<String> {
    let re = Regex::new(r#"data-post="[^"]*/(\d+)""#).ok()?;
    re.captures(block)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

fn channel_display_name(html: &str) -> Option<String> {
    let re = Regex::new(r#"(?s)tgme_channel_info_header_title[^>]*><span>(.*?)</span>"#).ok()?;
    let inner = re.captures(html)?.get(1)?.as_str();
    let text = strip_html(inner).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

pub fn block_to_info(
    block: &str,
    channel: &str,
    post_id: &str,
    raw: &str,
    channel_name: Option<&str>,
) -> Result<Info> {
    let mut info = base_info(post_id, "telegram", "TelegramEmbed");
    let text = message_text(block);
    info.description = text.clone();
    info.title = text.as_ref().map(|s| shorten(s, 120));
    info.uploader = channel_name
        .map(|s| s.to_string())
        .or_else(|| Some(format!("@{channel}")));
    info.channel = channel_name
        .map(|s| s.to_string())
        .or_else(|| Some(channel.to_string()));
    info.channel_url = Some(format!("https://t.me/{channel}"));
    info.uploader_url = info.channel_url.clone();
    if let Some(views) = message_views(block) {
        info.view_count = Some(views);
    }
    if let Some(dt) = message_datetime(block) {
        info.timestamp = parse_rfc3339_approx(&dt);
        if let Some(ts) = info.timestamp {
            let d = epoch_to_yyyymmdd(ts);
            info.upload_date = Some(d.clone());
            info.release_date = Some(d);
        }
    }
    let post_url = format!("https://t.me/{channel}/{post_id}");
    info.webpage_url = Some(post_url);
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    let mut formats = Vec::new();
    // Video (<video src=...> in widget markup).
    let video_re = Regex::new(r#"<video[^>]+src="([^"]+)""#).unwrap();
    for cap in video_re.captures_iter(block) {
        let src = cap.get(1).unwrap().as_str();
        if src.is_empty() {
            continue;
        }
        let mut f = Format::new(format!("video-{}", formats.len()), ext_from_url(src));
        f.vcodec = "avc1.640028".to_string();
        f.acodec = "mp4a.40.2".to_string();
        f.url = Some(html_unescape(src));
        formats.push(f);
    }
    // Photos (background-image on tgme_widget_message_photo).
    if formats.is_empty() {
        let photo_re = Regex::new(
            r#"tgme_widget_message_photo[^>]*style="[^"]*background-image:url\('([^']+)'\)"#,
        )
        .unwrap();
        for cap in photo_re.captures_iter(block) {
            let src = cap.get(1).unwrap().as_str();
            let mut f = Format::new(format!("image-{}", formats.len()), ext_from_url(src));
            f.vcodec = "none".to_string();
            f.acodec = "none".to_string();
            f.format_note = Some("image".to_string());
            f.url = Some(html_unescape(src));
            formats.push(f);
        }
    }
    // Thumbnail from the message media wrap background when present.
    let thumb_re = Regex::new(r#"background-image:url\('([^']+)'\)"#).unwrap();
    if let Some(cap) = thumb_re.captures(block) {
        let u = html_unescape(cap.get(1).unwrap().as_str());
        if !info.thumbnails.iter().any(|t| t.url == u) {
            info.thumbnails.push(Thumbnail {
                url: u,
                ..Default::default()
            });
        }
    }
    formats.sort_by_key(crate::format_select::rank_key);
    if formats.is_empty() {
        bail!("no media in Telegram post {channel}/{post_id}");
    }
    info.formats = formats;
    Ok(info)
}

fn message_text(block: &str) -> Option<String> {
    let re = Regex::new(
        r#"(?s)tgme_widget_message_text[^>]*>(.*?)<div class="tgme_widget_message_footer"#,
    )
    .ok()?;
    let inner = re.captures(block)?.get(1)?.as_str();
    let text = strip_html(inner).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn message_views(block: &str) -> Option<i64> {
    let re = Regex::new(r#"tgme_widget_message_views[^>]*>([^<]+)"#).ok()?;
    let raw = re.captures(block)?.get(1)?.as_str().trim().replace(',', "");
    // Views may be abbreviated like 1.2K by Telegram; only exact ints kept.
    raw.parse().ok()
}

fn message_datetime(block: &str) -> Option<String> {
    let re = Regex::new(r#"<time[^>]*datetime="([^"]+)""#).ok()?;
    re.captures(block)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

fn meta_content(html: &str, property: &str) -> Option<String> {
    let re = Regex::new(&format!(
        r#"(?s)<meta[^>]*property="{}"[^>]*content="([^"]*)""#,
        regex::escape(property)
    ))
    .ok()?;
    re.captures(html)
        .and_then(|c| c.get(1))
        .map(|m| html_unescape(m.as_str()))
}

pub fn html_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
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
        "webp" => "webp".into(),
        "gif" => "gif".into(),
        _ => "mp4".into(),
    }
}

fn shorten(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        let mut o: String = chars[..max.saturating_sub(1)].iter().collect();
        o.push('…');
        o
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
            parse_kind("https://t.me/telegram/441").unwrap(),
            TgKind::Post("telegram".into(), "441".into())
        );
        assert_eq!(
            parse_kind("https://t.me/s/durov").unwrap(),
            TgKind::Listing("durov".into())
        );
    }
    #[test]
    fn builds_from_fixture() {
        let block = "<div class=\"tgme_widget_message_wrap\"><div class=\"tgme_widget_message\" data-post=\"telegram/441\"><div class=\"tgme_widget_message_text\">hello <b>world</b></div><div class=\"tgme_widget_message_footer\"><span class=\"tgme_widget_message_views\">123</span><time datetime=\"2026-01-02T03:04:05+00:00\"></time></div><video src=\"https://cdn1.telesco.pe/file/x.mp4?token=abc\"></video></div>";
        let info = block_to_info(
            block,
            "telegram",
            "441",
            "https://t.me/telegram/441",
            Some("Telegram"),
        )
        .unwrap();
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.view_count, Some(123));
        assert_eq!(info.upload_date.as_deref(), Some("20260102"));
    }
}
