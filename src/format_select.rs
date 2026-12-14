//! The `-f` format-selection language, mirroring upstream semantics:
//! `best`, `worst`, `bv*`, `ba`, `b`, explicit ids (`137`), filters
//! (`[height<=720]`, `[vcodec^=avc1]`, `[ext=mp4]`), merges (`bv+ba`),
//! fallbacks (`bv+ba/b`), groups (`(bv[height<=720]+ba)/best`),
//! and comma-separated multiple selectors (`137,140`).

use crate::model::{Format, SelectedFormat};
use anyhow::{bail, Result};
use regex::Regex;

#[derive(Debug, Clone)]
enum Atom {
    /// keyword like best/bv*/ba/w/wv*, or a literal format_id
    Word(String),
}

#[derive(Debug, Clone)]
struct Filter {
    field: String,
    op: String,
    value: String,
}

#[derive(Debug, Clone)]
enum Expr {
    /// atom/group with filters applied
    Select(Box<Expr>, Vec<Filter>),
    Word(Atom),
    Merge(Vec<Expr>),
    Fallback(Vec<Expr>),
    Multiple(Vec<Expr>),
}

pub fn select(formats: &[Format], spec: &str) -> Result<Vec<SelectedFormat>> {
    let mut p = Parser {
        chars: spec.chars().collect(),
        pos: 0,
    };
    let expr = p.parse_multiple()?;
    p.skip_ws();
    if p.pos < p.chars.len() {
        bail!(
            "unexpected trailing characters in format selection: {:?}",
            p.chars[p.pos..].iter().collect::<String>()
        );
    }
    let mut out = Vec::new();
    eval_top(&expr, formats, &mut out)?;
    if out.is_empty() {
        bail!("requested format not available");
    }
    Ok(out)
}

fn eval_top(expr: &Expr, formats: &[Format], out: &mut Vec<SelectedFormat>) -> Result<()> {
    match expr {
        Expr::Multiple(parts) => {
            for part in parts {
                eval_top(part, formats, out)?;
            }
            Ok(())
        }
        other => {
            let sel = eval(other, formats)?;
            match sel {
                Some(s) => {
                    out.push(s);
                    Ok(())
                }
                None => bail!("requested format not available"),
            }
        }
    }
}

/// Evaluate one fallback/merge expression to a single selection, if any.
fn eval(expr: &Expr, formats: &[Format]) -> Result<Option<SelectedFormat>> {
    match expr {
        Expr::Fallback(alts) => {
            for alt in alts {
                if let Some(s) = eval(alt, formats)? {
                    return Ok(Some(s));
                }
            }
            Ok(None)
        }
        Expr::Merge(parts) => {
            let mut fs = Vec::new();
            for part in parts {
                match eval(part, formats)? {
                    Some(s) => fs.extend(s.formats().iter().cloned()),
                    None => return Ok(None),
                }
            }
            if fs.len() == 1 {
                Ok(Some(SelectedFormat::Single(fs.into_iter().next().unwrap())))
            } else {
                Ok(Some(SelectedFormat::Merged(fs)))
            }
        }
        Expr::Multiple(parts) => {
            // Inside a merge/group a comma means "first that works" is not
            // upstream semantics; treat as fallback of singles by taking
            // the first successful part.
            for part in parts {
                if let Some(s) = eval(part, formats)? {
                    return Ok(Some(s));
                }
            }
            Ok(None)
        }
        Expr::Select(inner, filters) => {
            let pool = eval_pool(inner, formats)?;
            let pool: Vec<Format> = pool
                .into_iter()
                .filter(|f| filters.iter().all(|fl| filter_matches(f, fl)))
                .collect();
            Ok(pick_best(&pool).map(SelectedFormat::Single))
        }
        Expr::Word(_atom) => {
            let pool = eval_pool(expr, formats)?;
            Ok(pick_best(&pool).map(SelectedFormat::Single))
        }
    }
}

fn eval_pool(expr: &Expr, formats: &[Format]) -> Result<Vec<Format>> {
    match expr {
        Expr::Word(Atom::Word(w)) => Ok(pool_for_word(w, formats)),
        Expr::Select(inner, _) => eval_pool(inner, formats),
        Expr::Merge(_) | Expr::Fallback(_) => {
            // A group used as a filtered term: pool = the formats it selects.
            match eval(expr, formats)? {
                Some(s) => Ok(s.formats().to_vec()),
                None => Ok(Vec::new()),
            }
        }
        Expr::Multiple(_) => eval_pool(expr, formats),
    }
}

fn pick_best(pool: &[Format]) -> Option<Format> {
    pool.iter().max_by_key(|f| rank_key(f)).cloned()
}

fn pool_for_word(word: &str, formats: &[Format]) -> Vec<Format> {
    let usable: Vec<&Format> = formats
        .iter()
        .filter(|f| f.url.is_some() || !f.fragments.is_empty() || f.manifest_url.is_some())
        .collect();
    let pred: Box<dyn Fn(&Format) -> bool> = match word {
        "best" | "b" => Box::new(|f: &Format| (f.is_muxed() || f.is_image()) && !f.is_storyboard()),
        "best*" | "b*" => {
            Box::new(|f: &Format| (f.has_video() || f.has_audio()) && !f.is_storyboard())
        }
        "worst" | "w" => {
            Box::new(|f: &Format| (f.is_muxed() || f.is_image()) && !f.is_storyboard())
        }
        "worst*" | "w*" => {
            Box::new(|f: &Format| (f.has_video() || f.has_audio()) && !f.is_storyboard())
        }
        "bestvideo" | "bv" => Box::new(|f: &Format| f.has_video() && !f.has_audio()),
        "bestvideo*" | "bv*" => Box::new(|f: &Format| f.has_video() && !f.is_storyboard()),
        "worstvideo" | "wv" => Box::new(|f: &Format| f.has_video() && !f.has_audio()),
        "worstvideo*" | "wv*" => Box::new(|f: &Format| f.has_video() && !f.is_storyboard()),
        "bestaudio" | "ba" => Box::new(|f: &Format| f.has_audio() && !f.has_video()),
        "bestaudio*" | "ba*" => Box::new(|f: &Format| f.has_audio() && !f.is_storyboard()),
        "worstaudio" | "wa" => Box::new(|f: &Format| f.has_audio() && !f.has_video()),
        "worstaudio*" | "wa*" => Box::new(|f: &Format| f.has_audio() && !f.is_storyboard()),
        // explicit format_id (upstream also allows ext-like selectors to
        // fall through to id matching)
        other => {
            return usable
                .into_iter()
                .filter(|f| f.format_id == other)
                .cloned()
                .collect();
        }
    };
    let mut v: Vec<Format> = usable.into_iter().filter(|f| pred(f)).cloned().collect();
    if matches!(
        word,
        "worst"
            | "w"
            | "worst*"
            | "w*"
            | "worstvideo"
            | "wv"
            | "worstvideo*"
            | "wv*"
            | "worstaudio"
            | "wa"
            | "worstaudio*"
            | "wa*"
    ) {
        // For worst*, rank inversion is handled by picking min: encode by
        // reversing using a marker - simplest: sort ascending and take first
        // in pick_best via negative key trick: we instead handle in pick by
        // returning the min-ranked element directly is complex across call
        // sites, so stash preference inversion in `quality`.
        for f in &mut v {
            f.quality = Some(-f.quality.unwrap_or(0.0) - rank_key(f).0 as f64);
        }
        // pick_best uses rank_key, not quality, so instead: truncate to the
        // single worst element here and let pick_best return it.
        if let Some(worst) = v.iter().min_by_key(|f| rank_key(f)).cloned() {
            return vec![worst];
        }
    }
    v
}

/// Quality ranking, higher is better. Tuple order approximates upstream's
/// format sort for YouTube itags: storyboards last, then height, width,
/// fps, total bitrate, codec preference, then filesize.
pub fn rank_key(f: &Format) -> (i64, i64, i64, i64, i64, i64, i64, i64) {
    let storyboard_penalty = if f.is_storyboard() { 0 } else { 1 };
    let height = f.height.unwrap_or(0);
    let width = f.width.unwrap_or(0);
    let fps = (f.fps.unwrap_or(0.0) * 1000.0) as i64;
    let tbr = (f.bitrate() * 1000.0) as i64;
    let vcodec_prio = codec_prio(&f.vcodec);
    let acodec_prio = codec_prio(&f.acodec);
    let size = f.size_approx().min(i64::MAX as u64) as i64;
    // For audio-only formats height is 0 for all, so bitrate decides -
    // but tbr sits after fps in the tuple; audio fps is 0 too, fine.
    // Upstream's default sort puts vcodec before size/bitrate: AV1 wins
    // over VP9 at the same resolution/fps even when its bitrate is lower.
    // Audio-only formats have height/fps 0, so acodec decides there.
    (
        storyboard_penalty,
        height,
        width,
        fps,
        vcodec_prio,
        acodec_prio,
        size,
        tbr,
    )
}

fn codec_prio(codec: &str) -> i64 {
    let c = codec.to_lowercase();
    if c == "none" || c.is_empty() {
        return 0;
    }
    if c.starts_with("av01") {
        40
    } else if c.starts_with("vp9") || c.starts_with("vp09") {
        30
    } else if c.starts_with("avc1") || c.starts_with("h264") {
        20
    } else if c.starts_with("mp4v") || c.starts_with("vp8") {
        10
    } else if c.starts_with("opus") {
        25
    } else if c.starts_with("mp4a") {
        20
    } else if c.starts_with("vorbis") {
        15
    } else {
        5
    }
}

fn field_str(f: &Format, field: &str) -> Option<String> {
    let s = match field {
        "format_id" => f.format_id.clone(),
        "ext" => f.ext.clone(),
        "protocol" => f.protocol.clone(),
        "vcodec" => f.vcodec.clone(),
        "acodec" => f.acodec.clone(),
        "language" => f.language.clone().unwrap_or_default(),
        "format_note" => f.format_note.clone().unwrap_or_default(),
        "container" => f.container.clone().unwrap_or(f.ext.clone()),
        "dynamic_range" => f.dynamic_range.clone().unwrap_or_default(),
        "resolution" => f.resolution.clone().unwrap_or_else(|| f.resolution_str()),
        _ => return None,
    };
    Some(s)
}

fn field_num(f: &Format, field: &str) -> Option<f64> {
    match field {
        "height" => f.height.map(|x| x as f64),
        "width" => f.width.map(|x| x as f64),
        "fps" => f.fps,
        "tbr" => f.tbr,
        "vbr" => f.vbr,
        "abr" => f.abr,
        "asr" => f.asr.map(|x| x as f64),
        "filesize" => f.filesize.map(|x| x as f64),
        "filesize_approx" => f.filesize_approx.map(|x| x as f64),
        "quality" => f.quality,
        "preference" => f.preference,
        "source_preference" => f.source_preference.map(|x| x as f64),
        "audio_channels" => f.audio_channels.map(|x| x as f64),
        "rows" => f.rows.map(|x| x as f64),
        "columns" => f.columns.map(|x| x as f64),
        _ => None,
    }
}

fn filter_matches(f: &Format, fl: &Filter) -> bool {
    // `filesize` falls back to approx, upstream-style.
    let num = if fl.field == "filesize" {
        field_num(f, "filesize").or_else(|| field_num(f, "filesize_approx"))
    } else {
        field_num(f, &fl.field)
    };
    if let Some(n) = num {
        if let Ok(v) = fl.value.trim().parse::<f64>() {
            return match fl.op.as_str() {
                "=" => n == v,
                "!=" => n != v,
                "<" => n < v,
                "<=" => n <= v,
                ">" => n > v,
                ">=" => n >= v,
                _ => false,
            };
        }
    }
    let s = field_str(f, &fl.field).unwrap_or_default();
    let v = fl.value.trim();
    match fl.op.as_str() {
        "=" => s == v,
        "!=" => s != v,
        "<" => s.as_str() < v,
        "<=" => s.as_str() <= v,
        ">" => s.as_str() > v,
        ">=" => s.as_str() >= v,
        "^=" => s.starts_with(v),
        "$=" => s.ends_with(v),
        "*=" => s.contains(v),
        "~=" => Regex::new(v).map(|re| re.is_match(&s)).unwrap_or(false),
        _ => false,
    }
}

// ---------------------------------------------------------------- parser

struct Parser {
    chars: Vec<char>,
    pos: usize,
}

impl Parser {
    fn skip_ws(&mut self) {
        while self.pos < self.chars.len() && self.chars[self.pos].is_whitespace() {
            self.pos += 1;
        }
    }
    fn peek(&mut self) -> Option<char> {
        self.skip_ws();
        self.chars.get(self.pos).copied()
    }
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_multiple(&mut self) -> Result<Expr> {
        let mut parts = vec![self.parse_fallback()?];
        while self.eat(',') {
            parts.push(self.parse_fallback()?);
        }
        Ok(if parts.len() == 1 {
            parts.into_iter().next().unwrap()
        } else {
            Expr::Multiple(parts)
        })
    }

    fn parse_fallback(&mut self) -> Result<Expr> {
        let mut parts = vec![self.parse_merge()?];
        while self.eat('/') {
            parts.push(self.parse_merge()?);
        }
        Ok(if parts.len() == 1 {
            parts.into_iter().next().unwrap()
        } else {
            Expr::Fallback(parts)
        })
    }

    fn parse_merge(&mut self) -> Result<Expr> {
        let mut parts = vec![self.parse_term()?];
        while self.eat('+') {
            parts.push(self.parse_term()?);
        }
        Ok(if parts.len() == 1 {
            parts.into_iter().next().unwrap()
        } else {
            Expr::Merge(parts)
        })
    }

    fn parse_term(&mut self) -> Result<Expr> {
        self.skip_ws();
        let base: Expr = if self.eat('(') {
            let inner = self.parse_multiple()?;
            if !self.eat(')') {
                bail!("missing ')' in format selection");
            }
            inner
        } else {
            Expr::Word(Atom::Word(self.parse_word()?))
        };
        // trailing filters [field op value][...]
        let mut filters = Vec::new();
        while self.peek() == Some('[') {
            filters.push(self.parse_filter()?);
        }
        if filters.is_empty() {
            Ok(base)
        } else {
            Ok(Expr::Select(Box::new(base), filters))
        }
    }

    fn parse_word(&mut self) -> Result<String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.chars.len() {
            let c = self.chars[self.pos];
            if c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '*') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if start == self.pos {
            bail!("expected a format name in format selection");
        }
        Ok(self.chars[start..self.pos].iter().collect())
    }

    fn parse_filter(&mut self) -> Result<Filter> {
        // consume '['
        self.bump();
        self.skip_ws();
        let field = self.parse_word()?;
        self.skip_ws();
        // operator: two-char first
        let two: String = self.chars.iter().skip(self.pos).take(2).collect();
        let op = if ["!=", "<=", ">=", "^=", "$=", "*=", "~="].contains(&two.as_str()) {
            self.pos += 2;
            two
        } else {
            let c = self
                .bump()
                .ok_or_else(|| anyhow::anyhow!("unterminated filter"))?;
            c.to_string()
        };
        self.skip_ws();
        // value until ']' (may contain spaces? upstream trims; keep simple)
        let start = self.pos;
        while self.pos < self.chars.len() && self.chars[self.pos] != ']' {
            self.pos += 1;
        }
        let value: String = self.chars[start..self.pos]
            .iter()
            .collect::<String>()
            .trim()
            .to_string();
        if !self.eat(']') {
            bail!("unterminated '[' filter in format selection");
        }
        Ok(Filter { field, op, value })
    }
}

pub fn default_spec() -> &'static str {
    "bestvideo*+bestaudio/best"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Format;

    fn fmts() -> Vec<Format> {
        let mut v = Vec::new();
        let mut add = |id: &str, ext: &str, vc: &str, ac: &str, h: Option<i64>, tbr: f64| {
            let mut f = Format::new(id, ext);
            f.vcodec = vc.into();
            f.acodec = ac.into();
            f.height = h;
            f.tbr = Some(tbr);
            f.url = Some("https://example.com/x".into());
            v.push(f);
        };
        add("18", "mp4", "avc1", "mp4a", Some(360), 400.0);
        add("137", "mp4", "avc1", "none", Some(1080), 3000.0);
        add("136", "mp4", "avc1", "none", Some(720), 1500.0);
        add("248", "webm", "vp9", "none", Some(1080), 1200.0);
        add("140", "m4a", "none", "mp4a", None, 130.0);
        add("251", "webm", "none", "opus", None, 128.0);
        v
    }

    #[test]
    fn keywords_and_merge() {
        let f = fmts();
        let s = select(&f, "best").unwrap();
        assert_eq!(s[0].primary().format_id, "18");
        let s = select(&f, "137+140").unwrap();
        assert!(s[0].is_merge());
        assert_eq!(s[0].formats().len(), 2);
        let s = select(&f, "bv*+ba/b").unwrap();
        assert_eq!(s[0].formats()[0].format_id, "248"); // vp9 beats avc at same res
        assert_eq!(s[0].formats()[1].format_id, "251"); // opus beats mp4a
        let s = select(&f, "ba").unwrap();
        assert_eq!(s[0].primary().format_id, "251");
    }

    #[test]
    fn filters_and_fallback() {
        let f = fmts();
        let s = select(&f, "bv*[height<=720]").unwrap();
        assert_eq!(s[0].primary().format_id, "136"); // only 720p video in fixture
        let s = select(&f, "bv*[height<=720][ext=mp4]+ba[ext=m4a]/best").unwrap();
        assert_eq!(s[0].formats()[0].format_id, "136");
        assert_eq!(s[0].formats()[1].format_id, "140");
        let s = select(&f, "999/best").unwrap();
        assert_eq!(s[0].primary().format_id, "18");
        let s = select(&f, "bv*[vcodec^=avc1]").unwrap();
        assert_eq!(s[0].primary().format_id, "137");
        let s = select(&f, "(137+140)").unwrap();
        assert!(s[0].is_merge());
    }

    #[test]
    fn multiple_and_worst() {
        let f = fmts();
        let s = select(&f, "137,140").unwrap();
        assert_eq!(s.len(), 2);
        let s = select(&f, "wa").unwrap();
        assert_eq!(s[0].primary().format_id, "140"); // worst codec: mp4a < opus
        let s = select(&f, "wv").unwrap();
        assert_eq!(s[0].primary().format_id, "136");
    }

    #[test]
    fn av1_preferred_over_vp9_at_same_quality() {
        // Explicit tie case: AV1 must beat VP9 at the same res/fps even
        // though its bitrate is lower, matching upstream's vcodec ordering.
        let mut tie = Vec::new();
        let mut av1 = Format::new("399", "mp4");
        av1.vcodec = "av01.0.09M.08".into();
        av1.acodec = "none".into();
        av1.width = Some(1920);
        av1.height = Some(1080);
        av1.fps = Some(60.0);
        av1.tbr = Some(1022.0);
        av1.filesize = Some(10_000_000);
        av1.url = Some("https://example.com/av1".into());
        let mut vp9 = Format::new("303", "webm");
        vp9.vcodec = "vp9".into();
        vp9.acodec = "none".into();
        vp9.width = Some(1920);
        vp9.height = Some(1080);
        vp9.fps = Some(60.0);
        vp9.tbr = Some(3454.0);
        vp9.filesize = Some(60_000_000);
        vp9.url = Some("https://example.com/vp9".into());
        tie.push(vp9);
        tie.push(av1);
        let s = select(&tie, "bv*").unwrap();
        assert_eq!(s[0].primary().format_id, "399");
    }

    #[test]
    fn missing_format_errors() {
        let f = fmts();
        assert!(select(&f, "313").is_err());
    }
}
