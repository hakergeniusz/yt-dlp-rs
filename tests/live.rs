//! Live differential tests against the real YouTube site.
//!
//! Ignored by default (network + YouTube volatility). Run with:
//!   YTDLPRS_LIVE=1 cargo test --test live -- --ignored
//!
//! They compare this tool's own output against committed expectations
//! derived from upstream yt-dlp's behaviour at the time of writing:
//! format-id sets for `-F` and core info-dict fields for `-j`. Signed
//! media URLs are intentionally NOT compared (they are ephemeral).

use std::process::Command;

fn bin() -> String {
    let mut p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // Tests run against the debug binary in the local target dir; when
    // CARGO_TARGET_DIR is set, cargo places the binary there.
    let target = std::env::var("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| p.join("target"));
    let exe = target.join("debug/yt-dlp-rs");
    if exe.is_file() {
        return exe.to_string_lossy().into_owned();
    }
    p.push("target/debug/yt-dlp-rs");
    p.to_string_lossy().into_owned()
}

fn run(args: &[&str]) -> String {
    let out = Command::new(bin())
        .args(args)
        .output()
        .expect("running yt-dlp-rs binary (cargo build first)");
    assert!(
        out.status.success(),
        "yt-dlp-rs failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn live_enabled() -> bool {
    std::env::var("YTDLPRS_LIVE")
        .map(|v| v == "1")
        .unwrap_or(false)
}

#[test]
#[ignore = "requires network; run with YTDLPRS_LIVE=1"]
fn info_dict_core_fields() {
    if !live_enabled() {
        return;
    }
    let json = run(&["-j", "https://www.youtube.com/watch?v=dQw4w9WgXcQ"]);
    let info: serde_json::Value = serde_json::from_str(json.trim()).expect("valid info JSON");
    assert_eq!(info["id"], "dQw4w9WgXcQ");
    assert_eq!(info["duration"], 213.0);
    assert_eq!(info["view_count"].as_i64().unwrap() > 1_000_000_000, true);
    assert!(info["title"]
        .as_str()
        .unwrap()
        .contains("Never Gonna Give You Up"));
    let formats = info["formats"].as_array().unwrap();
    for id in ["18", "137", "140", "251", "313"] {
        assert!(
            formats.iter().any(|f| f["format_id"] == id),
            "missing expected format {id}"
        );
    }
    assert!(info["subtitles"]["en"].is_array());
}

#[test]
#[ignore = "requires network; run with YTDLPRS_LIVE=1"]
fn format_listing_covers_known_itags() {
    if !live_enabled() {
        return;
    }
    let table = run(&["-F", "https://youtu.be/dQw4w9WgXcQ"]);
    for id in ["18", "137", "140", "251", "313", "401"] {
        assert!(table.contains(id), "format table missing itag {id}");
    }
    assert!(table.contains("3840x2160"));
    assert!(table.contains("1920x1080"));
}

#[test]
#[ignore = "requires network; run with YTDLPRS_LIVE=1"]
fn playlist_flat_entries() {
    if !live_enabled() {
        return;
    }
    let json = run(&[
        "-J",
        "--flat-playlist",
        "https://www.youtube.com/playlist?list=PLt5yu3-wZAlSLRHmI1qNm0wjyVNWw1pCU",
    ]);
    let info: serde_json::Value = serde_json::from_str(json.trim()).expect("valid playlist JSON");
    assert_eq!(info["_type"], "playlist");
    let entries = info["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], "aqz-KE-bpKQ");
}
