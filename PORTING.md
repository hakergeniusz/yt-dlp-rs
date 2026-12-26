# Porting notes - yt-dlp (YouTube slice) to Rust

Reviewer-facing companion to `PARITY-CONTRACT.md`. Records what was
ported, what was deliberately left out, and how parity was checked.

## Provenance

- Upstream `yt-dlp` was cloned into `/tmp` for behavioural study only
  (`yt_dlp/extractor/youtube/`, `YoutubeDL.py`, `options.py`). No Python
  source, JS bundles, or data files were copied into this repository.
- `nhodges/yt-dlv` was read as independent prior art (QuickJS approach,
  client merge strategy). No code was copied from it either.
- Everything in `src/` was written for this project. The double-licensed
  (MIT OR Apache-2.0) crate intentionally differs from upstream's
  Unlicense + no-AI policy.

## End state

Replacement (A): standalone Rust binary/library. The seam is the CLI and
the `-j` JSON info dict. No FFI, no language bindings, no Python at build
or runtime.

## Item correspondence (upstream -> here)

| yt-dlp | yt-dlp-rs |
|---|---|
| `YoutubeDL.process_info` pipeline | `src/app.rs` `process_video` |
| `YoutubeIE` (`_video.py`) | `src/extractor/mod.rs` + `src/extractor/player.rs` |
| `YoutubeTabIE` (`_tab.py`) | `src/extractor/tab.rs` |
| `INNERTUBE_CLIENTS` | `src/extractor/clients.rs` (own client set/versions) |
| `extractor_info` / info dict | `src/model.rs` `Info`/`Format` |
| `YoutubeDL._select_formats` + `FormatSelector` | `src/format_select.rs` |
| `--output` template engine | `src/outtmpl.rs` |
| `FileDownloader` / `HttpFD` / `HlsFD` | `src/download.rs` |
| `FFmpegMergerPP`, `ExtractAudio`, `EmbedSubtitles`, ... | `src/ffmpeg.rs` behind `src/media.rs::MediaBackend` |
| JSC/interpreter (`jsinterp.py`, EJS) | `src/extractor/signature.rs` classic solver + `src/js_runtime.rs` trait |
| cookies / `--cookies-from-browser` | `src/net.rs`, `src/cookies.rs` |
| `--config` | `src/config.rs` + `main.rs` arg merge |
| SponsorBlock | `src/sponsorblock.rs` |

## Verification evidence (2026-12-13)

- `cargo test`: **24 passed, 0 failed** (unit tests for template rendering,
  format selection, URL parsing, match filters, VTT->SRT, config, HLS,
  signature solver on synthetic fixtures, external/embedded JS).
- Live differential against upstream `yt-dlp 2026.11.23`:
  - `-F https://youtu.be/dQw4w9WgXcQ`: 28 formats listed by this tool,
    covering 144p through 2160p, itags 18/137/140/251/313/401 etc. -
    same format-id set as upstream's extracted formats within the clients
    available from this host.
  - `yt-dlp-rs "https://youtu.be/dQw4w9WgXcQ"` (the acceptance command):
    downloaded itag 313 (VP9 3840x2160) + itag 140 (AAC), merged into a
    `.mkv` (WebM cannot hold AAC - upstream uses the same MKV fallback).
    `ffprobe` confirms: video VP9 3840x2160 + audio AAC, duration 213.089s.
  - `-j`: id/title/duration/view_count/formats/subtitles present and
    consistent with upstream's info dict shape.
  - `-J --flat-playlist` on `PLt5yu3-wZAlSLRHmI1qNm0wjyVNWw1pCU`:
    type `playlist`, 1 entry (`aqz-KE-bpKQ`, "Big Buck Bunny 60fps 4K").
  - `--write-subs`: wrote 4.2 KB `en.vtt` matching upstream's caption text.
- Live tests are not committed as `cargo test` cases (network volatility);
  reproduce with the commands in the acceptance section of the task log.

## Intended divergences / limits

1. **Client set and PO tokens.** Direct-URL clients (`visionos`,
   `android_vr`, `ios_producer`, `android`, `ios`) are tried first.
   BotGuard PO-token *generation* is not implemented; user-supplied
   tokens via `--extractor-args youtube:po_token=...` are appended to
   format URLs. On flagged networks, downloads may 403 - same wall
   upstream hits without attestation.
2. **Player JS challenge solving.** Classic extraction of signature/`n`
   functions from `base.js` into embedded QuickJS works on synthetic
   fixtures test. Current (Dec 2026) real players obfuscate enough that
   regex discovery often fails; ciphered web formats are then skipped
   and direct-URL clients are used. The documented forward path is an
   EJS-style whole-player solver behind the same `JsRuntime` trait
   (run the entire `base.js` with a challenge bundle, as upstream's
   `yt-dlp/ejs` does), plus a `po_token` provider. `sts` extraction from
   `base.js` works and is sent to JS-player clients.
3. **DASH manifest parsing.** Adaptive SABR slots (no `url`/cipher) are
   dropped unless `--allow-unplayable-formats`; no DASH MPD parser in
   v0.1. HLS manifests are parsed natively.
4. **`--format-sort`.** Accepted but not implemented; default ranking
   (`src/format_select.rs::rank_key`) approximates upstream's YouTube
   ordering (height, fps, bitrate, codec preference).
5. **Cookie sources.** Netscape files and Firefox (feature
   `browser-cookies`). Chromium decryption needs a keyring and is not
   attempted; export a cookies.txt instead.
6. **Media backend.** Default shells out to an ffmpeg-compatible binary
   (`--ffmpeg-location`). The `MediaBackend` trait exists so a native
   Rust muxer (the parallel Rust-FFmpeg port) can be dropped in later
   without touching extraction/download code. No unsafe code in this
   crate.
7. **Print timing buckets.** `-O before_dl:` and `-O after_dl:` are
   implemented; informational buckets (`infojson`, `thumbnail`, ...)
   are treated as `before_dl`.
8. **Misc accepted no-ops:** `--impersonate`, `--force-ipv4/6`,
   `--postprocessor-args` (merger codec override only), `--update`
   (errors with a pointer to cargo install).
9. **Frontier work, not TODO-by-stealth:** whole-player EJS solving,
   PO-token generation/providers, native Rust MediaBackend, DASH MPD
   parser, `--format-sort`, full yt-dlp option surface. Each is a
   candidate PR; see `CONTRIBUTING.md` (AI contributions welcome).

### 2026-12-13 follow-up: format ranking, containers and download speed

- A live comparison on `tW3oXdl1E64` showed v0.1.0 picking itag 303
  (VP9 1080p60, 60.67 MiB) while upstream picked 399 (AV1 1080p60,
  10.43 MiB). Upstream's default sort places `vcodec` before size/bitrate
  and orders AV1 above VP9; `rank_key` now does the same, and
  `ba` prefers Opus over AAC. v0.1.1 selects `399+251` for this video.
- Mixed MP4/AV1 video + WebM/Opus audio is now merged into `.webm`
  (MP4 cannot carry Opus); VP9 + AAC still falls back to `.mkv`.
  Verified full download: 15 MB AV1+Opus WebM, ffprobe confirms both
  streams and 235.341s duration.
- Single-connection downloads from googlevideo were throttled to ~93 KB/s
  on the test host (11 MB in 118s with plain urllib). v0.1.2 splits large
  direct HTTP files into parallel ranged requests (8 by default,
  `-N/--concurrent-fragments` to tune) and assembles them into `.part`,
  then atomically renames. Timed full run on `tW3oXdl1E64`: **5.6s** vs
  upstream yt-dlp's **9.1s** on the same host, with identical AV1+Opus
  output verified by ffprobe.

### 2026-12-14 multi-site expansion (v0.2.0)

- Twitter/X via the public syndication endpoint (token derived from tweet id): HLS master preferred (carries audio), direct MP4 variants listed. Verified: tweet download has H264+AAC.
- Instagram via public embed pages (curl UA + cr=1 params) plus a Googlebot main-page fallback for reels without video_url. Verified: post sidecar, reel with AAC audio. Note some reels are genuinely silent at the source (has_audio false in their data).
- Pinterest via PinResource/BoardResource/BoardFeedResource: video pins (direct MP4 + HLS), story pins, image pins, boards. Verified: pin H264+AAC 57.7s, board item HEVC+AAC download. BoardFeed items are full pin objects used directly (their opaque ids are not accepted by PinResource).
- Reddit via public JSON endpoints plus DASH MPD parsing (separate video/audio representations merged by the normal pipeline). Anonymous requests are IP-blocked on the development host (403, and upstream fails there too); with logged-in Chrome cookies it works here - verified merged H264+AAC download, where upstream reported an IP API block.
- Fixed a real bug found while testing: absolute output templates lost their leading slash during sanitization. Regression-tested.

### Twitch/Dailymotion/SoundCloud follow-up (2026-12-14)

- Twitch: VODs/clips/live via GraphQL persisted queries + Usher HLS. Verified clip (1080p H264+AAC) and VOD format listing; full VOD download uses existing HLS path.
- Dailymotion: player metadata endpoint; master playlist fetch falls back to curl because cdndirector rejects rustls fingerprints (segment hosts accept our client). Verified H264+AAC.
- SoundCloud: api-v2 resolve + client_id discovery; broken abr_sq transcoding is skipped with a warning. Verified full AAC track.
- TikTok needs session cookies + Referer (reqwest cookie store enabled); Bluesky playlist segments are TS with muxed audio marked when no audio rendition exists.

### Bandcamp/PeerTube follow-up (2026-12-14)

- Bandcamp: module written by a subagent, integrated and fixed here (data-tralbum-collect-info false match). Verified track MP3 download and album playlist.
- PeerTube: any-instance API; direct files preferred over HLS per height. Verified on video.blender.org and framatube.org.
- Dailymotion manifest CDN rejects rustls fingerprints: master fetch falls back to curl when available (segment hosts accept our client).
- TikTok needs page-session cookies (reqwest cookie store) plus Referer.

### Archive.org/Wikimedia/Kick follow-up (2026-12-14)

- Internet Archive: metadata API files as direct formats; verified listing + FLAC download.
- Wikimedia Commons: imageinfo serves originals, TimedMediaHandler videoinfo serves derivatives (DASH derivatives skipped). Verified VP9 480p derivative download.
- Kick: live/VOD/clips via web.kick.com APIs; curl fallback for API+manifest (rustls rejected, segments accept our client). Verified clip download and VOD listing.
- Upstream review 2026.11.23..2026.12.12: no must-fix changes for supported sites (no client-version, PO-token or extractor changes); only niche new extractors (ebay:live, studyflix, spwn).

### Snapchat..Mixcloud follow-up (2026-12-14)

- Snapchat Spotlight via og:video/JSON-LD; Telegram public posts/channels via widget pages; Tumblr via og:video + iframe hdUrl (curl fallback - www.tumblr.com drops rustls).
- Bilibili unauthenticated DASH (anonymous caps; Range required by CDN - probe now accepts Content-Range proof). Verified merged download.
- Rumble via embedJS ua renditions (direct mp4/webm qualities; HLS only for live now); watch-page embed id via ld+json with curl cookie-jar fallback.
- NicoNico guest API + domand HLS: segments are AES-128 encrypted (explicit IV) - downloader gained EXT-X-KEY decryption. Verified merged download.
- Audius via resolve+stream endpoints; Mixcloud via GraphQL with XOR-obfuscated stream URLs. Both verified with full-track downloads.
- Probed and deferred as login-walled from unauthenticated clients: Facebook (no media in anonymous page), LinkedIn (no video URL in ld+json), VK (redirect loop), Patreon (403). Cookie-based support is future work, not stubs.

### Upstream re-check (2026-12-15)

Re-checked upstream yt-dlp again on 2026-12-15: installed upstream
2026.11.23 (/usr/bin/yt-dlp, still present) vs latest release
2026.12.12 and master through 2026-12-14 (8 commits past it).

- Master since 2026.12.12: PyInstaller/requests-handler fixes, SVT
  Play and Naver/Weverse extractor work (unsupported sites), removal
  of encode_compat_str, and parse_m3u8_attributes preserving empty
  quoted values. No supported site is affected; our HLS attribute
  splitter is already quote-aware. No action.
- 2026.11.23..2026.12.12, per supported site:
  - audius: exception-reraising cleanup only. No action.
  - bilibili (#18203): the CDN rejects unranged and open-ended range
    requests; upstream forces 10MiB http_chunk_size. Mirrored in the
    downloader (bounded sequential ranges for -N 1 and small files,
    bounded resume end, limiter honored in the range loop so -r downloads are covered too). Verified live: -N 1 merged download (was
    HTTP 567) and seeded .part resume byte-identical.
  - niconico: new heatmap metadata derived from comment threads;
    format extraction unchanged. Optional future metadata, no action.
  - youtube: client contexts/versions unchanged (_base comment-only);
    default authed/premium client lists now lead with tv_downgraded
    and the EJS solver moved to 0.9.0. Neither affects our direct-URL
    clients (live-verified 2026-12-15); our STS regex already accepts
    5+ digits (upstream widened {5} to {5,8}). _tab gained SHOW/COURSE
    lockup handling, a niche channel-tab gap.
  - YoutubeDL format filtering of numeric string values (#18210,
    #18211): edge-case parity only. No action.

### CDA follow-up (2026-12-24)

- CDA (cda.pl) video, embed (`ebd.cda.pl/WxH/id`) and mobile URLs via the
  `/video/{id}/vfilm` player page: parses `player_data` (player.js cipher
  and rot13 file decoding), resolves non-current qualities through the
  `videoGetLink` JSON-RPC endpoint (MPD/HLS/direct), handles the
  multipart `age_confirm` POST, and reads OpenGraph + JSON-LD metadata.
  Folders (`/{channel}/folder/{id}`) are exposed as flat playlists.
- DASH parser now inherits `width`/`height`/`frameRate` from the enclosing
  `AdaptationSet` (CDA manifests put geometry there) and accepts
  fractional frame rates like `12800/512`.
- Verified live: format listing for 57413289 and age-gated 17028157b8
  matches upstream (480p DASH video+audio, age_limit 18, uploader,
  timestamp/duration), merged download is H264+AAC 137.5s, and the
  smiechawaTV folder enumerates entries (premium-only items error cleanly).
  Upstream test video 5749950c now returns HTTP 410 Gone.

### 0.6.3 (2026-12-25) - CLI compatibility for external callers

- Accepts the yt-dlp flags used by RustTube's downloader backend:
  `--ignore-no-formats-error`, `--progress`, `--progress-delta`,
  `--progress-template` and `--http-chunk-size`.
- `--progress-template` renders `%(progress._percent_str)s`,
  `%(progress._speed_str)s` and `%(progress._eta_str)s` to stdout as
  `[dl] pct|speed|eta` lines, overriding `--print`'s implicit quiet mode
  when `--progress` is present.
- `--print after_move:filepath` resolves as an after-download print
  instead of simulating and printing `NA`.
- `--force-ipv4` / `--force-ipv6` bind outgoing sockets to the
  matching address family instead of only warning.

### Upstream re-check (2026-12-26)

Latest upstream release is still `2026.12.12` (published 2026-12-13); no new
release since the 2026-12-15 re-check. `master` is 16 commits ahead of that
tag (last commit 2026-12-22), 8 of them new since the previous review:

- Deprecation of output templates without an extension (#18277): our
  `effective_template` always appends `.%(ext)s`, so no action.
- `curl_cffi` 0.17.1 adjustment, dependency/dev-dependency bumps
  (urllib3 2.8.1, deno 2.9.10, PyInstaller, dev deps), minimum glibc
  notice for Linux binaries, and making PhantomJS opt-in for three
  unsupported extractors. No YouTube client-version or supported-site
  extractor changes.

Live differential against upstream `2026.12.12` on `jNQXAC9IVRw`: title,
channel, duration and view_count match; our 12 direct-URL format ids are a
subset of upstream's 24, whose extras are DRC variants and SABR/low-quality
slots not exposed by our direct-URL clients. No action.

### 0.6.4 (2026-12-26) - CDA extractor, Instagram Relay, Twitter fallback

- CDA (cda.pl) video, embed and mobile URLs plus folder playlists via the
  vfilm player page and videoGetLink JSON-RPC, with MPD/HLS/direct
  resolution, multipart age_confirm, OpenGraph + JSON-LD metadata, and
  per-destination cookie scoping (cookies only for HTTPS cda.pl hosts;
  downloader now scopes cookies per request URL including HLS segments,
  variants, init sections and keys).
- Instagram now parses the post page's `xig_polaris_media` Relay JSON
  (posts, reels, silent reels, carousels) instead of the dead embed page,
  with Instagram Referer headers on media formats.
- Twitter/X FxTwitter fallback when the syndication API returns 403;
  fallback URLs restricted to https *.twimg.com and a header-clean client.
- Reddit reports auth/block pages and 401/403/429 responses with an
  actionable `--cookies` hint instead of a JSON parse error.
- Portable Linux/macOS AMD64/ARM64 `install.sh`, plus a tag-triggered
  release workflow that builds and publishes all four targets with
  SHA-256 sidecars.
- Upstream yt-dlp re-check on 2026-12-26: latest release still 2026.12.12,
  master's 8 new commits have no supported-site or client-version changes.

## Follow-ups for reviewers

- Re-check client versions in `clients.rs` when extraction regresses;
  that is the first thing to bump, as in upstream.
- Add differential corpus tests (`tests/live.rs`, `#[ignore]`, run with
  `YTDLPRS_LIVE=1`) over a handful of stable public videos once network
  policy permits committing URLs; compare `-F` format-id sets and core
  `-j` fields rather than URLs (signed/ephemeral).
- Consider moving caption URL preference from "non-web first" to a
  general "probe-format" approach when multiple caption clients exist.
