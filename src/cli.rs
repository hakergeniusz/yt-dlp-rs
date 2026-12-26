//! Command-line interface definition (clap). Option names/shorts follow
//! upstream yt-dlp where they exist; a few conveniences are added
//! (`--player-client`, singular `--js-runtime`) and documented in README.

use clap::Parser;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "yt-dlp-rs",
    version,
    about = "Download YouTube videos, in Rust. A standalone, YouTube-only tool in the spirit of yt-dlp.",
    args_override_self = true,
    disable_help_subcommand = true
)]
pub struct Opts {
    /// URL(s) to download: YouTube, Twitter/X, Reddit, Instagram or Pinterest.
    #[arg(value_name = "URL")]
    pub urls: Vec<String>,

    // ------------------------------------------------------------ general
    /// Update this program to the latest version (not applicable: this is a
    /// standalone binary - update via `cargo install` / git pull).
    #[arg(short = 'U', long)]
    pub update: bool,
    /// Continue on error (for playlist entries and multiple URLs).
    #[arg(short = 'i', long)]
    pub ignore_errors: bool,
    /// Do not fail when an info dict has no downloadable formats.
    #[arg(long)]
    pub ignore_no_formats_error: bool,
    /// Abort on first error even for playlist entries.
    #[arg(long)]
    pub abort_on_error: bool,
    /// Read URLs from a batch file ("-" for stdin). Repeatable.
    #[arg(short = 'a', long, value_name = "FILE")]
    pub batch_file: Vec<String>,
    /// Do not read any configuration file.
    #[arg(long)]
    pub ignore_config: bool,
    /// Location of the configuration file.
    #[arg(long, value_name = "FILE")]
    pub config_location: Option<String>,
    /// Activate verbose debugging output.
    #[arg(short = 'v', long, action = clap::ArgAction::Count)]
    pub verbose: u8,
    /// Activate quiet mode (only output JSON/prints and errors).
    #[arg(short = 'q', long)]
    pub quiet: bool,
    /// Suppress warnings.
    #[arg(long)]
    pub no_warnings: bool,
    /// Do not use cache (no-op: this tool keeps almost no cache).
    #[arg(long)]
    pub no_cache_dir: bool,
    /// Redirect cache dir (accepted for compatibility; solver scripts are
    /// not cached across runs in v0.1).
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<String>,

    // ------------------------------------------------------------ network
    /// Force use of IPv4.
    #[arg(short = '4', long)]
    pub force_ipv4: bool,
    /// Force use of IPv6.
    #[arg(short = '6', long)]
    pub force_ipv6: bool,
    /// Force a proxy URL (http/https/socks5). Repeatable: first wins later.
    #[arg(long, value_name = "URL")]
    pub proxy: Option<String>,
    /// Local IP address to bind outgoing connections to.
    #[arg(long, value_name = "IP")]
    pub source_address: Option<String>,
    /// Never verify SSL certificates.
    #[arg(long)]
    pub no_check_certificates: bool,
    /// User-Agent header for HTTP requests.
    #[arg(long, value_name = "UA")]
    pub user_agent: Option<String>,
    /// Additional HTTP header, e.g. "Accept-Language: en".
    #[arg(long = "add-header", value_name = "HEADER")]
    pub add_header: Vec<String>,
    /// Impersonate browser (accepted; TLS impersonation is not implemented).
    #[arg(long, value_name = "TARGET")]
    pub impersonate: Vec<String>,

    // ------------------------------------------------------------ downloader
    /// Maximum download rate, e.g. 50K, 4.2M, 1G (bytes/sec).
    #[arg(short = 'r', long, value_name = "RATE")]
    pub limit_rate: Option<String>,
    /// Number of file download retries (or "infinite").
    #[arg(short = 'R', long, value_name = "RETRIES")]
    pub retries: Option<String>,
    /// Number of fragment download retries.
    #[arg(long, value_name = "RETRIES")]
    pub fragment_retries: Option<String>,
    /// Chunk size for HTTP range requests, e.g. 10M (accepted for
    /// compatibility; ranged downloads use bounded 10 MiB chunks).
    #[arg(long, value_name = "SIZE")]
    pub http_chunk_size: Option<String>,
    /// Number of retries for accessing files (no-op, accepted).
    #[arg(long, value_name = "RETRIES")]
    pub file_access_retries: Option<String>,
    /// Resume partially downloaded files (default).
    #[arg(short = 'c', long)]
    pub continue_flag: bool,
    /// Do not resume partially downloaded files.
    #[arg(long)]
    pub no_continue: bool,
    /// Do not overwrite any files.
    #[arg(short = 'w', long)]
    pub no_overwrites: bool,
    /// Overwrite all files (implies --no-continue).
    #[arg(long)]
    pub force_overwrites: bool,
    /// Keep the intermediate video file after merging/extraction.
    #[arg(long)]
    pub keep_video: bool,
    /// Download multiple fragments concurrently (accepted; fragments are
    /// downloaded sequentially in v0.1).
    #[arg(short = 'N', long, value_name = "COUNT")]
    pub concurrent_fragments: Option<String>,
    /// Limit downloads to sections of the video, e.g. "*10-20" or "5-10,20-30".
    #[arg(long = "download-sections", value_name = "RANGE")]
    pub download_sections: Vec<String>,
    /// Number of downloads to perform (0 = unlimited).
    #[arg(long, value_name = "NUMBER")]
    pub max_downloads: Option<usize>,

    // ------------------------------------------------------------ filesystem
    /// Output path template. See README for the template syntax.
    #[arg(short = 'o', long, value_name = "TEMPLATE")]
    pub output: Vec<String>,
    /// Output template (alias position of `-o` in newer upstream,
    /// `--output-na-placeholder` below is separate).
    /// Directory to place files in, optionally `TYPE:PATH` (home/temp).
    #[arg(short = 'P', long, value_name = "PATH")]
    pub paths: Vec<String>,
    /// Placeholder for unavailable output-template fields (default "NA").
    #[arg(long, value_name = "TEXT")]
    pub output_na_placeholder: Option<String>,
    /// Restrict filenames to ASCII letters, digits, "_-.".
    #[arg(long)]
    pub restrict_filenames: bool,
    /// Allow Unicode, "&", spaces in filenames (default).
    #[arg(long)]
    pub no_restrict_filenames: bool,
    /// Truncate filenames to this many characters (0 = no limit).
    #[arg(long, value_name = "COUNT")]
    pub trim_file_names: Option<usize>,

    // ------------------------------------------------------------ video format
    /// Video format selection. Default: bestvideo*+bestaudio/best.
    #[arg(short = 'f', long, value_name = "FORMAT")]
    pub format: Vec<String>,
    /// Sort the formats by the fields given (accepted; v0.1 uses upstream's
    /// default ordering unless `--format-sort` names a single field we can
    /// honour exactly - see README).
    #[arg(short = 'S', long, value_name = "SORTORDER")]
    pub format_sort: Vec<String>,
    /// Use the user-specified format sort order strictly.
    #[arg(long)]
    pub format_sort_force: bool,
    /// Container(s) to prefer when merging, e.g. "mp4/mkv".
    #[arg(long, value_name = "FORMAT")]
    pub merge_output_format: Option<String>,
    /// List available formats of each video.
    #[arg(short = 'F', long)]
    pub list_formats: bool,
    /// Include formats that have no direct URL (SABR/cipher-only) in listings.
    #[arg(long)]
    pub allow_unplayable_formats: bool,

    // ------------------------------------------------------------ subtitles/thumbnails
    /// Write manual subtitles to disk.
    #[arg(long)]
    pub write_subs: bool,
    /// Write automatic captions to disk.
    #[arg(long, alias = "write-automatic-subs")]
    pub write_auto_subs: bool,
    /// Write all subtitles (manual + automatic).
    #[arg(long)]
    pub write_all_subs: bool,
    /// List available subtitles of each video.
    #[arg(long)]
    pub list_subs: bool,
    /// Subtitle format preference, e.g. "srt" or "ass/srt/best".
    #[arg(long, value_name = "FORMAT")]
    pub sub_format: Vec<String>,
    /// Languages of subtitles to download (regex patterns or "all").
    #[arg(long, value_name = "LANGS")]
    pub sub_langs: Vec<String>,
    /// Convert subtitles to FORMAT after downloading.
    #[arg(long, value_name = "FORMAT")]
    pub convert_subs: Option<String>,
    /// Write thumbnail image to disk.
    #[arg(long)]
    pub write_thumbnail: bool,
    /// List available thumbnails of each video.
    #[arg(long)]
    pub list_thumbnails: bool,
    /// Convert thumbnails to FORMAT (jpg/png/webp) after downloading.
    #[arg(long, value_name = "FORMAT")]
    pub convert_thumbnails: Option<String>,

    // ------------------------------------------------------------ simulation/printing
    /// Do not download; only simulate printing/listing.
    #[arg(short = 's', long)]
    pub simulate: bool,
    /// Download even when printing/listing would imply simulation.
    #[arg(long)]
    pub no_simulate: bool,
    /// Skip downloading but write all requested sidecar files.
    #[arg(long)]
    pub skip_download: bool,
    /// Print the given field/template to stdout ([WHEN:]TEMPLATE).
    /// Repeatable. Implies --quiet and (usually) --simulate.
    #[arg(short = 'O', long = "print", value_name = "TEMPLATE")]
    pub print: Vec<String>,
    /// Print template to a file ([WHEN:]TEMPLATE FILE).
    #[arg(long = "print-to-file", value_name = "TEMPLATE", num_args = 2)]
    pub print_to_file: Vec<String>,
    /// Quietly print the info JSON for each video.
    #[arg(short = 'j', long = "dump-json")]
    pub dump_json: bool,
    /// Quietly print the info JSON for the whole URL (incl. playlists).
    #[arg(short = 'J', long = "dump-single-json")]
    pub dump_single_json: bool,
    /// Print the direct media URL(s) of the selected format(s).
    #[arg(short = 'g', long = "get-url")]
    pub get_url: bool,
    /// Print the video title.
    #[arg(short = 'e', long = "get-title")]
    pub get_title: bool,
    /// Print the video id.
    #[arg(long)]
    pub get_id: bool,
    /// Print the video duration in seconds.
    #[arg(long)]
    pub get_duration: bool,
    /// Print the output filename.
    #[arg(long)]
    pub get_filename: bool,
    /// Do not print a progress bar (to stderr).
    #[arg(long)]
    pub no_progress: bool,
    /// Print progress (accepted for compatibility; enabled by default unless
    /// --no-progress or --quiet is set).
    #[arg(long)]
    pub progress: bool,
    /// Minimum interval in seconds between progress updates.
    #[arg(long, value_name = "SECONDS")]
    pub progress_delta: Option<f64>,
    /// Custom progress line template, e.g.
    /// "download:[dl] %(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s".
    /// Rendered to stdout when set, matching upstream's --progress-template.
    #[arg(long, value_name = "TEMPLATE")]
    pub progress_template: Vec<String>,
    /// Print progress on a new line each update (accepted; indicatif default).
    #[arg(long)]
    pub newline: bool,

    // ------------------------------------------------------------ post-processing
    /// Convert video files to audio-only files.
    #[arg(short = 'x', long)]
    pub extract_audio: bool,
    /// Audio format when converting: best(def)/aac/alac/flac/m4a/mp3/opus/vorbis/wav.
    #[arg(long, value_name = "FORMAT")]
    pub audio_format: Option<String>,
    /// Audio quality for ffmpeg conversion: 0-10 (VBR) or a bitrate like 128K.
    #[arg(long, value_name = "QUALITY")]
    pub audio_quality: Option<String>,
    /// Remux video into another container after download.
    #[arg(long, value_name = "FORMAT")]
    pub remux_video: Vec<String>,
    /// Re-encode video into another format after download.
    #[arg(long, value_name = "FORMAT")]
    pub recode_video: Vec<String>,
    /// Embed thumbnail as cover art.
    #[arg(long)]
    pub embed_thumbnail: bool,
    /// Embed metadata (title/artist/...) into the file.
    #[arg(long, alias = "add-metadata")]
    pub embed_metadata: bool,
    /// Embed subtitles into the file.
    #[arg(long)]
    pub embed_subs: bool,
    /// Embed chapters (requires metadata; implied by SponsorBlock marking).
    #[arg(long)]
    pub embed_chapters: bool,
    /// SponsorBlock categories to mark as chapters.
    #[arg(long, value_name = "CATS")]
    pub sponsorblock_mark: Vec<String>,
    /// SponsorBlock categories to remove.
    #[arg(long, value_name = "CATS")]
    pub sponsorblock_remove: Vec<String>,
    /// SponsorBlock chapter title template ([default]).
    #[arg(long, value_name = "TEMPLATE")]
    pub sponsorblock_chapter_title: Option<String>,
    /// SponsorBlock API location (default https://sponsor.ajay.app).
    #[arg(long, value_name = "URL")]
    pub sponsorblock_api: Option<String>,
    /// Disable SponsorBlock handling.
    #[arg(long)]
    pub no_sponsorblock: bool,
    /// Execute command after processing: placeholders {} and %(..)s templates.
    #[arg(long, value_name = "CMD")]
    pub exec: Vec<String>,
    /// Arguments forwarded to postprocessors (e.g. "Merger:-c:v copy").
    /// Accepted and applied only to the merger's codec args in v0.1.
    #[arg(long, value_name = "NAME:ARGS")]
    pub postprocessor_args: Vec<String>,
    /// Location of the ffmpeg binary to use for merging/postprocessing.
    /// Point this at any ffmpeg-compatible binary; the default backend
    /// shells out to it. (`YTDLPRS_FFMPEG` env var works too.)
    #[arg(long, value_name = "PATH")]
    pub ffmpeg_location: Option<String>,

    // ------------------------------------------------------------ info files
    /// Write video metadata to a .info.json file.
    #[arg(long)]
    pub write_info_json: bool,
    /// Write video description to a .description file.
    #[arg(long)]
    pub write_description: bool,
    /// Load info dict from JSON file (made with --write-info-json) instead of extracting.
    #[arg(long, value_name = "FILE")]
    pub load_info_json: Vec<String>,

    // ------------------------------------------------------------ playlist
    /// Download only the video even if the URL refers to a playlist.
    #[arg(long)]
    pub no_playlist: bool,
    /// Download the playlist if the URL refers to a video and a playlist.
    #[arg(long)]
    pub yes_playlist: bool,
    /// Do not extract playlist entries fully up-front (lazy per-entry).
    #[arg(long)]
    pub flat_playlist: bool,
    /// Fully extract playlist entries (default for downloads).
    #[arg(long)]
    pub no_flat_playlist: bool,
    /// Process entries lazily (accepted, default behaviour).
    #[arg(long)]
    pub lazy_playlist: bool,
    /// Playlist item indices to download: "1,3,5-7,-2" etc.
    #[arg(long, value_name = "ITEMS")]
    pub playlist_items: Option<String>,
    /// Start playlist at numbered item (1-indexed).
    #[arg(long, value_name = "NUMBER")]
    pub playlist_start: Option<usize>,
    /// Stop playlist after numbered item (inclusive, 1-indexed).
    #[arg(long, value_name = "NUMBER")]
    pub playlist_end: Option<usize>,
    /// Stop when encountering a file that already exists.
    #[arg(long)]
    pub break_on_existing: bool,

    // ------------------------------------------------------------ filters
    /// Only download matching videos, e.g. "duration < 60 & title ~ /cat/".
    #[arg(long, value_name = "FILTER")]
    pub match_filters: Vec<String>,
    /// Like --match-filters, but break on first rejection.
    #[arg(long, value_name = "FILTER")]
    pub break_match_filters: Vec<String>,
    /// Do not apply match filters.
    #[arg(long)]
    pub no_match_filters: bool,
    /// Only download videos uploaded on/after DATE (YYYYMMDD).
    #[arg(long, value_name = "DATE")]
    pub dateafter: Option<String>,
    /// Only download videos uploaded on/before DATE (YYYYMMDD).
    #[arg(long, value_name = "DATE")]
    pub datebefore: Option<String>,
    /// Only download videos with at most this many seconds.
    #[arg(long, value_name = "SECONDS")]
    pub max_duration: Option<f64>,
    /// Only download videos at least this many seconds.
    #[arg(long, value_name = "SECONDS")]
    pub min_duration: Option<f64>,
    /// Only download videos with at most this many views.
    #[arg(long, value_name = "COUNT")]
    pub max_views: Option<i64>,
    /// Only download videos with at least this many views.
    #[arg(long, value_name = "COUNT")]
    pub min_views: Option<i64>,
    /// Only download videos suitable for ages <= YEARS.
    #[arg(long, value_name = "YEARS")]
    pub age_limit: Option<i64>,
    /// Download only videos whose title matches REGEX.
    #[arg(long = "match-title", value_name = "REGEX")]
    pub match_title: Option<String>,
    /// Skip videos whose title matches REGEX.
    #[arg(long = "reject-title", value_name = "REGEX")]
    pub reject_title: Option<String>,
    /// File to record downloaded video IDs in (skip if listed).
    #[arg(long, value_name = "FILE")]
    pub download_archive: Option<String>,

    // ------------------------------------------------------------ authentication
    /// Login with this account ID (accepted; YouTube uses cookies instead).
    #[arg(short = 'u', long)]
    pub username: Option<String>,
    /// Account password (accepted; see --username note).
    #[arg(short = 'p', long)]
    pub password: Option<String>,
    /// Netscape cookies.txt file to read cookies from.
    #[arg(long)]
    pub cookies: Option<String>,
    /// Do not load any cookies.
    #[arg(long)]
    pub no_cookies: bool,
    /// Load cookies from browser: BROWSER[+KEYRING][:PROFILE].
    #[arg(long, value_name = "BROWSER")]
    pub cookies_from_browser: Option<String>,

    // ------------------------------------------------------------ extractor
    /// Pass extractor arguments, e.g. "youtube:player_client=ios,android_vr".
    #[arg(long, value_name = "IE_KEY:ARGS")]
    pub extractor_args: Vec<String>,
    /// InnerTube player client(s) to query, comma separated
    /// (convenience alias for youtube:player_client=...).
    #[arg(long, value_name = "CLIENTS")]
    pub player_client: Vec<String>,
    /// JavaScript runtime(s) to enable for player challenges:
    /// deno|node|bun|quickjs[:PATH]. Repeatable extension flag.
    #[arg(long = "js-runtime", value_name = "RUNTIME[:PATH]")]
    pub js_runtime_one: Vec<String>,
    /// Additional JavaScript runtimes to enable (upstream name).
    #[arg(long = "js-runtimes", value_name = "RUNTIME[:PATH]")]
    pub js_runtimes: Vec<String>,
    /// Disable JavaScript runtimes for player challenges.
    #[arg(long)]
    pub no_js_runtimes: bool,
    /// Fetch DASH manifest formats (default on in sense of direct formats;
    /// DASH manifest parsing itself is a v0.1 limitation - see PORTING.md).
    #[arg(long)]
    pub youtube_include_dash_manifest: bool,
    /// Do not fetch DASH manifest formats.
    #[arg(long)]
    pub no_youtube_include_dash_manifest: bool,
}

/// Parse a human byte size: "50K", "4.2M", "1G", plain number = bytes.
pub fn parse_bytes(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, mult) = if let Some(n) = s.strip_suffix(['K', 'k']) {
        (n, 1024f64)
    } else if let Some(n) = s.strip_suffix(['M', 'm']) {
        (n, 1024f64 * 1024.0)
    } else if let Some(n) = s.strip_suffix(['G', 'g']) {
        (n, 1024f64 * 1024.0 * 1024.0)
    } else {
        (s, 1.0)
    };
    num.trim().parse::<f64>().ok().map(|v| (v * mult) as u64)
}

/// Parse `--playlist-items` spec into a predicate over 1-based indices.
/// Supports "1", "1,3,5", "1-3", ":3" (first 3), "3:" (from 3), "-1" (last)
/// cannot be resolved without total count - handled by caller via indices.
pub fn parse_playlist_items(spec: &str) -> Vec<PlaylistItemSpec> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a, b)) = part.split_once('-') {
            // Could be a range OR a negative index "-1" (a empty)
            if a.is_empty() {
                if let Ok(n) = b.trim().parse::<i64>() {
                    out.push(PlaylistItemSpec::FromEnd(n as usize));
                }
                continue;
            }
            let start: Option<usize> = a.trim().parse().ok();
            let end: Option<usize> = if b.trim().is_empty() {
                None
            } else {
                b.trim().parse().ok()
            };
            out.push(PlaylistItemSpec::Range(start, end));
        } else if let Some(rest) = part.strip_prefix(':') {
            let end: Option<usize> = rest.trim().parse().ok();
            out.push(PlaylistItemSpec::Range(None, end));
        } else if let Ok(n) = part.parse::<usize>() {
            out.push(PlaylistItemSpec::Single(n));
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlaylistItemSpec {
    Single(usize),
    Range(Option<usize>, Option<usize>),
    /// -N: Nth from the end (needs total).
    FromEnd(usize),
}

impl PlaylistItemSpec {
    pub fn matches(&self, index1: usize, total: usize) -> bool {
        match self {
            PlaylistItemSpec::Single(n) => index1 == *n,
            PlaylistItemSpec::Range(a, b) => {
                index1 >= a.unwrap_or(1) && b.map(|e| index1 <= e).unwrap_or(true)
            }
            PlaylistItemSpec::FromEnd(n) => total >= *n && index1 == total - n + 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PrintWhen {
    BeforeDl,
    AfterDl,
    Video,
    InfoJson,
    Filename,
    Other(String),
}

pub fn parse_print_spec(s: &str) -> (PrintWhen, String) {
    const WHENS: &[(&str, PrintWhen)] = &[
        ("before_dl", PrintWhen::BeforeDl),
        ("after_dl", PrintWhen::AfterDl),
        ("after_move", PrintWhen::AfterDl),
        ("video", PrintWhen::Video),
        ("infojson", PrintWhen::InfoJson),
        ("filename", PrintWhen::Filename),
    ];
    if let Some((when_part, rest)) = s.split_once(':') {
        for (name, w) in WHENS {
            if when_part == *name {
                return (w.clone(), rest.to_string());
            }
        }
        if !when_part.contains("%(")
            && !when_part.contains(' ')
            && !when_part.is_empty()
            && !when_part.chars().any(|c| c.is_numeric())
        {
            // Unknown WHEN like "thumbnail:" - treat as timing bucket name
            // only if rest looks like a template.
            if rest.contains("%(") {
                return (PrintWhen::Other(when_part.to_string()), rest.to_string());
            }
        }
    }
    (PrintWhen::BeforeDl, s.to_string())
}

/// Parse `-P/--paths` entries: `[TYPE:]PATH` where TYPE is home/temp/pl.
pub fn parse_paths_arg(s: &str) -> (String, String) {
    if let Some((kind, rest)) = s.split_once(':') {
        if matches!(kind, "home" | "temp" | "pl") && !rest.is_empty() {
            return (kind.to_string(), rest.to_string());
        }
    }
    ("home".to_string(), s.to_string())
}

/// Parse `--download-sections` range: "*10-20", "10-20", anchor `*` = start.
pub fn parse_section(s: &str) -> Option<(f64, f64)> {
    let s = s.trim().trim_start_matches('*');
    let (a, b) = s.split_once('-')?;
    let parse = |t: &str| -> Option<f64> {
        let t = t.trim();
        // hh:mm:ss or mm:ss or plain seconds
        if t.contains(':') {
            let mut total = 0f64;
            for p in t.split(':') {
                total = total * 60.0 + p.parse::<f64>().ok()?;
            }
            Some(total)
        } else {
            t.parse().ok()
        }
    };
    Some((parse(a)?, parse(b)?))
}

pub fn resolve_bool(pos: bool, neg: bool, default: bool) -> bool {
    if neg {
        false
    } else if pos {
        true
    } else {
        default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_items() {
        assert_eq!(parse_bytes("50K"), Some(50 * 1024));
        assert_eq!(parse_bytes("4.2M"), Some((4.2 * 1024.0 * 1024.0) as u64));
        assert_eq!(parse_bytes("1000"), Some(1000));
        let specs = parse_playlist_items("1,3,5-7,:2,9:,-1");
        assert!(specs[1].matches(3, 10));
        assert!(specs[2].matches(6, 10));
        assert!(!specs[2].matches(8, 10));
        assert!(specs[3].matches(2, 10));
        assert!(specs[4].matches(10, 10));
    }

    #[test]
    fn print_when_parse() {
        assert_eq!(parse_print_spec("%(title)s").1, "%(title)s");
        let (w, t) = parse_print_spec("after_dl:%(filepath)s");
        assert_eq!(w, PrintWhen::AfterDl);
        assert_eq!(t, "%(filepath)s");
        let (w, t) = parse_print_spec("after_move:filepath");
        assert_eq!(w, PrintWhen::AfterDl);
        assert_eq!(t, "filepath");
        let (w, t) = parse_print_spec("title");
        assert_eq!(w, PrintWhen::BeforeDl);
        assert_eq!(t, "title");
    }

    #[test]
    fn sections_parse() {
        assert_eq!(parse_section("*10-20"), Some((10.0, 20.0)));
        assert_eq!(parse_section("1:30-2:00"), Some((90.0, 120.0)));
    }
}
