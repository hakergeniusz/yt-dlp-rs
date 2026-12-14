//! Bandcamp extractor from the page's embedded data-tralbum JSON.
use super::base_info;
use crate::model::{Format, Info, Thumbnail};
use crate::net::get_text_with_retries;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

const UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub fn is_bandcamp_host(host: &str) -> bool {
    host == "bandcamp.com" || host.ends_with(".bandcamp.com")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandcampKind {
    Track,
    Album,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandcampUrl {
    pub host: String,
    pub subdomain: String,
    pub kind: BandcampKind,
    pub slug: String,
}

pub fn parse_bandcamp_url(raw: &str) -> Result<BandcampUrl> {
    let url =
        url::Url::parse(raw.trim()).with_context(|| format!("invalid Bandcamp URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if !is_bandcamp_host(&host) {
        bail!("not a Bandcamp host: {raw}");
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() < 2 {
        bail!("could not find a Bandcamp track/album slug in {raw}");
    }
    let kind = match segments[0] {
        "track" => BandcampKind::Track,
        "album" => BandcampKind::Album,
        _ => bail!("unsupported Bandcamp path in {raw} (expected /track/<slug> or /album/<slug>)"),
    };
    let subdomain = host.strip_suffix(".bandcamp.com").unwrap_or("").to_string();
    Ok(BandcampUrl {
        host,
        subdomain,
        kind,
        slug: segments[1].to_string(),
    })
}

pub fn looks_like_bandcamp(raw: &str) -> bool {
    parse_bandcamp_url(raw).is_ok()
}

/// Extract and parse the HTML-escaped JSON in the page's data-tralbum attribute.
pub fn parse_tralbum(html: &str) -> Result<Value> {
    let mut search_from = 0usize;
    let mut rest_opt: Option<&str> = None;
    while let Some(rel) = html[search_from..].find("data-tralbum") {
        let after = &html[search_from + rel + "data-tralbum".len()..];
        let trimmed = after.trim_start();
        if let Some(stripped) = trimmed.strip_prefix('=') {
            rest_opt = Some(stripped.trim_start());
            break;
        }
        search_from += rel + "data-tralbum".len();
    }
    let rest = rest_opt
        .ok_or_else(|| anyhow::anyhow!("no data-tralbum attribute found in Bandcamp page"))?;
    let quote = rest.chars().next().unwrap_or('"');
    if quote != '"' && quote != '\'' {
        bail!("malformed data-tralbum attribute");
    }
    let inner = &rest[1..];
    let end = inner
        .find(quote)
        .ok_or_else(|| anyhow::anyhow!("unterminated data-tralbum attribute"))?;
    let escaped = &inner[..end];
    let json = html_unescape(escaped);
    serde_json::from_str(&json).context("parsing Bandcamp data-tralbum JSON")
}

fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let semi = bytes[i..].iter().take(12).position(|&b| b == b';');
        let Some(semi_off) = semi else {
            out.push(bytes[i]);
            i += 1;
            continue;
        };
        let entity = &s[i + 1..i + semi_off];
        let decoded: Option<char> = match entity {
            "quot" => Some('"'),
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "apos" => Some('\''),
            _ => {
                if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok().and_then(char::from_u32)
                } else {
                    None
                }
            }
        };
        match decoded {
            Some(c) => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                i += semi_off + 1;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn og_image(html: &str) -> Option<String> {
    let mut from = 0;
    while let Some(rel) = html[from..].find("og:image") {
        let idx = from + rel;
        let tag_start = html[..idx].rfind('<')?;
        let after = &html[idx..];
        let tag_end_rel = after.find('>')?;
        if html[tag_start..idx].contains('>') {
            from = idx + "og:image".len();
            continue;
        }
        let tag = &html[tag_start..idx + tag_end_rel];
        if let Some(cpos) = tag.find("content=") {
            let rest = tag[cpos + "content=".len()..].trim_start();
            let quote = rest.chars().next()?;
            if quote == '"' || quote == '\'' {
                if let Some(end) = rest[1..].find(quote) {
                    let url = html_unescape(&rest[1..1 + end]);
                    if !url.is_empty() {
                        return Some(url);
                    }
                }
            }
        }
        from = idx + "og:image".len();
    }
    None
}

fn art_id_of(v: &Value) -> Option<i64> {
    v.get("art_id").and_then(|x| x.as_i64())
}

fn thumbnail_for(tralbum: &Value, html: &str) -> Option<String> {
    if let Some(url) = og_image(html) {
        return Some(url);
    }
    let current = tralbum.get("current");
    let album = current.and_then(|c| c.get("album"));
    let art_id = art_id_of(tralbum)
        .or_else(|| current.and_then(art_id_of))
        .or_else(|| album.and_then(art_id_of))?;
    Some(format!("https://f4.bcbits.com/img/a{art_id}_16.jpg"))
}

pub async fn extract(extractor: &mut crate::extractor::Extractor, raw: &str) -> Result<Info> {
    let _parsed = parse_bandcamp_url(raw)?;
    let url = raw.trim();
    let mut headers = BTreeMap::new();
    headers.insert("User-Agent".to_string(), UA.to_string());
    headers.insert(
        "Accept".to_string(),
        "text/html,application/xhtml+xml".to_string(),
    );
    let cookie = extractor.cookie_header_for_url(url);
    let html = get_text_with_retries(
        &extractor.http,
        url,
        &headers,
        cookie.as_deref(),
        extractor.opts.retries.max(1),
    )
    .await
    .with_context(|| format!("fetching Bandcamp page {url}"))?;
    let tralbum = parse_tralbum(&html)?;
    let thumbnail = thumbnail_for(&tralbum, &html);
    let trackinfo_count = tralbum
        .get("trackinfo")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let info = build_info(&tralbum, url, thumbnail.as_deref())?;
    if info.is_playlist() && info.entries.len() < trackinfo_count {
        extractor.warn(&format!(
            "Bandcamp album: skipped {} of {trackinfo_count} tracks with no streamable file",
            trackinfo_count - info.entries.len()
        ));
    }
    Ok(info)
}

pub fn build_info(tralbum: &Value, raw: &str, thumbnail: Option<&str>) -> Result<Info> {
    let trackinfo = tralbum
        .get("trackinfo")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("Bandcamp page has no trackinfo"))?
        .clone();
    if trackinfo.is_empty() {
        bail!("Bandcamp page has no tracks");
    }
    let item_type = tralbum
        .get("item_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let is_album = item_type == "album" || trackinfo.len() > 1;
    if !is_album {
        return build_track_info(tralbum, &trackinfo[0], raw, thumbnail);
    }

    let current = tralbum.get("current").cloned().unwrap_or(Value::Null);
    let mut playlist = Info::default();
    playlist.typ = Some("playlist".to_string());
    playlist.id = value_id(tralbum.get("id"))
        .or_else(|| value_id(current.get("id")))
        .or_else(|| parse_bandcamp_url(raw).ok().map(|p| p.slug))
        .unwrap_or_default();
    playlist.title = current
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            current
                .get("album")
                .and_then(|a| a.get("title"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
    playlist.playlist_title = playlist.title.clone();
    playlist.playlist_id = Some(playlist.id.clone());
    playlist.extractor = Some("bandcamp".to_string());
    playlist.extractor_key = Some("BandcampAlbum".to_string());
    playlist.webpage_url = Some(raw.to_string());
    playlist.original_url = Some(raw.to_string());
    playlist.uploader = artist_of(tralbum, &current);
    playlist.channel = playlist.uploader.clone();
    playlist.uploader_url = artist_url(raw);
    playlist.channel_url = playlist.uploader_url.clone();
    apply_release_date(&mut playlist, tralbum);
    if let Some(t) = thumbnail.filter(|s| !s.is_empty()) {
        playlist.thumbnails.push(Thumbnail {
            url: t.to_string(),
            ..Default::default()
        });
    }

    let mut entries = Vec::new();
    for (i, track) in trackinfo.iter().enumerate() {
        let Ok(mut entry) = build_track_info(tralbum, track, raw, thumbnail) else {
            continue;
        };
        entry.playlist = playlist.title.clone();
        entry.playlist_id = Some(playlist.id.clone());
        entry.playlist_title = playlist.title.clone();
        entry.playlist_index = Some(
            track
                .get("track_num")
                .and_then(|v| v.as_i64())
                .filter(|n| *n > 0)
                .unwrap_or((i + 1) as i64),
        );
        entries.push(entry);
    }
    if entries.is_empty() {
        bail!("Bandcamp album has no tracks with a streamable file");
    }
    let count = entries.len() as i64;
    for e in entries.iter_mut() {
        e.playlist_count = Some(count);
    }
    playlist.playlist_count = Some(count);
    playlist.entries = entries;
    Ok(playlist)
}

pub fn build_track_info(
    tralbum: &Value,
    track: &Value,
    raw: &str,
    thumbnail: Option<&str>,
) -> Result<Info> {
    let current = tralbum.get("current").cloned().unwrap_or(Value::Null);
    let id = value_id(track.get("track_id"))
        .or_else(|| value_id(track.get("id")))
        .or_else(|| value_id(current.get("id")))
        .or_else(|| parse_bandcamp_url(raw).ok().map(|p| p.slug))
        .unwrap_or_default();
    if id.is_empty() {
        bail!("Bandcamp track has no id");
    }
    let mut info = base_info(&id, "bandcamp", "Bandcamp");
    info.title = track
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            current
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
    info.description = current
        .get("about")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string());
    info.uploader = artist_of(tralbum, track);
    info.channel = info.uploader.clone();
    info.uploader_url = artist_url(raw);
    info.channel_url = info.uploader_url.clone();
    if let Some(d) = track.get("duration").and_then(|v| v.as_f64()) {
        if d > 0.0 {
            info.duration = Some(d);
            info.duration_string = Some(crate::model::format_duration_string(d));
        }
    }
    apply_release_date(&mut info, tralbum);
    info.webpage_url = track_webpage_url(track, raw);
    info.original_url = Some(raw.to_string());
    info.is_live = Some(false);
    info.live_status = Some("not_live".to_string());
    if let Some(t) = thumbnail.filter(|s| !s.is_empty()) {
        info.thumbnails.push(Thumbnail {
            url: t.to_string(),
            ..Default::default()
        });
    }
    let formats = formats_from_file(track.get("file"));
    if formats.is_empty() {
        bail!(
            "Bandcamp track {} has no streamable file formats",
            info.title.as_deref().unwrap_or(&id)
        );
    }
    info.formats = formats;
    Ok(info)
}

fn track_webpage_url(track: &Value, raw: &str) -> Option<String> {
    if let Some(link) = track.get("title_link").and_then(|v| v.as_str()) {
        if link.starts_with("http://") || link.starts_with("https://") {
            return Some(link.to_string());
        }
        if let Some(path) = link.strip_prefix('/') {
            let host = parse_bandcamp_url(raw)
                .map(|p| p.host)
                .unwrap_or_else(|_| "bandcamp.com".to_string());
            return Some(format!("https://{host}/{path}"));
        }
    }
    Some(raw.to_string())
}

fn artist_url(raw: &str) -> Option<String> {
    let parsed = parse_bandcamp_url(raw).ok()?;
    if parsed.subdomain.is_empty() {
        Some(format!("https://{}/", parsed.host))
    } else {
        Some(format!("https://{}.bandcamp.com/", parsed.subdomain))
    }
}

fn artist_of(tralbum: &Value, track: &Value) -> Option<String> {
    let from = |v: &Value| {
        v.get("artist")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    };
    from(track)
        .or_else(|| from(tralbum))
        .or_else(|| from(tralbum.get("current").unwrap_or(&Value::Null)))
        .or_else(|| {
            tralbum
                .get("current")
                .and_then(|c| c.get("album"))
                .and_then(from)
        })
}

fn value_id(v: Option<&Value>) -> Option<String> {
    let v = v?;
    if let Some(n) = v.as_i64() {
        if n != 0 {
            return Some(n.to_string());
        }
    }
    if let Some(n) = v.as_u64() {
        if n != 0 {
            return Some(n.to_string());
        }
    }
    v.as_str().filter(|s| !s.is_empty()).map(|s| s.to_string())
}

fn formats_from_file(file: Option<&Value>) -> Vec<Format> {
    let Some(obj) = file.and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut entries: Vec<(String, String)> = obj
        .iter()
        .filter_map(|(k, v)| {
            let url = v.as_str().filter(|s| !s.is_empty())?;
            Some((k.clone(), url.to_string()))
        })
        .collect();
    entries.sort();
    let mut formats = Vec::new();
    for (key, url) in entries {
        let (ext, abr) = parse_format_key(&key, &url);
        let mut f = Format::new(key, ext.clone());
        f.vcodec = "none".to_string();
        f.acodec = if ext.is_empty() {
            "mp3".to_string()
        } else {
            ext
        };
        f.abr = abr;
        f.tbr = abr;
        f.url = Some(url);
        f.source_preference = Some(50);
        formats.push(f);
    }
    formats.sort_by_key(crate::format_select::rank_key);
    formats
}

fn parse_format_key(key: &str, url: &str) -> (String, Option<f64>) {
    if let Some((prefix, suffix)) = key.split_once('-') {
        let ext = prefix.trim().to_ascii_lowercase();
        let digits: String = suffix.chars().take_while(|c| c.is_ascii_digit()).collect();
        let abr = digits.parse::<f64>().ok().filter(|n| *n > 0.0);
        return (ext, abr);
    }
    (ext_from_url(url), None)
}

fn ext_from_url(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if ext.is_empty() || ext.len() > 5 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        "mp3".to_string()
    } else {
        ext
    }
}

fn apply_release_date(info: &mut Info, tralbum: &Value) {
    let current = tralbum.get("current");
    let date_str = tralbum
        .get("album_release_date")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            current
                .and_then(|c| c.get("release_date"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        })
        .or_else(|| {
            current
                .and_then(|c| c.get("album"))
                .and_then(|a| a.get("release_date"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        });
    if let Some(s) = date_str {
        if let Some((ts, _yyyymmdd)) = parse_release_date(&s) {
            let yyyymmdd = epoch_to_yyyymmdd(ts);
            info.timestamp = Some(ts);
            info.upload_date = Some(yyyymmdd.clone());
            info.release_date = Some(yyyymmdd);
        }
    }
}

/// Parse "YYYY-MM-DD" and live Bandcamp's "04 Feb 2022 00:00:00 GMT"
/// into (unix timestamp, "YYYYMMDD").
fn parse_release_date(s: &str) -> Option<(i64, String)> {
    let s = s.trim();
    let ymd: Option<(i64, i64, i64)> = if s.len() >= 10
        && s.as_bytes().get(4) == Some(&b'-')
        && s.as_bytes().get(7) == Some(&b'-')
    {
        let y: i64 = s[..4].parse().ok()?;
        let m: i64 = s[5..7].parse().ok()?;
        let d: i64 = s[8..10].parse().ok()?;
        Some((y, m, d))
    } else {
        let mut parts = s.split_whitespace();
        let d: i64 = parts.next()?.parse().ok()?;
        let mon = parts.next()?;
        let y: i64 = parts.next()?.split('-').next()?.parse().ok()?;
        let m = month_from_abbrev(mon)?;
        Some((y, m, d))
    };
    let (y, m, d) = ymd?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let ts = days_from_civil(y, m, d) * 86400;
    Some((ts, format!("{y:04}{m:02}{d:02}")))
}

fn month_from_abbrev(s: &str) -> Option<i64> {
    let key = s.get(..3)?.to_ascii_lowercase();
    match key.as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

/// Days since 1970-01-01 for a civil (y, m, d) date (days_from_civil).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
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
    fn parses_track_and_album_urls() {
        let track = parse_bandcamp_url("https://radiohead.bandcamp.com/track/creep").unwrap();
        assert_eq!(track.kind, BandcampKind::Track);
        assert_eq!(track.subdomain, "radiohead");
        assert_eq!(track.slug, "creep");

        let album =
            parse_bandcamp_url("https://blackcountrynewroad.bandcamp.com/album/ants-from-up-there")
                .unwrap();
        assert_eq!(album.kind, BandcampKind::Album);
        assert_eq!(album.subdomain, "blackcountrynewroad");
        assert_eq!(album.slug, "ants-from-up-there");

        let other =
            parse_bandcamp_url("https://some-other-artist.bandcamp.com/track/a-song").unwrap();
        assert_eq!(other.subdomain, "some-other-artist");
        assert_eq!(other.kind, BandcampKind::Track);
        assert!(is_bandcamp_host("foo.bandcamp.com"));
        assert!(is_bandcamp_host("bandcamp.com"));
        assert!(!is_bandcamp_host("example.com"));
        assert!(!is_bandcamp_host("notbandcamp.com"));
        assert!(!is_bandcamp_host("bandcamp.com.evil.example"));
        assert!(looks_like_bandcamp("https://x.bandcamp.com/album/y"));
        assert!(!looks_like_bandcamp("https://example.com/track/y"));
        assert!(parse_bandcamp_url("https://example.com/track/creep").is_err());
        assert!(parse_bandcamp_url("https://radiohead.bandcamp.com/").is_err());
        assert!(parse_bandcamp_url("https://radiohead.bandcamp.com/discover").is_err());
    }

    #[test]
    fn parses_escaped_tralbum_fixture_into_track_formats() {
        let json = r#"{"id":123,"item_type":"track","artist":"Test Artist","art_id":999,"album_release_date":"2024-02-03","current":{"id":123,"title":"Song","artist":"Test Artist"},"trackinfo":[{"track_id":123,"title":"Song","duration":61.5,"track_num":1,"title_link":"/track/song","file":{"mp3-128":"https://t4.bcbits.com/stream/abc/mp3-128/123?p=0&ts=1&token=xyz","mp3-320":"https://t4.bcbits.com/stream/abc/mp3-320/123?p=0&ts=1"}}]}"#;
        let escaped = json.replace('&', "&amp;").replace('"', "&quot;");
        let html = format!(
            "<html><head><meta property=\"og:image\" content=\"https://f4.bcbits.com/img/a999_5.jpg\"></head><body><div data-tralbum=\"{escaped}\"></div></body></html>"
        );
        let tralbum = parse_tralbum(&html).unwrap();
        assert_eq!(tralbum["item_type"], "track");

        let thumb = thumbnail_for(&tralbum, &html);
        assert_eq!(
            thumb.as_deref(),
            Some("https://f4.bcbits.com/img/a999_5.jpg")
        );

        let track = &tralbum["trackinfo"][0];
        let info = build_track_info(
            &tralbum,
            track,
            "https://testartist.bandcamp.com/track/song",
            thumb.as_deref(),
        )
        .unwrap();
        assert_eq!(info.id, "123");
        assert_eq!(info.title.as_deref(), Some("Song"));
        assert_eq!(info.uploader.as_deref(), Some("Test Artist"));
        assert_eq!(info.duration, Some(61.5));
        assert_eq!(info.timestamp, Some(1706918400));
        assert_eq!(info.upload_date.as_deref(), Some("20240203"));
        assert_eq!(info.release_date.as_deref(), Some("20240203"));
        assert_eq!(info.formats.len(), 2);

        let f128 = info
            .formats
            .iter()
            .find(|f| f.format_id == "mp3-128")
            .expect("mp3-128 format");
        assert_eq!(f128.ext, "mp3");
        assert_eq!(f128.abr, Some(128.0));
        assert_eq!(f128.acodec, "mp3");
        assert_eq!(f128.vcodec, "none");
        assert_eq!(
            f128.url.as_deref(),
            Some("https://t4.bcbits.com/stream/abc/mp3-128/123?p=0&ts=1&token=xyz")
        );
    }

    #[test]
    fn parses_live_style_release_dates_and_thumb_fallback() {
        assert_eq!(
            parse_release_date("04 Feb 2022 00:00:00 GMT"),
            Some((1643932800, "20220204".to_string()))
        );
        assert_eq!(
            parse_release_date("2024-02-03"),
            Some((1706918400, "20240203".to_string()))
        );
        assert_eq!(epoch_to_yyyymmdd(1643932800), "20220204");
        let tralbum = serde_json::json!({"art_id": 42, "current": {}});
        assert_eq!(
            thumbnail_for(&tralbum, "<html><body>no meta</body></html>").as_deref(),
            Some("https://f4.bcbits.com/img/a42_16.jpg")
        );
    }

    #[test]
    fn builds_playlist_from_album_trackinfo() {
        let tralbum = serde_json::json!({
            "id": 7, "item_type": "album", "artist": "Alb Artist", "art_id": 5,
            "album_release_date": "22 Feb 1993 00:00:00 GMT",
            "current": {"id": 7, "title": "The Album", "artist": "Alb Artist"},
            "trackinfo": [
                {"track_id": 71, "title": "One", "duration": 10.0, "track_num": 1,
                 "title_link": "/track/one", "file": {"mp3-128": "https://t4.bcbits.com/s/71"}},
                {"track_id": 72, "title": "Two", "duration": 20.0, "track_num": 2,
                 "title_link": "/track/two", "file": {"mp3-128": "https://t4.bcbits.com/s/72"}}
            ]
        });
        let info = build_info(&tralbum, "https://alb.bandcamp.com/album/the-album", None).unwrap();
        assert_eq!(info.typ.as_deref(), Some("playlist"));
        assert_eq!(info.title.as_deref(), Some("The Album"));
        assert_eq!(info.entries.len(), 2);
        assert_eq!(info.entries[1].playlist_index, Some(2));
        assert_eq!(
            info.entries[0].webpage_url.as_deref(),
            Some("https://alb.bandcamp.com/track/one")
        );
    }
}
