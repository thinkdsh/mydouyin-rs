# mydouyin-rs

Rust 原生抖音 Windows 桌面客户端（Windows 优先、仅抖音单平台），目标是原生流畅、无信息流广告、低资源占用、零遥测。

- **技术路线**：egui/eframe + wgpu 原生 UI；Windows Media Foundation / D3D11 硬件解码；WebView2 仅用于登录与写操作签名页；不使用 FFmpeg / Electron / Tauri Web UI。
- **数据获取**：直接调用抖音 Web API（`a_bogus` 签名），点赞、收藏、关注、评论等写操作在 WebView2 页面内由抖音官方安全脚本签名后发出。
- **发布更新**：自研签名更新通道（Ed25519 签名清单 + SHA-256 + 可选增量补丁），GitHub Releases 与 Cloudflare R2 双源。
- **当前状态**：M0 基础设施与 M1 观看 MVP 已完成（匿名推荐流连续播放、清晰度/倍速/快捷键/全屏/小窗/清屏/缩放、跳过直播、商单过滤开关、观看历史与续播、代理容灾、预取）；性能与验收证据见 `docs/spikes/m1-report.md` 与 `PERFORMANCE.md`。（M1 完整 30 分钟 soak、冷启动/空闲内存实测与部分人工交互项尚待人工确认，未写成通过，见 `docs/spikes/m1-report.md` §8 与 `PERFORMANCE.md` §4。）

## 文档

- [需求文档（PRD）](docs/requirements.md)
- [M0 验收报告](docs/spikes/m0-report.md)
- [M1 验收报告](docs/spikes/m1-report.md)
- [性能实测（PERFORMANCE）](PERFORMANCE.md)
- [M1 性能基准与渲染路径决策](docs/spikes/m1-perf.md)
- [HTTP Profile Spike](docs/spikes/http-profile.md)

## 工程结构

```
crates/
  app/    mydouyin-app：可执行入口、窗口、单实例、恢复参数、自动更新编排
  ui/     mydouyin-ui：egui 界面、播放器叠加层、评论区、私信、直播、设置
  core/   mydouyin-core：领域模型、业务服务、账号状态、SQLite 存储、日志诊断
  api/    mydouyin-api：抖音 HTTP 客户端、a_bogus 签名、Cookie/guard/device、接口解析、IM
  media/  mydouyin-media：Media Foundation + D3D11 播放内核、本地回环媒体代理
  web/    mydouyin-web：WebView2 封装、登录页、隐藏签名页、验证页、Cookie 桥接
```

## 环境要求（目标运行环境）

- Windows 10 19045+ 或 Windows 11 x64
- Microsoft Edge WebView2 Runtime（Windows 11 自带；Windows 10 需安装 Evergreen Runtime）
- 构建需要 Rust stable（MSVC 工具链）；已在 Windows x64 MSVC 本机验证构建与测试（见 `docs/spikes/m0-report.md`）
