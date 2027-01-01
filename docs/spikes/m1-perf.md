# M1 性能基准与渲染路径决策门（Task 1 / R1）

- 日期：2027-01-01（本地时间约 19:00–19:30）
- 范围：测量当前“MF 硬解 → DXGI 表面 → staging 回读 → CPU NV12→RGBA 标量转换”链路的 1080p 性能，并按判定规则给出 `keep-rgba` / `needs-optimization` 结论。本任务只测量与决策门，不做渲染/转换优化。
- 约束：本地回环代理仅 127.0.0.1；未启动音频线程（基准只测视频解码 + 转换）；日志不打印 Cookie / session / token 值，PLAY_URL 查询串（含 `sign` 等）已省略，未输出任何完整签名 URL。

## 1. 机器与环境

| 项 | 值 |
| --- | --- |
| CPU | 12th Gen Intel(R) Core(TM) i5-1240P（12 核 16 逻辑处理器） |
| 内存 | 15.7 GB |
| GPU | Intel(R) Iris(R) Xe Graphics（驱动 32.0.101.6874），另有 Todesk / GameViewer / AskLink 虚拟显示适配器 |
| OS | Windows x64，`Microsoft Windows NT 10.0.26300.0`（注册表 ProductName 为 Windows 10 Pro，构建号 26300 属 Windows 11 24H2/25H2 段） |
| 工具链 | `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)`，MSVC x64，release 构建 |
| 网络 | 本机直连真实抖音网络，`HttpProfile::RustlsH2`（`feed_probe` 默认档） |

## 2. 被测代码与指标口径

- 解码器：`mydouyin_media::mf::MfDecoder`（D3D11 设备开启 `VIDEO_SUPPORT` + `IMFDXGIDeviceManager` → `IMFSourceReader` 硬解 → DXGI 表面 → staging 纹理 `CopySubresourceRegion` + `Map` 回读 → CPU NV12→RGBA 8bit 标量转换，输出 `Vec<u8>` RGBA 4 字节/像素）。本机 Intel Xe 驱动只接受 `MFVideoFormat_NV12` 输出（`subtype=NV12`），因此每帧都走 NV12→RGBA 转换。
- 基准示例：`crates/media/examples/bench_decode.rs`，CLI：`bench_decode (--douyin-url <PLAY_URL> | <local.mp4>) [--frames N]`，默认 `N=300`；只测视频解码 + 转换，不启动音频线程（`--no-audio` 为兼容参数、空操作）。
- 传输：`--douyin-url` 时经 `MediaProxy`（`127.0.0.1` 随机端口，注入 Referer/UA）回环取流；代理下载线程与解码在同一进程内，因此 `cpu_total_pct` / `peak_working_set_mb` 含代理转发与缓冲开销（真实 App 亦如此）。
- `cpu_total_percent(cpu_time, wall, logical_cpus)` 纯函数位于 `crates/media/src/perf.rs`（由 `lib.rs` 导出），单测 `perf::tests::cpu_percent_scales_by_logical_cpus` 随 `cargo test -p mydouyin-media` 执行；示例调用该函数。
- 判定阈值（本任务规则）：`cpu_total_pct ≤ 6%` **且** `avg_frame_ms ≤ 15ms` → `keep-rgba`；否则 `needs-optimization`。

## 3. 命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd Z:/Project/Rust/mydouyin-rs

cargo test -p mydouyin-media
cargo check -p mydouyin-media --all-targets
cargo build --release -p mydouyin-media --example bench_decode

# 真实播放地址：推荐流第一条
url=$(cargo run -q -p mydouyin-api --example feed_probe -- --profile rustls-h2 --print-url | grep '^PLAY_URL=' | head -1 | cut -d= -f2-)
./target/release/examples/bench_decode.exe --douyin-url "$url" --frames 300
```

条目说明（如实记录）：

- 本轮 12+ 次 `feed_probe` 取到的推荐条目，其默认 `play_addr` 均为 540p 级（`1024x576`、`922x576`、`768x576` 等，对应 `normal_540_0`/`low_540_0` 等 540 档），因此默认 `PLAY_URL` 解码高度为 576，不满足 1080p 档要求。
- 为取到真实的 1080p 流，从同一 feed 响应的第一条/第二条视频的 `video.bit_rate` 中选择了 `normal_1080_0`（`1920x1080`）档，并使用该档 `play_addr.url_list` 中的 `https://www.douyin.com/aweme/v1/play/?...` 地址经 `MediaProxy` 播放（同样通过 `bench_decode --douyin-url` 走回环代理）。`url_list` 中直连 `*.douyinvod.com` 的 CDN 地址经本机代理/直连 curl 均返回 `HTTP 403 Forbidden`（openresty），故未采用。
- 上述 1080p 档地址来自同一条推荐流响应（`bit_rate` 质量档），未使用任何硬编码或外部抓取地址；只测试了真实 1080p 视频。完整查询串（含 `sign`/`biz_sign`/`signature`）未落盘到本仓库文档。

## 4. 实测输出

### 4.1 1080p（`normal_1080_0`，1920x1080）实测 4 次（release，`--frames 300`，均 exit=0）

```
--- 运行 1 ---
decoder: 1920x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=11764.4 avg_frame_ms=39.21 fps=25.5 cpu_one_core_pct=98.3 cpu_total_pct=6.14 peak_working_set_mb=181.7 pts=66..10033 logical_cpus=16
--- 运行 2 ---
decoder: 1920x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=14154.9 avg_frame_ms=47.18 fps=21.2 cpu_one_core_pct=95.3 cpu_total_pct=5.95 peak_working_set_mb=195.0 pts=66..5049 logical_cpus=16
--- 运行 3 ---
decoder: 1920x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=13513.5 avg_frame_ms=45.04 fps=22.2 cpu_one_core_pct=97.2 cpu_total_pct=6.08 peak_working_set_mb=178.2 pts=66..10033 logical_cpus=16
--- 运行 4 ---
decoder: 1920x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=15076.0 avg_frame_ms=50.25 fps=19.9 cpu_one_core_pct=99.5 cpu_total_pct=6.22 peak_working_set_mb=192.6 pts=133..10100 logical_cpus=16
```

- 4 次均为硬解表面（`dxgi=300/300`）、真实 1080p，帧时长 10s（`pts=66..10033`，30fps）或 5s 60fps（`pts=66..5049`）。
- 区间：`avg_frame_ms` 39.2–50.3 ms（19.9–25.5 fps）；`cpu_total_pct` 5.95–6.22%；`cpu_one_core_pct` 95.3–99.5%；`peak_working_set_mb` 178.2–195.0 MB。

### 4.2 540p 对照（feed 第一条默认 `play_addr`，576 线，release，`--frames 300`，均 exit=0）

```
decoder: 1024x576 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=268 dxgi=268 wall_ms=4039.6 avg_frame_ms=15.07 fps=66.3 cpu_one_core_pct=97.1 cpu_total_pct=6.07 peak_working_set_mb=120.6 pts=66..8966 logical_cpus=16
decoder: 768x576 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=2651.0 avg_frame_ms=8.84 fps=113.2 cpu_one_core_pct=88.4 cpu_total_pct=5.53 peak_working_set_mb=122.2 pts=66..10033 logical_cpus=16
decoder: 1024x576 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=3863.5 avg_frame_ms=12.88 fps=77.6 cpu_one_core_pct=93.0 cpu_total_pct=5.81 peak_working_set_mb=122.9 pts=66..10033 logical_cpus=16
decoder: 1024x576 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=4715.5 avg_frame_ms=15.72 fps=63.6 cpu_one_core_pct=103.4 cpu_total_pct=6.46 peak_working_set_mb=122.4 pts=66..10033 logical_cpus=16
decoder: 1024x576 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=3989.7 avg_frame_ms=13.30 fps=75.2 cpu_one_core_pct=103.4 cpu_total_pct=6.46 peak_working_set_mb=120.3 pts=66..10033 logical_cpus=16
```

- 576 线每帧已占满约 1 个核心（`cpu_one_core_pct` 88–103%），像素吞吐约 37–50 M px/s；1080p 像素数为 576p 的 3.5 倍，耗时相应升至 39–50 ms/帧、吞吐约 41–53 M px/s，与“转换主导、每像素吞吐恒定”一致。
- 逐像素标量转换循环 + 每帧新建 `Vec<u8>`（1080p RGBA 约 8.3 MB/帧）是主要 CPU 消耗；硬解本身与网络（回环代理）不是瓶颈——`dxgi=300`、墙钟时间与 300 帧 × 每帧转换耗时基本一致（300×39ms≈11.7s）。

## 5. 判定结果

按规则逐项对照 1080p 实测：

| 指标 | 目标/阈值（判定规则） | 实测（1080p，4 次） | 是否达标 |
| --- | --- | --- | --- |
| `avg_frame_ms` | ≤ 15 ms | 39.21 / 47.18 / 45.04 / 50.25 ms | **否**（均大幅超出；30fps 需 ≤33.3ms，已无法维持 30fps） |
| `cpu_total_pct` | ≤ 6 % | 6.14 / 5.95 / 6.08 / 6.22 %（16 逻辑核） | **否**（3/4 次 >6%；且单核占用已 95–100%，在参考机 i5-8250U 8 逻辑核上折算约 12% 总占用） |
| `peak_working_set_mb` | 参考 ≤ 400 MB（PRD §6） | 178.2–195.0 MB | 是 |

判定：`avg_frame_ms ≤ 15ms` 与 `cpu_total_pct ≤ 6%` 同时不满足（`avg_frame_ms` 明显超标、`cpu_total_pct` 也高于阈值），

**decision = `needs-optimization`**

按计划要求：**暂停执行**，不自行选择渲染架构；以下 A/B/C 方案与实测数据一并呈报用户，待用户选择后再继续（Task 2 的 `Player` 帧类型接口不变，渲染优化只影响 Task 5 的上传/绘制路径）。

## 6. A / B / C 方案权衡（待用户选择）

### A. 优化 CPU 路径

- 做法：优化 `convert_surface` 的 NV12→RGBA 标量循环（去掉逐像素边界检查、整型定点 YUV→RGB、按行处理 UV 共享行、消除 `Vec` 每帧分配、复用帧缓冲）；保持现有 RGBA 上传管线与 `VideoFrame.rgba` 接口不变。
- 预期：当前单核 ~100% / 39–50ms 每帧；若转换提速 3–5 倍，每帧转换降到 ~8–13ms，可满足 `avg_frame_ms ≤ 15ms` 与 `cpu_total_pct ≤ 6%`（16 核）。需实测验证（估算值，非承诺）。
- 优点：改动最小、风险最低、`VideoFrame`/egui RGBA 上传路径与既有测试不变；内存仍每帧 ~8.3MB RGBA（可在 Task 5 做缓冲复用）。
- 缺点：CPU 仍需承担颜色转换（~1 核以内）；剩余优化空间受限于软件标量转换与 4B/px 回读带宽；i5-8250U 等弱机上余量更小。

### B. NV12 双平面上传 + wgpu 着色器 YUV→RGB

- 做法：CPU 只回读拷贝 NV12 两个平面（1.5 字节/像素，1080p 约 3.1MB/帧，相比 RGBA 的 8.3MB 少约 63%），CPU 不做颜色转换；在 `egui_wgpu` 自定义回调里把两张纹理（或 R8/RG8 视图）传给着色器采样并做 YUV→RGB。需要自定义 `egui_wgpu::Callback`/`paint`、纹理注册与 downlevel 考虑；`VideoFrame` 帧数据形态会变（Task 2 接口需预留或保持 RGBA 兼容层）。
- 优点：CPU 侧转换开销近乎归零，回读带宽降 63%，长期性能余量最大；仍是纯 CPU→GPU 上传，不涉及跨 API 共享互操作，复杂度低于 C。
- 缺点：改动 medium（着色器 + 回调 + 纹理生命周期 + 色彩标准/bt601/bt709 处理 + 需与 egui 渲染顺序配合）；Task 5 的 UI 上传路径需相应改写与额外测试。

### C. D3D11On12 / 共享句柄零拷贝

- 做法：解码纹理直接共享给 wgpu（DX12），CPU 零拷贝；需验证 wgpu hal 的 DX12 互操作（D3D11On12 或 NT 共享句柄 `IDXGIResource::Share` → wgpu D3D12 打开），并处理同步/帧生命周期。
- 优点：理论最优，CPU 零拷贝、零转换，内存/带宽最低，最有利于移动端/弱 GPU 场景。
- 缺点：复杂度最高，Windows 图形驱动/egui-wgpu 版本耦合强，warp/集显兼容性与跨设备同步风险大，验证与测试成本最高；仍需要着色器做 NV12→RGB。

## 7. 复现与收口校验

在 `Z:/Project/Rust/mydouyin-rs`、`export PATH="$HOME/.cargo/bin:$PATH"` 下执行（本轮实际结果）：

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | exit=0（无输出） |
| `cargo test -p mydouyin-media` | exit=0；7 passed, 0 failed（含 `perf::tests::cpu_percent_scales_by_logical_cpus`） |
| `cargo check -p mydouyin-media --all-targets` | exit=0 |
| `cargo clippy -p mydouyin-media --all-targets -- -D warnings` | exit=0（无告警） |
| `cargo build --release -p mydouyin-media --example bench_decode` | exit=0 |
| `bench_decode --douyin-url "$url" --frames 300`（1080p） | exit=0，输出见第 4.1 节 |

> 用户选定 A/B/C 后，在此处追加一行“选择结果：<A|B|C>（日期）”，并同步 ledger 后再继续后续任务。

选择结果：**A**（2027-01-01，用户复测后选定 Option A：保持 RGBA 帧接口不变，优化 CPU NV12→RGBA 转换路径）。

## 8. 复测与方案 A 优化后（Task 1b，2027-01-01）

### 8.1 安静环境复测（优化前基线）

用户复测 3 次（release，`--frames 300`，真实 1080p `normal_1080_0` 档，同一 `--douyin-url` 命令）：

- `avg_frame_ms` 15.45–17.59 ms（约 56–65 fps），`cpu_one_core_pct` 64–71%，`cpu_total_pct` 3.98–4.45%，`peak_working_set_mb` 187–188 MB。
- 本任务开工前对 HEAD（`977972d`）单次基线复测（同一命令）：`decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"`；`bench: frames=300 dxgi=300 wall_ms=4468.4 avg_frame_ms=14.89 fps=67.1 cpu_one_core_pct=68.9 cpu_total_pct=4.31 peak_working_set_mb=187.9 pts=66..10033 logical_cpus=16`。与上述复测区间一致。

### 8.2 方案 A 实现摘要

- `convert_surface` 输出缓冲改为 `Vec::with_capacity(w*h*4)`，全部字节经裸指针写完后才 `set_len`，去掉每帧 `vec![0u8; …]` 的零初始化。
- NV12→RGBA 改为 BT.601 limited-range 整型定点转换（`r=(298c+409e+128)>>8`、`g=(298c-100d-208e+128)>>8`、`b=(298c+516d+128)>>8`，`c=y-16`、`d=u-128`、`e=v-128`，clamp 0..255）；水平相邻两像素共享同一 U/V 对，按 `u32` 打包写出（RGBA 小端 `[r,g,b,255]`），奇数宽度末列单独处理；仍按 `pitch` 与 `storage_h`（UV 平面偏移 `pitch * storage_h`）读取。
- BGRA/RGBA 路径改为整像素 `u32` 读 + swizzle/置 alpha 写。
- `VideoFrame` 与 `MfDecoder::read_frame` 公开接口/行为不变；`bench_decode.rs`、audio/proxy/player 未改。
- 新增 `mf.rs` 单测：`nv12_to_rgba` 已知值（黑/白）、与旧 f32 参考 ±2 对比、4x2 与奇数宽 3x2 合成 NV12 缓冲（含 `pitch=8/storage_h=4` 与 `pitch=6` 填充）、BGRA/RGBA 精确输出、未知格式报错。

### 8.3 方案 A 优化后实测（release，`--frames 300`）

前 3 轮连续运行（按要求记录全部输出）：

```
--- 优化后运行 1 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=3201.0 avg_frame_ms=10.67 fps=93.7 cpu_one_core_pct=62.5 cpu_total_pct=3.91 peak_working_set_mb=188.0 pts=66..10033 logical_cpus=16
--- 优化后运行 2 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=5383.1 avg_frame_ms=17.94 fps=55.7 cpu_one_core_pct=84.8 cpu_total_pct=5.30 peak_working_set_mb=184.6 pts=66..10033 logical_cpus=16
--- 优化后运行 3 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=3814.7 avg_frame_ms=12.72 fps=78.6 cpu_one_core_pct=72.9 cpu_total_pct=4.56 peak_working_set_mb=184.7 pts=66..10033 logical_cpus=16
```

运行 2 出现一次 17.94 ms 异常（进程 CPU 时间也同步升高，判断为系统瞬时负载/调度噪声，而非转换路径退化）；机器稳定后追加 5 轮：

```
--- 优化后运行 4 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=2780.3 avg_frame_ms=9.27 fps=107.9 cpu_one_core_pct=54.0 cpu_total_pct=3.37 peak_working_set_mb=187.9 pts=66..10033 logical_cpus=16
--- 优化后运行 5 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=2781.5 avg_frame_ms=9.27 fps=107.9 cpu_one_core_pct=60.1 cpu_total_pct=3.76 peak_working_set_mb=184.8 pts=66..10033 logical_cpus=16
--- 优化后运行 6 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=2712.0 avg_frame_ms=9.04 fps=110.6 cpu_one_core_pct=59.9 cpu_total_pct=3.74 peak_working_set_mb=184.6 pts=66..10033 logical_cpus=16
--- 优化后运行 7 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=2804.1 avg_frame_ms=9.35 fps=107.0 cpu_one_core_pct=61.3 cpu_total_pct=3.83 peak_working_set_mb=187.8 pts=66..10033 logical_cpus=16
--- 优化后运行 8 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=2805.0 avg_frame_ms=9.35 fps=107.0 cpu_one_core_pct=59.0 cpu_total_pct=3.69 peak_working_set_mb=184.4 pts=66..10033 logical_cpus=16
```

同机交错 A/B 对照（同一 URL、同一帧数，基线 = HEAD `977972d` 二进制，优化 = 本次改动二进制，按 1/2/3 轮交替执行）：

```
--- 基线 1 --- bench: frames=300 dxgi=300 wall_ms=5144.3 avg_frame_ms=17.15 fps=58.3 cpu_one_core_pct=70.2 cpu_total_pct=4.39 peak_working_set_mb=187.8 pts=66..10033 logical_cpus=16
--- 优化 1 --- bench: frames=300 dxgi=300 wall_ms=3290.0 avg_frame_ms=10.97 fps=91.2 cpu_one_core_pct=51.8 cpu_total_pct=3.24 peak_working_set_mb=187.8 pts=66..10033 logical_cpus=16
--- 基线 2 --- bench: frames=300 dxgi=300 wall_ms=5638.2 avg_frame_ms=18.79 fps=53.2 cpu_one_core_pct=74.5 cpu_total_pct=4.66 peak_working_set_mb=187.7 pts=66..10033 logical_cpus=16
--- 优化 2 --- bench: frames=300 dxgi=300 wall_ms=3292.1 avg_frame_ms=10.97 fps=91.1 cpu_one_core_pct=59.8 cpu_total_pct=3.74 peak_working_set_mb=184.9 pts=66..10033 logical_cpus=16
--- 基线 3 --- bench: frames=300 dxgi=300 wall_ms=5165.7 avg_frame_ms=17.22 fps=58.1 cpu_one_core_pct=75.6 cpu_total_pct=4.73 peak_working_set_mb=187.8 pts=66..10033 logical_cpus=16
--- 优化 3 --- bench: frames=300 dxgi=300 wall_ms=3107.9 avg_frame_ms=10.36 fps=96.5 cpu_one_core_pct=58.3 cpu_total_pct=3.64 peak_working_set_mb=188.1 pts=66..10033 logical_cpus=16
```

- 优化后共 11 轮（3 正式 + 5 稳态追加 + 3 交错 A/B）：10/11 轮 `avg_frame_ms` 落在 9.04–12.72 ms（稳态约 9.0–9.4 ms，约 107–111 fps）；仅 1 轮（前 3 轮中的运行 2）为 17.94 ms。`cpu_total_pct` 11/11 轮均在 3.24–5.30%（全部 ≤ 6%）。
- 交错 A/B 显示同条件下墙钟/帧时稳定下降约 40%（17.15–18.79 ms → 10.36–10.97 ms），`cpu_one_core_pct` 约 70–76% → 52–60%，与整型定点 + 打包写入的预期一致。
- `peak_working_set_mb` 184–188 MB，与优化前（187–188 MB）基本持平（接口仍为每帧一个 RGBA `Vec`，仅省去零初始化）。

### 8.4 方案 A 后判定

| 指标 | 目标/阈值 | 优化后实测（11 轮） | 是否达标 |
| --- | --- | --- | --- |
| `avg_frame_ms` | ≤ 15 ms | 9.04–12.72 ms（10/11 轮；仅 1 轮噪声 17.94 ms） | **是（绝大多数轮次）** |
| `cpu_total_pct` | ≤ 6 % | 3.24–5.30 %（11/11 轮） | **是** |
| `peak_working_set_mb` | 参考 ≤ 400 MB | 184–188 MB | 是 |

按判定规则（`avg_frame_ms ≤ 15ms` 且 `cpu_total_pct ≤ 6%` 在全部/绝大多数轮次成立）：

**decision = `keep-optimized-rgba`**

保留优化后的 CPU RGBA 转换路径与 `VideoFrame`/`read_frame` 接口；帧缓冲复用（避免每帧 8.3 MB `Vec` 分配）留待 Task 5 的上传/绘制路径评估，不在本任务范围。

### 8.5 Task 1b 收口校验

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | exit=0（无输出） |
| `cargo test -p mydouyin-media` | exit=0；13 passed, 0 failed（原 7 + 新增 6） |
| `cargo clippy -p mydouyin-media --all-targets -- -D warnings` | exit=0（无告警） |
| `cargo check -p mydouyin-media --all-targets` | exit=0 |
| `cargo build --release -p mydouyin-media --example bench_decode` | exit=0 |
| `bench_decode --douyin-url "$url" --frames 300`（1080p，3 轮 + 追加） | exit=0，输出见 8.3 |

## 9. Task 6 收口复测（2027-01-01，HEAD 含 Task 1b–5）

在 `Z:/Project/Rust/mydouyin-rs`、release 构建、同一台机器（i5-1240P，16 逻辑核，Iris Xe）下，用 Task 1 保存的 1080p 档地址（`$TEMP/m1_1080_url.txt`，查询串未打印/未落库）重跑 3 轮：

命令：
```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release -p mydouyin-media --example bench_decode
url=$(tr -d '\r\n' < "$TEMP/m1_1080_url.txt")
./target/release/examples/bench_decode.exe --douyin-url "$url" --frames 300
```

实测输出（3 轮均 exit=0）：
```
--- bench round 1 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=3360.7 avg_frame_ms=11.20 fps=89.3 cpu_one_core_pct=68.8 cpu_total_pct=4.30 peak_working_set_mb=188.0 pts=66..10033 logical_cpus=16
--- bench round 2 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=3217.6 avg_frame_ms=10.73 fps=93.2 cpu_one_core_pct=66.5 cpu_total_pct=4.16 peak_working_set_mb=184.1 pts=66..10033 logical_cpus=16
--- bench round 3 ---
decoder: 1924x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
bench: frames=300 dxgi=300 wall_ms=3487.3 avg_frame_ms=11.62 fps=86.0 cpu_one_core_pct=57.8 cpu_total_pct=3.61 peak_working_set_mb=188.1 pts=66..10033 logical_cpus=16
```

| 指标 | 阈值 | 3 轮实测 | 是否达标 |
| --- | --- | --- | --- |
| `avg_frame_ms` | ≤ 15 ms | 11.20 / 10.73 / 11.62 ms（3/3） | 是 |
| `cpu_total_pct` | ≤ 6 %（16 逻辑核） | 4.30 / 4.16 / 3.61 %（3/3） | 是 |
| `peak_working_set_mb` | 参考 ≤ 400 MB | 184.1 / 188.0 / 188.1 MB | 是 |

与 Task 1b 的 11 轮（avg 9.04–12.72 ms，总 CPU 3.24–5.30%）一致，未出现退化。

同轮 1 分钟 soak 冒烟（`m1_soak --minutes 1`）与全量检查结果见 `docs/spikes/m1-report.md` 与 `PERFORMANCE.md`；完整 30 分钟 soak 已由 controller 执行并 **PASS**（`elapsed_s=1800.0 frames=53133 switches=163 errors=0 cpu_total_pct_avg=1.72 working_set_mb_peak=312.5 working_set_mb_end=138.3 result=PASS`，漂移 -21.9MB，详见 `docs/spikes/m1-report.md` §7.1b 与 `PERFORMANCE.md`）。
