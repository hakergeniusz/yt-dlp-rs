//! SponsorBlock integration: fetch segments for a video and expose them
//! for chapter marking / segment removal postprocessing.

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Segment {
    pub segment: [f64; 2],
    pub category: String,
    pub action_type: Option<String>,
    pub video_duration: Option<f64>,
}

pub const CATEGORIES: &[&str] = &[
    "sponsor",
    "intro",
    "outro",
    "interaction",
    "selfpromo",
    "preview",
    "music_offtopic",
    "poi_highlight",
];

pub async fn fetch_segments(
    client: &reqwest::Client,
    api_base: &str,
    video_id: &str,
    categories: &[String],
) -> Result<Vec<Segment>> {
    let cats = if categories.is_empty() || categories.iter().any(|c| c == "default") {
        CATEGORIES.iter().map(|s| s.to_string()).collect::<Vec<_>>()
    } else {
        categories.to_vec()
    };
    let url = format!(
        "{}/api/skipSegments?videoID={}&categories={}",
        api_base.trim_end_matches('/'),
        percent_encoding::utf8_percent_encode(video_id, percent_encoding::NON_ALPHANUMERIC),
        percent_encoding::utf8_percent_encode(&cats.join(","), percent_encoding::NON_ALPHANUMERIC)
    );
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("fetching SponsorBlock segments for {video_id}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Vec::new());
    }
    if !resp.status().is_success() {
        anyhow::bail!("SponsorBlock API returned HTTP {}", resp.status().as_u16());
    }
    let segs: Vec<Segment> = resp.json().await.context("parsing SponsorBlock response")?;
    Ok(segs
        .into_iter()
        .filter(|s| s.action_type.as_deref() != Some("full"))
        .collect())
}

pub fn chapter_title(template: &str, category: &str) -> String {
    let pretty = match category {
        "sponsor" => "Sponsored segment",
        "intro" => "Intro",
        "outro" => "Endcards / Credits",
        "interaction" => "Interaction reminder",
        "selfpromo" => "Unpaid self promotion",
        "preview" => "Preview / recap",
        "music_offtopic" => "Non-music section",
        "poi_highlight" => "Highlight",
        other => other,
    };
    template
        .replace("%(category)s", category)
        .replace("%(name)s", pretty)
        .replace("%(category_names)s", pretty)
}

pub fn to_chapters(
    segments: &[Segment],
    chapter_title_tmpl: &str,
    duration: Option<f64>,
) -> Vec<(f64, f64, String)> {
    let mut segs: Vec<(f64, f64, String)> = segments
        .iter()
        .map(|s| {
            (
                s.segment[0],
                s.segment[1],
                chapter_title(chapter_title_tmpl, &s.category),
            )
        })
        .collect();
    segs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut chapters = Vec::new();
    let mut cursor = 0.0f64;
    for (s, e, title) in &segs {
        if cursor < *s {
            chapters.push((cursor, *s, "Normal".to_string()));
        }
        chapters.push((*s, *e, title.clone()));
        cursor = *e;
    }
    if let Some(d) = duration {
        if cursor < d {
            chapters.push((cursor, d, "Normal".to_string()));
        }
    }
    chapters
}
