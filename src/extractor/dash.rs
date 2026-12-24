//! Minimal DASH MPD parsing (SegmentBase single-file and basic
//! SegmentTemplate/SegmentList multi-segment representations).
use crate::model::{Format, Fragment};
use regex::Regex;

pub fn parse_mpd_formats(
    manifest: &str,
    manifest_url: &str,
    source_preference: i64,
) -> Vec<Format> {
    let mut out = Vec::new();
    let period_media = manifest; // segment defaults searched per representation below
    let _ = period_media;
    let rep_re = Regex::new(r"(?s)<Representation\b([^>]*)>(.*?)</Representation>").unwrap();
    let baseurl_re = Regex::new(r"<BaseURL>([^<]+)</BaseURL>").unwrap();
    let segtemplate_re = Regex::new(r"<SegmentTemplate\b([^>]*)").unwrap();
    let seglist_re = Regex::new(r"(?s)<SegmentList\b[^>]*>(.*?)</SegmentList>").unwrap();
    let segurl_re = Regex::new(r#"<SegmentURL\b[^>]*media="([^"]+)""#).unwrap();
    let seg_timeline_re = Regex::new(r"<S\b[^>]*>").unwrap();
    let adaptation_re = Regex::new(r"<AdaptationSet\b[^>]*>").unwrap();
    // AdaptationSet defaults inherited by each following representation
    // (mime/codecs and, for CDA-style manifests, video geometry/fps).
    struct AdaptationMeta {
        pos: usize,
        mime: String,
        codecs: String,
        width: Option<i64>,
        height: Option<i64>,
        fps: Option<f64>,
    }
    let mut adaptation_mimes: Vec<AdaptationMeta> = Vec::new();
    for m in adaptation_re.find_iter(manifest) {
        let tag = m.as_str();
        adaptation_mimes.push(AdaptationMeta {
            pos: m.start(),
            mime: attr(tag, "mimeType").unwrap_or_default(),
            codecs: attr(tag, "codecs").unwrap_or_default(),
            width: attr(tag, "width").and_then(|v| v.parse::<i64>().ok()),
            height: attr(tag, "height").and_then(|v| v.parse::<i64>().ok()),
            fps: attr(tag, "frameRate").and_then(|v| parse_frame_rate(&v)),
        });
    }
    // BaseURL elements outside representations (MPD/Period/AdaptationSet
    // scope) are inherited by every following representation.
    let rep_spans: Vec<(usize, usize)> = rep_re
        .find_iter(manifest)
        .map(|m| (m.start(), m.end()))
        .collect();
    let inherited_bases: Vec<(usize, String)> = baseurl_re
        .captures_iter(manifest)
        .filter_map(|c| {
            let whole = c.get(0)?;
            let inside_rep = rep_spans
                .iter()
                .any(|(s, e)| whole.start() >= *s && whole.start() < *e);
            if inside_rep {
                return None;
            }
            c.get(1)
                .map(|m| (whole.start(), xml_unescape(m.as_str().trim())))
        })
        .collect();
    for cap in rep_re.captures_iter(manifest) {
        let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let inner = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let start = cap.get(0).map(|m| m.start()).unwrap_or(0);
        let inner_start = cap.get(2).map(|m| m.start()).unwrap_or(start);
        let mut effective_base = manifest_url.to_string();
        for (pos, text) in &inherited_bases {
            if *pos < inner_start {
                effective_base = resolve_url(&effective_base, text);
            }
        }
        let adaptation = adaptation_mimes.iter().rev().find(|a| a.pos <= start);
        let mime = attr(attrs, "mimeType")
            .or_else(|| adaptation.map(|a| a.mime.clone()))
            .unwrap_or_default();
        let codecs = attr(attrs, "codecs")
            .or_else(|| adaptation.map(|a| a.codecs.clone()))
            .unwrap_or_default();
        let id_attr = attr(attrs, "id").unwrap_or_else(|| format!("dash{}", out.len()));
        let bandwidth: f64 = attr(attrs, "bandwidth")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0);
        let is_audio = mime.split('/').next() == Some("audio");
        let width = attr(attrs, "width")
            .and_then(|v| v.parse::<i64>().ok())
            .or_else(|| {
                if is_audio {
                    None
                } else {
                    adaptation.and_then(|a| a.width)
                }
            });
        let height = attr(attrs, "height")
            .and_then(|v| v.parse::<i64>().ok())
            .or_else(|| {
                if is_audio {
                    None
                } else {
                    adaptation.and_then(|a| a.height)
                }
            });
        let fps = attr(attrs, "frameRate")
            .and_then(|v| parse_frame_rate(&v))
            .or_else(|| {
                if is_audio {
                    None
                } else {
                    adaptation.and_then(|a| a.fps)
                }
            });
        let (kind, sub) = match mime.split_once('/') {
            Some((a, b)) => (a.to_string(), b.to_string()),
            None => (mime.clone(), String::new()),
        };
        let ext = match sub.as_str() {
            "mp4" => "mp4",
            "webm" => "webm",
            "" => {
                if mime.contains("audio") {
                    "m4a"
                } else {
                    "mp4"
                }
            }
            other => other,
        };
        let mut fmt = Format::new(id_attr.clone(), ext);
        fmt.protocol = "http_dash_segments".to_string();
        fmt.container = Some(sub.clone());
        fmt.source_preference = Some(source_preference);
        fmt.tbr = if bandwidth > 0.0 {
            Some(bandwidth / 1000.0)
        } else {
            None
        };
        fmt.width = width;
        fmt.height = height;
        fmt.fps = fps;
        fmt.resolution = match (width, height) {
            (Some(w), Some(h)) => Some(format!("{w}x{h}")),
            (_, Some(h)) => Some(format!("{h}p")),
            _ => None,
        };
        // Subtitle/text adaptations are not downloadable media formats.
        if matches!(kind.as_str(), "text" | "application" | "subtitle") {
            continue;
        }
        let codec_list: Vec<&str> = codecs
            .split(',')
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .collect();
        if kind == "audio" {
            fmt.vcodec = "none".to_string();
            fmt.acodec = codec_list
                .first()
                .copied()
                .unwrap_or("mp4a.40.2")
                .to_string();
            fmt.abr = fmt.tbr;
        } else {
            fmt.vcodec = codec_list.first().copied().unwrap_or("avc1").to_string();
            fmt.acodec = "none".to_string();
        }
        let base_url = baseurl_re
            .captures(inner)
            .and_then(|c| c.get(1))
            .map(|m| xml_unescape(m.as_str().trim()));
        let rep_dir = match &base_url {
            Some(b) => resolve_url(&effective_base, b),
            None => effective_base.clone(),
        };
        let _ = sub;
        if inner.contains("<SegmentBase") {
            // Single-file representation: full GET of BaseURL yields a
            // complete playable file for SegmentBase manifests.
            if base_url.is_some() {
                fmt.protocol = "https".to_string();
                fmt.url = Some(rep_dir.clone());
            }
        } else if let Some(template) = segtemplate_re
            .captures(inner)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .or_else(|| {
                segtemplate_re
                    .captures(manifest)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().to_string())
            })
        {
            let media_tmpl = attr(&template, "media").unwrap_or_default();
            let init_tmpl = attr(&template, "initialization");
            let start_number: i64 = attr(&template, "startNumber")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
            let duration_attr: f64 = attr(&template, "duration")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0);
            let timescale: f64 = attr(&template, "timescale")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1.0);
            let total_dur = presentation_duration_seconds(manifest);
            let timeline_count = {
                let mut count: i64 = 0;
                for sm in seg_timeline_re.find_iter(inner) {
                    let tag = sm.as_str();
                    let repeat: i64 = attr(tag, "r").and_then(|v| v.parse().ok()).unwrap_or(0);
                    count += 1 + repeat.max(0);
                }
                count
            };
            let seg_count = if timeline_count > 0 {
                timeline_count
            } else if duration_attr > 0.0 && total_dur > 0.0 {
                (total_dur / (duration_attr / timescale)).ceil() as i64
            } else {
                1
            };
            let mut fragments = Vec::new();
            if let Some(init) = init_tmpl {
                let u = expand_template(&init, &id_attr, "", 0, bandwidth);
                fragments.push(Fragment {
                    url: resolve_url(&rep_dir, &u),
                    duration: None,
                    is_sponsor_block: None,
                });
            }
            for i in 0..seg_count.max(1) {
                let u = expand_template(&media_tmpl, &id_attr, "", start_number + i, bandwidth);
                fragments.push(Fragment {
                    url: resolve_url(&rep_dir, &u),
                    duration: if duration_attr > 0.0 {
                        Some(duration_attr / timescale)
                    } else {
                        None
                    },
                    is_sponsor_block: None,
                });
            }
            fmt.fragments = fragments;
            fmt.url = fmt.fragments.first().map(|f| f.url.clone());
        } else if let Some(list_inner) = seglist_re
            .captures(inner)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
        {
            let mut fragments = Vec::new();
            for c in segurl_re.captures_iter(&list_inner) {
                let u = xml_unescape(c.get(1).map(|m| m.as_str()).unwrap_or(""));
                fragments.push(Fragment {
                    url: resolve_url(&rep_dir, &u),
                    duration: None,
                    is_sponsor_block: None,
                });
            }
            fmt.fragments = fragments;
            fmt.url = fmt.fragments.first().map(|f| f.url.clone());
        } else if base_url.is_some() {
            fmt.protocol = "https".to_string();
            fmt.url = Some(rep_dir.clone());
        }
        if fmt.url.is_some() || !fmt.fragments.is_empty() {
            fmt.format = Some(fmt.describe());
            out.push(fmt);
        }
    }
    out
}

fn xml_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn parse_frame_rate(s: &str) -> Option<f64> {
    if let Some((num, den)) = s.split_once('/') {
        let num: f64 = num.trim().parse().ok()?;
        let den: f64 = den.trim().parse().ok()?;
        if den != 0.0 {
            return Some(num / den);
        }
    }
    s.trim().parse().ok()
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let re = Regex::new(&format!(r#"\b{}\s*=\s*"([^"]*)""#, name)).ok()?;
    re.captures(tag)
        .and_then(|c| c.get(1))
        .map(|m| xml_unescape(m.as_str()))
}

fn resolve_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http") {
        return rel.to_string();
    }
    match url::Url::parse(base).and_then(|b| b.join(rel)) {
        Ok(u) => u.to_string(),
        Err(_) => rel.to_string(),
    }
}

fn expand_template(tmpl: &str, rep_id: &str, base: &str, number: i64, bandwidth: f64) -> String {
    let mut s = tmpl.replace("$RepresentationID$", rep_id);
    s = s.replace("$Number%05d$", &format!("{number:05}"));
    s = s.replace("$Number%09d$", &format!("{number:09}"));
    s = s.replace("$Number$", &number.to_string());
    s = s.replace("$Bandwidth$", &format!("{}", bandwidth as i64));
    format!("{base}{s}")
}

fn presentation_duration_seconds(manifest: &str) -> f64 {
    let Some(dur) = attr(manifest, "mediaPresentationDuration") else {
        return 0.0;
    };
    parse_iso_duration(&dur)
}

pub fn parse_iso_duration(s: &str) -> f64 {
    // PT#H#M#S (fractional seconds allowed)
    let s = s.trim().trim_start_matches('P').trim_start_matches('T');
    let mut total = 0.0f64;
    let mut num = String::new();
    for c in s.chars() {
        match c {
            'H' => {
                total += num.parse::<f64>().unwrap_or(0.0) * 3600.0;
                num.clear();
            }
            'M' => {
                total += num.parse::<f64>().unwrap_or(0.0) * 60.0;
                num.clear();
            }
            'S' => {
                total += num.parse::<f64>().unwrap_or(0.0);
                num.clear();
            }
            '.' | '0'..='9' => num.push(c),
            _ => {}
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_segmentbase_mpd() {
        let mpd = include_str!("../testdata/reddit.mpd");
        let fmts = parse_mpd_formats(mpd, "https://v.redd.it/abc/DASHPlaylist.mpd", 60);
        assert_eq!(fmts.len(), 4);
        let video = fmts.iter().find(|f| f.format_id == "VIDEO-1").unwrap();
        assert_eq!(video.height, Some(480));
        assert_eq!(video.width, Some(264));
        assert_eq!(video.vcodec, "avc1.4d401f");
        assert!(video.url.as_deref().unwrap().ends_with("DASH_2_4_M"));
        let audio = fmts.iter().find(|f| f.format_id == "AUDIO-1").unwrap();
        assert_eq!(audio.acodec, "mp4a.40.2");
        assert!(audio.url.as_deref().unwrap().ends_with("/audio"));
    }
    #[test]
    fn iso_duration() {
        assert_eq!(parse_iso_duration("PT11.796S"), 11.796);
        assert_eq!(parse_iso_duration("PT1H2M3S"), 3723.0);
    }
    #[test]
    fn inherits_adaptation_geometry() {
        let mpd = r#"<MPD><Period>
<AdaptationSet id="0" contentType="video" width="854" height="480" frameRate="12800/512">
  <Representation id="0" bandwidth="478572" codecs="avc1.42c01e" mimeType="video/mp4">
    <BaseURL>video.mp4</BaseURL><SegmentBase indexRange="835-1142"><Initialization range="0-834"/></SegmentBase>
  </Representation>
</AdaptationSet>
</Period></MPD>"#;
        let fmts = parse_mpd_formats(mpd, "https://cdn.example/v.mpd", 45);
        assert_eq!(fmts.len(), 1);
        assert_eq!(fmts[0].width, Some(854));
        assert_eq!(fmts[0].height, Some(480));
        assert_eq!(fmts[0].fps, Some(25.0));
        assert_eq!(fmts[0].vcodec, "avc1.42c01e");
    }
}
