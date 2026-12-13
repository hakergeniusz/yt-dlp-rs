//! JavaScript runtime abstraction for solving YouTube player challenges.
//!
//! Backends: embedded QuickJS (`quickjs` feature, default), an external
//! `deno`/`node`/`bun`/`qjs` binary, or none. The extractor only needs
//! "evaluate this snippet and give me the string result", which keeps the
//! seam small - an EJS-style whole-player provider can slot in behind the
//! same trait later (see PORTING.md).

#[cfg(feature = "quickjs")]
use anyhow::anyhow;
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::process::{Command, Stdio};

pub trait JsRuntime: Send + Sync {
    fn eval(&self, code: &str) -> Result<String>;
    fn name(&self) -> &'static str;
}

/// Evaluate `code` expected to leave its result as the completion value's
/// string coercion (the classic call-snippet shape used by signature.rs).
pub fn call_string_fn(rt: &dyn JsRuntime, code: &str, func: &str, arg: &str) -> Result<String> {
    let script = format!(
        "{code}\n{func}({})",
        serde_json::to_string(arg).unwrap_or_else(|_| "\"\"".into())
    );
    rt.eval(&script)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct QuickJsRuntime {
    pub memory_limit: usize,
}

impl QuickJsRuntime {
    pub fn new() -> Self {
        Self {
            memory_limit: 64 * 1024 * 1024,
        }
    }
}

#[cfg(feature = "quickjs")]
impl JsRuntime for QuickJsRuntime {
    fn eval(&self, code: &str) -> Result<String> {
        use rquickjs::{CatchResultExt, Coerced, Context, Runtime};
        let rt = Runtime::new().map_err(|e| anyhow!("quickjs init: {e}"))?;
        if self.memory_limit > 0 {
            rt.set_memory_limit(self.memory_limit);
        }
        let ctx = Context::full(&rt).map_err(|e| anyhow!("quickjs context: {e}"))?;
        ctx.with(
            |ctx| match ctx.eval::<Coerced<String>, _>(code).catch(&ctx) {
                Ok(v) => Ok(v.0),
                Err(c) => Err(anyhow!("{c}")),
            },
        )
    }
    fn name(&self) -> &'static str {
        "quickjs (embedded)"
    }
}

#[cfg(not(feature = "quickjs"))]
impl JsRuntime for QuickJsRuntime {
    fn eval(&self, _code: &str) -> Result<String> {
        bail!("embedded QuickJS is not compiled in (rebuild with the `quickjs` feature)")
    }
    fn name(&self) -> &'static str {
        "quickjs (unavailable)"
    }
}

#[derive(Debug, Clone)]
pub enum ExternalKind {
    Deno,
    Node,
    Bun,
    Qjs,
}

impl ExternalKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "deno" => Some(Self::Deno),
            "node" | "nodejs" => Some(Self::Node),
            "bun" => Some(Self::Bun),
            "quickjs" | "qjs" => Some(Self::Qjs),
            _ => None,
        }
    }
    pub fn binary(&self) -> &'static str {
        match self {
            Self::Deno => "deno",
            Self::Node => "node",
            Self::Bun => "bun",
            Self::Qjs => "qjs",
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            Self::Deno => "deno (external)",
            Self::Node => "node (external)",
            Self::Bun => "bun (external)",
            Self::Qjs => "qjs (external)",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExternalRuntime {
    pub kind: ExternalKind,
    pub path: Option<String>,
}

impl ExternalRuntime {
    pub fn args_for(&self, script: &std::path::Path) -> Vec<String> {
        match self.kind {
            ExternalKind::Deno => vec![
                "run".into(),
                "--quiet".into(),
                "--allow-read".into(),
                script.to_string_lossy().into_owned(),
            ],
            _ => vec![script.to_string_lossy().into_owned()],
        }
    }
}

impl JsRuntime for ExternalRuntime {
    fn eval(&self, code: &str) -> Result<String> {
        // Wrap so the result is printed for every runtime uniformly.
        let wrapped = format!("{code}\nconsole.log(String(__result__));");
        // Our call_string_fn shape ends with an expression statement; to
        // capture it we re-evaluate: external drivers use a temp script
        // that evaluates the snippet via indirect eval-like Function.
        let script_text = format!(
            "const __code = {code_json};\nconst __result__ = (0, eval)(__code);\nconsole.log(String(__result__));",
            code_json = serde_json::to_string(code).unwrap()
        );
        let _ = wrapped;
        let mut tmp = std::env::temp_dir();
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tmp.push(format!("yt-dlp-rs-js-{}-{}.js", std::process::id(), seq));
        {
            let mut f = std::fs::File::create(&tmp)
                .with_context(|| format!("creating JS temp script {}", tmp.display()))?;
            f.write_all(script_text.as_bytes())?;
        }
        let binary = self
            .path
            .clone()
            .unwrap_or_else(|| self.kind.binary().to_string());
        let out = Command::new(&binary)
            .args(self.args_for(&tmp))
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("running JS runtime {binary}"))?;
        let _ = std::fs::remove_file(&tmp);
        if !out.status.success() {
            bail!(
                "JS runtime {} failed: {}",
                binary,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    }
    fn name(&self) -> &'static str {
        match self.kind {
            ExternalKind::Deno => "deno (external)",
            ExternalKind::Node => "node (external)",
            ExternalKind::Bun => "bun (external)",
            ExternalKind::Qjs => "qjs (external)",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoJsRuntime;
impl JsRuntime for NoJsRuntime {
    fn eval(&self, _code: &str) -> Result<String> {
        bail!("no JavaScript runtime available (install deno/node/bun or build with the `quickjs` feature)")
    }
    fn name(&self) -> &'static str {
        "none"
    }
}

/// Pick a runtime: explicit `--js-runtime` spec (`deno|node|bun|quickjs[:path]`),
/// else embedded QuickJS when compiled in, else auto-detect an external one.
pub fn pick_runtime(spec: Option<&str>) -> Box<dyn JsRuntime> {
    if let Some(spec) = spec {
        let (kind_str, path) = match spec.split_once(':') {
            Some((k, p)) if !p.is_empty() && (p.starts_with('/') || p.starts_with('.')) => {
                (k, Some(p.to_string()))
            }
            _ => (spec, None),
        };
        match ExternalKind::parse(kind_str) {
            Some(ExternalKind::Qjs) if path.is_none() && cfg!(feature = "quickjs") => {
                return Box::new(QuickJsRuntime::new());
            }
            Some(kind) => {
                return Box::new(ExternalRuntime { kind, path });
            }
            None => {
                // Unknown spec falls through to defaults with a warning
                // handled by caller; here just prefer QuickJS.
            }
        }
    }
    #[cfg(feature = "quickjs")]
    {
        return Box::new(QuickJsRuntime::new());
    }
    #[allow(unreachable_code)]
    for kind in [
        ExternalKind::Deno,
        ExternalKind::Node,
        ExternalKind::Bun,
        ExternalKind::Qjs,
    ] {
        if which(kind.binary()).is_some() {
            return Box::new(ExternalRuntime { kind, path: None });
        }
    }
    #[allow(unreachable_code)]
    Box::new(NoJsRuntime)
}

pub fn which(binary: &str) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(binary);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evals_snippets() {
        let rt = pick_runtime(None);
        if rt.name() == "none" {
            return; // no JS available in this env - not a failure of logic
        }
        let out = rt.eval("1 + 2").unwrap();
        assert_eq!(out, "3");
        let out = call_string_fn(
            rt.as_ref(),
            "function f(a){return a.split('').reverse().join('')}",
            "f",
            "abc",
        )
        .unwrap();
        assert_eq!(out, "cba");
    }
}
