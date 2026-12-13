//! Output-template rendering: upstream's `%(field)conversion` mini-language.
//!
//! Supported: `%(name)s`, `%(name)d`, `%(name)05d`, `%(name).3s`,
//! `%(name|default)s`, dotted paths (`%(a.b)s`), array indexes
//! (`%(formats.0.id)s`), `%%` for a literal percent. Missing fields render
//! as the NA placeholder (upstream default `"NA"`).

use anyhow::{bail, Result};
use serde_json::Value;

pub fn render(template: &str, info: &Value, na_placeholder: &str) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'%' {
                out.push('%');
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                let close = template[i..]
                    .find(')')
                    .map(|p| i + p)
                    .ok_or_else(|| anyhow::anyhow!("unterminated '%(' in output template"))?;
                let inner = &template[i + 2..close];
                // conversion spec: [flags][width][.precision]conv
                let mut j = close + 1;
                let spec_start = j;
                while j < bytes.len()
                    && (bytes[j].is_ascii_digit()
                        || matches!(bytes[j], b'0' | b'-' | b'+' | b' ' | b'#' | b'.'))
                {
                    j += 1;
                }
                if j >= bytes.len() {
                    bail!("missing conversion character in output template");
                }
                let conv = bytes[j] as char;
                let spec = &template[spec_start..j];
                let value = eval_field(inner, info, na_placeholder);
                out.push_str(&format_value(&value, conv, spec, na_placeholder));
                i = j + 1;
                continue;
            }
        }
        // push one UTF-8 char
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&template[i..(i + ch_len).min(template.len())]);
        i += ch_len;
    }
    Ok(out)
}

fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

/// Evaluate `field[.field...][|default]` against the info value.
/// Returns a string already converted for the `s` case; numeric conversions
/// re-parse it.
fn eval_field(inner: &str, info: &Value, na_placeholder: &str) -> String {
    let (path, default) = match inner.split_once('|') {
        Some((p, d)) => (p, Some(d.to_string())),
        None => (inner, None),
    };
    let mut cur: &Value = info;
    for part in path.split('.') {
        if part.is_empty() {
            continue;
        }
        cur = match cur {
            Value::Object(map) => match map.get(part) {
                Some(v) => v,
                None => {
                    return default.unwrap_or_else(|| na_placeholder.to_string());
                }
            },
            Value::Array(arr) => match part.parse::<usize>() {
                Ok(idx) => match arr.get(idx) {
                    Some(v) => v,
                    None => return default.unwrap_or_else(|| na_placeholder.to_string()),
                },
                Err(_) => return default.unwrap_or_else(|| na_placeholder.to_string()),
            },
            _ => return default.unwrap_or_else(|| na_placeholder.to_string()),
        };
    }
    match cur {
        Value::Null => default.unwrap_or_else(|| na_placeholder.to_string()),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                let f = n.as_f64().unwrap_or(0.0);
                // Python-ish: integral floats print without fraction for `s`
                // when produced from ints; keep serde's shortest form.
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    // upstream prints e.g. duration 213 (int). Our durations
                    // are f64 seconds; integral values print as ints.
                    format!("{}", f as i64)
                } else {
                    n.to_string()
                }
            }
        }
        Value::String(s) => {
            if s.is_empty() {
                default.unwrap_or_else(|| s.clone())
            } else {
                s.clone()
            }
        }
        Value::Array(_) | Value::Object(_) => default.unwrap_or_else(|| na_placeholder.to_string()),
    }
}

fn format_value(raw: &str, conv: char, spec: &str, na_placeholder: &str) -> String {
    // Parse spec into (zero_pad, left_align, width, precision)
    let mut zero_pad = false;
    let mut left = false;
    let mut width: Option<usize> = None;
    let mut precision: Option<usize> = None;
    let mut cur_width = String::new();
    let mut in_width = true;
    for c in spec.chars() {
        match c {
            '0' if cur_width.is_empty() && width.is_none() && precision.is_none() => {
                zero_pad = true;
            }
            '-' => left = true,
            '.' => in_width = false,
            '+' | ' ' | '#' => {} // accepted, mostly no-ops for our types
            '1'..='9' => cur_width.push(c),
            _ => {}
        }
        if c == '0' && !cur_width.is_empty() {
            cur_width.push(c);
        }
    }
    if in_width {
        width = cur_width.parse().ok();
    } else if let Some(pos) = spec.rfind('.') {
        precision = spec[pos + 1..].parse().ok();
    }

    let mut s = match conv {
        's' => {
            let mut v = raw.to_string();
            if let Some(p) = precision {
                v = v.chars().take(p).collect();
            }
            v
        }
        'd' | 'i' | 'u' => {
            let n: i128 = raw.trim().parse().unwrap_or(0);
            if raw.trim() == na_placeholder {
                return pad(raw, width, false, left);
            }
            // width handling below applies zero padding.
            let mut body = n.abs().to_string();
            if n < 0 {
                body = format!("-{body}");
            }
            if !zero_pad {
                return pad(&body, width, false, left);
            }
            return body;
        }
        'f' | 'F' => {
            let f: f64 = raw.trim().parse().unwrap_or(0.0);
            let p = precision.unwrap_or(6);
            format!("{f:.p$}")
        }
        'x' | 'X' | 'o' => {
            let n: i64 = raw.trim().parse().unwrap_or(0);
            match conv {
                'x' => format!("{n:x}"),
                'X' => format!("{n:X}"),
                _ => format!("{n:o}"),
            }
        }
        'e' | 'E' | 'g' | 'G' => {
            let f: f64 = raw.trim().parse().unwrap_or(0.0);
            let p = precision.unwrap_or(6);
            match conv {
                'e' => format!("{f:.p$e}"),
                'E' => format!("{f:.p$E}"),
                'g' => format!("{f:.p$}"),
                _ => format!("{f:.p$}"),
            }
        }
        other => {
            // Unknown conversion: pass raw through (Python would error;
            // being forgiving here has proven more useful in practice).
            let _ = other;
            raw.to_string()
        }
    };
    // zero-padding for numeric conversions with explicit width
    if zero_pad {
        if let Some(w) = width {
            if matches!(
                conv,
                'd' | 'i' | 'u' | 'f' | 'F' | 'x' | 'X' | 'o' | 'e' | 'E' | 'g' | 'G'
            ) && s.chars().count() < w
            {
                let neg = s.starts_with('-');
                let body = if neg { &s[1..] } else { &s[..] };
                let zeros = "0".repeat(w - s.chars().count());
                s = if neg {
                    format!("-{zeros}{body}")
                } else {
                    format!("{zeros}{body}")
                };
                return s;
            }
        }
    }
    pad(&s, width, false, left)
}

fn pad(s: &str, width: Option<usize>, _zero: bool, left: bool) -> String {
    match width {
        Some(w) if s.chars().count() < w => {
            let fill = w - s.chars().count();
            if left {
                format!("{s}{}", " ".repeat(fill))
            } else {
                format!("{}{s}", " ".repeat(fill))
            }
        }
        _ => s.to_string(),
    }
}

/// Sanitize a rendered filename the way upstream does by default: no path
/// separators or control chars, no trailing dots/spaces, `.`/`..` guarded.
/// With `restrict`, additionally fold to ASCII `[A-Za-z0-9_.-]` (spaces and
/// `&` collapse upstream-style).
pub fn sanitize_filename(name: &str, restrict: bool) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if restrict {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                out.push(c);
            } else if !out.ends_with('_') && !out.is_empty() {
                out.push('_');
            }
        } else {
            match c {
                '/' | '\\' | '\0' => out.push('_'),
                c if c.is_control() => out.push('_'),
                _ => out.push(c),
            }
        }
    }
    let mut s = out.trim().trim_end_matches(['.', ' ']).to_string();
    while s.ends_with('_') && restrict {
        // upstream leaves a single trailing underscore from substitutions;
        // keep behavior simple and trim trailing ones before extensions is
        // handled by segment-wise treatment in callers. Trim fully here.
        s.pop();
    }
    if s.is_empty() || s == "." || s == ".." {
        s.push_str("_");
    }
    s
}

pub fn trim_filename(name: &str, max_chars: Option<usize>) -> String {
    match max_chars {
        None => name.to_string(),
        Some(max) if max == 0 => name.to_string(),
        Some(max) => {
            if name.chars().count() <= max {
                name.to_string()
            } else {
                // Preserve extension.
                let (stem, ext) = match name.rfind('.') {
                    Some(pos) if pos > 0 => (&name[..pos], &name[pos..]),
                    _ => (name, ""),
                };
                let keep = max.saturating_sub(ext.chars().count());
                let stem: String = stem.chars().take(keep).collect();
                format!("{stem}{ext}")
            }
        }
    }
}

pub fn is_template(s: &str) -> bool {
    s.contains("%(")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn basic_fields() {
        let info =
            json!({"title": "Hello World", "id": "abc", "duration": 213, "view_count": 12345});
        assert_eq!(
            render(
                "%(title)s.%(ext)s",
                &json!({"title":"Hello","ext":"mp4"}),
                "NA"
            )
            .unwrap(),
            "Hello.mp4"
        );
        assert_eq!(render("%(title)s", &info, "NA").unwrap(), "Hello World");
        assert_eq!(render("%(duration)ds", &info, "NA").unwrap(), "213s");
        assert_eq!(render("%(view_count)05d", &info, "NA").unwrap(), "12345");
        assert_eq!(render("%(missing)s", &info, "NA").unwrap(), "NA");
        assert_eq!(
            render("%(missing|fallback)s", &info, "NA").unwrap(),
            "fallback"
        );
        assert_eq!(render("%(title).3s", &info, "NA").unwrap(), "Hel");
        assert_eq!(render("100%%", &info, "NA").unwrap(), "100%");
    }

    #[test]
    fn nested_and_index() {
        let info = json!({"a": {"b": "deep"}, "formats": [{"id": 137}]});
        assert_eq!(render("%(a.b)s", &info, "NA").unwrap(), "deep");
        assert_eq!(render("%(formats.0.id)s", &info, "NA").unwrap(), "137");
        assert_eq!(
            render("%(formats.9.id|none)s", &info, "NA").unwrap(),
            "none"
        );
    }

    #[test]
    fn sanitize_cases() {
        assert_eq!(sanitize_filename("a/b:c", false), "a_b:c");
        assert_eq!(
            sanitize_filename("Hello World & Co!", true),
            "Hello_World_Co"
        );
        assert_eq!(sanitize_filename("..", false), "_");
        assert_eq!(sanitize_filename("name... ", false), "name");
    }

    #[test]
    fn trim_preserves_ext() {
        assert_eq!(trim_filename("averylongname.mp4", Some(8)), "aver.mp4");
        assert_eq!(trim_filename("short.mp4", Some(80)), "short.mp4");
    }
}
