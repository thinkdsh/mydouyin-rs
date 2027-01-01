# M2 账号与互动实现计划（按风险排序）

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 M0/M1 基础上完成账号与互动：Cookie 导入与多账号切换（DPAPI 加密）、写操作签名页与全局闸门、点赞/收藏/关注、评论列表/楼中楼/发评论（表情/@/带图）、弹幕展示与发送、身份验证与验证码兜底、Cookie 同步续期；满足 M2 出口——所有写操作经 WebView2 签名页成功、重启保持登录、验证流程可走通。

**Architecture:** `mydouyin-api` 定义 `WebPage` trait 与写操作协议（JS 模板、回复解析、passport 判定）、账号校验/评论/表情/弹幕/图片上传等纯协议与解析；`mydouyin-web` 用独立 STA 线程托管每账号隐藏签名页（完整就绪判定 + 6s 回退完整页面 + 闲置 10s 销毁 + 异步 JS 桥 + pageGet + 可见验证窗口 + Cookie 读写），实现 `api::web::WebPage`；`mydouyin-core` 提供全局串行写闸门（交互优先）、写发送/重试/结果分类、账号存储与 Cookie 导入、验证兜底编排、评论/图片缓存/互动业务服务；`mydouyin-ui` 增加账号管理、点赞/收藏/关注按钮与 Z/C/X 快捷键、评论抽屉、带图评论 composer、弹幕叠加层与发送入口。所有写操作只走 WebView2 页面官方安全脚本签名，Rust 永不直接带 Cookie 发写请求。

**Tech Stack:** 现有栈（Rust stable MSVC、`reqwest 0.13.6`、`windows 0.101`、`webview2-com 0.39.1`（windows 0.62）、`eframe 0.38.1`、`rusqlite 0.44`、`ed25519-dalek 3.0.0`、`sha2 0.11.3`、`base64 0.23`）+
- `crates/api` 增加 `sha2 = "0.11.3"`（ImageX AWS4-HMAC-SHA256 / SHA-256，HMAC 用 sha2 手写避免额外 crate）；
- `crates/ui` 增加 `image = { version = "0.25.10", default-features = false, features = ["png", "jpeg", "webp", "gif"] }`、`rfd = "0.18.0"`（本地选图）、`arboard = "3.7.0"`（粘贴截图）；
- `crates/web` 增加 `mydouyin-api = { path = "../api" }`；
- `crates/core` 将 `mydouyin-web` 从 `[dev-dependencies]` 移入 `[dependencies]`（保持无环：api → 无内部依赖；web → api；core → api/web/media）。

**Spec:** [docs/requirements.md](../../requirements.md)（v0.1.0，重点 §4.1 账号、§4.4 互动与评论、§4.7 设置部分、§5.1 数据读取、§5.2 写操作签名页、§5.4 账号与 Cookie 生命周期、§6 NFR、§8 M2）

**参考实现（Go）：** `Z:/Project/GitHub/MyDouyin/`
- `internal/dy/write.go`：写闸门、passport 判定、`sendResult` JS 模板、pageGet/pageFetch、SetLiked/SetSaved/SetFollowed/FollowStatus/SetCommentLiked/SendDanmaku。
- `internal/dy/comment_publish.go`、`internal/dy/comment_upload.go`：评论发布 JS 模板/captcha DOM 轮询、text_extra UTF-16 @ 编码、ImageX STS 传图（apply/upload/commit + AWS4 签名 + 测试 `comment_publish_test.go`）。
- `internal/dy/client.go`（comment 结构/emoji/danmaku 解析、`LoginOwner`/`CheckLogin`）、`internal/dy/logins.go`/`accounts.go`（多账号模型）、`internal/app/dy_paste_session_1091.go`（Cookie 粘贴格式解析）。
- `internal/app/signpage.go`（签名页 HTML 与 `waitForSigningJS`）。

**基线（M1 已完成，`origin/main = 9c75da7`）：**
- `crates/api`：`client::{DouyinClient, UA, BASE_QUERY, build_signed_query}`、`feed::*`（清晰度/商单/直播）、`detail::*`、`http::{HttpProfile, DEFAULT_PROFILE, ApiError}`、`device::*`、`sign::abogus`。
- `crates/web`：`controller::{WebHost, WebError}`（单 env）、`login::login_interactive`（返回 `LoginResult { cookies, sessionid, uid, nickname, avatar }`）、`sign_page::probe_sign_page`（仅就绪探针，不含完整写就绪条件与 pageGet）。
- `crates/core`：`secure`（DPAPI）、`paths`、`settings`、`history`、`update`、`runtime::{CoreHandle, UiCommand, CoreEvent}`（匿名推荐流/播放/历史）、`examples/login_probe.rs`（M0 旧账号 schema：`cookies.json` + `accounts.json` 简单数组）。
- `crates/ui`：`MydouyinApp` 主界面、播放控制、设置/历史面板、内置 Noto Sans SC 子集字体、`shortcuts`/`layout` 纯测试；Z/C/X 尚未映射。

## Global Constraints

- 目标平台：Windows 10/11 x64；Rust stable MSVC；不引入 FFmpeg/Electron/Tauri/Node。
- **写操作安全边界（PRD §1.3/§5.2）**：点赞/收藏/关注/评论/评论赞/弹幕等所有写操作永不从 Rust 直接带 Cookie 发出，必须经已登录账号对应的 WebView2 签名页，由抖音官方安全脚本注入签名头；同一时刻全局只占用一个写页面（交互操作优先于后台写）；单次请求 30 秒超时；自动重试最多 3 次（间隔 1 秒）；**评论发布不自动重试**（避免重复发帖）；成功后判定 `HTTP 200 && status_code == 0`；`status_code == 8` 未登录；`x-tt-verify-passport-decision` 中 `account_flow=="verify"` → 身份验证（保留原写请求并在验证后自动重发）；关注结果必须校验 `follow_status` 与期望一致。
- **签名页就绪**：隐藏页加载官方安全脚本（复用 `READ_SIGN_PAGE_HTML`），就绪条件 `document.readyState==='complete' && window.bdms && window.DTraitSDK && (!ucSecureConsumerSDK || getStatus().state==='ready')` 稳定 500ms；10s 超时；6s 未就绪回退加载完整 `https://www.douyin.com/user/self` 页面；闲置 10 秒销毁页面（按需重建，NFR 签名页单页峰值内存目标 ≤120MB、不阻塞主界面）。
- **验证兜底**：身份验证（passport）与验证码（captcha）必须弹出可见抖音页面由用户完成；passport 通过后自动重发被扣留的那一次写操作（评论同样按参考实现的 Resend 逻辑重发一次，本次为验证续接非失败重试）；验证码通过后一段窗口期（180 秒）内读取走页面 `page_get`，并对被拦截的幂等读取自动重试一次；评论发布遇验证码不自动重发，提示用户重新点击发送；验证完成后同步页面最新 Cookie。
- **账号与 Cookie（PRD §4.1/§5.4）**：登录确认必须页面 `profile/self` 返回有效（`status_code==0` 且 uid 非空）且存在 `sessionid`；Cookie 导入支持 cookies.json 数组、Cookie-Editor JSON（数组或 `{cookies:[]}`）、原始 Cookie 请求头/多行头、Copy as cURL（bash/cmd）；`.tiktok.com` 误标域自动修正为 `.douyin.com`；必须有 `sessionid` 且经服务端 `profile/self` 校验有效才接受；每个账号独立 WebView2 数据目录（`webview/<session>`）；同一账号重复登录自动去重；多账号列表/切换/删除/退出登录（清除当前 Cookie/签名素材/页面会话，有其他账号切到第一个）；启动校验登录有效性，服务端不可达时保守保留原登录态；Cookie、账号、STS 上传凭证用 DPAPI 加密落盘，数据目录无明文 sessionid。
- **带图评论**：经页面获取临时上传凭证（`/aweme/v1/web/comment/upload/auth/`），由 Rust 直接用临时 STS 上传 ImageX（apply/upload/commit，AWS4-HMAC-SHA256），**不携带任何抖音会话 Cookie**；图片 ≤10MB，支持本地选择（rfd）、拖拽（egui dropped_files）与粘贴截图（arboard）；仅用于评论配图，凭证不缓存不记录日志。
- **评论/@/表情**：`text_extra` 使用 UTF-16 索引（emoji/代理对按 2 计），长昵称优先匹配且不重叠；表情来自 `/aweme/v1/web/emoji/list`；评论楼中楼展开与分页；`@` 支持回复目标自动提及与从评论作者选择。
- **弹幕**：视频弹幕按 `offset_time` 时间轴叠加显示（可开关/基础透明度/字号在设置/控制条），发送走写闸门（`/aweme/v1/web/danmaku/post_v2/`，`user_id` 为当前账号 uid）。
- **隐私与遥测**：零遥测；任何日志/错误/事件/文档不得出现 Cookie、sessionid、token、签名 query、ImageX STS 密钥；错误 URL 一律 `without_url()` 或去 query；UI 不直接访问网络（图片经 core 缓存服务或 core 事件提供）。
- **性能/资源**：签名页闲置销毁；图片缓存有上限；评论/弹幕分页按需加载；继续满足 M1 的 fmt/clippy/test/check 收口要求。
- 首版简体中文；每个任务单次独立 commit；push 只在用户明确要求时执行；收尾检查：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`cargo check --workspace --all-targets`。

## 风险排序总览

| 顺序 | 风险 | 为什么排这个位置 | 对应任务 | 失败后果 / 决策点 |
| --- | --- | --- | --- | --- |
| R1 | 写操作签名页与全局闸门（协议/重试/结果分类/页面生命周期/COM 异步桥） | 所有互动功能的共同地基；写操作一旦直连或签名页就绪判定不严会踢登录态/风控；WebView2 异步 JS 桥与共享环境是 M0 未验证的新技术点 | Task 1、Task 2 | 用 mock WebPage 单测闸门/重试/分类；真实签名页探针验证就绪与 pageGet；若 6s 回退/共享 env 异常先修再进入账号与互动 |
| R2 | 验证兜底（身份验证/验证码可见页面、pending resend、页面读取窗口、Cookie 续期） | 外部行为难以自动化、涉及跨窗口/跨线程与写操作续接；做错会导致操作卡死/重复发帖/登录态失效 | Task 4（依赖 Task 1/2/3） | 纯策略单测 + 可注入 mock 的续接流程；真实触发验证需人工配合，如实记录 |
| R3 | 账号与 Cookie 导入/多账号隔离/DPAPI/登录态校验与续期 | 多格式解析与账号去重/切换/退出状态机分支多；WebView2 会话按账号隔离与 Cookie 写回是核心安全边界 | Task 3 | 解析/存储/状态机离线单测全覆盖；真实扫码/导入校验为人工/联网步骤 |
| R4 | 评论发布与 ImageX 带图上传（@ 编码、不自动重试、STS 直传无 Cookie） | 上传签名链路复杂（AWS4/三步）；发帖不可重试；@ UTF-16 索引与表情/图片组合易错 | Task 7（依赖 Task 1/3/4/6） | 移植 Go 测试到本地假网关对拍；发布用 mock WebPage 验证只发一次；真实上传/发评需人工确认 |
| R5 | 互动写操作与状态同步（点赞/收藏/关注 + 乐观更新/回滚 + follow_status 校验） | 写协议本身较简单，但状态同步/失败回滚/验证续接与 UI 一致性易错 | Task 5 | mock WebPage + 纯状态机测试；真实操作人工验收 |
| R6 | 评论/表情读取、评论面板与图片缓存渲染 | 解析与页面兜底读取分支多，UI 列表/图片解码/表情内联工作量较大 | Task 6 | 解析夹具单测 + 真实页面人工验收 |
| R7 | 弹幕展示与发送（解析、时间轴叠加、发送参数） | 独立于主流程，复杂度中等；UI 叠加层布局与节流 | Task 8 | 纯解析/布局单测 + 人工验收 |
| R8 | M1 高优先遗留（异步 Player::start、HEVC 探测、设置/进度小修） | 低风险但影响体验与 NFR，顺带在 M2 解决 | Task 9 | 单元测试 + 冒烟/soak 复跑 |
| R9 | M2 收口与验收报告 | 依赖全部前序任务；真实写操作/验证流程的最终人工确认 | Task 10 | 报告如实标注待人工项，不伪造 |

> 说明：Task 3（账号存储）风险低于 Task 4（验证兜底），但验证兜底的 Cookie 同步/活动账号依赖账号存储，故作为 Task 4 的前置任务放在第 3 位。

---

## Task 1: 写操作协议与全局串行闸门（R1 基础）

**Files:**
- Create `crates/api/src/web.rs`（`WebPage` trait、写请求/回复类型、passport 判定、JS 模板构造、回复解析）
- Modify `crates/api/src/lib.rs`（`pub mod web;`）
- Create `crates/core/src/write.rs`（`WriteGate`、`send_write`、`classify_reply`、`validate_follow_reply`、`PendingWrite`/`WriteFailure`）
- Modify `crates/core/src/lib.rs`（`pub mod write;`）

**Interfaces:**
- Consumes: 无内部依赖（api）；core 依赖 api。
- Produces:

```rust
// crates/api/src/web.rs
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebPageError {
    Unavailable(String),
    Timeout,
    Closed,
    Js(String),
    BadReply(String),
    Verify, // 页面读取被验证码/验证头拦截
}
impl std::fmt::Display for WebPageError { /* 中文/简洁消息，不含 URL/敏感值 */ }
impl std::error::Error for WebPageError {}

/// 每账号一个 WebView2 签名页宿主实现的页面能力抽象（mock 可测）。
pub trait WebPage: Send + Sync {
    fn eval_js(&self, js: &str, timeout: Duration) -> Result<String, WebPageError>;
    fn prepare_write(&self) -> Result<(), WebPageError>;
    fn page_get(&self, path_and_query: &str, timeout: Duration) -> Result<Vec<u8>, WebPageError>;
    fn open_verify_page(&self, url: Option<&str>, timeout: Duration) -> Result<(), WebPageError>;
    fn cookies(&self) -> Result<Vec<(String, String)>, WebPageError>;
    fn write_cookies(&self, cookies: &[(String, String)]) -> Result<(), WebPageError>;
    fn close(&self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritePriority { Interactive, Background }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind { Like, Collect, Follow, Comment, CommentLike, Danmaku, Other }

#[derive(Debug, Clone)]
pub struct WriteRequest {
    pub endpoint: String, // 路径（如 /aweme/v1/web/commit/item/digg/）或完整 URL（follow）
    pub query: String,
    pub body: String,
    pub content_type: String,
    pub kind: WriteKind,
    pub tries: u8,
    pub priority: WritePriority,
}
impl WriteRequest {
    pub fn form(endpoint: &str, query: String, body: String, kind: WriteKind, tries: u8) -> Self;
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct WriteReply {
    pub http: u16,
    pub code: Option<i64>,
    #[serde(default)] pub text: String,
    #[serde(default)] pub passport: String,
    #[serde(default)] pub verify: bool,
    #[serde(default, rename = "notReady")] pub not_ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassportInfo {
    pub scene: String,
    pub decision: String, // 原始 header JSON
    pub url: Option<String>, // decision.url（verify.js 资源地址，可作提示/打开参考）
}

/// 解析 execute_script 返回的写结果 JSON 文本。
pub fn parse_write_reply(raw: &str) -> Result<WriteReply, WebPageError>;
/// account_flow == "verify" 时返回场景/原始 decision/url。
pub fn passport_decision(raw: &str) -> Option<PassportInfo>;
/// 写操作基础 query + 调用方 query（参考 Go sendResult 的 base；endpoint 已带 ? 时用 &）。
pub fn build_write_endpoint(endpoint: &str, query: &str) -> String;
/// 生成页面内写操作 JS（body 为 async IIFE 函数体；返回对象 {http, code, text, passport, verify:false, notReady}）。
pub fn build_write_js(endpoint_with_query: &str, content_type: &str, body: &str) -> String;
/// 验证后续接重发 JS（不等待 signing 稳定、无 captcha 中断轮询，参考 Go resendJS）。
pub fn build_resend_js(endpoint_with_query: &str, content_type: &str, body: &str) -> String;
```
```rust
// crates/core/src/write.rs
pub const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
pub const DEFAULT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct PendingWrite {
    pub request: mydouyin_api::web::WriteRequest,
    pub resend_js: String,
}

#[derive(Debug)]
pub enum WriteFailure {
    NeedLogin,
    NotSigned,
    Refused { http: u16, text: String },
    RetriesExhausted(String),
    VerifyPassport { scene: String, decision: String, url: Option<String>, pending: PendingWrite },
    VerifyCaptcha { pending: PendingWrite },
    Web(String),
}

pub enum ReplyOutcome {
    Success,
    Retry(String),
    Fatal(WriteFailure),
}

pub struct WriteGate { /* Mutex<GateState> + Condvar */ }
impl WriteGate {
    pub fn new() -> Self;
    pub fn lock(&self, priority: WritePriority) -> GateGuard<'_>; // RAII
}
pub fn send_write(
    page: &dyn WebPage,
    gate: &WriteGate,
    req: &WriteRequest,
    retry_delay: std::time::Duration,
) -> Result<WriteReply, WriteFailure>;
pub fn classify_reply(reply: &WriteReply, req: &WriteRequest, resend_js: &str) -> ReplyOutcome;
/// 解析 follow_status（0/1/2）并校验与期望的 on 一致。
pub fn validate_follow_reply(reply: &WriteReply, on: bool) -> Result<i64, String>;
```

- [ ] **Step 1: 实现 `crates/api/src/web.rs`**

关键行为（按参考 Go `write.go`）：
1. `build_write_endpoint`：
   - base = `device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=170400&version_name=17.4.0`；
   - endpoint 无 `?` 时 `format!("{endpoint}?{base}")`；有 `?` 时 `format!("{endpoint}&{base}")`；query 非空再追加 `&{query}`。（与 Go `endpoint + "?" + base` 对无 `?` endpoint 等价。）
2. `passport_decision`：解析 JSON `{account_flow, url?, event_params:{verify_scene}}`；`account_flow=="verify"` 时返回 `PassportInfo { scene: verify_scene, decision: raw.to_string(), url }`。
3. `parse_write_reply`：`serde_json::from_str::<WriteReply>(raw)`，失败 `WebPageError::BadReply`。
4. 常量 `WAIT_FOR_SIGNING_JS` 移植 Go `write.go` 的就绪循环（`document.readyState === 'complete' && window.bdms && window.DTraitSDK && (!sdk || status.state === 'ready')` 稳定 `500ms`，`10s` 超时），`NOT_SIGNED_JS` 为 `if (!signingReady) return { http: 0, text: "", notReady: true };`。
5. `build_write_js`：
```rust
let args = serde_json::to_string(&(endpoint_with_query, content_type, body)).unwrap();
format!(
    "const [u, type, body] = {args};\n{WAIT_FOR_SIGNING_JS}{NOT_SIGNED_JS}\
const r = await fetch(u, {{ method: \"POST\", credentials: \"include\", headers: {{ \"content-type\": type }}, body }});\n\
const t = await r.text();\n\
let code = null; try {{ code = JSON.parse(t).status_code; }} catch {{}}\n\
return {{ http: r.status, code, text: code === 0 ? t : t.slice(0, 300), passport: r.headers.get(\"x-tt-verify-passport-decision\") || \"\", verify: false }};"
)
```
   `build_resend_js` 为同一 fetch/return 模板但**不含** `WAIT_FOR_SIGNING_JS`/`NOT_SIGNED_JS`。
6. 单元测试（`#[cfg(test)] mod tests`）：
   - `endpoint_query_construction`（无 `?`/有 `?`/带 query）；
   - `parses_write_reply_outcomes`（成功/status 8/notReady/passport）；
   - `passport_decision_parses_reference_header`（用 Go 测试里的 decision JSON，断言 scene=`/aweme/v1/web/comment/publish`、url 保持）；
   - `write_js_contains_required_primitives`（包含 endpoint、`credentials: \"include\"`、`x-tt-verify-passport-decision`、`notReady`、`waitFor` 就绪条件；resend JS 不包含 wait 循环）；确保 JS 中不插入任何 Cookie/token 值。

- [ ] **Step 2: 实现 `crates/core/src/write.rs`**

1. `WriteGate`：`Mutex<GateState { busy: bool, interactive_waiting: usize, preload?: bool }>` + `Condvar`。
   - `lock(Interactive)`：`interactive_waiting += 1`，`while busy { cv.wait }`，`interactive_waiting -= 1`，`busy = true`。
   - `lock(Background)`：`while busy || interactive_waiting > 0 { cv.wait }`，`busy = true`。
   - `GateGuard::drop`：`busy=false; cv.notify_all()`（注意 lock 时先判 cond 再设置 busy，避免竞态）。
2. `send_write`：
   - 获取 gate（`req.priority`）；调用 `page.prepare_write()`（失败 → `WriteFailure::Web`）；
   - `url = build_write_endpoint(&req.endpoint, &req.query)`；`js = build_write_js(&url, &req.content_type, &req.body)`；`resend_js = build_resend_js(...)`；
   - 循环 `attempt in 0..req.tries.max(1)`：attempt>0 时 `sleep(retry_delay)`；`page.eval_js(&js, WRITE_TIMEOUT)` → `parse_write_reply` → `classify_reply`：
     - `Success` → `Ok(reply)`
     - `Fatal(f)` → `Err(f)`（NeedLogin / NotSigned / VerifyPassport / VerifyCaptcha 立即返回，不重试）
     - `Retry(msg)` → 记录最后原因继续；耗尽 → `Err(RetriesExhausted(last))`
3. `classify_reply` 顺序：`not_ready → NotSigned`；`http==200 && code==Some(0) → Success`；`code==Some(8) → NeedLogin`；`passport_decision(&reply.passport)` → `VerifyPassport`（携带 `pending: PendingWrite { request: req.clone(), resend_js }`）；`reply.verify → VerifyCaptcha`；否则 `Retry`。
4. `validate_follow_reply`：解析 `reply.text` JSON `follow_status` 为整数且 ∈ {0,1,2}，要求 `(status != 0) == on`，否则返回中文错误（如“抖音未更新关注状态”）。
5. 单元测试（`#[cfg(test)] mod tests`，使用可编程 `MockPage`）：
   - `MockPage { replies: Mutex<VecDeque<Result<String, WebPageError>>>, scripts: Mutex<Vec<String>>, prepares: AtomicUsize, fail_prepare: bool }` 实现 `WebPage`。
   - `success_first_try`（1 次 eval、脚本含 endpoint、返回 Ok）；
   - `retries_then_success`（前两次返回 `{"http":500,"code":null,"text":"x"}`，第三次成功；retry_delay=0；eval 次数=3）；
   - `retries_exhausted`（tries=3 全失败 → `RetriesExhausted`，次数=3）；
   - `need_login_no_retry`（code=8 → `NeedLogin`，只 eval 1 次）；
   - `not_ready_no_retry`（notReady=true → `NotSigned`，只 eval 1 次）；
   - `passport_returns_pending_without_retry`（返回 account_flow=verify header → `VerifyPassport`，pending 的 request 与 `resend_js` 含 endpoint，eval 1 次）；
   - `comment_tries_one`（`tries: 1` 的 Comment 请求遇到可重试回复只 eval 1 次 → `RetriesExhausted`）；
   - `captcha_verify_returns_pending`（verify=true → `VerifyCaptcha`）；
   - `follow_status_validation`（status=1 且 on=true Ok(1)；status=0 且 on=true Err；status=2 on=true Ok(2)；非法 status=9 Err；非 JSON Err；on=false 与 status=0 Ok(0)）；
   - `gate_serializes_and_interactive_prioritizes`：线程 A 持门（Background 锁后同步通知主线程）；主线程启动交互线程 B 与后台线程 C 排队；释放 A 后 B 必须先于 C 获得（用每线程进入时记录序号的通道断言）；全过程用 channel/临时释放确保确定性、无固定长 sleep。

- [ ] **Step 3: 验证与提交**

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo test -p mydouyin-api -p mydouyin-core
cargo clippy -p mydouyin-api -p mydouyin-core --all-targets -- -D warnings
cargo check --workspace --all-targets
git add crates/api crates/core
git commit -m "feat(write): 增加写操作协议类型与全局串行闸门"
```

---

## Task 2: WebView2 写签名页宿主与验证窗口（R1 核心）

**Files:**
- Modify `crates/web/Cargo.toml`（新增 `mydouyin-api = { path = "../api" }`）
- Modify `crates/web/src/controller.rs`（每 user_data_dir 共享 `ICoreWebView2Environment` 缓存；新增 `write_cookies` 删除旧 douyin Cookie 后 AddOrUpdateCookie）
- Create `crates/web/src/write_page.rs`（`WritePageHost` 实现 `api::web::WebPage`）
- Modify `crates/web/src/lib.rs`（`#[cfg(windows)] pub mod write_page;` 并导出）
- Create `crates/web/examples/write_page_probe.rs`
- Create `docs/spikes/m2-webprobe.md`（真实探针输出记录）

**Interfaces:**
- Consumes: `mydouyin_api::web::{WebPage, WebPageError}`、现有 `controller::{WebHost, WebError, create_window, destroy_window, show_window, pump_messages, window_closed, set_dpi_awareness}`、`sign_page::READ_SIGN_PAGE_HTML`（移到可由 write_page 复用；可 `pub(crate)` 共用常量）。
- Produces:
```rust
// crates/web/src/write_page.rs
pub struct WritePageHost { /* cmd_tx, join, user_data_dir */ }
impl WritePageHost {
    /// 启动专用 STA 线程；线程内按需创建隐藏 0x0 窗口 + 不可见 WebView2（同一 user_data_dir 共享环境），闲置 10s 销毁。
    pub fn start(user_data_dir: std::path::PathBuf) -> Result<std::sync::Arc<Self>, WebError>;
}
impl mydouyin_api::web::WebPage for WritePageHost { ... } // 7 个方法语义见 Global Constraints/Task 1
```
- 内部命令与状态：
```rust
enum Cmd {
    Eval { js: String, timeout: Duration, reply: mpsc::Sender<Result<String, WebPageError>> },
    Prepare { reply: mpsc::Sender<Result<(), WebPageError>> },
    PageGet { path_and_query: String, timeout: Duration, reply: mpsc::Sender<Result<Vec<u8>, WebPageError>> },
    OpenVerify { url: Option<String>, timeout: Duration, reply: mpsc::Sender<Result<(), WebPageError>> },
    Cookies { reply: mpsc::Sender<Result<Vec<(String, String)>, WebPageError>> },
    WriteCookies { cookies: Vec<(String, String)>, reply: mpsc::Sender<Result<(), WebPageError>> },
    Close { reply: mpsc::Sender<()> },
}
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const FALLBACK_AFTER: Duration = Duration::from_secs(6);
```

- [ ] **Step 1: 扩展 `controller.rs`**

1. 环境缓存：
```rust
static ENV_CACHE: OnceLock<Mutex<HashMap<PathBuf, ICoreWebView2Environment>>> = OnceLock::new();
fn environment_for(user_data_dir: &Path) -> Result<ICoreWebView2Environment, WebError> {
    let key = std::fs::canonicalize(user_data_dir)
        .unwrap_or_else(|_| user_data_dir.to_path_buf());
    /* 缓存命中直接返回 clone；未命中时 CreateCoreWebView2EnvironmentWithOptions(None, dir, None/handler) 并用 wait_with_pump 拿到 env 后插入缓存 */
}
```
   `WebHost::create` 改为使用 `environment_for(user_data_dir)` 再 `env.CreateCoreWebView2Controller(parent_hwnd, ...)`；确保同一 user_data_dir 隐藏签名页与可见验证窗可同时持有不同 controller。
2. 写 Cookie：实现 `pub fn write_cookies(&self, cookies: &[(String, String)]) -> Result<(), WebError>`：
   - 取 `CookieManager`（`ICoreWebView2_2::CookieManager` 或现有 cookies() 读取路径同一 manager）；
   - `GetCookies("https://www.douyin.com", handler)` 收集现有 cookie；对名称在待写集合中的旧 cookie（或全部 douyin cookie）调用 `DeleteCookie`，避免 HttpOnly 标记差异导致旧值保留（参考 `replaceDouyinWebLogin` 先删后写）；
   - 对每个 `(name,value)`：`CreateCookie(name, value, ".douyin.com", "/")` → 设 HttpOnly/Secure 依需要（Cookie-Editor 导入可带属性；接口只传 name/value 时默认 HttpOnly=true, Secure=true）→ `AddOrUpdateCookie`。
   - 若 WebView2 COM 包装方法名在 0.39.1 有差异（SetHttpOnly/put_HttpOnly），按编译器调整，语义保持：替换旧值并确保 `sessionid`/`sid_tt` 等可用。完成后 `cookies()` 能读回写入值（探针验证）。
3. 保持 `login_interactive`/`probe_sign_page` 现有行为与测试编译。

- [ ] **Step 2: 实现 `write_page.rs` 的 STA 线程与异步 JS 桥**

STA 线程主循环（核心逻辑）：
```rust
thread::spawn(move || {
    let mut host: Option<WebHost> = None;
    let mut window: Option<HWND> = None;
    let mut page_mode = PageMode::Sign; // Sign | Full
    loop {
        let cmd = match rx.recv_timeout(IDLE_TIMEOUT) {
            Ok(c) => c,
            Err(RecvTimeoutError::Timeout) => {
                if let Some(h) = host.take() { h.close(); }
                if let Some(w) = window.take() { destroy_window(w); }
                continue; // 闲置销毁，下次命令重建
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // Close：关闭 host/window、退出
        // 其它命令：若 host 为 None，先 ensure_host(&mut host,&mut window,&mut page_mode)
    }
});
```
- `ensure_host`：`set_dpi_awareness`；`create_window("mydouyin-rs sign", 0, 0)` + `WebHost::create(hwnd, user_data_dir.clone(), false)`；`navigate("https://www.douyin.com/robots.txt")` 等 `document.readyState==='complete'` 且同源后 `document.write(READ_SIGN_PAGE_HTML)`；轮询 `SIGN_PAGE_READY_JS` 直到满足完整就绪条件并稳定 500ms：
```js
(() => {
  const sdk = window.ucSecureConsumerSDK;
  const st = sdk && typeof sdk.getStatus === 'function' && sdk.getStatus();
  const ok = document.readyState === 'complete' && !!window.bdms && !!window.DTraitSDK &&
             (!st || st.state === 'ready');
  if (ok) { if (!window.__mdSigningSince) window.__mdSigningSince = Date.now();
           return JSON.stringify({ ready: Date.now() - window.__mdSigningSince >= 500 }); }
  window.__mdSigningSince = 0; return JSON.stringify({ ready: false });
})()
```
  - 6s 仍未就绪：回退 `navigate("https://www.douyin.com/user/self")`，等待完整页面 `document.readyState==='complete' && window.bdms && window.DTraitSDK...` 稳定 500ms；总超时 10s → `WebPageError::Unavailable("签名页未就绪")`。
  - 期间每轮 `pump_messages()` 防止窗口消息阻塞。
- **异步 JS 桥**（`execute_script` 不等待 Promise，沿用 M0 login 的 marker 轮询思路）：
```rust
fn eval_async(host: &WebHost, js_body: &str, timeout: Duration) -> Result<String, WebPageError> {
    let id = NEXT_EVAL_ID.fetch_add(1, Ordering::Relaxed);
    let wrapped = format!(
        "(function(){{ const id = {id}; window.__mdEval = {{ id, done: false, ok: false, value: null, error: '' }}; \
         (async () => {{ try {{ const v = await (async () => {{ {js_body} }})(); \
           window.__mdEval = {{ id, done: true, ok: true, value: JSON.stringify(v === undefined ? null : v), error: '' }}; }} \
         catch (e) {{ window.__mdEval = {{ id, done: true, ok: false, value: null, error: String(e) }}; }} }})(); \
         return 'started'; }})()"
    );
    host.execute_script(&wrapped)?;
    let deadline = Instant::now() + timeout;
    loop {
        if controller::pump_messages() || controller::window_closed() { return Err(WebPageError::Closed); }
        if Instant::now() >= deadline { return Err(WebPageError::Timeout); }
        let raw = host.execute_script(&format!("JSON.stringify(window.__mdEval && window.__mdEval.id === {id} ? window.__mdEval : null)"))?;
        if let Some(state) = parse_inner_json(&raw) {
            if state.get("done").and_then(|v| v.as_bool()) == Some(true) {
                if state.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                    return Ok(state.get("value").and_then(|v| v.as_str()).unwrap_or("null").to_string());
                }
                return Err(WebPageError::Js(state.get("error").and_then(|v| v.as_str()).unwrap_or("").to_string()));
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}
```
  约定：`WebPage::eval_js` 的 `js` 是 async IIFE 函数体且以 `return <JSON 可序列化值>` 结尾；`eval_js` 返回该值的 JSON 文本（`WriteRequest` JS 返回对象，因此 `parse_write_reply` 直接解析该文本）。
- `prepare_write`：确保 host 已建好且 `SIGN_PAGE_READY_JS` 稳定就绪（已就绪直接 Ok；否则重建/回退）。
- `page_get(path_and_query, timeout)`：确保 host 就绪；JS 在页面内 `fetch("https://www.douyin.com" + path_and_query, { method: "GET", credentials: "include" })`，带 `waitForPageJS`（`document.readyState==='complete' && window.bdms` 最多 8s）与 captcha DOM 轮询（参考 Go `pageFetch` 的 `hasCaptcha` 检测与 10s 超时），返回 `{http,text,verify,verifyHeader}`；映射：`verify || verifyHeader 非空 || text 为空` → `Err(WebPageError::Verify)`；http !=200 → `Err(Js(format!("page HTTP {http}")))`；成功返回 `text.as_bytes().to_vec()`。
- `open_verify_page(url, timeout)`：在 STA 线程创建 800x900 可见窗口（`create_window("mydouyin-rs 验证", 800, 900)` + `show_window`），用同一 `user_data_dir` 的共享环境创建可见 `WebHost`，`navigate(url.unwrap_or("https://www.douyin.com/"))`；循环 `pump_messages` 直到窗口关闭或 `timeout`（最长 180s）；关闭并销毁窗口后返回 `Ok(())`。若已存在内部 host，继续保留（共享环境允许两个 controller）。
- `cookies()`/`write_cookies()`：转发 `WebHost::cookies`/`write_cookies`；`close()`：发送 Close 并 `join` 线程（有界，线程收到 Close 立即清理退出）。

- [ ] **Step 3: 编写探针 `crates/web/examples/write_page_probe.rs`**

用法：`write_page_probe --user-data-dir <dir> [--cookies] [--page-get] [--idle-test]`
- 创建 `WritePageHost::start(dir)`；调用 `prepare_write()`，打印 `prepare_write=ok\|err`；
- `--cookies`：write_cookies([(\"probe_ck\",\"value1\")]) 后 cookies() 读回断言存在 probe_ck，打印 `cookie_roundtrip=ok`（值本身不打印，仅名字/长度）；
- `--page-get`：调用 `page_get("/aweme/v1/web/tab/feed/?device_platform=webapp&aid=6383&channel=channel_pc_web&count=10&refresh_index=1&video_type_select=1&aweme_pc_rec_raw_data=%7B%7D&globalwid=&pull_type=0", 20s)` 打印 `page_get bytes=<n> ok` 或错误类型；
- `--idle-test`：准备就绪后 sleep 11s 再 prepare_write，验证自动重建（打印 `idle_rebuild=ok`）。
**注意**：探针可使用匿名新目录或已有账号 webview 目录（如 `$TEMP/mydouyin-m0-login/webview2`）；不得打印 Cookie 值/签名 query。真实写操作在 Task 5/10 用登录账号验收，本任务只验证签名页/桥/读取。运行并记录到 `docs/spikes/m2-webprobe.md`。

- [ ] **Step 4: 编译、测试与提交**

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo test -p mydouyin-web
cargo clippy -p mydouyin-web --all-targets -- -D warnings
cargo check --workspace --all-targets
# 真实探针（匿名目录；记录输出到 docs/spikes/m2-webprobe.md）
cargo run -p mydouyin-web --example write_page_probe -- --user-data-dir "$TEMP/mydouyin-m2-webprobe" --cookies --page-get --idle-test
git add crates/web docs/spikes/m2-webprobe.md
git commit -m "feat(web): 实现隐藏签名页宿主与页面读写桥接"
```
Expected: 编译/测试通过；探针输出 `prepare_write=ok`（若匿名目录签名脚本未就绪，需如实记录并检查就绪判定/回退，不能伪造 ok）、`cookie_roundtrip=ok`、`page_get bytes=... ok`、`idle_rebuild=ok`。

---

## Task 3: 账号存储、Cookie 导入、多账号与账号 UI（R3）

**Files:**
- Create `crates/core/src/cookies.rs`（`Cookie`、格式解析、域修正、logged_in/cookie_header）
- Create `crates/core/src/accounts.rs`（`Account`/`Accounts`/`AccountStore`，DPAPI 文件、旧 schema 迁移、会话目录）
- Create `crates/api/src/auth.rs`（`SelfProfile`、`parse_profile_self`、`DouyinClient::check_login`）
- Modify `crates/api/src/client.rs`（verifyFp 取 Cookie `s_v_web_id` 兜底；`check_login` 保存/恢复 cookies）
- Modify `crates/api/src/lib.rs`（`pub mod auth;`）
- Modify `crates/web/src/login.rs`（`LoginResult` 增加 `sec_uid: String` 并解析 `user.sec_uid`）
- Modify `crates/core/Cargo.toml`（`mydouyin-web` 移入 `[dependencies]`，移除 dev 条目）、`crates/core/src/lib.rs`（`pub mod accounts; pub mod cookies;`）
- Modify `crates/core/src/runtime.rs`（账号事件/命令、登录线程、Cookie 导入校验、切换/删除/退出、启动校验、API 请求带当前账号 Cookie）
- Modify `crates/ui/src/app.rs`、`crates/ui/src/lib.rs` 或新增 `crates/ui/src/accounts.rs`（账号菜单/登录状态/导入对话框/账号列表）
- Modify `crates/core/examples/login_probe.rs`（可选：改用 AccountStore 或保留旧 schema 由迁移测试覆盖；计划要求保留兼容并在迁移测试覆盖旧格式）

**Interfaces:**
- Consumes: `core::secure::{write_private, read_private}`、`core::runtime` 既有命令/事件、`web::login::login_interactive`、`api::client::{DouyinClient, DEFAULT_PROFILE}`。
- Produces:
```rust
// core::cookies
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    #[serde(default)] pub domain: String,
    #[serde(default = "default_path")] pub path: String,
    #[serde(default)] pub expires: i64,
    #[serde(default)] pub secure: bool,
    #[serde(default, rename = "httpOnly", alias = "http_only")] pub http_only: bool,
}
fn default_path() -> String { "/".into() }

#[derive(Debug, PartialEq, Eq)]
pub enum CookieImportError {
    Empty, InvalidJson, NoCookies, MissingSessionid, ParseFailed(String),
}
pub fn parse_import(raw: &str) -> Result<Vec<Cookie>, CookieImportError>;
pub fn logged_in(cookies: &[Cookie]) -> bool;
pub fn cookie_header(cookies: &[Cookie]) -> String;
pub fn sessionid(cookies: &[Cookie]) -> Option<String>;

// core::accounts
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Account { pub session: String, pub uid: String, pub sec_uid: String, pub name: String, pub avatar: String }
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Accounts { #[serde(default)] pub current: String, #[serde(default)] pub list: Vec<Account> }
impl Accounts {
    pub fn new_session(&self) -> String; // "douyin-account-<16 hex>"，由纳秒时间+pid+counter 经 SHA-256 生成，唯一
    pub fn index_of(&self, session: &str) -> Option<usize>;
    pub fn remember(&mut self, account: Account) -> Vec<String>; // 同 sec_uid 旧会话去重返回被丢弃 session
    pub fn remove(&mut self, session: &str) -> Option<String>; // 返回下一当前账号 session（若无返回 None）
    pub fn valid(self) -> Self; // 丢弃空 uid/sec_uid/重复 session；current 失效回退第一个
}
pub struct AccountStore { /* dir */ }
impl AccountStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self;
    pub fn accounts_path(&self) -> PathBuf;                    // dir/accounts.json（DPAPI）
    pub fn account_cookies_path(&self, session: &str) -> PathBuf; // dir/account-cookies/<session>.json（DPAPI）
    pub fn current_cookies_path(&self) -> PathBuf;            // dir/cookies.json（DPAPI 当前账号镜像）
    pub fn webview_dir(&self, session: &str) -> PathBuf;      // dir/webview/<session>
    pub fn load_accounts(&self) -> Accounts;                  // 损坏/缺失 → default；兼容 M0 旧 accounts.json（简单数组）迁移
    pub fn save_accounts(&self, a: &Accounts) -> Result<(), String>;
    pub fn load_cookies(&self, session: &str) -> Result<Vec<Cookie>, String>; // 兼容 M0 旧 cookies.json（session=="default"）
    pub fn cookie_header(&self, session: &str) -> Option<String>;
    pub fn upsert(&self, accs: &mut Accounts, account: Account, cookies: &[Cookie]) -> Result<Vec<String>, String>;
    pub fn switch(&self, accs: &mut Accounts, session: &str) -> Result<(), String>;
    pub fn remove(&self, accs: &mut Accounts, session: &str) -> Result<Option<String>, String>;
    pub fn logout(&self, accs: &mut Accounts) -> Result<(), String>;
}

// api::auth
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfProfile { pub uid: String, pub sec_uid: String, pub nickname: String, pub avatar: String }
pub fn parse_profile_self(body: &[u8]) -> Result<Option<SelfProfile>, ApiError>; // Ok(None)=服务端判定无效/未登录
impl DouyinClient {
    pub fn check_login(&mut self, cookie_header: &str) -> Result<Option<SelfProfile>, ApiError>;
}
```
Runtime 扩展（在既有枚举上新增，不改已有变体）：
```rust
// UiCommand 新增
OpenLogin { add_account: bool },
SubmitCookieImport { raw: String },
SwitchAccount { session: String },
RemoveAccount { session: String },
Logout,
// CoreEvent 新增
Accounts { current: Option<AccountView>, list: Vec<AccountView> },
LoginState { busy: bool, message: Option<String> },
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountView { pub session: String, pub uid: String, pub sec_uid: String, pub name: String, pub avatar: String }
```

- [ ] **Step 1: 实现 `core/cookies.rs`**

解析规则（参考 Go `dy_paste_session_1091.go` 并补齐 `.tiktok.com` 修正）：
1. 输入 trim；空 → `Empty`。
2. 以 `[` 或 `{` 开头 → JSON：数组或 `{cookies:[...]}`；字段 `name, value, domain, path, expirationDate, expires, secure, httpOnly`；无效 JSON → `InvalidJson`。
   - 域名归一：`""`/`douyin.com`/`.douyin.com` → `.douyin.com`；以 `.tiktok.com` 或 `tiktok.com` 结尾（含子域）→ `.douyin.com`（FR-ACC-04 修正）；其它域名丢弃该条。
   - 名字校验（非空、无空白/控制字符/`;`/`=`/`,`）；同 `(name, domain, path)` 后者覆盖；`path` 默认 `/`；`expires` 取 `expirationDate` 或 `expires` 正整数秒，否则 0。
3. 否则按文本/curl/原始头解析为 header 字符串：
   - 若是多行且含 `Cookie:` 行（可多行续行，直到遇到其他 HTTP header 行停止）→ 合并这些值；若是单行去前缀 `Cookie:`。
   - 否则尝试提取 cURL：从 `-H ...cookie:...`、`--cookie ...`、`-b ...` 中取 cookie 值（支持单/双引号与 cmd `^` 转义；找不到再返回原文去 `Cookie:` 前缀）。
   - 按 `;` 分段 split_once('=')，trim name/value；过滤非法名/含换行值；同名后者覆盖；默认 `.douyin.com` + `/`。
4. `NoCookies`/`MissingSessionid`：解析出 0 条 → `NoCookies`；`!logged_in` → `MissingSessionid`。
5. `cookie_header`：`name=value` 以 `"; "` 连接（不输出 domain/属性）。
6. 测试：JSON 数组（含 `.tiktok.com` 修正、非抖音域丢弃、重名覆盖）；`{cookies:[]}` 包装；raw header（单行/多行 `Cookie:`）；bash cURL `-H 'cookie: ...'`；Windows cmd cURL（`^"`/双引号）；缺 sessionid 报错；空/非法 JSON 报错；`cookie_header` 输出。

- [ ] **Step 2: 实现 `core/accounts.rs`**

存储约定（全部经 `secure::write_private/read_private`，DPAPI 绑定当前用户）：
- `accounts.json`：`Accounts` JSON（DPAPI）。
- `account-cookies/<session>.json`：`Vec<Cookie>` JSON（DPAPI），**单一事实来源**。
- `cookies.json`：当前账号 Cookie 的 DPAPI 镜像（兼容 M0/PRD §7.4 表；`switch/upsert/remove/logout` 时同步）。
- `webview/<session>/`：WebView2 用户数据目录（由 web 层使用）。
- 旧 schema 迁移：`load_accounts` 若 `accounts.json` DPAPI 解密后是 JSON 数组（M0 login_probe 格式 `[{uid,name,avatar,current}]`），迁移为 `Accounts { current: "default", list: [Account{session:"default", uid, sec_uid:"", name, avatar}] }`（`sec_uid` 空时用 `"uid:"+uid`? 不行：`valid()` 丢弃空 sec_uid；为兼容保留 `sec_uid = uid` 或 `valid` 允许 uid 非空时 `sec_uid=uid`；计划规定迁移时 `sec_uid = uid`，后续 profile/self 校验刷新为真实 sec_uid）。`load_cookies("default")` 若 `account-cookies/default.json` 不存在则读取旧 `cookies.json`（`Vec<{name,value}>`，缺字段用默认 domain/path）。迁移后调用 `save_accounts`/`save_cookies` 可落新结构。
- 行为细节：
  - `upsert`：设置 `accounts.current = account.session`；`remember` 去重同 `sec_uid`（空 sec_uid 时按 uid）；写该 session cookies + accounts + 当前镜像；删除被去重 session 的 cookies 文件与 `webview/<session>` 目录（best effort，不因删除失败阻断）；返回被丢弃 session 列表。
  - `switch`：`current=session`；读取该 session cookies 写当前镜像 `cookies.json`；保存 accounts。
  - `remove`：删除该 session cookies 文件与 webview 目录（best effort）；从 list 移除；若当前被删则 `current = list.first().session` 并更新镜像，否则不清空；保存 accounts；返回 `Some(next)`/`None`。
  - `logout`：删除当前 account cookies/webview 目录并从 list 移除；若还有其他账号切到第一个（更新镜像）；否则 `current=""`、删除 `cookies.json`、写空 accounts。
  - `new_session`：`sha256(now_nanos || pid || counter)[0..8]` 十六进制 "douyin-account-..."，循环直到不与现有 current/list 重复。
- 测试（Windows 上 DPAPI 可跑）：解析/去重/switch/remove/logout 状态机；文件内容不含 `sessionid` 明文（写入含 sessionid 的 cookies 后读取原始字节断言无明文）；legacy 迁移（在临时目录直接 `write_private` 写入旧 accounts/cookies 结构后校验 `load_accounts/load_cookies`）；`valid` 处理损坏/重复；同名会话去重删除旧文件。

- [ ] **Step 3: 实现 `api/auth.rs` 与 Cookie 注入修正**

1. `parse_profile_self(body)`：解析 `status_code`、`user.{uid,sec_uid,nickname,avatar_thumb.url_list[0]}`；`status_code==0 && user.sec_uid 非空` → `Ok(Some(SelfProfile))`；`status_code==8` 或 `status_code==0 && user 缺 sec_uid` → `Ok(None)`；其它 status_code → `Err(ApiError::StatusCode)`；缺 `status_code` → `ApiError::Other`/`Json`。测试用内联 JSON 覆盖有效/8/空 user/非零/缺字段。
2. `DouyinClient::check_login(cookie_header)`：保存旧 cookies 字符串；`set_cookies(cookie_header)`；`get_raw("/aweme/v1/web/user/profile/self/", "")`；恢复旧 cookies；对返回字节 `parse_profile_self`；网络错误/验证码错误按 `Err(ApiError)` 返回（调用方视为 inconclusive 保守处理）。
3. `client.rs` `build_signed_query`：`verifyFp` 来源改为 `cookie_value(cookie_header, "verifyFp").or_else(|| cookie_value(cookie_header, "s_v_web_id"))`（参考 Go `loginFromCookies`）；补单测验证 `s_v_web_id=...` 被用作 `verifyFp/fp`。

- [ ] **Step 4: `web/src/login.rs` 增加 sec_uid**

`LoginResult` 增加 `pub sec_uid: String`；登录页 profile 解析处提取 `user.sec_uid`（空则允许但后续部分功能受限）；更新 `login_probe` 构造不影响（它只读取现有字段）。检查 `docs`/示例编译。

- [ ] **Step 5: 扩展 `core/src/runtime.rs` 账号状态与命令**

1. `CoreState` 增加：`account_store: AccountStore`、`accounts: Accounts`、`logged_in_profile: Option<AccountView>`、`login_busy: bool`、`api_cookie_snapshot: Option<String>`（当前账号 Cookie header）。
2. `CoreHandle::spawn`：加载 `AccountStore`/`Accounts`；若 `current` 有效则 `load_cookies` 得到 cookie header 存入 `api_cookie_snapshot`（后续 feed/detail 抓取线程在 `DouyinClient::new` 后 `set_cookies(header)`；无账号保持匿名）；发出 `Accounts` 事件；启动后台登录校验线程（`check_login`，用当前 cookie；Valid → 刷新 profile name/avatar/sec_uid 并保存（如变化）；无效 → 发出 `LoginState { busy:false, message: Some("登录已失效，请重新登录或导入 Cookie") }`，**清除**当前 Cookie/置未登录（FR-ACC-07 失效提示重登）；网络/验证错误（`Err(ApiError)`）→ 保守保留原登录态，仅记录/不打扰，可发 `LoginState` 空消息或忽略）。
3. 新命令处理：
   - `OpenLogin { add_account }`：若 `login_busy` 忽略；确定 session：`add_account` → `accounts.new_session()`，否则当前为空也 `new_session`，当前有账号且不 add → 重新登录当前 session；`login_busy=true`，发 `LoginState{busy:true,message:Some("请在弹出的登录窗口扫码登录")}`；后台线程 `web::login::login_interactive(store.webview_dir(&session), Duration::from_secs(180))` 结果通过内部 channel 回 core 线程处理（core 线程不阻塞）：
     - 成功：归一 cookies（`LoginResult.cookies` → `Vec<Cookie>`，domain `.douyin.com`）；`store.upsert` 得到 `Account { session, uid, sec_uid, name, avatar }`；更新 `api_cookie_snapshot`、`accounts`；`login_busy=false`；发 `Accounts` + `LoginState{busy:false,message:Some("登录成功")}`；触发 `ReloadFeed`（像当前核心已有逻辑）并更新后续抓取使用新 Cookie。
     - 失败：`login_busy=false`；发 `LoginState { busy:false, message: Some(错误中文，不包含敏感值) }`。
   - `SubmitCookieImport { raw }`：后台线程：`cookies::parse_import(&raw)`（错误直接回错误消息）；`logged_in` 校验；创建临时 `DouyinClient::new(DEFAULT_PROFILE, config_dir)` 调 `check_login(&cookie_header)`：
     - `Ok(Some(profile))` → 选 session（当前为空→`new_session`；当前有账号且同一登录→更新当前；不同→`new_session` 新账号并切换？计划：始终 `new_session` 除非与现有账号 uid/sec_uid 相同，则更新该账号并切换）；`store.upsert` 保存；同步 cookies 到该账号 webview 页面？Cookie 导入后该账号 WebView2 会话首次使用时可 `WritePageHost::write_cookies` 写入（或懒创建时由 Task 4 同步；计划在账号切换后调用 `page.write_cookies(cookies)` best effort）；更新 snapshot；发 Accounts/LoginState；ReloadFeed。
     - `Ok(None)` → `LoginState` 错误：“Cookie 无效或已过期，请确认已在浏览器登录抖音后重新复制”。
     - `Err(e)`（网络/验证/限流）→ `LoginState` 错误：“验证 Cookie 失败，请检查网络后重试”（不保存）。
   - `SwitchAccount { session }`：若 session 在 list 中：`store.switch`；更新 snapshot；发 Accounts；触发 `ReloadFeed`（并中止当前播放/重置评论状态由后续任务处理）；若目标 session 有新写入的 cookie 镜像同步到 WebView 页面由 Task 4 负责。
   - `RemoveAccount { session }`：`store.remove`；若删的是当前，更新 snapshot 到下一账号或匿名；发 Accounts；当前账号变化时 `ReloadFeed`；旧 session 的 WritePageHost 关闭（由 Task 4 提供 per-session page 缓存/获取函数，Task 3 可先只清状态，Task 4 接入）。
   - `Logout`：`store.logout`；更新 snapshot/accounts；发 Accounts；`ReloadFeed`（匿名）。
4. 登录校验/抓取线程与 `DouyinClient`：修改现有 feed/detail 抓取线程，创建 `DouyinClient::new(DEFAULT_PROFILE, config_dir)` 后若 `api_cookie_snapshot` 非空 `client.set_cookies(header)`（在 spawn 时传入 cloned header，避免共享可变状态）；如果带 Cookie 的请求返回 `status_code==8`/`ApiError::Verify/Empty`，按后续 Task 4 验证/失效流程处理（Task 3 先发 `LoginState` 提示重登并保留原行为）。
5. 纯逻辑测试：账号切换/登录成功状态更新抽成纯函数（例如 `apply_login_success(accounts, session, uid, sec_uid, name, avatar) -> (Accounts, Vec<String>)`、`next_after_logout` 等），单测覆盖多账号/去重/退出切换/无账号退出；`runtime` 现有测试不回归。

- [ ] **Step 6: UI 账号管理**

在 `MydouyinApp`：
- 状态：`accounts: Vec<AccountView>`、`current_account: Option<AccountView>`、`login_busy: bool`、`login_message: Option<String>`、`show_account_panel: bool`、`show_import_dialog: bool`、`import_text: String`。
- 处理 `CoreEvent::Accounts`/`LoginState` 更新状态。
- 顶部栏右侧账号按钮：未登录显示“未登录”；已登录显示头像/昵称（头像如需图片可先用文字缩写/昵称，头像加载可留 Task 6 图片缓存后接入）。点击打开账号面板：
  - 当前账号信息 + 按钮“扫码登录（当前账号）”→ `UiCommand::OpenLogin{add_account:false}`；
  - “添加账号（扫码）”→ `OpenLogin{add_account:true}`；
  - “导入 Cookie”→ 打开导入弹窗（多行 TextEdit，占位文案“粘贴 Cookie 请求头 / Copy as cURL / Cookie-Editor JSON 数组”；按钮“导入”发 `SubmitCookieImport{raw}`；提示校验中/错误来自 `LoginState`）；
  - 账号列表：每个账号行显示 `name (uid)` 与“切换”（非当前时发 `SwitchAccount`）、“删除”（发 `RemoveAccount`，需确认或直接删除按现有 UI 风格）；
  - “退出当前登录”→ `Logout`；
  - `login_busy` 时显示“请在登录窗口完成扫码…”并禁用重复点击；`login_message` 显示可关闭提示条。
- 单测：UI 不直接网络；账号面板状态纯映射可放 `settings_panel`/新 `accounts_ui` 模块测试（如勾选当前账号高亮、错误消息展示条件）；其他靠编译/手动验收。

- [ ] **Step 7: 验证与提交**

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo test -p mydouyin-api -p mydouyin-core -p mydouyin-ui
cargo clippy -p mydouyin-api -p mydouyin-core -p mydouyin-web -p mydouyin-ui --all-targets -- -D warnings
cargo check --workspace --all-targets
git add crates/api crates/core crates/web crates/ui Cargo.lock
git commit -m "feat(account): 增加多账号存储、Cookie 导入与账号管理"
```
Expected: 全部测试/检查通过；旧 `login_probe` 兼容/迁移测试通过；无明文 sessionid 断言通过。

---

## Task 4: 验证兜底编排、页面读取窗口与 Cookie 同步续期（R2）

**Files:**
- Create `crates/core/src/verify.rs`（验证策略纯逻辑、`VerificationRequest`、`run_verification`、`sync_web_cookies`、页面读取窗口判定）
- Modify `crates/core/src/lib.rs`（`pub mod verify;`）
- Modify `crates/core/src/runtime.rs`（写上下文/验证状态、每账号 `WritePageHost` 获取缓存、写完成/验证续接、页面读取窗口、Cookie 同步）
- Modify `crates/ui/src/app.rs`（`VerifyRequired`/`VerifyState` 模态提示与横幅）
- Create `crates/core/examples/verify_probe.rs`（可选：使用真实账号触发验证的探针/说明；如果无法自动触发验证码，只打印用法与账号登录状态，不伪造通过）

**Interfaces:**
- Consumes: `api::web::{WebPage, WriteRequest, WriteReply, WriteKind}`、`core::write::{WriteGate, send_write, WriteFailure, PendingWrite}`、`core::accounts::AccountStore`、`web::write_page::WritePageHost`。
- Produces:
```rust
// core::verify
pub const ON_PAGE_WINDOW: std::time::Duration = std::time::Duration::from_secs(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyKind { Passport, Captcha }

#[derive(Debug, Clone)]
pub struct VerificationRequest {
    pub kind: VerifyKind,
    pub scene: String,
    pub decision: String,
    pub url: Option<String>,
    pub pending: PendingWrite,
}

#[derive(Debug)]
pub enum VerifyOutcome {
    Resent(Result<WriteReply, WriteFailure>),
    ManualRetry(String),   // 例如评论遇验证码：提示用户重新发送
    Message(String),       // 未完成/再次要求验证等提示
}

pub fn verify_hint(kind: VerifyKind, scene: &str) -> String;
pub fn should_auto_resend(kind: VerifyKind, write_kind: WriteKind) -> bool; // Passport: true 全部；Captcha: Comment=false，其它=true
pub fn read_via_page(on_page_until: Option<std::time::Instant>, now: std::time::Instant) -> bool;
pub fn classify_page_fetch(http: u16, text: &str, verify: bool, verify_header: &str) -> Result<Vec<u8>, mydouyin_api::web::WebPageError>;
pub fn sync_web_cookies(
    page: &dyn mydouyin_api::web::WebPage,
    store: &crate::accounts::AccountStore,
    accounts: &mut crate::accounts::Accounts,
    session: &str,
) -> Result<bool, String>;
/// 执行可见验证页面并在需要时续接重发；由 core 后台线程调用。
pub fn run_verification(
    page: &dyn mydouyin_api::web::WebPage,
    gate: &crate::write::WriteGate,
    req: &VerificationRequest,
    gate_timeout: std::time::Duration,
) -> VerifyOutcome;
```
- Runtime 状态/事件扩展（在 Task 3 已加事件基础上）：
```rust
// CoreEvent 新增
VerifyRequired { kind: VerifyKind, scene: String, hint: String },
VerifyState { active: bool, message: Option<String> },
// 内部 WriteContext 用于写成功后统一收尾与验证续接
pub enum WriteContext {
    Like { aweme_id: String, desired: bool, before: InteractionSnapshot },
    Collect { aweme_id: String, aweme_type: i64, desired: bool, before: InteractionSnapshot },
    Follow { aweme_id: String, author_uid: String, desired: bool, before: InteractionSnapshot },
    CommentLike { video_id: String, comment_id: String, reply: bool, desired: bool },
    PublishComment { video_id: String, draft: CommentDraft },
    Danmaku { video_id: String, text: String, at_ms: i64, uid: String },
}
// InteractionSnapshot / InteractionState 在 Task 5 定义（Task 4 先引用/定义骨架，Task 5 使用）
```
- 页面缓存：runtime 增加 `pages: HashMap<String, Arc<WritePageHost>>`（按当前账号 session lazy 创建；切换账号/删除/退出时关闭对应 page 并移除；未登录时无 page）。每次写/读完成或验证后同步页面 Cookie 到当前账号存储并更新 `api_cookie_snapshot`。

- [ ] **Step 1: 实现 `core/verify.rs` 纯策略与工具**

1. `should_auto_resend`：`Passport => true`；`Captcha => write_kind != WriteKind::Comment`（评论遇验证码不自动重发，返回 `ManualRetry`）。
2. `verify_hint`：`Passport` → “抖音要求先完成身份验证（短信或扫码），请在弹出的验证窗口完成验证”；`Captcha` → “抖音要求完成安全验证，请在弹出的验证窗口完成验证”。
3. `read_via_page(on_page_until, now)`：`until.map_or(false, |t| now < t)`。
4. `classify_page_fetch`：`verify || !verify_header.trim().is_empty() || text.is_empty()` → `Err(WebPageError::Verify)`；`http == 403` → `Err(WebPageError::Js("HTTP 403"))`；`http != 200` → `Err(Js(...))`；否则 `Ok(text.as_bytes().to_vec())`。
5. `sync_web_cookies`：`page.cookies()` → 组成 `Vec<Cookie>`（domain `.douyin.com` path `/`）；若 `!logged_in(new)` 则**不覆盖**返回 `Ok(false)`（防止页面未登录快照覆盖有效登录，参考 Go syncCookies 保护）；若与现有 session cookies 不同（比较 name/value 集合，忽略顺序）则写入 `store.upsert`? 不要改 accounts metadata，仅 `save_cookies(session)` 并（若 session==current）更新当前镜像；返回 `Ok(true)`。不重置 `accounts.current`。
6. `run_verification`：
   - `gate.lock(Interactive)` 仅在重发阶段持有；先调用 `page.open_verify_page(req.url.as_deref(), 180s)`（阻塞直到用户关闭/超时；该调用在 core 后台线程执行，不阻塞 UI/core 循环）。
   - 完成后：
     - 若 `should_auto_resend(kind, req.pending.request.kind)`：`let _guard = gate.lock(Interactive);` 调 `page.eval_js(&req.pending.resend_js, 60s)` → `parse_write_reply` → 按 `classify_reply`（用 pending.request 与 resend_js）判断：
       - Success → `VerifyOutcome::Resent(Ok(reply))`
       - Fatal(VerifyPassport/Captcha) → `VerifyOutcome::Resent(Err(f))`（运行时决定是否提示再次验证，最多提示不再级联自动重发）
       - Fatal(other) → `VerifyOutcome::Resent(Err(f))`
       - Retry → 不再自动重试评论；对非评论可重试一次（简单：返回 `VerifyOutcome::Resent(Err(RetriesExhausted(...)))` 或提示重试；M2 计划规定验证后续接只发一次）。
     - 否则（Captcha+Comment）：`VerifyOutcome::ManualRetry("验证已通过，请重新点击发送评论")`。
   - 若 `open_verify_page` 失败/超时（WebError → 字符串）：返回 `VerifyOutcome::Message("验证未完成：请重试")`（不自动重发）。
7. 单元测试：`should_auto_resend` 组合（Passport×6 kind、Captcha×6）；`read_via_page` 边界；`classify_page_fetch` 各分支；`sync_web_cookies` 用 mock WebPage 返回有效/缺 sessionid cookies 验证 AccountStore 写入与不覆盖（临时目录 DPAPI）；`run_verification` 用 mock WebPage（open_verify_page Ok，eval_js 返回成功/验证再次要求/need login/错误）验证：Passport 自动重发一次并返回 Resent；Captcha+Comment 不 eval_js 返回 ManualRetry；Captcha+Like 自动重发；open_verify_page 错误 → Message 且不 eval_js。

- [ ] **Step 2: 接入 runtime 写完成/验证状态机**

1. 统一写任务执行（供 Task 5/7/8 使用）：在 core 线程内接收 `UiCommand` 后，生成 `WriteContext` + `WriteRequest`，spawn 线程：
   - 获取/创建当前账号的 `Arc<WritePageHost>`（无账号 → 直接回 `WriteFailure`/错误“请先登录后再操作”）；
   - `send_write(page.as_ref(), &gate, &request, DEFAULT_RETRY_DELAY)`；
   - 结果通过内部 channel 回 core 线程 `InternalEvent::WriteDone { ctx, result }`；
   - core 线程处理 `WriteDone`：
     - `Ok(reply)`：`sync_web_cookies` 更新 snapshot；按 `ctx` 应用状态更新（Task 5/7/8 定义）；发对应事件。
     - `Err(VerifyPassport{scene,decision,url,pending})` 或 `Err(VerifyCaptcha{pending})`：记录 `pending_context: Option<(WriteContext, VerificationRequest)>`（一次只允许一个验证；若已有验证进行中，后续失败写直接回错误“正在等待验证完成”）；发 `VerifyRequired{kind,scene,hint}` + `VerifyState{active:true,message:Some(hint)}`；spawn 验证线程调用 `run_verification`；结果通过内部 channel `InternalEvent::VerifyDone { ctx, outcome }`：
       - `VerifyOutcome::Resent(Ok(reply))` → 同成功：sync cookies + 应用 ctx + 发 `VerifyState{active:false,message:Some("验证完成")}`；
       - `Resent(Err(VerifyPassport/Captcha))` → 发 `VerifyState{active:false,message:Some("仍需完成验证，请重试")}` + 回滚 ctx 状态 + Error；
       - `ManualRetry(msg)` → `VerifyState{active:false,message:Some(msg)}`；设置 `on_page_until = now + ON_PAGE_WINDOW`（Captcha 验证通过后页面读取窗口，即使评论需手动重发也生效）；对评论保留 UI 草稿（UI 不清空草稿，显示提示）；不应用成功状态。
       - `Message(msg)` → `VerifyState{active:false,message:Some(msg)}` + 回滚 ctx + Error。
     - 其它失败（NeedLogin → 发 Error“抖音说没登录，请重新扫码登录”，可发 LoginState 提示；NotSigned → “抖音网页签名尚未就绪，请稍后重试”；Refused/RetriesExhausted/Web → Error 中文摘要）→ 回滚 ctx 状态 + Error。
2. 页面读取窗口：core 状态 `on_page_until: Option<Instant>`；提供 helper `fetch_read_json_bytes(path, query)`（供 Task 6 comments/emoji 使用）：
   - 若 `on_page_until` 有效：后台线程直接 `page.page_get("https://www.douyin.com" + path + "?device_platform=webapp&aid=6383&channel=channel_pc_web&" + query, 20s)` → `classify_page_fetch` → 成功返回 bytes；`Verify` 或失败：触发安全验证（`VerifyCaptcha` flow：发 VerifyRequired，打开可见验证页；完成后把 `on_page_until` 延长并重试读取一次）。
   - 否则先走直接 HTTP（Task 6 提供闭包）；若直接 HTTP 返回 `ApiError::Verify/Empty/NotJson/Status{403}` → 触发可见验证 + `on_page_until` 窗口 + 验证后重试一次；其它错误 → 直接错误事件。
3. UI：`VerifyRequired` 时显示模态遮罩/横幅文案（“抖音要求验证，请在弹出的窗口完成验证” + scene 提示 + 不可关闭直到 `VerifyState.active=false` 或提供“我已完成/关闭”提示）；`VerifyState` 更新/清除；不自行直接网络。
4. 验证：编译/既有测试 + 新增纯逻辑/mock 测试；注释说明真实验证流程需 Task 10 人工验收触发，不伪造。

- [ ] **Step 3: 提交**

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo test -p mydouyin-core -p mydouyin-web
cargo clippy -p mydouyin-core -p mydouyin-web -p mydouyin-ui --all-targets -- -D warnings
cargo check --workspace --all-targets
git add crates/core crates/ui
git commit -m "feat(verify): 增加写操作验证兜底编排与 Cookie 同步"
```

---

## Task 5: 点赞/收藏/关注、乐观状态与快捷键（R5）

**Files:**
- Modify `crates/api/src/feed.rs`（FeedItem 增加互动/作者字段并解析）
- Create `crates/api/src/write_ops.rs`（互动写请求构造：like/collect/follow/comment_digg）
- Modify `crates/api/src/lib.rs`（`pub mod write_ops;`）
- Modify `crates/core/src/runtime.rs`（互动状态、`ToggleLike/ToggleCollect/ToggleFollow` 处理、`InteractionState`/`Interaction` 事件、写上下文收尾）
- Modify `crates/ui/src/shortcuts.rs`、`crates/ui/src/app.rs`（按钮、计数、Z/C 快捷键、X 评论开关预留）
- Modify `crates/ui/src/lib.rs`/新增测试

**Interfaces:**
- Consumes: `api::web::WriteRequest/WriteKind`、`core::write::{send_write, validate_follow_reply, WriteFailure}`、`core::verify::{WriteContext, ...}`（Task 4 定义 `WriteContext`/`InteractionSnapshot`；若 Task 4 骨架未含快照字段，Task 5 补全并同步更新）。
- Produces:
```rust
// api::feed::FeedItem 新增字段
pub aweme_type: i64,
pub author_uid: String,      // author.uid
pub author_sec_uid: String,  // author.sec_uid
pub follow_status: i64,      // author.follow_status (0/1/2)
pub liked: bool,             // digged == 1
pub saved: bool,             // saved == 1
// qualities/is_live/commerce/... 保持现有字段

// api::write_ops
pub const LIKE_PATH: &str = "/aweme/v1/web/commit/item/digg/";
pub fn like_request(aweme_id: &str, on: bool) -> WriteRequest; // body aweme_id=..&item_type=0&type=1|0; tries 3
pub const COLLECT_PATH: &str = "/aweme/v1/web/aweme/collect/";
pub fn collect_request(aweme_id: &str, aweme_type: i64, on: bool) -> WriteRequest; // body action=1|0&aweme_id=..&aweme_type=..
pub const FOLLOW_ENDPOINT: &str = "https://www.douyin.com/aweme/v1/web/commit/follow/user/";
pub fn follow_request(author_uid: &str, on: bool) -> WriteRequest; // body user_id=..&type=1|0
pub const COMMENT_DIGG_PATH: &str = "/aweme/v1/web/comment/digg";
pub fn comment_digg_request(video_id: &str, cid: &str, reply: bool, on: bool) -> WriteRequest; // query per Go SetCommentLiked
```
```rust
// core::runtime 新增
#[derive(Debug, Clone, PartialEq)]
pub struct InteractionSnapshot {
    pub aweme_id: String,
    pub liked: bool,
    pub saved: bool,
    pub follow_status: i64,
    pub like_count: i64,
}
// CoreEvent 新增
Interaction(InteractionSnapshot),
// UiCommand 新增（Task 3 已有账号命令之外）
ToggleLike, ToggleCollect, ToggleFollow,
```
UI shortcuts 新增：`Z → ShortcutAction::ToggleLike`、`C → ToggleCollect`、`X → ToggleComments`（X 调 `OpenComments`/`CloseComments` 由 Task 6 UI 面板使用；Task 5 先映射并发送开关信号/本地状态）。

- [ ] **Step 1: 扩展 `api/feed.rs` 字段解析**

1. 在 `parse_aweme` 解析并填充：`aweme_type = a["aweme_type"] as_i64 unwrap_or(0)`；`author_uid = author.uid`（字符串或数字转字符串）；`author_sec_uid = author.sec_uid`；`follow_status = author.follow_status as_i64 unwrap_or(0)`；`liked = a["digged"]==1`；`saved = a["saved"]==1`（缺失 → false/0/空串）。
2. 更新所有 `FeedItem { ... }` 构造（feed.rs 测试/ live 卡/ detail 复用）；M0/M1 现有 feed 测试断言保持；新增 `parses_interaction_fields` 测试（带 digged/saved/follow_status/uid/sec_uid 的 JSON）。
3. 其它 crate 因 `FeedItem` 新增字段需同步补默认值（`runtime.rs`/测试构造如有）。

- [ ] **Step 2: 实现 `crates/api/src/write_ops.rs`**

按 Interfaces 构造 `WriteRequest::form(...)`：
- 全部 `priority: WritePriority::Interactive`；like/collect/follow/comment_digg `tries: 3`；
- like body 顺序 `aweme_id=<id>&item_type=0&type=<0|1>`（`on` → `type=1`）；
- collect body `action=<1|0>&aweme_id=<id>&aweme_type=<aweme_type>`；
- follow body `user_id=<author_uid>&type=<1|0>`，endpoint 为完整 `FOLLOW_ENDPOINT`，query/body 按 `url::form_urlencoded` 风格转义（可用 `crate::client::query_escape` 或 `serde_urlencoded` 手动 `form_encode` helper；新增 `pub fn form_pair(k,v)->String` 使用 `query_escape` 但空格编码为 `+`/`%20` 均可；测试包含特殊字符 ID）；
- comment_digg query 按参考 Go：`cid, aweme_id, digg_type(1 赞/2 取消), channel_id=0, app_name=aweme, item_type=0, level(1 评论/3 回复), enter_from=video_detail, previous_page=video_detail`，body 空。
- 测试：断言 kind/tries/priority/endpoint/body/query 精确匹配（like on/off、collect 68 图文、follow on/off、comment reply 1/3 与 on/off），body/query 不含 Cookie/token。

- [ ] **Step 3: runtime 互动状态与写收尾**

1. 当前视频元数据建立时初始化 `InteractionSnapshot { aweme_id, liked: item.liked, saved: item.saved, follow_status: item.follow_status, like_count: item.likes }`，发 `CoreEvent::Interaction`；切换视频/ended 保留（供 UI）。
2. `ToggleLike/ToggleCollect/ToggleFollow`：
   - 无当前视频或 undefined 字段忽略；
   - 无登录账号 → 发 `CoreEvent::Error("请先登录后再操作（可在右上角账号菜单扫码或导入 Cookie）")`，不改状态；
   - 计算 `before = current_snapshot` 与 `desired = !before.liked/saved/(follow_status==0)`；**乐观更新** UI 状态（liked/saved/follow_status、like_count±1；follow_status desired → 1/0）并发 `Interaction` 事件；
   - 构造 `WriteContext`（含 `before` 快照）与 `WriteRequest`（like_request / collect_request(item.aweme_type) / follow_request(item.author_uid)），提交 Task 4 写任务队列；
   - 成功收尾：Like → 保持 liked=desired、like_count 按 desired 调整（若 before 已含旧值则只在当前仍为乐观值时应用）；Collect → saved=desired；Follow → `validate_follow_reply(&reply, desired)` 得 status，更新 `follow_status`（失败则回滚）；
   - 失败/验证需人工重发/回滚：恢复 `before` 并发 `Interaction(before)` + `Error(中文原因)`；验证成功续接则按成功应用。
3. 纯逻辑抽出并测试：`toggle_like_state(&mut snapshot, desired_matches...)` 或 `apply_interaction_success(snapshot, ctx, reply)` / `rollback_interaction(snapshot, before)`：点赞/收藏/关注成功/失败/验证后状态与计数断言；`follow_status` 不一致回滚。
4. `FeedItem` 更新：current item metadata 保留在 runtime（当前 item）；后续加载同 id 时用最新 liked/saved 覆盖缓存（可选，M2 至少当前会话状态正确）。

- [ ] **Step 4: UI 互动按钮、计数与快捷键**

- `MydouyinApp` 保存 `interaction: Option<InteractionSnapshot>`；处理 `CoreEvent::Interaction` 更新；视频叠加层右侧/底栏增加：点赞按钮（心形/文字“赞”+`like_count`，高亮当 liked）、收藏（“收藏”高亮当 saved）、关注按钮（作者旁“关注/已关注/互相关注”由 follow_status 映射：0→关注、1→已关注、2→互关；无 author_uid 时禁用）；点击发 `ToggleLike/ToggleCollect/ToggleFollow`。
- 快捷键：`shortcuts.rs` 映射 `Z→ToggleLike`、`C→ToggleCollect`、`X→ToggleComments`；`app.rs` 处理：Z/C 发对应 UiCommand；X 切换评论抽屉（Task 6 前可先发 OpenComments/CloseComments，并在 Task 6 渲染）。
- shortcuts 单测更新：Z/C/X 映射与输入焦点保护；原 W/S/A/D/M/F/Esc 断言保持。
- 错误提示：`CoreEvent::Error` 已由现有 banner 展示；未登录时文案包含“请先登录”提示用户打开账号菜单。

- [ ] **Step 5: 验证与提交**

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo test -p mydouyin-api -p mydouyin-core -p mydouyin-ui
cargo clippy -p mydouyin-api -p mydouyin-core -p mydouyin-ui --all-targets -- -D warnings
cargo check --workspace --all-targets
git add crates/api crates/core crates/ui
git commit -m "feat(interaction): 增加点赞收藏关注写操作与界面按钮"
```
Expected: 单元测试全过；真实写操作人工验收项写入 Task 10 报告清单（登录账号点赞/收藏/关注后刷新状态一致）。

---

## Task 6: 评论读取、表情、图片缓存与评论面板（R6）

**Files:**
- Create `crates/api/src/comment.rs`（Comment/CommentPage/CommentPic/Emoji 解析与查询构造）
- Modify `crates/api/src/lib.rs`（`pub mod comment;`）
- Create `crates/core/src/comments.rs`（评论/回复/表情/评论赞业务服务，含页面读取兜底）
- Create `crates/core/src/images.rs`（图片下载缓存服务）
- Modify `crates/core/src/lib.rs`（`pub mod comments; pub mod images;`）
- Modify `crates/core/src/runtime.rs`（UiCommand/CoreEvent 评论/图片接线）
- Modify `crates/ui/Cargo.toml`（`image = { version = "0.25.10", default-features = false, features = ["png", "jpeg", "webp", "gif"] }`）
- Create `crates/ui/src/comments.rs`（评论抽屉 UI、图片解码缓存、表情解析/渲染）
- Modify `crates/ui/src/app.rs`、`lib.rs`（打开/关闭面板、X 键/按钮、错误显示）

**Interfaces:**
- Consumes: `api::client::{DouyinClient, BASE_QUERY}`、`api::web::WebPage`、`core::verify::read_via_page/classify_page_fetch`、`core::runtime` 事件通道、`core::write::send_write`（评论赞）、`core::verify` WriteContext。
- Produces:
```rust
// api::comment
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct CommentPic { pub thumb: String, pub origin: String }
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Comment {
    pub id: String,
    pub text: String,
    pub author: String,
    pub author_sec_uid: String,
    pub avatar: String,
    pub reply_to: String,
    pub reply_to_sec_uid: String,
    pub reply_to_reply_id: String,
    pub likes: i64,
    pub replies: i64,
    pub created_at: i64,
    pub liked: bool,
    pub pics: Vec<CommentPic>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentPage { pub comments: Vec<Comment>, pub cursor: i64, pub has_more: bool }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Emoji { pub name: String, pub url: String }
pub fn parse_comments(body: &[u8]) -> Result<CommentPage, ApiError>;
pub fn parse_replies(body: &[u8]) -> Result<CommentPage, ApiError>;
pub fn parse_emojis(body: &[u8]) -> Result<Vec<Emoji>, ApiError>;
pub fn comments_query(video_id: &str, cursor: i64, insert_id: &str) -> String;
pub fn replies_query(video_id: &str, comment_id: &str, cursor: i64, insert_id: &str) -> String;

// core::runtime 新增命令/事件
// UiCommand
OpenComments, CloseComments, LoadMoreComments,
LoadReplies { comment_id: String },
LoadMoreReplies { comment_id: String },
ToggleCommentLike { comment_id: String, reply: bool },
FetchImage { url: String },
// CoreEvent
Comments { video_id: String, reset: bool, items: Vec<Comment>, has_more: bool, loading: bool, error: Option<String> },
Replies { comment_id: String, items: Vec<Comment>, has_more: bool, error: Option<String> },
Emojis { items: Vec<Emoji> },
CommentLikeUpdated { comment_id: String, liked: bool, likes: i64 },
Image { url: String, bytes: Vec<u8> },
```
`Comment` 在 api 中带 serde 仅便于 UI/core 事件克隆；实际解析由 `parse_comments` 手工从 JSON 构造（JSON 字段为 `comments`/`text`/`user.nickname`/`user.sec_uid`/`user.avatar_thumb.url_list`/`digg_count`/`reply_comment_total`/`create_time`/`reply_to_username`/`reply_to_user_sec_id`/`reply_to_reply_id`/`user_digged`/`image_list.{medium_url,thumb_url,origin_url}`/`reply_comment[].cid`；`reply_to_reply_id=="0"` 归一为空串）。列表接口返回 `comments` 数组，回复接口返回 `comments` 数组（参考 Go `Replies` 同样解析 `comments`）。

- [ ] **Step 1: 实现 `api/comment.rs` + 测试**

1. `parse_comments`/`parse_replies`：解析 `status_code`（非 0 → `ApiError::StatusCode`；8 → NeedLogin 用 StatusCode 8 表示由上层识别）、`comments`、`cursor`、`has_more`（数字或 bool 容错）；每个 comment 映射上述字段； pics 从 `image_list` 取 thumb=medium/thumb/origin 优先 medium，origin=origin/thumb；`liked = user_digged != 0`；`created_at` 秒；`author_sec_uid = user.sec_uid`；`avatar = user.avatar_thumb.url_list[0]`；`reply_to_reply_id` 0→""；缺失字段默认空/0。
2. `parse_emojis`：`emoji_list[].display_name` + `emoji_url.url_list[0]`；去重保序、空名/空 URL 跳过。
3. 查询构造：
   - `comments_query`：`aweme_id=<esc>&cursor=<cursor>&count=20&item_type=0&insert_ids=<esc>&whale_cut_token=&cut_version=1&rcFT=`
   - `replies_query`：`item_id=<esc video>&comment_id=<esc cid>&cut_version=1&cursor=<cursor>&count=20&item_type=0`，cursor==0 且 insert_id 非空追加 `&insert_ids=<esc>`。
4. 测试：完整 sample JSON（两楼、一条回复、带图、带 @、liked、has_more true）解析断言；空 comments；status_code 8；emoji sample 去重；query 转义/字段精确。

- [ ] **Step 2: 实现 `core/comments.rs` 业务与读取兜底**

状态（放在 runtime 或独立结构由 runtime 持有）：`CommentState { video_id, items, cursor, has_more, loading, error, replies: HashMap<String, ReplyState>, emojis: Vec<Emoji>, emojis_loaded: bool, like_pending: HashSet<String> }`；切换视频时 reset；只在评论面板打开/请求时加载。

读取流程（后台线程，不阻塞 core 循环）：
- `fetch_comments_page(video_id, cursor, insert_id)`：
  - 若 `read_via_page(on_page_until, now)` 为真：用当前账号 WritePageHost 的 `page_get(format!("{path}?device_platform=webapp&aid=6383&channel=channel_pc_web&{query}"), 20s)` → `classify_page_fetch(http,text,verify,verify_header)`；注意 `WebPage::page_get` 已内部返回 `Vec<u8>` 或 `WebPageError::Verify`/`Js`，直接使用；成功 bytes → parse；Verify → 触发安全验证流程（Task 4）并在完成后重试一次；其它错误 → Comments error。
  - 否则直接 HTTP：`DouyinClient::new(DEFAULT_PROFILE, config_dir)` + 当前 cookie snapshot → `get_raw(path, &query)`；成功 parse；若 `ApiError::StatusCode{code:8}` → 发错误“请先登录后查看评论”；若 `ApiError::Verify/Empty/NotJson` 或 `Status{403}` → 触发可见验证（Task 4）+ 设置 on_page_until + 验证后重试一次；其它错误 → Comments error。
- 回复同理走 `replies_query` 与 `/aweme/v1/web/comment/list/reply/`；`LoadReplies/LoadMoreReplies` 维护 cursor/has_more。
- `OpenComments`：reset 状态、发 `Comments{loading:true}`；后台加载第一页；同时若未加载 emoji，后台加载 `/aweme/v1/web/emoji/list`（同样页面兜底）→ `Emojis`。
- `ToggleCommentLike { comment_id, reply }`：需登录；在 items 或 replies 中找到 comment，记录 before(liked,likes)，乐观更新（liked 翻转、likes ±1）并发 `CommentLikeUpdated`；构造 `comment_digg_request(video_id, cid, reply, desired)` 走 Task 4 写任务（WriteContext::CommentLike），成功保持、失败回滚发 `CommentLikeUpdated(before)` + Error。
- 测试：纯状态机（`apply_page_result`、cursor/has_more 追加、reset、like 回滚）与解析；页面读取兜底策略复用 Task 4 纯函数测试。

- [ ] **Step 3: 实现 `core/images.rs` 图片缓存与 `FetchImage`**

- `UiCommand::FetchImage { url }`：只允许 `http://`/`https://` 图像 URL（非 http 拒绝）；若 core 内存缓存命中直接回 `CoreEvent::Image`；否则后台线程用 `reqwest::blocking::Client`（`timeout 10s`、`default-features=false, rustls` 等现有依赖，**不携带任何 Cookie**）GET 下载，限制响应体 ≤5MB，成功回 `CoreEvent::Image { url, bytes }`；失败只在日志/忽略（不刷错误横幅），可发 Error 仅在调试？计划：忽略失败或记 `Image` 空 bytes? 用 `CoreEvent::Image { url, bytes: vec![] }` 标记失败供 UI 占位；缓存上限 256 条/总 bytes ≤32MB，超出按最早插入淘汰（简化 VecDeque 顺序）。
- 测试：URL 校验、缓存容量淘汰纯逻辑；不在日志输出 URL query。

- [ ] **Step 4: 实现 UI 评论抽屉（`ui/src/comments.rs`）**

- 状态：`comments_open: bool`、`comments: Vec<Comment>`、`comments_loading/has_more/error`、`replies: HashMap<String, (Vec<Comment>, bool, bool)>`、`emojis: Vec<Emoji>`、`textures: HashMap<String, Option<egui::TextureHandle>>`（解码 `image::load_from_memory` → RGBA → `ColorImage` → texture；失败/空 bytes 缓存 None 显示占位）。
- `app.rs` 收到 `OpenComments`（X 键/评论按钮）切换面板：打开时发 `UiCommand::OpenComments`；`CloseComments` 关闭；面板高度约窗口 40% 或右侧 360px `SidePanel::right`/`TopBottomPanel::bottom`（按现有布局选稳定方案，不遮住视频控制条）。列表 `ScrollArea`：
  - 每条评论：头像（`FetchImage(avatar)` → 圆形/方形小图即可）、作者名、时间/属地（可选）、正文；正文按 `[表情名]` 拆分渲染（`split_emoji_tokens` 纯函数：命中 emoji map 的 `[name]` 渲染 18px 小图，否则文本；测试）；图片缩略图 `pics` 用 `FetchImage(thumb)` 横向显示（点击可暂不放大或打开原图 URL 不支持外部打开 M2，显示缩略图即可）；回复信息 `回复 @xxx`；点赞按钮显示赞数，点击发 `ToggleCommentLike{cid, reply:false}`；"展开 N 条回复"点击发 `LoadReplies`，回复列表缩进显示（赞/回复同理 `reply:true`）；`has_more` 显示“加载更多评论”发 `LoadMoreComments`；回复分页“加载更早回复”发 `LoadMoreReplies`。
  - 处理 `Comments`/`Replies`/`Emojis`/`CommentLikeUpdated`/`Image` 事件更新状态。
  - 加载中/空/错误占位；错误显示在面板内。
- 测试：`split_emoji_tokens` 纯函数测试（普通文本、表情、混合、未知 `[xxx]` 保持文本）；其余靠截图/手动验收。

- [ ] **Step 5: 验证与提交**

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo test -p mydouyin-api -p mydouyin-core -p mydouyin-ui
cargo clippy -p mydouyin-api -p mydouyin-core -p mydouyin-ui --all-targets -- -D warnings
cargo check --workspace --all-targets
cargo build --release -p mydouyin-app
# 截图冒烟（评论抽屉需手动打开；先保证主界面 --shot 不回归）
./target/release/mydouyin-rs.exe --config-dir "$TEMP/mydouyin-m2-comments" --shot "$TEMP/m2_ui_shot.png"
git add crates/api crates/core crates/ui Cargo.lock
git commit -m "feat(comments): 增加评论读取、表情与评论面板"
```
Expected: 测试/检查通过；截图正常；真实评论列表/楼中楼/表情图片显示列为 Task 10 人工验收项。

---

## Task 7: 发评论与 ImageX 带图上传（@/表情/图片，不自动重试）（R4）

**Files:**
- Create `crates/api/src/upload.rs`（图片尺寸探测、上传凭证解析、ImageX AWS4-HMAC-SHA256 apply/upload/commit、ImageX 错误解析）
- Modify `crates/api/src/comment.rs`（`CommentImage`、`PublishMention`、`encode_text_extra`、`PublishedComment`、`parse_published_comment`、`comment_publish_js`、`comment_resend_js`、`build_comment_publish_body`）
- Modify `crates/api/Cargo.toml`（新增 `sha2 = "0.11.3"`）、`crates/api/src/lib.rs`（`pub mod upload;`）
- Modify `crates/core/src/runtime.rs`（`CommentDraft`/`ImageAttachment`、`PublishComment` 命令/事件、发布后台流程与验证策略、草稿保留）
- Modify `crates/ui/Cargo.toml`（`rfd = "0.18.0"`、`arboard = "3.7.0"`）
- Modify `crates/ui/src/comments.rs`、`app.rs`（composer：文本/表情/@/图片选择/拖拽/粘贴/发送、发布状态/错误）

**Interfaces:**
```rust
// api::comment
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishMention { pub user_id: String, pub sec_uid: String, pub nickname: String }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentImage { pub uri: String, pub width: i64, pub height: i64, pub format: String }
pub fn encode_text_extra(text: &str, mentions: &[PublishMention]) -> String;
pub fn build_comment_publish_body(video_id: &str, text: &str, reply_id: Option<&str>, reply_to_reply_id: Option<&str>, mentions: &[PublishMention], image: Option<&CommentImage>, pasted: bool) -> String;
pub fn parse_published_comment(body: &[u8]) -> Result<PublishedComment, ApiError>;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedComment { pub id: String, pub text: String }
pub fn comment_publish_js(body: &str) -> String; // 含 captcha DOM 轮询 + waitForSigningJS + notReady + csrf header
pub fn comment_resend_js(body: &str) -> String;

// api::upload
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageMeta { pub width: u32, pub height: u32, pub format: &'static str }
pub fn probe_image(data: &[u8]) -> Result<ImageMeta, String>; // png/jpeg/gif/webp
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadAuth { pub access_key: String, pub secret_key: String, pub session_token: String, pub service_id: String, pub clock_offset_sec: i64 }
pub fn parse_upload_auth(body: &[u8]) -> Result<UploadAuth, String>;
pub fn upload_comment_image(
    gateway: &str,
    http: &reqwest::blocking::Client,
    auth: &UploadAuth,
    data: &[u8],
    file_name: &str,
    user_id: &str,
    meta: ImageMeta,
) -> Result<CommentImage, String>;
pub const COMMENT_UPLOAD_AUTH_JS: &str; // 页面内 fetch /aweme/v1/web/comment/upload/auth/... 返回 {http,text}

// core::runtime 新增
#[derive(Debug, Clone)]
pub struct ImageAttachment { pub data: Vec<u8>, pub file_name: String, pub pasted: bool }
#[derive(Debug, Clone)]
pub struct CommentDraft {
    pub video_id: String,
    pub text: String,
    pub reply_id: Option<String>,
    pub reply_to_reply_id: Option<String>,
    pub mentions: Vec<mydouyin_api::comment::PublishMention>,
    pub image: Option<ImageAttachment>,
}
// UiCommand 新增
PublishComment { draft: CommentDraft },
// CoreEvent 新增
CommentPublished { video_id: String, comment: mydouyin_api::comment::PublishedComment },
CommentPublishState { busy: bool, message: Option<String> },
```

- [ ] **Step 1: `api/comment.rs` 发布协议与 `text_extra`**

1. `encode_text_extra`：移植 Go `resolvePublishMentions`/`encodePublishTextExtra`：
   - 计算字符→UTF-16 索引表（按 `char` 字节起点映射 `utf16` 计数，BMP+1、>0xFFFF+2）；
   - 过滤空昵称/无 user_id/sec_uid 的 mention；按昵称字节长度降序稳定排序；对每个 `@昵称` 在文本中做“完整 UTF-8 字符边界”且不与已匹配区间重叠的首次匹配；生成 `{start,end,user_id,sec_uid,type:0}` 按 start 排序 JSON 数组；无匹配返回 `"[]"`。
   - 测试：纯文本无 mention → `[]`；单 mention 在句首/中间/结尾；多 mention 排序按文本位置；长昵称前缀优先（`@小明` vs `@小`）；emoji 前缀改变 UTF-16 索引（如 `😀@作者` start=2）；重叠不重复匹配；无 `@` 不报错。
2. `build_comment_publish_body`：form 字段（顺序稳定，URL 编码用 `form_escape`：RFC3986 保留字符编码，空格 `+` 或 `%20` 一致由 serializer 决定）：
   - 必填：`aweme_id`, `text`, `text_extra=encode_text_extra`, `comment_send_celltime=0`, `comment_video_celltime=0`；
   - reply：`reply_id`（非空且非 "0"）时加 `reply_id` 与 `reply_to_reply_id`（`reply_to_reply_id` 非空非 0 用之，否则 `"0"`）；
   - image：`image_uri_list=<uri>`、`image_widths=<w>`、`image_heights=<h>`、`image_formats=<format>`、`paste_edit_method=paste|non_paste`、`one_level_comment_rank=-1`。
   - 测试：纯文本/reply/回复回复/带图粘贴/带图非粘贴 body 解析回 `application/x-www-form-urlencoded` 断言字段值。
3. `comment_publish_js`：移植 Go `comment_publish.go` 的 `reqPrefix + 静音页面媒体 + waitForSigningJS + notSignedJS + pointer mousemove + captcha DOM 轮询 + 15s 超时 + fetch POST comment/publish?...`；为了可测试，拆成：
   - `comment_publish_url_query(cookie_lookup_js: bool)` 生成的 JS 片段固定使用页面 `document.cookie` 读取 `s_v_web_id`/`verifyFp`/`msToken` 动态拼 URL（不把 Cookie 传入 Rust；JS 内读取页面 document.cookie 是页面内行为，符合参考）；后端 URL 在 JS 里构造：`https://www.douyin.com/aweme/v1/web/comment/publish?app_name=aweme&...` 并动态 `set msToken/webid/verifyFp/fp`；
   - 头部 `x-secsdk-csrf-token: DOWNGRADE`；body 为表单字符串（JSON 编码嵌入 JS，不插值原始用户文本）；
   - 返回对象 `{http, code, text, passport, notReady, verify}`；`verify:true` 由 captcha DOM 增长/选择器/15s 超时触发。
   - `comment_resend_js` 为仅 fetch 的简化版本（不含 captcha 轮询/等待签名，用于 passport 验证后续接）。
   - 测试：JS 含 `/aweme/v1/web/comment/publish`、`x-secsdk-csrf-token`、`credentials:"include"`、`captcha_container`/选择器、`text` 不会直接以未转义引号破坏脚本（用含引号/换行/中文/emoji 文本调用并断言 JSON 转义）、resend JS 不含 captcha 轮询/waitForSigningJS。
4. `parse_published_comment`：解析 `status_code==0` 且 `comment` 对象（id/ text）；code 8 → `StatusCode{code:8}`；非 0 带 status_msg → `ApiError::Other`；空/缺 comment 但 code 0 → PublishedComment 空 id/text（由上层用草稿文本兜底，参考 Go PublishedComment）；测试覆盖成功/8/非零/空响应/非 JSON。

- [ ] **Step 2: 实现 `api/upload.rs`（移植 Go `comment_upload.go` + 测试）**

1. `probe_image(data)`：检查魔数并解析尺寸/格式：
   - PNG：`\x89PNG\r\n\x1a\n` + IHDR width/height big-endian at 16..24 → format "png"；
   - GIF：`GIF87a`/`GIF89a`，little-endian width/height at 6..10 → "gif"；
   - JPEG：`FF D8` 后扫描 marker 到 SOF0..SOF3（C0-C3, C5-C7, C9-CB, CD-CF），读 big-endian height/width → "jpeg"；
   - WebP：`RIFF....WEBP`，VP8/VP8L/VP8X 三种头解析宽高 → "webp"；
   - 不支持/损坏 → Err("不支持的图片格式或图片已损坏")。
   - 测试：用最小字节构造 PNG/GIF/JPEG(SOF0)/WebP(VP8X) header 断言尺寸格式；截断/未知返回 Err。
2. `COMMENT_UPLOAD_AUTH_JS`：参考 Go JS：
```js
const u = "https://www.douyin.com/aweme/v1/web/comment/upload/auth/?content_type=0&device_platform=webapp&aid=6383&channel=channel_pc_web";
const r = await fetch(u, { method: "GET", credentials: "include" });
const text = await r.text();
return { http: r.status, text };
```
   （由 Task 4 在当前账号 page 上 `eval_js` 执行，超时 15s；解析 `parse_upload_auth`：`status_code` 8→Err("需要重新登录")；非 0/缺字段→status_msg；`service_id` 可为字符串或数字；`current_time` 与本地时间差 >1 分钟记录 `clock_offset_sec`；`access_key/secret_key/session_token/service_id` 均为非空；**不缓存不打印**。）
   测试：合法 JSON（service_id 字符串/数字、带 current_time）、code 8、缺字段、非 JSON。
3. `upload_comment_image`：端口化 Go `uploadToImageX` + `signedUploadRequest` + `aws4Authorization` + `buildApplyImageUploadReq`/`buildCommitImageUploadReq`/`buildUploadImageReq`/`parseApplyImageUpload`/`parseCommitImageUpload`/`checkUploadImage`/`checkImageXMetadataError`：
   - 常量 `gateway` 默认 `https://imagex.bytedanceapi.com`，region `cn-north-1`，service `imagex`，version `2018-08-01`；
   - HMAC-SHA256 + SHA-256 用 `sha2` 手写；AWS4 canonical query 按 Go `aws4CanonicalQuery` 规则（键排序、RFC3986 编码）；`SignedHeaders` 与 Go 测试期望一致：
     - apply（GET）`x-amz-date;x-amz-security-token`（无 body 时不签 content-sha256）；
     - commit（POST）`x-amz-content-sha256;x-amz-date;x-amz-security-token`；
   - 上传步骤 POST `http(s)://<UploadHosts[0]>/upload/v1/<StoreURI>`，headers：`Authorization=<StoreInfos[0].Auth>`、`Content-CRC32=<crc32 ieee hex 8位小写>`、`X-Storage-U=<rfc3986(user_id)>`、`Content-Type: application/octet-stream`、`Content-Disposition: attachment; filename="<rfc3986(file_name)>"`、以及 `UploadHeader` 透传；**请求不得带 Cookie**（http client 构造为无 cookie store；测试断言 `Cookie` 头为空）；`Origin: https://www.douyin.com`、`Referer: https://www.douyin.com/`、`User-Agent: client::UA`；
   - 解码 commit 返回 `Result.PluginResult[0]` 的 `ImageUri/ImageWidth/ImageHeight/ImageFormat`（缺 PluginResult 时用 apply 的 StoreUri 与实测 meta）；错误 `ResponseMetadata.Error` 映射中文消息。
   - **测试对拍**：在 `upload.rs` 内写单元测试，用 `std::net::TcpListener` 本地假网关（支持 apply/upload/commit 三个路由，可参考 Go `comment_publish_test.go::TestUploadToImageXEndToEnd` 的断言）：验证步骤顺序 apply→upload→commit、apply Authorization 含 `SignedHeaders=x-amz-date;x-amz-security-token,`、`X-Amz-Security-Token: tok`、commit body `{"SessionKey":"SESSION=="}` 与 `X-Amz-Content-Sha256`、upload path/headers/CRC32=`cbf43926`/Content-Disposition 编码/`Cookie` 为空；返回 `CommentImage { uri,width,height,format }` 等于网关返回值；错误场景（apply 返回错误 metadata）报中文错误。
   - `random_nonce`：16 hex 随机（时间+计数器 sha256 前 8 字节即可，非安全用途）。

- [ ] **Step 3: runtime 发布流程（不自动重试）**

1. `PublishComment { draft }`：
   - 前置校验：未登录 → Error“请先登录后发表评论”；视频 ID 空 → Error；文本 trim；文本为空且无图片 → Error“请输入评论内容或添加图片”；图片存在则 `data.len() <= 10*1024*1024` 且 `probe_image` 成功，否则 Error“图片超过 10MB，抖音不支持上传”/格式不支持。
   - 发 `CommentPublishState { busy: true, message: Some("正在发布评论…") }`，后台线程顺序执行：
     1. 若图片：获取当前账号 page，执行 `COMMENT_UPLOAD_AUTH_JS`（在 gate Interactive 下? 凭证获取应占用页面，调用 `gate.lock(Interactive)` 包裹 eval；或直接 eval 由 WritePageHost 单线程串行化即可；计划：获取上传凭证也经 `WriteGate::lock(Interactive)` 保护）→ `parse_upload_auth`；`reqwest::blocking::Client` 无 Cookie 上传 ImageX → `CommentImage`；步骤失败发 `CommentPublishState{busy:false,message:Some(err)}` + Error（草稿保留 UI）；凭证变量 `UploadAuth` 不日志。
     2. 调用 `build_comment_publish_body` → `build_write_js`? 注意发布 JS 自带 csrf/captcha 模板，不能直接用通用 build_write_js；构造 `WriteRequest { endpoint: 完整 URL? }`？简化：直接走 `core::write::send_write_with_js(page, gate, pending_js...)` 或扩展 `send_write_custom`: 计划在 Task 7 给 `core::write` 增加 `send_write_js(page, gate, request, js_builder, tries)`? 更简单：构造 `WriteRequest` 使用通用 JS 不行（缺 csrf/captcha）。计划定义 `core::write::send_comment_publish(page, gate, body) -> Result<WriteReply, WriteFailure>`：
        - 获取 `gate.lock(Interactive)`；`page.prepare_write()`；
        - `js = api::comment::comment_publish_js(&body)`；`resend_js = api::comment::comment_resend_js(&body)`；
        - **只 eval 一次**（无自动重试），`page.eval_js(&js, 35s)`（评论 JS 内部最长 15s captcha 等待 + fetch）；解析 `parse_write_reply`（注意 comment JS 返回 `{http, code, text, passport, notReady, verify}` 与 WriteReply 同字段名）；
        - `reply.verify` → `VerifyCaptcha { pending: PendingWrite{ request: comment_request, resend_js } }`（resend JS 为 comment_resend_js）；`not_ready` → NotSigned；code 8 → NeedLogin；passport → VerifyPassport{pending}；http==200 && code==Some(0) → `parse_published_comment(reply.text.as_bytes())` 校验（非 JSON/错误 → 映射）；其他 → Refused{http,text}（不重试）；网络/eval 错误超时：不能确定是否已发出，**不自动重试**，返回错误提示“评论发送未确认，请刷新评论区确认后再重试”（避免重复发帖）。
      - 任何返回成功 → sync cookies，发 `CommentPublished { video_id, comment }`（`comment.text` 空时用草稿文本），发 `CommentPublishState{busy:false,message:None}`；core 重新加载评论第一页（发 Comments reset）以便新评论出现。
      - `VerifyPassport` → Task 4 验证流程：Passport 自动重发 `comment_resend_js` 一次；成功同上收尾；仍失败/验证未完成 → busy=false message+Error；草稿保留。
      - `VerifyCaptcha` → Task 4 弹出可见验证；按策略 `ManualRetry("验证已通过，请重新点击发送评论")`：设置 `on_page_until`，不发评论、不清草稿，`CommentPublishState{busy:false,message:Some(...)}`；UI 保留输入草稿与附件。
      - `NeedLogin` → message 错误 + 建议重新登录；不清草稿。
   - 防并发：发布期间若再次收到 `PublishComment` → 忽略并提示“正在发布评论…”；UI 发送按钮 busy 时禁用。
2. 测试（mock WebPage）：`send_comment_publish` 成功只调用一次 eval（记录次数）；返回空响应/HTTP 500 只调用一次且 `Refused`/未确认错误；verify=true → `VerifyCaptcha` 且只 eval 一次；passport → `VerifyPassport` pending.resend_js 含 comment/publish 且无 captcha 轮询；notReady/code 8 分类；`parse_published_comment` 成功/错误；`build_comment_publish_body` 图片字段；`UploadAuth` 解析；ImageX 本地假网关测试（见上）。

- [ ] **Step 4: UI 评论 composer（文本/@/表情/图片/粘贴/拖拽/发送）**

在 `ui/src/comments.rs` 面板底部 composer：
- 草稿状态：`draft_text: String`、`reply_target: Option<ReplyTarget { comment_id, reply_to_reply_id, nickname }>`、`draft_mentions: Vec<PublishMention>`、`draft_image: Option<PendingImage { data, file_name, pasted }>`、`publish_busy: bool`、`publish_message: Option<String>`。
- 文本框 `TextEdit::multiline`（有焦点时快捷键被 `wants_keyboard_input` 屏蔽，现有实现）；顶部/占位提示回复目标（点击评论“回复”设置 target，自动在文本框前/光标位置插入 `@nickname ` 并加入 mentions；点击评论者昵称可再插入 @提及）；发送按钮（busy 时禁用）调用 `build_comment_draft()`：`mentions` 只保留文本中实际出现的 `@昵称` 匹配项（由 `encode_text_extra` 处理匹配；发送前可筛选 mentions 中 `@nickname` 包含在 text 的项）；发 `UiCommand::PublishComment { draft }`，本地置 busy。
- 表情：点击 emoji 按钮弹出小网格（已加载 `Emojis`），点击插入 `[Name]` 到文本；评论正文渲染用 Task 6 的 `split_emoji_tokens` 显示图片。
- 图片：
  - “选择图片”按钮 `rfd::FileDialog::new().add_filter("图片", &["png","jpg","jpeg","webp","gif"]).pick_file()` → 读文件 ≤10MB，`probe_image` 校验（失败显示错误不附加），保存 `PendingImage{pasted:false}`；
  - 拖拽：`ctx.input(|i| i.raw.dropped_files.clone())` 取首个本地路径读取同样校验，`pasted:false`；
  - 粘贴：`ctx.input(|i| i.events)` 检测粘贴事件时用 `arboard::Clipboard::new().get_image()` 取 RGBA → 编码 PNG（用 `image` crate `DynamicImage::ImageRgba8(img).write_to(&mut Cursor, ImageFormat::Png)`）→ `PendingImage{file_name:"paste.png", pasted:true}`；若剪贴板无图则按普通文本粘贴（不拦截 Ctrl+V 文本）。监听时机：面板打开且文本框焦点时按 `Ctrl+V`/`ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))))` 触发一次取图（避免重复/与文本粘贴冲突：仅当剪贴板有图像时消费并阻止文本粘贴—egui 事件已分发，接受文本可能被同时插入空？计划：检测到 clipboard image 时附加图片并忽略本次粘贴文本；如实现困难允许 Ctrl+V 仅附加图片且不插入文本，需在报告中说明）。
  - 附件预览小图（已解码显示）+ 文件名/大小 + 移除按钮；>10MB 或格式不支持显示中文错误。
- 处理 `CommentPublishState`：busy 状态与 message 显示；`CommentPublished` 后清空草稿/附件/回复目标（仅在视频匹配时）；失败/ManualRetry 保留草稿；busy 中禁用发送。
- 测试：纯函数 `validate_attachment(bytes) -> Result<ImageMeta,String>` 复用 upload probe？UI 不能依赖 api? UI 可依赖 core/media；可在 core runtime 校验，UI 只做大小预检提示；测试 UI 侧 `draft_mentions_filter` 等纯逻辑；主要靠真实人工验收（Task 10）。

- [ ] **Step 5: 验证与提交**

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo test -p mydouyin-api -p mydouyin-core -p mydouyin-ui
cargo clippy -p mydouyin-api -p mydouyin-core -p mydouyin-ui --all-targets -- -D warnings
cargo check --workspace --all-targets
cargo build --release -p mydouyin-app
git add crates/api crates/core crates/ui Cargo.lock
git commit -m "feat(comment): 增加评论发布与 ImageX 带图上传"
```
Expected: 单测（text_extra/发布只发一次/假网关 ImageX 对拍）全部通过；真实发评论/带图评论列入 Task 10 人工验收。

---

## Task 8: 弹幕展示与发送（R7）

**Files:**
- Create `crates/api/src/danmaku.rs`（解析与查询/发送参数）
- Modify `crates/api/src/lib.rs`（`pub mod danmaku;`）
- Modify `crates/core/src/settings.rs`（新增 `danmaku_enabled: bool` 默认 true；`normalized` 保持；测试更新默认值断言）
- Modify `crates/core/src/runtime.rs`（弹幕分块拉取/缓存、`SendDanmaku`、`SetDanmakuEnabled`、`CoreEvent::Danmaku`）
- Create `crates/ui/src/danmaku.rs`（叠加层布局纯函数与绘制、输入栏）
- Modify `crates/ui/src/app.rs`、`shortcuts`?（控制条弹幕开关/输入按钮）

**Interfaces:**
```rust
// api::danmaku
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Danmaku { pub at_ms: i64, pub text: String }
pub fn parse_danmaku(body: &[u8], from_ms: i64, to_ms: i64) -> Result<Vec<Danmaku>, ApiError>;
pub fn danmaku_query(video_id: &str, duration_ms: i64, from_ms: i64, to_ms: i64) -> String;
pub fn danmaku_send_request(video_id: &str, uid: &str, at_ms: i64, text: &str) -> mydouyin_api::web::WriteRequest;
// core::runtime
// UiCommand 新增
SendDanmaku { text: String, at_ms: i64 },
SetDanmakuEnabled(bool),
// CoreEvent 新增
Danmaku { video_id: String, items: Vec<Danmaku> },
// ui::danmaku
#[derive(Debug, Clone, Copy)]
pub struct DanmakuSprite { pub x: f32, pub lane: usize, pub alpha: f32 } // 按进度与时间计算相对位置(0..1)
pub fn place_danmaku(items: &[Danmaku], position_ms: i64, window_ms: i64, lanes: usize) -> Vec<(usize, DanmakuSprite)>; // 纯布局测试
```
- 弹幕请求參数（参考 Go）：
  - 拉取：GET `/aweme/v1/web/danmaku/get_v2/`，query `app_name=aweme&format=json&group_id=<id>&item_id=<id>&start_time=<from_ms>&end_time=<to_ms>&duration=<duration_ms>`；响应 `danmaku_list[].offset_time`（ms）与 `text`；解析过滤 `from_ms <= at_ms < to_ms`。
  - 发送：POST `/aweme/v1/web/danmaku/post_v2/`，query `item_id=<id>&offset_time=<at_ms>&text=<form_escaped>&user_id=<uid>&enter_from=video_detail&previous_page=video_detail`，body 空；`tries: 3`，`WriteKind::Danmaku`。

- [ ] **Step 1: 实现 `api/danmaku.rs` + 测试**

- `parse_danmaku`：status_code 0；遍历 `danmaku_list`；`offset_time` 整数 ms、`text` 非空 trim；过滤窗口；非法项跳过；test 覆盖窗口边界、乱序、缺字段、status 8。
- `danmaku_query`：字段顺序精确、URL 编码（`client::query_escape`）；测试。
- `danmaku_send_request`：`WriteRequest::form("/aweme/v1/web/danmaku/post_v2/", query, String::new(), WriteKind::Danmaku, 3)`；测试 query 字段/转义（中文+emoji 文本）/空文本校验由上层。

- [ ] **Step 2: core runtime 弹幕拉取/缓存与发送**

1. Settings `danmaku_enabled` 默认 true；`SetDanmakuEnabled(bool)` 更新内存+保存 settings+广播 `Settings`；`UiCommand::SetDanmakuEnabled` 可由 UI 控制条按钮发。
2. 当前视频播放时（`VideoStarted` 后且 settings.danmaku_enabled）：按 32s 窗口拉取弹幕（从当前进度起预取 [floor(pos/32000)*32000, +32000) 及下一窗口）；用与评论相同的读取兜底 helper（直接 HTTP，失败/verify → 安全验证或忽略弹幕错误不打断播放，不刷主 Error 横幅）；缓存 `HashMap<video_id, Vec<Danmaku>>`（按窗口去重追加，限制每视频最近 e.g. 2000 条）；发 `CoreEvent::Danmaku { video_id, items: window_items }`；切换视频/弹幕关闭时清理可见集合并停止拉取。
3. `SendDanmaku { text, at_ms }`：
   - 未登录 → Error“请先登录后发送弹幕”；text.trim 空或长度 >100 字符（按字符计）→ Error；
   - 当前账号 user id = 当前账号 `uid`；`danmaku_send_request(video_id, uid, at_ms.clamp(0,duration), text.trim())`；走 Task 4 写任务/验证续接（WriteContext::Danmaku）；成功 → 本地把该弹幕加入缓存并发 `Danmaku` 更新（立即可见）；失败/验证策略同通用写（passport 自动重发、captcha 后提示）；错误走 Error。
4. 纯逻辑测试：窗口计算/合并去重、`Danmaku` 上下文成功/失败处理、设置开关停/启拉取（抽纯函数）。

- [ ] **Step 3: UI 弹幕叠加层与发送入口**

- `crates/ui/src/danmaku.rs`：
  - `place_danmaku` 纯函数：对当前播放位置 `position_ms`，取 `items` 中 `at_ms` 处于 `(position - window_ms, position]` 的弹幕（每条存活 `window_ms`，如 6000ms），计算进入时间比例 `t = (position - at_ms)/window_ms`（0→1 从右向左移动）；按 `at_ms` 顺序分配到 `lanes` 条轨道（避免同一轨道时间窗重叠：简单按 `index % lanes` 或记录最后占用毫秒，测试可确定）；返回每条 `(item_index, DanmakuSprite{x: 1.0 - t * ... 相对宽度, lane, alpha: fade})`；u32/时间计算全整数后转 f32 减少不稳定性；测试：未到时间不显示、进入显示、位置推进 x 减小、过期不显示、lane 分配不重叠（按选定算法断言）。
  - 绘制：在视频画面区域顶部叠加（使用 `ui.painter().text` 白色带黑色描边/半透明阴影，字号约 `video_h * 0.035` 可调 16–32px；`alpha` 按全局不透明度设置）；只在 `settings.danmaku_enabled` 为真时绘制；当清屏/小窗模式可保持显示（或小窗不显示按现有布局），不拦截鼠标（使用 painter 不占交互）。
  - 控制条/设置：弹幕开关按钮（发 `SetDanmakuEnabled`）；弹幕输入：控制条“弹幕”按钮弹出小输入框（TextEdit 单行，聚焦时快捷键被屏蔽；回车/发送按钮发 `SendDanmaku { text, at_ms: 当前进度 }`，清空输入；成功后弹幕即将出现于缓存）；错误展示已有 Error banner。
- 测试：`place_danmaku` 纯测试；截图验证 UI 不回归（`--shot`）。

- [ ] **Step 4: 验证与提交**

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo test -p mydouyin-api -p mydouyin-core -p mydouyin-ui
cargo clippy -p mydouyin-api -p mydouyin-core -p mydouyin-ui --all-targets -- -D warnings
cargo check --workspace --all-targets
cargo build --release -p mydouyin-app
git add crates/api crates/core crates/ui
git commit -m "feat(danmaku): 增加视频弹幕展示与发送"
```
Expected: 单测通过；真实弹幕显示/发送列入 Task 10 人工验收。

---

## Task 9: M1 高优先遗留清理（R8）

**Files:**
- Modify `crates/core/src/runtime.rs`（非预热 `Player::start` 移出 core 线程：后台打开 + 代数丢弃旧结果；warm 路径音频错误非致命；进度仅在播放中持久化/暂停隔绝不写库；过滤/自动连播小修）
- Modify `crates/media/src/codec.rs`（新建，HEVC 硬件解码能力探测）或 `crates/media/src/lib.rs`
- Modify `crates/api/src/feed.rs` / `crates/core/src/runtime.rs`（选择清晰度时传入 `hevc_ok = media::hevc_hardware_available()`）
- Modify `crates/ui/src/app.rs`（音量滑块仅在 `drag_stopped()` 提交 `SetVolume`；`controls_visible` 在面板/错误打开时不被空闲定时器隐藏）
- Modify `crates/media/src/audio.rs`（错误消息避免重复 `audio: ` 前缀的小修）

**Interfaces:**
- `crates/media/src/codec.rs`：
```rust
/// 系统是否有硬件 HEVC 解码器（MFTEnumEx 枚举 MFT_CATEGORY_VIDEO_DECODER + MFVideoFormat_HEVC，MFT_ENUM_FLAG_HARDWARE|SORTANDFILTER）。
pub fn hevc_hardware_available() -> bool;
```
  （用 `windows 0.101` `MFTEnumEx`/`MFT_REGISTER_TYPE_INFO`；失败/空返回 false；可加缓存 OnceLock；windows features 按编译补 `Win32_Media_MediaFoundation` 已有；单测不能依赖机器能力，仅断言调用不 panic / 返回 bool，或仅编译+日志记录。）
- Runtime 异步打开设计：
```rust
// 增加 pending_open: Option<(u64 /*gen*/, Instant)>；begin_play 不再在 core 线程调用 Player::start：
// - 生成 gen = nav_gen / open_gen，发送到后台线程：在线程内 MediaProxy local_url + Player::start(proxy=&proxy_clone? 需要 Arc<MediaProxy>；runtime 用 Arc<MediaProxy>）
// - 完成消息 InternalEvent::PlayerOpened { gen, result: Result<Player, (String, FeedItem)> } 回 core 线程；
// - 若 gen 不是最新或已 Shutdown：drop(result)；
// - 成功：按原逻辑发 VideoStarted/Frame 等；失败：原重试逻辑（detail refresh 一次）；
// - 打开期间 UI 收到 loading 状态/保持上一画面？切换时旧 Player 已 drop/停；冷切换时 UI 显示加载态（可发 PlaybackState 或沿用 Error/banner）+ 命令队列：打开中收到的 Next/Prev 更新目标并通过 gen 使旧结果失效。
```
  用纯函数/状态测试：gen 过期结果丢弃、打开中收到 Next 取消旧目标、失败触发 detail 重试一次。
- Runtime 小修：warm 路径 `PlayerEvent::Error("audio:...")` 视为非致命（丢弃 warm 但记录；或将其用 `is_fatal_player_error` 判断）；`Progress` 在 paused/ended 时不写库（保存上一秒? 仅当 `last_position_ms` 改变且 playing 时才 upsert/发 History）；`Prev` 在队首不触发 feed fetch；过滤开关变更后调用 `after_queue_change`/`check_exhausted`。
- UI 小修：音量滑块 `response.drag_stopped()` 才发 `SetVolume`（拖动中仅本地显示）；`controls_visible` 逻辑把 `show_settings||show_history||error_banner.is_some()` 纳入常显；`app.rs` 未知参数/缺值报错退出 2（可选）。
- 测试：async open 状态机纯测试；volume 提交逻辑（纯函数/简化）；codec 编译；全量 workspace 测试 + 1 分钟 soak 冒烟验证无回归（记录到 M2 报告）。

- [ ] **实现上述修改，运行检查，提交**

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace --all-targets
cargo build --release -p mydouyin-app
./target/release/examples/m1_soak.exe --config-dir "$TEMP/mydouyin-m2-soak-smoke" --minutes 1 --log "$TEMP/m2_soak_smoke.log"
git add crates Cargo.lock
git commit -m "fix: 清理 M1 高优先遗留并异步化冷启动播放器"
```
Expected: 全量测试/检查通过；1 分钟 soak `result=PASS`、冷切换无 core 线程长时间阻塞（日志/报告记录）。

---

## Task 10: M2 收口、验收报告与 CI（R9）

**Files:**
- Create `docs/spikes/m2-report.md`
- Modify `README.md`（当前状态更新为 M2 已完成/证据位置）
- Modify `PERFORMANCE.md`（补充 async 打开后切换/冒烟数据、M1 遗留修复状态）
- Modify `.github/workflows/ci.yml`（若新增依赖/示例需要：保持 fmt/clippy/test/check --all-targets 覆盖；确认 webview2/examples 在 windows-latest 可编译）
- 可选：`crates/app/examples/m2_probe.rs`（真实账号写操作冒烟工具：点赞→取消赞、收藏→取消、关注→取消、发评论、带图评论、发弹幕，打印每步结果且不打印 Cookie；供人工验收使用）

**Interfaces:**
- Consumes: 全部 M2 功能。
- Produces: `docs/spikes/m2-report.md` 含逐项证据/待人工确认清单。

- [ ] **Step 1: 实现可选 m2_probe（真实账号写操作冒烟）**

若实现，命令：`m2_probe --config-dir <dir> --video-id <id> [--comment "文本"] [--image <path>] [--danmaku "文本"] [--follow-uid <uid>]`：
- 复用 core 服务/账号 store（读取当前账号 cookies、创建 WritePageHost、执行写操作），按顺序执行并可逆操作（点赞→取消、收藏→取消、关注→取关），打印 `op=like on=true result=ok` 等；失败打印错误摘要，不含 Cookie/URL query；带图评论仅当 `--image` 提供；**评论/弹幕发布不自动清理**（评论可人工删除或注明测试评论）。若不实现 probe，则在报告给出等价 UI 手工验收步骤。

- [ ] **Step 2: 全量检查与真实/人工验收**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check --workspace --all-targets
cargo build --release -p mydouyin-app
```
Expected: 全部 exit 0；测试数目记录到 m2-report。运行 UI `--shot` 冒烟与 1 分钟 soak 冒烟记录。

在 `docs/spikes/m2-report.md` 写明：
1. 各任务 commit 与测试证据摘要（解析/闸门/mock 写/ImageX 假网关/text_extra/账号 DPAPI/验证策略/弹幕/遗留清理）。
2. M2 出口验收对照（PRD §8 M2）：
   - Cookie 导入（三种格式）与多账号添加/切换/退出：自动化解析/存储测试通过；真实改动列为人工确认（命令与步骤）。
   - 所有写操作经签名页成功：mock/协议测试 + 真实账号人工确认（点赞/收藏/关注/评论/带图评论/弹幕；检查 App 无直接 Cookie 写请求——可用抓包/日志确认 Rust 侧无写请求 Cookie 头）。
   - 重启保持登录：真实账号重启 `mydouyin-rs.exe` 后账号仍显示且推荐流携带登录态（人工确认）；启动失效提示/网络不可达保守保留（代码+单测）。
   - 验证流程可走通：身份验证（短信/扫码）与验证码兜底的真实触发需人工配合，列出操作步骤；若未能触发/验证，如实标 `待人工确认`，不写通过。
3. 已知遗留/限制：M2 未做分享好友（FR-INT-11 P1）、不感兴趣（FR-INT-12 P1 可按需加）、评论内链接/主页直达（FR-INT-07 部分 M3 作者主页）、表情保调/弹幕高级样式（透明度/字号完整调节）、评论图片查看原图、HMAC/加密实现细节、验证续接仅自动一次、多账号切换时播放器重置等；M1 遗留中 async Player::start 已解决、强制 1080P 30min 长跑仍待补测。
4. 所有待人工确认项用检查清单 + 精确命令，未执行不标通过。

- [ ] **Step 3: 更新 README/PERFORMANCE 与提交**

`README.md` 当前状态更新为 M2 已实现（账号/多账号/Cookie 导入、写签名页与闸门、点赞收藏关注、评论与带图评论、弹幕、验证兜底），证据见 `docs/spikes/m2-report.md`。
`PERFORMANCE.md` 记录 Task 9 异步打开后的冷切换/soak 变化与 M1 遗留处理；未测项保持待确认。

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check --workspace --all-targets
git add docs/spikes/m2-report.md README.md PERFORMANCE.md crates/app
git commit -m "docs: 汇总 M2 账号与互动验收报告"
```

---

## Self-Review

**Spec coverage（对照 PRD §8 M2 与相关 FR）**
- Cookie 导入与多账号切换（DPAPI 加密）：Task 3（cookies 解析三种格式/域修正/sessionid 校验/服务端 profile/self 校验、AccountStore DPAPI、去重/切换/删除/退出、启动校验、UI 账号管理）。
- 写操作签名页与闸门：Task 1（协议/JS/回复分类/重试/闸门交互优先）+ Task 2（WebView2 隐藏签名页完整就绪/6s 回退/10s 闲置销毁/异步桥/pageGet/验证窗口/共享环境/Cookie 写回）+ Task 4（验证兜底/重发/页面读取窗口/Cookie 同步）。
- 点赞/收藏/关注：Task 5（写请求构造、乐观更新与回滚、follow_status 校验、按钮与 Z/C 快捷键）。
- 评论列表与发布（表情/@/带图）：Task 6（列表/楼中楼/表情/表情渲染/评论赞/图片缓存与评论面板）+ Task 7（text_extra UTF-16 @、表情插入、图片选择/拖拽/粘贴 ≤10MB、页面凭证 + ImageX 直传无 Cookie、不自动重试、验证策略）。
- 弹幕：Task 8（get_v2 解析/分块拉取/叠加层渲染/开关/post_v2 发送）。
- 身份验证与验证码兜底：Task 4（Passport 判定/可见页面/自动重发一次/验证码可见页面/on-page 读取窗口/确认重试策略与评论手动重发）。
- Cookie 同步续期：Task 2/3/4（页面 Cookie 读写、sync_web_cookies 保护不降级有效登录、写/读/验证后同步、密码镜像更新）。
- M2 出口：Task 10 报告逐项对照；真实写操作/验证/重启列为人工确认、不伪造。
- 非目标（PRD M3/M4 或 P1 未列本计划必需）：搜索/个人中心/直播播放/私信、分享好友 FR-INT-11、不感兴趣 FR-INT-12、头像/视频图文帖（M3）等；在 Task 10 遗留中注明。

**Placeholder scan：** 所有任务含文件路径、接口签名、关键代码/移植源（Go 参考文件与测试）、测试用例与验证命令；无 “TBD/TODO/后续补充”。Task 2/6/7 的 WebView2/UI 细节为明确行为契约 + 关键代码结构；真实账号/验证码触发明确列为人工确认。

**Type consistency：**
- `api::web::{WebPage, WebPageError, WriteRequest, WriteReply, WriteKind, WritePriority, PassportInfo}` 被 Task 1/2/4/5/7/8 统一使用；`WebPageError::Verify` 在 Task 2 实现、Task 4 `classify_page_fetch` 使用。
- `core::write::{WriteGate, send_write, classify_reply, validate_follow_reply, WriteFailure, PendingWrite}` 被 Task 1 定义，Task 4/5/7/8 使用；Task 7 增加 `send_comment_publish`（同模块）不改变既有签名。
- `core::accounts::{Account, Accounts, AccountStore}`、`core::cookies::Cookie` 被 Task 3 定义，Task 4/10 使用；`AccountView` 字段 session/uid/sec_uid/name/avatar 与 UI 事件一致。
- `core::verify::{VerifyKind, VerificationRequest, VerifyOutcome, should_auto_resend, run_verification, sync_web_cookies, read_via_page, classify_page_fetch}` 在 Task 4 定义，Task 5/6/7/8 使用。
- `CoreEvent`/`UiCommand` 新增变体名与字段在 Task 3–8 中保持一致（Accounts/LoginState/VerifyRequired/VerifyState/Interaction/Comments/Replies/Emojis/CommentLikeUpdated/Image/CommentPublished/CommentPublishState/Danmaku；OpenLogin/SubmitCookieImport/SwitchAccount/RemoveAccount/Logout/ToggleLike/ToggleCollect/ToggleFollow/OpenComments/CloseComments/LoadMoreComments/LoadReplies/LoadMoreReplies/ToggleCommentLike/PublishComment/SendDanmaku/SetDanmakuEnabled/FetchImage）。
- `CommentDraft`/`ImageAttachment` 在 Task 4 引用、Task 7 完整定义；`api::comment::{Comment, CommentPage, Emoji, PublishMention, CommentImage, PublishedComment}` 在 Task 6/7 共用，字段一致。

**已知实现风险提示：**
- `webview2-com 0.39.1`/`windows 0.62` 的 `ICoreWebView2CookieManager`/`ICoreWebView2Cookie` 方法名（`CreateCookie`/`AddOrUpdateCookie`/`DeleteCookie`/`SetHttpOnly`）与共享 `ICoreWebView2Environment` 跨 controller 行为需按编译器与实际探针调整；共享环境缓存若 COM 接口非 Send 改为 STA 线程内共享或 raw 指针封装。
- 真实写操作/验证码/身份验证/带图上传依赖真实登录账号与抖音风控；自动化只能用 mock/本地假网关覆盖协议与策略，真实链路必须在 Task 10 人工执行并如实记录（不允许把 mock 通过写成真实通过）。
- 评论/弹幕页面读取与 `page_get` 的 JS 计时/验证码 DOM 检测以参考实现为准；若某次探测返回 `verify` 误报/漏报，优先按参考实现的选择器/等待逻辑调整并记录。
- `image`/`rfd`/`arboard` 新依赖需在 Windows MSVC 下编译通过；剪贴板截图与拖拽在真实桌面验证，无法自动测试时列为人工项。
- 旧 M0 `login_probe` 与新账号 schema 的兼容/迁移必须测试覆盖，避免升级后旧登录丢失。
