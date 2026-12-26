# yt-dlp-rs

A **standalone** media downloader in Rust, in the spirit of yt-dlp, for YouTube, Twitter/X, Reddit, Instagram, Pinterest, Bluesky, TikTok, Vimeo, Mastodon, Twitch, Dailymotion, SoundCloud, Bandcamp, PeerTube, Internet Archive, Wikimedia Commons, Kick, Snapchat, Telegram, Tumblr, Bilibili, Rumble, NicoNico, Audius, Mixcloud and CDA. No Python, no yt-dlp binary, no runtime dependency on it. Dual-licensed **MIT OR Apache-2.0**.

> Contributors welcome: humans **and AI agents**. See [CONTRIBUTING.md](CONTRIBUTING.md) - unlike upstream yt-dlp, AI-assisted contributions are explicitly allowed here (with disclosure and tests).

```sh
cargo install --path .          # or: cargo build --release
yt-dlp-rs "https://youtu.be/dQw4w9WgXcQ"
```

Adult-content websites are not supported and never will be.

Works today: resolves direct downloadable formats via several InnerTube clients (plus Twitter syndication, Instagram embeds, Pinterest Pin/Board resources, Reddit JSON+DASH, Bluesky AT API, TikTok rehydration JSON, Vimeo player config, Mastodon/Twitch/Dailymotion/SoundCloud APIs, Bandcamp tralbum JSON, any-instance PeerTube API, Internet Archive metadata, Wikimedia Commons API, Kick APIs, Snapchat og/JSON-LD, Telegram widget pages, Tumblr og:video, Bilibili playurl DASH, Rumble embedJS, NicoNico domand HLS (AES), Audius discovery API, Mixcloud GraphQL, CDA vfilm player + JSON-RPC), downloads, merges video+audio with ffmpeg, writes metadata/subtitles/thumbnails, handles playlists, channels, boards and searches.

## Why it exists

yt-dlp is an excellent tool with a deliberately narrow contribution policy and a very broad site list. This project is the opposite trade: YouTube-only depth, written in Rust from the ground up (studying upstream behaviour, not importing its code), and open to AI-assisted contributions. It is a separate project, not a fork.

## What works

- Single videos, `youtu.be`, `/shorts/`, `/live/`, `/embed/`, playlists (`/playlist?list=`, `&list=`), channel tabs (`@handle/videos`, `/channel/UC.../...`), `ytsearchN:` / `ytmsearch:` searches.
- Format listing (`-F`), yt-dlp-style `-f` selection: `best`, `bv*+ba/b`, explicit ids (`137+140`), filters (`[height<=720]`, `[ext=mp4]`), groups, fallbacks, multiple selections (`137,140`).
- Downloading HTTP formats, native HLS manifests, storyboard `mhtml`, DASH fragments, resumed downloads with `.part`, rate limiting, retries.
- Merging with an ffmpeg-compatible binary (default container chosen per codec, e.g. VP9+AAC -> MKV rather than invalid WebM). Audio extraction, remux/recode, thumbnail/metadata/subtitle embedding, section trimming, SponsorBlock mark/remove.
- Subtitles (`--write-subs`, `--write-auto-subs`, `--sub-langs`, `--sub-format`, `--convert-subs`), thumbnails (`--write-thumbnail`), sidecars (`--write-info-json`, `--write-description`).
- Output templates with `%(field)s` / conversions / nested fields / defaults (`|`), sanitization, `--trim-file-names`, `--restrict-filenames`, `--paths`.
- Metadata dumps (`-j`, `-J`), `--print` with `[WHEN:]TEMPLATE`, `--print-to-file`, `get-*` shortcuts, `--match-filters`, playlist slicing, `--download-archive`.
- Config files, Netscape cookies, `--cookies-from-browser firefox` (feature `browser-cookies`), proxies, custom headers, player-client selection, user-supplied PO tokens, JS runtimes for player challenges.
- **No `unsafe` code** (`#![forbid(unsafe_code)]` in both lib and bin).

### Pluggable media backend (Rust-only path)

All merging/postprocessing goes through the `MediaBackend` trait in `src/media.rs`. The default backend drives an external ffmpeg-compatible binary via `--ffmpeg-location PATH` (or `$YTDLPRS_FFMPEG`). A future native Rust muxer can implement `MediaBackend` with no changes to extraction/downloading code. `YTDLPRS_MEDIA_BACKEND=none` disables media ops (useful for metadata-only runs).

## Install / build

One-liner for Linux and macOS (AMD64 and ARM64), installs `yt-dlp` into
`~/.local/bin` with SHA-256 verification:

```sh
curl -fsSL https://hakergeniusz.github.io/yt-dlp-rs/install.sh | sh
```

Pass `--name yt-dlp-rs` to keep an existing Python `yt-dlp`, `--prefix DIR`
for another install directory, or `--version v0.6.3` to pin a release.
See [install.sh](install.sh) for details.

Build from source instead:

Requirements: Rust 1.82+, a C compiler (for embedded QuickJS), and `ffmpeg` on `PATH` only if you want merging/postprocessing. Build cache on this machine is mirrored to `/mnt/remote-cache/yt-dlp-rs/`.

```sh
cargo build --release
cargo test
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
```

Optional Cargo features:

| feature | default | effect |
|---|---|---|
| `quickjs` | yes | embedded QuickJS for signature/`n` solving of player `signatureCipher` formats |
| `browser-cookies` | no | `--cookies-from-browser firefox` (bundled SQLite) |

Build without C/QuickJS: `cargo build --no-default-features` (direct-URL clients only).

## Usage

```sh
yt-dlp-rs -F "https://www.youtube.com/watch?v=ID"                 # list formats
yt-dlp-rs "https://youtu.be/ID"                                    # best video+audio, merged
yt-dlp-rs -f 'bv*[height<=720]+ba/b' -o '%(title)s.%(ext)s' URL    # selection + output template
yt-dlp-rs -j URL                                                    # info JSON
yt-dlp-rs -J --flat-playlist 'https://www.youtube.com/playlist?list=PL...'
yt-dlp-rs --write-subs --sub-langs en --skip-download URL           # subtitles only
yt-dlp-rs -x --audio-format mp3 URL                                 # extract audio
yt-dlp-rs --player-client visionos,android_vr URL                   # choose InnerTube clients
yt-dlp-rs https://twitter.com/user/status/123                    # Twitter/X
yt-dlp-rs https://www.instagram.com/reel/CODE/                    # Instagram reel
yt-dlp-rs https://www.pinterest.com/pin/123/                       # Pinterest pin (video or image)
```

For the full option list, `yt-dlp-rs --help`. Common yt-dlp flags are accepted; see [PARITY-CONTRACT.md](PARITY-CONTRACT.md) for intentional differences and [PORTING.md](PORTING.md) for the current frontier.

## Architecture

```
src/
  app.rs          orchestration (yt-dlp's YoutubeDL.process_info equivalent)
  cli.rs          clap options, playlist-items/print/section parsers
  extractor/      URL parsing, InnerTube clients, player response parsing,
                  playlists/channels/search, base.js signature solver
  format_select.rs  -f language
  outtmpl.rs      output-template language + sanitization
  model.rs        typed info dict (JSON-compatible with yt-dlp)
  net.rs          HTTP client, Netscape cookie jar
  download.rs     resumable HTTP, HLS, storyboards, progress
  media.rs        MediaBackend trait (ffmpeg today, Rust muxer tomorrow)
  ffmpeg.rs       ffmpeg binary operations
  js_runtime.rs   embedded QuickJS / external deno-node-bun / none
```

## Legal / disclaimer

Not affiliated with yt-dlp or YouTube. Use in accordance with YouTube's Terms of Service and applicable law; you are responsible for how you use it. Source is written for this project; upstream yt-dlp (Unlicense) was studied as a behavioural reference only and is not vendored.
