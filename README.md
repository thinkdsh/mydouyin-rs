# mydouyin-rs

Rust 原生抖音 Windows 桌面客户端（Windows 优先、仅抖音单平台），目标是原生流畅、无信息流广告、低资源占用、零遥测。

- **技术路线**：egui/eframe + wgpu 原生 UI；Windows Media Foundation / D3D11 硬件解码；WebView2 仅用于登录与写操作签名页；不使用 FFmpeg / Electron / Tauri Web UI。
- **数据获取**：直接调用抖音 Web API（`a_bogus` 签名），点赞、收藏、关注、评论等写操作在 WebView2 页面内由抖音官方安全脚本签名后发出。
- **发布更新**：自研签名更新通道（Ed25519 签名清单 + SHA-256 + 可选增量补丁），GitHub Releases 与 Cloudflare R2 双源。
- **当前状态**：需求确认与项目骨架阶段，功能尚未实现。

## 文档

- [需求文档（PRD）](docs/requirements.md)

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
- 构建需要 Rust stable（MSVC 工具链）；当前骨架尚未在本机编译验证
