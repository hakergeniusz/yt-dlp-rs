#![forbid(unsafe_code)]

use clap::Parser;
use yt_dlp_rs::cli::Opts;
use yt_dlp_rs::config;

fn main() {
    let raw: Vec<String> = std::env::args().collect();
    let argv = merge_config_args(raw);
    let opts = match Opts::try_parse_from(&argv) {
        Ok(o) => o,
        Err(e) => {
            let _ = e.print();
            std::process::exit(e.exit_code());
        }
    };
    let code = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map(|rt| rt.block_on(yt_dlp_rs::app::run(opts)))
        .unwrap_or_else(|e| {
            eprintln!("ERROR: failed to start async runtime: {e}");
            1
        });
    std::process::exit(code);
}

/// Prepend config-file tokens (unless --ignore-config or --help/--version).
fn merge_config_args(raw: Vec<String>) -> Vec<String> {
    if raw.len() <= 1 {
        return raw;
    }
    let args = &raw[1..];
    let has_flag = |name: &str| {
        args.iter()
            .any(|a| a == name || a.starts_with(&format!("{name}=")))
    };
    if has_flag("--ignore-config")
        || has_flag("--help")
        || has_flag("-h")
        || has_flag("--version")
        || has_flag("-V")
    {
        return raw;
    }
    // explicit --config-location (also handled by clap later; here we just load it)
    let mut explicit: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--config-location" {
            explicit = args.get(i + 1).cloned();
            break;
        }
        if let Some(v) = args[i].strip_prefix("--config-location=") {
            explicit = Some(v.to_string());
            break;
        }
        i += 1;
    }
    let mut tokens: Vec<String> = Vec::new();
    if let Some(path) = explicit {
        match std::fs::read_to_string(&path) {
            Ok(text) => tokens = config::parse_config_text(&text),
            Err(e) => {
                eprintln!("WARNING: could not read config file {path}: {e}");
            }
        }
    } else {
        for cand in config::default_config_locations() {
            if cand.is_file() {
                if let Ok(text) = std::fs::read_to_string(&cand) {
                    tokens = config::parse_config_text(&text);
                }
                break;
            }
        }
    }
    if tokens.is_empty() {
        return raw;
    }
    let mut out = vec![raw[0].clone()];
    out.extend(tokens);
    out.extend(args.iter().cloned());
    out
}
