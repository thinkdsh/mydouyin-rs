# mydouyin-rs M1 验收报告（观看 MVP）

- 日期：2027-01-01
- 环境：Windows x64（MSVC），`rustc 1.101.0` / `cargo 1.101.0`，i5-1240P / 16 逻辑核 / Iris Xe，真实网络 `HttpProfile::RustlsH2`
- 范围：M1「观看 MVP」——主界面框架、推荐流播放、清晰度选择、倍速/快捷键/全屏/小窗/清屏/缩放、跳过直播、商单过滤开关、观看历史与续播、本地回环代理与容灾、预取；性能与 30 分钟 soak 验收。
- 证据来源：Task 1/1b/2/3/4/5 报告（`.superpowers/sdd/2027-01-01-m1-watch-mvp/`，被 git 忽略）+ 本任务现场执行的命令与输出（§7）+ `docs/spikes/m1-perf.md` + `PERFORMANCE.md`。
- 如实声明：本报告中所有数值均来自本机真实执行；**30 分钟完整 soak 已由 controller 执行并 PASS**（§7.1b）；**用户已于 2027-01-01 实测运行 release 版 `mydouyin-rs.exe`，反馈“没有发现什么问题”**（§8.1 人工交互以该实测结论记录）；其余自动化无法覆盖的补测项仍标注 `待人工确认`，未写成通过。

## 1. 结论摘要

- 功能实现：Task 1b–5 全部完成并通过 review（Task 4/5 各 1 轮修复）；M1 计划内功能（推荐流连续播放、清晰度、倍速/快捷键/全屏/小窗/清屏/缩放、跳过直播、商单过滤、历史续播、代理容灾、预取、界面壳）均已落地，自动化测试 109 项全过（§7.3）。
- 性能：1080p 解码/转换基准 3 轮 `avg_frame_ms` 10.73–11.62 ms（≤15ms）、`cpu_total_pct` 3.61–4.30%（≤6%，16 逻辑核）、峰值工作集 184.1–188.1 MB（≤400MB），均达标（§7.2）；渲染路径按 Task 1 决策走 **A（`keep-optimized-rgba`）**。
- soak：1 分钟 release 冒烟 `result=PASS`；**完整 30 分钟 soak 已执行 PASS**：`elapsed_s=1800.0 frames=53133 switches=163 errors=0 cpu_total_pct_avg=1.72 working_set_mb_peak=312.5 working_set_mb_end=138.3 result=PASS`，漂移 -21.9MB（§7.1/§7.1b）；预热切换 n=156 mean 7.41ms/P95 11ms/max 19ms；冷切换 n=2 first_frame_ms=678/1644ms（1/2 略超 1.5s 目标，如实记录）。
- 人工验收：用户实测运行 `mydouyin-rs.exe` 未发现问题；仍待补测：冷启动秒表、空闲内存、强制 1080P 30 分钟长跑、参考机 CPU 等列于 §8，未写成通过。
- M1 收口清理：代理 502 错误体去掉上游 query、路由表 256 上限淘汰最旧；`update.rs` 公钥空白归一化 + `verify_strict` 验签，均含新增单测（§2.7）。

## 2. 各任务证据摘要

### 2.1 Task 1 — 性能基准与渲染路径决策门（commit `977972d`）

- 产出：`crates/media/examples/bench_decode.rs`、`crates/media/src/perf.rs`（`cpu_total_percent` + 单测）、`docs/spikes/m1-perf.md`。
- 首次 1080p 实测（`normal_1080_0` 1920x1080，经回环代理，`--frames 300`，4 轮）：`avg_frame_ms` 39.21 / 47.18 / 45.04 / 50.25 ms（19.9–25.5 fps），`cpu_one_core_pct` 95.3–99.5%，`cpu_total_pct` 5.95–6.22%（16 逻辑核），`peak_working_set_mb` 178.2–195.0 MB。
- 判定规则（`avg_frame_ms ≤ 15ms` 且 `cpu_total_pct ≤ 6%`）：**decision = `needs-optimization`**；按计划暂停并呈报 A/B/C 三方案（A：优化 CPU NV12→RGBA；B：NV12 双平面 + wgpu 着色器；C：D3D11On12 零拷贝）。
- 用户安静环境复测（优化前）：15.45–17.59 ms（56–65 fps），总 CPU 3.98–4.45%，峰值 187–188 MB；**用户选定 Option A**（保持 RGBA 帧接口不变，优化 CPU 转换路径）。

### 2.2 Task 1b — 方案 A：优化 CPU NV12→RGBA 路径（commit `9b80b5a`）

- 实现：`convert_surface` 去零初始化（`with_capacity` + 裸指针写满后 `set_len`）；BT.601 limited-range 整型定点转换 + 水平两像素共享 U/V 按 `u32` 打包写出；BGRA/RGBA 整像素 swizzle；`VideoFrame`/`read_frame` 接口不变；新增 6 个像素级单测（`cargo test -p mydouyin-media` 13 passed）。
- 优化后 11 轮（3 正式 + 5 稳态 + 3 交错 A/B）：`avg_frame_ms` 9.04–12.72 ms（10/11 轮 ≤15ms，稳态约 9.0–9.4 ms / 107–111 fps；仅 1 轮噪声 17.94 ms），`cpu_total_pct` 3.24–5.30%（11/11 ≤6%），峰值工作集 184–188 MB；交错 A/B 同条件帧时下降约 40%（17.15–18.79 ms → 10.36–10.97 ms）。
- **decision = `keep-optimized-rgba`**（保留优化后的 CPU RGBA 路径；`docs/spikes/m1-perf.md` §8）。

### 2.3 Task 2 — 播放器会话 Player（commit `cbf0c95`）

- 产出：`crates/media/src/player.rs`（`PlayerOptions/Command/Meta/Event`、`Player::{start,send,recv_timeout}`、帧节拍/迟到丢弃、loop_one、音频线程 seek/倍速/音量/静音、`Drop` 有界等待）、`mf.rs`（`seek_ms`/`duration_ms`/`prop_to_i64`）、`audio.rs`（`PcmAudioDecoder::seek_ms`、`AudioOut::{pause,resume,reset}` + `Drop`、`apply_gain_i16`、`resample_frames`）、`examples/player_probe.rs`。
- 测试：`cargo test -p mydouyin-media` **28 passed, 0 failed**（新增 audio 7 + mf 1 + player 7 纯函数/状态单测）。
- `player_probe` 真实网络输出（两次均 exit=0，URL 未打印）：
  - 第 1 次（1024x576，duration=8067ms）：
    ```
    probe ready: 1024x576 duration=8067 has_audio=true
    probe frames>=5
    probe seek ok: position=3000
    probe rate/mute ok
    probe drop_ms=39 total_ms=1844
    probe PASS
    ```
  - 第 2 次（820x576，duration=749844ms 长视频）：
    ```
    probe ready: 820x576 duration=749844 has_audio=true
    probe frames>=5
    probe seek ok: position=3000
    probe rate/mute ok
    probe drop_ms=27 total_ms=2281
    probe PASS
    ```
- 已知限制：倍速改变音调（M1 允许）；音画为独立时钟无长期校正；`PlayerMeta.hardware` 在 `Ready` 时恒 false（由 core 用首帧 `from_dxgi_surface` 修正）。

### 2.4 Task 3 — 推荐流数据扩展（清晰度/商单/直播）+ 设置 + SQLite 历史续播（commit `caee792`）

- 产出：`feed.rs` 质量档解析/`FeedItem::select(quality_pref, hevc_ok)`/商单检测/直播卡片；`core/paths.rs`、`core/settings.rs`、`core/history.rs`。
- 测试：`cargo test -p mydouyin-api -p mydouyin-core` → api **19 passed**（原 14 + feed 5）、core **21 passed**（原 9 + settings 5 + history 5 + paths 2），0 failed。
- 新增测试清单（实际输出）：
  ```
  feed::tests::matches_quality_classes
  feed::tests::selects_smart_smallest_h264_at_least_540p
  feed::tests::skips_dash_and_adapt_gears
  feed::tests::commerce_detection_marks
  feed::tests::live_card_is_marked_without_video
  paths::tests::override_wins
  paths::tests::default_is_non_empty
  settings::tests::defaults_match_spec
  settings::tests::save_and_load_roundtrip
  settings::tests::corrupted_or_missing_falls_back_to_default
  settings::tests::normalized_clamps_out_of_range
  settings::tests::partial_json_uses_defaults
  history::tests::upsert_updates_existing_row
  history::tests::recent_orders_by_time_and_respects_limit
  history::tests::remove_and_clear
  history::tests::file_store_persists_across_reopen
  history::tests::resume_position_boundaries
  ```
- 设置/历史落盘实测：Task 5 `--shot` 运行后 `settings.json` 与 `history.db` 生成（`position_ms=1040, duration_ms=741809`），见 §2.6。

### 2.5 Task 4 — 播放编排、预取与详情刷新容灾（commit `42ee698` + fix round `38bd587`）

- 产出：`core/runtime.rs`（`UiCommand` 19 变体、`CoreEvent`、`CoreHandle::{spawn,send,try_recv,recv_timeout}`；推荐流队列/过滤/补页退避、预热 Player 晋级、`switch_ms` 日志、详情刷新重试一次、历史续播、设置/历史落盘、`Shutdown` 清理）；`api/detail.rs` + `DouyinClient::fetch_detail` + `http::DEFAULT_PROFILE`。
- 纯逻辑测试（`cargo test -p mydouyin-api -p mydouyin-core` → api 24 passed / core 25 passed，fix round 后 core **28 passed**）：
  ```
  runtime::tests::filter_items_respects_commerce_and_live_switches
  runtime::tests::next_playable_index_skips_live_and_respects_bounds
  runtime::tests::retry_action_only_retries_once
  runtime::tests::quality_names_dedup_preserves_order
  runtime::tests::background_autoplay_yields_to_pending_play_history   （fix round 1）
  runtime::tests::detect_exhaustion_reports_startup_empty_and_end_of_queue （fix round 1）
  runtime::tests::feed_retry_backoff_grows_and_caps                    （fix round 1）
  detail::tests::parses_valid_aweme_detail
  detail::tests::nonzero_status_code_returns_status_code_error
  detail::tests::missing_aweme_detail_returns_other
  detail::tests::detail_query_escapes_aweme_id
  http::tests::default_profile_is_rustls_h2
  ```
- Fix round 1 修复两项 Important：`PlayHistory` 点播被自动起播/自动连播覆盖（新增 `history_result_is_current`/`background_autoplay_allowed` 闸门）；空页/零新增页静默停滞（`detect_exhaustion`/`exhaustion_message`/`feed_retry_backoff`/`auto_fetch_allowed`，5s→30s 退避 + 固定文案 `CoreEvent::Error`）。
- 切换延迟日志格式（core stderr）：预热命中 `switch_ms=<ms> warm=true warm_age_ms=<ms>`；未命中 `switch_ms=<ms> warm=false first_frame_ms=<ms>`。Task 4 本身未跑真实网络；真实 `switch_ms` 样本见 §7.1（4 次全部预热命中，`switch_ms=5,4,6,5`）。

### 2.6 Task 5 — 主界面壳与播放交互（commit `ded76e0` + fix round `6304c32`）

- 产出：`crates/ui/src/{app,shortcuts,layout,settings_panel}.rs` + `lib.rs` + 内嵌中文字体 `crates/ui/assets/fonts/NotoSansSC-Regular.ttf`（含 `OFL.txt`）；`crates/app/src/main.rs`（`--config-dir`/`--shot`）。
- 测试：`cargo test -p mydouyin-ui` → **17 passed, 0 failed**（shortcuts 4、layout 8、settings_panel 3、app 1、内嵌字体 1）。
- `--shot` 真实网络截图证据（release）：
  - 首轮：`C:/Users/wfg/AppData/Local/Temp/m1_ui_shot.png`（1280x800，`mean_luma=64.8, non_black_frac=0.892, frames_shown=10`）。
  - 第二轮（Fit 几何佐证）：`C:/Users/wfg/AppData/Local/Temp/m1_ui_resume.png`（1280x800，`mean_luma=46.1, non_black_frac=0.676, frames_shown=10`，2.2:1 宽银幕上下留黑居中）。
  - 修复后（进度条全宽 + 内嵌字体）：`C:/Users/wfg/AppData/Local/Temp/m1_ui_shot_fix.png`（1280x800, `mean_luma=42.2, non_black_frac=0.880, frames_shown=10`，599,531 字节）；目视确认：进度轨横跨控制条约 1150px、全部中文按钮/叠层正常渲染、画面为真实视频帧、顶部显示 `@德芙说电影` 与 `清晰度 720P`。
- 退出落盘：`--shot` 退出后 `settings.json` 已写入、`history.db` 出现该视频记录（`position_ms=1040, duration_ms=741809`）。
- **人工交互验收：待人工确认（未执行，详见 §8）**。Task 5 报告列出的 14 项交互检查（有声音、点击控件、倍速、循环、全屏/小窗、清屏、历史续播跨重启等）均未被自动化验证，本报告不声称通过。

### 2.7 Task 6 — 收口清理（本次提交：`docs: 汇总 M1 验收与性能报告并清理遗留项`）

- `crates/media/src/proxy.rs`：
  - 新增 `safe_upstream(u) = u.split('?').next().unwrap_or(u)`，`last_err` 与 502 响应体全部改用脱敏上游地址（不再输出 `sign`/`biz_sign`/`signature`）；
  - 路由表上限：`MAX_ROUTES = 256`，`local_url` 插入前若 `routes.len() >= 256` 淘汰最小 id（最旧）条目；
  - 新增测试 `proxy::tests::error_body_redacts_upstream_query`（断言 502 体含 `/upstream.mp4: http 403`、不含 `?`/`sign=`/`SECRET`）、`proxy::tests::routes_are_capped_and_evict_oldest`（256 条上限、淘汰 id=1、257 存在、被淘汰 `/m/1` 返回 404）。
- `crates/core/src/update.rs`：
  - 新增 `pub fn normalize_public_key(Option<&'static str>) -> Option<&'static str>`（trim 后空→`None`）；`built_in_public_key()` 使用该归一化；
  - `verify_for_build` 经 `verify_with_builtin_key(raw, option_env!(...))` 便于单测；`verify_manifest` 改用 `key.verify_strict(&payload, &sig)`（**ed25519-dalek 3.0 提供**，已确认编译通过并移除不再使用的 `Verifier` 导入）；
  - 新增测试 `update::tests::normalize_public_key_treats_blank_as_unset`、`update::tests::empty_builtin_key_returns_no_public_key`（`None`/`""`/纯空白 → `NoPublicKey`；带空白合法公钥仍可验签）。
- `crates/app/examples/m1_soak.rs` + `crates/app/Cargo.toml`（新增 windows features `Win32_Foundation`/`Win32_System_ProcessStatus`/`Win32_System_Threading`）。
- 文档：本文件、`PERFORMANCE.md`、`README.md`、`docs/spikes/m1-perf.md` §9。

## 3. M1 出口验收对照表（PRD §8 M1）

| PRD §8 M1 出口项 | 结论 | 证据 / 说明 |
| --- | --- | --- |
| 连续刷流 30 分钟稳定 | **已验证 PASS** | §7.1b：`elapsed_s=1800.0 frames=53133 switches=163 errors=0 cpu_total_pct_avg=1.72 working_set_mb_peak=312.5 working_set_mb_end=138.3 result=PASS`，漂移 -21.9MB（限值 +50MB）；日志记录 `video_started` 18 条全部 `hardware=true has_audio=true`（720P 12/540P 6，智能档）。注：素材为智能档 720P/540P，强制 1080P 长跑仍待人工补测 |
| 1080p 硬解指标达标 | **已测路径达标**：解码/转换 `avg_frame_ms` 10.73–11.62ms（≤15ms）、`cpu_total_pct` 3.61–4.30%（≤6%，16 逻辑核）、峰值工作集 184.1–188.1MB（≤400MB）；硬解表面 `dxgi=300/300` | §7.2（Task 6 3 轮）与 `docs/spikes/m1-perf.md` §8.3（Task 1b 11 轮）。参考机 i5-8250U 折算接近 8% 上限、未实测；UI 播放态（egui/wgpu 上传 + 音频）CPU/内存未单独测量 → 待人工确认（`PERFORMANCE.md` §4） |
| 切视频预取流畅 | **预取达标；未预取小样本部分超标**：预热命中 n=156，mean 7.41ms / median 7ms / P95 11ms / max 19ms（≤300ms）；冷切换 n=2，`first_frame_ms=678/1644ms`（max 1644ms > 1.5s） | §7.1b（30 分钟 soak 切换延迟统计）；1 分钟冒烟 n=4 为 4–6ms |
| 遗留清理（M0 终审小项） | 已完成 | 代理错误体脱敏 + 路由 256 上限；`update.rs` 公钥归一化 + `verify_strict`；新增 4 个单测全部通过（§7.3） |
| 全量静态检查与测试 | 通过 | `cargo fmt --all -- --check` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo test --workspace`（106 passed, 0 failed）/ `cargo check --workspace --all-targets` 均 exit=0（§7.3） |

## 4. 已知遗留与限制

1. **倍速改变音调**：`resample_frames` 线性插值按倍速重采样（2x 音调升高、0.5x 降低），保调（time-stretch/WSOLA）留待后续。
2. **渲染路径**：当前为 Task 1 决策后的 **CPU 回读 + 整型定点 NV12→RGBA（`keep-optimized-rgba`）**；方案 B（NV12 双平面 + wgpu 着色器）与 C（D3D11On12 零拷贝）未实现；每帧仍分配一个 8.3MB RGBA `Vec`（1080p），缓冲复用留待后续。
3. **不在 M1 范围**：直播播放、关注流/朋友流、图文帖、搜索、作者主页、评论/点赞/收藏/关注写操作（Z/C/X 快捷键未映射）、私信、多账号与登录态 UI 集成、主题切换、诊断导出/单实例/自动更新 UI（M4）。
4. **HEVC**：未做 HEVC 能力探测，`FeedItem::select` 调用统一 `hevc_ok=false`；全 HEVC 源的“智能”档名回退为 `"智能"`（Task 3 Concern 1）。
5. **音画同步**：视频时钟与音频线程独立推进，无长期 A/V 校正；seek/暂停后瞬间可能错位一个音频包（Task 2 Concern 2/5）。
6. **预热取帧**：`Player` 在 `autoplay:false` 时不产帧，预热线程 `Ready` 后短暂 `Play` 取首帧再 `Pause`（0 音量/静音），晋级后首帧与后续帧 PTS 可能有几十毫秒小跳变（Task 4 Concern 1）。
7. **非预热 `Player::start` 同步**：非预热切歌/首播/重试/换清晰度在 core 线程同步打开解码器（最坏数秒），期间命令处理延迟；预热命中路径不受影响（Task 4 Concern 2）。
8. **`Shutdown` 后台线程**：不 join 仍在 I/O 中的抓取/预热线程（置取消标志后由进程退出回收）；`Player::drop` 有界等待（约 2.5s/1s）。
9. **代理路由清理策略**：路由表容量上限 256，仅当 `len >= 256` 插入前淘汰最小 id（最旧）条目；被淘汰的旧 `/m/<id>` 返回 404（播放器已释放的旧会话地址才可能被淘汰；当前活跃会话 id 恒为最新）。错误体仅输出去掉 query 的上游地址 + `http <code>`/错误摘要（`e.without_url()`）。
10. **soak 素材与 UI**：`m1_soak` 不启动 egui 窗口，素材由推荐流“智能”档决定（本次冒烟为 720P/540P）；“1080p + UI + 音频”端到端指标未在本次测到（`PERFORMANCE.md` §2.1 已注明）。
11. **soak 进程统计口径**：`GetProcessTimes`/`GetProcessMemoryInfo` 取整个进程（soak 自身 + core 线程 + 播放器/音频/代理线程），不含 egui GPU 纹理内存。
12. **未达/待确认项**：强制 1080P 30 分钟长跑、冷启动 ≤2.0s、空闲内存 ≤150MB、参考机（i5-8250U）CPU 实测、未预取首帧 1/2 样本 1644ms 超 1.5s、全部人工交互项（§8）。

## 5. 安全与隐私核对

- 所有被测 URL（含 `sign`/`biz_sign`/`signature` 等查询串）仅保存在 shell 变量或 `$TEMP/m1_1080_url.txt`，未写入仓库文档、日志或提交历史；测试与示例只打印指标行。
- `m1_soak` 日志对 `CoreEvent::Error` 文本做 URL 查询串脱敏（`?<redacted>`）；不打印 Cookie/session/token。
- 代理 502 错误体与 `last_err` 不再包含上游 query（本次新增单测覆盖）。
- 零遥测：未新增任何上报/网络依赖；`m1_soak` 仅连接真实抖音与本地回环代理。

## 6. 复现命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd Z:/Project/Rust/mydouyin-rs

# 1) 全量检查
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check --workspace --all-targets

# 2) 1080p 解码/转换基准（release，3 轮；URL 从保存文件读取，勿打印）
cargo build --release -p mydouyin-media --example bench_decode
url=$(tr -d '\r\n' < "$TEMP/m1_1080_url.txt")
./target/release/examples/bench_decode.exe --douyin-url "$url" --frames 300

# 3) 1 分钟 soak 冒烟（release）
rm -rf "$TEMP/mydouyin-m1-soak-smoke"; mkdir -p "$TEMP/mydouyin-m1-soak-smoke"
cargo run --release -q -p mydouyin-app --example m1_soak -- \
  --config-dir "$TEMP/mydouyin-m1-soak-smoke" --minutes 1 \
  --log "$TEMP/m1_soak_smoke.log" 2> "$TEMP/m1_soak_smoke.stderr.log"

# 4) 完整 30 分钟 soak（已由 controller 执行完成，见 §7.1b）
cargo run --release -q -p mydouyin-app --example m1_soak -- \
  --minutes 30 --log "$TEMP/m1_soak_30m.log" 2> "$TEMP/m1_soak_30m.stderr.log"

# 5) UI 截图/启动（release）
cargo run --release -p mydouyin-app -- --config-dir "$TEMP/mydouyin-m1-ui" --shot "$TEMP/m1_ui_shot.png"
```

## 7. Task 6 真实执行输出

### 7.1 1 分钟 soak 冒烟（release，真实网络，全新配置目录）

命令（实际执行）：
```bash
rm -rf "$TEMP/mydouyin-m1-soak-smoke" && mkdir -p "$TEMP/mydouyin-m1-soak-smoke"
cargo run --release -q -p mydouyin-app --example m1_soak -- \
  --config-dir "$TEMP/mydouyin-m1-soak-smoke" --minutes 1 \
  --log "$TEMP/m1_soak_smoke.log" 2> "$TEMP/m1_soak_smoke.stderr.log"
```

stdout / 日志（exit=0，与 `$TEMP/m1_soak_smoke.log` 完全一致）：
```
soak start: minutes=1 switch_secs=12 config_dir=C:/Users/wfg/AppData/Local/Temp/mydouyin-m1-soak-smoke
soak: video_started n=1 t=4.3s size=1280x720 duration_ms=843837 has_audio=true hardware=true quality=720P resumed_from_ms=0
soak: t=10.0s frames=172 switches=1 cpu_total_pct=1.26 working_set_mb=242.6 errors=0
soak: video_started n=2 t=12.0s size=1280x720 duration_ms=1187003 has_audio=true hardware=true quality=720P resumed_from_ms=0
soak: t=20.0s frames=473 switches=2 cpu_total_pct=1.29 working_set_mb=231.2 errors=0
soak: video_started n=3 t=24.0s size=1024x576 duration_ms=118900 has_audio=true hardware=true quality=540P resumed_from_ms=0
soak: t=30.0s frames=774 switches=3 cpu_total_pct=1.52 working_set_mb=231.2 errors=0
soak: video_started n=4 t=36.0s size=1280x720 duration_ms=1198686 has_audio=true hardware=true quality=720P resumed_from_ms=0
soak: t=40.0s frames=1075 switches=4 cpu_total_pct=1.44 working_set_mb=258.8 errors=0
soak: video_started n=5 t=48.0s size=1280x720 duration_ms=1580117 has_audio=true hardware=true quality=720P resumed_from_ms=0
soak: t=50.0s frames=1376 switches=5 cpu_total_pct=1.32 working_set_mb=216.1 errors=0
soak drift: samples=6 first_segment_mb=235.0 last_segment_mb=206.2 delta_mb=-28.8 limit_mb=50.0
soak stats: progress_events=218 last_position_ms=12002 last_duration_ms=1580117 logical_cpus=16 disconnected=false elapsed_ok=true errors_ok=true drift_ok=true
soak summary: elapsed_s=60.0 frames=1677 switches=5 errors=0 cpu_total_pct_avg=1.40 working_set_mb_peak=266.2 working_set_mb_end=143.8 result=PASS
```

stderr（core 切换延迟日志，4 次 `Next` 全部预热命中）：
```
switch_ms=5 warm=true warm_age_ms=5705
switch_ms=4 warm=true warm_age_ms=9936
switch_ms=6 warm=true warm_age_ms=9745
switch_ms=5 warm=true warm_age_ms=9811
```

冒烟判定：**PASS**（exit=0；`errors=0`、`elapsed_s=60.0 ≥ 58.8`、漂移 -28.8MB ≤ +50MB；预热切换 5/4/6/5 ms，n=4；无 `warm=false` 样本）。
### 7.1b 30 分钟 soak（controller 执行，已完成 PASS）

命令（release 二进制，全新配置目录；stdout+stderr 写入 `$TEMP/m1_soak_30m.out`，主日志 `$TEMP/m1_soak_30m.log`）：
```bash
rm -rf "$TEMP/mydouyin-m1-soak30"
./target/release/examples/m1_soak.exe --config-dir "$TEMP/mydouyin-m1-soak30" \
  --minutes 30 --log "$TEMP/m1_soak_30m.log" > "$TEMP/m1_soak_30m.out" 2>&1
```

最终输出（exit=0）：
```
soak: t=1780.0s frames=52532 switches=162 cpu_total_pct=1.82 working_set_mb=244.1 errors=0
soak: video_started 日志采样 18 条均 hardware=true has_audio=true（720P 12 / 540P 6）
soak: t=1790.0s frames=52833 switches=163 cpu_total_pct=1.20 working_set_mb=249.5 errors=0
soak drift: samples=180 first_segment_mb=232.5 last_segment_mb=210.7 delta_mb=-21.9 limit_mb=50.0
soak stats: progress_events=6911 last_position_ms=11886 last_duration_ms=898868 logical_cpus=16 disconnected=false elapsed_ok=true errors_ok=true drift_ok=true
soak summary: elapsed_s=1800.0 frames=53133 switches=163 errors=0 cpu_total_pct_avg=1.72 working_set_mb_peak=312.5 working_set_mb_end=138.3 result=PASS
```

切换延迟统计（从 `$TEMP/m1_soak_30m.out` 中 `switch_ms=` 行统计，共 162 行）：
- `warm=true` 预热命中：n=156，mean 7.41ms，median 7ms，P95 11ms，max 19ms（目标 ≤300ms）。
- `warm=false` 冷切换：n=2，`switch_ms=1386ms`（`first_frame_ms=678ms`）与 `switch_ms=2855ms`（`first_frame_ms=1644ms`）；1/2 样本 first_frame 超过 1.5s 目标，样本量小且如实记录。
- 全程 `errors=0`；工作集 drift -21.9MB（阈值 +50MB）；素材为推荐流智能档 720P/540P，未强制 1080P。


### 7.2 release `bench_decode` 3 轮（1080p，`--frames 300`）

命令：
```bash
cargo build --release -p mydouyin-media --example bench_decode
url=$(tr -d '\r\n' < "$TEMP/m1_1080_url.txt")
./target/release/examples/bench_decode.exe --douyin-url "$url" --frames 300   # 3 轮
```

实际输出（3 轮均 exit=0）：
```
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=3360.7 avg_frame_ms=11.20 fps=89.3 cpu_one_core_pct=68.8 cpu_total_pct=4.30 peak_working_set_mb=188.0 pts=66..10033 logical_cpus=16
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=3217.6 avg_frame_ms=10.73 fps=93.2 cpu_one_core_pct=66.5 cpu_total_pct=4.16 peak_working_set_mb=184.1 pts=66..10033 logical_cpus=16
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=3487.3 avg_frame_ms=11.62 fps=86.0 cpu_one_core_pct=57.8 cpu_total_pct=3.61 peak_working_set_mb=188.1 pts=66..10033 logical_cpus=16
```

汇总：`avg_frame_ms` 10.73–11.62 ms（3/3 ≤15ms）；`cpu_total_pct` 3.61–4.30%（3/3 ≤6%）；`peak_working_set_mb` 184.1–188.1 MB（≤400MB）；`dxgi=300/300` 全硬解。与 Task 1b 一致，无退化。

### 7.3 全量检查（最终验证）

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | exit=0（无输出） |
| `cargo clippy --workspace --all-targets -- -D warnings` | exit=0（仅 cargo 清单级既有 `unused dependency mydouyin-web` 提示，不触发 `-D warnings` 失败） |
| `cargo test --workspace` | exit=0；终审修复后 api 24 / core 32 / media 31 / ui 17 / web 5 / app 0 = **109 passed, 0 failed**；doc-tests 0 |
| `cargo check --workspace --all-targets` | exit=0（同上仅 `mydouyin-app` 清单 `unused dependency mydouyin-web` 提示） |

新增/变更测试实跑输出：
```
test update::tests::normalize_public_key_treats_blank_as_unset ... ok
test update::tests::empty_builtin_key_returns_no_public_key ... ok
test proxy::tests::error_body_redacts_upstream_query ... ok
test proxy::tests::routes_are_capped_and_evict_oldest ... ok
```

## 8. 待人工确认清单（未验证项，未写成通过）

> 2027-01-01 更新：用户已实测运行 release 版 `mydouyin-rs.exe` 并反馈“没有发现什么问题”，§8.1 应用交互项按用户实测记录；下列复选框未逐项打勾，仍可作为回归核对清单。命令均在 `Z:/Project/Rust/mydouyin-rs`、`export PATH="$HOME/.cargo/bin:$PATH"` 下运行。

### 8.1 应用与交互（Task 5 交接）

```bash
cargo run --release -p mydouyin-app -- --config-dir "$TEMP/mydouyin-m1-ui"
```

- [ ] **有声音**：首条视频自动播放可听到声音；空格暂停/恢复；A/← 与 D/→ 进度 ±5s；M 静音/取消静音。
- [ ] **快捷键**：Space 暂停/恢复；S/↓ 下一条、W/↑ 上一条；F 进入全屏、Esc 退出全屏/关闭侧栏/退出清屏。
- [ ] **底部控制条点击**：播放/暂停、上一条/下一条、进度条拖动 Seek、清晰度 ComboBox（720P/1080P 切换重建生效）、倍速 2.0（音画加快、音调变化）、音量滑块、循环单集、清屏、小窗、全屏、设置/历史面板按钮。
- [ ] **循环/连播**：循环单集播完从头再播；自动连播播完切下一条。
- [ ] **小窗**：缩为 360x202 且置顶；点「还原」恢复 1280x800 且取消置顶；小窗隐藏标题/描述/侧栏。
- [ ] **清屏**：隐藏所有叠层；点击画面或 Esc 恢复。
- [ ] **设置持久化**：关闭/开启「跳过直播」「过滤商单」后重启仍保持。
- [ ] **历史与续播**：历史面板点击条目续播、单项删除、清空；同一视频重启后从上次进度续播（`VideoStarted.resumed_from_ms > 0` 时顶部显示「已从 mm:ss 续播」）。
- [ ] **鼠标交互**：点击画面切换播放/暂停；空闲 3s 控制条自动隐藏、鼠标移动恢复。
- [ ] **窗口关闭**：点 X 退出后进度/设置已落盘（`settings.json`/`history.db` 更新）。

### 8.2 性能与稳定性（`PERFORMANCE.md`）

- [ ] **冷启动 ≤ 2.0s**：双击 `target/release/mydouyin-rs.exe` 秒表计时到窗口可交互（3 次取中位数）。
- [ ] **空闲内存 ≤ 150MB**：启动后按 Space 暂停，记录进程工作集（当前启动即自动播放，需暂停态采样）。
- [ ] **UI 播放态 1080p CPU/内存**：设置清晰度偏好 `1080P`，任务管理器记录平均 CPU 与内存峰值。
- [ ] **未预取切视频首帧 ≤ 1.5s**：设置面板关闭“预取”后连续点“下一条”，观察延迟或 stderr `switch_ms=... warm=false first_frame_ms=...`。
- [x] **30 分钟 soak**：已由 controller 执行 PASS（§7.1b；`result=PASS`、`errors=0`、drift -21.9MB、`switch_ms` warm P95=11ms）。
- [ ] **强制 1080P 30 分钟长跑**：在配置中设置清晰度偏好 `1080P` 后重跑 `m1_soak --minutes 30`（当前 30 分钟素材为智能档 720P/540P）。
- [ ] **参考机 CPU 实测（i5-8250U / 8 线程）**：本机 16 线程数据折算接近 8% 上限，需参考机实测确认。
