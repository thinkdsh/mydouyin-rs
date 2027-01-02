# M2 账号与互动验收报告

- 日期：2027-01-02（本地时间）
- 代码基线：`376ef8e`（Task 1–9 全部提交后；本报告与 README/PERFORMANCE 更新为 Task 10 提交）；随后经单轮 M2 终审修复（验证兜底真实流程、写宿主 Cookie/域名、webview 清理顺序、异步标记保护等），最终基线见 §3.4
- 工作目录：`Z:/Project/Rust/mydouyin-rs`（Windows Git Bash，`export PATH="$HOME/.cargo/bin:$PATH"`）
- 范围：M2 计划（`docs/superpowers/plans/2027-01-01-m2-accounts-interactions.md`）Task 1–10 收口；PRD §8 M2 出口对照；全量检查与真实冒烟记录；待人工确认清单。
- 安全与执行边界：**本报告未自动执行任何真实账号写操作**（点赞/收藏/关注/评论/带图上传/弹幕均未在真实账号上调用），也未自动触发真实验证/验证码流程。按 controller 裁定，可选 `m2_probe` 未实现；等价人工验收步骤见 §7。所有 mock/本地假网关通过均未写成真实链路通过；所有真实账号/人工项统一标记 `待人工确认`。

## 1. 结论摘要

| 项 | 结果 |
| --- | --- |
| 自动化验证（fmt/clippy/test/check/release build） | **通过**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（终审修复轮后 **339 passed / 0 failed**：api 71、core 167、media 33、ui 54、web 14、app 0、doc 0；Task 10 当时为 324 passed，见 §3.4）、`cargo check --workspace --all-targets`、`cargo build --release -p mydouyin-app` 均 exit 0 |
| UI `--shot` 截图冒烟（全新配置目录） | **通过**：Task 10 为 `1280x800, mean_luma=84.4, non_black_frac=0.844, frames_shown=10`；终审修复轮复跑实测见 §3.4；匿名推荐流正常，右上角显示“未登录”，底部控制条含 赞/收藏/关注/评论/弹幕 等按钮 |
| 1 分钟 `m1_soak` 冒烟（全新配置目录，release） | **通过**：见 §3.3（`result=PASS`、`errors=0`） |
| M2 功能实现（自动化可覆盖部分） | **已完成**（Task 1–9 全部完成并通过评审修复轮；M2 终审修复轮补齐验证流程真实实现、写宿主 Cookie/域名等，见 §3.4） |
| M2 出口真实链路验收（真实账号写操作、验证流程触发、重启保持登录、Cookie 同步等） | **待人工确认**（见 §5、§7；未执行、不写成通过） |
| 远程 CI（GitHub Actions） | **待 push 后执行**（本地已执行与 CI 相同的 4 条命令；`.github/workflows/ci.yml` 未改动，见 §4） |

## 2. 各任务证据摘要（commit 与测试/设计要点）

T1–T9 提交范围：`dce76b8..376ef8e`（18 个实现/修复提交，均本地提交未 push）。

| Task | Commits | 自动化测试 / 实测证据 | 关键设计要点 |
| --- | --- | --- | --- |
| T1 写协议与闸门 | `65c33e2` | api 新增 5 个 web 测试、core 新增 11 个 write 测试（闸门优先级测试连续 15 次稳定）；clippy/check 通过 | `api::web::{WebPage, WriteRequest, WriteReply, WriteKind, WritePriority, PassportInfo}`；`build_write_js`/`build_resend_js` 仅注入 endpoint/body，JS 测试断言不含 `document.cookie`/`sessionid`/`msToken`；回复分类顺序 `not_ready→NotSigned`、`200+code 0→Success`、`code 8→NeedLogin`、passport verify、verify→VerifyCaptcha；`WriteGate` RAII 串行 + 交互优先；`validate_follow_reply` 校验 `follow_status ∈ {0,1,2}` 且与期望一致；`send_write` 最多 3 次、间隔 1s、致命不重试 |
| T2 隐藏签名页宿主 | `0f8519a`, `487b3ac` | web 测试 10 个；真实 WebView2 探针 `write_page_probe`（`docs/spikes/m2-webprobe.md`）：已登录 M0 profile 只读探测 `prepare_write=ok`、`page_get bytes=111337 ok`、`idle_rebuild=ok rebuild_ms=6130`；重复运行 `prepare_write=ok` / `page_get bytes=107852 ok`（早期更慢版本 16s 总时限曾记录 114902）/ `cookie_roundtrip=ok` / `cookie_replace=ok`（与已提交 `docs/spikes/m2-webprobe.md` 一致）；手工共享环境+验证窗检查 ~2104ms 后隐藏宿主标记仍可读 | 独立 STA 线程命令循环；线程局部 WebView2 环境缓存（同一 STA 线程内隐藏签名页与可见验证窗共享 env，按 HWND 跟踪窗口关闭）；`eval_js` 异步桥；`prepare_write` 轻量签名页→完整 `/user/self` 回退（6s 上限、10s 总预算、500ms 稳定）；10s 闲置自动销毁重建；`page_get` 映射 verify/header/empty→`Verify`、非 200→`Js`；`write_cookies` 先预创建再删同名旧 Cookie（避免半途失败丢失）；探针只打印结果/字节数/名称:长度，不打印 Cookie 值或签名 query |
| T3 账号与 Cookie | `fe747f7`, `fa6a028` | 修复轮后 139 passed / 0 failed（api 36、core 72、ui 21、web 10）；DPAPI 明文哨兵测试；M0 旧格式迁移测试；`legacy_account_cookies_survive_adding_and_switching_to_new_account` 等回归测试；UI `--shot` 通过 | `core::cookies::parse_import` 支持 JSON 数组 / Cookie-Editor 包装 / 原始及多行 Cookie 头 / Copy as cURL（bash 与 Windows cmd 转义）；域名归一 `.douyin.com`、tiktok 纠正、其它域丢弃、同名去重、控制字符拒绝；`AccountStore` 全量 DPAPI（`accounts.json`、`account-cookies/<session>.json`、`cookies.json` 镜像、`webview/<session>`）；M0 旧 `[{uid,...}]` 数组与旧 cookies 镜像内存迁移且不丢旧登录；session 名白名单防路径穿越；启动校验 Valid/Invalid/网络不可达；`DouyinClient::check_login` 调 `profile/self` 校验；runtime 账号事件与后台登录/导入/切换/删除/退出，账号代次防过期结果 |
| T4 验证兜底与页面读取窗口 | `5ac6a5c`, `c1bdb38`, `c20f23c` | 修复轮后 183 passed（core 114、api 36、ui 22、web 11）；`verify_probe` 空目录/`--hint captcha` 冒烟 exit 0；策略矩阵/重发一次/取消/读取任务编排/页面注册表/draining/Cookie 快照等 ~40 个离线测试 | `core::verify`：Passport 所有写类型自动重发一次；Captcha 仅非评论自动重发，评论转 `ManualRetry("验证已通过，请重新点击发送评论")`；可见验证窗 180s；最终（终审修复轮）改用 `WebPage::run_verify_flow`：Passport 运行 `PassportVerifyJS`（webpack 模块扫描 + stalled 重载重试 ≤2），Captcha 轮询 `CaptchaStateJS` 并探测被扣留读取（`verify_probe_passed`），仅 `passed=true` 才续接，关闭/失败/超时不重发；20s `page_get` 读取；验证码后 180s 页内读取窗口；Cookie 续期通过 core 线程 `CookieSnapshot` 应用（代次校验、不复活已删账号、缺 `sessionid` 不覆盖有效登录、仅当前账号更新镜像）；`WriteFailure::Unconfirmed`（eval 超时结果未知不重试）；`PageRegistry` draining/opening/reserving 生命周期，后台页面关闭与 Cookie 同步不阻塞 core |
| T5 点赞/收藏/关注 | `1c75338`, `b83e1d0` | 修复轮后 190 passed（api 43、core 123、ui 24）；互动字段解析（`user_digged`/`collect_stat` + 旧键回退）、请求构造转义、字段级乐观应用/回滚与并发兄弟操作测试 | `write_ops.rs` 仅构造 protocol（无 Cookie/token）；所有写经 `submit_write` 后台线程 + `WriteGate`/签名页；乐观更新 + 字段级回滚（仅回滚本操作拥有的字段且当前仍为乐观期望时）；`follow_status` 校验失败回滚；未登录点击仅中文提示不改状态；Z/C 快捷键与底栏按钮；关注按钮依赖 `author_uid`（缺失禁用） |
| T6 评论读取与面板 | `2ed552b`, `a3442fe` | 修复轮后 api 47、core 136、ui 36（0 failed）；截图冒烟 exit 0；图片缓存/纹理淘汰/无每帧重请求循环/无视频不永久 loading 等测试 | `api::comment` 解析评论/楼中楼/图片/`user_digged`/emoji；`core::comments` 分页复位/追加去重/游标不前进保护/评论赞字段级乐观与回滚；读取复用 Task 4 `start_read_task`（直接 HTTP→需要时签名页/可见验证/页内窗口）；未登录显示“请先登录后查看评论”；`core::images` 有界缓存 256 条/32MB、独立无 Cookie 下载（10s 超时、5MB 流式上限、并发上限 4、同 URL 去重）；UI 评论抽屉、图片解码与 256 纹理淘汰、`[表情名]` 内联渲染、占位/错误态 |
| T7 发评论与带图上传 | `9b6347f`, `6e4e4bf` | api 62、core 148、ui 43（0 failed）；本地 127.0.0.1 假 ImageX 网关 apply→upload→commit 全链路；text_extra Go 参考样例；发布单次 eval/不重试/Unconfirmed/验证策略；clippy 0 警告 | `encode_text_extra`（UTF-16 索引、按昵称长度降序、重叠/孤儿处理）与发布 body/query 编码对齐 Go；`send_comment_publish` 单次 eval（35s）绝不自动重试，歧义失败→`Unconfirmed`，非 200 不透出原始响应体；带图：签名页取临时凭证（持闸门）→独立无 Cookie reqwest 直传 ImageX（不跨 HTTP 持闸门），AWS4 手写签名，`UploadAuth` Debug 脱敏，错误 `without_url()`；UI composer 支持表情、昵称/回复自动 @、`选择图片`（rfd）、拖拽、粘贴截图（egui `PasteImage` + arboard 混合剪贴板）、≤10MB 校验、草稿保留/按视频清空 |
| T8 弹幕 | `746d78d`, `7d12c83` | api 67、core 154、ui 51（0 failed）；截图冒烟通过；轨道稳定/窗口资格/回填等测试 | `get_v2` 解析与 32s 窗口分块拉取 + 下一窗口预取，复用读取任务（验证兜底）；叠加层纯 `painter` 绘制（稳定预计算轨道、淡出、不拦截交互）；`post_v2` 发送经统一写闸门与验证自动续接；设置 `danmaku_enabled` 默认 true，开关清理/恢复；未登录不发；失败/解析静默不打断播放 |
| T9 M1 高优先遗留 + Task8 验证回填修正 | `3d02e15`, `376ef8e` | workspace **324 passed**（api 67、core 160、media 33、ui 53、web 11；Task 9 fix round 1 补充 1 个 core 测试后合计，见 `task-10-report.md`）；1 分钟 soak PASS；`prefetch=false` 27s 冷切换冒烟 PASS；截图冒烟通过 | `Player::start` 移入后台 `mydouyin-open` 线程 + `OpenGeneration` 代次取消/过期丢弃（旧播放器 off-core stop/drop），打开期间切清晰度按新档重启；HEVC 硬件解码探测 `MFTEnumEx(... MFVideoFormat_HEVC 作为 pInputType ...)` + `OnceLock` 缓存（失败安全 false）；预热音频错误非致命；进度持久化仅在播放且位置变化；Prev 队首不拉流；过滤/自动连播重建队列重评；音量滑块仅释放/直接点击提交；面板/模态保持控制条可见；Task 8 弹幕验证回填仅在验证后读取成功时触发（消除验证弹窗循环） |

### 2.1 关键协议/策略证据定位

- 写签名页协议与 JS：`crates/api/src/web.rs`（`WAIT_FOR_SIGNING_JS`、`NOT_SIGNED_JS`、`build_write_js`、`build_resend_js`、`parse_write_reply`、`passport_decision`、`build_write_endpoint`、`VerifyFlowMode`、`passport_verify_js`、`CAPTCHA_STATE_JS`、`build_verify_probe_js`、`verify_probe_passed`）；`crates/api/src/comment.rs`（`comment_publish_js`/`comment_resend_js`）；`crates/api/src/upload.rs`（`COMMENT_UPLOAD_AUTH_JS`）。
- 写操作闸门与发送：`crates/core/src/write.rs`（`WriteGate`、`send_write`、`send_comment_publish`、`classify_reply`、`validate_follow_reply`、`WriteFailure`）；协议构造 `crates/api/src/write_ops.rs`、`crates/api/src/danmaku.rs`。
- 账号存储与 DPAPI：`crates/core/src/accounts.rs`、`crates/core/src/cookies.rs`；验证与 Cookie 同步：`crates/core/src/verify.rs`。
- 页面宿主：`crates/web/src/write_page.rs`（`run_verify_flow` 可见验证流程、写宿主 Cookie 迁移、异步 eval 标记保护）、`crates/web/src/controller.rs`（CookieManager 域信息读写）；探针记录：`docs/spikes/m2-webprobe.md`。
- 本地假 ImageX 网关与无 Cookie 断言：`crates/api/src/upload.rs` 测试（`apply must not send Cookie` / `upload must not send Cookie`）。

## 3. Task 10 实际执行的全量检查与冒烟

执行环境：Windows x64 MSVC，`cargo 1.101.0 / rustc 1.101.0`，真实网络直连抖音；命令均在 `Z:/Project/Rust/mydouyin-rs` 下执行。

### 3.1 格式/静态检查/测试/构建

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd Z:/Project/Rust/mydouyin-rs
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check --workspace --all-targets
cargo build --release -p mydouyin-app
```

实测结果（exit code 全部 0）：

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | exit 0（无格式差异） |
| `cargo clippy --workspace --all-targets -- -D warnings` | exit 0（0 warnings） |
| `cargo test --workspace` | Task 10 当时 exit 0，**324 passed / 0 failed / 0 ignored**：`mydouyin-api` 67、`mydouyin-app` 0、`mydouyin-core` 160、`mydouyin-media` 33、`mydouyin-ui` 53、`mydouyin-web` 11；workspace doc tests 0。终审修复轮复跑为 **339 passed**（api 71、core 167、media 33、ui 54、web 14），见 §3.4 |
| `cargo check --workspace --all-targets` | exit 0（含 `write_page_probe`、`login_probe`、`verify_probe`、`m1_soak`、`bench_decode` 等 example） |
| `cargo build --release -p mydouyin-app` | exit 0 |

### 3.2 UI `--shot` 截图冒烟（全新配置目录，release）

```bash
rm -rf "$TEMP/mydouyin-m2-task10-shot" && mkdir -p "$TEMP/mydouyin-m2-task10-shot"
./target/release/mydouyin-rs.exe --config-dir "$TEMP/mydouyin-m2-task10-shot" \
  --shot "$TEMP/m2_ui_shot_t10.png"
```

实测输出（exit 0）：

```
screenshot saved: C:/Users/wfg/AppData/Local/Temp/m2_ui_shot_t10.png (1280x800, mean_luma=84.4, non_black_frac=0.844, frames_shown=10)
```

人工查看截图：匿名推荐流正常渲染；右上角账号按钮显示“未登录”；底部控制条含 赞 + 赞数、收藏、关注、智能清晰度、倍速、音量、循环、缩放、清屏、小窗、全屏、设置、历史、评论、弹幕:开、发弹幕（1280 宽下换行至第二行，无裁切）；无视觉回归。

### 3.3 1 分钟 `m1_soak` 冒烟（全新配置目录，release）

```bash
cargo build --release -p mydouyin-app --example m1_soak
rm -rf "$TEMP/mydouyin-m2-soak-smoke" && mkdir -p "$TEMP/mydouyin-m2-soak-smoke"
./target/release/examples/m1_soak.exe --config-dir "$TEMP/mydouyin-m2-soak-smoke" \
  --minutes 1 --log "$TEMP/m2_soak_smoke.log"
```

实测输出（exit 0，2027-01-02，全新配置目录 `%TEMP%/mydouyin-m2-soak-smoke`）：

```
soak start: minutes=1 switch_secs=12 config_dir=C:/Users/wfg/AppData/Local/Temp/mydouyin-m2-soak-smoke
soak: video_started n=1 t=4.2s size=1024x576 duration_ms=931146 has_audio=true hardware=true quality=540P resumed_from_ms=0
soak: t=10.0s frames=175 switches=1 cpu_total_pct=1.28 working_set_mb=227.3 errors=0
soak: video_started n=2 t=12.0s size=1280x720 duration_ms=993131 has_audio=true hardware=true quality=720P resumed_from_ms=0
soak: t=20.0s frames=436 switches=2 cpu_total_pct=1.21 working_set_mb=219.9 errors=0
soak: video_started n=3 t=24.0s size=1024x576 duration_ms=20167 has_audio=true hardware=true quality=540P resumed_from_ms=0
soak: t=30.0s frames=717 switches=3 cpu_total_pct=0.94 working_set_mb=219.9 errors=0
soak: video_started n=4 t=36.0s size=1048x720 duration_ms=651647 has_audio=true hardware=true quality=720P resumed_from_ms=0
soak: t=40.0s frames=1018 switches=4 cpu_total_pct=0.86 working_set_mb=227.9 errors=0
soak: video_started n=5 t=48.0s size=1024x576 duration_ms=980581 has_audio=true hardware=true quality=540P resumed_from_ms=0
soak: t=50.0s frames=1318 switches=5 cpu_total_pct=1.16 working_set_mb=226.4 errors=0
soak drift: samples=6 first_segment_mb=222.4 last_segment_mb=189.5 delta_mb=-32.9 limit_mb=50.0
soak stats: progress_events=221 last_position_ms=11994 last_duration_ms=980581 logical_cpus=16 disconnected=false elapsed_ok=true errors_ok=true drift_ok=true
soak summary: elapsed_s=60.0 frames=1618 switches=5 errors=0 cpu_total_pct_avg=1.18 working_set_mb_peak=233.2 working_set_mb_end=114.2 result=PASS
```

stderr 切换耗时（暖路径）：

```
switch_ms=5 warm=true warm_age_ms=6271
switch_ms=6 warm=true warm_age_ms=11188
switch_ms=5 warm=true warm_age_ms=10669
switch_ms=7 warm=true warm_age_ms=10349
```

要点：`errors=0`、`result=PASS`、漂移 `delta=-32.9MB`（阈值 +50MB）；首条冷起播 `t=4.2s`，5 条 `video_started` 均 `hardware=true has_audio=true`（540P/720P 智能档）；4 次记录到的切换均为暖路径 `switch_ms=5~7ms`。与 Task 9 冒烟（`elapsed=60.0 frames=1695 switches=5 errors=0 cpu_avg=1.47 peak=233.7 end=116.9 PASS`）一致，无回归。

补充引用 Task 9 冷切换冒烟（`prefetch=false`，全新配置目录，27s，`--switch-secs 8`）：`elapsed_s=27.0 frames=603 switches=4 errors=0 result=PASS`，冷切换 `switch_ms=1024~1301 warm=false first_frame_ms=529~621`（样本 n=4，非正式长跑复测；详见 `PERFORMANCE.md` §2）。

### 3.4 终审修复轮复跑（2027-01-02，本地）

修复内容见 `task-10-report.md` 的 “Final review fix wave”；本轮复跑命令与 Task 10 相同，并在全新配置目录重新执行 UI `--shot`、release 构建与 1 分钟 soak：

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd Z:/Project/Rust/mydouyin-rs
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check --workspace --all-targets
cargo build --release -p mydouyin-app
rm -rf "$TEMP/mydouyin-m2-final-shot" && mkdir -p "$TEMP/mydouyin-m2-final-shot"
./target/release/mydouyin-rs.exe --config-dir "$TEMP/mydouyin-m2-final-shot" --shot "$TEMP/m2_ui_shot_final.png"
```

实测（全部 exit 0）：

- `cargo test --workspace`：**339 passed / 0 failed / 0 ignored**：`mydouyin-api` 71、`mydouyin-app` 0、`mydouyin-core` 167、`mydouyin-media` 33、`mydouyin-ui` 54、`mydouyin-web` 14；doc tests 0。
- `cargo fmt` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo check --workspace --all-targets`：均 exit 0（clippy 0 warnings）。
- UI `--shot`（全新配置目录，release）：exit 0，输出 `screenshot saved: C:/Users/wfg/AppData/Local/Temp/m2_ui_shot_final.png (1280x800, mean_luma=65.6, non_black_frac=0.846, frames_shown=10)`；人工查看截图：匿名推荐流正常渲染（540P 播放中，画面/标题/控制条完整），右上角“未登录”，底部控制条含 赞(412707)/收藏/关注/智能/1.0x/静音/循环:关/缩放:适应/清屏/小窗/全屏/设置/历史/评论/弹幕:开/发弹幕，无视觉回归。
- 1 分钟 `m1_soak`（全新配置目录，release，`cargo build --release -p mydouyin-app --example m1_soak` 后运行）：`soak summary: elapsed_s=60.0 frames=1584 switches=6 errors=0 cpu_total_pct_avg=1.43 working_set_mb_peak=261.5 working_set_mb_end=138.7 result=PASS`，漂移 `delta_mb=-5.2`（limit +50MB），观察到的切换均 `hardware=true has_audio=true`（540P/720P 智能档）；日志 `%TEMP%/m2_soak_final.log`。

> 终审修复仍未执行任何真实账号写操作/真实验证流程；验证流程现已在可见页面内真实执行 `PassportVerifyJS`/Captcha 探测（不再是“关闭窗口即通过”），但真实触发的走通结果仍待人工按 §7.8 验收。

## 4. CI 覆盖核对

- `.github/workflows/ci.yml` 保持四个步骤：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`cargo check --workspace --all-targets`（`windows-latest`，稳定工具链含 rustfmt/clippy，`Swatinem/rust-cache`）。
- 本任务未发现需要修改 CI 的依赖/示例变化：M2 新增依赖（`sha2`、`image`、`rfd`、`arboard`、`reqwest` 等）与新增 examples（`write_page_probe`、`verify_probe`、`m1_soak`）均已被 `--all-targets` 的本地 `cargo check`/`clippy` 覆盖，且与 CI 同平台（Windows MSVC）；WebView2 相关 crate 在本地 Windows 编译通过。**未修改 `ci.yml`**。
- 远程 GitHub Actions **未执行**（需要 push 授权；本任务按 SDD 规则仅本地提交）。远程 CI 通过与否标记 `待人工确认（push 后观察 Actions）`，不写成通过。

## 5. M2 出口验收对照（PRD §8 M2）

PRD §8 M2 退出标准：**所有写操作经签名页成功；重启保持登录；验证流程可走通**（范围：Cookie 导入与多账号切换（DPAPI 加密）、写操作签名页与闸门、点赞/收藏/关注、评论列表与发布（表情/@/带图）、弹幕、身份验证与验证码兜底、Cookie 同步续期）。

| 出口/范围项 | 自动化证据（已通过） | 真实链路人工确认（待人工确认） | 当前判定 |
| --- | --- | --- | --- |
| Cookie 导入（三种格式）解析与校验 | T3 `cookies::tests`：JSON 数组/Cookie-Editor 包装/原始与多行头/cURL（bash+cmd）、域归一、去重、控制字符拒绝；`check_login` profile/self 判定测试 | 真实浏览器导出的 Cookie 三种格式导入 UI，成功添加/切换；过期账号被拒绝且不覆盖当前账号（步骤 §7.2） | 自动化通过；**真实导入待人工确认** |
| 多账号添加/切换/删除/退出（DPAPI） | T3 `accounts::tests`：DPAPI 无明文哨兵、M0 迁移、去重/切换/删除/退出状态机、镜像同步、路径穿越拒绝（139 passed 修复轮） | 扫码添加第二账号、列表切换/删除/退出；验证当前账号高亮、评论/点赞身份跟随；非当前账号删除不影响当前（§7.2/§7.3） | 自动化通过；**真实多账号操作待人工确认** |
| 所有写操作经签名页成功（点赞/收藏/关注/评论/带图评论/弹幕） | T1 协议/JS/闸门/回复分类测试；T2 真实 WebView2 宿主探针（`prepare_write=ok`/`page_get`/启动销毁重建/Cookie 回写）；T4 mock 写/验证编排；T5 请求构造/乐观与回滚；T6 评论赞；T7 本地假 ImageX 网关（无 Cookie 断言）与发布单次 eval/不重试；T8 `post_v2` 请求构造 | 真实账号执行：点赞→取消、收藏→取消、关注→取关、发评论/回复/带图评论、发弹幕；刷新推荐流/重启后状态一致；必要时验证自动续接（§7.3、§7.4、§7.5） | 自动化/探针通过；**真实账号写操作待人工确认** |
| App 无直接 Cookie 写请求（FR-INT-02） | 代码/设计证据：`crates/api/src/write_ops.rs` 仅构造协议数据；通用写入统一经 `core::write::{send_write, send_comment_publish}` → `WritePageHost` 页面内 JS，`build_write_js`/`build_resend_js` 仅注入 endpoint/body（测试断言不含 `document.cookie`/`sessionid`/`msToken`）；**评论发布 JS 在页面内读取 `document.cookie` 取 `msToken`/`webid`/`verifyFp`/`fp`（值只在页面内使用、永不进入 Rust，符合参考实现）**；`DouyinClient::call` 结构上只允许 GET（非 GET 直接返回只读错误）；点赞/收藏/评论赞/弹幕发往 `www-hj.douyin.com`（`prepare_write` 只把 www host-only 登录 Cookie 复制给写宿主），关注/评论发布仍为 `www.douyin.com`；`api::upload` 与 `core::images` 独立无 Cookie client 测试；Rust 直连仅用于读接口 | 抓包/代理（Fiddler/mitmproxy 或 WebView2 DevTools）确认写端点请求来自 WebView2 页面上下文且带页面 SDK 签名，Rust 直连 HTTP 无写接口、无写请求 Cookie 头；日志无 Cookie/token 输出（§7.6） | 代码/单测通过；**抓包确认待人工确认** |
| 重启保持登录 | 账号 Cookie/账号元数据 DPAPI 持久化与加载测试；启动校验 Valid/Invalid/网络不可达分支与代次竞态测试；M0 旧登录迁移测试 | 真实账号登录后关闭并重启 `mydouyin-rs.exe`（同一 `--config-dir`），账号仍显示且推荐流携带登录态；失效账号启动提示“登录已失效，请重新登录或导入 Cookie”；断网启动保守保留登录（§7.7） | 代码/单测通过；**真实重启待人工确认** |
| 验证流程可走通（Passport 身份验证 + Captcha 验证码兜底） | **终审修复轮已实现真实可见页验证流程**：`WebPage::run_verify_flow`（`crates/web/src/write_page.rs`）——Passport 在可见抖音页运行移植的 `PassportVerifyJS`（扫描 `webpackChunkdouyin_web` 的 `x-tt-verify-passport-decision`/`second_verify`/`needRetry`，stalled 时重载重试最多 2 次，不把关闭窗口/verify.js 资源页当通过），Captcha 轮询 `CaptchaStateJS` 并在无验证码时探测 `https://www.douyin.com`+被扣留路径（`verify_probe_passed` 校验 200/无验证头/status_code=0/无 verify 标记），仅 `passed=true` 才自动重发或读取重试；mock 测试覆盖 Passport 通过重发一次/失败/stalled/超时/关闭/取消、Captcha 评论手动重发不 eval、Captcha 点赞重发、读取精确 probe 路径与仅成功重试后开 180s 窗口、写宿主 Cookie 迁移纯逻辑；`verify_probe` 空配置/`--hint` 冒烟；T7 评论 Captcha 不自动重发/草稿保留测试 | 真实风控触发后按 §7.8 人工走通：Passport 可见页完成短信/扫码后自动重发一次、失败提示回滚；Captcha 可见页完成验证码后自动探测/续接、评论手动重发、验证后 180s 页内读取；若实际无法触发需如实记录（真实页面 JS 兼容性与真实触发均未由自动化验证） | 流程实现/mock 通过；**真实触发与走通待人工确认** |
| Cookie 同步续期 | `sync_web_cookies`/`apply_cookie_snapshot` 测试：有效更新、缺 `sessionid` 不覆盖、代次不匹配丢弃、已删账号不复活、仅当前更新镜像、DPAPI 无明文 | 真实写/读/验证后页面 Cookie 续期写回账号存储（DPAPI）且镜像同步；退出登录页不会把有效登录覆盖为未登录（§7.9） | 自动化通过；**真实同步待人工确认** |
| 已知非目标/未做项 | — | M2 未做分享好友（FR-INT-11 P1）、不感兴趣（FR-INT-12 P1）、评论内链接/主页直达（FR-INT-07 部分，主页 M3）、评论图片查看原图、弹幕高级样式完整调节等（见 §6） | 如实记录，不声称完成 |

> 汇总结论：M2 **自动化可验证范围全部通过**（终审修复轮后 339 测试、clippy 零告警、全目标检查、release 构建、WebView2 宿主真实探针、UI 截图冒烟、1 分钟 soak 冒烟）；验证流程已由真实 PassportVerifyJS/Captcha 探测实现而非“关窗即通过”，但 PRD §8 M2 的真实账号链路（写操作成功、真实验证触发与走通、重启保持登录、抓包确认）**全部待人工确认**，本报告不将其写成通过。

## 6. 已知遗留与限制

### 6.1 M2 计划明确未做/延后（非 M2 必需或 P1）

- 分享给好友（FR-INT-11，P1）未实现。
- 不感兴趣/减少推荐（FR-INT-12，P1）未实现。
- 评论内链接/视频/作者主页直达（FR-INT-07 部分）：评论正文仅文本+表情渲染；作者主页属于 M3；评论图片仅缩略图，不查看原图/不打开外部浏览器。
- 表情保调、弹幕高级样式（透明度/字号完整调节）未实现（弹幕为固定样式 + 淡出/轨道）。
- 评论/弹幕读取需登录（复用 Task 4 `start_read_task` 登录守卫）：未登录时评论面板显示“请先登录后查看评论”，弹幕不拉取/不显示；如需匿名可读/可看需后续放开读取路径（待产品确认）。
- 验证续接仅自动一次：Passport 重发一次后若仍要求验证则进入仍需验证/失败状态，不循环；Captcha 评论不自动重发（手动点击发送）。
- 多账号切换/删除/退出会关闭旧账号页面并重置当前视频/播放器（重新起播），未做无缝跨账号播放保持。
- 写操作并发：同一视频高频连点/同视频点赞与收藏并发在飞时无请求序号/合并；字段级回滚已避免互相覆盖快照，但最终以最后一次成功回执为准。

### 6.2 各任务记录的实现关注点/残余小项（deferred minors）

- T1：`WriteFailure` 内嵌大结构导致模块级 `#[allow(clippy::result_large_err)]`；`eval_js` 30s 超时计入重试，极端慢网络下持闸最坏 ~90s（`WriteFailure::Unconfirmed` 已在 T4 收敛 eval 超时为不重试，但其它慢错误仍可能多尝试）；`build_write_endpoint` 固定追加 `device_platform` 等基础 query。
- T2：完整 douyinHome 加载受网络波动影响，10s 总预算下偶发 `prepare_write=unavailable`（探针曾观察约 1/5；重试/缓存通常恢复）；环境缓存为线程局部，若同一 `user_data_dir` 同时有登录窗与写宿主线程需避免并发（runtime 在登录前关闭/等待该会话页面，已按此设计）；`destroy_window` WM_QUIT 排空等细节；`write_cookies` 先创建后删除已修复半途失败丢失。
- T3：启动校验失效会移除失效账号条目（需重新扫码/导入，而非保留空条目）；启动校验结果在 `login_busy` 期间到达会被丢弃（下一次启动再校验）；多文件写入非原子（顺序落盘）；`expires` 仅秒级截断；`[]` 空 cookies 镜像按旧格式处理；UI 细节（重复 busy 提示、成功关闭导入框、Escape 焦点、粘贴文本未遮蔽等）。终审修复轮已补：加载 Cookie 控制字符/非法名校验、同位 Cookie 头按名去重、账号变更后 WebView 目录延后到宿主关闭排空再删除。
- T4：取消验证不能强制关闭已打开的可见验证流程（等待其完成/失败或 180s 超时，线程退出且不重发）；超时结果按 `Unconfirmed` 保守处理；Cookie 快照在后台线程采集存在极小的时间窗；spawn 失败极端路径 `mem::forget` 一个小 Arc；核心线程上同步读取存储 Cookie 的 DPAPI 开销很小但存在；`READ_VERIFY_EXPIRY` 与等待上限边界偏紧；终审修复轮后验证流程为真实页面内 `PassportVerifyJS`/Captcha 探测，真实页面脚本/风控交互仍需人工实测。
- T5：高频 ≥3 次同字段切换风暴无请求序号/队列合并（可能短暂乐观值覆盖，最终以最后成功回执为准）；关注回复校验在切换视频后跳过；写闸门 busy 拒绝时可能短暂乐观闪烁；关注 body 键顺序与 Go `url.Values.Encode()` 不同（服务端通常不敏感，真实关注失败时需核对）；冗余 Interaction 重发。
- T6：`reply_comment[].cid` 未暴露（无“按回复定位”功能）；同一视频迟到读取结果与刷新竞态；1280 宽底栏换行（外观已确认可接受）；图片纹理淘汰后重新可见显示占位，需点“刷新”显式重试；`image_states` 会话内不清理；列表无虚拟化、图片在 UI 线程解码一次（已限像素/纹理数）；公共图片 URL 校验未限制 loopback/userinfo；图片队列无取消；线程 spawn 失败理论泄漏并发槽。
- T7：@ 提及仅携带 `sec_uid`（评论解析无作者数字 UID，`user_id` 为空并按 Go omitempty 省略；若真实发布 @ 必须数字 UID 需扩展评论解析/用户接口）；`published_comment_from_reply` 在 text 为空时用草稿兜底；UI 发送中仍可点击评论行回复/@；`X-Storage-U` 空 uid 无回退；验证重发非超时 eval/解析错误映射 `Web` 而非 `Unconfirmed`；AWS4 无官方固定向量对拍；拖拽读取在 UI 线程（先按大小预检）；`Event::PasteImage`/arboard 混合剪贴板依赖 egui-winit 0.38 行为；composer 打开态布局未截图验证。终审修复轮已对齐 UI 提及过滤（`@小明，你好` 等非空白边界保留，后端最长/重叠解析）、`UploadAddress` Debug 已脱敏。
- T8：`post_v2` query 字段顺序按 brief（`item_id, offset_time, text, user_id, enter_from, previous_page`），Go `url.Values.Encode()` 为字母序，真实发送失败时需核对顺序；后台弹幕拉取可能触发可见验证窗（与“不打断播放”观感权衡）；当前+下一窗口并发拉取在 pending verify 时可能跳过已标记窗口且不自动重试（切视频/重新开关/拖动可恢复）；切视频清空 `danmaku_cache`（仅保留当前视频）；轨道分配每帧 O(N log N)；`rebroadcast_cached_danmaku` 克隆全量缓存；发送成功时若弹幕关闭仍写缓存。终审修复轮已补：账号切换/删除/退出清理弹幕缓存与已请求窗口记录，发送端点改绝对 `https://www-hj.douyin.com/aweme/v1/web/danmaku/post_v2/`。
- T9：被取代的打开线程无法中断阻塞中的 `Player::start`（返回后在后台 drop），极端慢打开短暂占一个后台线程；快速 Next/Prev 可能堆积短命打开线程；`cleanup` 与迟到 `PlayerOpened` 存在极低概率 core 线程有界 Drop（≤2.5s）；异步打开以纯状态测试为主；`codec` 未做 `CoUninitialize`/`MFShutdown`；`drop_warm` 冗余调用。
- M1 遗留状态：`Player::start` 异步化已解决；HEVC 硬件探测已实现（需真实硬件日志确认 `hardware=true` 已见于 soak/冷切换冒烟）；预热音频错误非致命、进度持久化闸门、Prev 队首、过滤/自动连播重评、音量滑块、控制条可见性、弹幕验证回填循环均已修复。**仍未完成/待确认**：强制 1080P 30 分钟长跑、UI 播放态 1080P CPU/工作集、参考机（i5-8250U）CPU 实测、冷启动 ≤2.0s 秒表实测、空闲内存 ≤150MB、完整 2 小时混合操作、安装包体积（M4）。见 `PERFORMANCE.md` §2/§4。

## 7. 待人工确认清单（精确命令与步骤；未执行不标通过）

> **最新状态（2027-01-02 人工多轮验收后）**：部分条目已由用户真实账号手动实测通过或部分通过，结果与仍待确认项已单独记录在 **§7.10**；以下 7.1–7.9 原始步骤清单保留为后续补测脚本，其未勾选状态不覆盖 §7.10 已记录的实测结论。

> 所有检查项默认未勾选；请真实登录账号（可使用测试账号/小号）按顺序执行，并在实际结果后记录“通过/失败/未触发”。真实写操作会修改账号状态：可逆操作（点赞/收藏/关注）请执行取消恢复；发出的评论/弹幕/图片评论不会自动删除，请自行在抖音端删除或使用测试内容。

准备：

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd Z:/Project/Rust/mydouyin-rs
cargo build --release -p mydouyin-app
rm -rf "$TEMP/mydouyin-m2-manual"
./target/release/mydouyin-rs.exe --config-dir "$TEMP/mydouyin-m2-manual"
```

### 7.1 登录与基础界面

- [ ] 启动后匿名推荐流可播放；右上角显示“未登录”；点击打开右侧“账号”面板（含 扫码登录/添加账号（扫码）/导入 Cookie/账号列表/退出当前登录）。
- [ ] 点击“扫码登录（当前账号）”：出现登录窗口，扫码完成后账号列表出现昵称/头像条目并高亮当前账号，顶部提示“登录成功”，推荐流重载为登录态。
- [ ] 关闭窗口后重新运行同一 `--config-dir`：账号按钮仍显示昵称（保持登录），推荐流正常（进入 §7.7 重启项）。

### 7.2 Cookie 导入（三种格式）与多账号

- [ ] 在浏览器登录 `douyin.com`，分别用三种格式粘贴到“导入 Cookie”对话框（提示：“粘贴 Cookie 请求头 / Copy as cURL / Cookie-Editor JSON 数组”）：
  1. 原始 Cookie 请求头（`sessionid=...; ...`，单行或多行）；
  2. DevTools Network 任意 douyin 请求 → Copy as cURL（bash；Windows cmd 亦可）；
  3. Cookie-Editor 导出的 JSON（数组或 `{cookies:[...]}` 包装）。
- [ ] 每次点击“导入”后显示“正在验证 Cookie…”，成功提示“登录成功”并关闭对话框；同一账号重复导入更新而非新增重复条目；过期/非法 Cookie 显示中文错误且不覆盖当前账号。
- [ ] 添加第二个账号（“添加账号（扫码）”或导入另一账号 Cookie），账号列表出现两条；点击“切换”后当前高亮与账号按钮变化，推荐流重载；验证再次点赞/发评论时使用切换后的身份。
- [ ] 点击“删除”删除非当前账号：当前账号与播放不中断；删除当前账号：自动切换到下一账号或变为未登录；“退出当前登录”：当前账号登出，其余账号保留或清空（最后账号退出后推荐流回匿名）。
- [ ] 数据目录 DPAPI 检查（不打印敏感值）：确认 `accounts.json`、`account-cookies/*.json`、`cookies.json` 存在；用不含 `sessionid` 值的命令检查无明文（例如 PowerShell 只输出是否命中某个已知前缀/模式，不要回显 Cookie 值）：
  ```powershell
  $dir = "$env:TEMP\mydouyin-m2-manual"
  $files = @("$dir\accounts.json","$dir\cookies.json") + (Get-ChildItem "$dir\account-cookies\*.json" | % FullName)
  foreach ($f in $files) {
    $raw = [Text.Encoding]::UTF8.GetString([IO.File]::ReadAllBytes($f))
    "{0}: plaintext_sessionid_like={1}" -f (Split-Path $f -Leaf), ($raw -match 'sessionid\s*[=:]')
  }
  ```
  期望 `plaintext_sessionid_like=False`（注意：文件经 DPAPI 加密，原始字节不应出现明文 `sessionid` 文本）。

### 7.3 点赞/收藏/关注（真实写操作，可逆）

- [ ] 登录状态下点击底栏“赞”（或按 `Z`）：按钮高亮、赞数 +1；再次点击取消：高亮消失、赞数 -1；切换到下一条再切回（或重启）后抖音端状态与界面一致。
- [ ] 点击“收藏”（或按 `C`）：高亮；再次点击取消；切换/重启后一致（含图文/视频卡片，如遇到）。
- [ ] 点击“关注”：变为“已关注/互关”；再次点击取消关注；刷新推荐/重启后一致；无作者 UID 的条目“关注”按钮禁用。
- [ ] 未登录时点击赞/收藏/关注：仅出现中文提示“请先登录后再操作（可在右上角账号菜单扫码或导入 Cookie）”，状态与计数不变，无网络写请求。
- [ ] 弱网/断网时点击：出现错误提示并回滚到操作前状态（不出现错误高亮）。

### 7.4 评论列表与发布（文本/@/表情/带图）

- [ ] 点击底栏“评论”（或按 `X`）打开右侧评论面板（标题“评论”，含“刷新”“关闭”）；第一页评论、头像、昵称、正文、点赞数显示正常；“加载更多评论”可追加且无重复；无更多时停止。
- [ ] 点击“展开回复”/“展开 N 条回复”加载楼中楼；“加载更早回复”可加载回复分页；回复缩进与“回复 @xxx”显示正确。
- [ ] 点击评论点赞按钮：乐观高亮且赞数变化；失败/断网回滚并提示。
- [ ] 点击某条评论“回复”：文本框自动在开头插入 `@昵称 ` 并出现“回复 @xxx”标签；点击评论昵称可在光标处插入 `@昵称`；点击“取消回复”清除目标。
- [ ] 点击“表情”打开表情网格，选中插入 `[表情名]`；发送后列表正文中该表情以图片渲染（未加载/未命中显示文本 `[名]`）；表情加载失败有占位。
- [ ] 发送纯文本评论：点击“发送”显示“发送中…”，成功后文本框清空、评论列表刷新出现新评论；若失败显示中文原因且草稿保留。
- [ ] 带图评论：点击“选择图片”选 png/jpg/jpeg/webp/gif（≤10MB）；或从资源管理器拖拽图片到窗口；或截图后粘贴（Ctrl+V；剪贴板同时含文本+图片时文本框聚焦应优先图片）；出现附件预览/文件名/格式；“移除图片”可移除；超大/损坏文件提示“不支持的图片格式或图片已损坏”等中文错误。
- [ ] 带图发布成功：评论区刷新后可见图片缩略图；上传失败/网络错误提示且草稿保留。
- [ ] 视频切换时旧草稿清空；发布中重复点击发送被禁用/提示“正在发布评论…”。
- [ ] 未登录打开评论面板显示“请先登录后查看评论”（或对应提示）；未登录评论点赞有登录提示。

### 7.5 弹幕展示与发送

- [ ] 登录状态下播放视频：视频画面顶部出现滚动弹幕（白字黑描边、多轨道不重叠、末尾淡出）；切视频/拖动进度后按窗口加载。
- [ ] 点击底栏“弹幕:开/关”或 设置面板“显示弹幕”复选框：关闭后弹幕隐藏并停止拉取；重新开启后恢复拉取显示；设置重启后保持。
- [ ] 点击“发弹幕”打开底部输入框（“发一条弹幕…”）：输入中文/emoji（≤100 字）回车或“发送”；发送成功后立即在画面上出现（或短时间刷新出现）；空内容/超 100 字有中文提示；输入框打开时按 Esc 优先关闭输入框，不退出全屏；输入时快捷键不误触发。
- [ ] 未登录点击“发弹幕”：提示“请先登录后发送弹幕”，不发送。
- [ ] 真实发送的 `offset_time` 位置与当前播放进度相符；若服务端拒绝，记录错误提示（可能需要核对 query 字段顺序，见 §6.2 T8）。

### 7.6 抓包/日志确认无 Rust 直连写请求（FR-INT-02）

- [ ] 用本机代理（如 Fiddler/mitmproxy）或 WebView2 DevTools 抓取一次点赞/评论/弹幕/带图评论：
  - 写端点请求来自 WebView2 页面上下文并带页面 SDK 签名头：点赞 `/aweme/v1/web/commit/item/digg/`、收藏 `/aweme/v1/web/aweme/collect/`、评论赞 `/aweme/v1/web/comment/digg`、弹幕 `/aweme/v1/web/danmaku/post_v2/` 应发往 `https://www-hj.douyin.com`；关注 `/aweme/v1/web/commit/follow/user/` 与评论发布 `/aweme/v1/web/comment/publish/` 发往 `https://www.douyin.com`（与参考 Go 一致；host-only www 登录 Cookie 由 `prepare_write` 复制到 `www-hj.douyin.com`）；
  - Rust 进程直连的 HTTP 请求只包含读接口（推荐流/详情/评论读取/表情/弹幕 `get_v2` 等），无上述写接口；写请求不来自 `mydouyin-api` 直连 client；
  - 带图评论的 ImageX apply/upload/commit 请求（非 douyin 会话域）不携带抖音会话 `Cookie` 头。
- [ ] 应用日志（`<config-dir>/logs` 或控制台）不包含 Cookie 值、`sessionid`、token、签名 query；`verify_probe` 输出仅 uid/name/count。
- [ ] 代码侧对照（无需真实写操作即可验证）：`crates/api/src/write_ops.rs` 顶部说明“只构造协议数据，不接触 Cookie”；`crates/core/src/write.rs` 的 `send_write`/`send_comment_publish` 通过 `WebPage::eval_js` 发送；`crates/api/src/upload.rs` 与 `crates/core/src/images.rs` 客户端无 cookie store（单测断言无 `Cookie` 头）。

### 7.7 重启保持登录与启动校验

- [ ] 登录有效账号后关闭应用（点窗口 X），重新执行：
  ```bash
  ./target/release/mydouyin-rs.exe --config-dir "$TEMP/mydouyin-m2-manual"
  ```
  账号按钮显示昵称、账号列表当前高亮保留、推荐流为登录态（可结合 §7.3 看到的已赞/已收藏状态与取消操作验证状态一致）。
- [ ] 可选：用旧 M0 配置目录（先备份，如 `$TEMP/mydouyin-m0-login`）启动 `--config-dir` 指向该目录，确认旧登录被迁移且仍保持登录（不会丢旧登录）。
- [ ] 登录失效：在抖音端/浏览器使该账号登录失效（或导入一份过期 Cookie 的测试副本后重启），启动后出现“登录已失效，请重新登录或导入 Cookie”提示，当前账号清除/切换；其余账号保留。
- [ ] 网络不可达：断网启动，已有登录不应被清除（保守保留），恢复网络后可继续；仅出现网络错误提示。

### 7.8 验证流程（Passport 身份验证 / Captcha 验证码兜底）

真实风控触发不可控，无法保证一次复现；若未能触发，请如实记为“未触发/待人工确认”，不要写成通过。

- [ ] 触发方式：登录真实账号连续执行写操作（点赞/关注/评论/弹幕，必要时更换网络或执行较敏感操作）直到收到验证要求。
- [ ] 身份验证（`x-tt-verify-passport-decision`）：出现模态标题“抖音要求验证，请在弹出的窗口完成验证”与可见抖音首页（不是 verify.js 源码页）；在可见页面内完成短信/扫码/刷脸验证（页面自行加载验证遮罩；若遮罩 15s 未出现会重载页面并重试，最多 2 次）；验证成功后应用应检测到 `passed` 并自动重发原写操作一次：成功则状态更新，失败则提示并回滚；再次要求验证时不再无限循环（显示仍需验证/错误）。**提前关闭验证窗口不算通过**，不自动重发并提示验证未完成。
- [ ] 验证码/风控（Captcha）：相同方式触发可见抖音页面并完成页面验证码；页面没有验证码期间会自动探测被扣留读取（写操作为 `profile/self`），只有拿到真实非验证 JSON 才算通过：非评论写操作自动续接一次；评论发布不自动重发，提示“验证已通过，请重新点击发送评论”，草稿保留，手动再点发送成功（完成页内读取窗口后）。关闭窗口或探测仍返回验证/未通过时不得自动重发。
- [ ] 验证超时/取消：完成验证前等待 180s 超时或切换账号/登出，界面显示“验证未完成：超时/请重试/验证已取消”，原操作回滚不重复提交。
- [ ] 评论/回复/表情等读取触发验证时：弹出验证窗并可继续读取（验证后 180s 页内读取窗口），失败时显示错误不无限弹窗；弹幕后台拉取触发验证的体验记录（是否打断播放、是否循环）。
- [ ] 可选诊断（不执行写操作）：
  ```bash
  cargo run -p mydouyin-core --example verify_probe -- --config-dir "$TEMP/mydouyin-m2-manual"
  cargo run -p mydouyin-core --example verify_probe -- --config-dir "$TEMP/mydouyin-m2-manual" --hint captcha
  # 可选：打开可见抖音页面（仅诊断页面与 Cookie 同步，不发写请求）
  cargo run -p mydouyin-core --example verify_probe -- --config-dir "$TEMP/mydouyin-m2-manual" --open-verify --seconds 30
  ```

### 7.9 Cookie 同步续期

- [ ] 执行一次真实写操作（如点赞/评论）并完成可能的验证后，检查 `<config-dir>/account-cookies/<session>.json` 与镜像 `cookies.json` 的修改时间已更新（不打印/不比对敏感值），且文件仍为 DPAPI 密文（§7.2 检查仍为 False）。
- [ ] 在验证窗口内登出抖音（使页面 Cookie 无效）后关闭：应用不应把有效登录覆盖为未登录（缺 `sessionid` 不覆盖）；之后重新登录/导入恢复。
- [ ] 多账号：对非当前账号执行写/读不会改写当前账号的 Cookie 镜像；删除账号后旧 Cookie 文件不复活。

### 7.10 性能与 M1 补测（引用 `PERFORMANCE.md` §4）

- [ ] 冷启动 ≤ 2.0s（秒表 3 次中位数）。
- [ ] 空闲内存 ≤ 150MB（启动后暂停 Space 采样）。
- [ ] UI 播放态 1080P CPU/工作集（设置清晰度偏好 1080P 后任务管理器观察）。
- [ ] 未预取切视频首帧 ≤ 1.5s（关闭“预取”，连续下一条；对照 Task 9 冒烟 `first_frame_ms=529~621ms` 但样本少）。
- [ ] 强制 1080P 30 分钟长跑（`m1_soak` **没有 `--quality` 参数**）：先在同一配置目录写入 `settings.json` 指定 `quality=1080P`，再对同一目录运行 soak：
  ```bash
  rm -rf "$TEMP/mydouyin-m2-soak-1080p" && mkdir -p "$TEMP/mydouyin-m2-soak-1080p"
  printf '{"quality":"1080P"}' > "$TEMP/mydouyin-m2-soak-1080p/settings.json"
  ./target/release/examples/m1_soak.exe --config-dir "$TEMP/mydouyin-m2-soak-1080p" \
    --minutes 30 --log "$TEMP/m2_soak_1080p.log"
  # 期望 summary result=PASS 且 video_started 行 quality=1080P（若素材缺 1080P 档会回落，需记录实际档位）
  ```
  说明：`m1_soak` 与 UI 共用 `--config-dir` 下的 `settings.json`；同理关闭预取的冷切换冒烟可在该目录写 `{"prefetch":false}` 后运行 `--switch-secs 8`。
- [ ] 参考机（i5-8250U/8 线程）CPU 实测、2 小时混合操作稳定性（M4 范围）。
- [ ] 远程 CI：push 后观察 GitHub Actions `CI` workflow 的 fmt/clippy/test/check 四个步骤（当前未运行）。

### 7.10 人工实测记录（2027-01-02 真实账号多轮手动验收）

测试环境：release `mydouyin-rs.exe --config-dir "$TEMP/mydouyin-m2-manual"`，真实账号 Cookie 导入登录态，WebView2 Runtime 159.x，Windows 11。全部由用户手动操作与确认；自动探针只做 `prepare_write`/`page_get`（GET 读取）与页内 `signingReady` 检查，未自动执行任何真实写接口或发帖。

**已由用户实测通过**：
- 重启保持登录与 Cookie 持久化：同一配置目录跨 5 次以上重启保持登录；推入 Cookie 设置持久过期（`SetExpires`）前 WebView2 宿主销毁即丢登录 Cookie，修复后重建 Cookie 仍保留。
- 顶层评论发布（含冷启动首次签名页准备）与发布后展示：新评论从发布响应完整 `comment` 对象本地插入列表顶部，连续发布多条不会互相覆盖，同视频点击「刷新」后仍保留（此前 `insert_ids` 重拉导致第二条覆盖第一条、刷新后消失已消除）。
- 楼中楼回复发布与「展开回复」：用户确认「回复没得问题」「展开回复没得问题」。楼中楼读取与 Captcha 验证共用同一个常驻完整抖音页（`/user/self`），验证通过后只隐藏窗口、重试在同一页执行，此前“反复自动弹/关验证窗”的现象已消除。
- 最终回归结论：用户在 2027-01-02 最后一轮反馈「功能正常了」。

**已验证但未走完全部细节（部分确认）**：
- 安全验证（Captcha）：测试中真实触发过人机验证，用户手动完成后后续展开回复/发布可正常进行；验证流程的被动续接只覆盖非评论写与页内读取（评论 Captcha 按设计返回 `ManualRetry` 由用户重新点发送，绝不自动重发）。**Passport 短信/扫码二次身份验证本轮未专项触发**，仍待人工确认（§7.8）。
- 互动写（点赞/收藏/关注/弹幕发送）：早期轮次修复 Cookie 持久化与写宿主复用后未再报告报错，但用户本轮重点验收评论与楼中楼，未逐项按「点赞→取消、收藏→取消、关注→取关」复核，保留 §7.3 补测项。

**仍待人工确认（未执行，不写成通过）**：
- 三种 Cookie 导入格式 UI 专项导入、多账号扫码添加/切换/删除/退出（§7.2）；带图评论真实 ImageX 上传（§7.5）；抓包确认 Rust 直连 HTTP 无写请求（§7.6，代码/单测层面仍成立）；Passport 真实触发与续接（§7.8）；强制 1080P 30 分钟 soak 等性能指标（`PERFORMANCE.md` §4）。

**本轮修复要点与验证证据**：
- `write_page.rs`：写宿主改为 800×900 非零视口、`IsVisible=true`（外层 HWND `SW_HIDE` 隐藏），直接一次加载 `/user/self`，去掉 `/robots.txt` + `document.write` 轻量页中转；`SIGN_PAGE_READY_JS` 与写脚本内 `WAIT_FOR_SIGNING_JS` 兼容线上 `ucSecureConsumerSDK.getStatus().state == "skipped"`（需 `window.securitySDK` 为 object，现代抖音由 `securitySDK` 接管）与 `document.readyState !== "loading"`（实测 `bdms`/`DTraitSDK` 已就绪时页面常停在 `interactive`）；`WebHost` 原生拦截 `media`/`douyinvod.com`/`pull-` 视频流。
- 命令队列超时一致性：`WritePageHost` 命令加信封（绝对截止时间 + 取消标记），调用方超时后出队命令直接丢弃不执行（写 JS 绝不补发，`Close` 除外）；`Cmd::Eval` 为 JS 预留完整 `timeout`，剩余不足时不启动写 JS；`ensure_write_ready` 各轮共享同一 33s 预算收口（不再 2×20s 超外层 35s）。
- `prepare_write` 失败（写 JS 尚未发出）归为 `NotSigned`（可重试），不再误报 `抖音网页操作失败：等待抖音网页超时`。
- 弹幕满轨跳过叠画，轨道数按视频高度 3–8 动态计算。
- 验证结果：独立代码审查 1 轮（1 Important + 2 Minor 已修复并回归测试）；`cargo clippy --workspace --all-targets -- -D warnings` 零告警；`cargo test --workspace` **350 项全部通过**；真实只读探针 `prepare_write` 冷加载约 10.2s 成功、热复用 114–167ms、页内 `signingReady=true`、12s 闲置重建后同样成功。

## 8. 复现命令汇总

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd Z:/Project/Rust/mydouyin-rs

# 全量检查
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check --workspace --all-targets
cargo build --release -p mydouyin-app

# UI 截图冒烟（全新配置目录）
rm -rf "$TEMP/mydouyin-m2-task10-shot" && mkdir -p "$TEMP/mydouyin-m2-task10-shot"
./target/release/mydouyin-rs.exe --config-dir "$TEMP/mydouyin-m2-task10-shot" --shot "$TEMP/m2_ui_shot_t10.png"

# 1 分钟 soak 冒烟（全新配置目录）
cargo build --release -p mydouyin-app --example m1_soak
rm -rf "$TEMP/mydouyin-m2-soak-smoke" && mkdir -p "$TEMP/mydouyin-m2-soak-smoke"
./target/release/examples/m1_soak.exe --config-dir "$TEMP/mydouyin-m2-soak-smoke" \
  --minutes 1 --log "$TEMP/m2_soak_smoke.log"

# 强制 1080P 长跑（m1_soak 无 --quality：先写同目录 settings.json）
rm -rf "$TEMP/mydouyin-m2-soak-1080p" && mkdir -p "$TEMP/mydouyin-m2-soak-1080p"
printf '{"quality":"1080P"}' > "$TEMP/mydouyin-m2-soak-1080p/settings.json"
./target/release/examples/m1_soak.exe --config-dir "$TEMP/mydouyin-m2-soak-1080p" \
  --minutes 30 --log "$TEMP/m2_soak_1080p.log"

# WebView2 签名页探针（不执行写操作；只读/不打印 Cookie 值；需已登录 profile 目录更稳定）
cargo run -p mydouyin-web --example write_page_probe -- \
  --user-data-dir "$TEMP/mydouyin-m0-login/webview2" --page-get --idle-test

# 验证编排诊断（不执行写操作）
cargo run -p mydouyin-core --example verify_probe -- --config-dir "$TEMP/mydouyin-m2-manual"
```

## 9. 诚实性声明

- 自动化 SDD 阶段未执行真实账号写操作；2027-01-02 由用户本人手动完成了多轮真实账号验收（实测通过项、部分确认项与仍待确认项已如实分开记录在 **§7.10**，未把未测项写成通过）。
- mock、纯状态机、协议构造、本地假 ImageX 网关、真实 WebView2 宿主探针（仅 `prepare_write`/`page_get`/Cookie 读写/闲置重建，无写操作）分别标注证据来源，未互相冒充。
- 测试数、冒烟数据均来自 2027-01-02 本地实际执行（见 §3）；未测量的性能指标保持 `待人工确认`（见 `PERFORMANCE.md`）。
- `.superpowers` 过程报告不纳入提交；本报告与 `README.md`/`PERFORMANCE.md` 纳入 Task 10 本地提交（未 push）。
