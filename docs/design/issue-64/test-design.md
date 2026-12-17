# Issue #64 测试设计（`dflow` / `dplan` — Rev 2）

## 测试策略与环境
- **层级**：Rust 单元与真实 Loopback 跨 Crate 集成测试 + Release 编译门禁：
  1. `cargo test -p splitflow-tauri-qa`
  2. `cargo test -p splitflow-verifier-cdp`
  3. `cargo test --workspace`
  4. `cargo check -p splitflow-tauri-qa --release`
- **通过标准**：全部 TC、工作区测试与 Release 编译检查 100% 通过，退出码 `0`，零跳过。

## 测试用例矩阵

### `TC-64-01`：配置门禁（含 Release 分支）、常量时间 Token 校验、多实例 Profile 派生与 CSP 全形态注入（覆盖 `REQ-64-01`, `REQ-64-03` / `DD-64-01`）
- **风险**：高（防生产包暴露、鉴权绕过、CSP 阻断内部回调或多实例共享 `WKWebsiteDataStore`）
- **层级**：单元测试（`crates/splitflow-tauri-qa/src/lib.rs` & `protocol.rs`）
- **确定输入与独立预期输出**：
  1. **Debug / Release 门禁**：
     - `parse_config_gated(false, Some("43123"), Some("tok-1"), Some("1"))` -> `None`（即使端口和 token 全部合法，非 debug 必关闭）；
     - `parse_config_gated(true, None, None, None)` -> `None`；`port="0"` -> `None`；`port="abc"` -> `None`；`parse_config_gated(true, Some("43123"), Some("tok-1"), Some("2"))` -> `Some(QaDriverConfig { port: 43123, token: Some("tok-1"), instance_index: 2 })`；
  2. **常量时间 Token 鉴权**：
     - `verify_token(Some("secret-xyz"), Some("secret-xyz")) === true`；
     - `verify_token(Some("secret-xyz"), Some("secret-xy0")) === false`；
     - `verify_token(Some("secret-xyz"), Some("short")) === false`；
     - `verify_token(Some("secret-xyz"), None) === false`；
     - `verify_token(None, None) === true`；
  3. **多实例 Identifier & `profile_identifier` 隔离**：
     - `derive_qa_identifier("com.pyrosyncx.dropzone", 43123)` -> `"com.pyrosyncx.dropzone.qa.43123"`，二次调用幂等；
     - `derive_qa_profile_identifier("com.pyrosyncx.dropzone.qa.43123", 43123, 0)` 与 `port=43124` 或 `instance_index=1` 产生不同 16 字节数组，且同一输入确定性一致；
  4. **CSP 全形态注入（`Policy` 字符串 + `DirectiveMap` 含 `Inline`/`List` + `default-src` 继承 + 无 `;;` 尾分号）**：
     - 含 `script-src` 与 `connect-src` 且末尾带 `;` 的 `Csp::Policy`：注入 `'unsafe-eval'` 到 `script-src`、注入 `http://127.0.0.1:43123` 到 `connect-src`，结果不含 `;;`，二次调用完全幂等；
     - 仅含 `default-src 'self' https://api.example.com`（缺 `script-src` 与 `connect-src`）的 `Csp::Policy`：新建的 `script-src` 与 `connect-src` 继承 `'self' https://api.example.com` 后再追加目标项，不破坏原有 `default-src` 权限；
     - `Csp::DirectiveMap`（混合 `CspDirectiveSources::Inline` 与 `CspDirectiveSources::List`）：同样幂等注入 `'unsafe-eval'` 与 `http://127.0.0.1:43123`。
- **独立 Oracle 来源**：Issue #64 AC-1/AC-3、`tauri_utils::config::Csp` 语义与 `SplitFlow#59` 安全契约。

### `TC-64-02`：Loopback HTTP/1.1 协议全路径、CORS 预检、内部回调、错误排空、超时清理与保活连接复用（覆盖 `REQ-64-01`, `REQ-64-02` / `DD-64-02`）
- **风险**：高
- **层级**：集成测试（基于真实 `127.0.0.1:0` 临时 `TcpListener` 与测试宿主适配器）
- **确定输入与独立预期输出**：
  1. **外部鉴权与路由**：
     - 缺失或错误 `x-splitflow-token` 的 `GET /__splitflow/v1/health` -> HTTP `401`（且响应头**不含** `Access-Control-Allow-Origin`）；
     - 未知路径 `GET /__splitflow/v1/unknown` -> HTTP `404`；非法方法 `DELETE /__splitflow/v1/health` -> HTTP `405`；
     - 畸形请求行 / 非法 `Content-Length` -> HTTP `400`；`Content-Length` > `2 MiB` -> HTTP `413`；
  2. **内部免 ACL 回调与 CORS 预检**：
     - `OPTIONS /__splitflow/v1/_internal/heartbeat` -> HTTP `204` 且含 `Access-Control-Allow-Origin: *` 与 `Access-Control-Allow-Headers` 含 `x-splitflow-internal-token`；
     - 错误内部 token 调用 `POST /__splitflow/v1/_internal/heartbeat` -> HTTP `401`；
     - 正确内部 token 上报 `heartbeat` 前 `GET /__splitflow/v1/health` 返回 `windows: []`；上报后返回含 `"main"` 的 `windows`，且已关闭窗口会被自动裁剪；
  3. **`exec` 全量字段、错误排空、超时清理与 `switch_window`**：
     - 经 `/_internal/error` 上报 1 条 `uncaught` 与 1 条 `console_error` 后执行 `POST /__splitflow/v1/exec`：响应含完整 `ok/value/error/active_window/location_href/cg_window_id` 并 **drain** 上述两条错误，紧接着第二次 `/exec` 或 `/health` 返回空错误数组；
     - 模拟脚本永不回传的 `exec`（短超时夹具如 `150ms`）：返回 `ok == false` 且 `error` 含超时说明，`pending_execs` 条目被移除；随后迟到的 `/_internal/exec_result` 返回 `200` 且不触发 panic 或内存残留；
     - `switch_window` 命中（精确 label / 确定性字典序 URL 子串）返回 `ok == true` 并更新 `active_window`；未命中返回 `ok == false` 且 `error` 非空；
  4. **Percent-decoded `?window=` 截屏与 `reqwest::Client` 顺序连接复用**：
     - `GET /__splitflow/v1/screenshot?window=deck%20main` 正确解码为 `"deck main"` 并返回 HTTP `200`、`Content-Type: image/png`、`Connection: close` 与 PNG Magic Header；
     - 使用**单个** `reqwest::Client` 连续发起 ≥5 次混合 `GET`/`POST` 请求（`/health` -> `/exec` -> `/screenshot` -> `/health` -> `/exec`），验证 `Connection: close` 下 100% 成功无连接池 reset。
- **独立 Oracle 来源**：HTTP/1.1 RFC 9110 与 `SplitFlow#59` `tauri_driver.rs`。

### `TC-64-03`：初始化脚本内容契约与 `splitflow-verifier-cdp::TauriDriverSession` 真实 Loopback 端到端互操作（覆盖 `REQ-64-02`, `REQ-64-04` / `DD-64-02`, `DD-64-03`）
- **风险**：高（强制锁死两个 crate 的真实 HTTP 线协议零漂移）
- **层级**：跨 crate 真实 Loopback 集成测试（`crates/splitflow-tauri-qa/tests/verifier_interop.rs`，`[dev-dependencies]` 依赖 `splitflow-verifier-cdp`）
- **确定输入与独立预期输出**：
  1. 在真实 `127.0.0.1:0` 上启动 `splitflow_tauri_qa` Loopback 服务端（配 `token: Some("interop-tok")` 与模拟 WebView eval/screenshot 后端，收到 `eval` 后按协议 POST 回 `/__splitflow/v1/_internal/exec_result`）；
  2. 直接调用 `splitflow_verifier_cdp::tauri_driver::TauriDriverSession::connect_and_verify` 连接该真实端口，随后依次执行：
     - `call_fn` / `eval`（验证返回值 JSON 与错误队列排空）；
     - `navigate` 与 `switch_window`；
     - `capture_screenshot`（配置 `cg_window_id: None` 迫使 `TauriDriverSession` 走 `GET /__splitflow/v1/screenshot` 路径并校验返回 PNG 字节）；
  3. 校验 `build_init_script(43123, "sec-abc")` 输出包含 `__SPLITFLOW_QA_INSTALLED__`、`__SPLITFLOW_QA__`、`sampleCount`、`p95Ms`、`resetRaf`、`/__splitflow/v1/_internal/heartbeat`、`/__splitflow/v1/_internal/error`、`X-Splitflow-Internal-Token`、`origConsoleError.apply`、`try` 循环引用防护，且**不包含** `plugin:splitflow-tauri-qa|` Tauri IPC 调用。
- **独立 Oracle 来源**：`crates/splitflow-verifier-cdp/src/tauri_driver.rs` 真实客户端实现。

### `TC-64-04`：PNG Magic Header 校验、`NSInteger -> u32` 安全转换、macOS `takeSnapshot` 与 Release 编译检查（覆盖 `REQ-64-03`, `REQ-64-04` / `DD-64-04`）
- **风险**：中
- **层级**：单元测试 + Release 编译门禁（macOS 真实编译 `objc2-web-kit` + `objc2-app-kit` + `block2`）
- **确定输入与独立预期输出**：
  1. `is_valid_png(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00]) === true`、`is_valid_png(b"not-png") === false`、`is_valid_png(&[0x89, 0x50]) === false`；
  2. `window_number_to_cg_window_id(-1) === None`、`window_number_to_cg_window_id(0) === None`、`window_number_to_cg_window_id(42) === Some(42)`、`window_number_to_cg_window_id((u32::MAX as isize) + 1) === None`（64 位平台）；
  3. `cargo check -p splitflow-tauri-qa --release` 退出码 `0`，验证 Release 模式零编译告警与零死代码错误（端到端真窗 `WKWebView::takeSnapshot` 像素级实测将在 `DropZone#320` 中针对真实运行的 macOS `dropzone-tauri` 进程执行并人工/视觉校验截图）。
- **独立 Oracle 来源**：PNG Specification §5.2 Signature (`89 50 4E 47 0D 0A 1A 0A`) 与 Issue #64 AC-3。
