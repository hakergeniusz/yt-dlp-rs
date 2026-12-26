//! Orchestration: turning CLI options into extraction, selection,
//! sidecar writing, downloading and postprocessing - the equivalent of
//! upstream's YoutubeDL.process_info flow for the YouTube slice.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::cli::*;
use crate::download::{download_hls, download_http, download_mhtml, fetch_bytes, DownloadOpts};
use crate::extractor::{ExtractOpts, Extractor, PlaylistMode};
use crate::ffmpeg;
use crate::format_select;
use crate::js_runtime::{pick_runtime, JsRuntime, NoJsRuntime};
use crate::model::{format_duration_string, Format, Info, SelectedFormat, SubtitleFormat};
use crate::net::{build_client, CookieJar, HttpOptions};
use crate::outtmpl;
use crate::sponsorblock;

pub const DEFAULT_TEMPLATE: &str = "%(title)s [%(id)s].%(ext)s";
pub const DEFAULT_FORMAT_SPEC: &str = "bestvideo*+bestaudio/best";

#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    Done,
    Filtered,
    BreakExisting,
    BreakFilters,
}

struct App {
    opts: Opts,
    extractor: Extractor,
    http: reqwest::Client,
    download_opts: DownloadOpts,
    simulate: bool,
    abort_on_error: bool,
    quiet: bool,
    no_warnings: bool,
    any_error: bool,
    downloaded_count: usize,
    archive: HashSet<String>,
    legacy_youtube_ids: HashSet<String>,
    home_dir: PathBuf,
    temp_dir: PathBuf,
    home_template: String,
    temp_template: Option<String>,
    restrict_filenames: bool,
    na_placeholder: String,
    media: std::sync::Arc<dyn crate::media::MediaBackend>,
    suppress_video_dump: bool,
}

pub async fn run(opts: Opts) -> i32 {
    match run_inner(opts).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("ERROR: {e:#}");
            1
        }
    }
}

async fn run_inner(opts: Opts) -> Result<i32> {
    if opts.update {
        eprintln!(
            "ERROR: --update is not supported in standalone yt-dlp-rs builds; \
             update with `cargo install --path .` or by pulling new source"
        );
        return Ok(1);
    }
    let quiet = opts.quiet
        || opts.dump_json
        || opts.dump_single_json
        || opts.get_url
        || opts.get_title
        || opts.get_id
        || opts.get_duration
        || opts.get_filename
        || !opts.print.is_empty()
        || !opts.print_to_file.is_empty()
        || opts.list_formats
        || opts.list_subs
        || opts.list_thumbnails;
    let no_warnings = opts.no_warnings || quiet && opts.dump_json;

    // cookies
    let mut jar = CookieJar::default();
    if !opts.no_cookies {
        if let Some(path) = &opts.cookies {
            match crate::cookies::load_cookies_file(Path::new(path)).await {
                Ok(j) => jar.extend_from(j),
                Err(e) => {
                    eprintln!("ERROR: {e:#}");
                    return Ok(1);
                }
            }
        }
        if let Some(spec) = &opts.cookies_from_browser {
            match crate::cookies::load_cookies_from_browser(spec).await {
                Ok(j) => jar.extend_from(j),
                Err(e) => {
                    eprintln!("ERROR: {e:#}");
                    return Ok(1);
                }
            }
        }
    }

    let mut extra_headers = BTreeMap::new();
    for h in &opts.add_header {
        if let Some((k, v)) = h.split_once(':') {
            extra_headers.insert(k.trim().to_string(), v.trim().to_string());
        } else {
            eprintln!("WARNING: ignoring malformed --add-header {h:?} (expected KEY:VALUE)");
        }
    }

    let http_opts = HttpOptions {
        proxy: opts.proxy.clone(),
        user_agent: opts.user_agent.clone(),
        extra_headers: extra_headers.clone(),
        no_check_certificate: opts.no_check_certificates,
        timeout_secs: 30,
        source_address: opts.source_address.clone(),
        force_ipv4: opts.force_ipv4,
        force_ipv6: opts.force_ipv6,
    };
    let http = build_client(&http_opts).context("building HTTP client")?;
    // Fallback APIs (FxTwitter) get a client without `--add-header`
    // defaults so user headers never reach third parties.
    let mut clean_http_opts = http_opts.clone();
    clean_http_opts.extra_headers.clear();
    let clean_http = build_client(&clean_http_opts).context("building clean HTTP client")?;
    if opts.force_ipv4 && opts.force_ipv6 {
        eprintln!("WARNING: --force-ipv4 and --force-ipv6 are mutually exclusive; using IPv4");
    }
    if !opts.impersonate.is_empty() {
        eprintln!(
            "WARNING: --impersonate is accepted but TLS impersonation is not implemented in v0.1"
        );
    }
    if !opts.format_sort.is_empty() {
        eprintln!("WARNING: --format-sort is accepted; default upstream ordering is used in v0.1");
    }
    if !opts.postprocessor_args.is_empty() {
        eprintln!("WARNING: --postprocessor-args accepted; only the merger codec override is honoured in v0.1");
    }

    // JS runtime
    let js_runtime: std::sync::Arc<dyn JsRuntime> = if opts.no_js_runtimes {
        std::sync::Arc::new(NoJsRuntime)
    } else {
        let spec = opts
            .js_runtime_one
            .first()
            .or_else(|| opts.js_runtimes.first())
            .map(|s| s.as_str());
        std::sync::Arc::from(pick_runtime(spec))
    };

    // extractor args: youtube:player_client=..., po_token=..., visitor_data=...
    let (mut clients, po_token, visitor_data) = parse_extractor_args(&opts);
    if clients.is_empty() {
        clients = crate::extractor::clients::DEFAULT_ORDER
            .iter()
            .map(|s| s.to_string())
            .collect();
    }
    let retries: usize = parse_retries(opts.retries.as_deref()).unwrap_or(3);
    let fragment_retries: usize = opts
        .fragment_retries
        .as_deref()
        .and_then(|s| parse_retries(Some(s)))
        .unwrap_or(retries);

    let playlist_mode = if opts.no_playlist {
        PlaylistMode::No
    } else if opts.yes_playlist {
        PlaylistMode::Yes
    } else {
        PlaylistMode::Auto
    };

    let extract_opts = ExtractOpts {
        clients,
        po_token,
        visitor_data,
        hl: "en".to_string(),
        retries,
        playlist_mode,
        quiet_warnings: no_warnings,
        js_runtime: Some(js_runtime),
        allow_unplayable_formats: opts.allow_unplayable_formats,
    };
    // clone http for extractor (reqwest Client is cheap to clone)
    let extractor = Extractor::new(http.clone(), clean_http, jar.clone(), extract_opts);

    let (home_dir, temp_dir) = parse_paths(&opts.paths);
    let (home_template, temp_template) = parse_output_templates(&opts.output);
    let restrict = resolve_bool(opts.restrict_filenames, opts.no_restrict_filenames, false);

    let download_opts = DownloadOpts {
        continue_download: !opts.no_continue && !opts.force_overwrites,
        retries,
        fragment_retries,
        concurrent_fragments: opts
            .concurrent_fragments
            .as_deref()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(8)
            .max(1),
        rate_limit_bps: opts.limit_rate.as_deref().and_then(parse_bytes),
        no_progress: opts.no_progress || (quiet && !opts.progress),
        quiet,
        progress_template: opts
            .progress_template
            .last()
            .filter(|_| !opts.no_progress && (opts.progress || !quiet))
            .cloned(),
        progress_delta: opts.progress_delta.unwrap_or(0.4),
        cookie_jar: Some(std::sync::Arc::new(jar.clone())),
        cookie_header: jar.header_for(&url::Url::parse("https://www.youtube.com/").unwrap()),
        headers: extra_headers,
    };
    // NOTE: cookie header above is only the YouTube-domain subset; the
    // per-URL header is recomputed when downloading media files below
    // using `cookie_header_for()`.

    let simulate = resolve_simulate(&opts);

    // download archive
    let mut archive = HashSet::new();
    let mut legacy_youtube_ids = HashSet::new();
    if let Some(path) = &opts.download_archive {
        if Path::new(path).exists() {
            if let Ok(text) = tokio::fs::read_to_string(path).await {
                for line in text.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    // Records are "{extractor} {id}" (per-site identity);
                    // tolerate legacy bare ids.
                    if let Some((site, id)) = line.split_once(' ') {
                        let id = id.trim();
                        if !id.is_empty() {
                            if site == "youtube" {
                                // Legacy writer labelled every item
                                // "youtube", and the line cannot recover
                                // the true extractor. Keep it exact-only
                                // for YouTube and record it as a legacy
                                // YouTube record, never as a wildcard.
                                archive.insert(format!("youtube {id}"));
                                legacy_youtube_ids.insert(id.to_string());
                            } else {
                                archive.insert(format!("{site} {id}"));
                            }
                        }
                    } else {
                        archive.insert(line.to_string());
                    }
                }
            }
        }
    }

    let media = crate::media::pick_backend(opts.ffmpeg_location.as_deref());
    let na_placeholder = opts
        .output_na_placeholder
        .clone()
        .unwrap_or_else(|| "NA".to_string());
    let abort_on_error = opts.abort_on_error;
    let _ = opts.ignore_errors;
    let mut app = App {
        opts,
        extractor,
        http,
        download_opts,
        simulate,
        abort_on_error,
        quiet,
        no_warnings,
        any_error: false,
        downloaded_count: 0,
        archive,
        legacy_youtube_ids,
        home_dir,
        temp_dir,
        home_template,
        temp_template,
        restrict_filenames: restrict,
        na_placeholder,
        media,
        suppress_video_dump: false,
    };

    // inputs
    let mut urls: Vec<String> = app.opts.urls.clone();
    for bf in app.opts.batch_file.clone() {
        match read_batch_file(&bf).await {
            Ok(mut lines) => urls.append(&mut lines),
            Err(e) => {
                eprintln!("ERROR: {e:#}");
                app.any_error = true;
            }
        }
    }
    let info_files = app.opts.load_info_json.clone();

    for f in &info_files {
        if let Err(e) = app.process_info_file(Path::new(f)).await {
            eprintln!("ERROR: {e:#}");
            app.any_error = true;
            if app.abort_on_error {
                break;
            }
        }
    }
    for url in &urls {
        if app.opts.abort_on_error && app.any_error {
            break;
        }
        if let Some(max) = app.opts.max_downloads {
            if max > 0 && app.downloaded_count >= max {
                break;
            }
        }
        if let Err(e) = app.process_url(url).await {
            eprintln!("ERROR: {e:#}");
            app.any_error = true;
        }
    }

    if urls.is_empty() && info_files.is_empty() && !app.any_error {
        eprintln!("ERROR: no URL given (try --help)");
        return Ok(2);
    }
    Ok(if app.any_error { 1 } else { 0 })
}

/// Archive record key: extractor label + id, so a CDA id can never be
/// confused with a same-id YouTube (or other site) record.
fn archive_key(info: &Info) -> String {
    let label = info.extractor.as_deref().unwrap_or("youtube");
    format!("{label} {}", info.id)
}

/// Whether a download should be skipped for `info`.
///
/// Current records are exact `{extractor} {id}` keys. Legacy bare ids in
/// the file are ambiguous (old CLI discarded the site label) and match
/// every site, mirroring the pre-fix behavior. Legacy `youtube {id}`
/// records match only YouTube videos, preserving the pre-fix YouTube
/// skip while preventing cross-site misapplication.
fn archive_matches_set(
    archive: &HashSet<String>,
    legacy_youtube_ids: &HashSet<String>,
    info: &Info,
) -> bool {
    let label = info.extractor.as_deref().unwrap_or("youtube");
    if label == "youtube" && legacy_youtube_ids.contains(&info.id) {
        return true;
    }
    if archive.contains(&archive_key(info)) {
        return true;
    }
    // Bare-id legacy records match every site (ambiguous history).
    if archive.contains(&info.id) {
        return true;
    }
    false
}

#[cfg(test)]
mod archive_tests {
    use super::archive_key;
    use crate::model::Info;

    #[test]
    fn archive_key_includes_extractor() {
        let info = Info {
            id: "57413289".to_string(),
            extractor: Some("cda".to_string()),
            ..Default::default()
        };
        assert_eq!(archive_key(&info), "cda 57413289");
        let no_extractor = Info {
            id: "57413289".to_string(),
            ..Default::default()
        };
        assert_eq!(archive_key(&no_extractor), "youtube 57413289");
    }

    #[test]
    fn legacy_youtube_records_match_youtube_only() {
        use std::collections::HashSet;
        // Old writer stored "youtube {id}" for every site; we can only
        // attribute it to YouTube.
        let mut archive = HashSet::new();
        archive.insert("youtube abc123".to_string());
        let mut legacy_youtube_ids = HashSet::new();
        legacy_youtube_ids.insert("abc123".to_string());

        let yt = Info {
            id: "abc123".to_string(),
            extractor: Some("youtube".to_string()),
            ..Default::default()
        };
        assert!(super::archive_matches_set(
            &archive,
            &legacy_youtube_ids,
            &yt
        ));

        let cda = Info {
            id: "abc123".to_string(),
            extractor: Some("cda".to_string()),
            ..Default::default()
        };
        assert!(!super::archive_matches_set(
            &archive,
            &legacy_youtube_ids,
            &cda
        ));
    }

    #[test]
    fn bare_legacy_records_match_every_site() {
        use std::collections::HashSet;
        let mut archive = HashSet::new();
        archive.insert("abc123".to_string());
        let legacy_youtube_ids = HashSet::new();
        let yt = Info {
            id: "abc123".to_string(),
            extractor: Some("youtube".to_string()),
            ..Default::default()
        };
        let cda = Info {
            id: "abc123".to_string(),
            extractor: Some("cda".to_string()),
            ..Default::default()
        };
        assert!(super::archive_matches_set(
            &archive,
            &legacy_youtube_ids,
            &yt
        ));
        assert!(super::archive_matches_set(
            &archive,
            &legacy_youtube_ids,
            &cda
        ));
    }

    #[test]
    fn current_site_records_require_exact_label() {
        use std::collections::HashSet;
        let mut archive = HashSet::new();
        archive.insert("cda abc123".to_string());
        let legacy_youtube_ids = HashSet::new();
        let cda = Info {
            id: "abc123".to_string(),
            extractor: Some("cda".to_string()),
            ..Default::default()
        };
        let yt = Info {
            id: "abc123".to_string(),
            extractor: Some("youtube".to_string()),
            ..Default::default()
        };
        assert!(super::archive_matches_set(
            &archive,
            &legacy_youtube_ids,
            &cda
        ));
        assert!(!super::archive_matches_set(
            &archive,
            &legacy_youtube_ids,
            &yt
        ));
    }
}

fn resolve_simulate(opts: &Opts) -> bool {
    if opts.no_simulate {
        return false;
    }
    if opts.simulate
        || opts.dump_json
        || opts.dump_single_json
        || opts.list_formats
        || opts.list_subs
        || opts.list_thumbnails
    {
        return true;
    }
    if opts.get_url || opts.get_title || opts.get_id || opts.get_duration || opts.get_filename {
        return true;
    }
    // --print implies simulate unless a later-stage print is present
    let has_late_print = opts
        .print
        .iter()
        .chain(opts.print_to_file.iter().step_by(2))
        .any(|s| matches!(parse_print_spec(s).0, PrintWhen::AfterDl));
    (!opts.print.is_empty() || !opts.print_to_file.is_empty()) && !has_late_print
}

fn parse_retries(s: Option<&str>) -> Option<usize> {
    match s {
        None => None,
        Some("infinite") => Some(usize::MAX),
        Some(v) => v.parse().ok(),
    }
}

fn parse_extractor_args(opts: &Opts) -> (Vec<String>, Option<String>, Option<String>) {
    let mut clients: Vec<String> = Vec::new();
    for c in &opts.player_client {
        for part in c.split(',') {
            let p = part.trim();
            if !p.is_empty() {
                clients.push(p.to_string());
            }
        }
    }
    let mut po_token = None;
    let mut visitor_data = None;
    for arg in &opts.extractor_args {
        let Some((ie, rest)) = arg.split_once(':') else {
            continue;
        };
        let ie = ie.trim();
        if ie != "youtube" && ie != "youtube:tab" && ie != "youtube:search" {
            continue;
        }
        for kv in rest.split(';') {
            let Some((k, v)) = kv.split_once('=') else {
                continue;
            };
            match k.trim() {
                "player_client" | "player_clients" => {
                    if clients.is_empty() {
                        for part in v.split(',') {
                            let p = part.trim();
                            if !p.is_empty() {
                                clients.push(p.to_string());
                            }
                        }
                    }
                }
                "po_token" => po_token = Some(v.trim().to_string()),
                "visitor_data" => visitor_data = Some(v.trim().to_string()),
                _ => {}
            }
        }
    }
    (clients, po_token, visitor_data)
}

fn parse_paths(paths: &[String]) -> (PathBuf, PathBuf) {
    let mut home = PathBuf::from(".");
    let mut temp: Option<PathBuf> = None;
    for p in paths {
        let (kind, dir) = parse_paths_arg(p);
        match kind.as_str() {
            "temp" => temp = Some(PathBuf::from(dir)),
            "pl" => {} // playlist dir: accepted, treated as home for files
            _ => home = PathBuf::from(dir),
        }
    }
    (home.clone(), temp.unwrap_or(home))
}

fn parse_output_templates(outputs: &[String]) -> (String, Option<String>) {
    let mut home: Option<String> = None;
    let mut temp: Option<String> = None;
    for o in outputs {
        if let Some((kind, rest)) = o.split_once(':') {
            if matches!(kind, "home" | "temp" | "pl") && rest.contains("%(") {
                if kind == "temp" {
                    temp = Some(rest.to_string());
                } else {
                    home = Some(rest.to_string());
                }
                continue;
            }
        }
        home = Some(o.clone());
    }
    (home.unwrap_or_else(|| DEFAULT_TEMPLATE.to_string()), temp)
}

async fn read_batch_file(path: &str) -> Result<Vec<String>> {
    let text = if path == "-" {
        use tokio::io::AsyncReadExt;
        let mut buf = String::new();
        tokio::io::stdin().read_to_string(&mut buf).await?;
        buf
    } else {
        tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("reading batch file {path}"))?
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        out.push(line.to_string());
    }
    Ok(out)
}

impl App {
    fn warn(&self, msg: &str) {
        if !self.no_warnings && !self.quiet {
            eprintln!("WARNING: {msg}");
        }
    }
    fn info(&self, msg: &str) {
        if !self.quiet {
            eprintln!("{msg}");
        }
    }

    async fn process_info_file(&mut self, path: &Path) -> Result<()> {
        let text = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("reading info file {}", path.display()))?;
        let info: Info = serde_json::from_str(&text)
            .with_context(|| format!("parsing info file {}", path.display()))?;
        if info.is_playlist() {
            self.process_playlist(info, None).await
        } else {
            match self.process_video(info).await {
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            }
        }
    }

    async fn process_url(&mut self, url: &str) -> Result<()> {
        if !self.quiet {
            let label = match crate::extractor::sites::detect(url) {
                crate::extractor::sites::Site::Reddit => "reddit",
                crate::extractor::sites::Site::Twitter => "twitter",
                crate::extractor::sites::Site::Instagram => "instagram",
                crate::extractor::sites::Site::Pinterest => "pinterest",
                crate::extractor::sites::Site::Bluesky => "bluesky",
                crate::extractor::sites::Site::TikTok => "tiktok",
                crate::extractor::sites::Site::Vimeo => "vimeo",
                crate::extractor::sites::Site::Mastodon => "mastodon",
                crate::extractor::sites::Site::Twitch => "twitch",
                crate::extractor::sites::Site::Dailymotion => "dailymotion",
                crate::extractor::sites::Site::SoundCloud => "soundcloud",
                crate::extractor::sites::Site::Bandcamp => "bandcamp",
                crate::extractor::sites::Site::PeerTube => "peertube",
                crate::extractor::sites::Site::ArchiveOrg => "archive.org",
                crate::extractor::sites::Site::Wikimedia => "wikimedia",
                crate::extractor::sites::Site::Kick => "kick",
                crate::extractor::sites::Site::Snapchat => "snapchat",
                crate::extractor::sites::Site::Telegram => "telegram",
                crate::extractor::sites::Site::Tumblr => "tumblr",
                crate::extractor::sites::Site::Bilibili => "bilibili",
                crate::extractor::sites::Site::Rumble => "rumble",
                crate::extractor::sites::Site::Niconico => "niconico",
                crate::extractor::sites::Site::Audius => "audius",
                crate::extractor::sites::Site::Mixcloud => "mixcloud",
                crate::extractor::sites::Site::Cda => "cda",
                crate::extractor::sites::Site::YouTube => "youtube",
            };
            eprintln!("[{label}] Extracting URL: {url}");
        }
        let info = self
            .extractor
            .extract(url)
            .await
            .with_context(|| format!("extracting URL {url}"))?;
        if info.is_playlist() {
            self.process_playlist(info, None).await
        } else {
            self.process_video(info).await.map(|_| ())
        }
    }

    async fn process_playlist(
        &mut self,
        mut playlist: Info,
        pre_extracted: Option<BTreeMap<String, Info>>,
    ) -> Result<()> {
        let entries = playlist.entries.clone();
        let total = entries.len();
        let selected_idx = select_playlist_indices(&self.opts, total);
        let mut pre = pre_extracted.unwrap_or_default();

        if self.opts.dump_single_json && !self.opts.flat_playlist && !self.opts.no_flat_playlist {
            // Fully extract selected entries for a single JSON dump.
            let mut full_entries = Vec::new();
            for &idx in &selected_idx {
                let entry = &entries[idx];
                match self.full_entry(entry, &playlist).await {
                    Ok(fi) => {
                        pre.insert(fi.id.clone(), fi.clone());
                        full_entries.push(fi);
                    }
                    Err(e) => {
                        eprintln!("ERROR: {e:#}");
                        self.any_error = true;
                    }
                }
            }
            playlist.entries = full_entries;
            println!(
                "{}",
                serde_json::to_string_pretty(&playlist.to_json()).unwrap_or_default()
            );
            if self.simulate {
                return Ok(());
            }
            // --no-simulate: fall through to downloading using `pre`
            playlist.entries = entries.clone();
        } else if self.opts.dump_single_json && self.opts.flat_playlist {
            println!(
                "{}",
                serde_json::to_string_pretty(&playlist.to_json()).unwrap_or_default()
            );
            if self.simulate {
                return Ok(());
            }
        }

        if self.opts.dump_single_json && !self.simulate {
            self.suppress_video_dump = true;
        }
        let mut broke = false;
        for &orig_idx in &selected_idx {
            if broke {
                break;
            }
            if let Some(max) = self.opts.max_downloads {
                if max > 0 && self.downloaded_count >= max {
                    break;
                }
            }
            let entry = entries[orig_idx].clone();
            if self.archive_matches(&entry) {
                self.info(&format!(
                    "[download] {}: has already been downloaded",
                    entry.id
                ));
                continue;
            }
            let full = if let Some(fi) = pre.remove(&entry.id) {
                fi
            } else if entry.is_flat
                && self.opts.flat_playlist
                && (self.simulate || self.opts.dump_json)
            {
                entry.clone()
            } else {
                match self.full_entry(&entry, &playlist).await {
                    Ok(fi) => fi,
                    Err(e) => {
                        eprintln!("ERROR: {e:#}");
                        self.any_error = true;
                        if self.abort_on_error {
                            broke = true;
                        }
                        continue;
                    }
                }
            };
            match self.process_video(full).await {
                Ok(Outcome::BreakExisting) | Ok(Outcome::BreakFilters) => {
                    broke = true;
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("ERROR: {e:#}");
                    self.any_error = true;
                    if self.abort_on_error {
                        broke = true;
                    }
                    continue;
                }
            }
        }
        self.suppress_video_dump = false;
        Ok(())
    }

    async fn full_entry(&mut self, entry: &Info, playlist: &Info) -> Result<Info> {
        if !entry.is_flat {
            return Ok(entry.clone());
        }
        let url = entry
            .flat_url
            .clone()
            .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={}", entry.id));
        let mut full = match crate::extractor::sites::detect(&url) {
            crate::extractor::sites::Site::YouTube => self
                .extractor
                .extract_video(&entry.id, Some(&url))
                .await
                .with_context(|| format!("extracting entry {}", entry.id))?,
            _ => self
                .extractor
                .extract(&url)
                .await
                .with_context(|| format!("extracting entry {}", entry.id))?,
        };
        full.playlist = entry.playlist.clone().or_else(|| playlist.title.clone());
        full.playlist_id = entry
            .playlist_id
            .clone()
            .or_else(|| playlist.playlist_id.clone());
        full.playlist_title = entry
            .playlist_title
            .clone()
            .or_else(|| playlist.title.clone());
        full.playlist_index = entry.playlist_index;
        full.playlist_count = entry.playlist_count;
        full.playlist_automatic = playlist.playlist_automatic;
        Ok(full)
    }

    async fn process_video(&mut self, mut info: Info) -> Result<Outcome> {
        // archive
        if !info.id.is_empty() && self.archive_matches(&info) {
            self.info(&format!(
                "[download] {}: has already been downloaded",
                info.id
            ));
            return Ok(Outcome::Done);
        }
        // filters
        let (keep, reason) = self.evaluate_filters(&info);
        if !keep {
            self.info(&format!("[download] {}: {reason}", info.id));
            if !self.opts.break_match_filters.is_empty() {
                return Ok(Outcome::BreakFilters);
            }
            return Ok(Outcome::Filtered);
        }

        let _title = info.title.clone().unwrap_or_default();
        // selection (needed for dumps/get/prints and downloads)
        let mut selections: Vec<SelectedFormat> = Vec::new();
        let mut selection_error: Option<String> = None;
        if !info.formats.is_empty() && !info.is_flat {
            let spec = format_spec(&self.opts);
            match format_select::select(&info.formats, &spec) {
                Ok(s) => selections = s,
                Err(e) => {
                    // Audio-only media (e.g. SoundCloud) has no video for
                    // the default bestvideo*+bestaudio spec to merge;
                    // fall back to the best overall format.
                    if self.opts.format.is_empty() {
                        match format_select::select(&info.formats, "best*") {
                            Ok(s) => selections = s,
                            Err(_) => selection_error = Some(e.to_string()),
                        }
                    } else {
                        selection_error = Some(e.to_string());
                    }
                }
            }
        }

        // subtitles selection (also fills requested_subtitles)
        let subs = self.select_subtitles(&info);
        if !subs.is_empty() {
            let mut req = serde_json::Map::new();
            for s in &subs {
                req.insert(
                    s.lang.clone(),
                    json!({"ext": s.format.ext, "name": s.format.name}),
                );
            }
            info.requested_subtitles = Some(Value::Object(req));
        }

        // info JSON for templates/dumps with selection applied (primary)
        let primary_sel = selections.first().cloned();
        let mut info_for_dump = info.clone();
        if let Some(sel) = &primary_sel {
            let ext = final_ext_for(sel, &self.opts, &info);
            info_for_dump.apply_selection(sel, &ext);
        }

        // list formats
        if self.opts.list_formats && !info.is_flat {
            print_format_table(&info);
        }
        if self.opts.list_subs {
            print_subs_table(&info);
        }
        if self.opts.list_thumbnails {
            print_thumbnails_table(&info);
        }

        // get-* prints
        let mut get_lines: Vec<String> = Vec::new();
        if self.opts.get_title {
            get_lines.push(info_for_dump.title.clone().unwrap_or_default());
        }
        if self.opts.get_id {
            get_lines.push(info.id.clone());
        }
        if self.opts.get_duration {
            get_lines.push(match info.duration {
                Some(d) if d.fract() == 0.0 => (d as i64).to_string(),
                Some(d) => d.to_string(),
                None => String::new(),
            });
        }
        if self.opts.get_filename {
            if let Some(sel) = &primary_sel {
                let path = self.prepare_filename(&info_for_dump, sel, true);
                get_lines.push(path.to_string_lossy().into_owned());
            } else {
                get_lines.push(String::new());
            }
        }
        if self.opts.get_url {
            if let Some(sel) = &primary_sel {
                for f in sel.formats() {
                    if let Some(u) = &f.url {
                        get_lines.push(u.clone());
                    }
                }
            }
        }
        for line in &get_lines {
            println!("{line}");
        }

        // dumps (playlist-level -J handled in process_playlist; there
        // suppress_video_dump prevents per-entry reprints)
        if !self.suppress_video_dump
            && (self.opts.dump_json || self.opts.dump_single_json)
            && !info.is_playlist()
        {
            if self.opts.dump_single_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&info_for_dump.to_json()).unwrap_or_default()
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string(&info_for_dump.to_json()).unwrap_or_default()
                );
            }
        }

        // early prints (before_dl/video/infojson/filename/other)
        self.run_prints(&info_for_dump, PrintStage::Before, None)
            .await;

        if let Some(err_msg) = &selection_error {
            if !info.is_flat && !info.formats.is_empty() {
                // Listing/dump modes may legitimately succeed without a
                // selectable format; downloads may not.
                if !self.simulate {
                    bail!("{err_msg}");
                }
                if self.opts.get_url && !self.opts.list_formats {
                    bail!("{err_msg}");
                }
                if self.opts.list_formats
                    || self.opts.list_subs
                    || self.opts.list_thumbnails
                    || self.opts.dump_json
                    || self.opts.dump_single_json
                {
                    return Ok(Outcome::Done);
                }
                if !self.simulate {
                    bail!("{err_msg}");
                }
            }
        }
        if self.simulate {
            return Ok(Outcome::Done);
        }
        if info.is_flat {
            // Flat entry with download intent but no formats (should have
            // been fully extracted earlier) - treat as done for print modes.
            return Ok(Outcome::Done);
        }
        if selections.is_empty() {
            bail!("requested format not available");
        }

        // primary prepared path for sidecars
        let primary_path =
            self.prepare_filename(&info_for_dump, primary_sel.as_ref().unwrap(), false);
        let mut downloaded_any = false;
        let mut sub_paths: Vec<(PathBuf, String)> = Vec::new();

        self.write_sidecars(&info_for_dump, &primary_path, &subs, &mut sub_paths)
            .await?;

        if self.opts.skip_download {
            self.run_prints(&info_for_dump, PrintStage::AfterDl, Some(&primary_path))
                .await;
            return Ok(Outcome::Done);
        }

        for sel in &selections {
            if self.opts.break_on_existing {
                let p = self.prepare_filename(&info_for_dump, sel, false);
                if p.exists() {
                    self.info(&format!(
                        "[download] {}: has already been downloaded",
                        p.display()
                    ));
                    return Ok(Outcome::BreakExisting);
                }
            }
            let _outcome = self
                .download_selection(&info_for_dump.clone(), sel, &subs, &sub_paths)
                .await?;
            downloaded_any = true;
        }
        if downloaded_any {
            self.downloaded_count += 1;
            self.record_archive(&info).await;
        }
        // after_dl prints use primary path
        self.run_prints(&info_for_dump, PrintStage::AfterDl, Some(&primary_path))
            .await;
        Ok(Outcome::Done)
    }

    fn cookie_header_for(&self, url_str: &str) -> Option<String> {
        let Ok(u) = url::Url::parse(url_str) else {
            return None;
        };
        self.extractor.jar.header_for(&u)
    }

    fn prepare_filename(&self, info: &Info, sel: &SelectedFormat, _for_get: bool) -> PathBuf {
        let ext = final_ext_for(sel, &self.opts, info);
        let mut info2 = info.clone();
        info2.apply_selection(sel, &ext);
        let tmpl = self.effective_template(&info2);
        let value = info2.to_json();
        let rendered = outtmpl::render(&tmpl, &value, &self.na_placeholder)
            .unwrap_or_else(|_| "NA".to_string());
        let rendered = sanitize_path_template(&rendered, self.restrict_filenames);
        let rendered = outtmpl::trim_filename(&rendered, self.opts.trim_file_names);
        self.home_dir.join(rendered)
    }

    fn effective_template(&self, _info: &Info) -> String {
        let mut t = self.home_template.clone();
        if !t.contains("%(ext") {
            t.push_str(".%(ext)s");
        }
        t
    }

    async fn run_prints(&mut self, info: &Info, stage: PrintStage, filepath: Option<&Path>) {
        let mut value = info.to_json();
        if let Some(fp) = filepath {
            if let Value::Object(ref mut m) = value {
                m.insert("filepath".to_string(), json!(fp.to_string_lossy()));
                m.insert("_filename".to_string(), json!(fp.to_string_lossy()));
            }
        }
        let mut specs: Vec<(String, Option<String>)> = Vec::new();
        for raw in self.opts.print.clone() {
            let (when, tmpl) = parse_print_spec(&raw);
            let is_after = matches!(when, PrintWhen::AfterDl);
            match (stage, is_after) {
                (PrintStage::Before, false) => specs.push((tmpl, None)),
                (PrintStage::AfterDl, true) => specs.push((tmpl, None)),
                _ => {}
            }
        }
        let ptf = self.opts.print_to_file.clone();
        for pair in ptf.chunks(2) {
            if pair.len() < 2 {
                continue;
            }
            let (when, tmpl) = parse_print_spec(&pair[0]);
            let is_after = matches!(when, PrintWhen::AfterDl);
            match (stage, is_after) {
                (PrintStage::Before, false) => specs.push((tmpl, Some(pair[1].clone()))),
                (PrintStage::AfterDl, true) => specs.push((tmpl, Some(pair[1].clone()))),
                _ => {}
            }
        }
        for (tmpl, file) in specs {
            let rendered = render_print_template(&tmpl, &value, &self.na_placeholder);
            match file {
                Some(f) => {
                    if let Err(e) = append_line_to_file(Path::new(&f), &rendered).await {
                        eprintln!("ERROR: writing print-to-file {f}: {e}");
                    }
                }
                None => println!("{rendered}"),
            }
        }
    }

    fn select_subtitles(&self, info: &Info) -> Vec<SelectedSub> {
        let mut out = Vec::new();
        let want_manual = self.opts.write_subs || self.opts.write_all_subs || self.opts.embed_subs;
        let want_auto =
            self.opts.write_auto_subs || self.opts.write_all_subs || self.opts.embed_subs;
        if !want_manual && !want_auto {
            return out;
        }
        let patterns = sub_lang_patterns(&self.opts.sub_langs);
        let prefs = sub_format_prefs(&self.opts.sub_format);
        if want_manual {
            collect_subs(&info.subtitles, &patterns, &prefs, &mut out);
        }
        if want_auto {
            collect_subs(&info.automatic_captions, &patterns, &prefs, &mut out);
        }
        out
    }

    async fn write_sidecars(
        &self,
        info: &Info,
        primary_path: &Path,
        subs: &[SelectedSub],
        sub_paths: &mut Vec<(PathBuf, String)>,
    ) -> Result<()> {
        let stem_path = path_without_ext(primary_path);
        if self.opts.write_info_json {
            let p = with_suffix(&stem_path, ".info.json");
            let text = serde_json::to_string_pretty(&info.to_json()).unwrap_or_default();
            self.write_file(&p, text.as_bytes(), "info json").await?;
            self.info(&format!(
                "[info] Writing video metadata as JSON to: {}",
                p.display()
            ));
        }
        if self.opts.write_description {
            if let Some(desc) = &info.description {
                let p = with_suffix(&stem_path, ".description");
                self.write_file(&p, desc.as_bytes(), "description").await?;
                self.info(&format!(
                    "[info] Writing video description to file: {}",
                    p.display()
                ));
            }
        }
        if self.opts.write_thumbnail {
            match self.download_thumbnail(info).await {
                Ok(Some((bytes, ext))) => {
                    let thumb_path = thumb_sidecar_path(
                        primary_path,
                        &ext,
                        self.opts.convert_thumbnails.as_deref(),
                    );
                    let final_bytes = self
                        .maybe_convert_thumbnail(&bytes, &ext, Some(&thumb_path))
                        .await;
                    if let Some(b) = final_bytes {
                        let _ = self.write_file(&thumb_path, &b, "thumbnail").await;
                        self.info(&format!(
                            "[info] Writing video thumbnail to: {}",
                            thumb_path.display()
                        ));
                    }
                }
                Ok(None) => {}
                Err(e) => self.warn(&format!("failed to write thumbnail: {e}")),
            }
        }
        // subtitles
        for sub in subs {
            match self.download_subtitle_file(info, primary_path, sub).await {
                Ok(path) => sub_paths.push((path, sub.lang.clone())),
                Err(e) => {
                    self.warn(&format!("failed to download subtitle {}: {e}", sub.lang));
                }
            }
        }
        Ok(())
    }

    async fn maybe_convert_thumbnail(
        &self,
        bytes: &[u8],
        ext: &str,
        target_path: Option<&Path>,
    ) -> Option<Vec<u8>> {
        let target = self.opts.convert_thumbnails.as_deref()?;
        if target == ext || target.is_empty() {
            return Some(bytes.to_vec());
        }
        let Some(dest) = target_path else {
            return Some(bytes.to_vec());
        };
        // write temp input then convert via ffmpeg; on failure keep original
        let tmp_in =
            std::env::temp_dir().join(format!("yt-dlp-rs-thumb-in-{}.{}", std::process::id(), ext));
        if tokio::fs::write(&tmp_in, bytes).await.is_err() {
            return Some(bytes.to_vec());
        }
        let ok = self.media.convert_image(&tmp_in, dest).await.is_ok();
        let _ = tokio::fs::remove_file(&tmp_in).await;
        if ok {
            match tokio::fs::read(dest).await {
                Ok(b) => Some(b),
                Err(_) => Some(bytes.to_vec()),
            }
        } else {
            Some(bytes.to_vec())
        }
    }

    async fn download_thumbnail(&self, info: &Info) -> Result<Option<(Vec<u8>, String)>> {
        let Some(th) = info.best_thumbnail() else {
            return Ok(None);
        };
        let headers = BTreeMap::new();
        let cookie = self.cookie_header_for(&th.url);
        let bytes = fetch_bytes(&self.http, &th.url, &headers, cookie.as_deref(), 3).await?;
        let ext = th
            .url
            .split('?')
            .next()
            .and_then(|u| u.rsplit('.').next())
            .filter(|e| matches!(*e, "jpg" | "jpeg" | "png" | "webp" | "avif"))
            .unwrap_or("jpg")
            .trim_start_matches("jpeg")
            .to_string();
        let ext = if ext == "jpeg" {
            "jpg".to_string()
        } else {
            ext
        };
        Ok(Some((bytes, ext)))
    }

    async fn download_subtitle_file(
        &self,
        _info: &Info,
        primary_path: &Path,
        sub: &SelectedSub,
    ) -> Result<PathBuf> {
        let stem = path_without_ext(primary_path);
        let mut headers = BTreeMap::new();
        headers.insert(
            "Referer".to_string(),
            "https://www.youtube.com/".to_string(),
        );
        let _cookie = self.cookie_header_for(&sub.format.url);

        let want_convert = self.opts.convert_subs.as_deref();
        // special-case srt target: fetch vtt and convert in-process
        if let Some(target) = want_convert {
            if target == "srt" && sub.format.ext != "srt" {
                let vtt_url = sub_with_fmt(&sub.format.url, "vtt");
                let cookie2 = self.cookie_header_for(&vtt_url);
                let bytes =
                    fetch_bytes(&self.http, &vtt_url, &headers, cookie2.as_deref(), 3).await?;
                let text = String::from_utf8_lossy(&bytes);
                let srt = vtt_to_srt(&text);
                let p = with_suffix(&stem, &format!(".{}.srt", sub.lang));
                self.write_file(&p, srt.as_bytes(), "subtitle").await?;
                return Ok(p);
            }
        }
        let fetch_url = if sub.format.ext == "srt" {
            sub_with_fmt(&sub.format.url, "vtt")
        } else {
            sub.format.url.clone()
        };
        let cookie2 = self.cookie_header_for(&fetch_url);
        let bytes = fetch_bytes(&self.http, &fetch_url, &headers, cookie2.as_deref(), 3).await?;
        let (data, ext) = if sub.format.ext == "srt" {
            let text = String::from_utf8_lossy(&bytes);
            (vtt_to_srt(&text).into_bytes(), "srt".to_string())
        } else {
            (bytes, sub.format.ext.clone())
        };
        let p = with_suffix(&stem, &format!(".{}.{}", sub.lang, ext));
        if let Some(target) = want_convert {
            if target != ext {
                // target conversion via ffmpeg when possible
                let tmp_in = std::env::temp_dir().join(format!(
                    "yt-dlp-rs-sub-{}.{}",
                    std::process::id(),
                    ext
                ));
                let _ = tokio::fs::write(&tmp_in, &data).await;
                let dest_p = with_suffix(&stem, &format!(".{}.{}", sub.lang, target));
                if self.media.convert_subs(&tmp_in, &dest_p).await.is_ok() {
                    let _ = tokio::fs::remove_file(&tmp_in).await;
                    return Ok(dest_p);
                }
                let _ = tokio::fs::remove_file(&tmp_in).await;
                self.warn(&format!(
                    "failed to convert subtitles to {target}; keeping .{ext}"
                ));
            }
        }
        self.write_file(&p, &data, "subtitle").await?;
        Ok(p)
    }

    async fn write_file(&self, path: &Path, data: &[u8], what: &str) -> Result<()> {
        if let Some(par) = path.parent() {
            if !par.as_os_str().is_empty() {
                tokio::fs::create_dir_all(par).await.ok();
            }
        }
        tokio::fs::write(path, data)
            .await
            .with_context(|| format!("writing {what} to {}", path.display()))
    }

    async fn download_selection(
        &self,
        info: &Info,
        sel: &SelectedFormat,
        _subs: &[SelectedSub],
        sub_paths: &[(PathBuf, String)],
    ) -> Result<Outcome> {
        let primary = sel.primary().clone();
        let media_ext = if sel.is_merge() {
            ffmpeg::merge_ext_for(sel, self.opts.merge_output_format.as_deref())
        } else {
            primary.ext.clone()
        };
        let remux_target = remux_target_for(&media_ext, &self.opts.remux_video);
        let recode_target = remux_target_for(&media_ext, &self.opts.recode_video);
        let post_target = recode_target.clone().or_else(|| remux_target.clone());
        let after_media_ext = post_target.clone().unwrap_or_else(|| media_ext.clone());

        let final_path = self.prepare_filename(info, sel, false);
        if final_path.exists() && self.opts.no_overwrites {
            self.info(&format!(
                "[download] {} has already been downloaded",
                final_path.display()
            ));
            return Ok(Outcome::Done);
        }

        // intermediate media path (before audio extraction/remux/recode)
        let needs_intermediate = self.opts.extract_audio || post_target.is_some();
        let media_path: PathBuf = if needs_intermediate {
            // stem.download.<media_ext> next to final
            let stem = path_without_ext(&final_path);
            let mut s = stem.as_os_str().to_owned();
            s.push(format!(".yt-dlp-rs-download.{}", media_ext));
            PathBuf::from(s)
        } else {
            final_path.clone()
        };

        if !self.quiet {
            eprintln!(
                "[info] {}: Downloading {} format(s): {}",
                info.id,
                sel.formats().len(),
                sel.formats()
                    .iter()
                    .map(|f| f.format_id.clone())
                    .collect::<Vec<_>>()
                    .join("+")
            );
        }

        // --- download parts
        let mut part_paths: Vec<PathBuf> = Vec::new();
        if sel.is_merge() {
            for f in sel.formats() {
                let p = self.part_filename(info, f);
                self.download_format(f, &p).await?;
                part_paths.push(p);
            }
            // merge
            if part_paths.len() == 2 {
                match self
                    .media
                    .merge(&part_paths[0], &part_paths[1], &media_path)
                    .await
                {
                    Ok(()) => {}
                    Err(e) => {
                        if !self.media.is_available() {
                            self.warn(&format!(
                                "merging failed ({e}); keeping separate files: {}",
                                part_paths
                                    .iter()
                                    .map(|p| p.display().to_string())
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            ));
                        }
                        return Err(e);
                    }
                }
            } else if part_paths.len() > 2 {
                // merge iteratively with ffmpeg::merge_many via temp stages
                self.media.merge_many(&part_paths, &media_path).await?;
            } else {
                bail!("nothing to merge");
            }
            if !self.opts.keep_video {
                for p in &part_paths {
                    let _ = tokio::fs::remove_file(p).await;
                    let _part = with_suffix(p, ".part");
                    let _ = tokio::fs::remove_file(&_part).await;
                }
            }
        } else {
            self.download_format(&primary, &media_path).await?;
            part_paths.push(media_path.clone());
        }

        let mut current = media_path.clone();

        // --- SponsorBlock remove
        let sb_remove_cats = flatten_cats(&self.opts.sponsorblock_remove);
        if !sb_remove_cats.is_empty() && !self.opts.no_sponsorblock {
            match self.fetch_sb(&info.id, &sb_remove_cats).await {
                Ok(segs) if !segs.is_empty() => {
                    let ranges: Vec<(f64, f64)> =
                        segs.iter().map(|s| (s.segment[0], s.segment[1])).collect();
                    let next = stage_path(&current, "sbrm", &ext_of(&current));
                    self.media.remove_segments(&current, &next, &ranges).await?;
                    self.replace_current(&mut current, &next).await;
                }
                Ok(_) => {}
                Err(e) => self.warn(&format!("SponsorBlock remove failed: {e}")),
            }
        }

        // --- trim sections
        if !self.opts.download_sections.is_empty() {
            let mut all_sections: Vec<(f64, f64)> = Vec::new();
            for arg in &self.opts.download_sections {
                for piece in arg.split(',') {
                    if let Some(r) = parse_section(piece) {
                        all_sections.push(r);
                    }
                }
            }
            if !all_sections.is_empty() {
                if all_sections.len() == 1 {
                    let (s, e) = all_sections[0];
                    let next = stage_path(&current, "trim", &ext_of(&current));
                    self.media.trim_section(&current, &next, s, e).await?;
                    self.replace_current(&mut current, &next).await;
                } else {
                    let mut trimmed = Vec::new();
                    for (i, (s, e)) in all_sections.iter().enumerate() {
                        let next = stage_path(&current, &format!("trim{i}"), &ext_of(&current));
                        self.media.trim_section(&current, &next, *s, *e).await?;
                        trimmed.push(next);
                    }
                    let joined = stage_path(&current, "joined", &ext_of(&current));
                    self.media.concat_files(&trimmed, &joined).await?;
                    for t in &trimmed {
                        let _ = tokio::fs::remove_file(t).await;
                    }
                    self.replace_current(&mut current, &joined).await;
                }
            }
        }

        // --- remux / recode
        if let Some(target) = &post_target {
            if target != &media_ext {
                let next = stage_path(&current, "remux", target);
                if recode_target.is_some() {
                    self.media.recode_video(&current, &next, target).await?;
                } else {
                    self.media.remux(&current, &next).await?;
                }
                self.replace_current(&mut current, &next).await;
            }
        }
        let _ = &after_media_ext;

        // --- extract audio
        if self.opts.extract_audio {
            let audio_fmt = self
                .opts
                .audio_format
                .clone()
                .unwrap_or_else(|| "best".to_string());
            let audio_ext = ffmpeg::audio_ext_for_format(&audio_fmt, &primary_audio_ext(sel));
            let next = stage_path(&current, "audio", &audio_ext);
            self.media
                .extract_audio(
                    &current,
                    &next,
                    &audio_fmt,
                    self.opts.audio_quality.as_deref(),
                )
                .await?;
            self.replace_current(&mut current, &next).await;
        }

        // --- embed thumbnail
        if self.opts.embed_thumbnail
            && (!self.opts.extract_audio
                || matches!(
                    ext_of(&current).as_str(),
                    "mp3" | "m4a" | "flac" | "ogg" | "opus" | "wav"
                ))
        {
            if let Ok(Some((bytes, ext))) = self.download_thumbnail(info).await {
                let thumb_tmp = {
                    let stem = path_without_ext(&current);
                    with_suffix(&stem, &format!(".thumb.{}", ext))
                };
                if tokio::fs::write(&thumb_tmp, &bytes).await.is_ok() {
                    let next = stage_path(&current, "thumb", &ext_of(&current));
                    match self
                        .media
                        .embed_thumbnail(&current, &thumb_tmp, &next)
                        .await
                    {
                        Ok(()) => {
                            self.replace_current(&mut current, &next).await;
                        }
                        Err(e) => self.warn(&format!("failed to embed thumbnail: {e}")),
                    }
                    if !self.opts.write_thumbnail {
                        let _ = tokio::fs::remove_file(&thumb_tmp).await;
                    }
                }
            }
        }

        // --- SponsorBlock mark + embed metadata/chapters
        let sb_mark_cats = flatten_cats(&self.opts.sponsorblock_mark);
        let want_chapters = !sb_mark_cats.is_empty() && !self.opts.no_sponsorblock;
        if self.opts.embed_metadata || self.opts.embed_chapters || want_chapters {
            let mut chapters_file: Option<PathBuf> = None;
            if want_chapters {
                match self.fetch_sb(&info.id, &sb_mark_cats).await {
                    Ok(segs) if !segs.is_empty() => {
                        let tmpl = self
                            .opts
                            .sponsorblock_chapter_title
                            .clone()
                            .unwrap_or_else(|| "[%(category_names)s]".to_string());
                        let chapters = sponsorblock::to_chapters(&segs, &tmpl, info.duration);
                        let p = stage_path(&current, "chapters", "txt");
                        if ffmpeg::write_chapters_file(&p, &chapters).is_ok() {
                            chapters_file = Some(p);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => self.warn(&format!("SponsorBlock mark failed: {e}")),
                }
            }
            let meta = if self.opts.embed_metadata {
                ffmpeg::Metadata {
                    title: info.title.clone(),
                    artist: info.channel.clone().or_else(|| info.uploader.clone()),
                    album: info.playlist_title.clone(),
                    date: info
                        .release_date
                        .clone()
                        .or_else(|| info.upload_date.clone()),
                    description: info.description.clone(),
                    comment: info.webpage_url.clone(),
                }
            } else {
                ffmpeg::Metadata::default()
            };
            let next = stage_path(&current, "meta", &ext_of(&current));
            match self
                .media
                .embed_metadata(&current, &next, &meta, chapters_file.as_deref())
                .await
            {
                Ok(()) => {
                    self.replace_current(&mut current, &next).await;
                }
                Err(e) => self.warn(&format!("failed to embed metadata: {e}")),
            }
            if let Some(p) = chapters_file {
                let _ = tokio::fs::remove_file(p).await;
            }
        }

        // --- embed subtitles
        if self.opts.embed_subs && !sub_paths.is_empty() {
            let next = stage_path(&current, "subs", &ext_of(&current));
            match self.media.embed_subtitles(&current, sub_paths, &next).await {
                Ok(()) => {
                    self.replace_current(&mut current, &next).await;
                }
                Err(e) => self.warn(&format!("failed to embed subtitles: {e}")),
            }
        }

        // finalize: move current to final_path if needed
        if current != final_path {
            if let Some(par) = final_path.parent() {
                if !par.as_os_str().is_empty() {
                    tokio::fs::create_dir_all(par).await.ok();
                }
            }
            if final_path.exists() && (self.opts.force_overwrites || !self.opts.no_overwrites) {
                let _ = tokio::fs::remove_file(&final_path).await;
            }
            tokio::fs::rename(&current, &final_path)
                .await
                .with_context(|| {
                    format!("moving {} -> {}", current.display(), final_path.display())
                })?;
            current = final_path.clone();
        }

        // --- exec
        for raw_cmd in self.opts.exec.clone() {
            let cmd_str = strip_exec_when(&raw_cmd);
            let rendered = if cmd_str.contains("%(") {
                let mut v = info.to_json();
                if let Value::Object(ref mut m) = v {
                    m.insert("filepath".to_string(), json!(current.to_string_lossy()));
                }
                outtmpl::render(&cmd_str, &v, &self.na_placeholder)
                    .unwrap_or_else(|_| cmd_str.clone())
            } else {
                cmd_str.replace("{}", &format!("\"{}\"", current.display()))
            };
            self.info(&format!("[Exec] Executing command: {rendered}"));
            let _ = run_shell(&rendered).await;
        }

        Ok(Outcome::Done)
    }

    async fn replace_current(&self, current: &mut PathBuf, next: &Path) {
        let old = current.clone();
        *current = next.to_path_buf();
        if !self.opts.keep_video {
            let _ = tokio::fs::remove_file(&old).await;
        }
    }

    async fn fetch_sb(
        &self,
        video_id: &str,
        cats: &[String],
    ) -> Result<Vec<sponsorblock::Segment>> {
        let api = self
            .opts
            .sponsorblock_api
            .clone()
            .unwrap_or_else(|| "https://sponsor.ajay.app".to_string());
        sponsorblock::fetch_segments(&self.http, &api, video_id, cats).await
    }

    fn part_filename(&self, info: &Info, f: &Format) -> PathBuf {
        // <rendered with part ext, inserting .f<format_id> before extension>
        let mut info2 = info.clone();
        info2.ext = Some(f.ext.clone());
        info2.format_id = Some(f.format_id.clone());
        let value = info2.to_json();
        let tmpl = self.effective_template(info);
        let rendered = outtmpl::render(&tmpl, &value, &self.na_placeholder)
            .unwrap_or_else(|_| "NA".to_string());
        let rendered = sanitize_path_template(&rendered, self.restrict_filenames);
        let inserted = insert_before_ext(&rendered, &format!(".f{}", f.format_id));
        let base = if let Some(tt) = &self.temp_template {
            let _ = tt;
            self.temp_dir.clone()
        } else {
            self.temp_dir.clone()
        };
        base.join(inserted)
    }

    async fn download_format(&self, f: &Format, dest: &Path) -> Result<()> {
        let mut headers = self.download_opts.headers.clone();
        for (k, v) in &f.http_headers {
            headers.insert(k.clone(), v.clone());
        }
        let mut dopts = self.download_opts.clone();
        dopts.headers = headers;
        if let Some(url) = &f.url {
            dopts.cookie_header = self.cookie_header_for(url);
        }
        match f.protocol.as_str() {
            "m3u8" => {
                let url = f
                    .manifest_url
                    .clone()
                    .or_else(|| f.url.clone())
                    .ok_or_else(|| {
                        anyhow::anyhow!("HLS format {} has no manifest URL", f.format_id)
                    })?;
                download_hls(&self.http, &url, dest, &dopts).await?;
            }
            "mhtml" => {
                let urls: Vec<String> = f.fragments.iter().map(|fr| fr.url.clone()).collect();
                if urls.is_empty() {
                    if let Some(u) = &f.url {
                        download_http(&self.http, u, dest, &dopts).await?;
                    } else {
                        bail!("storyboard format {} has no fragments", f.format_id);
                    }
                } else {
                    download_mhtml(&self.http, &urls, dest, &dopts).await?;
                }
            }
            "http_dash_segments" => {
                download_dash_fragments(&self.http, f, dest, &dopts).await?;
            }
            _ => {
                if !f.fragments.is_empty() && f.url.is_none() {
                    download_dash_fragments(&self.http, f, dest, &dopts).await?;
                } else {
                    let url = f
                        .url
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("format {} has no URL", f.format_id))?;
                    download_http(&self.http, &url, dest, &dopts).await?;
                }
            }
        }
        Ok(())
    }

    fn archive_matches(&self, info: &Info) -> bool {
        archive_matches_set(&self.archive, &self.legacy_youtube_ids, info)
    }

    async fn record_archive(&self, info: &Info) {
        if let Some(path) = &self.opts.download_archive {
            use tokio::io::AsyncWriteExt;
            if let Ok(mut file) = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .await
            {
                let _ = file
                    .write_all(format!("{}\n", archive_key(info)).as_bytes())
                    .await;
            }
        }
    }

    fn evaluate_filters(&self, info: &Info) -> (bool, String) {
        if self.opts.no_match_filters {
            return (true, String::new());
        }
        // simple upstream-like filters
        if let Some(max) = self.opts.max_duration {
            if let Some(d) = info.duration {
                if d > max {
                    return (false, "Duration too long".to_string());
                }
            }
        }
        if let Some(min) = self.opts.min_duration {
            if let Some(d) = info.duration {
                if d < min {
                    return (false, "Duration too short".to_string());
                }
            }
        }
        if let Some(max) = self.opts.max_views {
            if let Some(v) = info.view_count {
                if v > max {
                    return (false, "Too many views".to_string());
                }
            }
        }
        if let Some(min) = self.opts.min_views {
            if let Some(v) = info.view_count {
                if v < min {
                    return (false, "Too few views".to_string());
                }
            }
        }
        if let Some(limit) = self.opts.age_limit {
            if info.age_limit.unwrap_or(0) > limit {
                return (false, "Age restricted".to_string());
            }
        }
        if let (Some(after), Some(ud)) = (&self.opts.dateafter, &info.upload_date) {
            if ud.as_str() < after.as_str() {
                return (false, "Too old".to_string());
            }
        }
        if let (Some(before), Some(ud)) = (&self.opts.datebefore, &info.upload_date) {
            if ud.as_str() > before.as_str() {
                return (false, "Too new".to_string());
            }
        }
        if let Some(re) = &self.opts.match_title {
            let title = info.title.clone().unwrap_or_default();
            if !regex_match(re, &title) {
                return (false, "Title does not match".to_string());
            }
        }
        if let Some(re) = &self.opts.reject_title {
            let title = info.title.clone().unwrap_or_default();
            if regex_match(re, &title) {
                return (false, "Title rejected".to_string());
            }
        }
        let value = info.to_json();
        for spec in self
            .opts
            .match_filters
            .iter()
            .chain(self.opts.break_match_filters.iter())
        {
            match eval_match_filter(spec, &value) {
                Ok(true) => {}
                Ok(false) => return (false, format!("match filter \"{spec}\" failed")),
                Err(e) => return (false, e.to_string()),
            }
        }
        (true, String::new())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum PrintStage {
    Before,
    AfterDl,
}

#[derive(Debug, Clone)]
struct SelectedSub {
    lang: String,
    format: SubtitleFormat,
}

async fn append_line_to_file(path: &Path, line: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    if let Some(par) = path.parent() {
        if !par.as_os_str().is_empty() {
            tokio::fs::create_dir_all(par).await.ok();
        }
    }
    let mut f = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    f.write_all(line.as_bytes()).await?;
    f.write_all(b"\n").await?;
    Ok(())
}

async fn run_shell(cmd: &str) -> Result<()> {
    let status = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(cmd)
        .status()
        .await?;
    if !status.success() {
        eprintln!("WARNING: --exec command exited with {}", status);
    }
    Ok(())
}

fn format_spec(opts: &Opts) -> String {
    if opts.format.is_empty() {
        DEFAULT_FORMAT_SPEC.to_string()
    } else {
        opts.format.join(",")
    }
}

fn final_ext_for(sel: &SelectedFormat, opts: &Opts, _info: &Info) -> String {
    if opts.extract_audio {
        let audio_fmt = opts
            .audio_format
            .clone()
            .unwrap_or_else(|| "best".to_string());
        return ffmpeg::audio_ext_for_format(&audio_fmt, &primary_audio_ext(sel));
    }
    let media_ext = if sel.is_merge() {
        ffmpeg::merge_ext_for(sel, opts.merge_output_format.as_deref())
    } else {
        sel.primary().ext.clone()
    };
    if let Some(t) = remux_target_for(&media_ext, &opts.recode_video) {
        return t;
    }
    if let Some(t) = remux_target_for(&media_ext, &opts.remux_video) {
        return t;
    }
    media_ext
}

fn primary_audio_ext(sel: &SelectedFormat) -> String {
    // prefer the audio part's ext; else primary
    if sel.is_merge() {
        for f in sel.formats() {
            if f.has_audio() && !f.has_video() {
                return f.ext.clone();
            }
        }
    }
    sel.primary().ext.clone()
}

fn remux_target_for(src_ext: &str, rules: &[String]) -> Option<String> {
    if rules.is_empty() {
        return None;
    }
    let joined = rules.join("/");
    // alternatives split by '/', each may be "from>to" or plain target
    let alts: Vec<&str> = joined
        .split('/')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    for alt in &alts {
        if let Some((from, to)) = alt.split_once('>') {
            if from.trim() == "*" || from.trim() == src_ext {
                return Some(to.trim().to_string());
            }
        }
    }
    for alt in &alts {
        if !alt.contains('>') {
            if alt.trim() == src_ext {
                return None; // already in target container
            }
            return Some(alt.trim().to_string());
        }
    }
    None
}

fn flatten_cats(v: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in v {
        for part in item.split(',') {
            let p = part.trim();
            if !p.is_empty() {
                out.push(p.to_string());
            }
        }
    }
    out
}

fn select_playlist_indices(opts: &Opts, total: usize) -> Vec<usize> {
    let mut idxs: Vec<usize> = (0..total).collect();
    if let Some(spec) = &opts.playlist_items {
        let specs = parse_playlist_items(spec);
        if !specs.is_empty() {
            idxs.retain(|&i| specs.iter().any(|s| s.matches(i + 1, total)));
        }
    }
    let start = opts.playlist_start.unwrap_or(1);
    let end = opts.playlist_end;
    idxs.retain(|&i| {
        let n = i + 1;
        n >= start && end.map(|e| n <= e).unwrap_or(true)
    });
    idxs
}

fn sub_lang_patterns(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for a in args {
        for p in a.split(',') {
            let t = p.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
        }
    }
    if out.is_empty() {
        vec!["en".to_string()]
    } else {
        out
    }
}

fn sub_format_prefs(args: &[String]) -> Vec<String> {
    if args.is_empty() {
        return vec!["best".to_string()];
    }
    let first = &args[0];
    first.split('/').map(|s| s.trim().to_string()).collect()
}

fn collect_subs(
    map: &crate::model::SubtitleMap,
    patterns: &[String],
    prefs: &[String],
    out: &mut Vec<SelectedSub>,
) {
    let includes_all = patterns.iter().any(|p| p == "all");
    let excludes: Vec<&String> = patterns.iter().filter(|p| p.starts_with('-')).collect();
    for (lang, formats) in map {
        let excluded = excludes.iter().any(|p| lang_matches(&p[1..], lang));
        if excluded {
            continue;
        }
        if !includes_all
            && !patterns
                .iter()
                .filter(|p| !p.starts_with('-'))
                .any(|p| lang_matches(p, lang))
        {
            continue;
        }
        if let Some(fmt) = choose_sub_format(formats, prefs) {
            out.push(SelectedSub {
                lang: lang.clone(),
                format: fmt.clone(),
            });
        }
    }
}

fn lang_matches(pattern: &str, lang: &str) -> bool {
    if pattern == "all" || pattern == "*" {
        return true;
    }
    let anchored = format!("^{pattern}");
    match regex::Regex::new(&anchored) {
        Ok(re) => re.is_match(lang),
        Err(_) => lang == pattern,
    }
}

fn choose_sub_format<'a>(
    formats: &'a [SubtitleFormat],
    prefs: &[String],
) -> Option<&'a SubtitleFormat> {
    for pref in prefs {
        if pref == "best" {
            if let Some(f) = formats.iter().find(|f| f.ext == "vtt") {
                return Some(f);
            }
            return formats.last();
        }
        if let Some(f) = formats.iter().find(|f| f.ext == *pref) {
            return Some(f);
        }
    }
    None
}

fn sub_with_fmt(url: &str, fmt: &str) -> String {
    crate::extractor::player::replace_query_param(url, "fmt", fmt)
        .replace("&fmt=", &format!("&fmt={fmt}&x="))
        .replace(&format!("&fmt={fmt}&x="), &format!("&fmt={fmt}"))
}

fn path_without_ext(p: &Path) -> PathBuf {
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    match p.parent() {
        Some(par) if !par.as_os_str().is_empty() => par.join(stem),
        _ => PathBuf::from(stem),
    }
}

fn with_suffix(stem_path: &Path, suffix: &str) -> PathBuf {
    let mut s = stem_path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn thumb_sidecar_path(primary: &Path, ext: &str, convert: Option<&str>) -> PathBuf {
    let final_ext = convert.unwrap_or(ext);
    let stem = path_without_ext(primary);
    with_suffix(&stem, &format!(".{final_ext}"))
}

fn ext_of(p: &Path) -> String {
    p.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_string()
}

fn stage_path(current: &Path, stage: &str, ext: &str) -> PathBuf {
    let stem = path_without_ext(current);
    with_suffix(&stem, &format!(".yt-stage-{stage}.{ext}"))
}

fn insert_before_ext(rendered: &str, insert: &str) -> String {
    // insert before the last '.' in the last path component
    let slash = rendered.rfind('/').map(|i| i + 1).unwrap_or(0);
    match rendered[slash..].rfind('.') {
        Some(pos) => {
            let idx = slash + pos;
            format!("{}{}{}", &rendered[..idx], insert, &rendered[idx..])
        }
        None => format!("{rendered}{insert}"),
    }
}

pub fn sanitize_path_template(rendered: &str, restrict: bool) -> String {
    let absolute = rendered.starts_with('/');
    let mut parts = Vec::new();
    for comp in rendered.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        let c = outtmpl::sanitize_filename(comp, restrict);
        parts.push(c);
    }
    if parts.is_empty() {
        return "_".to_string();
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

fn strip_exec_when(raw: &str) -> String {
    for when in [
        "after_move:",
        "before_dl:",
        "after_dl:",
        "video:",
        "infojson:",
        "filename:",
        "thumbnail:",
        "description:",
        "subtitles:",
    ] {
        if let Some(rest) = raw.strip_prefix(when) {
            return rest.to_string();
        }
    }
    raw.to_string()
}

fn render_print_template(tmpl: &str, value: &Value, na: &str) -> String {
    if tmpl.contains("%(") {
        outtmpl::render(tmpl, value, na).unwrap_or_else(|_| na.to_string())
    } else {
        // bare field name (possibly dotted, e.g. "title" or "formats.0.id";
        // also support literal fallback: if the word contains spaces it is
        // treated as a literal string by upstream only when not a field -
        // we follow upstream: unknown field -> NA)
        outtmpl::render(&format!("%({tmpl})s"), value, na).unwrap_or_else(|_| na.to_string())
    }
}

async fn download_dash_fragments(
    client: &reqwest::Client,
    f: &Format,
    dest: &Path,
    opts: &DownloadOpts,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    if let Some(par) = dest.parent() {
        if !par.as_os_str().is_empty() {
            tokio::fs::create_dir_all(par).await.ok();
        }
    }
    let mut file = tokio::fs::File::create(dest).await?;
    for frag in &f.fragments {
        let cookie = opts.cookie_header.clone();
        let data = fetch_bytes(
            client,
            &frag.url,
            &opts.headers,
            cookie.as_deref(),
            opts.fragment_retries,
        )
        .await?;
        file.write_all(&data).await?;
    }
    file.flush().await?;
    Ok(())
}

pub fn vtt_to_srt(vtt: &str) -> String {
    // WebVTT -> SubRip. WEBVTT/NOTE/Kind/Language headers are dropped;
    // cue identifier lines are regenerated as sequential numbers.
    struct CueState {
        idx: usize,
        timing: Option<String>,
        text: Vec<String>,
    }
    impl CueState {
        fn flush(&mut self, out: &mut String) {
            if self.text.is_empty() {
                self.timing = None;
                return;
            }
            if let Some(t) = self.timing.take() {
                out.push_str(&format!("{}\n{t}\n", self.idx));
                self.idx += 1;
                for line in &self.text {
                    out.push_str(&strip_vtt_tags(line));
                    out.push('\n');
                }
                out.push('\n');
            }
            self.text.clear();
        }
    }
    let mut out = String::new();
    let mut state = CueState {
        idx: 1,
        timing: None,
        text: Vec::new(),
    };
    let mut in_cue = false;
    for raw_line in vtt.lines() {
        let line = raw_line.trim_end();
        if line.is_empty() {
            state.flush(&mut out);
            in_cue = false;
            continue;
        }
        if line.starts_with("WEBVTT")
            || line.starts_with("NOTE")
            || line.starts_with("Kind:")
            || line.starts_with("Language:")
            || line.starts_with("X-TIMESTAMP-MAP")
        {
            continue;
        }
        if line.contains("-->") {
            state.flush(&mut out);
            state.timing = Some(convert_timing(line));
            in_cue = true;
            continue;
        }
        if in_cue {
            state.text.push(line.to_string());
        }
        // identifier line before timing is ignored
    }
    state.flush(&mut out);
    out
}

fn convert_timing(line: &str) -> String {
    let parts: Vec<&str> = line.split("-->").collect();
    if parts.len() != 2 {
        return line.to_string();
    }
    let conv = |t: &str| -> String {
        let t = t.trim().split(' ').next().unwrap_or(t.trim());
        // hh:mm:ss.mmm or mm:ss.mmm -> comma millis
        if let Some((base, ms)) = t.rsplit_once('.') {
            format!("{base},{ms}")
        } else {
            format!("{t},000")
        }
    };
    format!("{} --> {}", conv(parts[0]), conv(parts[1]))
}

fn strip_vtt_tags(s: &str) -> String {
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
    out
}

pub fn regex_match(pattern: &str, text: &str) -> bool {
    match regex::Regex::new(pattern) {
        Ok(re) => re.is_match(text),
        Err(_) => false,
    }
}

pub fn eval_match_filter(spec: &str, info: &Value) -> Result<bool> {
    // conditions joined by '&' (all must hold); '?' force-prefix is stripped
    for cond_raw in spec.split('&') {
        let cond = cond_raw.trim().trim_start_matches('?');
        if cond.is_empty() {
            continue;
        }
        if !eval_condition(cond, info)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn eval_condition(cond: &str, info: &Value) -> Result<bool> {
    // operators, longest first
    const OPS: &[&str] = &["!~=", "!=", "<=", ">=", "~=", "=", "<", ">", "*="];
    for op in OPS.iter().copied() {
        if let Some(pos) = find_op(cond, op) {
            let field = cond[..pos].trim();
            let mut value = cond[pos + op.len()..].trim();
            if op == "~=" || op == "!~=" {
                // value may be /regex/ or /regex/i
                let re_str = value.trim_start_matches('/');
                let re_str = re_str
                    .trim_end_matches('/')
                    .trim_end_matches(|c| c == '/' || c == 'i' && re_str.len() > 1);
                let _ = re_str;
                value = value.trim();
            }
            let field_val = lookup_field(info, field);
            return Ok(match op {
                "=" => field_eq(&field_val, value),
                "!=" => !field_eq(&field_val, value),
                "<" | "<=" | ">" | ">=" => field_cmp(&field_val, value, op),
                "~=" => {
                    let text = field_to_string(&field_val);
                    let pat = value.trim().trim_start_matches('/').trim_end_matches('/');
                    regex_match(pat, &text)
                }
                "!~=" => {
                    let text = field_to_string(&field_val);
                    let pat = value.trim().trim_start_matches('/').trim_end_matches('/');
                    !regex_match(pat, &text)
                }
                "*=" => field_to_string(&field_val).contains(value.trim().trim_matches('/')),
                _ => false,
            });
        }
    }
    // bare field: existence / truthiness; leading '!' negates
    if let Some(field) = cond.strip_prefix('!') {
        let v = lookup_field(info, field.trim());
        return Ok(v.is_none() || v == Some(Value::Null) || v == Some(Value::Bool(false)));
    }
    let v = lookup_field(info, cond);
    Ok(!(v.is_none() || v == Some(Value::Null) || v == Some(Value::Bool(false))))
}

fn find_op(s: &str, op: &str) -> Option<usize> {
    // find op not inside /regex/ value crudely: first occurrence
    s.find(op)
}

fn lookup_field(info: &Value, field: &str) -> Option<Value> {
    let mut cur = info.clone();
    for part in field.split('.') {
        match cur {
            Value::Object(mut m) => {
                cur = m.remove(part)?;
            }
            Value::Array(arr) => {
                let idx: usize = part.parse().ok()?;
                cur = arr.into_iter().nth(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn field_to_string(v: &Option<Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| match x {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(","),
        _ => String::new(),
    }
}

fn field_eq(v: &Option<Value>, target: &str) -> bool {
    let target = target.trim().trim_matches('/');
    match v {
        Some(Value::Number(n)) => {
            if let Ok(t) = target.parse::<f64>() {
                n.as_f64()
                    .map(|x| (x - t).abs() < f64::EPSILON)
                    .unwrap_or(false)
            } else {
                n.to_string() == target
            }
        }
        Some(Value::Bool(b)) => {
            target.eq_ignore_ascii_case(&b.to_string())
                || (target == "true" && *b)
                || (target == "false" && !*b)
        }
        _ => field_to_string(v) == target,
    }
}

fn field_cmp(v: &Option<Value>, target: &str, op: &str) -> bool {
    let target = target.trim();
    let num = match v {
        Some(Value::Number(n)) => n.as_f64(),
        _ => field_to_string(v).parse::<f64>().ok(),
    };
    if let (Some(a), Ok(b)) = (num, target.parse::<f64>()) {
        return match op {
            "<" => a < b,
            "<=" => a <= b,
            ">" => a > b,
            ">=" => a >= b,
            _ => false,
        };
    }
    let s = field_to_string(v);
    match op {
        "<" => s.as_str() < target,
        "<=" => s.as_str() <= target,
        ">" => s.as_str() > target,
        ">=" => s.as_str() >= target,
        _ => false,
    }
}

fn print_format_table(info: &Info) {
    println!("[info] Available formats for {}:", info.id);
    println!(
        "{:<8} {:<6} {:<12} {:<5}| {:<10} {:<8}| {:<14} {:<8} {:<14} {:<8} {:<6} {:<10}| FORMAT NOTE",
        "ID",
        "EXT",
        "RESOLUTION",
        "FPS",
        "FILESIZE",
        "TBR",
        "VCODEC",
        "VBR",
        "ACODEC",
        "ABR",
        "ASR",
        "PROTO",
    );
    let mut fmts = info.formats.clone();
    fmts.sort_by_key(format_select::rank_key);
    for f in &fmts {
        let filesize = match f.filesize.or(f.filesize_approx) {
            Some(s) => human_size(s),
            None => "unknown".to_string(),
        };
        let format_note = f.format_note.clone().unwrap_or_default();
        println!(
            "{:<8} {:<6} {:<12} {:<5}| {:<10} {:<8}| {:<14} {:<8} {:<14} {:<8} {:<6} {:<10}| {}",
            f.format_id,
            f.ext,
            f.resolution.clone().unwrap_or_else(|| f.resolution_str()),
            f.fps
                .map(|x| (x.round() as i64).to_string())
                .unwrap_or_default(),
            filesize,
            f.tbr.map(|x| format!("{x:.0}k")).unwrap_or_default(),
            f.vcodec,
            f.vbr.map(|x| format!("{x:.0}k")).unwrap_or_default(),
            f.acodec,
            f.abr.map(|x| format!("{x:.0}k")).unwrap_or_default(),
            f.asr.map(|x| x.to_string()).unwrap_or_default(),
            f.protocol,
            format_note,
        );
    }
}

fn human_size(n: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n}B")
    } else {
        format!("{v:.2}{}", UNITS[i])
    }
}

fn print_subs_table(info: &Info) {
    println!("[info] Available subtitles for {}:", info.id);
    println!("{:<20} {:<10} {:<30}", "Language", "Kind", "Formats");
    let print_map = |map: &crate::model::SubtitleMap, kind: &str| {
        for (lang, formats) in map {
            let exts: Vec<&str> = formats.iter().map(|f| f.ext.as_str()).collect();
            println!("{:<20} {:<10} {:<30}", lang, kind, exts.join(", "));
        }
    };
    print_map(&info.subtitles, "manual");
    print_map(&info.automatic_captions, "auto");
    if info.subtitles.is_empty() && info.automatic_captions.is_empty() {
        println!("There are no subtitles for the requested languages");
    }
}

fn print_thumbnails_table(info: &Info) {
    println!("[info] Available thumbnails for {}:", info.id);
    println!("{:<6} {:<14} URL", "ID", "RESOLUTION");
    for (i, t) in info.thumbnails.iter().enumerate() {
        println!(
            "{:<6} {:<14} {}",
            t.id.clone().unwrap_or_else(|| i.to_string()),
            t.resolution.clone().unwrap_or_else(|| format!(
                "{}x{}",
                t.width.unwrap_or(0),
                t.height.unwrap_or(0)
            )),
            t.url
        );
    }
}

#[allow(dead_code)]
fn _unused(_: Info) {
    let _ = format_duration_string(0.0);
    let _ = json!(null);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vtt_srt() {
        let vtt = "WEBVTT\nKind: captions\nLanguage: en\n\n00:00:01.360 --> 00:00:03.040\nHello <c>world</c>\nsecond line\n\n00:00:04.000 --> 00:00:05.500\nBye\n";
        let srt = vtt_to_srt(vtt);
        assert!(
            srt.contains("1\n00:00:01,360 --> 00:00:03,040\nHello world\nsecond line\n"),
            "got:\n{srt}"
        );
        assert!(srt.contains("Bye"));
    }

    #[test]
    fn match_filters_basic() {
        let info = json!({"title": "Hello Cats", "duration": 42, "view_count": 1000});
        assert!(eval_match_filter("duration < 60", &info).unwrap());
        assert!(!eval_match_filter("duration > 60", &info).unwrap());
        assert!(eval_match_filter("title ~= /Cats/", &info).unwrap());
        assert!(eval_match_filter("title & duration >= 42", &info).unwrap());
        assert!(!eval_match_filter("!title", &info).unwrap());
        assert!(eval_match_filter("!missing", &info).unwrap());
    }

    #[test]
    fn sanitize_absolute_path_preserved() {
        assert_eq!(
            sanitize_path_template("/tmp/a b/f.mp4", false),
            "/tmp/a b/f.mp4"
        );
        assert_eq!(sanitize_path_template("rel/f.mp4", false), "rel/f.mp4");
    }

    #[test]
    fn sanitize_path() {
        assert_eq!(sanitize_path_template("a/b/c.mp4", false), "a/b/c.mp4");
        assert_eq!(sanitize_path_template("../evil.mp4", false), "_/evil.mp4");
    }
}
