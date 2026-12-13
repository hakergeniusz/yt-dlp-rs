//! `base.js` challenge solving (classic extraction): locate the signature
//! and `n`-parameter transform functions in the player JavaScript, carve
//! them out with their helper objects/globals, and run them in a real JS
//! engine (see `crate::js_runtime`).
//!
//! YouTube keeps obfuscating these transforms (global-var splits,
//! IIFE-scoped helpers), so extraction can fail on new players. When it
//! does, the caller drops `signatureCipher` formats and relies on the
//! direct-URL InnerTube clients, which is why those clients are preferred.
//! A whole-player (EJS-style) provider behind the same `JsRuntime` trait
//! is the documented forward path - see PORTING.md.

use crate::js_runtime::{call_string_fn, JsRuntime};
use anyhow::{anyhow, bail, Result};
use regex::Regex;
use std::collections::{BTreeSet, HashMap};

const SIG_CALL: &str = "__ytdlprs_sig";
const NSIG_CALL: &str = "__ytdlprs_nsig";

#[derive(Debug, Clone, Default)]
pub struct PlayerSolver {
    sig_code: Option<String>,
    nsig_code: Option<String>,
    pub signature_timestamp: Option<u64>,
    cache: HashMap<String, String>,
}

impl PlayerSolver {
    pub fn from_base_js(js: &str) -> Self {
        Self {
            sig_code: build_sig_code(js),
            nsig_code: build_nsig_code(js),
            signature_timestamp: signature_timestamp(js),
            cache: HashMap::new(),
        }
    }
    pub fn has_sig(&self) -> bool {
        self.sig_code.is_some()
    }
    pub fn has_nsig(&self) -> bool {
        self.nsig_code.is_some()
    }

    pub fn decrypt_signature(&mut self, rt: &dyn JsRuntime, s: &str) -> Result<String> {
        if let Some(v) = self.cache.get(s) {
            return Ok(v.clone());
        }
        let code = self
            .sig_code
            .as_ref()
            .ok_or_else(|| anyhow!("no signature function extracted from player JS"))?;
        let out = call_string_fn(rt, code, SIG_CALL, s)?;
        self.cache.insert(s.to_string(), out.clone());
        Ok(out)
    }

    pub fn decrypt_n(&mut self, rt: &dyn JsRuntime, n: &str) -> Result<String> {
        if let Some(v) = self.cache.get(n) {
            return Ok(v.clone());
        }
        let code = self
            .nsig_code
            .as_ref()
            .ok_or_else(|| anyhow!("no n-parameter function extracted from player JS"))?;
        let out = call_string_fn(rt, code, NSIG_CALL, n)?;
        if out.is_empty() || out == n {
            bail!("n transform returned input unchanged (player extraction likely stale)");
        }
        self.cache.insert(n.to_string(), out.clone());
        Ok(out)
    }
}

pub fn signature_timestamp(js: &str) -> Option<u64> {
    let re = Regex::new(r"(?:signatureTimestamp|sts)\s*:\s*(\d{5,})").ok()?;
    re.captures(js)?.get(1)?.as_str().parse().ok()
}

/// Parse `signatureCipher` into `(s, sp, url)`.
pub fn parse_signature_cipher(cipher: &str) -> Option<(String, String, String)> {
    let mut s = None;
    let mut sp = "signature".to_string();
    let mut url = None;
    for (k, v) in url::form_urlencoded::parse(cipher.as_bytes()) {
        match k.as_ref() {
            "s" => s = Some(v.into_owned()),
            "sp" => sp = v.into_owned(),
            "url" => url = Some(v.into_owned()),
            _ => {}
        }
    }
    Some((s?, sp, url?))
}

#[derive(Debug, Clone)]
pub struct ExtractedFn {
    pub expr: String,
    pub args: Vec<String>,
    pub body: String,
}

pub fn extract_sig_function_name(js: &str) -> Option<String> {
    const PATTERNS: &[&str] = &[
        r#"\b[a-zA-Z0-9$]+&&\([a-zA-Z0-9$]+=(?P<sig>[a-zA-Z0-9$]{2,})\(decodeURIComponent\("#,
        r#"\b(?P<sig>[a-zA-Z0-9$]{2,})\s*=\s*function\(\s*[a-zA-Z0-9$]+\s*\)\s*\{\s*[a-zA-Z0-9$]+\s*=\s*[a-zA-Z0-9$]+\.split\(\s*""\s*\)"#,
        r#"\bm=(?P<sig>[a-zA-Z0-9$]{2,})\(decodeURIComponent\(h\.s\)\)"#,
        r#"\bc&&\(c=(?P<sig>[a-zA-Z0-9$]{2,})\(decodeURIComponent\(c\)\)\)"#,
        r#"(?:\b|[^a-zA-Z0-9$])(?P<sig>[a-zA-Z0-9$]{2,})\s*=\s*function\(\s*a\s*\)\s*\{\s*a\s*=\s*a\.split\(\s*""\s*\)"#,
        r#"\.set\([^,]+,\s*encodeURIComponent\((?P<sig>[a-zA-Z0-9$]{2,})\("#,
        // split via a global string var: `x=NAME.split(GV)` style bodies
        r#"\b(?P<sig>[a-zA-Z0-9$]{2,})\s*=\s*function\(\s*[a-zA-Z0-9$]+\s*\)\s*\{\s*[a-zA-Z0-9$]+\s*=\s*[a-zA-Z0-9$]+\.split\([a-zA-Z0-9$]+\)"#,
    ];
    for p in PATTERNS {
        if let Ok(re) = Regex::new(p) {
            if let Some(c) = re.captures(js) {
                if let Some(m) = c.name("sig") {
                    return Some(m.as_str().to_string());
                }
            }
        }
    }
    None
}

pub fn extract_n_function_name(js: &str) -> Option<String> {
    let direct = Regex::new(
        r#"\.get\(\s*"n"\s*\)\s*\)\s*&&\s*\([a-zA-Z0-9$]+\s*=\s*(?P<nfunc>[a-zA-Z0-9$]+)(?:\[(?P<idx>\d+)\])?\("#,
    )
    .ok()?;
    if let Some(c) = direct.captures(js) {
        let name = c.name("nfunc")?.as_str().to_string();
        return match c.name("idx") {
            Some(idx) => {
                let i: usize = idx.as_str().parse().ok()?;
                resolve_func_array(js, &name, i)
            }
            None => Some(name),
        };
    }
    let alt = Regex::new(
        r#"(?P<nfunc>[a-zA-Z0-9$]{2,})\s*=\s*function\(\s*[a-zA-Z0-9$]+\s*\)\s*\{\s*var\s+[a-zA-Z0-9$]+\s*=\s*[a-zA-Z0-9$]+\.split\("#,
    )
    .ok()?;
    alt.captures(js)?
        .name("nfunc")
        .map(|m| m.as_str().to_string())
}

fn resolve_func_array(js: &str, name: &str, idx: usize) -> Option<String> {
    let needle = format!("var {name}=[");
    let start = js.find(&needle)? + needle.len() - 1;
    let end = scan_balanced(js, start, b'[', b']')?;
    let inner = &js[start + 1..end];
    inner
        .split(',')
        .map(str::trim)
        .nth(idx)
        .map(|s| s.to_string())
}

fn build_sig_code(js: &str) -> Option<String> {
    let name = extract_sig_function_name(js)?;
    let func = extract_func_expr(js, &name)?;
    let mut code = String::new();
    append_referenced_objects(js, &func.body, &mut code);
    // sig bodies using a split-arg global var need that var too
    append_referenced_globals(js, &func.body, &mut code);
    code.push_str(&format!("var {SIG_CALL}={};\n", func.expr));
    Some(code)
}

fn build_nsig_code(js: &str) -> Option<String> {
    let name = extract_n_function_name(js)?;
    let func = extract_func_expr(js, &name)?;
    let mut code = String::new();
    append_referenced_globals(js, &func.body, &mut code);
    append_referenced_objects(js, &func.body, &mut code);
    code.push_str(&format!("var {NSIG_CALL}={};\n", func.expr));
    Some(code)
}

fn append_referenced_objects(js: &str, body: &str, out: &mut String) {
    for obj in referenced_call_objects(body) {
        if let Some(def) = extract_object(js, &obj) {
            out.push_str(&def);
            out.push_str(";\n");
        }
    }
}

fn append_referenced_globals(js: &str, body: &str, out: &mut String) {
    for ident in referenced_bare_idents(body) {
        if let Some(def) = extract_simple_var(js, &ident) {
            out.push_str(&def);
            out.push_str(";\n");
        }
    }
}

pub fn extract_func_expr(js: &str, name: &str) -> Option<ExtractedFn> {
    let escaped = regex::escape(name);
    let head = Regex::new(&format!(
        r"(?:function\s+{n}|(?:var\s+)?{n}\s*=\s*function|{n}\s*:\s*function)\s*\(",
        n = escaped
    ))
    .ok()?;
    let m = head.find(js)?;
    let paren_open = js[m.start()..m.end()].rfind('(').map(|i| m.start() + i)?;
    let paren_close = scan_balanced(js, paren_open, b'(', b')')?;
    let args: Vec<String> = js[paren_open + 1..paren_close]
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let brace_open = js[paren_close..].find('{').map(|i| paren_close + i)?;
    let brace_close = scan_balanced(js, brace_open, b'{', b'}')?;
    let body = js[brace_open + 1..brace_close].to_string();
    let arglist = args.join(",");
    Some(ExtractedFn {
        expr: format!("function({arglist}){{{body}}}"),
        args,
        body,
    })
}

pub fn extract_object(js: &str, name: &str) -> Option<String> {
    let escaped = regex::escape(name);
    let head = Regex::new(&format!(r"(?:var\s+)?{n}\s*=\s*\{{", n = escaped)).ok()?;
    let m = head.find(js)?;
    let brace_open = js[m.start()..m.end()].rfind('{').map(|i| m.start() + i)?;
    let brace_close = scan_balanced(js, brace_open, b'{', b'}')?;
    Some(format!("var {name}={}", &js[brace_open..=brace_close]))
}

fn extract_simple_var(js: &str, name: &str) -> Option<String> {
    let escaped = regex::escape(name);
    let head = Regex::new(&format!(r"var\s+{n}\s*=", n = escaped)).ok()?;
    let m = head.find(js)?;
    let eq = js[m.start()..m.end()].rfind('=').map(|i| m.start() + i)?;
    let rest = &js[eq + 1..];
    let trimmed_start = rest.len() - rest.trim_start().len();
    let value_start = eq + 1 + trimmed_start;
    let first = *js.as_bytes().get(value_start)?;
    let value_end = match first {
        b'[' => scan_balanced(js, value_start, b'[', b']')?,
        b'{' => scan_balanced(js, value_start, b'{', b'}')?,
        b'"' | b'\'' => scan_string(js, value_start)?,
        _ => value_start + js[value_start..].find(';')?,
    };
    let end = if matches!(first, b'[' | b'{' | b'"' | b'\'') {
        value_end + 1
    } else {
        value_end
    };
    Some(format!("var {name}={}", &js[value_start..end]))
}

fn referenced_call_objects(body: &str) -> BTreeSet<String> {
    let re = Regex::new(r"([a-zA-Z_$][\w$]*)\.[a-zA-Z_$][\w$]*\(").unwrap();
    re.captures_iter(body)
        .filter_map(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .filter(|s| !is_builtin(s))
        .collect()
}

fn referenced_bare_idents(body: &str) -> BTreeSet<String> {
    let re = Regex::new(r"[a-zA-Z_$][\w$]*").unwrap();
    re.find_iter(body)
        .map(|m| m.as_str().to_string())
        .filter(|s| !is_builtin(s) && s.len() >= 2)
        .collect()
}

fn is_builtin(s: &str) -> bool {
    matches!(
        s,
        "String" | "Math" | "Array" | "Object" | "Number" | "RegExp" | "JSON" | "Date"
            | "parseInt" | "parseFloat" | "decodeURIComponent" | "encodeURIComponent"
            | "isNaN" | "var" | "function" | "return" | "if" | "else" | "for" | "while"
            | "switch" | "case" | "break" | "continue" | "typeof" | "new" | "this"
            | "null" | "true" | "false" | "undefined" | "try" | "catch" | "throw"
            // values not globals we should hoist
            | "length" | "split" | "join" | "reverse" | "splice" | "charCodeAt"
    )
}

/// Scan from an opening delimiter to its match, skipping strings/regexes.
pub fn scan_balanced(s: &str, open_idx: usize, open: u8, close: u8) -> Option<usize> {
    let b = s.as_bytes();
    if b.get(open_idx) != Some(&open) {
        return None;
    }
    let mut depth = 0i32;
    let mut i = open_idx;
    let mut prev_significant = 0u8;
    while i < b.len() {
        let c = b[i];
        match c {
            b'"' | b'\'' | b'`' => {
                i = scan_string(s, i)?;
                prev_significant = c;
            }
            b'/' if regex_can_start(prev_significant) => {
                i = scan_regex(s, i)?;
                prev_significant = b'/';
            }
            _ => {
                if c == open {
                    depth += 1;
                } else if c == close {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                if !c.is_ascii_whitespace() {
                    prev_significant = c;
                }
            }
        }
        i += 1;
    }
    None
}

fn regex_can_start(prev: u8) -> bool {
    matches!(
        prev,
        0 | b'('
            | b','
            | b'='
            | b':'
            | b'['
            | b'!'
            | b'&'
            | b'|'
            | b'?'
            | b'{'
            | b'}'
            | b';'
            | b'+'
            | b'-'
            | b'*'
            | b'<'
            | b'>'
            | b'~'
            | b'^'
            | b'%'
            | b'\n'
    )
}

fn scan_string(s: &str, quote_idx: usize) -> Option<usize> {
    let b = s.as_bytes();
    let quote = b[quote_idx];
    let mut i = quote_idx + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == quote => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn scan_regex(s: &str, slash_idx: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = slash_idx + 1;
    let mut in_class = false;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'[' => {
                in_class = true;
                i += 1;
            }
            b']' => {
                in_class = false;
                i += 1;
            }
            b'/' if !in_class => return Some(i),
            b'\n' => return None,
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
pub(crate) const TEST_FIXTURE: &str = r#"
    var Xq={
        wZ:function(a){a.reverse()},
        J9:function(a,b){var c=a[0];a[0]=a[b%a.length];a[b%a.length]=c},
        kP:function(a,b){a.splice(0,b)}
    };
    Mca=function(a){a=a.split("");Xq.wZ(a,52);Xq.J9(a,3);Xq.kP(a,1);Xq.J9(a,21);return a.join("")};
    var Gn=["0","1","2","3","4","5"];
    Dz=function(a){var b=a.split("");b.reverse();return Gn[1]+b.join("")+Gn[0]};
    if(c&&(c=Mca(decodeURIComponent(c)))){};
    somevar.get("n"))&&(b=Dz(b));
    var x={signatureTimestamp:19834,foo:1};
"#;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finds_names() {
        assert_eq!(
            extract_sig_function_name(TEST_FIXTURE).as_deref(),
            Some("Mca")
        );
        assert_eq!(extract_n_function_name(TEST_FIXTURE).as_deref(), Some("Dz"));
        assert_eq!(signature_timestamp(TEST_FIXTURE), Some(19834));
    }

    #[test]
    fn solves_sig_and_n() {
        let mut solver = PlayerSolver::from_base_js(TEST_FIXTURE);
        assert!(solver.has_sig() && solver.has_nsig());
        let rt = crate::js_runtime::pick_runtime(None);
        if rt.name() == "none" {
            return; // no JS runtime available in this build - not a logic failure
        }
        let out = solver.decrypt_signature(rt.as_ref(), "abcdefghij").unwrap();
        let mut a: Vec<char> = "abcdefghij".chars().collect();
        a.reverse();
        let n = a.len();
        a.swap(0, 3 % n);
        a.drain(0..1);
        let n2 = a.len();
        a.swap(0, 21 % n2);
        let expected: String = a.into_iter().collect();
        assert_eq!(out, expected);
        assert_eq!(solver.decrypt_n(rt.as_ref(), "wxyz").unwrap(), "1zyxw0");
    }

    #[test]
    fn cipher_parse() {
        let (s, sp, url) =
            parse_signature_cipher("s=SCRAMBLED&sp=sig&url=https%3A%2F%2Fhost%2Fp%3Fitag%3D18")
                .unwrap();
        assert_eq!(s, "SCRAMBLED");
        assert_eq!(sp, "sig");
        assert_eq!(url, "https://host/p?itag=18");
    }

    #[test]
    fn balanced_skips_strings() {
        let js = r#"X={a:"}}}",b:/[}]/g,c:1}"#;
        let open = js.find('{').unwrap();
        let close = scan_balanced(js, open, b'{', b'}').unwrap();
        assert_eq!(close, js.len() - 1);
    }
}
