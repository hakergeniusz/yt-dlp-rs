//! Info-dict model: the typed equivalent of yt-dlp's info dict, restricted
//! to the fields the YouTube extractor produces and callers branch on.
//! Serializes to the same JSON field names as upstream (`-j` compatible).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type SubtitleMap = BTreeMap<String, Vec<SubtitleFormat>>;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Fragment {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_sponsor_block: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Format {
    pub format_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_note: Option<String>,
    pub ext: String,
    #[serde(default = "default_protocol")]
    pub protocol: String,
    /// `"none"` for video-only, mirroring upstream's info dict.
    pub acodec: String,
    pub vcodec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tbr: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vbr: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abr: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asr: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesize: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesize_approx: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fragments: Vec<Fragment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language_preference: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preference: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_preference: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic_range: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_channels: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_drm: Option<bool>,
    /// Human-readable one-liner (`"137 - 1920x1080 (1080p)"`), like upstream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// storyboard sprite template fields (protocol `mhtml`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<i64>,
    /// Per-format HTTP headers needed to fetch `url` (not serialized by name
    /// upstream either - it uses `http_headers`, kept for compatibility).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub http_headers: BTreeMap<String, String>,
    /// InnerTube client that produced this format (internal bookkeeping).
    #[serde(skip)]
    pub client: Option<String>,
    /// Dubbed-audio track id, when the format is one dubbed audio track.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_track: Option<AudioTrack>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AudioTrack {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_is_default: Option<bool>,
}

fn default_protocol() -> String {
    "https".to_string()
}

impl Format {
    pub fn new(format_id: impl Into<String>, ext: impl Into<String>) -> Self {
        Self {
            format_id: format_id.into(),
            ext: ext.into(),
            acodec: "none".to_string(),
            vcodec: "none".to_string(),
            protocol: default_protocol(),
            ..Default::default()
        }
    }

    pub fn has_video(&self) -> bool {
        self.vcodec != "none" && !self.vcodec.is_empty()
    }
    pub fn has_audio(&self) -> bool {
        self.acodec != "none" && !self.acodec.is_empty()
    }
    pub fn is_storyboard(&self) -> bool {
        self.protocol == "mhtml" || self.format_note.as_deref() == Some("storyboard")
    }
    /// Still-image formats produced by image hosts (Instagram, Reddit
    /// galleries). They have no audio/video codecs but must be selectable.
    pub fn is_image(&self) -> bool {
        matches!(
            self.ext.as_str(),
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp"
        )
    }
    pub fn is_muxed(&self) -> bool {
        self.has_video() && self.has_audio()
    }
    pub fn bitrate(&self) -> f64 {
        self.tbr.or(self.vbr).unwrap_or(0.0) + self.abr.unwrap_or(0.0)
    }
    pub fn size_approx(&self) -> u64 {
        self.filesize.or(self.filesize_approx).unwrap_or(0)
    }
    pub fn resolution_str(&self) -> String {
        match (self.width, self.height) {
            (Some(w), Some(h)) => format!("{w}x{h}"),
            (_, Some(h)) => format!("{h}p"),
            _ => "audio only".to_string(),
        }
    }
    /// `format` human string, following upstream's shape loosely.
    pub fn describe(&self) -> String {
        if let Some(f) = &self.format {
            return f.clone();
        }
        let mut s = format!("{} - {}", self.format_id, self.ext);
        if let Some(h) = self.height {
            s.push_str(&format!(" - {}x{} ({}p)", self.width.unwrap_or(0), h, h));
        }
        if self.has_video() && self.has_audio() {
            s.push_str(" (muxed)");
        }
        s
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Thumbnail {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preference: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubtitleFormat {
    pub ext: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(rename = "__yt_dlp_client", skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
}

/// One selected download unit: a single format, or several formats to merge.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum SelectedFormat {
    Single(Format),
    Merged(Vec<Format>),
}

impl SelectedFormat {
    pub fn formats(&self) -> &[Format] {
        match self {
            SelectedFormat::Single(f) => std::slice::from_ref(f),
            SelectedFormat::Merged(fs) => fs,
        }
    }
    pub fn primary(&self) -> &Format {
        &self.formats()[0]
    }
    pub fn is_merge(&self) -> bool {
        matches!(self, SelectedFormat::Merged(_))
    }
    /// Extensions of the parts, e.g. `["mp4", "m4a"]`.
    pub fn exts(&self) -> Vec<String> {
        self.formats().iter().map(|f| f.ext.clone()).collect()
    }
}

/// The info dict. Every field is optional except `id`/`title`/`extractor`
/// because partial entries (flat playlist entries) legitimately lack them.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Info {
    #[serde(rename = "_type", skip_serializing_if = "Option::is_none")]
    pub typ: Option<String>,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ext: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extractor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extractor_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webpage_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_string: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub like_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dislike_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uploader: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uploader_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uploader_url: Option<String>,
    /// `YYYYMMDD`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_live: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playable_in_embed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_limit: Option<i64>,
    #[serde(default = "default_formats", skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<Format>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thumbnails: Vec<Thumbnail>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subtitles: SubtitleMap,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub automatic_captions: SubtitleMap,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_subtitles: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chapters: Option<Vec<serde_json::Value>>,
    // playlist plumbing
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_automatic: Option<bool>,
    /// requested (selected) format fields, filled at download/print time
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_formats: Vec<Format>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<Info>,
    /// Was this info produced by a flat (lazy) extraction? Internal only.
    #[serde(skip)]
    pub is_flat: bool,
    /// Original URL this entry came from (flat entries carry it).
    #[serde(skip)]
    pub flat_url: Option<String>,
}

fn default_formats() -> Vec<Format> {
    Vec::new()
}

impl Info {
    pub fn new_video(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            extractor: Some("youtube".to_string()),
            extractor_key: Some("Youtube".to_string()),
            typ: Some("video".to_string()),
            ..Default::default()
        }
    }
    pub fn is_playlist(&self) -> bool {
        self.typ.as_deref() == Some("playlist")
    }
    pub fn best_thumbnail(&self) -> Option<&Thumbnail> {
        self.thumbnails.iter().max_by_key(|t| {
            (
                t.preference.unwrap_or(0),
                t.width.unwrap_or(0) * t.height.unwrap_or(0),
                t.height.unwrap_or(0),
            )
        })
    }
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        // Match upstream: `formats` is always present for videos.
        if let serde_json::Value::Object(ref mut m) = v {
            m.entry("formats".to_string())
                .or_insert_with(|| serde_json::json!([]));
        }
        v
    }
    /// Fill `format`/`format_id`/`protocol`/`ext` from a selection, the way
    /// upstream does before templating filenames.
    pub fn apply_selection(&mut self, sel: &SelectedFormat, final_ext: &str) {
        let parts = sel.formats();
        self.format_id = Some(
            parts
                .iter()
                .map(|f| f.format_id.clone())
                .collect::<Vec<_>>()
                .join("+"),
        );
        self.format = Some(
            parts
                .iter()
                .map(|f| f.describe())
                .collect::<Vec<_>>()
                .join("+"),
        );
        self.protocol = parts.first().map(|f| f.protocol.clone());
        self.ext = Some(final_ext.to_string());
        self.requested_formats = parts.to_vec();
    }
}

pub fn format_duration_string(secs: f64) -> String {
    let total = secs.round() as i64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}
