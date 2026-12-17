# Issue #51 详细设计书 — `splitflow-verifier-cdp` 零 TOCTOU `DevToolsActivePort` 端口协商与 `Browser.close` 优雅退出

> **当前状态**：`design-ready`（**设计交付，尚未实现**；实现代码仅在 `dtask` 阶段于独立实现分支交付）

---

## 1. 身份、范围与项目级文档影响评估

- **Repository / Issue**：`lzh840723/SplitFlow#51`（`feat(verifier-cdp): 采用 --remote-debugging-port=0 + DevToolsActivePort 消除端口 TOCTOU 并支持 Browser.close 优雅退出`）
- **代码基线（Baseline HEAD）**：`46198c46cdf8a9e2922f0538803fd4c21c9377ff`（`main`）
- **规范性依赖与固定版本**：
  - `crates/splitflow-core/src/traits.rs` @ `46198c46cdf8a9e2922f0538803fd4c21c9377ff`（`LocalVerifierAdapter`、`JobSupervisor` 冻结公开签名，零修改）
  - `crates/splitflow-core/src/models.rs` @ `46198c46cdf8a9e2922f0538803fd4c21c9377ff`（`IntegrationProbeSpec`、`AppRuntimeKind`、`JobSnapshot` 冻结公开签名，零修改）
  - `contracts/mcp-tools.schema.json` @ `46198c46cdf8a9e2922f0538803fd4c21c9377ff`（`run_integration_probe` MCP Schema 零修改）
  - 既有相关历史设计：`docs/design/issue-14/design.md`、`docs/design/issue-38/design.md`、`docs/design/issue-39/design.md`、`docs/design/issue-59/design.md`（仅作为既有 `CdpProbeVerifier` 行为上下文，本次仅增强 CDP 宿主端口协商、WebSocket 回环校验与收尾退出机制）。
- **允许修改路径（Allowed Implementation Paths）**：
  - `crates/splitflow-verifier-cdp/src/launcher.rs`
  - `crates/splitflow-verifier-cdp/src/cdp_client.rs`
  - `crates/splitflow-verifier-cdp/src/process_guard.rs`
  - `crates/splitflow-verifier-cdp/src/verifier.rs`
  - `crates/splitflow-verifier-cdp/src/lib.rs`
- **明确非目标（Out of Scope）**：
  - 不修改 `splitflow-core` 中 `LocalVerifierAdapter` 与 `IntegrationProbeSpec` 的任何字段或签名；
  - 不修改 `runtime_kind="cli"`（Stage 4a）、`runtime_kind="backend_service"`、`runtime_kind="tauri"` 的启动、探测与进程回收路径；
  - 不向非本探针拉起的外部 Direct-Attach CDP 宿主（`start_command == None` 且 `target_url_or_entry` 为 `http(s)://` 或 `ws://`）发送 `Browser.close`；
  - 金融/多币种/跨语言 Java-Python 边界条款：不适用（本 crate 为纯 Rust 本机进程监管与 CDP 浏览器探针组件，不涉及资金交易、汇率或跨语言浮点/decimal 协议）。
- **项目级视图（`README.md` / `docs/`）无需修改依据**：
  - 盘点仓库现有面向人的顶层阅读入口为 `README.md`（§3.1 拓扑图、§4 轨道 A 原生 CDP 真机探针概览、§5.1/5.2 MCP 与 Trait 契约表、§7 Workspace 结构）。
  - 本次变更属于 `crates/splitflow-verifier-cdp` 内部端口分配协议与子进程优雅退出时序加固，不新增/删除 crate、不改变三通道架构拓扑、不改变任何 MCP 工具参数或 `.splitflow/probe.json` 外部配置格式，且 `README.md` 不在 Issue #51 显式列出的 `Allowed Paths` 内；因此项目级文档保持现状无需修改。

---

## 2. 需求映射与未决问题（REQ / AC / DQ）

| REQ ID | 原始来源（Issue #51） | 对应 AC | 核心规则与约束 |
|---|---|---|---|
| **`REQ-51-01`** | Issue #51 Goal #1、Scope (`launcher.rs`, `cdp_client.rs`) & AC-1 | AC-1 | 受管 Chromium / Electron CDP 宿主每个实例使用独立隔离临时 `--user-data-dir`（启动前清理陈旧 `DevToolsActivePort`），默认以 `--remote-debugging-port=0 --remote-debugging-address=127.0.0.1` 启动，由 OS 内核原子分配端口；轮询解析 `<profile_dir>/DevToolsActivePort` 首行端口（`1..=65535`）与次行浏览器级 WebSocket 路径，且所有 CDP WebSocket 仅允许连接 `127.0.0.1` 并严格校验端口一致性。 |
| **`REQ-51-02`** | Issue #51 Scope (`launcher.rs`) & AC-2 | AC-2 | 若自定义 `start_command`（来自 `IntegrationProbeSpec.start_command` 或 `.splitflow/probe.json`）显式包含 `{cdp_port}` 端口占位符或显式指定固定 `--remote-debugging-port=<1..=65535>` 且未写出 `DevToolsActivePort`，按确定性固定端口兼容路径完成发现与连接，不破坏既有 `.splitflow/probe.json`。 |
| **`REQ-51-03`** | Issue #51 Goal #2、Scope (`cdp_client.rs`, `verifier.rs`, `process_guard.rs`) & AC-3 | AC-3 | 探针动作序列与截图采集结束进入进程组销毁阶段时，对受管 CDP 宿主优先发送 `Browser.close` 并等待 `400ms`（位于 `300ms..=500ms` 区间）短暂优雅退出窗口；若宿主进程组在宽限期内完全退出则零信号回收并清理临时目录，否则回退 `ProcessGroupGuard::shutdown`（`SIGTERM -> kill_grace_period -> SIGKILL`）确保 100% 连根清理子进程树与临时 `profile`/`tmp` 目录。 |
| **`REQ-51-04`** | Issue #51 Scope (`lib.rs`) & AC-4 | AC-4 | 新增针对 `DevToolsActivePort` 正常协商、陈旧文件清理、恶意/残缺/越界文件内容拒绝、严格 `ws://127.0.0.1:<port>/...` 校验、`{cdp_port}` 兼容回退及 `Browser.close` 优雅退出与超时强杀兜底的单元测试，且 `cargo test --workspace` 全绿零回归。 |

- **未决设计问题（DQ）**：`[]`（零未决阻塞项；所有端口范围、回环地址、兼容占位符与优雅关闭超时窗口均由 Issue #51 原文明确给定）。

---

## 3. 组件结构与交互时序

### 3.1 主链路时序图（原子端口协商 → 探针执行 → 优雅退出与强杀兜底）

```mermaid
sequenceDiagram
    participant V as verifier.rs (execute_probe_session)
    participant L as launcher.rs (run_web/electron_probe)
    participant PG as process_guard.rs (ProcessGroupGuard)
    participant C as cdp_client.rs (CdpSession)
    participant H as Managed Chromium / Electron (-pgid)

    V->>L: run_probe_for_runtime(&mut guards)
    L->>L: prepare_isolated_cdp_profile_dir(profile_dir)\n清理陈旧 DevToolsActivePort & 校验非符号链接
    L->>PG: spawn(--remote-debugging-address=127.0.0.1 --remote-debugging-port=0 --user-data-dir=profile_dir)
    PG->>H: fork/exec in dedicated process_group(0)
    H->>H: Kernel bind(127.0.0.1:0) -> port P\n写出 <profile_dir>/DevToolsActivePort (P + /devtools/browser/...)
    L->>L: negotiate_and_discover_cdp_endpoint()\n轮询解析 DevToolsActivePort + /json/version + /json/list
    L->>C: CdpSession::connect(ws://127.0.0.1:P/devtools/page/...)
    C->>C: verify_cdp_ws_loopback_url(ws_url, Some(P))
    L->>PG: set_cdp_graceful_shutdown(Arc<CdpSession>, browser_ws_url, P)
    L->>C: enable_domains + routes/steps + screenshots + telemetry
    L-->>V: ProbeRunOutput
    loop guards.iter_mut().rev()
        alt stopped_reason.is_none() && guard.has_cdp_graceful_shutdown()
            V->>PG: shutdown_with_cdp_grace(400ms, kill_grace_period)
            PG->>C: request_browser_close(remaining <= 400ms)\n(失败时回退 browser_ws_url)
            C->>H: {"method":"Browser.close","params":{}}
            alt 400ms 内 leader 与整个 -pgid 自然退出
                PG->>PG: reap_and_drain() + cleanup_scratch_dirs()
            else 超时仍存活
                PG->>H: SIGTERM(-pgid) -> kill_grace_period -> SIGKILL(-pgid)
                PG->>PG: reap_and_drain() + cleanup_scratch_dirs()
            end
        else 非 CDP 进程组或 stop_job 紧急熔断
            V->>PG: shutdown(kill_grace_period)
        end
    end
```

### 3.2 模块与符号级修改清单

| 文件路径 | 新增/修改符号 | 职责边界 |
|---|---|---|
| `crates/splitflow-verifier-cdp/src/cdp_client.rs` | `DEFAULT_BROWSER_CLOSE_TIMEOUT`、`BrowserCloseOutcome`、`verify_cdp_ws_loopback_url`、`verify_cdp_ws_loopback_url_str`、`CdpSession::connect`、`CdpSession::connect_with_expected_port`、`CdpSession::switch_window_session`、`CdpSession::switch_window`、`CdpSession::request_browser_close`、`send_browser_close_to_endpoint`（及 `PendingRpcMap` 读写侧断连零等待感知） | 锁死 `ws://127.0.0.1:<port>/...` 协议/主机/显式端口一致性（含 `:80` 默认端口归一化兼容）；读写协程退出时原子标记 `PendingRpcMap.closed` 消除死连接挂起；提供复用当前 `CdpSession` 或独立连接浏览器级 WebSocket 发送 `Browser.close` 的短超时辅助方法。 |
| `crates/splitflow-verifier-cdp/src/launcher.rs` | `DEVTOOLS_ACTIVE_PORT_FILENAME`、`MAX_DEVTOOLS_ACTIVE_PORT_BYTES`、`DevToolsActivePortEndpoint`、`prepare_isolated_cdp_profile_dir`、`parse_devtools_active_port`、`read_devtools_active_port`、`CdpPortNegotiation`、`ElectronLaunchPlan`、`prepare_electron_launch_plan`、`negotiate_and_discover_cdp_endpoint`、`run_electron_probe`、`run_web_probe`、`execute_cdp_steps` | 隔离 profile 初始化与陈旧 `DevToolsActivePort` 清理；`DevToolsActivePort` 严格解析与防御；默认 `--remote-debugging-port=0` 零 TOCTOU 启动与 `{cdp_port}` / 显式固定端口向后兼容计划生成；将协商出的 `Arc<CdpSession>` 与 `browser_ws_url` 绑定到所属 `ProcessGroupGuard`（含 `switch_window` 更新）。 |
| `crates/splitflow-verifier-cdp/src/process_guard.rs` | `CdpGracefulShutdown`、`ProcessGroupGuard::set_cdp_graceful_shutdown`、`ProcessGroupGuard::has_cdp_graceful_shutdown`、`ProcessGroupGuard::wait_graceful_exit`、`ProcessGroupGuard::shutdown_with_cdp_grace` | 在不破坏内核 `waitid(..., WNOWAIT)` 锁死 `pgid` 前提下，支持先发 `Browser.close` 并无信号轮询进程组自然退出，超时无缝衔接 `shutdown(kill_grace)` 强杀兜底与 `scratch_dirs` 清理。 |
| `crates/splitflow-verifier-cdp/src/verifier.rs` | `execute_probe_session` 收尾循环 | 按逆序（先浏览器宿主、后本地 Web 服务）销毁 `guards`：非 `stop_job` 取消且挂载了 `CdpGracefulShutdown` 的受管宿主调用 `shutdown_with_cdp_grace(DEFAULT_BROWSER_CLOSE_TIMEOUT, config.kill_grace_period)`，其余调用 `shutdown(config.kill_grace_period)`。 |
| `crates/splitflow-verifier-cdp/src/lib.rs` | 公开重导出新辅助符号；更新 `tc59_04` 中 `mock_chromium.py` 支持 `--remote-debugging-port=0` 写 `DevToolsActivePort`；新增 `tc51_01`..`tc51_04` 单元与集成测试 | 暴露可单测 API 并覆盖 `TC-51-01`..`TC-51-05` 全部正常、边界、对抗与故障注入场景。 |

---

## 4. 详细设计条款（DD）

### `DD-51-01`：任务级隔离 Profile 预处理与 `DevToolsActivePort` Fail-Closed 解析器（对应 `REQ-51-01`）

1. **常量与数据结构（`launcher.rs`）**：
   - `pub const DEVTOOLS_ACTIVE_PORT_FILENAME: &str = "DevToolsActivePort";`
   - `pub const MAX_DEVTOOLS_ACTIVE_PORT_BYTES: u64 = 4096;`
   - 解析结果结构体：
     ```rust
     #[derive(Debug, Clone, PartialEq, Eq)]
     pub struct DevToolsActivePortEndpoint {
         pub port: u16,
         pub browser_ws_path: String,
         pub browser_ws_url: Url,
     }
     ```
2. **启动前隔离目录准备与陈旧文件清理 `pub fn prepare_isolated_cdp_profile_dir(profile_dir: &Path) -> SplitFlowResult<PathBuf>`**：
   - 前置校验：`profile_dir` 必须为绝对路径（`!profile_dir.is_absolute()` 返回 `SplitFlowError::ContractViolation`）。
   - 符号链接防御：对 `profile_dir` 执行 `fs::symlink_metadata`；若存在且 `file_type().is_symlink()` 返回 `SplitFlowError::ProcessSupervision`；若存在且非目录（`!meta.is_dir()`）返回 `SplitFlowError::ProcessSupervision`；若不存在则以 `0o700` 权限创建目录。
   - 陈旧 `DevToolsActivePort` 清理：令 `active_port_path = profile_dir.join(DEVTOOLS_ACTIVE_PORT_FILENAME)`，调用 `fs::symlink_metadata(&active_port_path)`：
     - 若 `Err(NotFound)`：无需清理；
     - 若存在且 `!meta.file_type().is_symlink() && meta.is_dir()`：调用 `fs::remove_dir_all(&active_port_path)`；
     - 其他存在类型（普通文件、符号链接、FIFO 等）：调用 `fs::remove_file(&active_port_path)`（不跟随符号链接）。
   - 返回 `active_port_path`，确保子进程 `spawn` 前该路径 100% 不存在陈旧端口残留。
3. **纯函数严格解析 `pub fn parse_devtools_active_port(raw: &str) -> SplitFlowResult<DevToolsActivePortEndpoint>`**：
   - **字符合法性**：若 `raw.is_empty()` 或包含 `'\0'`，或包含除 `'\r'`、`'\n'` 外的任何 ASCII/Unicode 控制字符（`c.is_control() && c != '\r' && c != '\n'`），立即返回 `Err(SplitFlowError::Verifier(...))`。
   - **行切分规则**：按 `'\n'` 切分为行序列，每行仅剥离末尾单个可选 `'\r'`（`line.strip_suffix('\r').unwrap_or(line)`，**禁止**对首行或次行做宽松空白 `trim()`，防止接受前导/尾随空格或 Tab 注入）：
     - 必须至少包含 2 行（若仅有 1 行且无换行符，判定为截断残缺文件，拒绝）；
     - 第 3 行及之后若存在（`lines[2..]`），每行必须为空字符串 `""`（允许末尾带 1 个或多个空换行，但拒绝第 3 行出现任何非空额外内容）。
   - **首行（端口号 `port`）校验**：
     - `line0` 必须非空且所有字节均为 ASCII 十进制数字（`!line0.is_empty() && line0.bytes().all(|b| b.is_ascii_digit())`，拒绝 `+9222`、`-1`、`0x10`、空格）；
     - 解析为 `u16`（溢出 `> 65535` 如 `"65536"`、`"99999"` 直接拒绝），且必须满足 `1..=65535`（`port == 0` 明确拒绝）。
   - **次行（浏览器级 WebSocket 路径 `browser_ws_path`）校验**：
     - `line1` 必须非空，以单个 `'/'` 开头且**不得**以 `"//"` 开头（`line1.starts_with('/') && !line1.starts_with("//")`，阻断 scheme-relative 域名劫持）；
     - 不得包含 `'\\'`、`'\?'`（`'?'`）、`'#'` 或任何空白/控制字符（`!line1.chars().any(|c| c.is_whitespace() || c.is_control())`）；
     - 按 `'/'` 分段不得包含 `".."` 或 `"."` 路径穿越段（`!line1.split('/').any(|seg| seg == ".." || seg == ".")`）；
     - 拼接 `raw_ws = format!("ws://127.0.0.1:{port}{line1}")`，通过 `verify_cdp_ws_loopback_url_str(&raw_ws, Some(port))` 构造并二次校验 `browser_ws_url`（确保 `host == 127.0.0.1`、`port == port`、`path == line1`）。
   - **算例**：
     - 输入 `"54321\n/devtools/browser/3b5a1e7c-1234\n"` → `Ok(DevToolsActivePortEndpoint { port: 54321, browser_ws_path: "/devtools/browser/3b5a1e7c-1234", browser_ws_url: "ws://127.0.0.1:54321/devtools/browser/3b5a1e7c-1234" })`；
     - 输入 `"54321\r\n/devtools/browser/abc"`（Windows CRLF 且无尾换行）→ `Ok(port: 54321, ...)`；
     - 输入 `"0\n/devtools/browser/abc"` → `Err`（端口 0 非法）；
     - 输入 `"65536\n/devtools/browser/abc"` → `Err`（端口越界）；
     - 输入 `"54321"`（单行残缺）→ `Err`（缺少次行 WS 路径）；
     - 输入 `"54321\n//evil.com/devtools"` 或 `"54321\nws://evil.com:54321/x"` → `Err`（非法路径）。
4. **磁盘安全读取与错误分类契约 `pub fn read_devtools_active_port(profile_dir: &Path) -> SplitFlowResult<Option<DevToolsActivePortEndpoint>>`**：
   - **错误分类契约**：
     - **不可重试结构违规**统一返回 `Err(SplitFlowError::ProcessSupervision(...))`（与 `prepare_isolated_cdp_profile_dir` 及 `supervisor.rs::ensure_not_symlink` 一致），`negotiate_and_discover_cdp_endpoint` 捕获此变体时**立即中止**不重试；
     - **可重试瞬态内容/格式错误**（半写空文件、UTF-8 未闭合、单行残缺、端口或路径解析失败等）返回 `Err(SplitFlowError::Verifier(...))` 或 `Err(SplitFlowError::ContractViolation(...))`，允许在 `readiness_timeout` 内每 `50ms` 重试并保留 `last_parse_error`。
   - **防符号链接/FIFO TOCTOU 打开流程**：
     1. 先对 `target = profile_dir.join(DEVTOOLS_ACTIVE_PORT_FILENAME)` 调用 `fs::symlink_metadata(&target)`：
        - `Err(NotFound)` → 返回 `Ok(None)`（宿主尚未创建文件）；
        - `meta.file_type().is_symlink()` 或 `!meta.is_file()` → 返回 `Err(SplitFlowError::ProcessSupervision(...))`；
        - `meta.len() > MAX_DEVTOOLS_ACTIVE_PORT_BYTES` → 返回 `Err(SplitFlowError::ProcessSupervision(...))`；
     2. 打开文件时，在 Unix（`#[cfg(unix)]`）下通过 `OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)` 打开文件描述符（若 `open` 因并发替换为符号链接报错 `ELOOP` / `EFTYPE` 则映射为 `Err(SplitFlowError::ProcessSupervision(...))`；若因并发删除报错 `NotFound` 则返回 `Ok(None)`；`O_NONBLOCK` 确保即使被并发替换为命名管道 FIFO 也绝不阻塞 Tokio 线程）；
     3. 对已打开的句柄再次核验 `let fd_meta = file.metadata()?;`：若 `!fd_meta.is_file()` 或 `fd_meta.len() > MAX_DEVTOOLS_ACTIVE_PORT_BYTES`，立即返回 `Err(SplitFlowError::ProcessSupervision(...))`；
     4. 以最多 `MAX_DEVTOOLS_ACTIVE_PORT_BYTES + 1` 字节上限读取（`io::Read::take` 防并发追加膨胀），若实读字节数 `> MAX_DEVTOOLS_ACTIVE_PORT_BYTES` 返回 `Err(SplitFlowError::ProcessSupervision(...))`；转换为 UTF-8（非法 UTF-8 序列返回可重试 `Err(SplitFlowError::Verifier(...))`）后委托 `parse_devtools_active_port(&text)` 返回 `Ok(Some(endpoint))` 或内容解析错误。

---

### `DD-51-02`：零 TOCTOU 启动策略与外部自定义模板（`{cdp_port}` / 固定端口）兼容决策表（对应 `REQ-51-01`, `REQ-51-02`）

1. **端口协商模式枚举 `CdpPortNegotiation`**：
   ```rust
   #[derive(Debug, Clone, PartialEq, Eq)]
   pub enum CdpPortNegotiation {
       /// Direct attach to an externally running loopback CDP endpoint (no ProcessGroupGuard spawned).
       DirectAttach {
           cdp_port: u16,
           direct_ws_url: Option<Url>,
       },
       /// Default zero-TOCTOU mode (`--remote-debugging-port=0`): must discover port via `<profile_dir>/DevToolsActivePort`.
       AtomicDevToolsActivePort {
           profile_dir: PathBuf,
       },
       /// Backward-compatible custom command mode (`{cdp_port}` placeholder or explicit fixed `--remote-debugging-port=<1..=65535>`):
       /// accepts `<profile_dir>/DevToolsActivePort` if written, otherwise polls `127.0.0.1:<fallback_port>` directly.
       CompatibleFallback {
           profile_dir: PathBuf,
           fallback_port: u16,
       },
   }
   ```
2. **受管 Web Chromium 启动路径（`run_web_probe` & `build_web_chromium_args`）**：
   - 保持 `pub fn build_web_chromium_args(headless: bool, cdp_port: u16, profile_dir: &Path) -> Vec<String>` 公开签名不变；当传入 `cdp_port = 0` 时生成 `["--headless=new" / "--new-window", ..., "--no-first-run", "--no-default-browser-check", "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0", "--user-data-dir=<profile_dir>", "about:blank"]`。
   - `run_web_probe` 在非 Direct-Attach 模式下，对每个实例 `inst_idx in 0..effective_instances`：
     1. 获取 `profile_dir = layout.instance_profile_dir(inst_idx, effective_instances)?` 并执行 `prepare_isolated_cdp_profile_dir(&profile_dir)?`；
     2. **不再调用** `allocate_ephemeral_loopback_port()` 分配浏览器 CDP 端口，直接调用 `build_web_chromium_args(effective_headless, 0, &profile_dir)`；
     3. 使用 `CdpPortNegotiation::AtomicDevToolsActivePort { profile_dir }` 完成端口与 WebSocket 协商。
     - 注：本地共享 Web 静态/开发服务器（当 `start_command.is_some()` 时）的 HTTP `app_port` 仍按原逻辑绑定 `PORT` 环境变量，不属于 Chromium CDP 调试端口。
3. **Electron 启动计划决策表 `pub fn prepare_electron_launch_plan(...) -> SplitFlowResult<ElectronLaunchPlan>`**：
   - 输入：`start_command: Option<&[String]>`、`resolved_electron_bin: Option<&Path>`、`target_url_or_entry: Option<&str>`、`profile_dir: &Path`、`inst_idx: u8`、`effective_instances: u8`。
   - 前置校验：若 `start_command` 为 `Some(cmd)`，先调用 `validate_desktop_start_command(cmd, AppRuntimeKind::Electron)?`；且 `cmd[0]`（可执行程序名）不得包含未展开的 `{cdp_port}` 占位符（否则返回 `ContractViolation`）。
   - 扫描 `cmd[1..]` 中的占位符与显式 Chromium 远程调试参数：
     - 占位符检测：参数是否含 `{cdp_port}`，以及可选 `{user_data_dir}` / `{profile_dir}`；
     - 悬空标志与空值统一拦截：对 `--remote-debugging-address`、`--user-data-dir`、`--remote-debugging-port` 三类参数，若出现尾随无值双参数形式（即标志位于 `cmd` 末尾、缺少下一个 `<val>` token）或等号后为空值（如 `"--remote-debugging-port="`、`"--remote-debugging-address="`、`"--user-data-dir="`），一律立即返回 `Err(SplitFlowError::ContractViolation(...))`；
     - 显式 `--remote-debugging-address` 检测：识别 `--remote-debugging-address=<val>` 或双参数 `["--remote-debugging-address", "<val>"]`；若存在且 `<val> != "127.0.0.1"`，立即 Fail-Closed 返回 `SplitFlowError::ContractViolation`（禁止绑定 `0.0.0.0` 或外部网卡）；
     - 显式 `--user-data-dir` 检测：识别（展开 `{user_data_dir}` / `{profile_dir}` 后的）`--user-data-dir=<val>` 或 `["--user-data-dir", "<val>"]`；若存在且路径不等于当前实例 `profile_dir`，立即返回 `SplitFlowError::ContractViolation`（禁止逃逸任务级隔离 profile 目录或读取外部不可信 `DevToolsActivePort`）；
     - 显式 `--remote-debugging-port` 检测：识别（展开 `{cdp_port}` 前）`--remote-debugging-port=<val>` 或 `["--remote-debugging-port", "<val>"]`（若出现多次且值不一致，返回 `ContractViolation`）。

   | 分支场景 | 输入条件 | 生成的 `args` 与环境变量补充 | 选定的 `CdpPortNegotiation` |
   |---|---|---|---|
   | **E-1：默认受管 Electron** | `start_command == None` | `program = electron_bin`，`args = [entry_or_dot, "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0", "--user-data-dir=<profile_dir>"]` | `AtomicDevToolsActivePort { profile_dir }`（0 次端口预探测） |
   | **E-2：自定义命令（无 `{cdp_port}` 且无显式非零端口）** | `start_command == Some(cmd)`，不含 `{cdp_port}`，且无显式 `--remote-debugging-port`（或显式为 `0`） | 展开可选 `{user_data_dir}`/`{profile_dir}`；按需补齐缺失的 `--remote-debugging-address=127.0.0.1`、`--remote-debugging-port=0`、`--user-data-dir=<profile_dir>` | `AtomicDevToolsActivePort { profile_dir }`（兼容既有 `.splitflow/probe.json` Electron 包装命令并升级为零 TOCTOU） |
   | **E-3：`{cdp_port}` 占位符兼容模板** | `start_command == Some(cmd)`，任意参数包含 `{cdp_port}` | 调用 `allocate_ephemeral_loopback_port()` 获取 `fallback_port`；将参数中 `{cdp_port}` 替换为 `fallback_port`、`{user_data_dir}`/`{profile_dir}` 替换为 `profile_dir`；注入环境变量 `SPLITFLOW_CDP_PORT=<fallback_port>`；**仅当**参数中已出现 `--remote-debugging-` 前缀标志（表明宿主接受 Chromium CLI 参数）时才按需补齐缺失的 `--remote-debugging-address=127.0.0.1` 与 `--user-data-dir=<profile_dir>`（绝不向纯自定义脚本硬塞未知 Chromium CLI 标志，也绝不追加 `--remote-debugging-port=0` 覆盖 `{cdp_port}`） | `CompatibleFallback { profile_dir, fallback_port }` |
   | **E-4：显式固定非零 `--remote-debugging-port=<N>`** | `start_command == Some(cmd)`，不含 `{cdp_port}`，显式含 `--remote-debugging-port=<N>`（`N in 1..=65535`） | 若 `effective_instances > 1`，返回 `ContractViolation`（多实例禁止硬编码同一固定端口）；否则保留原端口 `N`，按需补齐缺失的 `--remote-debugging-address=127.0.0.1` 与 `--user-data-dir=<profile_dir>`，注入 `SPLITFLOW_CDP_PORT=<N>` | `CompatibleFallback { profile_dir, fallback_port: N }` |
   | **E-5：非法端口、悬空/空值标志或冲突参数** | `--remote-debugging-port=abc/70000/-1`、尾随缺值或空 `=` 的 `--remote-debugging-{port,address}` / `--user-data-dir`，或同时硬编码不同于 `{cdp_port}` 的固定端口 | 不启动任何子进程，直接返回 `Err(SplitFlowError::ContractViolation(...))` | 拒绝执行 |

4. **统一端点协商与页面 WebSocket 发现 `negotiate_and_discover_cdp_endpoint`**：
   - 在 `readiness_timeout` 截止时间（`deadline = Instant::now() + timeout`）内以 `READINESS_POLL_INTERVAL = 50ms` 循环：
     1. 若关联了 `guard_idx`，先调用 `guards[idx].check_early_exit(kill_grace).await?`；若宿主已提前退出：
        - 在 `AtomicDevToolsActivePort` 或 `CompatibleFallback` 下做最后一次 `read_devtools_active_port` 检查以附带精确解析错误上下文（若有），随后立即返回 `Err(SplitFlowError::Verifier(...))`。
     2. 根据 `CdpPortNegotiation` 确定当前轮次候选 `(candidate_port, active_port_browser_ws)`：
        - `DirectAttach { cdp_port, .. }` → `Some((cdp_port, None))`；
        - `AtomicDevToolsActivePort { profile_dir }` → 调用 `read_devtools_active_port(profile_dir)`：
          - 若返回 `Err(SplitFlowError::ProcessSupervision(e))`（符号链接、非普通文件、超过 `4096` 字节）：**立即**返回 `Err(SplitFlowError::ProcessSupervision(e))`，不继续轮询；
          - 若为 `Ok(None)`（文件尚未生成）：记录状态等待下一轮 `50ms`；
          - 若返回 `Err(SplitFlowError::Verifier(_))` 或 `Err(SplitFlowError::ContractViolation(_))`（普通文件瞬态半写或内容格式错误）：记录 `last_parse_error = Some(err_msg)` 并等待下一轮 `50ms`；若直到宿主退出或超时仍未出现合法文件，在最终错误消息中完整保留 `last_parse_error`；
          - 若为 `Ok(Some(ep))`：得到 `Some((ep.port, Some(ep.browser_ws_url)))`。
        - `CompatibleFallback { profile_dir, fallback_port }` → 调用 `read_devtools_active_port(profile_dir)`：
          - 若返回 `Err(SplitFlowError::ProcessSupervision(e))`：**立即**返回 `Err(SplitFlowError::ProcessSupervision(e))`；
          - 若为 `Ok(Some(ep))`：优先采用 `Some((ep.port, Some(ep.browser_ws_url)))`；
          - 若为 `Ok(None)`（外部自定义宿主未写 `DevToolsActivePort`）：使用 `Some((fallback_port, None))`；
          - 若文件已存在但内容解析失败（`Verifier` / `ContractViolation`）：记录 `last_parse_error = Some(err_msg)` 并**拒绝**静默回退到 `fallback_port`（防止损坏/恶意 `DevToolsActivePort` 被掩盖），等待下一轮原子写完或超时报错。
     3. 当本轮获得 `Some((cdp_port, active_browser_ws))` 时，向 `http://127.0.0.1:{cdp_port}/json/version` 发起探测：
        - 若 `require_electron == true`，保持既有 Electron 反欺骗校验（`Browser` 或 `User-Agent` 必须包含 `"Electron/"`，否则立即 Fail-Closed 返回 `Err`）；
        - 若 `active_browser_ws` 为 `None` 且 `/json/version` 响应包含字符串字段 `"webSocketDebuggerUrl"`，尝试通过 `verify_cdp_ws_loopback_url_str(ver_ws, Some(cdp_port))` 提取并校验为可选 `browser_ws_url`（若 `/json/version` 返回了非 `127.0.0.1` 或端口不匹配的 `webSocketDebuggerUrl`，立即 Fail-Closed 返回 `Err`！）；若 `active_browser_ws` 已由 `DevToolsActivePort` 给出且 `/json/version` 同时返回了 `"webSocketDebuggerUrl"`，同样校验 `/json/version` 的 `"webSocketDebuggerUrl"` 满足 `verify_cdp_ws_loopback_url_str(..., Some(cdp_port))`；
        - 若为 `DirectAttach` 且指定了 `direct_ws_url = Some(ws)`：调用 `verify_cdp_ws_loopback_url(&ws, Some(cdp_port))?` 后返回 `(cdp_port, ws, browser_ws_url)`；
        - 否则请求 `http://127.0.0.1:{cdp_port}/json/list`，查找首个 `"type" == "page"` 的目标，读取 `"webSocketDebuggerUrl"` 并调用 `verify_cdp_ws_loopback_url_str(ws_str, Some(cdp_port))?`，成功即返回 `(cdp_port, page_ws_url, browser_ws_url)`。

---

### `DD-51-03`：`ws://127.0.0.1:<port>/...` 严格回环地址与端口一致性守卫（对应 `REQ-51-01`）

1. **校验函数签名与精确判定规则（`cdp_client.rs`）**：
   - `pub fn verify_cdp_ws_loopback_url_str(raw: &str, expected_port: Option<u16>) -> SplitFlowResult<(Url, u16)>`
   - `pub fn verify_cdp_ws_loopback_url(ws_url: &Url, expected_port: Option<u16>) -> SplitFlowResult<u16>`
   - 判定条件（任一不满足均返回 `Err(SplitFlowError::ContractViolation(...))`）：
     1. **空白/控制字符拦截**：`raw`（在 `_str` 入口）不得含前导/尾随空白、内部空白、控制字符或反斜杠 `'\\'`；且原始权威部分必须显式写出 `ws://127.0.0.1:<digits>/`（不依赖默认 80 端口省略，即使目标端口为 `80` 也必须在字符串中显式写 `:80`）。
     2. **协议锁定**：`ws_url.scheme() == "ws"`（拒绝 `wss`、`http`、`https`、`file` 等）。
     3. **禁止凭据**：`ws_url.username().is_empty() && ws_url.password().is_none()`。
     4. **严格 IPv4 `127.0.0.1` 锁定**：`ws_url.host() == Some(url::Host::Ipv4(Ipv4Addr::LOCALHOST))`（**拒绝** `localhost` 域名、`[::1]`、`0.0.0.0`、`127.0.0.2` 及一切外部主机，消除 `/etc/hosts` 或双栈解析歧义）。
     5. **端口范围与一致性**：
        - 在 `_str` 入口中，直接从 `"ws://127.0.0.1:"` 后的十进制数字段解析 `explicit_port: u16`，要求 `1..=65535`；
        - 在 `&Url` 入口中，取 `let port = match ws_url.port() { Some(p) if p >= 1 => p, None if expected_port == Some(80) => 80, _ => return Err(ContractViolation("...missing explicit port...")) };`（兼顾 `url::Url` 对默认端口 `:80` 的归一化行为，同时在无 `expected_port == Some(80)` 时拒绝未显式带端口的 `ws://127.0.0.1/devtools/...`）；
        - 若 `expected_port` 为 `Some(exp)`：要求 `exp >= 1 && port == exp`，否则拒绝并指明期望端口 `exp` 与实际端口 `port`。
     6. **路径与 Fragment 约束**：`ws_url.path().starts_with('/') && !ws_url.path().starts_with("//")`，路径分段不含 `".."` 或 `"."`，`!ws_url.path().contains('\\')`，且 `ws_url.fragment().is_none()`。
2. **全链路强制接入点与 `expected_port` 贯通（兼顾 `:80` 默认端口归一化）**：
   - 新增 `CdpSession::connect_with_expected_port(ws_url: &Url, expected_port: Option<u16>, timeout: Duration) -> SplitFlowResult<Self>`：建连前首行调用 `verify_cdp_ws_loopback_url(ws_url, expected_port)?`；
   - 保持 `CdpSession::connect(ws_url, timeout)` 公开签名不变，内部直接委托 `Self::connect_with_expected_port(ws_url, None, timeout)`（纵深防御：未提供已验证端口上下文时拒绝一切省略端口的 `Url`，包括无显式 `:port` 的 `ws://127.0.0.1/devtools/...`）；
   - 已从原始字符串完成显式端口校验的内部链路统一传入 `Some(cdp_port)` 调用 `CdpSession::connect_with_expected_port(&ws_url, Some(cdp_port), ...)`，彻底消除 `url::Url` 对 `ws://127.0.0.1:80/...` 剥离 `:80` 后的重校验冲突：
     - `CdpSession::switch_window_session` / `switch_window`：先调 `verify_cdp_ws_loopback_url_str(&ws_str, Some(cdp_port))?`，再调 `CdpSession::connect_with_expected_port(&matched_ws, Some(cdp_port), remaining)`；
     - `launcher.rs`：`run_electron_probe`、`run_web_probe`（含 `direct_ws_target` 先经 `verify_cdp_ws_loopback_url_str(raw, None)?` 提取 `(parsed_ws, cdp_port)` 后传入 `Some(cdp_port)`）及 `negotiate_and_discover_cdp_endpoint` 后的页面建连；
     - `send_browser_close_to_endpoint(browser_ws_url, expected_port, timeout)`：直接调用 `CdpSession::connect_with_expected_port(browser_ws_url, expected_port, connect_timeout)`。

---

### `DD-51-04`：`Browser.close` 优雅退出窗口与 `ProcessGroupGuard` 强杀兜底（对应 `REQ-51-03`, `REQ-51-04`）

1. **短超时常量、`PendingRpcMap` 断连零等待感知与 CDP 客户端关闭原语（`cdp_client.rs`）**：
   - `pub const DEFAULT_BROWSER_CLOSE_TIMEOUT: Duration = Duration::from_millis(400);`（严格处于 Issue #51 指定的 `300ms..=500ms` 窗口中心）。
   - **`CdpSession` 读写断连原子状态（修复死 reader 挂起）**：
     - 将 `CdpSession.pending` 升级为 `Arc<Mutex<PendingRpcMap>>`（含 `closed: bool` 与 `callers: HashMap<u64, oneshot::Sender<Result<Value, String>>>`）；
     - 无论 `reader_handle` 读取结束/出错退出，还是 `writer_handle` 执行 `ws_sink.send` 遇到写入错误退出，均立即获取锁置 `closed = true` 并排空唤醒所有挂起 `callers`（以明确前缀 `"[socket_closed] CDP WebSocket closed before response"` 通知发送后才断连的在途请求）；
     - `send_command` 在插入 `id` 前检查 `if map.closed`：若连接在发送前已断开，**0ms 立即返回** `Err(SplitFlowError::Verifier(format!("CDP WebSocket already closed before sending '{method}'")))`，绝不向已失活会话投入 `pending` 等待超时。
   - **区分应答与发送后断连的关闭返回类型 `BrowserCloseOutcome`**：
     ```rust
     #[derive(Debug, Clone, Copy, PartialEq, Eq)]
     pub enum BrowserCloseOutcome {
         /// Host explicitly replied with JSON-RPC `{"id": ..., "result": {}}`.
         Acknowledged,
         /// Command was queued onto a live WebSocket which then hit EOF before JSON-RPC reply.
         SocketClosedAfterSend,
     }
     ```
   - `CdpSession::request_browser_close(&self, timeout: Duration) -> SplitFlowResult<BrowserCloseOutcome>`：
     - 若 `timeout.is_zero()`，直接返回 `Err(SplitFlowError::Verifier("Browser.close timed out".into()))`；
     - 调用 `self.send_command("Browser.close", json!({}), timeout).await`：
       - `Ok(_)` → 返回 `Ok(BrowserCloseOutcome::Acknowledged)`；
       - 若报错为发送后对端立即关闭连接（携带 `"[socket_closed]"` 标记）→ 返回 `Ok(BrowserCloseOutcome::SocketClosedAfterSend)`；
       - 若发送前连接已断（`"already closed before sending"` / `"channel closed while sending"`）、返回明确 JSON-RPC 错误（`"CDP command 'Browser.close' failed: ..."`）或超时（`"timed out"`）→ 返回 `Err(...)`。
   - `pub async fn send_browser_close_to_endpoint(browser_ws_url: &Url, expected_port: Option<u16>, timeout: Duration) -> SplitFlowResult<BrowserCloseOutcome>`：
     - 在单次 `deadline = Instant::now() + timeout` 预算内调用 `CdpSession::connect_with_expected_port(browser_ws_url, expected_port, remaining).await?`（内部首行执行 `verify_cdp_ws_loopback_url(browser_ws_url, expected_port)?`），再以剩余时间调用 `sess.request_browser_close(remaining).await`，随后立即 `drop(sess)` 关闭客户端套接字。
2. **`ProcessGroupGuard` 优雅退出挂钩与防饥饿两阶段回收（`process_guard.rs`）**：
   - 新增挂钩描述结构：
     ```rust
     #[derive(Clone)]
     pub struct CdpGracefulShutdown {
         pub session: Option<Arc<CdpSession>>,
         pub browser_ws_url: Option<Url>,
         pub expected_port: u16,
     }
     ```
   - `ProcessGroupGuard` 新增字段 `cdp_graceful_shutdown: Option<CdpGracefulShutdown>`（`spawn` 时初始化为 `None`）及方法：
     - `pub fn set_cdp_graceful_shutdown(&mut self, hook: CdpGracefulShutdown)`
     - `pub fn has_cdp_graceful_shutdown(&self) -> bool`
     - `pub async fn wait_graceful_exit(&mut self, grace: Duration) -> SplitFlowResult<Option<Option<i32>>>`：
       - **不发送任何信号**；若 `self.reaped` 为 `true`，清理 `scratch_dirs` 并返回 `Ok(Some(None))`；
       - 在 `deadline = Instant::now() + grace` 循环中，**每轮迭代首先非阻塞轮询** `leader_rx.try_recv()`（与既有 `check_early_exit` 一致，确保 `grace == Duration::ZERO` 时确定性捕获已退出 leader，无伪随机分支），若 `self.leader_exited && !has_live_non_zombie_members(self.pgid)`，立即执行 `let code = self.reap_and_drain().await?; self.cleanup_scratch_dirs(); return Ok(Some(code));`；
       - 若已到达 `deadline`（含 `grace == Duration::ZERO` 首轮未退出），**不修改** `self.reaped`（保持 `pgid` 被内核 `WNOWAIT` 锁定），立即返回 `Ok(None)`；
       - 否则取非零步长 `step = deadline.saturating_duration_since(Instant::now()).min(GRACE_POLL_INTERVAL)`，当 `!self.leader_exited` 时以 `tokio::select! { biased; _ = rx => ..., _ = tokio::time::sleep(step) => {} }` 等待，当 `self.leader_exited` 时直接 `tokio::time::sleep(step).await` 等待子孙进程排空。
     - `pub async fn shutdown_with_cdp_grace(&mut self, browser_close_timeout: Duration, kill_grace: Duration) -> SplitFlowResult<Option<i32>>`：
       1. 若 `self.reaped`：`self.cleanup_scratch_dirs(); return Ok(None);`
       2. 取出 `let hook_opt = self.cdp_graceful_shutdown.take();`（确保 `Arc<CdpSession>` 在退出本函数前必然释放，不泄漏后台 WebSocket 读写任务）。
       3. 若 `let Some(mut hook) = hook_opt`：
          - 先做一次零等待 `if let Some(code) = self.wait_graceful_exit(Duration::ZERO).await? { drop(hook); return Ok(code); }`（宿主已自行退出则直接回收）；
          - 设定单一外层总优雅预算截止时刻 `let deadline = Instant::now() + browser_close_timeout;`（默认 `400ms`）；
          - **步骤 A（优先复用活跃 `CdpSession` 发送 `Browser.close`，预留回退预算防饥饿）**：
            - 若 `let Some(sess) = hook.session.take()`：当 `hook.browser_ws_url.is_some()` 时，将步骤 A 单次 RPC 超时上限设为 `step_a_budget = deadline.saturating_duration_since(Instant::now()).min(browser_close_timeout * 3 / 8).max(Duration::from_millis(1))`（在默认 `400ms` 下最多占用 `150ms`，确保页面渲染线程假死时仍为步骤 B 浏览器级端点回退与步骤 C 退出等待留足 `~250ms`；若页面连接此前已断开，`PendingRpcMap.closed` 更是 `0ms` 立即返回 `Err`）；无 `browser_ws_url` 时则使用全部剩余 `deadline`；
            - 调用 `let primary_res = sess.request_browser_close(step_a_budget).await;`，随后立即 `drop(sess)` 关闭页面 WebSocket；
          - **步骤 B（按需回退浏览器级 `browser_ws_url`）**：
            - 触发条件（当 `let Some(b_ws) = hook.browser_ws_url.take()` 时）：
              1. 未持有活跃 `session`，或 `primary_res.is_err()`（含页面连接已提前关闭、JSON-RPC 报错或页面目标 `150ms` 无响应）；**或**
              2. `primary_res == Ok(BrowserCloseOutcome::SocketClosedAfterSend)`（仅观察到页面套接字 EOF，需确认究竟是整机正在退出还是仅单页面断开）：此时先调用 `wait_graceful_exit(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now()))).await?`，若已退出则直接返回 `Ok(code)`，若 `50ms` 后宿主进程组仍存活则同样触发步骤 B！
            - 触发步骤 B 且 `Instant::now() < deadline` 且进程组仍存活时，以剩余预算 `rem = deadline.saturating_duration_since(Instant::now())` 调用 `let _ = send_browser_close_to_endpoint(&b_ws, Some(hook.expected_port), rem).await;`；
          - **步骤 C（等待进程组自然退出与刷盘释放目录锁）**：以剩余预算 `rem = deadline.saturating_duration_since(Instant::now())` 调用 `if let Some(code) = self.wait_graceful_exit(rem).await? { return Ok(code); }`；
          - 记录 `tracing::debug!(pgid = self.pgid, "CDP Browser.close grace window expired; falling back to signal shutdown")`；
       4. **步骤 D（信号强杀兜底）**：调用既有 `self.shutdown(kill_grace).await`（`SIGTERM(-pgid) -> kill_grace -> SIGKILL(-pgid) -> reap_and_drain -> cleanup_scratch_dirs`）。
3. **`launcher.rs` 与 `verifier.rs` 生命周期衔接**：
   - 在 `launcher.rs` 的 `run_electron_probe` 与 `run_web_probe` 中：
     - 仅当 `host_guard_idx` 为 `Some(g_idx)`（即本探针受管拉起的子进程组）时：
       - 在 `negotiate_and_discover_cdp_endpoint` 成功后（即使后续 `CdpSession::connect` / `enable_domains` / `reload_and_wait` 中途报错返回前），若已获得 `browser_ws_url`，立即在 `guards[g_idx]` 登记初始 `CdpGracefulShutdown { session: None, browser_ws_url: browser_ws_url.clone(), expected_port: cdp_port }`；
       - 在 `CdpSession::connect` 成功后，包装为 `Arc<CdpSession>` 并更新 `guards[g_idx].set_cdp_graceful_shutdown(CdpGracefulShutdown { session: Some(Arc::clone(&session)), browser_ws_url, expected_port: cdp_port })`；
       - 在 `execute_cdp_steps` 执行 `ProbeActionKind::SwitchWindow` 切换到新窗口 `CdpSession` 时，调用 `switch_window_session` 生成新 `Arc<CdpSession>` 替换 `inst.session` 并同步刷新 `guards[g_idx]` 的 `CdpGracefulShutdown`！
     - 当 `host_guard_idx` 为 `None`（Direct-Attach 外部宿主）时，不创建 `ProcessGroupGuard`，也不发送 `Browser.close`。
   - 在 `verifier.rs` 的 `execute_probe_session` 中：
     - 收尾阶段按 `for guard in guards.iter_mut().rev()` 逆序遍历：
       - 当 `stopped_reason.is_none() && guard.has_cdp_graceful_shutdown()` 时（覆盖探针正常完成、断言失败、早退清理及超时收尾，使受管浏览器均优先获得 `400ms` `Browser.close` 刷盘解锁机会；而用户显式调用 `stop_job` 紧急熔断时 `stopped_reason.is_some()` 直接走立即信号终止），调用 `guard.shutdown_with_cdp_grace(DEFAULT_BROWSER_CLOSE_TIMEOUT, config.kill_grace_period).await`；
       - 否则调用 `guard.shutdown(config.kill_grace_period).await`；
     - 随后保持 `guards.clear(); cleanup_job_scratch(&layout);` 与 `WorktreePuritySnapshot::detect_polluted_files` 终态裁决优先级 100% 不变（`Browser.close` 是否超时回退强杀不影响已完成探针的 `JobStatus::Succeeded` / `Failed` 业务判定）。

---

## 5. 状态机与并发不变量

### 5.1 受管 CDP 宿主生命周期状态转换

| 当前状态 | 触发事件 | 下一状态 | 关键不变量 |
|---|---|---|---|
| `Init` | `prepare_isolated_cdp_profile_dir` | `ProfilePrepared` | `profile_dir` 权限 `0o700`、非符号链接、`DevToolsActivePort` 不存在 |
| `ProfilePrepared` | `ProcessGroupGuard::spawn` | `Spawned` | 独立进程组 `pgid == leader_pid`，内核 `waitid(WNOWAIT)` 锁定 `pgid` |
| `Spawned` | `negotiate_and_discover_cdp_endpoint` 成功 | `EndpointNegotiated` | `cdp_port in 1..=65535`，`page_ws_url` 与可选 `browser_ws_url` 均锁定 `127.0.0.1:<cdp_port>` |
| `EndpointNegotiated` | `CdpSession::connect` + `set_cdp_graceful_shutdown` | `SessionActive` | `guards[g_idx]` 持有当前活跃 `Arc<CdpSession>`（随 `SwitchWindow` 原子替换） |
| `SessionActive` / `EndpointNegotiated` | 探针结束且 `stopped_reason.is_none()` | `GracefulClosing` | 发送 `Browser.close`，总宽限窗口 `<= 400ms`，期间不发 `SIGTERM` |
| `GracefulClosing` | `400ms` 内 leader 与 `-pgid` 全部成员自然退出 | `Reaped` | 0 信号强杀、`reap_and_drain` + `cleanup_scratch_dirs` 完成 |
| `GracefulClosing` / `Spawned` | `400ms` 届满仍存活，或 `stop_job` 触发 | `ForceKilling` → `Reaped` | `SIGTERM(-pgid) -> kill_grace_period -> SIGKILL(-pgid)`，0 僵尸进程、0 残留目录 |

### 5.2 并发与多实例隔离

- 多实例探针（`instances = 2`）下，`inst_idx = 0` 使用 `<job_dir>/profile-0` 与 `<job_dir>/tmp-0`，`inst_idx = 1` 使用 `<job_dir>/profile-1` 与 `<job_dir>/tmp-1`；各自独立传入 `--remote-debugging-port=0` 并读取各自目录下的 `DevToolsActivePort`，彻底消除双实例并行启动时的临时端口碰撞风险。
- 幂等性：`ProcessGroupGuard::shutdown_with_cdp_grace` 与 `shutdown` 均以 `self.reaped` 与 `self.cdp_graceful_shutdown.take()` 保护，重复调用及 `Drop` 均 100% 幂等。

---

## 6. 故障处理、超时与恢复

1. **宿主写 `DevToolsActivePort` 期间的半写竞态（Partial Write Race）**：
   - 若轮询恰好读到 `0` 字节或仅有首行无换行符，视为瞬态未写完，保留 `last_parse_error` 在 `50ms` 后重试，直到读到完整合法的两行并连通 `/json/version`，或 `readiness_timeout` 超时返回携带 `last_parse_error` 的明确诊断。
2. **符号链接或超大 `DevToolsActivePort` 投毒**：
   - `symlink_metadata` 发现符号链接、非普通文件或 `len > 4096` 时不重试、立即中止探针并进入进程组回收，阻断任意文件读取与内存放大攻击。
3. **`Browser.close` 异常分支**：
   - **WebSocket 提前 EOF**：宿主收到 `Browser.close` 后立即退出关闭 TCP 连接，不报错，直接进入 `wait_graceful_exit` 回收子进程；
   - **Page Target 不支持 `Browser.close`**：在 `400ms` 剩余预算内自动回退连接 `DevToolsActivePort` 次行给出的 `browser_ws_url`（`/devtools/browser/<guid>`）补发 `Browser.close`；
   - **宿主卡死不响应 `Browser.close` 或退而不死（孤儿渲染/GPU 子进程残留）**：`has_live_non_zombie_members(pgid)` 持续检测整个进程组，只要 leader 或任意子孙进程在 `400ms` 后仍存活，立即升级 `SIGTERM -> kill_grace_period -> SIGKILL`，保证 0 僵尸残留。
4. **任务级 `Drop` 兜底**：
   - 若异步任务被 Tokio runtime 意外 abort，`ProcessGroupGuard::drop` 仍无条件向未回收的 `-pgid` 发送 `SIGKILL` 并删除 `scratch_dirs`。

---

## 7. 接口兼容性与可观测性

- **`splitflow-core` 与 MCP 协议兼容性**：100% 零改动，`LocalVerifierAdapter`、`IntegrationProbeSpec`、`contracts/mcp-tools.schema.json` 二进制与 JSON 契约完全保持不变。
- **`splitflow-verifier-cdp` 公开导出兼容性**：
  - 保留所有既有重导出函数与类型（包括 `allocate_ephemeral_loopback_port`、`build_web_chromium_args`、`CdpSession::switch_window`）；
  - 在 `crates/splitflow-verifier-cdp/src/lib.rs` 新增重导出：`DEVTOOLS_ACTIVE_PORT_FILENAME`、`MAX_DEVTOOLS_ACTIVE_PORT_BYTES`、`DevToolsActivePortEndpoint`、`CdpPortNegotiation`、`ElectronLaunchPlan`、`prepare_isolated_cdp_profile_dir`、`parse_devtools_active_port`、`read_devtools_active_port`、`prepare_electron_launch_plan`、`DEFAULT_BROWSER_CLOSE_TIMEOUT`、`BrowserCloseOutcome`、`verify_cdp_ws_loopback_url`、`verify_cdp_ws_loopback_url_str`、`send_browser_close_to_endpoint`、`CdpGracefulShutdown`。
- **可观测性**：
  - `DevToolsActivePort` 协商超时或格式被拒时，将具体拒绝原因写入 `JobSnapshot.metadata["failure_reason"]`；
  - `Browser.close` 超时转入信号强杀时通过 `tracing::debug!` 记录 `pgid`，强杀异常仍通过 `tracing::warn!` 记录，不泄露任何 token 或环境变量敏感信息。

---

## 8. 发布与回退前提、风险与设计决定依据

- **发布与回退前提**：
  - 纯本机单 crate 内部升级，无数据库/磁盘持久化 schema 变更（`snapshot.json` 结构不变）；若需回退，直接 revert 对应实现 PR 提交即可无状态回滚。
- **关键设计决定及依据**：
  1. **为何优雅退出超时选定 `400ms` 并共享单一 `deadline`**：Issue #51 明确建议 `300ms~500ms` 短超时；正常本机回环 `Browser.close` + Chromium profile 解锁退出通常在 `10ms~120ms` 内完成，而卡死宿主至多增加 `400ms` 即进入既有 `SIGTERM/SIGKILL` 流水线，既消除句柄残留又不会拖慢异常任务熔断。
  2. **为何 `{cdp_port}` 自定义非 Chromium 脚本不强行追加 `--remote-debugging-*` 参数**：外部包装脚本（如 Python `argparse` 或自定义启动器）可能严格校验未知 CLI 参数；仅在显式出现 `--remote-debugging-` 参数或走默认受管 Chromium/Electron 模式时注入标准 Chromium 调试标志，并通过 `{cdp_port}` + `SPLITFLOW_CDP_PORT` 双通道传递端口，实现最高向后兼容性。
  3. **为何 Direct-Attach 模式不发送 `Browser.close`**：Direct-Attach 连接的是调用方自行维护的外部常驻实例（且同一外部实例可能被连续多次探针复用，如既有 `tc03`），探针未持有其 `ProcessGroupGuard` 所有权，绝不能越权关闭外部进程。
