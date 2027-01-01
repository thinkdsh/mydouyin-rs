# M2 WebView2 写签名页探针记录（Task 2 / R1）

- 日期：2027-01-01（本地时间）
- 环境：Windows 10/11 x64 (MSVC)，`cargo 1.101.0`，真实网络直连抖音
- 范围：验证 `WritePageHost`（隐藏 0x0 WebView2 签名页宿主）的 `prepare_write`、`eval_js` 桥、`page_get`、`cookies`/`write_cookies` 与闲置 10s 自动重建；不执行任何真实写操作（点赞/收藏/关注/评论/弹幕均未调用）。
- 安全约定：探针不打印 Cookie 值、session、token 或签名 query；输出仅含步骤结果、字节数、错误类型与 Cookie 名称:长度。

## 1. 命令

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd Z:/Project/Rust/mydouyin-rs

# 1) 全新匿名 profile 目录
cargo run -p mydouyin-web --example write_page_probe -- \
  --user-data-dir "$TEMP/mydouyin-m2-webprobe" --cookies --page-get --idle-test

# 2) 已有 M0 登录 profile 目录（只读探测：不传 --cookies，不写 Cookie）
cargo run -p mydouyin-web --example write_page_probe -- \
  --user-data-dir "$TEMP/mydouyin-m0-login/webview2" --page-get --idle-test
```

## 2. 实测输出

### 2.1 全新匿名目录 `%TEMP%/mydouyin-m2-webprobe`（exit=0，约 31.5s）

```
write_page_host=started
prepare_write=err kind=unavailable msg=抖音网页不可用：签名页未就绪
cookies_read count=26 names_and_lengths=[hevc_supported:4,enter_pc_once:1,s_v_web_id:52,UIFID_TEMP:224,gfkadpd:9,bd_ticket_guard_core_version:8,my_rd:1,dy_sheight:4,home_can_add_dy_2_desktop:7,odin_tt:160,dy_swidth:4,passport_csrf_token_default:32,bd_ticket_guide_tool:1,fpk2:32,__ac_signature:47,stream_recommend_feed_params:327,__ac_nonce:21,passport_csrf_token:32,bd_ticket_guard_consumer_version:14,fpk1:88,UIFID:384,IsDouyinActive:5,ttwid:127,bd_ticket_guard_did:32,bd_ticket_guard_regenerate_keys_time:19,probe_ck:6]
cookie_roundtrip=ok
cookie_replace=ok
page_get err kind=unavailable msg=抖音网页不可用：签名页未就绪
idle_rebuild=err prepare kind=unavailable msg=抖音网页不可用：签名页未就绪
```

结论（如实记录）：
- `prepare_write=err`：匿名 profile 下完整页会定义 `ucSecureConsumerSDK`，其 `getStatus().state` 实测为 `"skipped"`（非 `"ready"`），不满足就绪条件 `(!ucSecureConsumerSDK || state==='ready')`；轻量 `READ_SIGN_PAGE_HTML` 也只有 bdms、无 `DTraitSDK`。因此匿名目录按严格条件保持不可用，未伪造 `prepare_write=ok`，符合预审裁定（T2：匿名目录可不如实就绪 → 记录并改用已有登录目录只读验证）。
- `cookie_roundtrip=ok`、`cookie_replace=ok`：`write_cookies` 删除同名旧 Cookie 后 `AddOrUpdateCookie`，可读回 `probe_ck`（只打印名称与长度 6）；同名覆盖后仅保留一条新值，无 HttpOnly 重复残留。
- 因宿主未就绪，`page_get`/`idle_rebuild` 返回 `unavailable`。

### 2.2 已有 M0 登录目录 `%TEMP%/mydouyin-m0-login/webview2`（只读，exit=0，约 27.4s）

```
write_page_host=started
prepare_write=ok
page_get bytes=111337 ok
idle_wait_secs=11
idle_rebuild=ok rebuild_ms=6130
```

结论：
- `prepare_write=ok`：隐藏 0x0 窗口 + 不可见 WebView2 注入轻量签名页后回退完整 `https://www.douyin.com/user/self`，`document.readyState==='complete' && window.bdms && window.DTraitSDK && (!ucSecureConsumerSDK || state==='ready')` 稳定 500ms 就绪（M0 已登录目录中 `ucSecureConsumerSDK` 为 undefined、`DTraitSDK` 为 object）。
- `page_get bytes=111337 ok`：页面内 `fetch` 读取推荐流成功（字节数只表示长度，不输出内容/签名 query）。
- `idle_wait_secs=11` 后 `prepare_write` 触发自动销毁并重建，`window.__mdIdleMarker` 不复存在（返回 0）→ `idle_rebuild=ok rebuild_ms=6130`。
- 另一次同日重复运行同样通过：`prepare_write=ok`、`page_get bytes=107852 ok`、`idle_rebuild=ok`（更早的 16s 总时限版本曾记录 `page_get bytes=114902 ok`）。

## 3. 就绪/回退实现说明（与 brief 时序的偏差）

- 就绪判定 JS、500ms 稳定、10s 总超时、隐藏 0x0 `visible=false`、闲置 10s 自动销毁均按 brief 保持。
- 实测发现轻量 `READ_SIGN_PAGE_HTML` 不含 `DTraitSDK`（与参考 Go `signpage.go` 注释一致：写操作需完整 douyinHome），且完整页在回退导航后通常需要 4–7s 才出现 `DTraitSDK`。若严格等满 6s 再回退，剩余 4s 预算经常不足（初版实测在 M0 目录经常 10s 超时）。因此实现保留“最迟 6s 回退”，同时在轮询发现当前为轻量页（`window.__mdSignPage && !window.DTraitSDK`）时提前回退完整页，把 10s 预算留给完整页；完整页就绪判定条件本身未放宽。

## 4. 其他手工验证

- 共享环境 + 可见验证窗（临时示例，未提交）：在 M0 目录上先 `prepare_write` 并写入页面标记 `window.__mdVerifyMarker=7`，再 `open_verify_page("https://www.douyin.com/robots.txt", 2s)` 弹出 800x900 可见窗口（约 2.1s 超时自动关闭销毁），之后 `eval_js` 仍读到标记 7 → 同 user_data_dir 共享环境可由隐藏签名页与验证窗同时持有不同控制器，验证窗销毁不影响隐藏宿主。
- 重复运行观察：完整 douyinHome 加载耗时受网络波动影响，10s 总预算下偶发 `prepare_write=err unavailable`（重试/二次加载通常恢复）；探针未重试/未伪造结果。后续若线上频繁出现，可评估放宽完整页就绪预算（需同步评审 brief 的 10s 约束）。
