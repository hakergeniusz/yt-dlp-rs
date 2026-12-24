//! Non-YouTube site extractors for general-purpose platforms only.
//! Adult-content websites are not supported and never will be.
//! Each site module builds the same typed
//! `Info` model as the YouTube extractor, so the downloader, format
//! selection, templating and postprocessing code are shared unchanged.

pub mod archiveorg;
pub mod audius;
pub mod bandcamp;
pub mod bilibili;
pub mod bluesky;
pub mod cda;
pub mod dailymotion;
pub mod instagram;
pub mod kick;
pub mod mastodon;
pub mod mixcloud;
pub mod niconico;
pub mod peertube;
pub mod pinterest;
pub mod reddit;
pub mod rumble;
pub mod snapchat;
pub mod soundcloud;
pub mod telegram;
pub mod tiktok;
pub mod tumblr;
pub mod twitch;
pub mod twitter;
pub mod vimeo;
pub mod wikimedia;

use anyhow::{bail, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Site {
    Reddit,
    Twitter,
    Instagram,
    Pinterest,
    Bluesky,
    TikTok,
    Vimeo,
    Mastodon,
    Twitch,
    Dailymotion,
    SoundCloud,
    Bandcamp,
    PeerTube,
    ArchiveOrg,
    Wikimedia,
    Kick,
    Snapchat,
    Telegram,
    Tumblr,
    Bilibili,
    Rumble,
    Niconico,
    Audius,
    Mixcloud,
    Cda,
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
    if host == "bsky.app" || host.ends_with(".bsky.app") {
        return Site::Bluesky;
    }
    if tiktok::is_tiktok_host(&host) {
        return Site::TikTok;
    }
    if host == "vimeo.com" || host.ends_with(".vimeo.com") {
        return Site::Vimeo;
    }
    if bandcamp::is_bandcamp_host(&host) && bandcamp::looks_like_bandcamp(raw) {
        return Site::Bandcamp;
    }
    if soundcloud::is_soundcloud_host(&host) {
        return Site::SoundCloud;
    }
    if host == "dailymotion.com" || host.ends_with(".dailymotion.com") || host == "dai.ly" {
        return Site::Dailymotion;
    }
    if host == "twitch.tv" || host.ends_with(".twitch.tv") {
        return Site::Twitch;
    }
    if audius::is_audius_host(&host) {
        return Site::Audius;
    }
    if mixcloud::is_mixcloud_host(&host) {
        return Site::Mixcloud;
    }
    if cda::is_cda_host(&host) {
        return Site::Cda;
    }
    if niconico::is_niconico_host(&host) {
        return Site::Niconico;
    }
    if rumble::is_rumble_host(&host) {
        return Site::Rumble;
    }
    if bilibili::is_bilibili_host(&host) {
        return Site::Bilibili;
    }
    if tumblr::is_tumblr_host(&host) {
        return Site::Tumblr;
    }
    if telegram::is_telegram_host(&host) {
        return Site::Telegram;
    }
    if snapchat::is_snapchat_host(&host) {
        return Site::Snapchat;
    }
    if host == "kick.com" || host.ends_with(".kick.com") {
        return Site::Kick;
    }
    if wikimedia::is_wikimedia_host(&host) {
        return Site::Wikimedia;
    }
    if host == "archive.org" || host.ends_with(".archive.org") {
        // /details/, /embed/ and /download/ item URLs only.
        let path = url.path();
        if path.starts_with("/details/")
            || path.starts_with("/embed/")
            || path.starts_with("/download/")
        {
            return Site::ArchiveOrg;
        }
    }
    if peertube::looks_like_peertube(raw) {
        return Site::PeerTube;
    }
    if mastodon::looks_like_mastodon(raw) {
        return Site::Mastodon;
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
