//! Non-YouTube site extractors. Each site module builds the same typed
//! `Info` model as the YouTube extractor, so the downloader, format
//! selection, templating and postprocessing code are shared unchanged.

pub mod instagram;
pub mod pinterest;
pub mod reddit;
pub mod twitter;

use anyhow::{bail, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Site {
    Reddit,
    Twitter,
    Instagram,
    Pinterest,
    YouTube,
}

/// Detect a supported site from a URL. `ytsearch*:` strings are YouTube.
pub fn detect(raw: &str) -> Site {
    if raw.starts_with("ytsearch") || raw.starts_with("ytmsearch") {
        return Site::YouTube;
    }
    let Ok(url) = url::Url::parse(raw.trim()) else {
        return Site::YouTube; // let YouTube parser produce the usage error
    };
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "reddit.com"
        || host.ends_with(".reddit.com")
        || host == "redd.it"
        || host == "reddit.com"
    {
        return Site::Reddit;
    }
    if host == "twitter.com"
        || host.ends_with(".twitter.com")
        || host == "x.com"
        || host.ends_with(".x.com")
        || host == "twimg.com"
        || host.ends_with(".twimg.com")
    {
        return Site::Twitter;
    }
    if host == "instagram.com" || host.ends_with(".instagram.com") || host == "instagr.am" {
        return Site::Instagram;
    }
    if host.contains("pinterest.") {
        return Site::Pinterest;
    }
    Site::YouTube
}

/// Shared: build an `Info` skeleton for a site entry.
pub fn base_info(
    id: impl Into<String>,
    extractor: &'static str,
    extractor_key: &'static str,
) -> crate::model::Info {
    let mut info = crate::model::Info::new_video(id);
    info.extractor = Some(extractor.to_string());
    info.extractor_key = Some(extractor_key.to_string());
    info
}

pub fn require_id(id: Option<String>, what: &str) -> Result<String> {
    match id {
        Some(v) if !v.is_empty() => Ok(v),
        _ => bail!("could not find {what} in URL"),
    }
}
