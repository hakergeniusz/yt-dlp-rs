//! Download engine: resumable single-file HTTP, native HLS segment
//! downloading, and storyboard (`mhtml`) assembly. Progress is reported
//! through `indicatif` when enabled, otherwise via a live line to stderr.

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone)]
pub struct DownloadOpts {
    pub continue_download: bool,
    pub retries: usize,
    pub fragment_retries: usize,
    /// Number of parallel ranged requests used for large direct HTTP files.
    /// Server must advertise `Accept-Ranges: bytes`; otherwise we fall back
    /// to a single stream. 1 disables parallelism.
    pub concurrent_fragments: usize,
    pub rate_limit_bps: Option<u64>,
    pub no_progress: bool,
    pub quiet: bool,
    pub progress_template: Option<String>,
    pub progress_delta: f64,
    pub cookie_header: Option<String>,
    /// Cookie jar used to resolve cookies per request URL. When set, every
    /// request (including HLS variants, segments, init sections and keys)
    /// gets only the cookies scoped to its own URL instead of reusing the
    /// manifest's cookie header for destinations it does not cover.
    pub cookie_jar: Option<std::sync::Arc<crate::net::CookieJar>>,
    pub headers: BTreeMap<String, String>,
}

impl Default for DownloadOpts {
    fn default() -> Self {
        Self {
            continue_download: true,
            retries: 3,
            fragment_retries: 3,
            concurrent_fragments: 8,
            rate_limit_bps: None,
            no_progress: false,
            quiet: false,
            progress_template: None,
            progress_delta: 0.4,
            cookie_header: None,
            cookie_jar: None,
            headers: BTreeMap::new(),
        }
    }
}

/// Cookies to attach to a request for `url`. With a cookie jar, scope is
/// re-checked for every destination (including playlist-selected URLs).
fn cookie_for(opts: &DownloadOpts, url: &str) -> Option<String> {
    if let Some(jar) = &opts.cookie_jar {
        return url::Url::parse(url).ok().and_then(|u| jar.header_for(&u));
    }
    opts.cookie_header.clone()
}

fn part_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Renders upstream-style `--progress-template` lines on stdout so callers
/// that parse `[dl] pct|speed|eta` (e.g. RustTube) get the same progress
/// stream as yt-dlp. Shared across parallel range tasks by `Arc`.
#[derive(Debug, Clone, Copy)]
struct ProgressState {
    last: Option<Instant>,
    first_pos: u64,
    start: Instant,
    last_pos: u64,
}

#[derive(Debug, Clone)]
struct ProgressLine {
    template: String,
    delta: Duration,
    state: std::sync::Arc<std::sync::Mutex<ProgressState>>,
}

impl ProgressLine {
    fn emit(&self, pos: u64, total: Option<u64>, final_line: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let first = state.first_pos.min(pos);
        if state.last_pos >= pos && !(final_line && total.is_some_and(|t| state.last_pos < t)) {
            return;
        }
        if let Some(last) = state.last {
            if now.duration_since(last) < self.delta && total.is_none_or(|t| pos < t) && !final_line
            {
                return;
            }
        }
        let start = state.start;
        *state = ProgressState {
            last: Some(now),
            first_pos: first,
            start,
            last_pos: pos,
        };
        let elapsed = now.duration_since(start);
        let bytes = pos.saturating_sub(first);
        let speed = bytes as f64 / elapsed.as_secs_f64().max(0.001);
        let line = render_progress(&self.template, pos, total, speed, elapsed);
        println!("{line}");
    }
}

fn render_progress(
    tmpl: &str,
    pos: u64,
    total: Option<u64>,
    speed: f64,
    elapsed: Duration,
) -> String {
    let pct = total.map_or(0.0, |t| (pos as f64 / t as f64) * 100.0);
    let remaining = total
        .filter(|t| *t > pos && speed > 0.0)
        .map(|t| Duration::from_secs_f64((t - pos) as f64 / speed));
    let mut out = tmpl.to_string();
    for (key, val) in [
        ("progress._percent_str", format!("{pct:.1}%")),
        (
            "progress._speed_str",
            if speed > 0.0 {
                format!("{}/s", human_bytes(speed))
            } else {
                "unknown".into()
            },
        ),
        (
            "progress._eta_str",
            remaining
                .map(format_duration)
                .unwrap_or_else(|| "00:00".into()),
        ),
        ("progress._elapsed_str", format_duration(elapsed)),
        ("progress.downloaded_bytes", pos.to_string()),
        ("progress.total_bytes", total.unwrap_or(0).to_string()),
    ] {
        out = out.replace(&format!("%({key})s"), &val);
    }
    out
}

fn human_bytes(n: f64) -> String {
    let mut v = n;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if v < 1024.0 || unit == "GiB" {
            return format!("{v:.2}{unit}");
        }
        v /= 1024.0;
    }
    String::new()
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// Progress handle that drives indicatif or an upstream-compatible stdout
/// template depending on the options. All call sites use the same methods.
#[derive(Clone)]
pub struct Progress {
    bar: Option<ProgressBar>,
    line: Option<ProgressLine>,
    total: Option<u64>,
    pos: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Progress {
    pub fn set_position(&self, pos: u64) {
        self.pos.store(pos, std::sync::atomic::Ordering::Relaxed);
        if let Some(bar) = &self.bar {
            bar.set_position(pos);
        }
        if let Some(line) = &self.line {
            line.emit(pos, self.total, false);
        }
    }
    pub fn inc(&self, n: u64) {
        let pos = self.pos.fetch_add(n, std::sync::atomic::Ordering::Relaxed) + n;
        if let Some(bar) = &self.bar {
            bar.inc(n);
        }
        if let Some(line) = &self.line {
            line.emit(pos, self.total, false);
        }
    }
    pub fn finish_and_clear(&self) {
        if let Some(bar) = &self.bar {
            bar.finish_and_clear();
        }
        if let Some(line) = &self.line {
            if let Some(t) = self.total {
                line.emit(t, self.total, true);
            }
        }
    }
}

pub fn make_progress(total: Option<u64>, label: &str, opts: &DownloadOpts) -> Progress {
    if let Some(raw) = &opts.progress_template {
        // Upstream syntax is "KEY:TEMPLATE" (e.g. "download:[dl] ...").
        let template = raw
            .split_once(':')
            .map(|(_, t)| t)
            .unwrap_or(raw)
            .to_string();
        let now = Instant::now();
        let line = ProgressLine {
            template,
            delta: Duration::from_secs_f64(opts.progress_delta.max(0.0)),
            state: std::sync::Arc::new(std::sync::Mutex::new(ProgressState {
                last: None,
                first_pos: u64::MAX,
                start: now,
                last_pos: 0,
            })),
        };
        return Progress {
            bar: None,
            line: Some(line),
            total,
            pos: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
    }
    let pb = match total {
        Some(t) if t > 0 => ProgressBar::new(t),
        _ => ProgressBar::new_spinner(),
    };
    if opts.no_progress || opts.quiet {
        pb.set_draw_target(indicatif::ProgressDrawTarget::hidden());
    } else {
        pb.set_style(
            ProgressStyle::default_bar()
                .template("{msg} {spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} ({eta})")
                .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
    }
    pb.set_message(label.to_string());
    pb.enable_steady_tick(Duration::from_millis(200));
    Progress {
        bar: Some(pb),
        line: None,
        total,
        pos: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    }
}

/// Per-second window rate limiter shared by the single-stream and
/// ranged download loops, so bounded-range downloads honor -r too
/// (Bilibili rejects plain GETs; chunked ranges must not bypass the
/// limiter).
struct RateLimiter {
    limit_bps: u64,
    window_started: std::time::Instant,
    window_bytes: u64,
}

impl RateLimiter {
    fn new(limit_bps: Option<u64>) -> Self {
        Self {
            limit_bps: limit_bps.unwrap_or(0),
            window_started: std::time::Instant::now(),
            window_bytes: 0,
        }
    }

    async fn throttle(&mut self, n: usize) {
        if self.limit_bps == 0 {
            return;
        }
        self.window_bytes += n as u64;
        let elapsed = self.window_started.elapsed().as_secs_f64();
        if self.window_bytes > self.limit_bps && elapsed < 1.0 {
            tokio::time::sleep(Duration::from_secs_f64(1.0 - elapsed)).await;
            self.window_started = std::time::Instant::now();
            self.window_bytes = 0;
        } else if elapsed >= 1.0 {
            self.window_started = std::time::Instant::now();
            self.window_bytes = 0;
        }
    }
}

/// Download `url` to `dest` (atomically via `.part` + rename), resuming
/// from an existing `.part` when `continue_download` is set.
pub async fn download_http(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    opts: &DownloadOpts,
) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("creating directory {}", parent.display()))?;
        }
    }
    let part = part_path(dest);
    let mut attempt: usize = 0;
    loop {
        match download_http_once(client, url, dest, &part, opts).await {
            Ok(n) => return Ok(n),
            Err(e) => {
                attempt += 1;
                if attempt > opts.retries {
                    return Err(e);
                }
                if !opts.quiet {
                    eprintln!(
                        "WARNING: download failed, retrying ({attempt}/{}): {e}",
                        opts.retries
                    );
                }
                tokio::time::sleep(Duration::from_millis(500 * attempt as u64)).await;
            }
        }
    }
}

async fn download_http_once(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    part: &Path,
    opts: &DownloadOpts,
) -> Result<u64> {
    let mut resume_from: u64 = 0;
    if opts.continue_download {
        if let Ok(meta) = tokio::fs::metadata(part).await {
            resume_from = meta.len();
        }
    }
    // Large direct files are split into parallel ranged requests. Some
    // googlevideo hosts heavily throttle a single connection; yt-dlp's HLS
    // fragments get around this by downloading many small pieces at once,
    // and parallel HTTP ranges achieve the same effect here without
    // needing a manifest.
    //
    // When the parallel path is not taken (-N 1 single-stream mode, a
    // small file, or a rate-limited download), use sequential bounded
    // ranges anyway if the probe proved range support: some CDNs
    // reject plain GETs entirely (Bilibili upos returns HTTP 567;
    // upstream yt-dlp forces bounded 10MiB chunks there, #18203) as
    // well as open-ended ranges. The parallel path itself stays
    // unlimited-only; the chunked path honors -r in its range loop.
    if resume_from == 0 {
        if let Some(total) =
            probe_total(client, url, &opts.headers, cookie_for(opts, url).as_deref())
                .await
                .filter(|t| *t > 0)
        {
            if total > 4 * 1024 * 1024
                && opts.concurrent_fragments > 1
                && opts.rate_limit_bps.is_none()
            {
                return download_http_parallel(client, url, dest, part, opts, total).await;
            }
            return download_http_ranges(client, url, dest, part, opts, total, 10 * 1024 * 1024)
                .await;
        }
    }

    let mut req = client.get(url);
    for (k, v) in &opts.headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(c) = cookie_for(opts, url) {
        req = req.header("Cookie", c.as_str());
    }
    if resume_from > 0 {
        // Prefer a bounded end when the total is known: some CDNs reject
        // open-ended ranges (Bilibili upos; upstream yt-dlp #18203).
        let bounded_total =
            probe_total(client, url, &opts.headers, cookie_for(opts, url).as_deref())
                .await
                .filter(|t| *t > resume_from);
        match bounded_total {
            Some(total) => {
                req = req.header("Range", format!("bytes={resume_from}-{}", total - 1));
            }
            None => {
                req = req.header("Range", format!("bytes={resume_from}-"));
            }
        }
    }
    let resp = req.send().await.context("downloading")?;
    let status = resp.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && resume_from > 0 {
        // .part already complete (or server can't resume): treat as done
        // if it has content; rename below.
        tokio::fs::rename(part, dest)
            .await
            .with_context(|| format!("renaming {} -> {}", part.display(), dest.display()))?;
        return Ok(resume_from);
    }
    if !status.is_success() {
        bail!("HTTP Error {} downloading {}", status.as_u16(), url);
    }
    let (mut file, mut downloaded, total) =
        if status == reqwest::StatusCode::PARTIAL_CONTENT && resume_from > 0 {
            let f = tokio::fs::OpenOptions::new()
                .append(true)
                .open(part)
                .await
                .context("opening .part for append")?;
            let total = parse_content_range_total(resp.headers())
                .or_else(|| resp.content_length().map(|l| l + resume_from));
            (f, resume_from, total)
        } else {
            // server ignored Range (or fresh): restart from scratch
            let f = tokio::fs::File::create(part)
                .await
                .context("creating .part file")?;
            (f, 0u64, resp.content_length())
        };
    let pb = make_progress(total, &format!("[download] {}", dest.display()), opts);
    pb.set_position(downloaded);
    let mut stream = resp.bytes_stream();
    let mut limiter = RateLimiter::new(opts.rate_limit_bps);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading download stream")?;
        file.write_all(&chunk).await.context("writing download")?;
        downloaded += chunk.len() as u64;
        pb.set_position(downloaded);
        limiter.throttle(chunk.len()).await;
    }
    file.flush().await.context("flushing download")?;
    drop(file);
    pb.finish_and_clear();
    if let Some(t) = total {
        if downloaded < t {
            // Incomplete read without error (connection dropped): keep
            // .part for resume and signal retry.
            bail!("download incomplete: got {downloaded} of {t} bytes");
        }
    }
    tokio::fs::rename(part, dest)
        .await
        .with_context(|| format!("renaming {} -> {}", part.display(), dest.display()))?;
    Ok(downloaded)
}

fn parse_content_range_total(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let v = headers.get("content-range")?.to_str().ok()?;
    let total = v.rsplit('/').next()?;
    if total == "*" {
        None
    } else {
        total.parse().ok()
    }
}

/// Ask the server for the total size and range support with a tiny GET.
async fn probe_total(
    client: &reqwest::Client,
    url: &str,
    headers: &BTreeMap<String, String>,
    cookie: Option<&str>,
) -> Option<u64> {
    let mut req = client.get(url).header("Range", "bytes=0-0");
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(c) = cookie {
        req = req.header("Cookie", c);
    }
    let resp = req.send().await.ok()?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return None;
    }
    // Some CDNs (Bilibili upos) omit Accept-Ranges but still honor
    // Range strongly enough that a plain full GET is rejected (567).
    // A 206 response with Content-Range is itself proof of support.
    let has_content_range = resp.headers().contains_key("content-range");
    let accept = resp
        .headers()
        .get("accept-ranges")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !has_content_range && !accept.to_ascii_lowercase().contains("bytes") {
        return None;
    }
    parse_content_range_total(resp.headers())
}

/// Download one byte range to its own temp file, with retries.
async fn download_range_to_file(
    client: &reqwest::Client,
    url: &str,
    start: u64,
    end: u64,
    path: &Path,
    opts: &DownloadOpts,
    pb: &Progress,
) -> Result<u64> {
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let mut req = client
            .get(url)
            .header("Range", format!("bytes={start}-{end}"));
        for (k, v) in &opts.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(c) = cookie_for(opts, url) {
            req = req.header("Cookie", c.as_str());
        }
        let result = async {
            let resp = req.send().await.context("range request")?;
            if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                bail!("server ignored Range (status {})", resp.status().as_u16());
            }
            let mut file = tokio::fs::File::create(path).await?;
            let mut stream = resp.bytes_stream();
            let mut written = 0u64;
            let mut limiter = RateLimiter::new(opts.rate_limit_bps);
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.context("reading range stream")?;
                file.write_all(&chunk).await?;
                written += chunk.len() as u64;
                pb.inc(chunk.len() as u64);
                limiter.throttle(chunk.len()).await;
            }
            file.flush().await?;
            Ok::<u64, anyhow::Error>(written)
        }
        .await;
        match result {
            Ok(n) => return Ok(n),
            Err(e) => {
                if attempt > opts.fragment_retries {
                    return Err(e);
                }
                tokio::time::sleep(Duration::from_millis(250 * attempt as u64)).await;
            }
        }
    }
}

/// Split `total` bytes into `(index, start, end)` inclusive ranges of at
/// most `range_size` bytes; the last range may be shorter.
fn build_ranges(total: u64, range_size: u64) -> Vec<(usize, u64, u64)> {
    if total == 0 || range_size == 0 {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut start = 0u64;
    while start < total {
        let end = (start + range_size - 1).min(total - 1);
        ranges.push((ranges.len(), start, end));
        start = end + 1;
    }
    ranges
}

/// Download a large direct file via N ranged GETs, then assemble the
/// chunks into `.part` and atomically rename it to `dest`.
async fn download_http_parallel(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    part: &Path,
    opts: &DownloadOpts,
    total: u64,
) -> Result<u64> {
    let workers = opts.concurrent_fragments.clamp(1, 16);
    let chunk_size = total.div_ceil(workers as u64);
    download_http_ranges(client, url, dest, part, opts, total, chunk_size).await
}

/// Download `total` bytes as bounded-range GETs of at most `range_size`
/// bytes each (assembled into `.part`). Sequential counterpart of the
/// parallel path: -N 1 mode and small files still avoid plain GETs on
/// probe-verified servers that reject them.
async fn download_http_ranges(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    part: &Path,
    opts: &DownloadOpts,
    total: u64,
    range_size: u64,
) -> Result<u64> {
    let ranges = build_ranges(total, range_size);
    let pb = make_progress(Some(total), &format!("[download] {}", dest.display()), opts);
    let chunk_paths: Vec<PathBuf> = ranges
        .iter()
        .map(|(i, _, _)| with_suffix(part, &format!(".chunk{i}")))
        .collect();

    let tasks = futures_util::stream::iter(ranges.iter().copied().zip(chunk_paths.iter().cloned()))
        .then(|((i, start, end), chunk_path)| {
            let task_pb = pb.clone();
            async move {
                let _ = i;
                download_range_to_file(client, url, start, end, &chunk_path, opts, &task_pb).await
            }
        });
    let results: Vec<Result<u64>> = tasks.collect().await;
    let mut written = 0u64;
    for r in &results {
        match r {
            Ok(n) => written += *n,
            Err(e) => {
                for p in &chunk_paths {
                    let _ = tokio::fs::remove_file(p).await;
                }
                return Err(anyhow::anyhow!("parallel download failed: {e}"));
            }
        }
    }
    // Assemble in order.
    let mut out = tokio::fs::File::create(part).await?;
    for p in &chunk_paths {
        let mut inp = tokio::fs::File::open(p).await?;
        tokio::io::copy(&mut inp, &mut out).await?;
        let _ = tokio::fs::remove_file(p).await;
    }
    out.flush().await?;
    drop(out);
    pb.finish_and_clear();
    if written != total {
        bail!("parallel download got {written} of {total} bytes");
    }
    tokio::fs::rename(part, dest).await?;
    Ok(written)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Download a small/medium resource fully into memory (thumbnails, subs).
pub async fn fetch_bytes(
    client: &reqwest::Client,
    url: &str,
    headers: &BTreeMap<String, String>,
    cookie_header: Option<&str>,
    retries: usize,
) -> Result<Vec<u8>> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut req = client.get(url);
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(c) = cookie_header {
            req = req.header("Cookie", c);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                if !status.is_success() {
                    if status.as_u16() >= 500 && attempt <= retries {
                        tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
                        continue;
                    }
                    bail!("HTTP Error {} fetching {url}", status.as_u16());
                }
                match resp.bytes().await {
                    Ok(b) => return Ok(b.to_vec()),
                    Err(e) => {
                        if attempt > retries {
                            return Err(e.into());
                        }
                    }
                }
            }
            Err(e) => {
                if attempt > retries {
                    return Err(e.into());
                }
                tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
            }
        }
    }
}

pub async fn fetch_text(
    client: &reqwest::Client,
    url: &str,
    headers: &BTreeMap<String, String>,
    cookie_header: Option<&str>,
    retries: usize,
) -> Result<String> {
    let bytes = fetch_bytes(client, url, headers, cookie_header, retries).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// ---------------------------------------------------------------- HLS

#[derive(Debug, Clone)]
pub struct HlsSegment {
    pub url: String,
    pub init_url: Option<String>,
    /// AES-128 key URL applying to this segment (EXT-X-KEY), if encrypted.
    pub key_url: Option<String>,
    /// Explicit IV from EXT-X-KEY, if present. When absent the media
    /// sequence number is used as the IV (per HLS spec).
    pub key_iv: Option<[u8; 16]>,
    /// Media sequence number of this segment.
    pub seq: u64,
}

/// Parse a media playlist into segments (init segment first when present).
pub fn parse_media_playlist(text: &str, base_url: &str) -> Result<Vec<HlsSegment>> {
    let mut segments = Vec::new();
    let mut init_url: Option<String> = None;
    let mut current_init: Option<String> = None;
    let mut media_sequence: u64 = 0;
    let mut current_key: Option<(String, Option<[u8; 16]>)> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = rest.trim().parse().unwrap_or(0);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            current_key = parse_hls_key(rest, base_url);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(uri) = extract_quoted(rest, "URI") {
                current_init = Some(resolve_url(base_url, &uri));
                continue;
            }
        }
        if line.starts_with('#') {
            continue;
        }
        let seg_url = resolve_url(base_url, line);
        if init_url.is_none() {
            init_url = current_init.clone();
        }
        let seq = media_sequence + segments.len() as u64;
        segments.push(HlsSegment {
            url: seg_url,
            init_url: current_init.clone(),
            key_url: current_key.as_ref().map(|(u, _)| u.clone()),
            key_iv: current_key.as_ref().and_then(|(_, iv)| *iv),
            seq,
        });
    }
    // Attach init only to the first segment (concat order handles fMP4).
    for (i, s) in segments.iter_mut().enumerate() {
        if i > 0 {
            s.init_url = None;
        }
    }
    let _ = init_url;
    Ok(segments)
}

/// Parse an EXT-X-KEY attribute list into (resolved key URL, explicit IV).
/// METHOD=NONE yields None (encryption off from here on).
fn parse_hls_key(attrs: &str, base_url: &str) -> Option<(String, Option<[u8; 16]>)> {
    let method = extract_attr_value(attrs, "METHOD")?;
    if method.eq_ignore_ascii_case("NONE") {
        return None;
    }
    if !method.eq_ignore_ascii_case("AES-128") {
        // SAMPLE-AES and friends are not supported; download_hls will
        // surface stored segment URLs without keys as garbage data, so
        // fail loudly here instead is impossible (parser returns Vec);
        // treat unsupported methods as unencrypted-less: return None and
        // let callers notice via invalid output. Better: keep URL so the
        // download layer can error explicitly.
        return Some((format!("unsupported-method:{method}"), None));
    }
    let uri = extract_quoted(attrs, "URI")?;
    let iv = extract_attr_value(attrs, "IV").and_then(|v| parse_iv_hex(&v));
    Some((resolve_url(base_url, &uri), iv))
}

fn extract_attr_value(attrs: &str, key: &str) -> Option<String> {
    // Attribute list values may be quoted; split respecting quotes.
    let mut quoted = false;
    let mut cur = String::new();
    let mut parts = Vec::new();
    for c in attrs.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            ',' if !quoted => parts.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    for part in parts {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == key {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

fn parse_iv_hex(v: &str) -> Option<[u8; 16]> {
    let hex = v
        .trim()
        .strip_prefix("0x")
        .or_else(|| v.trim().strip_prefix("0X"))?;
    if hex.len() != 32 {
        return None;
    }
    let mut iv = [0u8; 16];
    for i in 0..16 {
        iv[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(iv)
}

/// Decrypt one AES-128-CBC HLS media segment (PKCS#7 unpadding).
pub fn decrypt_hls_segment(data: &[u8], key: &[u8], iv: &[u8; 16]) -> Result<Vec<u8>> {
    use cbc::cipher::{BlockDecryptMut, KeyIvInit};
    if key.len() != 16 {
        bail!("HLS key must be 16 bytes, got {}", key.len());
    }
    let mut buf = data.to_vec();
    let decrypted = cbc::Decryptor::<aes::Aes128>::new(key.into(), iv.into())
        .decrypt_padded_mut::<cbc::cipher::block_padding::Pkcs7>(&mut buf)
        .map_err(|e| anyhow::anyhow!("HLS AES-128 decryption failed: {e}"))?;
    Ok(decrypted.to_vec())
}

fn effective_iv(seg: &HlsSegment) -> [u8; 16] {
    if let Some(iv) = seg.key_iv {
        return iv;
    }
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&seg.seq.to_be_bytes());
    iv
}

fn extract_quoted(s: &str, key: &str) -> Option<String> {
    let pat = format!("{key}=");
    let start = s.find(&pat)? + pat.len();
    let rest = &s[start..];
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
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

/// Pick the best variant from a master playlist (highest bandwidth).
pub fn pick_best_hls_variant(text: &str, base_url: &str) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    let mut pending_bw: u64 = 0;
    let mut pending = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = true;
            pending_bw = attrs
                .split(',')
                .find_map(|p| {
                    p.trim()
                        .strip_prefix("BANDWIDTH=")
                        .and_then(|b| b.parse().ok())
                })
                .unwrap_or(0);
        } else if pending && !line.is_empty() && !line.starts_with('#') {
            let u = resolve_url(base_url, line);
            let better = match &best {
                None => true,
                Some((bw, _)) => pending_bw >= *bw,
            };
            if better {
                best = Some((pending_bw, u));
            }
            pending = false;
        }
    }
    best.map(|(_, u)| u)
}

/// Native HLS download: media playlist segments concatenated in order.
pub async fn download_hls(
    client: &reqwest::Client,
    manifest_url: &str,
    dest: &Path,
    opts: &DownloadOpts,
) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
    }
    let headers = &opts.headers;
    let mut url = manifest_url.to_string();
    let mut text = fetch_text(
        client,
        &url,
        headers,
        cookie_for(opts, &url).as_deref(),
        opts.fragment_retries,
    )
    .await?;
    if text.contains("#EXT-X-STREAM-INF") {
        if let Some(variant) = pick_best_hls_variant(&text, &url) {
            url = variant;
            text = fetch_text(
                client,
                &url,
                headers,
                cookie_for(opts, &url).as_deref(),
                opts.fragment_retries,
            )
            .await?;
        }
    }
    let segments = parse_media_playlist(&text, &url)?;
    if segments.is_empty() {
        bail!("no segments in HLS playlist {manifest_url}");
    }
    let part = {
        let mut s = dest.as_os_str().to_owned();
        s.push(".part");
        PathBuf::from(s)
    };
    let mut file = tokio::fs::File::create(&part)
        .await
        .with_context(|| format!("creating {}", part.display()))?;
    let total = segments.len() as u64;
    let pb = make_progress(Some(total), &format!("[download] {}", dest.display()), opts);
    let mut written: u64 = 0;
    let mut key_cache: std::collections::HashMap<String, Vec<u8>> =
        std::collections::HashMap::new();
    for seg in &segments {
        if let Some(init) = &seg.init_url {
            // Initialization segments are never encrypted.
            let data = fetch_bytes(
                client,
                init,
                headers,
                cookie_for(opts, init).as_deref(),
                opts.fragment_retries,
            )
            .await?;
            file.write_all(&data).await?;
            written += data.len() as u64;
        }
        let seg_cookie = cookie_for(opts, &seg.url);
        let mut data = fetch_bytes(
            client,
            &seg.url,
            headers,
            seg_cookie.as_deref(),
            opts.fragment_retries,
        )
        .await?;
        if let Some(key_url) = &seg.key_url {
            if let Some(method) = key_url.strip_prefix("unsupported-method:") {
                bail!("unsupported HLS encryption method: {method}");
            }
            let key = match key_cache.get(key_url) {
                Some(k) => k.clone(),
                None => {
                    let key_cookie = cookie_for(opts, key_url);
                    let raw = fetch_bytes(
                        client,
                        key_url,
                        headers,
                        key_cookie.as_deref(),
                        opts.fragment_retries,
                    )
                    .await?;
                    if raw.len() < 16 {
                        bail!("HLS key from {key_url} is {} bytes, expected 16", raw.len());
                    }
                    let key = raw[..16].to_vec();
                    key_cache.insert(key_url.clone(), key.clone());
                    key
                }
            };
            data = decrypt_hls_segment(&data, &key, &effective_iv(seg))?;
        }
        file.write_all(&data).await?;
        written += data.len() as u64;
        pb.inc(1);
    }
    file.flush().await?;
    drop(file);
    pb.finish_and_clear();
    tokio::fs::rename(&part, dest)
        .await
        .with_context(|| format!("renaming {} -> {}", part.display(), dest.display()))?;
    Ok(written)
}

/// Assemble storyboard sprite images into a simple `.mhtml` file.
pub async fn download_mhtml(
    client: &reqwest::Client,
    fragment_urls: &[String],
    dest: &Path,
    opts: &DownloadOpts,
) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
    }
    let out = String::from(
        "MIME-Version: 1.0\nContent-Type: multipart/related; boundary=\"yt-dlp-rs-storyboard\"\n\n",
    );
    let mut written = out.len() as u64;
    let mut file = tokio::fs::File::create(dest).await?;
    file.write_all(out.as_bytes()).await?;
    for (i, fu) in fragment_urls.iter().enumerate() {
        let data = fetch_bytes(
            client,
            fu,
            &opts.headers,
            cookie_for(opts, fu).as_deref(),
            opts.fragment_retries,
        )
        .await?;
        let header = format!(
            "--yt-dlp-rs-storyboard\nContent-Type: image/jpeg\nContent-Location: {}\nContent-ID: <frame{}>\n\n",
            fu, i
        );
        file.write_all(header.as_bytes()).await?;
        written += header.len() as u64;
        // raw jpeg bytes inside mhtml are not strictly valid multipart
        // base64, but browsers/yt-dlp's own reader handles binary parts;
        // keep it simple and lossless.
        file.write_all(&data).await?;
        written += data.len() as u64;
        file.write_all(b"\n").await?;
        written += 1;
    }
    file.write_all(b"--yt-dlp-rs-storyboard--\n").await?;
    file.flush().await?;
    Ok(written)
}

pub async fn read_at_least(path: &Path, n: usize) -> Result<Vec<u8>> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut buf = vec![0u8; n];
    let read = f.read(&mut buf).await?;
    buf.truncate(read);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_playlist_parsing() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXTINF:5.0,\nseg1.ts\n#EXTINF:5.0,\nseg2.ts\n#EXT-X-ENDLIST\n";
        let segs = parse_media_playlist(text, "https://example.com/a/pl.m3u8").unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].url, "https://example.com/a/seg1.ts");
    }

    #[test]
    fn media_playlist_encrypted_key_parsing() {
        let text = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x000102030405060708090a0b0c0d0e0f\n#EXTINF:5.0,\nseg1.m4s\n#EXTINF:5.0,\nseg2.m4s\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:5.0,\nseg3.m4s\n";
        let segs = parse_media_playlist(text, "https://example.com/a/pl.m3u8").unwrap();
        assert_eq!(segs.len(), 3);
        assert_eq!(
            segs[0].key_url.as_deref(),
            Some("https://example.com/a/key.bin")
        );
        assert_eq!(
            segs[0].key_iv,
            Some([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15])
        );
        assert_eq!(segs[0].seq, 7);
        assert_eq!(segs[1].seq, 8);
        assert_eq!(segs[2].key_url, None);
    }

    #[test]
    fn aes128_segment_roundtrip() {
        use cbc::cipher::{BlockEncryptMut, KeyIvInit};
        let key = [0x2b; 16];
        let iv = [0x07u8; 16];
        let plain = b"hello hls segment data!!";
        let mut buf = vec![0u8; 32];
        buf[..plain.len()].copy_from_slice(plain);
        let encrypted = cbc::Encryptor::<aes::Aes128>::new((&key).into(), (&iv).into())
            .encrypt_padded_mut::<cbc::cipher::block_padding::Pkcs7>(&mut buf, plain.len())
            .unwrap()
            .to_vec();
        let decrypted = decrypt_hls_segment(&encrypted, &key, &iv).unwrap();
        assert_eq!(decrypted, plain);
    }

    #[test]
    fn master_variant_pick() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=9000\nhigh.m3u8\n";
        let v = pick_best_hls_variant(text, "https://e.com/m.m3u8").unwrap();
        assert_eq!(v, "https://e.com/high.m3u8");
    }

    #[test]
    fn build_ranges_splits_bounded() {
        assert_eq!(
            build_ranges(25, 10),
            vec![(0, 0, 9), (1, 10, 19), (2, 20, 24)]
        );
        assert_eq!(build_ranges(10, 10), vec![(0, 0, 9)]);
        assert_eq!(build_ranges(1, 10), vec![(0, 0, 0)]);
        assert!(build_ranges(0, 10).is_empty());
        assert!(build_ranges(10, 0).is_empty());
    }

    #[tokio::test]
    async fn rate_limiter_disabled_never_waits() {
        let mut limiter = RateLimiter::new(None);
        let started = std::time::Instant::now();
        for _ in 0..100 {
            limiter.throttle(1_000_000).await;
        }
        assert!(started.elapsed().as_millis() < 500);
    }

    #[tokio::test]
    async fn rate_limiter_waits_out_window() {
        let mut limiter = RateLimiter::new(Some(1000));
        let started = std::time::Instant::now();
        limiter.throttle(2000).await;
        assert!(started.elapsed().as_millis() >= 900);
    }

    #[test]
    fn progress_template_renders_upstream_fields() {
        let tmpl = "[dl] %(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s";
        let out = render_progress(tmpl, 50, Some(100), 1024.0, Duration::from_secs(10));
        assert!(out.starts_with("[dl] 50.0%|1.00KiB/s|"), "{out}");
        assert!(!out.contains("%("), "{out}");
    }

    #[test]
    fn progress_template_handles_unknown_total() {
        let out = render_progress(
            "[dl] %(progress._percent_str)s|%(progress._speed_str)s",
            0,
            None,
            0.0,
            Duration::ZERO,
        );
        assert_eq!(out, "[dl] 0.0%|unknown");
    }

    #[test]
    fn cookie_for_uses_jar_scope_per_url() {
        let jar = crate::net::CookieJar {
            cookies: vec![
                crate::net::Cookie {
                    domain: "media.example".to_string(),
                    include_subdomains: true,
                    path: "/".to_string(),
                    secure: true,
                    expires: 0,
                    name: "session".to_string(),
                    value: "secret".to_string(),
                },
                crate::net::Cookie {
                    domain: "cdn.other".to_string(),
                    include_subdomains: false,
                    path: "/".to_string(),
                    secure: true,
                    expires: 0,
                    name: "other".to_string(),
                    value: "nope".to_string(),
                },
            ],
        };
        let opts = DownloadOpts {
            cookie_header: Some("manifest-only".to_string()),
            cookie_jar: Some(std::sync::Arc::new(jar)),
            ..Default::default()
        };
        assert_eq!(
            cookie_for(&opts, "https://media.example/seg1.ts").as_deref(),
            Some("session=secret")
        );
        assert_eq!(
            cookie_for(&opts, "https://cdn.unknown/seg1.ts"),
            None,
            "the manifest cookie must not follow playlist URLs to other hosts"
        );
        let plain = DownloadOpts {
            cookie_header: Some("fixed".to_string()),
            ..Default::default()
        };
        assert_eq!(
            cookie_for(&plain, "https://anything.example/").as_deref(),
            Some("fixed")
        );
    }
}
