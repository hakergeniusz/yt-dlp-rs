# Parity contract - yt-dlp-rs vs upstream yt-dlp (YouTube only)

This is a standalone Rust reimplementation of the *YouTube* slice of yt-dlp.
It is not a fork: no Python code, and no runtime dependency on the `yt-dlp`
binary. Upstream was cloned during development only to study behaviour;
nothing from it is vendored into this repository.

## End state

**A. Replacement** (per `port-to-rust`): a standalone Rust binary
(`yt-dlp-rs`) and library. No language bindings. The seam is the CLI
invocation plus the `-j` info-dict JSON.

## Unit of parity

One CLI invocation against a YouTube URL (video, playlist, channel tab or
search), compared on:

- selected/downloaded files (names, containers, audibility - exact bytes
  are *not* compared; googlevideo URLs are signed and ephemeral),
- `-F` format table (format ids, ext, codecs, resolution),
- `-j` / `--write-info-json` fields that callers branch on (`id`, `title`,
  `duration`, `formats[].format_id/ext/vcodec/acodec/url presence`,
  `subtitles` keys),
- stdout for `--print` / `-g` and exit codes (0 success, 1 extraction or
  download failure, 2 usage error).

## Acceptable differences

- Log wording and ordering, progress rendering, timing.
- Extra fields in `-j` output (prefixed/custom), field order in JSON.
- Internally different client strategy: we merge several InnerTube clients
  and prefer direct-URL clients; upstream merges its own client set.
  A format available from *some* client in either tool counts as parity
  for `-F`; a format whose URL 403s in both tools is parity too.
- Storyboard `mhtml` assembly details.
- Missing niche options listed under "Deliberately not ported".

## Not acceptable differences

- A different video/title/duration for the same URL.
- Silently downloading a worse format than requested (e.g. `-f 137`
  delivering 360p, or `bv*+ba` delivering video without audio).
- Claiming success (exit 0) when nothing was written.
- Dropping subtitles/thumbnails/details that were requested and available.

## How parity is measured

1. Offline unit tests for the deterministic parts (format-selection
   language, output templating, URL parsing, manifest/cookie/config
   parsing, signature-function extraction on synthetic fixtures).
2. Hermetic integration tests against a local HTTP server (resumable
   download, HLS segments).
3. Live differential runs against upstream `yt-dlp` for a small corpus of
   public videos (see `PORTING.md`), comparing `-F` format-id sets and
   `-j` core fields. Live tests are `#[ignore]`d by default and run with
   `YTDLPRS_LIVE=1`.

## Deliberately not ported

- Adult-content websites: not supported and never will be supported.

- The generic extractor for arbitrary sites, and sites other than
  YouTube, Twitter/X, Reddit, Instagram and Pinterest (clean error).
- yt-dlp plugins, `--update` self-updater, Python-package concerns.
- Full BotGuard PO-token *generation* (user-supplied tokens via
  `--extractor-args youtube:po_token=...` are honoured; direct-URL clients
  usually avoid the requirement).
- Whole-player EJS-style challenge solving (see `PORTING.md` frontier);
  classic extracted-function solving in embedded QuickJS is implemented
  as a fallback for `signatureCipher` formats.
- Old `youtube-dl` compatibility shims (`--extract-audio` aliases beyond
  yt-dlp's, removed options).
