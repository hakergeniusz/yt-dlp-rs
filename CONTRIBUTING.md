# Contributing to yt-dlp-rs

Contributions are welcome - humans **and AI agents**.

> Unlike upstream yt-dlp, which forbids AI/LLM contributions, this project
> explicitly welcomes them. AI-assisted code, tests, documentation and bug
> reports are accepted here, provided the work is tested, explained, and a
> human (or the submitting agent's operator) can take responsibility for it.
> Disclose AI assistance in your pull request description (for example:
> "Written with Claude / GPT-5 / a local model, reviewed and tested by ...").
> That is all we ask - we would rather have disclosed, tested AI work than
> undisclosed untested work.

## Ground rules

- Supported sites are YouTube, Twitter/X, Reddit, Instagram and Pinterest.
  This project supports only general-purpose platforms. It does not
  support, and never will support, any adult-content websites; do not
  open issues or PRs for them.
  This is a separate, standalone Rust project; it must not depend on
  yt-dlp (Python or binary) at build time or at runtime. Depth on the
  supported sites beats breadth elsewhere.
- Keep changes reviewable: one concern per pull request, conventional
  commits (`feat:`, `fix:`, `docs:`, `test:`, ...), tests included.
- Never commit secrets (cookies, tokens, `.env`, keys) or files >= 25 MB.
- Do not vendor large downloaded artifacts (player bundles belong in tests
  as small synthetic fixtures, not committed copies of `base.js`).

## Development

```sh
cargo build --release
cargo test
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
```

Optional features:

- `quickjs` (default) - embedded QuickJS for player signature/`n` solving.
  Build with `--no-default-features` for a pure-Rust binary that relies on
  direct-URL InnerTube clients.
- `browser-cookies` - `--cookies-from-browser firefox` support (SQLite).

Live-network tests are ignored by default; run them explicitly:

```sh
YTDLPRS_LIVE=1 cargo test --test live -- --ignored
```

Requires `ffmpeg` on `PATH` for merging separate audio+video formats.

## Reporting bugs

Include, as plain text (not screenshots of logs):

- the exact command line and full `--verbose` output,
- the URL (or a minimal reproduction),
- what you expected vs what happened,
- `yt-dlp-rs --version`, OS, and whether you used cookies/proxy/player-client.

Network extraction breaks often when YouTube changes its player; a failing
extraction with `--verbose` output is the most useful report of all.

## Pull requests

1. Branch from `main`, keep the diff focused.
2. Add or update tests - extraction changes need a fixture-based unit test;
   behavior changes need a test that would have caught the bug.
3. Run the four commands above and paste the output in the PR.
4. Describe the change, test evidence, and any AI assistance.
5. Append an `Assisted-by:` trailer to commits if an agent authored them,
   e.g. `Assisted-by: OpenCode (some-model)`.

## License

By contributing, you agree your contribution is dual-licensed under
MIT OR Apache-2.0 (see `LICENSE-MIT` / `LICENSE-APACHE`).
