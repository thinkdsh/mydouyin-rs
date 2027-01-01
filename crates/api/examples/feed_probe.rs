use std::path::PathBuf;

use mydouyin_api::client::{DouyinClient, UA};
use mydouyin_api::feed::{parse_feed, FEED_PATH};
use mydouyin_api::http::HttpProfile;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut profile = HttpProfile::RustlsH2;
    let mut print_url = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                i += 1;
                let name = args.get(i).map(String::as_str).unwrap_or("rustls-h2");
                profile = HttpProfile::parse(name).unwrap_or_else(|| {
                    eprintln!("unknown profile {name}; use rustls-h2|rustls-h1|native-h1");
                    std::process::exit(2);
                });
            }
            "--print-url" => print_url = true,
            _ => {}
        }
        i += 1;
    }
    let config_dir = std::env::var_os("MYDOUYIN_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("mydouyin-rs-dev"));
    let mut client = DouyinClient::new(profile, config_dir);
    println!("profile={}", profile.name());
    let extra =
        "count=10&refresh_index=1&video_type_select=1&aweme_pc_rec_raw_data=%7B%7D&globalwid=&pull_type=0";
    match client.get_raw(FEED_PATH, extra) {
        Ok(bytes) => {
            println!("http=200 bytes={}", bytes.len());
            match parse_feed(&bytes) {
                Ok(items) => {
                    println!("items={} (ads filtered)", items.len());
                    for it in items.iter().take(3) {
                        println!(
                            "  id={} author={} desc={}",
                            it.id,
                            it.author,
                            it.desc.chars().take(24).collect::<String>()
                        );
                    }
                    if print_url {
                        if let Some(it) = items.first() {
                            println!("PLAY_URL={}", it.play_url);
                            for b in &it.backup_urls {
                                println!("BACKUP_URL={b}");
                            }
                        }
                    }
                    if items.is_empty() {
                        eprintln!("WARN: JSON ok but no playable items");
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("parse failed: {e}");
                    println!(
                        "first120={}",
                        String::from_utf8_lossy(&bytes[..bytes.len().min(120)])
                    );
                    std::process::exit(1);
                }
            }
        }
        Err(e) => {
            eprintln!("FAILED profile={} err={e}", profile.name());
            std::process::exit(1);
        }
    }
    let _ = UA;
}
