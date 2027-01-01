# mydouyin-rs M0 验收报告

- 日期：2027-01-01（本报告中的“本轮复跑”为集成收口阶段现场执行）
- 环境：Windows 10/11 x64（MSVC），`rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.101.0 (6b5fa4792 2026-12-16)`；真实网络直连
- 范围：M0 基础设施（`a_bogus` 对拍、匿名推荐流读取、Media Foundation 硬解 1080p + WASAPI 音频、WebView2 登录与 DPAPI 存储、Ed25519 更新清单验签原型）
- 证据来源：本文件中的“本轮复跑”为集成收口时真实执行并记录的输出；其余引用 Task 1/3/4/5 报告及 `docs/spikes/http-profile.md` 的原始记录。所有日志均不含 Cookie / session / token 值。
- 需人工确认的两项最初统一标记为 **待人工确认**，未伪造任何输出；2027-01-01 已由用户在本机桌面实测完成并记录（第 2.3、3.3 节）。

## 0. 本地收口检查（与 CI 等价）

在 `Z:/Project/Rust/mydouyin-rs`、`export PATH="$HOME/.cargo/bin:$PATH"` 下执行：

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | exit=0（无输出） |
| `cargo clippy --workspace --all-targets -- -D warnings` | exit=0；仅剩既有骨架 `crates/app/Cargo.toml` 的 5 条 `unused dependency` manifest 告警（不触发 `-D warnings`） |
| `cargo test --workspace` | exit=0；api 13 passed / core 9 passed / media 1 passed，其余 0 passed，0 failed，doc-tests 0 |
| `cargo check --workspace --all-targets` | exit=0（同上仅有 `mydouyin-app` manifest 告警） |
| `cargo test -p mydouyin-api --lib matches_go_reference_vectors` × 30 次 | 30 passed / 0 failed（修复既有偶发失败测试后） |
| 直接重复执行 api 测试二进制 `matches_go_reference_vectors` × 300 次 | 300 passed / 0 failed |

> 既有偶发失败测试 `crates/api/src/sign/abogus/tests.rs::matches_go_reference_vectors` 已修复（仅修改测试解码/断言，不改生产算法）：`expand_noise` 在明文长度 % 3 == 2 且末字节（校验和）为 0 时会丢弃该 0 字节，测试解码器按字段声明的明文长度补回末尾 0，并移除“签名长度必须相等”的断言、改为解码后逐确定性字段与 Go 参考向量对拍。

## 1. 匿名推荐流（R1）

### 1.1 本轮复跑（全新空配置目录，触发匿名 ttwid 注册）

命令：

```bash
cfg="$TEMP/mydouyin-m0-report-cfg"; rm -rf "$cfg"; mkdir -p "$cfg"
MYDOUYIN_CONFIG_DIR="$cfg" cargo run -q -p mydouyin-api --example feed_probe -- --profile rustls-h2 --print-url
```

实际输出（exit=0；`$cfg/device.json` 已写入 174 字节匿名设备缓存；PLAY/BACKUP 签名查询串在此省略）：

```
profile=rustls-h2
http=200 bytes=183417
items=2 (ads filtered)
  id=7705745157437525302 author=单人卷 desc=顶尖杀手也难，遇上这样的雇主拿不到工资，还要挨骂
  id=7722064903360935545 author=奋斗影视 desc=这部电影艺术成分很高，回首再看仍旧经典。#武状元
PLAY_URL=https://www.douyin.com/aweme/v1/play/?video_id=v0d00fg10000dbo38d7og65phbokja30&line=0&file_id=...&sign=...&is_play_url=1&source=PackSourceEnum_FEED&biz_sign=...&aid=6383
BACKUP_URL=https://v26-web-prime.douyinvod.com/video/tos/cn/... (2 条 douyinvod 备份)
```

结论：全新环境下可完成匿名 `ttwid` 注册并拿到 `http=200` 的可播放推荐流，广告/非视频卡片已过滤（`items=2`），主地址命中 `aweme/v1/play` 规则并附 2 条备份源。本轮另外两次复跑（复用已缓存 ttwid）同样成功：`http=200 bytes=169965 items=2`、`http=200 bytes=199496 items=2`。

### 1.2 三档对比结论（`docs/spikes/http-profile.md`，Task 1）

- `rustls-h2` / `rustls-h1` / `native-h1` 三档共享缓存与各自全新空配置目录均成功：`http=200`、`items=2`、`exit=0`，无 403、无空响应、无验证头、无非 JSON。
- 决策：命中“任一档成功”分支，无需回退到隐藏签名页 `pageGet` 兜底；选定默认档位 **`selected=rustls-h2`**（`HttpProfile::RustlsH2`，探针与后续任务默认值）。

## 2. 1080p 硬解播放（R2）

### 2.1 本轮复跑：feed URL + 回环代理 `--decode-only 120`

先由 `feed_probe --profile rustls-h2 --print-url` 取回第一条推荐（`id=7716504616226361081 author=饺子WTF`，`video_id=v1e00fgi0000dcb8bdnog65g7c9qih50`），再执行：

```bash
url=$(cargo run -q -p mydouyin-api --example feed_probe -- --profile rustls-h2 --print-url | grep '^PLAY_URL=' | cut -d= -f2-)
cargo run -q -p mydouyin-media --example mf_egui_spike -- --douyin-url "$url" --decode-only 120
```

实际输出（exit=0，未使用降级，音频线程与 WASAPI shared 正常启动）：

```
decoder: 1920x1080 subtype=NV12 adapter="Intel(R) Iris(R) Xe Graphics"
audio thread started
audio: pcm 48000Hz 2ch 16bit -> WASAPI shared
decoded 120 frames (120 from DXGI surfaces) in 16736.8ms; pts 66..4033 ms; hardware_surface=true
frame0 stats: mean_luma=9.2 non_black_frac=0.077
audio: pcm bytes=56985112 packets=6392
```

对照 M0 出口口径：

- `decoder: 1920x1080`：满足 1080p 档；`(120 from DXGI surfaces)`、`hardware_surface=true`：硬件解码链路生效。
- 音频：`audio: pcm 48000Hz 2ch 16bit -> WASAPI shared`，无 `audio stopped` 错误；PCM 统计 56,985,112 字节 / 6,392 包。
- `frame0 stats: mean_luma=9.2 non_black_frac=0.077`：该条目开场为暗场/黑底标题画面，非黑帧比例低属视频内容本身。同一条目在下一节的窗口渲染（第 11 帧）截图中可见正常画面（`mean_luma=12.7`），且 Task 3 报告已对另一条 1080p 条目逐帧统计（0–3 帧黑场淡入，4–14 帧 `non_black` 升至 0.992）证明解码/回读链路正常。

### 2.2 窗口渲染佐证（非交互 `--shot`）

```bash
cargo run -q -p mydouyin-media --example mf_egui_spike -- --douyin-url "$url" --shot /tmp/md_1080_shot.png
```

实际输出：

```
audio thread started
audio: pcm 48000Hz 2ch 16bit -> WASAPI shared
screenshot saved: C:/Users/wfg/AppData/Local/Temp/md_1080_shot.png (960x540, mean_luma=12.7, non_black_frac=0.199, frames_shown=10)
```

已人工查看该 PNG：egui 窗口内渲染出视频画面（“《我不难过》完整版 李荣浩” 标题画面），顶栏显示 `frames: shown 11 / decoded 11 | 1920x1080 NV12 | Intel(R) Iris(R) Xe Graphics` 与 `playing`。

### 2.3 窗口播放人工确认（**已人工确认**，2027-01-01）

机器侧只能证明解码、DXGI 回读、egui 渲染、WASAPI 输出初始化与 PCM 持续写入无错误；以下项已由用户在本机桌面实测确认：

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd Z:/Project/Rust/mydouyin-rs
url=$(cargo run -q -p mydouyin-api --example feed_probe -- --profile rustls-h2 --print-url | grep '^PLAY_URL=' | cut -d= -f2-)
cargo run -p mydouyin-media --example mf_egui_spike -- --douyin-url "$url"
```

- 已确认：**能看到画面**（窗口持续播放、egui 面板 `frames: shown ... / decoded ...` 更新）——用户实测反馈“有画面”。
- 已确认：**能听到声音**（扬声器有可闻声音；机器侧本轮日志同时输出 `audio: pcm 48000Hz 2ch 16bit -> WASAPI shared` 且无 `audio stopped` 错误）——用户实测反馈“有声音”。
- 已确认：点击关闭按钮后进程正常退出（本轮日志 `EXIT=0`）。

本轮实测命令与日志（用户扫码/收听确认）：
```
audio thread started
audio: pcm 48000Hz 2ch 16bit -> WASAPI shared
EXIT=0
```

## 3. 扫码登录与 Cookie 保存（R3）

### 3.1 实跑可验证项：隐藏签名页探针 `--sign-page`

命令：

```bash
dir="$TEMP/mydouyin-m0-login-rerun"; rm -rf "$dir"; mkdir -p "$dir"
cargo run -q -p mydouyin-core --example login_probe -- --config-dir "$dir" --sign-page
```

实际输出（exit=0，15 秒内就绪）：

```
bdms_ready=true glue_ready=true raw={"bdms":"object","glue":"function","acrawler":"object"}
```

目录内容：仅 `$dir/webview2`（WebView2 运行时数据目录），`--sign-page` 不写 `cookies.json`/`accounts.json`。同时验证了隐藏 0x0 窗口 + WebView2 控制器创建、`navigate`、`execute_script`、`document.write` 注入 douyin.com 源页、窗口销毁与进程正常退出。

### 3.2 实跑可验证项：无登录文件时 `--check`

```bash
cargo run -q -p mydouyin-core --example login_probe -- --config-dir "$dir" --check
```

实际输出（exit=1，无 panic、无敏感输出）：

```
error: read cookies.json: io: 系统找不到指定的文件。 (os error 2)
```

### 3.3 真实扫码登录、DPAPI 保存与重启读回（**已人工确认**，2027-01-01）

以下步骤已由用户在本机桌面配合手机抖音扫码完成实测：

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd Z:/Project/Rust/mydouyin-rs
dir="$TEMP/mydouyin-m0-login"; mkdir -p "$dir"

# 1) 弹出可见登录窗（800x900，标题 "mydouyin-rs 登录"），手机扫码确认登录
cargo run -p mydouyin-core --example login_probe -- --config-dir "$dir"
# 实测输出（exit=0）：uid=<非空> nickname=<非空> cookie_names=[...] sessionid_len=32；
#   仅打印 Cookie 名称与 sessionid 长度，未打印任何 Cookie/session 值；
#   目录内生成 DPAPI 加密的 cookies.json 与 accounts.json。

# 2) 重启后 DPAPI 读回校验
cargo run -p mydouyin-core --example login_probe -- --config-dir "$dir" --check
# 实测输出（exit=0）：ok uid=<同上> cookies=58 sessionid_len=32

# 3) 明文泄漏检查（针对本项目写入的 DPAPI 文件）
grep -a sessionid "$dir/cookies.json"; echo "exit=$?"
# 实测结果：cookies.json 与 accounts.json 均 0 匹配（exit=1）

# 4) 可选：关闭登录窗应立即以 error: login failed: window closed 退出；不扫码 180s 超时输出 error: login failed: timeout
```

说明：`cookies.json`/`accounts.json` 由 `secure::write_private` 经 DPAPI（`CryptProtectData`）加密写入，实测密文不含 `sessionid` 明文（`grep -a` 0 匹配）。不要把 `$dir/webview2/` 运行时目录（Chromium 自有 SQLite Cookie 库）误判为本项目明文落盘。

## 4. 伪造更新清单被拒绝（R4）

### 4.1 本轮复跑：端到端签名 / 验签 / 篡改 / 错钥

临时目录 `tmp="$TEMP/mydouyin-m0-update-rerun"`，输入清单 `version=0.1.0`、`notes="M0 test"`、1 个文件条目（`sha256=aaaa...`、`urls=["https://example.invalid/pkg.zip"]`）。

1. `keygen "$tmp/dev.key"`（exit=0）：

```
public_key_b64=zYkejR5MrIYrwEB+pVxHMbvWAYz/iJvBXaCrEQnEBWo=
note: dev-only key written to C:/Users/wfg/AppData/Local/Temp/mydouyin-m0-update-rerun/dev.key; production release keys must be generated in CI
```

（`private_key_b64=` 同时输出到 stdout，仅开发演示用；生产发布私钥必须在 CI 用 CSPRNG 生成并离线保管。）

2. `sign "$tmp/dev.key" manifest.json update-windows-x64.json`（exit=0），生成 Ed25519 信封：

```json
{
  "payload": "eyJ2ZXJzaW9uIjoiMC4xLjAiLCJub3RlcyI6Ik0wIHRlc3QiLCJmaWxlcyI6eyJteWRvdXlpbi1ycy0wLjEuMC13aW5kb3dzLXg2NC56aXAiOnsic2hhMjU2IjoiYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYSIsInVybHMiOlsiaHR0cHM6Ly9leGFtcGxlLmludmFsaWQvcGtnLnppcCJdfX19",
  "signature": "oeT7eMA74EoSttaKxcoG/TQbOBnAK1I80uPAnFZ2UcouKfYTvkusygfy8VmRE+xLffBY7MCGesK1r8dFY79sCg=="
}
```

3. 正确公钥 `verify`（exit=0）：

```
OK version=0.1.0 files=1
```

4. 真实字节篡改与错钥验证（全部拒绝且 exit=1）：

| 场景 | 实际篡改 | 输出 | 退出码 |
| --- | --- | --- | --- |
| A. 翻转 payload 首字符（`eyJ2...` → `fyJ2...`，base64 等长） | `perl -pi -e 's/("payload": ")(.)/$1 . ($2 eq "e" ? "f" : "e")/e'` | `verify failed: manifest signature rejected` | **1** |
| B. 翻转 signature 首字符（`oeT7...` → `AeT7...`，base64 等长） | `perl -pi -e 's/("signature": ")(.)/$1 . ($2 eq "A" ? "B" : "A")/e'` | `verify failed: manifest signature rejected` | **1** |
| C. 错误公钥（重新 keygen 得到 `n0aJSErzZXZg6pzIDyP+sFk1PzgwI0hGzFEf5nsnOe4=`） | `verify "$PUB2" update-windows-x64.json` | `verify failed: manifest signature rejected` | **1** |

> 注：原 Task 5 计划中的 `sed 's/0.1.0/0.1.1/'` 对已签名信封是文本空操作（payload 为 base64，信封中不含明文 `0.1.0`）。本轮复跑确认 `cmp` 两份文件完全相同（`sed_noop_identical=true`），随后用正确公钥 `verify` 仍返回 `OK version=0.1.0 files=1`、exit=0。因此“伪造清单被拒绝”的证据以上表 A/B/C 的真实字节/密钥篡改输出为准。

### 4.2 单元测试（`cargo test -p mydouyin-core update`）

```
running 6 tests
test update::tests::dev_build_without_pubkey_does_not_update ... ok
test update::tests::rejects_malformed_inputs ... ok
test update::tests::sha256_matches_known_vector_and_file_check ... ok
test update::tests::rejects_tampered_payload ... ok
test update::tests::sign_and_verify_roundtrip ... ok
test update::tests::rejects_tampered_signature_and_wrong_key ... ok

test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.05s
```

开发构建未嵌入 `MYDOUYIN_UPDATE_PUBKEY` 时 `verify_for_build` 返回 `NoPublicKey`（不更新），由 `dev_build_without_pubkey_does_not_update` 覆盖。

## 5. 已知遗留（如实记录）

1. **RGB32 输出回落到 NV12**：`MfDecoder::open_url` 优先请求 `MFVideoFormat_RGB32`，实际 Intel Xe 驱动仅接受 `MFVideoFormat_NV12`（本轮 `decoder:` 行 `subtype=NV12` 即为回落结果），随后 CPU 完成 NV12→RGBA 色彩转换。功能正确，后续可在 M1 评估 BGRA/零拷贝路径。
2. **CPU 回读写路径**：当前播放链路为 DXGI 表面 → D3D11 staging 纹理 → CPU `Map` 回读 → RGBA 上屏；跨 API 零拷贝共享纹理（D3D11→wgpu/D3D12）留待 M1，未包含在 M0。
3. **性能基准尚未建立**：实时播放时的 CPU / 内存 / 帧耗时未做正式基准测试；`--decode-only` 的耗时受并发 reader（视频/音频/统计）与网络波动影响，仅作功能验收，不代表性能指标。
4. **签名页仅验证就绪**：`--sign-page` 只验证隐藏签名页中 `bdms`/`_SdkGlueInit`/`byted_acrawler` 脚本就绪（`bdms_ready=true glue_ready=true`），尚未实现任何写操作（点赞/收藏/关注/评论）的签名调用与闸门（FR-INT-02/03，转 M1）。
5. **未进入 M0 的功能**：商业推广过滤开关（FR-FEED-02 后半）、多清晰度/智能档选择（FR-PLAY-02）、预取（FR-PLAY-05）、写操作签名页封装与交互。
6. **其他原型级限制**（非 M0 出口阻塞项）：代理路由表不回收；登录窗口不支持缩放重排；登录窗口与隐藏探针共享进程级静态窗口状态、不支持并发多 WebView；`keygen` 输出开发私钥到 stdout（仅限本地演示）。
7. **人工确认项已完成**：真实扫码登录 + 重启 `--check` + `cookies.json` 明文 `grep`（第 3.3 节，2027-01-01）；可闻声音与交互式窗口播放/关闭（第 2.3 节，2027-01-01）。

## 6. M0 出口对照

| PRD §8 M0 出口标准 | 状态 | 证据 |
| --- | --- | --- |
| 能匿名刷出推荐流 | 已验证 | 第 1 节（本轮复跑 `http=200 items=2 exit=0`）+ `docs/spikes/http-profile.md` 三档矩阵 |
| 能播放一条视频 1080p 硬解 | 已验证（含人工确认） | 第 2 节（`1920x1080`、`120 from DXGI surfaces`、`hardware_surface=true`、`--shot` 截图）；第 2.3 节实测确认画面/声音/正常退出 |
| 能扫码登录并保存 Cookie | 已验证（含人工确认） | 第 3.1/3.2 节实跑；第 3.3 节实测扫码登录成功、`--check` 读回 ok、密文无 `sessionid` 明文 |
| 伪造更新清单能被拒绝 | 已验证 | 第 4 节（真实载荷/签名字节篡改与错钥均 `manifest signature rejected`、exit=1；6 个单元测试通过） |
| 约束：不引入 FFmpeg/Node/Electron；写操作不直连；DPAPI 加密无明文；代理仅 127.0.0.1；日志不泄露 Cookie；CI 全量验证 | 满足 | `.github/workflows/ci.yml`、第 0 节本地收口检查、第 3.3 节密文明文核验（0 匹配） |
