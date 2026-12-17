# Issue #64 详细设计（`dflow` / `dplan` — Rev 2）

## 1. 身份与范围
- **Repository / Issue**：`lzh840723/SplitFlow#64` — `feat(tauri-qa): 新增可复用 Tauri 2 通用 Loopback QA 插件 crate (splitflow-tauri-qa)`
- **代码基线**：`main @ e2fd0f3490062c5e2cf54ed128da29d6daed2846`
- **状态**：`DRAFT`（Rev 2 — 已逐项收敛首轮独立审查 `F-64-01`..`F-64-07`）
- **上游协议依赖**：`crates/splitflow-verifier-cdp/src/tauri_driver.rs`（`SplitFlow#59` @ `3b1dc60`）
- **范围（Scope）**：
  - 在 `SplitFlow` workspace 下新增零业务耦合、可被任意 Tauri 2 应用直接引入的轻量 Rust 插件 crate `crates/splitflow-tauri-qa`；
  - 完整实现 `SplitFlow#59` 规定的 `/__splitflow/v1/{health,exec,screenshot}` Loopback HTTP/1.1 服务端、常量时间 `x-splitflow-token` 鉴权、免 Tauri ACL 样板的已鉴权 Loopback 内部回调通道（`/__splitflow/v1/_internal/{heartbeat,error,exec_result}` + CORS 预检）、通用 `window.__SPLITFLOW_QA__` 初始化脚本（安全错误捕获 + 240 帧 `rAF` 剖析 + DOM-ready 心跳）、`configure_context` 多实例 `identifier` / `profile_identifier`（`WKWebsiteDataStore`）隔离与 QA 态 CSP（`script-src 'unsafe-eval'` + `connect-src http://127.0.0.1:<port>`）注入，以及 macOS `WKWebView` 进程内 `takeSnapshot` 免录屏权限截屏 + `screencapture` 兜底。
- **非目标（Non-Goals）**：
  - 不包含任何 DropZone 或业务领域逻辑（音频峰值、MIDI、B2B 等由宿主应用自行扩展）；
  - 不修改 `splitflowd` MCP Schema 或 `splitflow-verifier-cdp` 既有线协议；
  - 不在 Release 构建（`!cfg!(debug_assertions)`）或未设置有效 `SPLITFLOW_TAURI_DRIVER_PORT` 时暴露任何套接字、后台线程、初始化脚本或 CSP 放宽。
- **项目级文档盘点**：已核查 `SplitFlow/README.md` 与 `docs/design/`；本 crate 为 `SplitFlow` 平台层新增独立成员，在实现阶段同步于 `README.md` 补充简短 crate 说明行即可，不改既有 MCP 契约文档。

## 2. 需求、AC 与未决项（DQ）
| REQ | 来源 | 验收标准（AC） |
|---|---|---|
| `REQ-64-01` | Issue #64 AC-1 | `crates/splitflow-tauri-qa` 纳入 workspace；仅当 `cfg!(debug_assertions)` 且 `SPLITFLOW_TAURI_DRIVER_PORT` 为 `1..=65535` 时激活，否则完全 no-op（零监听、零线程、零 `js_init_script`、零 CSP 修改）；非空 `SPLITFLOW_TAURI_DRIVER_TOKEN` 强制执行常量时间字节比对，不匹配返回 `401 Unauthorized`。 |
| `REQ-64-02` | Issue #64 AC-2 | 仅绑定 `127.0.0.1:<port>` 的 HTTP/1.1 服务端实现 `/__splitflow/v1/health`、`/__splitflow/v1/exec`（`call_fn`/`eval`/`navigate`/`switch_window`）与 `/__splitflow/v1/screenshot`，响应结构与 `crates/splitflow-verifier-cdp/src/tauri_driver.rs` 100% 兼容；采用零 Tauri ACL 样板的已鉴权内部 Loopback 回调通道，并注入 `window.__SPLITFLOW_QA__`（安全错误/控制台采集 + 240 帧 `rAF` 统计器 + DOM-ready 心跳）。 |
| `REQ-64-03` | Issue #64 AC-3 | macOS 截屏主路径通过 `WKWebView::takeSnapshotWithConfiguration` 进程内生成 PNG（免 macOS 录屏 TCC 权限），失败时兜底 `/usr/sbin/screencapture -x -o -l <cg_window_id>`；`configure_context` 在 QA 态隔离 `identifier` 与 16 字节 `profile_identifier`（`WKWebsiteDataStore`），并向 `csp` 与 `dev_csp` 注入 `script-src 'unsafe-eval'` 及 `connect-src http://127.0.0.1:<port>`。 |
| `REQ-64-04` | Issue #64 AC-4 | 单元与集成测试覆盖配置门禁（含 Release 分支）、常量时间鉴权、HTTP/1.1 路由/CORS/400/413/超时/保活连接复用、CSP 字符串与 DirectiveMap 注入、多实例 `profile_identifier` 派生及 `splitflow-verifier-cdp::tauri_driver::TauriDriverSession` 真实 Loopback 端到端互操作，`cargo test --workspace` 与 `cargo check -p splitflow-tauri-qa --release` 全绿。 |

- **未决项（DQ）**：无。

## 3. 结构与允许修改路径（Allowed Paths）
- `Cargo.toml`（将 `crates/splitflow-tauri-qa` 加入 `workspace.members`）
- `Cargo.lock`（新增 crate 依赖锁更新）
- `crates/splitflow-tauri-qa/Cargo.toml`（**不继承**根工作区 `rust-version = "1.80"`，独立声明 `rust-version = "1.92"` 以兼容 `tauri = "2"`；声明 macOS `objc2-*` 精确 feature 集合与 `[dev-dependencies]` 中的 `splitflow-verifier-cdp`）
- `crates/splitflow-tauri-qa/src/lib.rs`（公开入口 `QaDriverConfig`, `parse_config_gated`, `parse_config_from_vars`, `derive_qa_identifier`, `derive_qa_profile_identifier`, `inject_qa_csp_policy`, `inject_qa_csp_rules`, `configure_context`, `init` 及 Tauri plugin 装配）
- `crates/splitflow-tauri-qa/src/protocol.rs`（线协议请求/响应结构体、常量时间 `verify_token`、URL query percent-decode、轻量 HTTP/1.1 解析与 `Connection: close` 响应编码、Loopback 路由与状态机 `QaDriverState`）
- `crates/splitflow-tauri-qa/src/init_script.rs`（通用初始化 JS：`__SPLITFLOW_QA__` 240 帧 `rAF`、安全 `error`/`unhandledrejection`/`console.error` 采集、DOM-ready 心跳与 `call_fn`/`eval` 异步执行包装器）
- `crates/splitflow-tauri-qa/src/macos_capture.rs`（`#[cfg(target_os = "macos")]` `WKWebView` 进程内 `takeSnapshot` -> PNG、`NSWindow::windowNumber` 与带 5s 超时/RAII 清理的 `screencapture` 兜底；非 macOS 桩实现）
- `crates/splitflow-tauri-qa/tests/verifier_interop.rs`（基于真实 `127.0.0.1:0` Loopback 端口驱动 `splitflow_verifier_cdp::tauri_driver::TauriDriverSession` 完成 `connect_and_verify` + `exec` + `capture_screenshot` 真实互操作集成测试）
- `README.md`（实现 PR 中补记 `crates/splitflow-tauri-qa` 一行说明）

## 4. 详细设计条款（DD）

### `DD-64-01`：严格 Debug 门禁、配置解析、常量时间鉴权与 `configure_context`（对应 `REQ-64-01`, `REQ-64-03`）
- **配置结构与零开销门禁**：
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct QaDriverConfig {
      pub port: u16,
      pub token: Option<String>,
      pub instance_index: u32,
  }
  ```
  - `pub fn parse_config_gated(debug_assertions: bool, port_raw: Option<&str>, token_raw: Option<&str>, instance_raw: Option<&str>) -> Option<QaDriverConfig>`：当 `debug_assertions == false` 时无条件返回 `None`；当 `debug_assertions == true` 时委托 `parse_config_from_vars(port_raw, token_raw, instance_raw)`：
    - `port_raw` 经 `trim().parse::<u16>()` 必须 `> 0`，否则返回 `None`；
    - `token_raw` 非空 `trim()` 后保留为 `Some(token)`，空串视为 `None`；
    - `instance_raw`（`SPLITFLOW_INSTANCE_INDEX`）解析为 `u32` 默认 `0`。
  - `QaDriverConfig::from_env() -> Option<QaDriverConfig>`：调用 `parse_config_gated(cfg!(debug_assertions), env("SPLITFLOW_TAURI_DRIVER_PORT"), env("SPLITFLOW_TAURI_DRIVER_TOKEN"), env("SPLITFLOW_INSTANCE_INDEX"))`。
  - **Release / 非 QA 零足迹保证**：在 `pub fn init<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R>` 中，若 `#[cfg(not(debug_assertions))]` 或 `QaDriverConfig::from_env()` 为 `None`，**立即返回裸 `tauri::plugin::Builder::new("splitflow-tauri-qa").build()`**——不注册 `js_init_script`、不启动 `setup` 监听线程、不注册 `on_webview_ready`，保障 Release 构建与普通本地启动零副作用。
- **常量时间鉴权**（`pub fn verify_token(expected: Option<&str>, provided: Option<&str>) -> bool`）：
  - 若 `expected` 为 `None`，返回 `true`；
  - 若 `expected` 为 `Some(exp)`：要求 `provided` 为 `Some(got)`，使用等长常量时间比较（`subtle::ConstantTimeEq` 或显式逐字节 XOR 累积 + 长度比较，无早退），严格一致才返回 `true`，否则返回 `401 Unauthorized`。
- **`configure_context<R: tauri::Runtime>(ctx: &mut tauri::Context<R>) -> bool`**：
  - 仅当 `QaDriverConfig::from_env()` 返回 `Some(cfg)` 时生效并返回 `true`（否则完全不修改 `ctx` 返回 `false`）：
    1. **Bundle Identifier 隔离**：调用 `derive_qa_identifier(&base_id, cfg.port)` 生成 `<base_id>.qa.<port>`（幂等，已有 `.qa.<port>` 后缀不重复追加）并写入 `ctx.config_mut().identifier`；
    2. **多实例 `WKWebsiteDataStore` / WebView2 Profile 隔离**：调用 `derive_qa_profile_identifier(&qa_id, cfg.port, cfg.instance_index) -> [u8; 16]`（取 `SHA-256(format!("{qa_id}:{port}:{instance_index}"))` 前 16 字节，确定性且无冲突），对 `ctx.config_mut().app.windows` 中每个 `WindowConfig` 设置 `window.profile_identifier = Some(profile_id)`；若 `SPLITFLOW_DATA_DIR` 非空且 `window.data_directory.is_none()`，同时将 `window.data_directory` 设为 `PathBuf::from(data_dir).join("webview")`；
    3. **QA 态 CSP 注入（同时覆盖 `csp` 与 `dev_csp`，同时覆盖 `Csp::Policy` 与 `Csp::DirectiveMap`）**：
       - 对 `ctx.config_mut().app.security.csp` 与 `ctx.config_mut().app.security.dev_csp` 各自调用 `inject_qa_csp_rules(csp, cfg.port)`（仅当为 `Some(...)` 时修改，不凭空启用原本未开启的 CSP）；
       - `inject_qa_csp_policy(policy: &str, port: u16) -> String`：按 `;` 拆分并裁剪空白/空片段（杜绝 `;;` 畸形串），读取既有 `default-src` 源列表（缺失时回退 `'self'`）：
         - `script-src`：已存在且缺少 `'unsafe-eval'` 时追加 `'unsafe-eval'`；缺失时新增 `script-src <default-src-or-'self'> 'unsafe-eval'`；
         - `connect-src`：已存在且缺少 `http://127.0.0.1:<port>` 时追加该源；缺失时新增 `connect-src <default-src-or-'self'> http://127.0.0.1:<port>`；
         - 重复调用完全幂等。
       - `inject_qa_csp_rules(csp: &mut Csp, port: u16)`：`Csp::Policy(s)` 委托 `inject_qa_csp_policy`；`Csp::DirectiveMap(map)` 同样以 `default-src`（回退 `["'self'"]`）为基底，向 `script-src` 幂等追加 `'unsafe-eval'`、向 `connect-src` 幂等追加 `http://127.0.0.1:<port>`（兼容 `CspDirectiveSources::Inline` 与 `CspDirectiveSources::List`）。

### `DD-64-02`：轻量 HTTP/1.1 Loopback 服务器、免 ACL 内部回调与 `/__splitflow/v1/{health,exec,screenshot}` 协议（对应 `REQ-64-02`）
- **免 Tauri ACL 样板的 JS→Rust 内部回调机制**：
  - Tauri 2 在 `webview/mod.rs` 对所有 `plugin:<name>|<cmd>` IPC 调用强制执行 Capability ACL 检查；若改用 Tauri Command 回调，每个接入本插件的宿主应用都必须额外维护 capability JSON 且易污染生产权限。
  - 因此本插件在 `init()` 激活时生成进程内随机 32 字符十六进制密钥 `internal_secret`（仅闭环注入 `build_init_script` 的 IIFE 闭包中，绝不挂到 `window`），WebView 内脚本统一经 `fetch("http://127.0.0.1:<port>/__splitflow/v1/_internal/<ep>", { method: "POST", mode: "cors", credentials: "omit", headers: { "Content-Type": "application/json", "X-Splitflow-Internal-Token": internalSecret }, body: ... })` 回传给同进程 Loopback HTTP 服务器。
  - **严格隔离外部与内部鉴权**：
    - 外部端点 `/__splitflow/v1/{health,exec,screenshot}` 仅校验 `x-splitflow-token` 对 `cfg.token`（且**不返回** `Access-Control-Allow-Origin` 头，防止页面脚本越权调用 `/exec`/`/screenshot`）；
    - 内部端点 `/__splitflow/v1/_internal/{heartbeat,error,exec_result}` 强制校验 `x-splitflow-internal-token` 对 `internal_secret`（即使 `cfg.token` 为 `None` 也强制鉴权），并支持 `OPTIONS /__splitflow/v1/_internal/*` CORS 预检（返回 `204 No Content` + `Access-Control-Allow-Origin: *` + `Access-Control-Allow-Methods: POST, OPTIONS` + `Access-Control-Allow-Headers: content-type, x-splitflow-internal-token` + `Access-Control-Max-Age: 600`）及 `POST` 响应附带 `Access-Control-Allow-Origin: *`。
- **HTTP/1.1 传输契约**：
  - 在 `plugin.setup` 中启动后台 `std::thread` 绑定 `127.0.0.1:<cfg.port>`，每个连接独立线程处理、读写超时 `12s`、Header 上限 `64 KiB`、Body 上限 `2 MiB`（超限返回 `413 Payload Too Large`，畸形请求行/头或非法 `Content-Length` 返回 `400 Bad Request`）。
  - **所有 HTTP/1.1 响应均显式携带 `Connection: close` 与精确 `Content-Length`**，确保 `reqwest::Client`（`TauriDriverSession` 复用单客户端）每次请求后正确关闭套接字，杜绝连接池 keep-alive 重置错误。
  - Query 参数解析对 `?window=<label>` 执行标准 percent-decode（`%20` 等），支持特殊字符窗口标签。
- **端点路由表**：
  | Method & Path | 鉴权 | 行为与返回格式 |
  |---|---|---|
  | `GET /__splitflow/v1/health` | `x-splitflow-token` | 将 `ready_windows` 与当前存活窗口集合 `live_windows` 求交并裁剪已关闭窗口（若 `active_window` 已关闭则切到字典序首个存活就绪窗口）；若交集为空返回 `windows: []`（满足 `tauri_driver.rs:148` 就绪等待契约）；否则按字典序返回每个存活窗口 `{ label, visible, cg_window_id, url }`，并 **drain** 缓冲的 `uncaught_exceptions` 与 `console_errors`，返回 HTTP `200` JSON。 |
  | `POST /__splitflow/v1/exec` | `x-splitflow-token` | 解析 `ExecRequest { window, op, fn_decl, args, expression, target }`。目标窗口解析顺序：`req.window` -> `state.active_window` -> 首个存活就绪窗口（缺失返回 `ok: false, error`）。支持 4 种 `op`：<br>1) `switch_window`：先裁剪已关闭窗口，按字典序匹配 `target`（精确 `label` 优先，其次忽略大小写标题/URL 子串），命中更新 `active_window` 返回 `ok: true`，未命中返回 `ok: false, error`；<br>2) `navigate`：校验非空 `target`，若 `url::Url::parse(target)` 成功则优先调用 `webview.navigate(url)`，否则经 `serde_json::to_string(target)` 安全转义后执行 `window.location.assign(<json_str>)`；<br>3) `call_fn` / `eval`：分配单调 `AtomicU64` `req_id` + `mpsc::sync_channel(1)`，通过 `webview.eval(...)` 投递异步包装脚本（见 `DD-64-03`），等待至多 `10s` 接收 `/_internal/exec_result` 回传；超时移除 `pending_execs[req_id]` 并返回 `ok: false, error: "exec timed out after 10000ms"`。<br>**重要线协议契约**：无论成功/失败/超时，每次 `/exec` 响应均完整返回 `ExecResponse { ok, value, error, active_window, location_href, cg_window_id, uncaught_exceptions, console_errors }` 且 **drain** `uncaught_exceptions` 与 `console_errors`（与 `tauri_driver.rs:413-414` 完全对齐）。 |
  | `GET /__splitflow/v1/screenshot` | `x-splitflow-token` | percent-decode `?window=<label>`（缺省取 `active_window`），调用平台截屏器返回 HTTP `200`、`Content-Type: image/png` 原始 PNG 字节；窗口不存在返回 `404`，截屏失败返回 `500` JSON 错误说明。 |
  | `OPTIONS /__splitflow/v1/_internal/*` | 无（CORS 预检） | 返回 `204 No Content` 与内部 CORS 响应头。 |
  | `POST /__splitflow/v1/_internal/{heartbeat,error,exec_result}` | `x-splitflow-internal-token` | 更新 `ready_windows` / 写入有界错误队列 / 唤醒 `pending_execs[req_id]`，返回 `200 OK` JSON `{ "ok": true }`（带 `Access-Control-Allow-Origin: *`）。 |
  | 其他路径 / 方法 | 外部路径验 `x-splitflow-token` | 未知路径返回 `404`，不支持的方法返回 `405`。 |

### `DD-64-03`：通用初始化脚本、`window.__SPLITFLOW_QA__` 与 `call_fn`/`eval` 异步执行语义（对应 `REQ-64-02`）
- 仅在 QA 激活时通过 `Builder::js_init_script(build_init_script(cfg.port, &internal_secret))` 注入幂等 IIFE（`window.__SPLITFLOW_QA_INSTALLED__` 防重复安装）：
  1. **窗口标签解析**：优先读取 `window.__TAURI_INTERNALS__?.metadata?.currentWindow?.label`，不可用时回退 `'main'`；
  2. **安全错误与控制台采集**：
     - 监听 `window.addEventListener('error', ...)` 与 `window.addEventListener('unhandledrejection', ...)`；
     - 包装 `console.error`：先调用原始 `origConsoleError.apply(console, arguments)` 保持控制台行为不变，再在 `try/catch` 内将各参数安全格式化（处理循环引用、抛错 getter、`Error.stack`），单条消息上限截断至 `2048` 字节（Rust 侧同样执行 UTF-8 安全 `2048` 字节截断 + 每队列 `VecDeque` 上限 `200` 条防 OOM），经 `POST /__splitflow/v1/_internal/error` 异步上报（忽略回调自身网络错误以防递归报错）；
  3. **`window.__SPLITFLOW_QA__` 全局对象**（若宿主已提前创建对象则保留其既有属性，允许宿主如 DropZone 追加 `hostMetrics()`）：
     - `raf`: getter 返回滚动 240 帧统计 `{ sampleCount, fps, p50Ms, p95Ms, maxMs, longFramesGt22Ms, longFramesGt33Ms }`；
     - `resetRaf()`: 清空采样环；
  4. **DOM-Ready 心跳**：当 `document.readyState !== 'loading'` 或触发 `DOMContentLoaded` 时发送 `POST /__splitflow/v1/_internal/heartbeat` `{ label, url: window.location.href }`；
  5. **`call_fn` / `eval` JS 包装器**（由 `build_exec_script(...)` 生成并通过 `webview.eval(...)` 投递）：
     - `call_fn`：`(async () => { try { const __fn = (<fn_decl>); const __args = <args_json>; const __raw = await __fn.apply(null, __args); const __val = __raw === undefined ? null : __raw; ... } catch (err) { ... } })()`；
     - `eval`：优先按表达式编译（`new Function("return (async () => { return (" + expr + "); })()")`），若语法解析失败则回退为语句块（`new Function("return (async () => { " + expr + " })()")`），`await` 结果并将 `undefined` 规范化为 `null`；
     - 序列化保护：结果在 `try { JSON.stringify({ req_id, ok: true, value: __val, location_href: window.location.href }) }` 中编码，若返回值不可 JSON 序列化（如 DOM 节点/循环引用），回退上报 `{ req_id, ok: false, error: "exec result is not JSON-serializable", location_href }`，保证 `pending_execs` 永不悬空。

### `DD-64-04`：macOS `WKWebView` 进程内 `takeSnapshot`（TCC-Free）与兜底截屏（对应 `REQ-64-03`）
- **位置**：`crates/splitflow-tauri-qa/src/macos_capture.rs`（`#[cfg(target_os = "macos")]`）。
- **精确依赖与 Feature 声明**（`[target.'cfg(target_os = "macos")'.dependencies]`）：
  - `objc2 = "0.6"`
  - `block2 = "0.6"`
  - `objc2-foundation = { version = "0.3", default-features = false, features = ["NSData", "NSDictionary", "NSError", "NSString"] }`
  - `objc2-app-kit = { version = "0.3", default-features = false, features = ["NSWindow", "NSImage", "NSBitmapImageRep", "NSImageRep"] }`
  - `objc2-web-kit = { version = "0.3", default-features = false, features = ["WKWebView", "WKSnapshotConfiguration", "objc2-app-kit", "block2"] }`
- **`CGWindowID` 解析**：经 `window.with_webview(|wv| ...)` 在主线程安全读取 `wv.ns_window().cast::<NSWindow>()`，非空时调用 `ns_window.windowNumber()`（`isize`），通过 `u32::try_from(num).ok().filter(|&id| id > 0)` 安全转换，绝不发生负值截断或溢出。
- **主路径（进程内 `WKWebView::takeSnapshotWithConfiguration`，无需 macOS 录屏 TCC 权限）**：
  1. 在 `window.with_webview(|wv| { ... })` 闭包中于主线程获取 `WKWebView` 指针（空指针立即发送 `Err` 并返回）；若 `window.with_webview(...)` 自身返回 `Err(e)`，立即提前返回错误，不空等 channel 超时；
  2. 构造 `block2::RcBlock::new(move |image: *mut NSImage, error: *mut NSError| { ... })`（内部通过 `Arc<Mutex<Option<SyncSender<Result<Vec<u8>, String>>>>>` 确保只发送一次）；
  3. 回调内严格校验空指针：
     - 若 `!error.is_null()`，提取 `(*error).localizedDescription().to_string()` 并返回 `Err`；
     - 若 `image.is_null()`，返回 `Err("WKWebView takeSnapshot returned null NSImage")`；
     - 指针绝不逃逸出回调块：当场调用 `(*image).TIFFRepresentation()` -> `NSBitmapImageRep::imageRepWithData(&tiff)` -> `representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())` -> 拷贝为拥有所有权的 `Vec<u8>`，校验 `is_valid_png(&bytes)`（前 8 字节 `\x89PNG\r\n\x1a\n`）后经 `SyncSender` 回传给 HTTP 线程（等待上限 `6s`）。
- **兜底路径（`/usr/sbin/screencapture`）**：
  - 仅在主路径超时/失败且存在有效 `cg_window_id` 时触发；
  - 创建带唯一 PID+原子序号的临时文件路径并用 RAII `TempFileGuard` 封装（无论成功、超时、错误，Drop 必删文件）；
  - 启动 `/usr/sbin/screencapture -x -o -l <cg_window_id> <tmp_path>`，以 `50ms` 步长轮询 `child.try_wait()`，若超过 `5s` 主动 `let _ = child.kill(); let _ = child.wait();` 并返回超时错误；成功退出后读取文件并校验 `is_valid_png`。
- **与 `splitflow-verifier-cdp` 截屏优先级说明**：`tauri_driver.rs:772-787` 默认先尝试客户端本地 `screencapture -l <wid>`，在无 macOS 录屏权限的机器上失败后自动回退调用 `GET /__splitflow/v1/screenshot?window=<label>`，命中本插件免 TCC 的 `WKWebView::takeSnapshot` 主路径，从而在有无录屏权限的环境下均能稳定产出合法 PNG。
- **非 macOS 平台**：提供干净的 `#[cfg(not(target_os = "macos"))]` 桩实现（`cg_window_id` 返回 `None`，`capture_window_png` 返回明确 `Err("native screenshot capture not yet implemented on this OS")`），保障 Linux/Windows 100% 干净编译。

## 5. 状态、并发与幂等
- `QaDriverState` 使用 `Mutex<Inner>` 存 `active_window`、`ready_windows: HashSet<String>`、`pending_execs: HashMap<u64, SyncSender<ExecCallbackPayload>>`、`uncaught_exceptions: VecDeque<String>`（上限 200）、`console_errors: VecDeque<String>`（上限 200）；锁持有时间仅限微秒级内存读写，绝不持锁等待网络或主线程回调。
- 并发 `exec` 请求以单调 `AtomicU64` 区分 `req_id`；超时后从 `pending_execs` 删除条目，迟到回调查无此项安全返回 `200` 且不泄漏内存。

## 6. 故障处理
- 端口被占用（`TcpListener::bind` 失败）：记录 `eprintln!` 警告并优雅退出监听线程，不 panic 崩溃宿主应用；
- HTTP 畸形报文或非法 `Content-Length`：返回 `400 Bad Request` + `Connection: close`；Body 超 `2 MiB` 返回 `413 Payload Too Large` + `Connection: close`，不影响后续请求；
- JS 执行抛错或返回值不可序列化：包装器 `try/catch` 捕获并返回 `{ ok: false, error: ... }`，不悬空 `pending_execs`。

## 7. 接口、数据与可观测性
- 公开 Rust API（§3 / §4 / §7 / 测试用例完全一致）：
  - `pub struct QaDriverConfig`（`QaDriverConfig::from_env() -> Option<Self>`）
  - `pub fn parse_config_gated(debug_assertions: bool, port_raw: Option<&str>, token_raw: Option<&str>, instance_raw: Option<&str>) -> Option<QaDriverConfig>`
  - `pub fn parse_config_from_vars(port_raw: Option<&str>, token_raw: Option<&str>, instance_raw: Option<&str>) -> Option<QaDriverConfig>`
  - `pub fn verify_token(expected: Option<&str>, provided: Option<&str>) -> bool`
  - `pub fn derive_qa_identifier(base_id: &str, port: u16) -> String`
  - `pub fn derive_qa_profile_identifier(qa_id: &str, port: u16, instance_index: u32) -> [u8; 16]`
  - `pub fn inject_qa_csp_policy(policy: &str, port: u16) -> String`
  - `pub fn inject_qa_csp_rules(csp: &mut tauri::utils::config::Csp, port: u16)`
  - `pub fn configure_context<R: tauri::Runtime>(ctx: &mut tauri::Context<R>) -> bool`
  - `pub fn init<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R>`
- 线协议 100% 兼容 `SplitFlow#59`（`crates/splitflow-verifier-cdp/src/tauri_driver.rs`）。

## 8. 发布、回退与风险
- **风险**：macOS `objc2-web-kit` 线程安全（`WKWebView::takeSnapshotWithConfiguration` 必须在主线程调用——`window.with_webview` 保证在主线程执行，回调块显式检查空指针并立即拷贝 `Vec<u8>`，通过 `Arc<Mutex<Option<SyncSender>>>` 防重复发送或悬空）。
- **回退**：从 `Cargo.toml` 移除 workspace member 即可，零影响现有 `splitflowd` / `splitflow-verifier-cdp`。
