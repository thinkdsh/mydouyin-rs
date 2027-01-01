//! M2 写签名页探针示例。
//!
//! 用法：
//!   write_page_probe --user-data-dir <dir> [--cookies] [--page-get] [--idle-test]
//!
//! 安全约定：终端输出绝不包含 Cookie 值 / session / 签名 query，只输出步骤结果、
//! 字节数、错误类型、Cookie 名称与长度。本探针不执行任何真实写操作。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use mydouyin_api::web::{WebPage, WebPageError};
use mydouyin_web::write_page::WritePageHost;

const FEED_PATH: &str = "/aweme/v1/web/tab/feed/?device_platform=webapp&aid=6383&channel=channel_pc_web&count=10&refresh_index=1&video_type_select=1&aweme_pc_rec_raw_data=%7B%7D&globalwid=&pull_type=0";

fn main() {
    if let Err(err) = run() {
        eprintln!("probe error: {err}");
        std::process::exit(1);
    }
}

fn usage() -> &'static str {
    "usage:\n  \
     write_page_probe --user-data-dir <dir> [--cookies] [--page-get] [--idle-test]\n  \
     --cookies     write probe_ck and verify read-back + same-name replace\n  \
     --page-get    read feed tab via page fetch (prints bytes only)\n  \
     --idle-test   wait 11s idle then verify host rebuild and page marker reset"
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut user_data_dir: Option<PathBuf> = None;
    let mut cookies = false;
    let mut page_get = false;
    let mut idle_test = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--user-data-dir" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--user-data-dir requires a path".to_string())?;
                user_data_dir = Some(PathBuf::from(value));
            }
            "--cookies" => cookies = true,
            "--page-get" => page_get = true,
            "--idle-test" => idle_test = true,
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }

    let dir = user_data_dir.ok_or_else(|| "missing --user-data-dir <dir>".to_string())?;
    let host = WritePageHost::start(dir).map_err(|e| format!("start write_page host: {e}"))?;
    println!("write_page_host=started");

    match host.prepare_write() {
        Ok(()) => println!("prepare_write=ok"),
        Err(e) => println!("prepare_write=err kind={} msg={}", err_kind(&e), e),
    }

    if cookies {
        run_cookies(&host);
    }
    if page_get {
        run_page_get(&host);
    }
    if idle_test {
        run_idle(&host);
    }

    host.close();
    Ok(())
}

fn err_kind(e: &WebPageError) -> &'static str {
    match e {
        WebPageError::Unavailable(_) => "unavailable",
        WebPageError::Timeout => "timeout",
        WebPageError::Closed => "closed",
        WebPageError::Js(_) => "js",
        WebPageError::BadReply(_) => "bad_reply",
        WebPageError::Verify => "verify",
    }
}

fn run_cookies(host: &WritePageHost) {
    let name = "probe_ck";
    if let Err(e) = host.write_cookies(&[(name.to_string(), "value1".to_string())]) {
        println!("cookie_roundtrip=err kind={}", err_kind(&e));
        return;
    }
    let read = match host.cookies() {
        Ok(cs) => cs,
        Err(e) => {
            println!("cookie_roundtrip=err kind={}", err_kind(&e));
            return;
        }
    };
    let count = read.iter().filter(|(n, _)| n == name).count();
    let ok = count == 1 && read.iter().any(|(n, v)| n == name && v == "value1");
    let summary: Vec<String> = read
        .iter()
        .map(|(n, v)| format!("{n}:{}", v.len()))
        .collect();
    println!(
        "cookies_read count={} names_and_lengths=[{}]",
        read.len(),
        summary.join(",")
    );
    println!("cookie_roundtrip={}", if ok { "ok" } else { "fail" });

    // 同名覆盖写入：必须替换旧值且不留重复项。
    match host
        .write_cookies(&[(name.to_string(), "value2".to_string())])
        .and_then(|()| host.cookies())
    {
        Ok(cs) => {
            let count = cs.iter().filter(|(n, _)| n == name).count();
            let ok = count == 1 && cs.iter().any(|(n, v)| n == name && v == "value2");
            println!("cookie_replace={}", if ok { "ok" } else { "fail" });
        }
        Err(e) => println!("cookie_replace=err kind={}", err_kind(&e)),
    }
}

fn run_page_get(host: &WritePageHost) {
    match host.page_get(FEED_PATH, Duration::from_secs(20)) {
        Ok(bytes) => println!("page_get bytes={} ok", bytes.len()),
        Err(e) => println!("page_get err kind={} msg={}", err_kind(&e), e),
    }
}

fn run_idle(host: &WritePageHost) {
    if let Err(e) = host.prepare_write() {
        println!("idle_rebuild=err prepare kind={} msg={}", err_kind(&e), e);
        return;
    }
    if let Err(e) = host.eval_js(
        "window.__mdIdleMarker = 1; return 1;",
        Duration::from_secs(10),
    ) {
        println!("idle_rebuild=err marker kind={} msg={}", err_kind(&e), e);
        return;
    }
    println!("idle_wait_secs=11");
    std::thread::sleep(Duration::from_secs(11));
    let started = Instant::now();
    if let Err(e) = host.prepare_write() {
        println!("idle_rebuild=err prepare kind={} msg={}", err_kind(&e), e);
        return;
    }
    let rebuild_ms = started.elapsed().as_millis();
    match host.eval_js(
        "return typeof window.__mdIdleMarker === 'undefined' ? 0 : 1;",
        Duration::from_secs(10),
    ) {
        Ok(raw) if raw.trim() == "0" => {
            println!("idle_rebuild=ok rebuild_ms={rebuild_ms}");
        }
        Ok(_) => println!("idle_rebuild=fail marker_present rebuild_ms={rebuild_ms}"),
        Err(e) => println!("idle_rebuild=err marker kind={} msg={}", err_kind(&e), e),
    }
}
