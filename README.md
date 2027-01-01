# mydouyin-rs

Rust 原生抖音 Windows 桌面客户端（Windows 优先、仅抖音单平台），目标是原生流畅、无信息流广告、低资源占用、零遥测。

- **技术路线**：egui/eframe + wgpu 原生 UI；Windows Media Foundation / D3D11 硬件解码；WebView2 仅用于登录与写操作签名页；不使用 FFmpeg / Electron / Tauri Web UI。
- **数据获取**：直接调用抖音 Web API（`a_bogus` 签名），点赞、收藏、关注、评论等写操作在 WebView2 页面内由抖音官方安全脚本签名后发出。
- **发布更新**：自研签名更新通道（Ed25519 签名清单 + SHA-256 + 可选增量补丁），GitHub Releases 与 Cloudflare R2 双源。
- **当前状态**：M0 基础设施、M1 观看 MVP 与 M2 账号与互动已实现。M2 包含：账号/多账号管理与 DPAPI 存储、Cookie 导入（JSON 数组 / Cookie-Editor 包装 / 原始 Cookie 头 / Copy as cURL）、WebView2 隐藏签名页与全局写闸门、点赞/收藏/关注（乐观更新与回滚）、评论列表/楼中楼/表情/评论赞、发评论与回复（@ 提及 `text_extra`、表情、选择/拖拽/粘贴图片 ≤10MB、ImageX 直传无 Cookie）、弹幕展示与发送、Passport/Captcha 可见页验证流程（`PassportVerifyJS` / 验证码状态+被扣留读取探测）与 Cookie 同步续期；写请求按参考实现分流（点赞/收藏/评论赞/弹幕发往 `www-hj.douyin.com`，关注/评论发布发往 `www.douyin.com`，写宿主登录 Cookie 由隐藏签名页 `prepare_write` 从 www host-only Cookie 复制）。证据见 `docs/spikes/m2-report.md`；M1 证据见 `docs/spikes/m1-report.md` 与 `PERFORMANCE.md`。（M2 真实账号写操作、真实验证流程触发、重启保持登录与抓包确认等真实链路项尚待人工确认，未写成通过，见 `docs/spikes/m2-report.md` §7；M1 完整 30 分钟强制 1080P soak、冷启动/空闲内存实测与部分人工交互项仍待人工确认，见 `docs/spikes/m1-report.md` §8 与 `PERFORMANCE.md` §4。）

## 文档

- [需求文档（PRD）](docs/requirements.md)
- [M0 验收报告](docs/spikes/m0-report.md)
- [M1 验收报告](docs/spikes/m1-report.md)
- [M2 验收报告](docs/spikes/m2-report.md)
- [M2 WebView2 写签名页探针记录](docs/spikes/m2-webprobe.md)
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
