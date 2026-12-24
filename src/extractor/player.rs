//! Parsing of Innertube player responses and the watch page.
use super::clients::Client;
use super::signature::{parse_signature_cipher, PlayerSolver};
use crate::js_runtime::JsRuntime;
use crate::model::{
    format_duration_string, Format, Fragment, Info, SubtitleFormat, SubtitleMap, Thumbnail,
};
use anyhow::{bail, Result};
use serde_json::Value;
use std::collections::BTreeMap;

/// Extract the first balanced JSON value after `marker` in an HTML page
/// (e.g. `ytInitialPlayerResponse = {...};`).
pub fn extract_json_after(html: &str, marker: &str) -> Option<Value> {
    let start = html.find(marker)?;
    let brace = html[start..].find('{')? + start;
    let slice = &html[brace..];
    let mut de = serde_json::Deserializer::from_str(slice).into_iter::<Value>();
    match de.next() {
        Some(Ok(v)) => Some(v),
        _ => None,
    }
}

pub fn text_of(v: &Value) -> Option<String> {
    if let Some(s) = v.get("simpleText").and_then(|x| x.as_str()) {
        return Some(s.to_string());
    }
    if let Some(runs) = v.get("runs").and_then(|x| x.as_array()) {
        let s: String = runs
            .iter()
            .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
            .collect();
        if !s.is_empty() {
            return Some(s);
        }
    }
    v.get("text")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
}

pub fn parse_i64_str(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::String(s)) => s.parse().ok(),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

/// Parse `streamingData` formats for one client. Ciphered formats are
/// deciphered when a solver is supplied; formats with neither `url` nor a
/// decipherable cipher (SABR slots) are dropped.
pub fn parse_streaming_formats(
    streaming: &Value,
    client: &Client,
    source_preference: i64,
    solver: Option<&mut PlayerSolver>,
    rt: Option<&dyn JsRuntime>,
    po_token: Option<&str>,
    allow_no_url: bool,
) -> Vec<Format> {
    let mut solver = solver;
    let mut out = Vec::new();
    for key in ["formats", "adaptiveFormats"] {
        let Some(list) = streaming.get(key).and_then(|v| v.as_array()) else {
            continue;
        };
        for f in list {
            if let Some(fmt) = parse_one_format(
                f,
                client,
                source_preference,
                solver.as_deref_mut(),
                rt,
                po_token,
                allow_no_url,
            ) {
                out.push(fmt);
            }
        }
    }
    out
}

#[allow(clippy::needless_option_as_deref, clippy::option_as_ref_deref)]
fn parse_one_format(
    f: &Value,
    client: &Client,
    source_preference: i64,
    mut solver: Option<&mut PlayerSolver>,
    rt: Option<&dyn JsRuntime>,
    po_token: Option<&str>,
    allow_no_url: bool,
) -> Option<Format> {
    let itag = f.get("itag")?.as_i64()?;
    let mime = f.get("mimeType")?.as_str().unwrap_or("");
    let (kind, sub) = mime.split(';').next().unwrap_or("").split_once('/')?;
    let codecs_str = mime
        .split("codecs=")
        .nth(1)
        .unwrap_or("")
        .trim()
        .trim_matches('"');
    let codec_list: Vec<&str> = codecs_str
        .split(',')
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .collect();
    let (mut vcodec, mut acodec) = ("none".to_string(), "none".to_string());
    for c in &codec_list {
        if kind == "video" && vcodec == "none" {
            vcodec = c.to_string();
        } else if kind == "audio" && acodec == "none" {
            acodec = c.to_string();
        } else if vcodec == "none" {
            vcodec = c.to_string();
        } else if acodec == "none" {
            acodec = c.to_string();
        }
    }
    // muxed formats carry `video/mp4; codecs="avc, mp4a"` - first is video.
    if kind == "video" && codec_list.len() > 1 && acodec == "none" {
        acodec = codec_list[1].to_string();
    }
    let ext = match (kind, sub) {
        ("audio", "mp4") => "m4a".to_string(),
        (_, other) => other.to_string(),
    };

    // URL resolution
    let mut url: Option<String> = None;
    let mut ciphered = false;
    if let Some(u) = f.get("url").and_then(|v| v.as_str()) {
        url = Some(u.to_string());
    } else if let Some(cipher) = f.get("signatureCipher").and_then(|v| v.as_str()) {
        ciphered = true;
        if let Some((s, sp, base)) = parse_signature_cipher(cipher) {
            if let (Some(solv), Some(runtime)) = (solver.as_deref_mut(), rt) {
                if let Ok(sig) = solv.decrypt_signature(runtime, &s) {
                    url = Some(append_query_param(&base, &sp, &sig));
                }
            }
        }
    }
    if url.is_none() && !allow_no_url {
        return None;
    }
    // `n` throttling param: transform only for JS-player clients / ciphered
    // urls; direct-URL clients' urls work as issued.
    if client.requires_js_player || ciphered {
        if let (Some(solv), Some(runtime)) = (solver.as_deref_mut(), rt) {
            if let Some(u) = &url {
                if let Some(nv) = query_param(u, "n") {
                    if let Ok(n2) = solv.decrypt_n(runtime, &nv) {
                        url = Some(replace_query_param(u, "n", &n2));
                    }
                }
            }
        }
    }
    if let Some(pot) = po_token {
        if !pot.is_empty() {
            if let Some(u) = &url {
                url = Some(append_query_param(u, "pot", pot));
            }
        }
    }
    let url = url;

    let bitrate = f.get("bitrate").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let avg_bitrate = f.get("averageBitrate").and_then(|v| v.as_f64());
    let width = f.get("width").and_then(|v| v.as_i64());
    let height = f.get("height").and_then(|v| v.as_i64());
    let fps = f.get("fps").and_then(|v| v.as_f64());
    let is_video = kind == "video";
    let is_audio = kind == "audio";
    let mut fmt = Format::new(itag.to_string(), ext);
    fmt.vcodec = vcodec;
    fmt.acodec = acodec;
    fmt.width = width;
    fmt.height = height;
    fmt.fps = fps;
    if is_video && is_audio {
        fmt.tbr = Some(bitrate / 1000.0);
    } else if is_video {
        fmt.vbr = Some(bitrate / 1000.0);
        fmt.tbr = Some(bitrate / 1000.0);
        if let Some(a) = avg_bitrate {
            fmt.vbr = Some(a / 1000.0);
        }
    } else {
        fmt.abr = Some(avg_bitrate.unwrap_or(bitrate) / 1000.0);
        fmt.tbr = Some(avg_bitrate.unwrap_or(bitrate) / 1000.0);
    }
    fmt.filesize = f
        .get("contentLength")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok());
    fmt.quality = f.get("quality").and_then(|v| v.as_i64()).map(|q| q as f64);
    fmt.format_note = f
        .get("qualityLabel")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    fmt.source_preference = Some(source_preference);
    fmt.url = url;
    fmt.client = Some(client.key.to_string());
    fmt.resolution = match (width, height) {
        (Some(w), Some(h)) => Some(format!("{w}x{h}")),
        (_, Some(h)) => Some(format!("{h}p")),
        _ => None,
    };
    // dynamic range
    if let Some(ci) = f.get("colorInfo") {
        let prim = ci.get("primaries").and_then(|v| v.as_str()).unwrap_or("");
        if prim.contains("2020") {
            fmt.dynamic_range = Some("HDR".to_string());
        }
    }
    // dubbed audio track
    if let Some(at) = f.get("audioTrack") {
        let id = at.get("id").and_then(|v| v.as_str()).map(|s| s.to_string());
        let language = id
            .as_deref()
            .map(|i| i.split('.').next().unwrap_or(i).to_string())
            .filter(|l| l.len() >= 2 && l.len() <= 12);
        fmt.language = language;
        fmt.audio_track = Some(crate::model::AudioTrack {
            id,
            display_name: at
                .get("displayName")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            audio_is_default: at.get("audioIsDefault").and_then(|v| v.as_bool()),
        });
        // Distinguish dubbed variants of the same itag upstream-style.
        if let Some(at2) = &fmt.audio_track {
            if let Some(tid) = &at2.id {
                if at2.audio_is_default == Some(false) {
                    fmt.format_id = format!("{}-a{}", itag, sanitize_track_id(tid));
                }
            }
        }
    }
    fmt.format = Some(fmt.describe());
    Some(fmt)
}

fn sanitize_track_id(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

pub fn append_query_param(url: &str, key: &str, value: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!(
        "{url}{sep}{key}={}",
        percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC)
    )
}

pub fn replace_query_param(url: &str, key: &str, value: &str) -> String {
    // simple textual replacement of `key=...` up to `&` or end
    let needle = format!("{key}=");
    if let Some(pos) = url.find(&needle) {
        let start = pos + needle.len();
        let end = url[start..]
            .find('&')
            .map(|p| start + p)
            .unwrap_or(url.len());
        format!("{}{}{}", &url[..start], value, &url[end..])
    } else {
        append_query_param(url, key, value)
    }
}

pub fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(
                    percent_encoding::percent_decode_str(v)
                        .decode_utf8_lossy()
                        .into_owned(),
                );
            }
        }
    }
    None
}

/// Fill `filesize_approx` from bitrate*duration when exact size is unknown.
pub fn fill_filesize_approx(formats: &mut [Format], duration: Option<f64>) {
    if let Some(d) = duration {
        for f in formats.iter_mut() {
            if f.filesize.is_none() && f.filesize_approx.is_none() {
                let br = f.bitrate();
                if br > 0.0 {
                    f.filesize_approx = Some((br * 1000.0 * d / 8.0) as u64);
                }
            }
        }
    }
}

/// Parse caption tracks into (manual subtitles, automatic captions).
pub fn parse_captions(player: &Value, client_key: &str) -> (SubtitleMap, SubtitleMap) {
    let mut subs_map: SubtitleMap = BTreeMap::new();
    let mut auto_map: SubtitleMap = BTreeMap::new();
    let Some(tracks) = player
        .get("captions")
        .and_then(|c| c.get("playerCaptionsTracklistRenderer"))
        .and_then(|r| r.get("captionTracks"))
        .and_then(|t| t.as_array())
    else {
        return (subs_map, auto_map);
    };
    const FMTS: &[&str] = &["json3", "srv3", "srv2", "srv1", "ttml", "vtt", "srt"];
    for track in tracks {
        let Some(base) = track.get("baseUrl").and_then(|v| v.as_str()) else {
            continue;
        };
        let lang = track
            .get("languageCode")
            .and_then(|v| v.as_str())
            .unwrap_or("und")
            .to_string();
        let name = track
            .get("name")
            .and_then(text_of)
            .unwrap_or_else(|| lang.clone());
        let is_asr = track.get("kind").and_then(|v| v.as_str()) == Some("asr");
        let mut formats = Vec::new();
        for ext in FMTS {
            let key = if *ext == "srt" { "vtt" } else { ext };
            let url = set_query_param(base, "fmt", key);
            formats.push(SubtitleFormat {
                ext: ext.to_string(),
                url,
                name: Some(name.clone()),
                client: Some(client_key.to_string()),
            });
        }
        let target = if is_asr { &mut auto_map } else { &mut subs_map };
        // Dubbed/member tracks share a languageCode; keep first per lang
        // unless frames differ - use track id suffix as map key upstream
        // does (`en` vs `en-dubbed` variants are separate format lists).
        let map_key = track
            .get("audioTrack")
            .and_then(|a| a.get("id"))
            .and_then(|i| i.as_str())
            .map(|i| i.to_string())
            .unwrap_or_else(|| lang.clone());
        target.entry(map_key).or_insert(formats);
    }
    (subs_map, auto_map)
}

fn set_query_param(url: &str, key: &str, value: &str) -> String {
    if url.contains(&format!("{key}=")) {
        replace_query_param(url, key, value)
    } else {
        append_query_param(url, key, value)
    }
}

/// Parse storyboards into `sb0..sbN` mhtml formats (upstream numbering:
/// sb0 is the largest sprite).
pub fn parse_storyboards(streaming: &Value, duration: Option<f64>) -> Vec<Format> {
    let Some(spec) = streaming
        .get("storyboards")
        .and_then(|s| s.get("playerStoryboardSpecRenderer"))
        .and_then(|r| r.get("spec"))
        .and_then(|v| v.as_str())
    else {
        return Vec::new();
    };
    let mut parts = spec.split('|');
    let Some(template) = parts.next() else {
        return Vec::new();
    };
    let mut entries: Vec<(i64, i64, i64, i64, i64, f64)> = Vec::new(); // w,h,count,cols,rows,interval_ms
    for seg in parts {
        let f: Vec<&str> = seg.split('#').collect();
        if f.len() < 6 {
            continue;
        }
        let num = |i: usize| f.get(i).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        entries.push((
            num(0),
            num(1),
            num(2),
            num(3),
            num(4),
            f[5].parse::<f64>().unwrap_or(0.0),
        ));
    }
    let n = entries.len();
    let mut out = Vec::new();
    for (idx, (w, h, count, cols, rows, interval_ms)) in entries.iter().enumerate() {
        let level = idx as i64;
        let per_page = (cols * rows).max(1);
        let pages = if *count == 0 {
            1
        } else {
            ((*count as f64) / per_page as f64).ceil() as i64
        };
        let mut fmt = Format::new(format!("sb{}", n - 1 - idx), "mhtml");
        fmt.format_note = Some("storyboard".to_string());
        fmt.protocol = "mhtml".to_string();
        fmt.width = Some(*w);
        fmt.height = Some(*h);
        fmt.columns = Some(*cols);
        fmt.rows = Some(*rows);
        fmt.fps = if *interval_ms > 0.0 {
            Some(1000.0 / interval_ms)
        } else {
            None
        };
        let mut frags = Vec::new();
        for page in 0..pages.max(1) {
            let u = template
                .replace("$L", &level.to_string())
                .replace("$M", &page.to_string())
                .replace("$N", &page.to_string());
            let frag_dur = duration.map(|d| {
                let total_dur = if *interval_ms > 0.0 {
                    (*count as f64) * interval_ms / 1000.0
                } else {
                    d
                };
                if page + 1 >= pages {
                    total_dur - (page * per_page) as f64 * interval_ms / 1000.0
                } else {
                    per_page as f64 * interval_ms / 1000.0
                }
            });
            frags.push(Fragment {
                url: u,
                duration: frag_dur,
                is_sponsor_block: None,
            });
        }
        fmt.fragments = frags;
        fmt.url = fmt.fragments.first().map(|f| f.url.clone());
        fmt.format = Some(fmt.describe());
        out.push(fmt);
    }
    out
}

/// Merge metadata from a (rich WEB) player response into `info`.
/// Fields already set by a direct client are not overwritten unless empty,
/// except upload/microformat fields which only the watch-page response has.
pub fn merge_player_metadata(info: &mut Info, player: &Value) {
    let vd = player.get("videoDetails");
    if let Some(vd) = vd {
        if info.title.is_none() {
            info.title = vd
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
        }
        if info.description.is_none() {
            info.description = vd
                .get("shortDescription")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
        }
        if info.duration.is_none() {
            info.duration = parse_i64_str(vd.get("lengthSeconds")).map(|v| v as f64);
        }
        if info.view_count.is_none() {
            info.view_count = parse_i64_str(vd.get("viewCount"));
        }
        if info.channel.is_none() {
            info.channel = vd
                .get("author")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            info.uploader = info.channel.clone();
        }
        if let Some(cid) = vd.get("channelId").and_then(|v| v.as_str()) {
            if info.channel_id.is_none() {
                info.channel_id = Some(cid.to_string());
                info.uploader_id = Some(cid.to_string());
            }
        }
        if info.tags.is_empty() {
            if let Some(tags) = vd.get("keywords").and_then(|v| v.as_array()) {
                info.tags = tags
                    .iter()
                    .filter_map(|t| t.as_str().map(|s| s.to_string()))
                    .collect();
            }
        }
        let is_live_content = vd
            .get("isLiveContent")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if is_live_content && info.is_live.is_none() {
            info.is_live = Some(true);
        }
        if info.thumbnails.is_empty() {
            if let Some(thumbs) = vd
                .get("thumbnail")
                .and_then(|t| t.get("thumbnails"))
                .and_then(|t| t.as_array())
            {
                info.thumbnails = thumbs.iter().map(parse_thumbnail).collect();
            }
        }
    }
    // microformat (only in the WEB/watch-page response)
    if let Some(mf) = player
        .get("microformat")
        .and_then(|m| m.get("playerMicroformatRenderer"))
    {
        if info.upload_date.is_none() {
            if let Some(pd) = mf.get("publishDate").and_then(|v| v.as_str()) {
                info.upload_date = Some(pd.replace('-', ""));
                info.release_date = info.upload_date.clone();
            }
        }
        if let Some(ud) = mf.get("uploadDate").and_then(|v| v.as_str()) {
            if info.timestamp.is_none() {
                info.timestamp = parse_rfc3339_approx(ud);
            }
        }
        if info.channel.is_none() {
            info.channel = mf
                .get("ownerChannelName")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
        }
        if info.uploader_url.is_none() {
            if let Some(cu) = mf.get("ownerProfileUrl").and_then(|v| v.as_str()) {
                info.uploader_url = Some(cu.to_string());
                info.channel_url = Some(cu.to_string());
            }
        }
        if info.categories.is_empty() {
            if let Some(c) = mf.get("category").and_then(|v| v.as_str()) {
                info.categories = vec![c.to_string()];
            }
        }
        if mf.get("liveBroadcastDetails").is_some() {
            info.is_live = Some(true);
            if info.live_status.is_none() {
                info.live_status = Some("is_live".to_string());
            }
        }
        if info.thumbnails.is_empty() {
            if let Some(thumbs) = mf
                .get("thumbnail")
                .and_then(|t| t.get("thumbnails"))
                .and_then(|t| t.as_array())
            {
                info.thumbnails = thumbs.iter().map(parse_thumbnail).collect();
            }
        }
        if info.description.is_none() {
            info.description = mf
                .get("description")
                .and_then(text_of)
                .filter(|s| !s.is_empty());
        }
    }
    if let Some(ps) = player.get("playabilityStatus") {
        if info.playable_in_embed.is_none() {
            info.playable_in_embed = ps.get("playableInEmbed").and_then(|v| v.as_bool());
        }
    }
    if info.channel_url.is_none() {
        if let Some(cid) = &info.channel_id {
            info.channel_url = Some(format!("https://www.youtube.com/channel/{cid}"));
        }
    }
    if info.uploader_url.is_none() {
        info.uploader_url = info.channel_url.clone();
    }
    if info.uploader_id.is_none() {
        info.uploader_id = info.channel_id.clone();
    }
    if info.uploader.is_none() {
        info.uploader = info.channel.clone();
    }
    if let Some(d) = info.duration {
        if info.duration_string.is_none() {
            info.duration_string = Some(format_duration_string(d));
        }
    }
    if info.is_live == Some(true) && info.live_status.is_none() {
        info.live_status = Some("is_live".to_string());
    }
    if info.is_live == Some(false) && info.live_status.is_none() {
        info.live_status = Some("not_live".to_string());
    }
    annotate_thumbnails(&mut info.thumbnails);
}

pub fn parse_thumbnail(v: &Value) -> Thumbnail {
    let url = v
        .get("url")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let width = v.get("width").and_then(|x| x.as_i64());
    let height = v.get("height").and_then(|x| x.as_i64());
    Thumbnail {
        url,
        width,
        height,
        id: None,
        resolution: match (width, height) {
            (Some(w), Some(h)) => Some(format!("{w}x{h}")),
            _ => None,
        },
        preference: None,
    }
}

pub fn annotate_thumbnails(thumbs: &mut [Thumbnail]) {
    // Upstream sorts thumbnails and ids them; preference: maxres-like big
    // thumbs rank just below -1 handled by our best_thumbnail max.
    for (i, t) in thumbs.iter_mut().enumerate() {
        if t.id.is_none() {
            t.id = Some(i.to_string());
        }
        let area = t.width.unwrap_or(0) * t.height.unwrap_or(0);
        t.preference = Some(if area >= 1920 * 1080 {
            0
        } else if area == 0 {
            -2
        } else {
            area / 10000
        });
    }
}

/// Small RFC3339 -> epoch conversion: `YYYY-MM-DDTHH:MM:SS[Z|+HH:MM|-HH:MM]`
/// (fractional seconds are ignored). Full calendar math via days-from-civil;
/// no chrono dependency. The offset is subtracted so the result is UTC.
pub fn parse_rfc3339_approx(s: &str) -> Option<i64> {
    let date = s.get(..10)?;
    let mut it = date.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let d: i64 = it.next()?.parse().ok()?;
    let time = s.get(11..19).unwrap_or("00:00:00");
    let mut tit = time.split(':');
    let hh: i64 = tit.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let mm: i64 = tit.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let ss: i64 = tit.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let offset = tz_offset_seconds(s.get(19..).unwrap_or("")).unwrap_or(0);
    let days = days_from_civil(y, m, d);
    Some(days * 86400 + hh * 3600 + mm * 60 + ss - offset)
}

/// `+HH:MM` / `-HH:MM` / `+HHMM` -> offset seconds (East of UTC).
fn tz_offset_seconds(rest: &str) -> Option<i64> {
    let i = rest.find(['+', '-'])?;
    let core = &rest[i..];
    let sign: i64 = if core.starts_with('-') { -1 } else { 1 };
    let digits: Vec<u8> = core
        .chars()
        .skip(1)
        .filter(|c| c.is_ascii_digit())
        .map(|c| c as u8 - b'0')
        .collect();
    if digits.len() < 2 {
        return Some(0);
    }
    let h = (digits[0] * 10 + digits[1]) as i64;
    let m = if digits.len() >= 4 {
        (digits[2] * 10 + digits[3]) as i64
    } else {
        0
    };
    Some(sign * (h * 3600 + m * 60))
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    // Howard Hinnant's algorithm.
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn check_playable(player: &Value) -> Result<()> {
    let Some(ps) = player.get("playabilityStatus") else {
        return Ok(());
    };
    let status = ps.get("status").and_then(|v| v.as_str()).unwrap_or("");
    if status == "OK" || status.is_empty() {
        return Ok(());
    }
    let reason = ps
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or(status)
        .to_string();
    let sub = ps
        .get("errorScreen")
        .and_then(|e| e.get("playerErrorMessageRenderer"))
        .and_then(|r| r.get("subReason"))
        .and_then(text_of)
        .unwrap_or_default();
    bail!(
        "YouTube said: {}{}",
        reason,
        if sub.is_empty() {
            String::new()
        } else {
            format!(" ({sub})")
        }
    )
}

#[cfg(test)]
mod tests {
    use super::parse_rfc3339_approx;

    #[test]
    fn parses_utc_and_offset_dates() {
        assert_eq!(
            parse_rfc3339_approx("2021-11-24T18:17:11Z"),
            Some(1637777831)
        );
        assert_eq!(
            parse_rfc3339_approx("2016-02-20T11:36:58+01:00"),
            Some(1455964618)
        );
        assert_eq!(
            parse_rfc3339_approx("2016-02-20T10:36:58Z"),
            Some(1455964618)
        );
        assert_eq!(
            parse_rfc3339_approx("2016-02-20T10:36:58+00:00"),
            Some(1455964618)
        );
    }
}
