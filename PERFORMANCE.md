# mydouyin-rs 性能实测（PERFORMANCE）

- 最近更新：2027-01-02（M2 收口 Task 10 + M2 终审修复轮；补充 M2 Task 9 异步打开后的冒烟/冷切换观察、M1 遗留修复状态与强制 1080P/关闭预取 soak 的精确配置流程）
- 说明：本文件只记录**本机真实执行**得到的数值；未执行的测量项一律标注 `待执行`/`待人工确认`，不填估算值。详细日志与命令证据见 `docs/spikes/m1-report.md`、`docs/spikes/m1-perf.md`、`docs/spikes/m2-report.md`。

## 1. 参考机与构建环境

| 项 | 值 |
| --- | --- |
| CPU | 12th Gen Intel(R) Core(TM) i5-1240P（12 核 16 逻辑处理器） |
| 内存 | 15.7 GB |
| GPU | Intel(R) Iris(R) Xe Graphics（驱动 32.0.101.6874） |
| OS | Windows x64（NT 10.0.26300，Windows 11 24H2/25H2 段） |
| 工具链 | `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)`，MSVC x64 |
| 构建 | release（`lto = "thin"`, `opt-level = 3`, `codegen-units = 1`, `strip = true`） |
| 网络 | 本机直连真实抖音网络，`HttpProfile::RustlsH2`，媒体经本地回环代理（127.0.0.1） |
| 渲染路径 | `keep-optimized-rgba`（Task 1b 选定方案 A：MF 硬解 → DXGI staging 回读 → 整型定点 NV12→RGBA CPU 转换 → egui RGBA 上传） |

> NFR 目标出自 `docs/requirements.md` §6；参考机为 i5-8250U / 8GB / 8 线程级；本机为 i5-1240P / 16 逻辑线程，故 CPU 总占用按逻辑核数折算，不能直接等同参考机实测。

## 2. 指标实测表

| 指标 | NFR 目标（PRD §6） | 本机实测（2027-01-01） | 证据 / 命令 | 是否达标 |
| --- | --- | --- | --- | --- |
| 冷启动（双击 → 主界面可交互） | ≤ 2.0s（不含首次创建 WebView2 登录页） | **未测（待人工确认）**。可参考的程序侧时间：全新配置目录 release `m1_soak` 中 `CoreHandle::spawn` → 首个 `VideoStarted` = **4.3s**（含匿名 ttwid 注册、推荐流拉取、打开解码器、首帧解码，无 UI）；UI 壳窗口创建早于首帧，但“可交互”时刻未用秒表/打点记录 | `docs/spikes/m1-report.md` §7.1；人工命令见 §4 | 待人工确认 |
| 空闲内存（未播放/暂停时工作集） | ≤ 150 MB | **未测（待人工确认）**。当前应用启动即自动播放（`CoreHandle::spawn` 自动拉流起播），无可观测的“未播放/暂停”空闲态；需在暂停态或后续打点采样 | 人工命令见 §4 | 待人工确认 |
| 1080p 硬解工作集峰值 | ≤ 400 MB | `bench_decode`（1080p `1924x1080` 硬解 + 转换 + 回环代理，无音频/UI）：**184.1–188.1 MB**（Task 6 3 轮：188.0 / 184.1 / 188.1 MB；Task 1b 11 轮：184–188 MB）。`m1_soak` 1 分钟冒烟峰值：M1 Task 6 **266.2 MB**；M2 Task 9（异步打开后）**233.7 MB**、M2 Task 10 **233.2 MB**（结束 114.2 MB）。30 分钟 soak（core + 音频 + 预热，素材 720P/540P，无 UI）峰值 **312.5 MB**、结束释放后 138.3 MB | `docs/spikes/m1-perf.md` §4/§8.3/§9；`docs/spikes/m1-report.md` §7.1/§7.1b；`docs/spikes/m2-report.md` §3.3 | 已测路径达标（1080p 素材 + UI 同跑峰值仍待人工确认） |
| 1080p30 H.264 硬解平均 CPU 占用 | ≤ 8%（参考机 i5-8250U 及以上） | `bench_decode` 1080p（`--frames 300`）：Task 6 3 轮 `cpu_total_pct` = **4.30 / 4.16 / 3.61%**（单核 68.8 / 66.5 / 57.8%，16 逻辑核）；Task 1b 11 轮 = 3.24–5.30%。按单核占用折算 8 线程参考机约 7.2–8.6%（换算值，**未在 i5-8250U 实测**）。`m1_soak` 1 分钟（无 UI，含音频/网络，720P/540P）：M1 Task 6 `cpu_total_pct_avg` = **1.40%**；M2 Task 9 **1.47%**；M2 Task 10 **1.18%** | `docs/spikes/m1-perf.md` §8.3/§9；`docs/spikes/m1-report.md` §7.1；`docs/spikes/m2-report.md` §3.3 | 本机达标；参考机实测待确认；UI 播放态 CPU 未单独测量（待人工/后续打点） |
| 1080p30 连续播放 30 分钟无掉帧/卡顿/花屏/崩溃 | 30 分钟稳定 | 30 分钟连续刷流 soak **PASS**：`elapsed_s=1800.0 frames=53133 switches=163 errors=0 cpu_total_pct_avg=1.72 working_set_mb_peak=312.5 working_set_mb_end=138.3 result=PASS`，漂移 `delta=-21.9MB`（阈值 +50MB）；日志 18 条 `video_started` 均 `hardware=true has_audio=true`（720P 12 / 540P 6，智能档）。注意：本次素材为智能档 720P/540P，**未强制 1080P**；“1080p 硬解连续 30 分钟”本身仅由 1080p 基准 300 帧（10s）覆盖，仍待人工/后续强制 1080P 长跑 | `docs/spikes/m1-report.md` §7.1/§7.1b | 30 分钟连续刷流稳定：PASS；强制 1080P 30 分钟：待确认 |
| 已预取切视频首帧延迟 | ≤ 300 ms | 30 分钟 soak 预热命中样本 **n=156**：`switch_ms` mean **7.41 ms**、median 7 ms、P95 **11 ms**、max **19 ms**（另 1 分钟冒烟 n=4 为 4–6 ms）。M2 Task 9 1 分钟冒烟暖切换 `switch_ms=5~7ms`；M2 Task 10 1 分钟冒烟 4 次暖切换 `switch_ms=5/6/5/7ms`（均 `warm=true`） | `docs/spikes/m1-report.md` §7.1/§7.1b；`docs/spikes/m2-report.md` §3.3 | 达标（远低于 300ms） |
| 未预取切视频首帧延迟 | ≤ 1.5 s（20Mbps 网络） | 30 分钟 soak 冷切换样本 **n=2**：`switch_ms=1386/2855ms`，`first_frame_ms=678/1644ms`（mean 1161ms，max **1644ms > 1500ms**）；样本不足且 1/2 样本超标。M2 Task 9 补充冒烟（`prefetch=false` 全新配置目录、27s、`--switch-secs 8`）：冷切换 n=4，`switch_ms=1024~1301ms`、`first_frame_ms=529~621ms`（打开在后台线程完成，core 无长时间阻塞）；仍为短冒烟小样本，**未正式复测** | `docs/spikes/m1-report.md` §7.1b；`docs/spikes/m2-report.md` §3.3 | 历史 30 分钟样本未稳定达标；M2 冒烟小样本改善但**正式复测待人工确认** |
| 安装包体积 | ≤ 25 MB | 未产出安装包（M1 不含打包）；`target/release/mydouyin-rs.exe` 约 22.4 MB（Task 5 实测 22,364,672 字节） | Task 5 报告 / `mydouyin-rs.exe` 大小 | 未测（M4 打包范围） |
| 连续 2 小时混合操作稳定 | 无崩溃、无内存持续增长 | **待执行（M4 范围；M1 仅 30 分钟推荐流 soak）** | — | 待执行 |

### 2.1 说明与口径

- `bench_decode` 只测“MF 硬解 → DXGI 回读 → NV12→RGBA 转换”并含进程内回环代理下载，不启动音频线程与 egui 窗口，因此 CPU/工作集不含 UI 渲染与音频。
- `m1_soak` 运行 `CoreHandle`（core 编排 + 预热 Player + 当前 Player + 回环代理 + 音频线程）但不创建 egui 窗口，素材为推荐流默认“智能”档（1 分钟与 30 分钟均为 720P/540P），不是 UI 播放态也不是强制 1080p。
- 因此“1080p + 音频 + 完整 UI 渲染”的端到端 CPU/内存指标仍待人工实测。`m1_soak` **没有 `--quality` 参数**，强制 1080P 长跑需先在同一 `--config-dir` 写 `settings.json`（`{"quality":"1080P"}`，与 UI 共用设置），下文 §3/§4 给出精确命令；本表未将其写成达标。
- 所用 1080p 测试地址来自 feed 响应的 `normal_1080_0` 档（Task 1 起即如此），完整签名查询串未写入仓库/日志。

### 2.2 M1 遗留修复状态（M2 Task 9，commit `3d02e15` + `376ef8e`）

| 项 | 状态 | 说明 / 证据 |
| --- | --- | --- |
| 非预热播放器异步打开（`Player::start` 不阻塞 core） | 已实现并有真实冒烟 | `OpenGeneration`/`PendingOpen` 后台 `mydouyin-open` 线程，过期/取消结果丢弃且旧播放器 off-core stop/drop；打开中切清晰度按新档重启（纯状态测试 `open_generation_discards_stale_and_cancels_on_next`、`quality_change_during_pending_open_cancels_and_restarts_with_new_quality`）；Task 9 1 分钟冒烟首条冷起播 `t=3.6s`；Task 10 冒烟 `t=4.2s`（均为 `hardware=true`）；`prefetch=false` 冷切换冒烟 `first_frame_ms=529~621ms` |
| HEVC 硬件解码能力探测 | 已实现 | `crates/media/src/codec.rs` 用 `MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, HARDWARE\|SORTANDFILTER, MFVideoFormat_HEVC 作为 pInputType, ...)` + `OnceLock` 缓存，失败/非 Windows 安全返回 false、不 panic；清晰度选择按探测结果传 `hevc_ok`；单测 `hevc_probe_is_callable_and_cached_without_panic`；实机 `video_started` 均 `hardware=true` |
| 预热音频错误非致命 | 已修复 | `warm_event_is_fatal` 仅致命错误丢弃预热槽；测试 `warm_audio_error_does_not_discard_prefetch_slot` |
| 进度持久化节流（暂停/结束不再 250ms 周期写库） | 已修复 | `progress_should_persist`（仅播放中、位置变化且距上次保存 ≥2s）；测试 `progress_persistence_only_while_playing_and_position_changed` |
| Prev 队首不拉流 / 过滤与自动连播重评 / 抓取中不误判耗尽 | 已修复 | `next_prev_action`、`after_queue_change` 重评、`check_exhausted` 在飞守卫；测试 `prev_at_head_does_not_fetch_feed` |
| 音频错误前缀去重 | 已修复 | `audio_error_message`；`media` 测试 `audio_error_prefix_is_not_duplicated` |
| 音量滑块拖动中不刷命令 / 面板或模态打开时控制条不被隐藏 | 已修复 | `slider_should_commit`、`overlay_should_hide`；UI 测试 `volume_slider_only_commits_on_drag_stop_or_direct_change`、`overlay_idle_hide_is_blocked_by_panels_and_modals` |
| Task 8 弹幕验证回填循环 | 已修复 | 仅在验证后读取成功才回填（`read_verify_danmaku_backfill`/`read_done_danmaku_backfill`）；测试 `danmaku_verify_backfill_waits_for_verified_success_not_window_close` |
| 强制 1080P 30 分钟长跑 | 待人工确认 | 现有 30 分钟 soak 为智能档 720P/540P（见 §4 第 5 项） |
| UI 播放态 1080p CPU/工作集、参考机 CPU、冷启动、空闲内存、2 小时混合操作 | 待人工确认 | 见 §4；本文件不填估算值 |

## 3. 复现命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd Z:/Project/Rust/mydouyin-rs

# 1080p 解码/转换基准（release，3 轮）
cargo build --release -p mydouyin-media --example bench_decode
url=$(tr -d '\r\n' < "$TEMP/m1_1080_url.txt")   # Task 1 保存的 1080p 档地址，勿打印
./target/release/examples/bench_decode.exe --douyin-url "$url" --frames 300

# 1 分钟 soak 冒烟（release）
rm -rf "$TEMP/mydouyin-m1-soak-smoke"; mkdir -p "$TEMP/mydouyin-m1-soak-smoke"
cargo run --release -q -p mydouyin-app --example m1_soak -- \
  --config-dir "$TEMP/mydouyin-m1-soak-smoke" --minutes 1 --log "$TEMP/m1_soak_smoke.log"
# 切换延迟统计来自 core 写入 stderr 的 switch_ms 行（可重定向 stderr 收集）

# 完整 30 分钟 soak（已执行，2027-01-01，result=PASS；使用 release 二进制 + 全新配置目录）
rm -rf "$TEMP/mydouyin-m1-soak30"
./target/release/examples/m1_soak.exe --config-dir "$TEMP/mydouyin-m1-soak30" \
  --minutes 30 --log "$TEMP/m1_soak_30m.log" > "$TEMP/m1_soak_30m.out" 2>&1
tail -3 "$TEMP/m1_soak_30m.out"   # soak summary + EXIT=0

# M2 Task 9/10 1 分钟冒烟（release，全新配置目录；2027-01-02 Task 10 结果：PASS）
cargo build --release -p mydouyin-app --example m1_soak
rm -rf "$TEMP/mydouyin-m2-soak-smoke" && mkdir -p "$TEMP/mydouyin-m2-soak-smoke"
./target/release/examples/m1_soak.exe --config-dir "$TEMP/mydouyin-m2-soak-smoke" \
  --minutes 1 --log "$TEMP/m2_soak_smoke.log"
# Task 10 实测：elapsed_s=60.0 frames=1618 switches=5 errors=0 cpu_total_pct_avg=1.18
#   working_set_mb_peak=233.2 working_set_mb_end=114.2 result=PASS
#   首条冷起播 t=4.2s hardware=true；暖切换 switch_ms=5/6/5/7ms；drift delta=-32.9MB

# Task 9 冷切换补充冒烟（prefetch=false，全新配置目录，27s，--switch-secs 8；2027-01-02）
rm -rf "$TEMP/mydouyin-m2-cold-switch" && mkdir -p "$TEMP/mydouyin-m2-cold-switch"
# m1_soak 与 UI 共用 --config-dir/settings.json；先写入关闭预取（无需改代码/无命令行开关）
printf '{"prefetch":false}' > "$TEMP/mydouyin-m2-cold-switch/settings.json"
./target/release/examples/m1_soak.exe --config-dir "$TEMP/mydouyin-m2-cold-switch" \
  --minutes 1 --switch-secs 8
# 实测（Task 9 报告，stopped at 27s）：elapsed_s=27.0 frames=603 switches=4 errors=0 result=PASS；
#   冷切换 switch_ms=1024~1301 warm=false first_frame_ms=529~621

# 强制 1080P 30 分钟长跑（m1_soak 没有 --quality：先写同目录 settings.json）
rm -rf "$TEMP/mydouyin-m2-soak-1080p" && mkdir -p "$TEMP/mydouyin-m2-soak-1080p"
printf '{"quality":"1080P"}' > "$TEMP/mydouyin-m2-soak-1080p/settings.json"
./target/release/examples/m1_soak.exe --config-dir "$TEMP/mydouyin-m2-soak-1080p" \
  --minutes 30 --log "$TEMP/m2_soak_1080p.log"
# 期望 result=PASS 且 video_started 行 quality=1080P（素材无 1080P 档时会回落，需如实记录实际档位）
```

## 4. 待人工确认清单（未验证项，不写成通过）

1. **冷启动 ≤ 2.0s**：双击 `target/release/mydouyin-rs.exe`（或 `cargo run --release -p mydouyin-app`）同时秒表计时到窗口可操作（点击/空白键有响应）为止；重复 3 次取中位数。
2. **空闲内存 ≤ 150 MB**：启动后暂停播放（Space），在任务管理器/`Get-Process mydouyin-rs | Select-Object WorkingSet64` 记录工作集；M1 当前启动即自动播放，暂停态采样由人工执行。
3. **UI 播放态 1080p CPU 与工作集**：设置清晰度偏好 `1080P`，任务管理器观察平均 CPU 与内存峰值（与上表 `bench_decode`/`m1_soak` 口径区分）。
4. **未预取切视频首帧**：设置面板关闭“预取”（或如 §3 在配置目录写 `settings.json` `{"prefetch":false}` 后跑 `m1_soak --switch-secs 8`），连续点“下一条”，感受/记录首帧延迟（或查看 stderr `switch_ms=... warm=false first_frame_ms=...`）。M2 Task 9 短冒烟观测到 `first_frame_ms=529~621ms`（n=4）但样本有限，仍需按此人工复测确认。
5. **30 分钟连续刷流稳定性**：已由 controller 执行完成并 PASS（statistics 见 §2 与 `docs/spikes/m1-report.md` §7.1b）；仍待人工补测 **强制 1080P 30 分钟**：`m1_soak` 无 `--quality`，按 §3 在全新 `--config-dir` 写 `settings.json` `{"quality":"1080P"}` 后运行 `--minutes 30`（UI 同样读取该目录 settings.json）。
6. **完整 UI 交互验收**（有声、点击控件、全屏/小窗、历史续播跨重启等）见 `docs/spikes/m1-report.md` §8 的 `待人工确认` 清单。
7. **M2 新增待人工确认项**（真实账号写操作、Cookie 导入/多账号、重启保持登录、验证流程、抓包确认、Cookie 同步等）见 `docs/spikes/m2-report.md` §7；其中 UI 播放态 1080p CPU/内存与强制 1080P 长跑仍列本文件待确认，M2 改动（含终审修复轮的验证抓取/写宿主修复）未改变播放性能路径，也未提供这些指标的实测数据。
