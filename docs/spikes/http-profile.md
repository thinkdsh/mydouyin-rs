# HTTP Profile Spike（Task 1：匿名 ttwid + 推荐流读取）

- 日期：2027-01-01（本地时间约 17:43–17:44）
- 环境：Windows 10/11 x64 (MSVC)，Rust stable / cargo 1.101.0，真实网络从本机直连
- 请求：`GET https://www.douyin.com/aweme/v1/web/tab/feed/?<BASE_QUERY>&verifyFp=...&fp=...&count=10&...&msToken=...&a_bogus=...`
  - UA = 固定 Chrome 130.0.0.0（`client::UA`）
  - Referer = `https://www.douyin.com/`
  - Cookie = `ttwid=<匿名注册值>`（仅打印计数与结果，未输出 cookie / session 值）
- 匿名 ttwid：首次运行时 POST `https://ttwid.bytedance.com/ttwid/union/register/`，从响应 `Set-Cookie` 解析 `ttwid` 并缓存到 `MYDOUYIN_CONFIG_DIR/device.json`（默认 `%TEMP%/mydouyin-rs-dev`）。

## 三档配置矩阵（共享已缓存 ttwid，逐档执行）

命令（仓库根目录）：

```bash
cargo run -p mydouyin-api --example feed_probe -- --profile rustls-h2 --print-url
cargo run -p mydouyin-api --example feed_probe -- --profile rustls-h1 --print-url
cargo run -p mydouyin-api --example feed_probe -- --profile native-h1 --print-url
```

### 1. `rustls-h2`（rustls + HTTP/2，默认）

```
profile=rustls-h2
http=200 bytes=212566
items=2 (ads filtered)
  id=7718349620212259450 author=龙宝(百分百电竞三角洲) desc=#三角洲行动 #百分百电竞 #三角洲护航 天才护
  id=7721015849414348051 author=乐迪电影 desc=最疯狂的游戏《国民问答》 答对，国家帮你实现一切
PLAY_URL=https://www.douyin.com/aweme/v1/play/?video_id=v2700fgi0000dcehbpnog65g9egvrfrg&line=0&file_id=...&sign=...&is_play_url=1&source=PackSourceEnum_FEED&biz_sign=...&aid=6383
BACKUP_URL=https://v26-web-prime.douyinvod.com/video/tos/cn/tos-cn-ve-15c000-ce/... (2 条 douyinvod 备份)
```

结果：成功。`http=200`、`items=2`、`PLAY_URL` 为 `https://www.douyin.com/aweme/v1/play/?...`（主地址规则命中 `aweme/v1/play`），退出码 0。

### 2. `rustls-h1`（rustls + HTTP/1.1）

```
profile=rustls-h1
http=200 bytes=217881
items=2 (ads filtered)
  id=7723616445250276662 author=央视新闻 desc=小羊，很快就该你值班了！愿2027年，日子美美满
  id=7724942085782129962 author=国乒速评 desc=校长收养了一位天才少年
PLAY_URL=https://www.douyin.com/aweme/v1/play/?video_id=v0d00fg10000dcnso7fog65g0au1h4cg&line=0&file_id=...&sign=...&is_play_url=1&source=PackSourceEnum_FEED&biz_sign=...&aid=6383
BACKUP_URL=https://v26-web-prime.douyinvod.com/video/tos/cn/tos-cn-ve-15/... (2 条 douyinvod 备份)
```

结果：成功。`http=200`、`items=2`、`PLAY_URL=https://...`，退出码 0。

### 3. `native-h1`（native-tls/SChannel + HTTP/1.1）

```
profile=native-h1
http=200 bytes=208505
items=2 (ads filtered)
  id=7723599879750110518 author=咪 desc=《恶人堆里小团宠》纯享版 谁能想到，三大凶徒买的
  id=7722665907486608674 author=大b哥 desc=流浪汉模拟器返厂了#主机单机 #游戏日常
PLAY_URL=https://www.douyin.com/aweme/v1/play/?video_id=v0d00fg10000dcnrj57og65iu2nu3p60&line=0&file_id=...&sign=...&is_play_url=1&source=PackSourceEnum_FEED&biz_sign=...&aid=6383
BACKUP_URL=https://v26-web-prime.douyinvod.com/video/tos/cn/tos-cn-ve-15/... (2 条 douyinvod 备份)
```

结果：成功。`http=200`、`items=2`、`PLAY_URL=https://...`，退出码 0。

（注：每次请求的推荐流内容不同，故三档返回的视频 id 不同；均为 200 + 可播放主/备地址。）

## 匿名 ttwid 注册回归（每档使用全新空配置目录）

为确认三档 TLS 栈都能完成匿名 ttwid 注册（而非仅复用上一步缓存），对每档使用独立
`MYDOUYIN_CONFIG_DIR` 重跑 `feed_probe --profile <p>`：

| profile | 结果首行 | items | device.json 已写入 | exit |
| --- | --- | --- | --- | --- |
| rustls-h2 | `profile=rustls-h2` / `http=200 bytes=210837` | 2 | yes | 0 |
| rustls-h1 | `profile=rustls-h1` / `http=200 bytes=217367` | 2 | yes | 0 |
| native-h1 | `profile=native-h1` / `http=200 bytes=222849` | 2 | yes | 0 |

三档均能完成 ttwid 注册、缓存并拿到可解析的推荐流；无 403、无空响应、无验证头、无非 JSON。

## 说明

- 响应中 `aweme_list` 除可播放视频外还含广告/非视频卡片，`parse_feed` 过滤 `is_ads=true`
  以及缺少 `video.play_addr.url_list` 的条目，因此 `items=2` 为过滤后的可播放条目数。
- 所有日志无 cookie / session 值输出（探针只打印 item 元数据、播放地址与错误摘要）。

## 决策

- 三档全部成功，命中“若任一档成功”分支：无需回退到 Task 4 隐藏签名页 `pageGet` 兜底，继续后续任务。
- 选定默认档位：`selected=rustls-h2`（`HttpProfile::RustlsH2`：rustls + HTTP/2，`feed_probe` 与
  `HttpProfile::parse` 的默认值，Task 3 命令默认参数即可直接使用）。
