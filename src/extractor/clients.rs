//! InnerTube client definitions. YouTube returns very different format
//! sets (and signature/PO-token requirements) per client identity, so we
//! query several clients and merge by itag - the same strategy upstream
//! uses, with our own ordering based on which clients currently hand out
//! directly downloadable URLs (verified Dec 2026):
//!
//! - `visionos` / `android_vr`: adaptive formats with plain `url`s.
//! - `android`: combined itag 18 with a plain `url` (adaptive are SABR).
//! - `ios`: HLS manifest + SABR adaptive slots (no plain urls today).
//! - `ios_producer`: a small set of H.264/mp4a plain-url formats.
//! - `web` / `tv*`: need the JS player (signature/`n` solving, `sts`).
//!
//! Client versions drift; bumping a version here is usually the fix when
//! extraction regresses.

use serde_json::{json, Value};

pub const INNERTUBE_API_KEY: &str = "AIzaSyAO_FJ2SlqU8Q4STEHLGCilw_Y9_11qcW8";

#[derive(Debug, Clone, Copy)]
pub struct Client {
    /// our key, e.g. `visionos`
    pub key: &'static str,
    pub client_name: &'static str,
    pub client_version: &'static str,
    /// numeric `X-YouTube-Client-Name`
    pub client_id: u32,
    pub user_agent: &'static str,
    pub requires_js_player: bool,
    /// preferred earlier = merged first / higher `source_preference`
    pub priority: i64,
}

pub const CLIENTS: &[Client] = &[
    Client {
        key: "visionos",
        client_name: "VISIONOS",
        client_version: "1.02",
        client_id: 101,
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
        requires_js_player: false,
        priority: 100,
    },
    Client {
        key: "android_vr",
        client_name: "ANDROID_VR",
        client_version: "1.65.10",
        client_id: 28,
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
        requires_js_player: false,
        priority: 90,
    },
    Client {
        key: "android",
        client_name: "ANDROID",
        client_version: "21.26.364",
        client_id: 3,
        user_agent: "com.google.android.youtube/21.26.364 (Linux; U; Android 11) gzip",
        requires_js_player: false,
        priority: 80,
    },
    Client {
        key: "ios",
        client_name: "IOS",
        client_version: "21.26.4",
        client_id: 5,
        user_agent: "com.google.ios.youtube/21.26.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        requires_js_player: false,
        priority: 70,
    },
    Client {
        key: "ios_producer",
        client_name: "IOS_PRODUCER",
        client_version: "0.147.945",
        client_id: 92,
        user_agent: "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        requires_js_player: false,
        priority: 60,
    },
    Client {
        key: "tv",
        client_name: "TVHTML5",
        client_version: "7.20260707.07.00",
        client_id: 7,
        user_agent: "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (unlike Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)",
        requires_js_player: true,
        priority: 50,
    },
    Client {
        key: "web",
        client_name: "WEB",
        client_version: "2.20260708.00.00",
        client_id: 1,
        user_agent: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        requires_js_player: true,
        priority: 40,
    },
    Client {
        key: "mweb",
        client_name: "MWEB",
        client_version: "2.20260708.05.00",
        client_id: 2,
        user_agent: "Mozilla/5.0 (iPad; CPU OS 16_7_10 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/16.6 Mobile/15E148 Safari/604.1,gzip(gfe)",
        requires_js_player: true,
        priority: 30,
    },
    Client {
        key: "web_embedded",
        client_name: "WEB_EMBEDDED_PLAYER",
        client_version: "2.20260708.00.00",
        client_id: 56,
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/15.5 Safari/605.1.15,gzip(gfe)",
        requires_js_player: true,
        priority: 20,
    },
];

/// Default client order for a normal (logged-out) extraction. `web`/`tv`
/// are attempted only when the caller asks for them or when no direct
/// client yields formats, since they need JS solving and often a PO token.
pub const DEFAULT_ORDER: &[&str] = &["visionos", "android_vr", "android", "ios_producer", "ios"];

pub fn by_key(key: &str) -> Option<Client> {
    CLIENTS.iter().copied().find(|c| c.key == key)
}

impl Client {
    /// Build the `context.client` object for this client.
    pub fn context_client(&self, visitor_data: Option<&str>, hl: &str) -> Value {
        let mut client = json!({
            "clientName": self.client_name,
            "clientVersion": self.client_version,
            "hl": hl,
            "gl": "US",
            "userAgent": self.user_agent,
        });
        let mut extra: Vec<(&str, Value)> = Vec::new();
        match self.key {
            "visionos" => {
                extra = vec![
                    ("deviceMake", json!("Apple")),
                    ("deviceModel", json!("RealityDevice17,1")),
                    ("osName", json!("visionOS")),
                    ("osVersion", json!("26.5.23O471")),
                ];
            }
            "android_vr" => {
                extra = vec![
                    ("deviceMake", json!("Oculus")),
                    ("deviceModel", json!("Quest 3")),
                    ("androidSdkVersion", json!(32)),
                    ("osName", json!("Android")),
                    ("osVersion", json!("12L")),
                ];
            }
            "android" => {
                extra = vec![
                    ("androidSdkVersion", json!(30)),
                    ("osName", json!("Android")),
                    ("osVersion", json!("11")),
                ];
            }
            "ios" | "ios_producer" => {
                extra = vec![
                    ("deviceMake", json!("Apple")),
                    ("deviceModel", json!("iPhone16,2")),
                    ("osName", json!("iPhone")),
                    ("osVersion", json!("18.3.2.22D82")),
                ];
            }
            _ => {}
        }
        for (k, v) in extra {
            client
                .as_object_mut()
                .expect("client json object")
                .insert(k.to_string(), v);
        }
        if let Some(vd) = visitor_data {
            if !vd.is_empty() {
                client
                    .as_object_mut()
                    .expect("client json object")
                    .insert("visitorData".to_string(), json!(vd));
            }
        }
        client
    }

    pub fn context(&self, visitor_data: Option<&str>, hl: &str) -> Value {
        let mut ctx = json!({ "client": self.context_client(visitor_data, hl) });
        if self.key == "web_embedded" {
            ctx.as_object_mut().unwrap().insert(
                "thirdParty".to_string(),
                json!({"embedUrl": "https://www.reddit.com/"}),
            );
        }
        ctx
    }
}
