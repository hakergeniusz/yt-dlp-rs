//! Config-file support: one option per line, `#` comments, shell-style
//! quoting. Locations mirror upstream's conventions adapted to this tool:
//! `--config-location FILE`, `$XDG_CONFIG_HOME/yt-dlp-rs/config`,
//! `~/.config/yt-dlp-rs/config`, `~/.yt-dlp-rs.conf`.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub fn default_config_locations() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            v.push(PathBuf::from(xdg).join("yt-dlp-rs/config"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(home);
        v.push(home.join(".config/yt-dlp-rs/config"));
        v.push(home.join(".yt-dlp-rs.conf"));
    }
    v
}

pub fn parse_config_text(text: &str) -> Vec<String> {
    let mut argv: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        argv.extend(shell_split(line));
    }
    argv
}

pub fn shell_split(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_cur = false;
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                has_cur = true;
            }
            '"' => {
                in_double = true;
                has_cur = true;
            }
            '\\' => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    has_cur = true;
                }
            }
            c if c.is_whitespace() => {
                if has_cur || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has_cur = false;
                }
            }
            other => {
                cur.push(other);
                has_cur = true;
            }
        }
    }
    if has_cur || !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub async fn load_config_file(path: &Path) -> Result<Vec<String>> {
    let text = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("reading config {}", path.display()))?;
    Ok(parse_config_text(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lines_and_quotes() {
        let text = "# comment\n--format\n\"bv*+ba/b\"\n-o '%(title)s.%(ext)s'\n--no-progress\n";
        let argv = parse_config_text(text);
        assert_eq!(
            argv,
            vec![
                "--format",
                "bv*+ba/b",
                "-o",
                "%(title)s.%(ext)s",
                "--no-progress"
            ]
        );
    }
}
