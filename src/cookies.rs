//! Cookie loading: Netscape `cookies.txt` files and (with the
//! `browser-cookies` feature) Firefox profiles. Chromium-family cookie
//! decryption is intentionally not attempted: on Linux the encryption key
//! lives in the system keyring and non-interactive extraction is unreliable;
//! use Firefox or export a `cookies.txt` instead.

use crate::net::CookieJar;
use anyhow::{bail, Context, Result};
use std::path::Path;
#[cfg(feature = "browser-cookies")]
use std::path::PathBuf;

pub async fn load_cookies_file(path: &Path) -> Result<CookieJar> {
    let text = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("reading cookies file {}", path.display()))?;
    CookieJar::parse_netscape(&text)
}

/// Spec: `BROWSER[+KEYRING][:PROFILE][::CONTAINER]` (subset supported).
pub async fn load_cookies_from_browser(spec: &str) -> Result<CookieJar> {
    let (browser_part, profile) = parse_browser_spec(spec);
    let browser = browser_part.to_lowercase();
    match browser.as_str() {
        "firefox" | "librewolf" | "waterfox" | "mozilla" => {
            load_firefox_cookies(profile.as_deref()).await
        }
        "chrome" | "chromium" | "brave" | "edge" | "vivaldi" | "opera" => {
            bail!(
                "cookies from Chromium-family browsers are not supported on this build \
                 (encryption key is in the system keyring); use --cookies with an exported \
                 cookies.txt, or --cookies-from-browser firefox"
            )
        }
        other => bail!("unsupported browser for cookies: {other}"),
    }
}

fn parse_browser_spec(spec: &str) -> (String, Option<String>) {
    // Strip +keyring suffix and ::container, keep :profile
    let mut s = spec.trim();
    if let Some(pos) = s.find("::") {
        s = &s[..pos];
    }
    if let Some(pos) = s.find('+') {
        s = &s[..pos];
    }
    match s.split_once(':') {
        Some((b, p)) => (b.trim().to_string(), Some(p.trim().to_string())),
        None => (s.to_string(), None),
    }
}

#[cfg(feature = "browser-cookies")]
fn firefox_profile_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".mozilla/firefox"));
        dirs.push(home.join(".librewolf"));
        dirs.push(home.join("snap/firefox/common/.mozilla/firefox"));
    }
    dirs
}

#[cfg(feature = "browser-cookies")]
async fn load_firefox_cookies(profile_hint: Option<&str>) -> Result<CookieJar> {
    let profiles = find_firefox_profiles(profile_hint).await?;
    if profiles.is_empty() {
        bail!("no Firefox profiles found (looked in ~/.mozilla/firefox, ~/.librewolf)");
    }
    let mut jar = CookieJar::default();
    for profile in &profiles {
        let db = profile.join("cookies.sqlite");
        if !db.is_file() {
            continue;
        }
        // Copy DB (and WAL sidecars if present) to temp: Firefox may hold
        // it locked / in WAL mode.
        let tmp =
            std::env::temp_dir().join(format!("yt-dlp-rs-cookies-{}.sqlite", std::process::id()));
        tokio::fs::copy(&db, &tmp).await.ok();
        for suffix in ["-wal", "-shm"] {
            let src = {
                let mut s = db.as_os_str().to_owned();
                s.push(suffix);
                PathBuf::from(s)
            };
            let mut dst = tmp.as_os_str().to_owned();
            dst.push(suffix);
            tokio::fs::copy(&src, PathBuf::from(dst)).await.ok();
        }
        let db_path_for_task = tmp.clone();
        let read_result =
            tokio::task::spawn_blocking(move || read_firefox_db(&db_path_for_task)).await;
        let _ = tokio::fs::remove_file(&tmp).await;
        match read_result {
            Ok(Ok(cookies)) => jar.extend_from(cookies),
            Ok(Err(e)) => {
                eprintln!(
                    "WARNING: failed to read Firefox cookies from {}: {e}",
                    db.display()
                );
            }
            Err(e) => {
                eprintln!("WARNING: Firefox cookie reader task failed: {e}");
            }
        }
    }
    if jar.is_empty() {
        bail!("no cookies found in Firefox profiles");
    }
    Ok(jar)
}

#[cfg(feature = "browser-cookies")]
fn read_firefox_db(path: &Path) -> Result<CookieJar> {
    let conn = rusqlite::Connection::open(path)
        .with_context(|| format!("opening Firefox cookies DB {}", path.display()))?;
    let mut stmt =
        conn.prepare("SELECT host, path, isSecure, expiry, name, value FROM moz_cookies")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    let mut jar = CookieJar::default();
    for r in rows {
        let (host, path, secure, expiry, name, value) = r?;
        jar.cookies.push(crate::net::Cookie {
            domain: host.clone(),
            include_subdomains: host.starts_with('.'),
            path,
            secure: secure != 0,
            expires: expiry,
            name,
            value,
        });
    }
    Ok(jar)
}

#[cfg(feature = "browser-cookies")]
async fn find_firefox_profiles(hint: Option<&str>) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    if let Some(h) = hint {
        // Profile may be a name (substring) or a full path.
        let p = PathBuf::from(h);
        if p.is_dir() {
            return Ok(vec![p]);
        }
        for base in firefox_profile_dirs() {
            if let Ok(rd) = tokio::fs::read_dir(&base).await {
                let mut rd = rd;
                while let Ok(Some(entry)) = rd.next_entry().await {
                    let path = entry.path();
                    if path
                        .file_name()
                        .map(|n| n.to_string_lossy().contains(h))
                        .unwrap_or(false)
                    {
                        out.push(path);
                    }
                }
            }
        }
        return Ok(out);
    }
    for base in firefox_profile_dirs() {
        if let Ok(rd) = tokio::fs::read_dir(&base).await {
            let mut rd = rd;
            while let Ok(Some(entry)) = rd.next_entry().await {
                let path = entry.path();
                if path.join("cookies.sqlite").is_file() {
                    out.push(path);
                }
            }
        }
    }
    Ok(out)
}

#[cfg(not(feature = "browser-cookies"))]
async fn load_firefox_cookies(_profile_hint: Option<&str>) -> Result<CookieJar> {
    bail!(
        "reading cookies from Firefox requires the `browser-cookies` Cargo feature \
         (rebuild with --features browser-cookies), or use --cookies cookies.txt"
    )
}
