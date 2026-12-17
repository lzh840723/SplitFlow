# Issue #64 独立设计审查记录（`dflow` / `dplan`）

- **Repository / Issue**：`lzh840723/SplitFlow#64`
- **基线提交**：`e2fd0f3490062c5e2cf54ed128da29d6daed2846`
- **独立审查角色**：`design-reviewer`（只读 `research` 子代理 `f06037e9-081e-4952-8598-13f65807ae73`，`allowed_paths: []`）
- **Design Bundle Digest (`v3`)**：`c24aa79a2257a57fb7f83c2594ed4a1491ec62232b2e055bac1bb9bc997a109c`
- **Round-2 Role Bundle SHA-256**：`0dd59075e496850f2ae09551fa5d0cb6033c7a97352160cf341929a36746b1af`

## 审查轮次汇总

| 轮次 | Role Bundle SHA-256 | 结论 | 发现项 | `design_conformance` |
|---|---|---|---|---|
| Round 1 | `20086f1de2b82e00635f237abe85a402dc7f3cb3377a6de1f31977041137de68` | `CHANGES_REQUESTED` | 3 `blocking` (`F-64-01`..`03`), 3 `major` (`F-64-04`..`06`), 1 `minor` (`F-64-07`) | `within_scope: true` |
| Round 2 | `0dd59075e496850f2ae09551fa5d0cb6033c7a97352160cf341929a36746b1af` | **`APPROVED`** | **7/7 CLOSED，0 新发现** | `within_scope: true` |

## 逐项收敛矩阵（Round 1 → Round 2）
- `F-64-01` (`blocking`)：**CLOSED** — 取消所有受 Tauri 2 ACL 拦截的 `plugin:splitflow-tauri-qa|*` 命令，改用每进程随机密钥鉴权的 Loopback 内部回调通道 `POST /__splitflow/v1/_internal/{heartbeat,error,exec_result}` + `OPTIONS` CORS 预检 + `connect-src http://127.0.0.1:<port>` 注入，外部端点不开放 CORS。
- `F-64-02` (`blocking`)：**CLOSED** — `inject_qa_csp_rules` 同时处理 `Csp::Policy` 与 `Csp::DirectiveMap`（`Inline`/`List`）并覆盖 `security.csp` 与 `security.dev_csp`，继承 `default-src`、清理尾分号；`configure_context` 同步派生 16 字节 `WindowConfig.profile_identifier` 与可选 `data_directory` 隔离多实例 `WKWebsiteDataStore` / WebView2。
- `F-64-03` (`blocking`)：**CLOSED** — 每次 `/exec` 完整填充 8 个 `ExecResponse` 字段并排空错误缓冲；所有 HTTP/1.1 响应带 `Connection: close` 与精确 `Content-Length`；query 参数 percent-decode；细化 `call_fn`/`eval`/`navigate`/窗口解析语义。
- `F-64-04` (`major`)：**CLOSED** — `macos_capture` 显式空指针校验、零指针逃逸、主线程 `with_webview` 提前错误返回、`u32::try_from` 窗口号范围校验、`screencapture` 5s `try_wait`+`kill`+`wait`+RAII 临时文件清理、核实全部 `objc2-*` feature 列表及与 `tauri_driver.rs` 优先级协作说明。
- `F-64-05` (`major`)：**CLOSED** — Release / 非 QA 零足迹 `init()`（裸 `Builder::new("splitflow-tauri-qa").build()`），独立 `rust-version = "1.92"`，`parse_config_gated(bool, ...)` 门禁测试与 `cargo check -p splitflow-tauri-qa --release`。
- `F-64-06` (`major`)：**CLOSED** — 统一公开 API 符号、补齐 `TC-64-02` 全边界用例、`TC-64-03` 强制执行真实 Loopback `TauriDriverSession` 跨 crate 互操作集成测试、对齐 `execution-plan.json`。
- `F-64-07` (`minor`)：**CLOSED** — 裁剪已关闭窗口、字典序确定性 `switch_window`、`__TAURI_INTERNALS__` 窗口标签解析与安全 `console.error`（`orig.apply` + `try/catch` + 2 KiB / 200 条上限）。

## 实现期非阻塞备忘
1. `objc2-foundation` 显式启用 `"std"` feature 以确保 `NSData::to_vec()` 自包含。
2. 真实 macOS 可见窗 `WKWebView::takeSnapshot` 像素级验收在 `DropZone#320` 中执行（`SplitFlow` 仓库本身无 GUI 应用入口）。
