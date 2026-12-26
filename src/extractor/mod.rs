pub mod clients;
pub mod dash;
pub mod player;
pub mod signature;
pub mod sites;
pub mod tab;

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;

use crate::js_runtime::JsRuntime;
use crate::model::{format_duration_string, Format, Info};
use crate::net::{get_text_with_retries, CookieJar};

#[derive(Debug, Clone, PartialEq)]
pub enum UrlKind {
    Video {
        id: String,
        playlist_id: Option<String>,
        playlist_index: Option<usize>,
    },
    Playlist {
        id: String,
        video_id: Option<String>,
    },
    ChannelTab {
        /// `@handle`, `UC...`, or legacy `c/name` / `user/name` path slug
        channel: String,
        tab: String,
        query: Option<String>,
    },
    Search {
        query: String,
        count: usize,
        all: bool,
        /// `music` songs/videos filter requested via `ytmsearch`
        music: bool,
    },
}

const VIDEO_ID_RE: &str = r"^[A-Za-z0-9_-]{11}$";

pub fn is_video_id(s: &str) -> bool {
    Regex::new(VIDEO_ID_RE).unwrap().is_match(s)
}

pub fn parse_url_kind(raw: &str) -> Result<UrlKind> {
    let raw = raw.trim();
    // ytsearch1:query / ytsearchall:query / ytsearchN:query forms
    // Check the `ytsearchN:` (digits before colon) form first.
    for (prefix, all, music) in [
        ("ytsearchall:", true, false),
        ("ytmsearch:", false, true),
        ("ytsearchmusic:", false, true),
    ] {
        if let Some(q) = raw.strip_prefix(prefix) {
            let (count, query) = parse_search_count(q);
            return Ok(UrlKind::Search {
                query: query.to_string(),
                count,
                all,
                music,
            });
        }
    }
    if let Some(rest) = raw.strip_prefix("ytsearch") {
        let rest = rest.strip_prefix(':').unwrap_or(rest);
        let (count, query) = parse_search_count(rest);
        return Ok(UrlKind::Search {
            query: query.to_string(),
            count,
            all: false,
            music: false,
        });
    }

    let url = url::Url::parse(raw).with_context(|| format!("invalid URL: {raw}"))?;
    let host = url.host_str().unwrap_or("").to_lowercase();
    let is_youtube = host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtu.be"
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com");
    if !is_youtube {
        bail!("unsupported URL (yt-dlp-rs only supports YouTube): {raw}");
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    let q = |k: &str| {
        url.query_pairs()
            .find(|(kk, _)| kk == k)
            .map(|(_, v)| v.into_owned())
    };

    if host == "youtu.be" {
        if let Some(id) = segments.first() {
            if is_video_id(id) {
                return Ok(UrlKind::Video {
                    id: id.to_string(),
                    playlist_id: q("list"),
                    playlist_index: q("index").and_then(|i| i.parse().ok()),
                });
            }
        }
        bail!("no video ID found in URL: {raw}");
    }

    match segments.first().copied() {
        Some("watch") => {
            let id = q("v").ok_or_else(|| anyhow::anyhow!("no video ID in watch URL: {raw}"))?;
            if !is_video_id(&id) {
                bail!("invalid video ID: {id}");
            }
            Ok(UrlKind::Video {
                id,
                playlist_id: q("list"),
                playlist_index: q("index").and_then(|i| i.parse().ok()),
            })
        }
        Some("shorts") | Some("live") | Some("v") | Some("clip") => {
            let kind = segments[0];
            let id = segments.get(1).copied().unwrap_or("");
            if kind == "clip" {
                bail!("YouTube clip URLs are not supported yet: {raw}");
            }
            if !is_video_id(id) {
                bail!("invalid video ID in URL: {raw}");
            }
            Ok(UrlKind::Video {
                id: id.to_string(),
                playlist_id: q("list"),
                playlist_index: None,
            })
        }
        Some("playlist") => {
            let id = q("list").ok_or_else(|| anyhow::anyhow!("no playlist ID in URL: {raw}"))?;
            Ok(UrlKind::Playlist {
                id,
                video_id: q("v"),
            })
        }
        Some("results") => {
            let query = q("search_query").unwrap_or_default();
            if query.is_empty() {
                bail!("no search query in URL: {raw}");
            }
            Ok(UrlKind::Search {
                query,
                count: 1,
                all: false,
                music: false,
            })
        }
        _ => {
            // channel-ish forms: /@handle[/tab], /channel/UC..[/tab],
            // /c/name[/tab], /user/name[/tab]
            if let Some(kind) = parse_channel_tab(&segments, &q("query")) {
                return Ok(kind);
            }
            bail!("unsupported YouTube URL: {raw}");
        }
    }
}

fn parse_channel_tab(segments: &[&str], query: &Option<String>) -> Option<UrlKind> {
    match segments.first().copied() {
        Some(s) if s.starts_with('@') => {
            let tab = segments.get(1).copied().unwrap_or("videos").to_string();
            Some(UrlKind::ChannelTab {
                channel: s.to_string(),
                tab,
                query: query.clone(),
            })
        }
        Some("channel") => {
            let ch = segments.get(1)?.to_string();
            let tab = segments.get(2).copied().unwrap_or("videos").to_string();
            Some(UrlKind::ChannelTab {
                channel: ch,
                tab,
                query: query.clone(),
            })
        }
        Some("c") | Some("user") => {
            let name = segments.get(1)?;
            let tab = segments.get(2).copied().unwrap_or("videos").to_string();
            Some(UrlKind::ChannelTab {
                channel: format!("byname:{name}"),
                tab,
                query: query.clone(),
            })
        }
        Some("feed") | Some("hashtag") => None,
        _ => None,
    }
}

fn parse_search_count(rest: &str) -> (usize, &str) {
    // ytsearch3query / ytsearchall3:query forms: leading digits
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        let n: usize = digits.parse().unwrap_or(1);
        (n.max(1), &rest[digits.len()..])
    } else {
        (1, rest)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistMode {
    Auto,
    Yes,
    No,
}

#[derive(Clone)]
pub struct ExtractOpts {
    pub clients: Vec<String>,
    pub po_token: Option<String>,
    pub visitor_data: Option<String>,
    pub hl: String,
    pub retries: usize,
    pub playlist_mode: PlaylistMode,
    pub quiet_warnings: bool,
    pub js_runtime: Option<std::sync::Arc<dyn JsRuntime>>,
    pub allow_unplayable_formats: bool,
}

impl Default for ExtractOpts {
    fn default() -> Self {
        Self {
            clients: clients::DEFAULT_ORDER
                .iter()
                .map(|s| s.to_string())
                .collect(),
            po_token: None,
            visitor_data: None,
            hl: "en".to_string(),
            retries: 3,
            playlist_mode: PlaylistMode::Auto,
            quiet_warnings: false,
            js_runtime: None,
            allow_unplayable_formats: false,
        }
    }
}

pub struct Extractor {
    pub http: reqwest::Client,
    /// Same as `http` but without `--add-header` default headers, for
    /// third-party fallback APIs (FxTwitter) that must not receive them.
    pub clean_http: reqwest::Client,
    pub jar: CookieJar,
    pub opts: ExtractOpts,
    solver: Option<signature::PlayerSolver>,
    solver_loaded: bool,
    visitor_data_cache: Option<String>,
    api_key: String,
    player_js_url: Option<String>,
}

impl Extractor {
    pub fn new(
        http: reqwest::Client,
        clean_http: reqwest::Client,
        jar: CookieJar,
        opts: ExtractOpts,
    ) -> Self {
        Self {
            http,
            clean_http,
            jar,
            opts,
            solver: None,
            solver_loaded: false,
            visitor_data_cache: None,
            api_key: clients::INNERTUBE_API_KEY.to_string(),
            player_js_url: None,
        }
    }

    pub fn warn(&self, msg: &str) {
        if !self.opts.quiet_warnings {
            eprintln!("WARNING: {msg}");
        }
    }

    fn cookie_header(&self, url: &url::Url) -> Option<String> {
        self.jar.header_for(url)
    }

    pub fn cookie_header_for_url(&self, url: &str) -> Option<String> {
        url::Url::parse(url)
            .ok()
            .and_then(|u| self.cookie_header(&u))
    }

    pub async fn get_text_pub(&self, url_str: &str) -> Result<String> {
        self.get_text(url_str).await
    }

    async fn get_text(&self, url_str: &str) -> Result<String> {
        let url = url::Url::parse(url_str)?;
        let cookie = self.cookie_header(&url);
        get_text_with_retries(&self.http, url_str, &BTreeMap::new(), cookie.as_deref(), 0).await
    }

    pub async fn extract(&mut self, raw_url: &str) -> Result<Info> {
        match sites::detect(raw_url) {
            sites::Site::Reddit => return sites::reddit::extract(self, raw_url).await,
            sites::Site::Twitter => return sites::twitter::extract(self, raw_url).await,
            sites::Site::Instagram => return sites::instagram::extract(self, raw_url).await,
            sites::Site::Pinterest => {
                return Box::pin(sites::pinterest::extract(self, raw_url)).await
            }
            sites::Site::Bluesky => return sites::bluesky::extract(self, raw_url).await,
            sites::Site::TikTok => return sites::tiktok::extract(self, raw_url).await,
            sites::Site::Vimeo => return sites::vimeo::extract(self, raw_url).await,
            sites::Site::Mastodon => return sites::mastodon::extract(self, raw_url).await,
            sites::Site::Twitch => return sites::twitch::extract(self, raw_url).await,
            sites::Site::Dailymotion => return sites::dailymotion::extract(self, raw_url).await,
            sites::Site::SoundCloud => return sites::soundcloud::extract(self, raw_url).await,
            sites::Site::Bandcamp => return sites::bandcamp::extract(self, raw_url).await,
            sites::Site::PeerTube => return sites::peertube::extract(self, raw_url).await,
            sites::Site::ArchiveOrg => return sites::archiveorg::extract(self, raw_url).await,
            sites::Site::Wikimedia => return sites::wikimedia::extract(self, raw_url).await,
            sites::Site::Kick => return sites::kick::extract(self, raw_url).await,
            sites::Site::Snapchat => return sites::snapchat::extract(self, raw_url).await,
            sites::Site::Telegram => return sites::telegram::extract(self, raw_url).await,
            sites::Site::Tumblr => return sites::tumblr::extract(self, raw_url).await,
            sites::Site::Bilibili => return sites::bilibili::extract(self, raw_url).await,
            sites::Site::Rumble => return sites::rumble::extract(self, raw_url).await,
            sites::Site::Niconico => return sites::niconico::extract(self, raw_url).await,
            sites::Site::Audius => return sites::audius::extract(self, raw_url).await,
            sites::Site::Mixcloud => return sites::mixcloud::extract(self, raw_url).await,
            sites::Site::Cda => return sites::cda::extract(self, raw_url).await,
            sites::Site::YouTube => {}
        }
        match parse_url_kind(raw_url)? {
            UrlKind::Video {
                id,
                playlist_id,
                playlist_index,
            } => {
                let want_playlist = match self.opts.playlist_mode {
                    PlaylistMode::Yes => playlist_id.is_some(),
                    PlaylistMode::No => false,
                    PlaylistMode::Auto => playlist_id.is_some(),
                };
                if want_playlist {
                    let pid = playlist_id.unwrap();
                    let pl = tab::extract_playlist(self, &pid).await?;
                    if let Some(_idx) = playlist_index {
                        // index is informational for full entries; flat
                        // entries get playlist_index assigned in cli layer.
                    }
                    return Ok(pl);
                }
                self.extract_video(&id, Some(raw_url)).await
            }
            UrlKind::Playlist { id, video_id } => match self.opts.playlist_mode {
                PlaylistMode::No => {
                    if let Some(vid) = video_id {
                        if is_video_id(&vid) {
                            return self.extract_video(&vid, Some(raw_url)).await;
                        }
                    }
                    self.warn("URL refers to a playlist, but --no-playlist was given and no video ID is present");
                    tab::extract_playlist(self, &id).await
                }
                _ => tab::extract_playlist(self, &id).await,
            },
            UrlKind::ChannelTab {
                channel,
                tab,
                query,
            } => tab::extract_channel_tab(self, &channel, &tab, query.as_deref()).await,
            UrlKind::Search {
                query,
                count,
                all,
                music,
            } => tab::extract_search(self, &query, count, all, music).await,
        }
    }

    /// Full video extraction: watch page (rich metadata) + merged
    /// Innertube player responses from several clients.
    pub async fn extract_video(
        &mut self,
        video_id: &str,
        original_url: Option<&str>,
    ) -> Result<Info> {
        let webpage_url = format!("https://www.youtube.com/watch?v={video_id}");
        // 1) watch page for rich metadata / visitor data / player URL.
        let mut watch_player: Option<Value> = None;
        let mut watch_html = String::new();
        match self.fetch_watch_page(video_id).await {
            Ok((html, pr)) => {
                watch_html = html;
                watch_player = pr;
            }
            Err(e) => {
                if !self.opts.quiet_warnings {
                    eprintln!(
                        "WARNING: failed to fetch watch page (continuing with player API): {e}"
                    );
                }
            }
        }
        if let Some(pr) = &watch_player {
            if let Some(vd) = pr
                .get("responseContext")
                .and_then(|r| r.get("visitorData"))
                .and_then(|v| v.as_str())
            {
                self.visitor_data_cache = Some(vd.to_string());
            }
        }
        if self.visitor_data_cache.is_none() {
            if let Some(vd) = self.opts.visitor_data.clone() {
                self.visitor_data_cache = Some(vd);
            }
        }

        let client_keys: Vec<String> = if self.opts.clients.is_empty() {
            clients::DEFAULT_ORDER
                .iter()
                .map(|s| s.to_string())
                .collect()
        } else {
            self.opts.clients.clone()
        };

        // 2) player responses per client.
        let mut raw_responses: Vec<(clients::Client, Value)> = Vec::new();
        let mut first_error: Option<String> = None;
        for key in &client_keys {
            let Some(client) = clients::by_key(key) else {
                self.warn(&format!("unknown player client: {key}"));
                continue;
            };
            match self.player_request(&client, video_id, None).await {
                Ok(resp) => {
                    let status = resp
                        .get("playabilityStatus")
                        .and_then(|p| p.get("status"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("");
                    if status == "OK" || status.is_empty() || resp.get("streamingData").is_some() {
                        raw_responses.push((client, resp));
                    } else if first_error.is_none() {
                        first_error = player::check_playable(&resp).err().map(|e| e.to_string());
                    }
                }
                Err(e) => {
                    if first_error.is_none() {
                        first_error = Some(e.to_string());
                    }
                }
            }
        }

        // Watch-page player response counts as a `web` response for
        // storyboards/captions/metadata (its ciphered formats are only
        // used if decipher succeeds).
        let web_client = clients::by_key("web").unwrap();

        // 3) solver if any ciphered formats exist.
        let has_cipher = raw_responses.iter().any(|(_, r)| contains_cipher(r))
            || watch_player.as_ref().map(contains_cipher).unwrap_or(false);
        if has_cipher {
            self.ensure_solver(watch_player.as_ref()).await;
        }

        let mut info = Info::new_video(video_id);
        info.webpage_url = Some(webpage_url.clone());
        info.original_url = original_url.map(|s| s.to_string());
        info.extractor = Some("youtube".to_string());
        info.extractor_key = Some("Youtube".to_string());

        // Metadata: watch page first (richest), then direct responses.
        if let Some(pr) = &watch_player {
            player::merge_player_metadata(&mut info, pr);
        }
        for (_, resp) in &raw_responses {
            player::merge_player_metadata(&mut info, resp);
        }
        if info.title.is_none() {
            if let Some(pr) = &watch_player {
                if let Ok(()) = player::check_playable(pr) {
                    // title missing but playable - continue, formats may exist
                } else if raw_responses.is_empty() {
                    // fall through to error below
                }
            }
        }
        // like count from watch html (best-effort)
        if info.like_count.is_none() && !watch_html.is_empty() {
            info.like_count = parse_like_count(&watch_html);
        }
        if info.is_live.is_none() {
            info.is_live = Some(false);
        }
        if info.live_status.is_none() {
            info.live_status = Some(if info.is_live == Some(true) {
                "is_live".to_string()
            } else {
                "not_live".to_string()
            });
        }
        if info.availability.is_none() {
            info.availability = Some("public".to_string());
        }
        if info.age_limit.is_none() {
            info.age_limit = Some(0);
        }

        // 4) formats, merged by format_id preferring higher-priority client.
        let mut by_id: BTreeMap<String, Format> = BTreeMap::new();
        let add_formats = |new_fmts: Vec<Format>, by_id: &mut BTreeMap<String, Format>| {
            for f in new_fmts {
                let replace = match by_id.get(&f.format_id) {
                    None => true,
                    Some(existing) => {
                        f.source_preference.unwrap_or(0) > existing.source_preference.unwrap_or(0)
                    }
                };
                if replace {
                    by_id.insert(f.format_id.clone(), f);
                }
            }
        };
        let po_token = self.opts.po_token.clone();
        for (client, resp) in &raw_responses {
            if let Some(sd) = resp.get("streamingData") {
                let fmts = player::parse_streaming_formats(
                    sd,
                    client,
                    client.priority,
                    self.solver.as_mut(),
                    self.opts
                        .js_runtime
                        .as_ref()
                        .map(|b| &**b as &dyn JsRuntime),
                    po_token.as_deref(),
                    self.opts.allow_unplayable_formats,
                );
                add_formats(fmts, &mut by_id);
            }
        }
        // watch-page (web) formats as supplements
        if let Some(pr) = &watch_player {
            if let Some(sd) = pr.get("streamingData") {
                let fmts = player::parse_streaming_formats(
                    sd,
                    &web_client,
                    web_client.priority,
                    self.solver.as_mut(),
                    self.opts
                        .js_runtime
                        .as_ref()
                        .map(|b| &**b as &dyn JsRuntime),
                    po_token.as_deref(),
                    self.opts.allow_unplayable_formats,
                );
                add_formats(fmts, &mut by_id);
                // storyboards only exist in the web response
                let sb = player::parse_storyboards(sd, info.duration);
                add_formats(sb, &mut by_id);
            }
        }

        if by_id.is_empty() {
            // surface a useful playability error when we have one
            if let Some(pr) = &watch_player {
                if let Err(e) = player::check_playable(pr) {
                    bail!("{}", e);
                }
            }
            if let Some(err) = first_error {
                bail!("{err}");
            }
            bail!("no formats found for video {video_id} (YouTube may be applying bot checks; try --cookies or a different --player-client)");
        }

        // filesize approx + sort ascending by rank (upstream -F order)
        let mut formats: Vec<Format> = by_id.into_values().collect();
        player::fill_filesize_approx(&mut formats, info.duration);
        // HLS formats for live streams
        if info.is_live == Some(true) {
            if let Some(hls_url) = raw_responses
                .iter()
                .filter_map(|(_, r)| {
                    r.get("streamingData")
                        .and_then(|sd| sd.get("hlsManifestUrl"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .next()
                .or_else(|| {
                    watch_player.as_ref().and_then(|pr| {
                        pr.get("streamingData")
                            .and_then(|sd| sd.get("hlsManifestUrl"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                    })
                })
            {
                match self.parse_hls_manifest_formats(&hls_url).await {
                    Ok(hls_fmts) => formats.extend(hls_fmts),
                    Err(e) => self.warn(&format!("failed to parse HLS manifest: {e}")),
                }
            }
        }
        formats.sort_by_key(crate::format_select::rank_key);
        info.formats = formats;

        // 5) captions: union across responses, watch page first.
        let mut subs: crate::model::SubtitleMap = BTreeMap::new();
        let mut autos: crate::model::SubtitleMap = BTreeMap::new();
        let mut merge_caps = |resp: &Value, key: &str| {
            let (s, a) = player::parse_captions(resp, key);
            for (k, v) in s {
                subs.entry(k).or_insert(v);
            }
            for (k, v) in a {
                autos.entry(k).or_insert(v);
            }
        };
        // Direct-client caption URLs are usable; web/watch-page URLs are
        // signed for a web session and usually return empty bodies here,
        // so only use web captions when no direct client has any.
        let direct_has_caps = raw_responses.iter().any(|(_, r)| {
            r.get("captions")
                .and_then(|c| c.get("playerCaptionsTracklistRenderer"))
                .and_then(|x| x.get("captionTracks"))
                .and_then(|v| v.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false)
        });
        if !direct_has_caps {
            if let Some(pr) = &watch_player {
                merge_caps(pr, "web");
            }
        }
        for (client, resp) in &raw_responses {
            merge_caps(resp, client.key);
        }
        info.subtitles = subs;
        info.automatic_captions = autos;

        // 6) ensure standard thumbnails exist when the API gave few.
        if info.thumbnails.is_empty() {
            info.thumbnails = standard_thumbnails(video_id);
        }
        player::annotate_thumbnails(&mut info.thumbnails);

        Ok(info)
    }

    async fn fetch_watch_page(&mut self, video_id: &str) -> Result<(String, Option<Value>)> {
        let url = format!("https://www.youtube.com/watch?v={video_id}");
        let parsed = url::Url::parse(&url)?;
        let cookie = self.cookie_header(&parsed);
        let mut headers = BTreeMap::new();
        headers.insert(
            "Accept-Language".to_string(),
            format!("{}-US,{};q=0.9", self.opts.hl, self.opts.hl),
        );
        headers.insert(
            "Referer".to_string(),
            "https://www.youtube.com/".to_string(),
        );
        let html = get_text_with_retries(
            &self.http,
            &url,
            &headers,
            cookie.as_deref(),
            self.opts.retries.max(1),
        )
        .await?;
        // visitor data + api key from ytcfg
        if let Some(vd) = Regex::new(r#""VISITOR_DATA":"([^"]+)""#)
            .ok()
            .and_then(|re| re.captures(&html))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
        {
            if self.visitor_data_cache.is_none() {
                self.visitor_data_cache = Some(vd);
            }
        }
        if let Some(k) = Regex::new(r#""INNERTUBE_API_KEY":"([^"]+)""#)
            .ok()
            .and_then(|re| re.captures(&html))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
        {
            self.api_key = k;
        }
        if let Some(js) = Regex::new(r#""jsUrl":"([^"]+)""#)
            .ok()
            .and_then(|re| re.captures(&html))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
        {
            self.player_js_url = Some(js);
        }
        let pr = player::extract_json_after(&html, "ytInitialPlayerResponse");
        Ok((html, pr))
    }

    /// POST youtubei/v1/player for one client. For JS-player clients,
    /// attaches `signatureTimestamp` from the player bundle when available.
    pub async fn player_request(
        &mut self,
        client: &clients::Client,
        video_id: &str,
        sts: Option<u64>,
    ) -> Result<Value> {
        let visitor = self.visitor_data_cache.clone().filter(|v| !v.is_empty());
        let mut body = json!({
            "context": client.context(visitor.as_deref(), &self.opts.hl),
            "videoId": video_id,
            "playbackContext": {"contentPlaybackContext": {"vis": 0, "splay": false}},
            "racyCheckOk": true,
            "contentCheckOk": true,
        });
        if client.requires_js_player {
            let sts_val = match sts {
                Some(v) => Some(v),
                None => {
                    // fetch sts from base.js (watch page player url cached
                    // in solver_signature_ts when available)
                    self.ensure_sts().await
                }
            };
            if let Some(v) = sts_val {
                body["playbackContext"]["contentPlaybackContext"]["signatureTimestamp"] = json!(v);
            }
        }
        self.innertube_post("player", &body, Some(client)).await
    }

    async fn ensure_sts(&mut self) -> Option<u64> {
        // Reuse solver timestamp if loaded; otherwise fetch watch page jsUrl
        // lazily. Best-effort: failure just means web client may UNPLAYABLE.
        if let Some(s) = &self.solver {
            return s.signature_timestamp;
        }
        self.ensure_solver(None).await;
        self.solver.as_ref().and_then(|s| s.signature_timestamp)
    }

    pub async fn ensure_solver(&mut self, _watch_player: Option<&Value>) {
        if self.solver_loaded {
            return;
        }
        self.solver_loaded = true;
        // Need the player JS URL: from a fresh watch-page fetch.
        let js_url = match self.fetch_player_js_url().await {
            Some(u) => u,
            None => return,
        };
        let full = if js_url.starts_with("http") {
            js_url
        } else {
            format!("https://www.youtube.com{js_url}")
        };
        match self.get_text(&full).await {
            Ok(js) => {
                let solver = signature::PlayerSolver::from_base_js(&js);
                if !solver.has_sig() && !solver.has_nsig() {
                    self.warn("could not extract signature/n functions from player JS (ciphered formats will be skipped; direct-URL clients still apply)");
                }
                self.solver = Some(solver);
            }
            Err(e) => {
                self.warn(&format!(
                    "failed to download player JS for deciphering: {e}"
                ));
            }
        }
    }

    async fn fetch_player_js_url(&mut self) -> Option<String> {
        if let Some(u) = &self.player_js_url {
            return Some(u.clone());
        }
        // Fallback: fetch any watch page and regex jsUrl (all watch pages
        // serve the same current player bundle).
        let html = self
            .get_text("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .await
            .ok()?;
        let js = Regex::new(r#""jsUrl":"([^"]+)""#)
            .ok()?
            .captures(&html)?
            .get(1)
            .map(|m| m.as_str().to_string())?;
        self.player_js_url = Some(js.clone());
        Some(js)
    }

    pub async fn innertube_post(
        &self,
        endpoint: &str,
        body: &Value,
        client: Option<&clients::Client>,
    ) -> Result<Value> {
        let url = format!(
            "https://www.youtube.com/youtubei/v1/{endpoint}?key={}&prettyPrint=false",
            self.api_key
        );
        let parsed = url::Url::parse(&url)?;
        let cookie = self.cookie_header(&parsed);
        let mut req = self.http.post(&url).json(body);
        if let Some(c) = client {
            req = req
                .header("X-YouTube-Client-Name", c.client_id.to_string())
                .header("X-YouTube-Client-Version", c.client_version)
                .header("User-Agent", c.user_agent)
                .header("Origin", "https://www.youtube.com");
        }
        if let Some(c) = cookie {
            req = req.header("Cookie", c);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("POST youtubei/v1/{endpoint}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("youtubei/v1/{endpoint} returned HTTP {}", status.as_u16());
        }
        let v: Value = serde_json::from_str(&text)
            .with_context(|| format!("parsing youtubei/v1/{endpoint} response"))?;
        Ok(v)
    }

    pub fn visitor_data(&self) -> Option<String> {
        self.visitor_data_cache
            .clone()
            .or_else(|| self.opts.visitor_data.clone())
    }

    /// Fetch+parse an HLS master/media manifest into formats (live).
    pub async fn parse_hls_manifest_formats(&self, manifest_url: &str) -> Result<Vec<Format>> {
        let text = self.get_text(manifest_url).await?;
        parse_hls_variants(&text, manifest_url)
    }
}

pub fn contains_cipher(v: &Value) -> bool {
    // cheap scan via serialization
    let s = serde_json::to_string(v).unwrap_or_default();
    s.contains("signatureCipher")
}

pub fn standard_thumbnails(video_id: &str) -> Vec<crate::model::Thumbnail> {
    let mut v = Vec::new();
    for (name, w, h) in [
        ("maxresdefault.jpg", 1280, 720),
        ("hqdefault.jpg", 480, 360),
        ("mqdefault.jpg", 320, 180),
        ("default.jpg", 120, 90),
    ] {
        v.push(crate::model::Thumbnail {
            url: format!("https://i.ytimg.com/vi/{video_id}/{name}"),
            width: Some(w),
            height: Some(h),
            id: Some(name.trim_end_matches(".jpg").to_string()),
            resolution: Some(format!("{w}x{h}")),
            preference: None,
        });
    }
    v
}

pub fn parse_like_count(html: &str) -> Option<i64> {
    // watch-page ytInitialData: "like this video along with 1,234,567 other people"
    let re = Regex::new(r"along with ([\d,]+) other").ok()?;
    let m = re.captures(html)?;
    m.get(1)?.as_str().replace(',', "").parse().ok()
}

/// Split `#EXT-X-STREAM-INF` attributes on commas, but not on commas
/// inside a quoted value such as `CODECS="mp4a.40.2,avc1.4d0020"`.
fn split_hls_attrs(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            ',' if !quoted => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub fn parse_hls_variants(manifest: &str, manifest_url: &str) -> Result<Vec<Format>> {
    let mut out = Vec::new();
    let itag_re = Regex::new(r"/itag/(\d+)/").unwrap();
    // Audio renditions declared via EXT-X-MEDIA (e.g. Twitter amplify):
    // variants referencing them carry video-only segment playlists, so
    // the rendition gets its own format for the merge pipeline.
    let mut audio_groups: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for line in manifest.lines() {
        if let Some(attrs) = line.trim().strip_prefix("#EXT-X-MEDIA:") {
            let mut map = BTreeMap::new();
            for part in split_hls_attrs(attrs) {
                if let Some((k, v)) = part.split_once('=') {
                    map.insert(k.trim().to_string(), v.trim().trim_matches('"').to_string());
                }
            }
            if map.get("TYPE").map(|s| s.as_str()) == Some("AUDIO") {
                if let (Some(group), Some(uri)) = (map.get("GROUP-ID"), map.get("URI")) {
                    audio_groups.insert(group.clone(), (uri.clone(), map.get("LANGUAGE").cloned()));
                }
            }
        }
    }
    let mut emitted_audio_groups = std::collections::HashSet::new();
    let mut pending: Option<BTreeMap<String, String>> = None;
    for line in manifest.lines() {
        let line = line.trim();
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let mut map = BTreeMap::new();
            for part in split_hls_attrs(attrs) {
                if let Some((k, v)) = part.split_once('=') {
                    map.insert(k.trim().to_string(), v.trim().trim_matches('"').to_string());
                }
            }
            pending = Some(map);
        } else if !line.is_empty() && !line.starts_with('#') {
            if let Some(attrs) = pending.take() {
                let variant_url = resolve_relative(manifest_url, line);
                let bandwidth: f64 = attrs
                    .get("AVERAGE-BANDWIDTH")
                    .or(attrs.get("BANDWIDTH"))
                    .and_then(|b| b.parse().ok())
                    .unwrap_or(0.0);
                let (width, height) = attrs
                    .get("RESOLUTION")
                    .and_then(|r| {
                        let mut it = r.split('x');
                        let w = it.next()?.parse::<i64>().ok()?;
                        let h = it.next()?.parse::<i64>().ok()?;
                        Some((Some(w), Some(h)))
                    })
                    .unwrap_or((None, None));
                let fps: Option<f64> = attrs.get("FRAME-RATE").and_then(|f| f.parse().ok());
                let codecs = attrs.get("CODECS").cloned().unwrap_or_default();
                let codec_list: Vec<&str> = codecs.split(',').map(|c| c.trim()).collect();
                let mut vc = "none".to_string();
                let mut ac = "none".to_string();
                for c in &codec_list {
                    if c.starts_with("avc")
                        || c.starts_with("vp")
                        || c.starts_with("av01")
                        || c.starts_with("hvc")
                        || c.starts_with("hev")
                    {
                        if vc == "none" {
                            vc = c.to_string();
                        }
                    } else if (c.starts_with("mp4a")
                        || c.starts_with("opus")
                        || c.starts_with("ac-3")
                        || c.starts_with("ec-3"))
                        && ac == "none"
                    {
                        ac = c.to_string();
                    }
                }
                let itag = itag_re
                    .captures(&variant_url)
                    .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
                    .unwrap_or_else(|| format!("hls{}", out.len()));
                let ext = if vc.starts_with("avc") || ac.starts_with("mp4a") {
                    "mp4"
                } else {
                    "ts"
                };
                // Variant with a separate audio rendition: its own
                // playlist is video-only despite CODECS listing audio.
                let audio_group = attrs.get("AUDIO").filter(|g| audio_groups.contains_key(*g));
                let mut f = Format::new(itag, ext);
                f.protocol = "m3u8".to_string();
                f.vcodec = vc;
                f.acodec = if audio_group.is_some() {
                    "none".to_string()
                } else {
                    ac
                };
                f.width = width;
                f.height = height;
                f.fps = fps;
                f.tbr = Some(bandwidth / 1000.0);
                f.url = Some(variant_url.clone());
                f.manifest_url = Some(variant_url);
                f.resolution = match (width, height) {
                    (Some(w), Some(h)) => Some(format!("{w}x{h}")),
                    (_, Some(h)) => Some(format!("{h}p")),
                    _ => None,
                };
                f.format = Some(f.describe());
                out.push(f);
                if let Some(group) = audio_group {
                    if emitted_audio_groups.insert(group.clone()) {
                        let (uri, language) = audio_groups[group].clone();
                        let rendition_url = resolve_relative(manifest_url, &uri);
                        let abr: Option<f64> = group
                            .rsplit('-')
                            .next()
                            .and_then(|n| n.parse::<f64>().ok())
                            .filter(|v| *v > 100.0)
                            .map(|v| v / 1000.0);
                        let acodec = codec_list
                            .iter()
                            .find(|c| {
                                c.starts_with("mp4a")
                                    || c.starts_with("opus")
                                    || c.starts_with("ac-3")
                                    || c.starts_with("ec-3")
                            })
                            .copied()
                            .unwrap_or("mp4a.40.2");
                        let mut af = Format::new(format!("audio-{group}"), "m4a");
                        af.protocol = "m3u8".to_string();
                        af.vcodec = "none".to_string();
                        af.acodec = acodec.to_string();
                        af.abr = abr;
                        af.tbr = abr;
                        af.language = language;
                        af.url = Some(rendition_url.clone());
                        af.manifest_url = Some(rendition_url);
                        af.source_preference = Some(40);
                        af.format = Some(af.describe());
                        out.push(af);
                    }
                }
            }
        }
    }
    Ok(out)
}

fn resolve_relative(base: &str, rel: &str) -> String {
    if rel.starts_with("http") {
        return rel.to_string();
    }
    match url::Url::parse(base).and_then(|b| b.join(rel)) {
        Ok(u) => u.to_string(),
        Err(_) => rel.to_string(),
    }
}

pub fn duration_text_to_seconds(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split(':').collect();
    let mut total = 0f64;
    for p in &parts {
        total = total * 60.0 + p.parse::<f64>().ok()?;
    }
    Some(total)
}

pub fn _fmt_duration(d: f64) -> String {
    format_duration_string(d)
}

pub fn web_context(extractor: &Extractor) -> Value {
    let web = clients::by_key("web").unwrap();
    web.context(extractor.visitor_data().as_deref(), &extractor.opts.hl)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_kinds() {
        assert!(matches!(
            parse_url_kind("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap(),
            UrlKind::Video { .. }
        ));
        assert!(matches!(
            parse_url_kind("https://youtu.be/dQw4w9WgXcQ?t=42").unwrap(),
            UrlKind::Video { .. }
        ));
        assert!(matches!(
            parse_url_kind("https://www.youtube.com/shorts/dQw4w9WgXcQ").unwrap(),
            UrlKind::Video { .. }
        ));
        assert!(matches!(
            parse_url_kind("https://www.youtube.com/playlist?list=PLabc").unwrap(),
            UrlKind::Playlist { .. }
        ));
        assert!(matches!(
            parse_url_kind("ytsearch5:lofi beats").unwrap(),
            UrlKind::Search { count: 5, .. }
        ));
        assert!(matches!(
            parse_url_kind("https://www.youtube.com/@RickAstley/videos").unwrap(),
            UrlKind::ChannelTab { .. }
        ));
        assert!(parse_url_kind("https://vimeo.com/123").is_err());
        assert!(parse_url_kind("https://www.youtube.com/clip/Ugku123").is_err());
    }

    #[test]
    fn hls_variants_parse() {
        let m = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.64001f,mp4a.40.2\"\nhttps://example.com/itag/18/pl.m3u8\n";
        let fs = parse_hls_variants(m, "https://example.com/master.m3u8").unwrap();
        assert_eq!(fs.len(), 1);
        assert_eq!(fs[0].format_id, "18");
        assert_eq!(fs[0].height, Some(360));
        assert_eq!(fs[0].acodec, "mp4a.40.2");
    }

    #[test]
    fn hls_variants_with_audio_group() {
        let m = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio-128000\",URI=\"/a/128000.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=3340089,RESOLUTION=1920x1080,CODECS=\"mp4a.40.2,avc1.640032\",AUDIO=\"audio-128000\"\nhttps://e.com/v/1080.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=885011,RESOLUTION=1280x720,CODECS=\"mp4a.40.2,avc1.640028\",AUDIO=\"audio-128000\"\nhttps://e.com/v/720.m3u8\n";
        let fs = parse_hls_variants(m, "https://e.com/master.m3u8").unwrap();
        assert_eq!(fs.len(), 3);
        let video = fs.iter().find(|f| f.format_id == "hls0").unwrap();
        assert_eq!(video.acodec, "none");
        let audio = fs
            .iter()
            .find(|f| f.format_id == "audio-audio-128000")
            .unwrap();
        assert_eq!(audio.acodec, "mp4a.40.2");
        assert_eq!(audio.abr, Some(128.0));
        assert_eq!(audio.url.as_deref(), Some("https://e.com/a/128000.m3u8"));
    }
}
