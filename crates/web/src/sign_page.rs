//! 隐藏签名页：在隐藏 WebView2 中加载抖音官方 bdms / webmssdk / sdk-glue 脚本，
//! 探测其是否就绪（`window.bdms` / `window._SdkGlueInit`）。
//!
//! HTML 常量 `READ_SIGN_PAGE_HTML` 从参考实现
//! `Z:/Project/GitHub/MyDouyin/internal/app/signpage.go` 的 `readSignPage` 原样复制，
//! 仅包含签名脚本（~60-80 MB），不含完整抖音首页。

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::controller::{self, WebError, WebHost};

pub const READ_SIGN_PAGE_HTML: &str = r#"<!DOCTYPE html><html><head><meta charset="utf-8">
<script>window.__mdSignPage = true;</script>
<script src="https://lf-security.bytegoofy.com/obj/security-secsdk/runtime_bundler_34.js" project-id="34" crossorigin="anonymous"></script>
<script src="https://lf-c-flwb.bytetos.com/obj/rc-client-security/c-webmssdk/1.0.0.20/webmssdk.es5.js" crossorigin="anonymous"></script>
<script src="https://lf-c-flwb.bytetos.com/obj/rc-client-security/web/glue/1.0.0.64-fix.01/sdk-glue.js" data-sdk-glue-default="load" crossorigin="anonymous"></script>
<script>
(function() {
  if (!window._SdkGlueInit) return;
  window._SdkGlueInit({
    self: { aid: 6383, pageId: 6241 },
    bdms: {
      aid: 6383,
      pageId: 6241,
      paths: ["^/webcast/", "^/aweme/v1/", "^/aweme/v2/", "/douplus/", "^/api/ad/v1/inspire", "/v1/message/send", "^/live/", "^/captcha/", "^/ecom/", "^/luna/pc"],
      boe: false,
      ddrt: 8.5,
      ic: 8.5
    },
    verifyCenter: {
      interceptPathList: {
        include: ["^/webcast/", "^/aweme/v1/", "^/aweme/v2/", "/douplus/", "/v1/message/send", "^/live/", "^/captcha/", "^/ecom/", "^/api/ad/v1/inspire"],
        exclude: ["^/aweme/v1/play/", "douyinvod\\.com"]
      },
      commonOptions: { aid: 6383, pageId: 6241 },
      nocaptchaOptions: { enabled: true },
      captchaOptions: { ele: "captcha_container", showMode: "mask" }
    }
  }, {
    verifyCenter: { srcList: ["https://lf-rc1.yhgfb-cn-static.com/obj/rc-verifycenter/sec_sdk_build/4.0.28/captcha/index.js", "https://lf-rc2.yhgfb-cn-static.com/obj/rc-verifycenter/sec_sdk_build/4.0.28/captcha/index.js"] },
    bdms: { srcList: ["https://p-pc-weboff.byteimg.com/tos-cn-i-9r5gewecjs/bdms_1.0.1.19_fix.js", "https://lf-c-flwb.bytetos.com/obj/rc-client-security/web/stable/1.0.1.19-fix.01/bdms.js", "https://lf-headquarters-speed.yhgfb-cn-static.com/obj/rc-client-security/web/stable/1.0.1.19-fix.01/bdms.js"] }
  });
})();
</script>
</head><body><div id="captcha_container"></div></body></html>"#;

/// 在 douyin.com 源下探测页面与文档状态，用于决定何时注入签名页 HTML。
pub(crate) const PAGE_STATE_JS: &str =
    "JSON.stringify({href: location.href, ready: document.readyState})";

/// 探测签名脚本就绪状态（`typeof` 结果字符串）。
const READY_JS: &str = "JSON.stringify({bdms: typeof window.bdms, glue: typeof window._SdkGlueInit, acrawler: typeof window.byted_acrawler})";

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const TICK: Duration = Duration::from_millis(20);

/// 隐藏签名页就绪状态。
#[derive(Debug, Clone, Default)]
pub struct SignPageStatus {
    pub bdms_ready: bool,
    pub glue_ready: bool,
    /// 最近一次探测得到的原始 JSON 字符串（含 bdms/glue/acrawler 的 typeof）。
    pub raw: String,
}

/// 运行隐藏签名页就绪探针。
///
/// 创建 0x0 隐藏窗口（`visible=false`）与隐藏 WebView2，导航到
/// `https://www.douyin.com/robots.txt`（保持 douyin.com 源），页面加载完成后用
/// `document.open(); document.write(html); document.close()` 注入 `READ_SIGN_PAGE_HTML`；
/// 之后每 500ms 探测一次 `window.bdms` / `window._SdkGlueInit`，任一非 `undefined`
/// 即视为就绪。超时返回最后一次探测状态（均为 false 表示脚本未加载完成）。
pub fn probe_sign_page(
    user_data_dir: &Path,
    timeout: Duration,
) -> Result<SignPageStatus, WebError> {
    controller::set_dpi_awareness();
    let hwnd = controller::create_window("mydouyin-rs sign probe", 0, 0)?;

    let host = match WebHost::create(hwnd, user_data_dir, false) {
        Ok(host) => host,
        Err(e) => {
            controller::destroy_window(hwnd);
            return Err(e);
        }
    };

    if let Err(e) = host.navigate("https://www.douyin.com/robots.txt") {
        host.close();
        controller::destroy_window(hwnd);
        return Err(e);
    }

    let deadline = Instant::now() + timeout;
    let mut next_poll = Instant::now();
    let mut injected = false;
    let mut last = SignPageStatus::default();

    let result = loop {
        if controller::pump_messages() || controller::window_closed_handle(hwnd) {
            break Err(WebError::Closed);
        }
        if Instant::now() >= deadline {
            break Ok(last);
        }
        if Instant::now() >= next_poll {
            next_poll = Instant::now() + POLL_INTERVAL;

            if !injected {
                if let Ok(raw) = host.execute_script(PAGE_STATE_JS) {
                    if let Some(state) = parse_inner_json(&raw) {
                        let href = state.get("href").and_then(|v| v.as_str()).unwrap_or("");
                        let ready = state.get("ready").and_then(|v| v.as_str()).unwrap_or("");
                        if href.starts_with("https://www.douyin.com") && ready == "complete" {
                            if let Ok(html_json) = serde_json::to_string(READ_SIGN_PAGE_HTML) {
                                let script = format!(
                                    "document.open();document.write({html_json});document.close();"
                                );
                                if host.execute_script(&script).is_ok() {
                                    injected = true;
                                }
                            }
                        }
                    }
                }
            } else {
                match host.execute_script(READY_JS) {
                    Ok(raw) => {
                        if let Some(inner) = parse_inner_string(&raw) {
                            if let Some(state) = parse_inner_json(&inner) {
                                let bdms = state
                                    .get("bdms")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("undefined");
                                let glue = state
                                    .get("glue")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("undefined");
                                last = SignPageStatus {
                                    bdms_ready: bdms != "undefined",
                                    glue_ready: glue != "undefined",
                                    raw: inner,
                                };
                                if last.bdms_ready || last.glue_ready {
                                    break Ok(last);
                                }
                            }
                        }
                    }
                    Err(_) => {
                        if controller::window_closed_handle(hwnd) {
                            break Err(WebError::Closed);
                        }
                    }
                }
            }
        }
        std::thread::sleep(TICK);
    };

    host.close();
    controller::destroy_window(hwnd);
    result
}

/// 解析 ExecuteScript 返回的 JSON 字符串字面量（脚本返回字符串时外层是 JSON 字符串）。
pub(crate) fn parse_inner_string(raw: &str) -> Option<String> {
    serde_json::from_str::<String>(raw).ok()
}

/// 解析内层 JSON 文本（若外层本身是对象则直接解析）。
pub(crate) fn parse_inner_json(raw: &str) -> Option<Value> {
    if let Ok(text) = serde_json::from_str::<String>(raw) {
        serde_json::from_str::<Value>(&text).ok()
    } else {
        serde_json::from_str::<Value>(raw).ok()
    }
}
