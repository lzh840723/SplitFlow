# Issue #51 测试设计书 — `DevToolsActivePort` 协商、回环一致性与 `Browser.close` 优雅退出验证

> **当前状态**：`design-ready`（与 `design.md`、`traceability.json` 同属 `dflow` v3 设计冻结包；所有预期判据先于实现冻结，均基于独立 Oracle）

---

## 1. 测试策略、环境与通过门槛

- **测试分层**：
  1. **确定性纯函数与边界/对抗单测（Unit & Adversarial Boundary）**：直接验证 `prepare_isolated_cdp_profile_dir`、`parse_devtools_active_port`、`read_devtools_active_port`、`prepare_electron_launch_plan` 与 `verify_cdp_ws_loopback_url[_str]` 的正反样例与文件系统安全边界。
  2. **真实子进程组 + 原生 Loopback Socket/WebSocket 端到端探针集成测试（Subprocess & Protocol Integration）**：使用真实 Unix 子进程组（Python 轻量原生 TCP/HTTP/WebSocket 模拟 Chromium / Electron 宿主及子孙进程）端到端驱动 `CdpProbeVerifier::dispatch_probe`，由外部独立 witness 文件、信号捕获计数、内核进程存活探测（`kill(pid, 0)` / `has_live_non_zombie_members`）及磁盘目录检查构成独立 Oracle。
  3. **全仓回归门禁（Workspace Regression）**：验证既有 `tc01`..`tc59_05`、`splitflow-core`、`splitflow-tauri-qa`、`splitflowd` 等全部单测与集成测试零回归。
- **专项测试方法适用性说明**：
  - **独立答案（Independent Oracle）**：适用——所有端口协商、CLI 参数序列、WebSocket URL 合法性、信号接收次数与进程树存活状态均由独立手算/OS 内核状态与子进程外部 witness 文件验证，绝不调用被测函数自证。
  - **状态机与故障注入（State Machine & Fault Injection）**：适用——覆盖陈旧 `DevToolsActivePort` 预置死端口、半写截断后原子补全、永久损坏/符号链接 `DevToolsActivePort`、页面 WS 拒绝 `Browser.close` 回退浏览器级 WS、宿主忽略 `Browser.close` 且忽略 `SIGTERM` 派生子孙进程等故障注入。
  - **针对性变异分析（Targeted Mutation Verification）**：适用——针对 4 个核心安全/正确性条件设定必杀变异点（见 §3），实现后逐项核验若反转条件测试必红，禁止任何等效放水断言。
  - **历史市场数据回放 / 跨语言浮点对账**：不适用——本模块为本机浏览器进程与 CDP WebSocket 监管器，无金融行情或跨语言数值计算。
- **执行环境与门禁命令**：
  - 单 crate 快速验证：`cargo test -p splitflow-verifier-cdp`（退出码 `0`，0 failed，0 skipped 关键用例）
  - 全仓交付与集成门禁：`cargo test --workspace`（退出码 `0`，全仓 100% 通过）

---

## 2. 测试用例规格矩阵（`TC-51-01` .. `TC-51-05`）

### `TC-51-01`：`DevToolsActivePort` 解析、陈旧清理与 `ws://127.0.0.1:<port>/...` 严格回环校验单测

- **覆盖条款**：`REQ-51-01` → `DD-51-01`, `DD-51-03`
- **风险目标**：恶意、残缺、符号链接或非 `127.0.0.1` 的 `DevToolsActivePort` / `webSocketDebuggerUrl` 导致 SSRF、越界端口连接、任意文件读取或陈旧死端口误连。
- **测试层级与位置**：单元测试，`crates/splitflow-verifier-cdp/src/lib.rs`（`tests::tc51_01_devtools_active_port_parser_profile_prep_and_strict_ws_loopback`）
- **前置状态与确定输入**：
  1. **合法解析样例**：
     - `"54321\n/devtools/browser/3b5a1e7c-1234\n"`（标准 LF + 尾换行）
     - `"1\r\n/devtools/browser/min-port"`（CRLF 无尾换行，下界端口 `1`）
     - `"65535\n/devtools/browser/max-port\n\n"`（上界端口 `65535` + 末尾空换行）
     - `"80\n/devtools/browser/http-default-port"`（默认 80 端口归一化边界）
  2. **非法/残缺/恶意 `DevToolsActivePort` 样例（共 14 类）**：
     - 空串 `""`；仅单行无换行 `"9222"`；次行为空 `"9222\n"`；端口 `"0\n/devtools/browser/x"`；端口溢出 `"65536\n/devtools/browser/x"`；非纯数字端口 `" 9222\n/devtools/browser/x"`、`"+9222\n/devtools/browser/x"`、`"-1\n/devtools/browser/x"`；非 `'/'` 开头路径 `"9222\nws://evil.com:9222/x"`；scheme-relative `"9222\n//evil.com/devtools"`；路径穿越 `"9222\n/devtools/../etc/passwd"`；含查询/fragment/反斜杠/空格 `"9222\n/devtools/browser/x?tok=1"`、`"9222\n/devtools/browser/x#f"`、`"9222\n/devtools\\browser"`、`"9222\n/devtools/browser/a b"`；第 3 行含非空垃圾 `"9222\n/devtools/browser/x\nextra"`；含 NUL `"9222\n/devtools/\0x"`。
  3. **磁盘读取与陈旧清理夹具（`TempDir`）**：
     - 在 `profile_dir` 预置陈旧 `DevToolsActivePort`（内容 `"12345\n/devtools/browser/stale"`）后调用 `prepare_isolated_cdp_profile_dir(&profile_dir)`；
     - 在 `profile_dir` 放置指向外部秘密文件的符号链接 `DevToolsActivePort` 后调用 `read_devtools_active_port(&profile_dir)`，再调用 `prepare_isolated_cdp_profile_dir(&profile_dir)` 验证符号链接本体被移除且外部目标文件完好无损；
     - 在 `profile_dir` 写入 `5000` 字节（`> 4096`）的超大 `DevToolsActivePort` 调用 `read_devtools_active_port(&profile_dir)`。
  4. **`verify_cdp_ws_loopback_url[_str]` 与 `CdpSession::connect[_with_expected_port]` 校验样例**：
     - 合法：`("ws://127.0.0.1:9222/devtools/page/1", Some(9222))`、`("ws://127.0.0.1:80/devtools/browser/1", Some(80))`（以及对归一化后的 `&Url` 调用 `verify_cdp_ws_loopback_url(&url_80, Some(80))` 返回 `Ok(80)`，而 `verify_cdp_ws_loopback_url(&url_80, None)` / `CdpSession::connect(&url_80, ...)` 返回 `Err(ContractViolation)`）；
     - 非法：`ws://localhost:9222/devtools/page/1`、`ws://[::1]:9222/devtools/page/1`、`ws://0.0.0.0:9222/devtools/page/1`、`wss://127.0.0.1:9222/devtools/page/1`、`http://127.0.0.1:9222/devtools/page/1`、`ws://user@127.0.0.1:9222/devtools/page/1`、`("ws://127.0.0.1/devtools/page/1", None)`、`("ws://127.0.0.1/devtools/page/1", Some(80))`（原始字符串缺显式 `:80` 即使 `expected_port == Some(80)` 也必须被 `verify_cdp_ws_loopback_url_str` 拒绝）、`("ws://127.0.0.1:9222/devtools/page/1", Some(9223))`（端口不一致）、`ws://127.0.0.1:9222//evil.com/p`、`ws://127.0.0.1:9222/devtools/page/1#frag`。
- **精确预期输出与独立 Oracle**：
  - 4 个合法 `DevToolsActivePort` 精确返回对应 `port`（`54321`、`1`、`65535`、`80`）、`browser_ws_path` 与 `ws://127.0.0.1:<port><path>`；
  - 14 类非法输入全部返回 `Err(SplitFlowError::Verifier(_))` 或 `Err(SplitFlowError::ContractViolation(_))`；
  - `prepare_isolated_cdp_profile_dir` 执行后 `profile_dir.join("DevToolsActivePort").exists() == false`，符号链接目标原文件未被修改/删除；符号链接与 `5000` 字节文件调用 `read_devtools_active_port` 立即返回不可重试的 `Err(SplitFlowError::ProcessSupervision(_))`；
  - 所有非法 WebSocket URL 在 `verify_cdp_ws_loopback_url[_str]` 与 `CdpSession::connect` 中均在发起任何网络套接字连接前返回 `Err(SplitFlowError::ContractViolation(_))`。

---

### `TC-51-02`：受管 Web Chromium 与 Electron `--remote-debugging-port=0` + `DevToolsActivePort` 端到端原子协商（含半写竞态与多实例隔离）

- **覆盖条款**：`REQ-51-01` → `DD-51-01`, `DD-51-02`, `DD-51-03`
- **风险目标**：`run_web_probe` / `run_electron_probe` 仍遗留固定端口预分配、未清理陈旧文件、在宿主半写 `DevToolsActivePort` 时误判失败，或在永久损坏 `DevToolsActivePort` 下挂起无诊断。
- **测试层级与位置**：子进程端到端集成测试，`crates/splitflow-verifier-cdp/src/lib.rs`（`tests::tc51_02_managed_chromium_and_electron_zero_toctou_devtools_active_port`）
- **前置状态、夹具与操作顺序**：
  1. 构造 `GitWorktreeFixture` 隔离 worktree 与可执行 Python 模拟宿主 `mock_atomic_cdp_host.py`：
     - 严格断言命令行参数包含 `--remote-debugging-port=0`、`--remote-debugging-address=127.0.0.1` 与 `--user-data-dir=<dir>`（若 `--remote-debugging-port` 不为 `"0"` 则立即以退出码 `91` 失败！）；
     - 首次触碰 `DevToolsActivePort` 前先休眠 `80ms`（给足陈旧诱饵端口抢跑窗口），随后模拟半写竞态：先创建 `0` 字节 `DevToolsActivePort` 休眠 `50ms`，再写单行 `"123"` 不完整内容休眠 `50ms`，最后由 OS 内核 `bind(("127.0.0.1", 0))` 获取真实空闲端口 `P` 并覆写完整 `"<P>\n/devtools/browser/atomic-<inst>\n"`；
     - 提供完整 `/json/version`（Electron 模式下返回 `"Browser": "Electron/33.2.0"`）、`/json/list`、页面级与浏览器级 WebSocket（含 `Page.navigate`、`Runtime.evaluate`、`Page.captureScreenshot`、`Browser.close`），并将收到的 `sys.argv`、实际监听端口 `P` 写入外部 witness JSON。
  2. **子场景 A（受管 Electron 默认 `electron_bin` + 预置存活诱饵端口陈旧 `DevToolsActivePort` 必杀验证）**：
     - 启动一个**真实监听中**的伪装非 Electron 诱饵服务 `decoy_srv`（返回 `"Browser": "Chrome/131.0.0.0"` 并用原子计数器 `decoy_hits` 记录收到的 `/json/version` 请求次数），通过 `verifier.supervisor().create_job_layout("probe-tc5102-stale")` 创建真实任务布局，在 `layout.profile_dir.join("DevToolsActivePort")` 预写入指向 `decoy_srv` 存活端口的陈旧文件 `"{decoy_port}\n/devtools/browser/stale\n"`，然后调用 `launcher::run_probe_for_runtime`（并在结束后回收 `guards`），同时另跑一次完整 `verifier.dispatch_probe` 端到端链路；
     - 由于 `mock_atomic_cdp_host.py` 启动后先休眠 `80ms` 才写文件，若启动前未清理陈旧 `DevToolsActivePort`，轮询器会在 `80ms` 窗口内立即连接存活的 `decoy_srv` 并触发 Electron 反欺骗失败（必杀变异 `M-51-03`）；清理生效时 `decoy_hits == 0`，探针跨越半写阶段协商出内核端口 `P` 并完成 `#/deck` 路由导航与 PNG 截图采集。
  3. **子场景 B（受管 Web Chromium `instances = 2` 双实例并发原子协商）**：
     - 启动本地回环 HTTP 测试页，`dispatch_probe(AppRuntimeKind::Web, instances: Some(2), headless: Some(true))` 执行双实例 DOM 断言；验证 `inst_0` 与 `inst_1` 均收到 `--remote-debugging-port=0`，各自在 `profile-0` / `profile-1` 独立协商出两个不同的内核端口 `P0 != P1`。
  4. **子场景 C（永久损坏 `DevToolsActivePort` 故障注入）**：
     - 模拟宿主写出非法 `"99999\n//evil.com/ws\n"` 并保持存活，`readiness_timeout = 300ms`；断言探针以 `JobStatus::Failed` 终止，`metadata["failure_reason"]` 包含 `DevToolsActivePort` 校验失败诊断，且子进程被 `ProcessGroupGuard` 彻底回收。
- **精确预期输出与独立 Oracle**：
  - 子场景 A & B：`JobStatus::Succeeded`（且 `run_probe_for_runtime` `failure_reason == None`、`decoy_hits == 0`），witness 文件证实 `sys.argv` 精确包含 `"--remote-debugging-port=0"` 与 `"--remote-debugging-address=127.0.0.1"`，`P0 in 1..=65535`、`P1 in 1..=65535` 且 `P0 != P1`；截图 PNG 魔数合法；worktree 100% 纯净；
  - 子场景 C：`JobStatus::Failed`，`failure_reason` 含明确端口/路径拒绝原因，宿主 PID 已消亡，`<job_dir>/profile*` 临时目录已清理。

---

### `TC-51-03`：外部自定义启动模板 `{cdp_port}` 与显式固定端口向后兼容验证

- **覆盖条款**：`REQ-51-02` → `DD-51-02`
- **风险目标**：升级默认 `--remote-debugging-port=0` 后破坏用户自定义 `{cdp_port}` 启动命令（不写 `DevToolsActivePort` 且不接受未知 Chromium CLI 参数）或覆盖显式固定端口，或放过非法 `--remote-debugging-address=0.0.0.0` / 越界 `--user-data-dir`。
- **测试层级与位置**：单测 + 子进程集成测试，`crates/splitflow-verifier-cdp/src/lib.rs`（`tests::tc51_03_custom_start_command_cdp_port_placeholder_and_probe_json_compat`）
- **前置状态、夹具与操作顺序**：
  1. **子场景 A（`.splitflow/probe.json` `{cdp_port}` 自定义模板且不写 `DevToolsActivePort`）**：
     - 在隔离 worktree 提交 `.splitflow/probe.json`，配置 `"electron": { "start_command": ["python3", "<custom_host.py>", "--listen-port", "{cdp_port}"] }`；
     - `custom_host.py` 使用严格参数解析（若被强塞任何 `--remote-debugging-*` 或 `--user-data-dir` 未知参数则立即退出码 `92` 报错！），监听 `--listen-port` 传入的 `127.0.0.1:<port>`，**不创建** `DevToolsActivePort`，提供 Electron CDP `/json/version` + `/json/list` + WebSocket；
     - 调用 `dispatch_probe(AppRuntimeKind::Electron, start_command: None)`。
  2. **子场景 B（显式固定 `--remote-debugging-port=<N>` 兼容与冲突拦截）**：
     - 调用 `prepare_electron_launch_plan` 验证：
       - `["./my-electron", "--remote-debugging-port=19222"]`（`instances=1`）保留 `--remote-debugging-port=19222` 不追加 `--remote-debugging-port=0`，返回 `CdpPortNegotiation::CompatibleFallback { fallback_port: 19222, .. }`；
       - 同一硬编码固定端口在 `instances=2` 下返回 `Err(SplitFlowError::ContractViolation(_))`；
       - `--remote-debugging-address=0.0.0.0`、`--remote-debugging-port=70000`、`--user-data-dir=/tmp/escape`、尾随悬空无值 `["./my-electron", "--remote-debugging-port"]` / `["./my-electron", "--remote-debugging-address"]` / `["./my-electron", "--user-data-dir"]`、空等号值 `["./my-electron", "--remote-debugging-port="]`、`["./{cdp_port}", "arg"]` 全部返回 `Err(SplitFlowError::ContractViolation(_))`。
- **精确预期输出与独立 Oracle**：
  - 子场景 A：`JobStatus::Succeeded`，`custom_host.py` witness 记录收到的 `--listen-port` 为有效 `1..=65535` 整数且 `SPLITFLOW_CDP_PORT` 与之一致，未收到任何未知 `--remote-debugging-*` 参数，未生成 `DevToolsActivePort` 仍成功完成 CDP 握手与探测；
  - 子场景 B：合法单实例固定端口计划精确匹配预期枚举，所有违规组合 100% 返回 `ContractViolation`。

---

### `TC-51-04`：`Browser.close` 优雅退出、浏览器级端点回退与超时强杀进程树兜底验证

- **覆盖条款**：`REQ-51-03`, `REQ-51-04` → `DD-51-04`
- **风险目标**：
  1. 收尾时未发送 `Browser.close` 就直接发 `SIGTERM` 强杀，导致宿主来不及刷盘解锁 profile；
  2. 页面级 WebSocket 不支持 `Browser.close` 时未能回退 `DevToolsActivePort` 浏览器级 WebSocket；
  3. 宿主卡死忽略 `Browser.close`（甚至忽略 `SIGTERM` 并派生子孙进程）时未能由 `ProcessGroupGuard` 连根 `SIGKILL` 回收，或错误把已通过断言的探针改成 `Failed`，或残留僵尸进程/临时 profile 目录。
- **测试层级与位置**：真实子进程组与信号/故障注入测试，`crates/splitflow-verifier-cdp/src/lib.rs`（`tests::tc51_04_browser_close_graceful_exit_and_timeout_force_kill_fallback`）
- **前置状态、夹具与操作顺序**：
  1. **子场景 A（优雅退出零信号路径）**：
     - Python 模拟宿主安装 `SIGTERM` 信号处理器（一旦收到 `SIGTERM` 则在 witness JSON 中记录 `"sigterm_received": true` 并退出 `143`）；收到 CDP `"Browser.close"` 时回复 `{"id": id, "result": {}}`，休眠 `40ms` 模拟刷盘释放锁，写出 `"graceful_flushed": true, "browser_close_count": 1` 到 witness JSON 后以 `sys.exit(0)` 自然退出；
     - 运行完整 Web CDP 探针并等待终态。
  2. **子场景 B（页面级拒绝 `Browser.close` 或页面 WebSocket 提前断开/无响应时自动回退 `DevToolsActivePort` 浏览器级 WebSocket）**：
     - **B1（JSON-RPC 错误回退）**：模拟宿主在 `/devtools/page/1` 收到 `"Browser.close"` 时返回 JSON-RPC error `{"id": id, "error": {"code": -32601, "message": "'Browser.close' wasn't found"}}`，而在 `DevToolsActivePort` 次行 `/devtools/browser/fallback-1` WebSocket 收到 `"Browser.close"` 时记录 `"browser_ws_fallback_closed": true` 并优雅退出 `0`；
     - **B2（页面 WebSocket 收尾前已断开 / 假死防饥饿回退）**：模拟宿主在完成最后一步业务动作（如点击关闭单窗口按钮）后主动关闭 `/devtools/page/1` WebSocket 但主进程保持存活（或页面连接对 `Browser.close` 挂起不回复），验证 `PendingRpcMap.closed` / `150ms` 步骤 A 子预算上限确保不饿死步骤 B，自动连接 `/devtools/browser/fallback-2` 发送 `"Browser.close"` 完成优雅退出且 `sigterm_received == false`。
  3. **子场景 C（卡死忽略 `Browser.close` + 忽略 `SIGTERM` + 派生子孙进程 → 超时回退 `ProcessGroupGuard` 强杀兜底）**：
     - 模拟宿主收到 `"Browser.close"` 后记录 `"browser_close_received": true`，但故意不回复且 `signal.signal(signal.SIGTERM, signal.SIG_IGN)`，同时预先 `subprocess.Popen(["sleep", "60"])` 派生同进程组子孙进程并将其 `grandchild_pid` 写入 witness JSON；
     - 运行探针（`kill_grace_period = 100ms`），记录收尾耗时并等待终态。
- **精确预期输出与独立 Oracle**：
  - 子场景 A：`JobStatus::Succeeded`；witness JSON 证明 `browser_close_count == 1`、`graceful_flushed == true`、`sigterm_received == false`；宿主 PID 已不存在；`<job_dir>/profile` 与 `<job_dir>/tmp` 已删除；
  - 子场景 B（B1 & B2）：均返回 `JobStatus::Succeeded`；witness JSON 证明 `browser_ws_fallback_closed == true`、`sigterm_received == false`；宿主 PID 已不存在；
  - 子场景 C：`JobStatus::Succeeded`（探针业务断言与截图已完成，优雅关闭超时不污染业务裁决）；witness JSON 证明曾尝试发送 `browser_close_received == true`；收尾在约 `400ms + 100ms` 量级内完成（远小于 `60s`）；`leader_pid` 与 `grandchild_pid` 经 OS 内核探测均已 100% 消亡（非僵尸）；`<job_dir>/profile` 与 `<job_dir>/tmp` 均已彻底清理，worktree 100% 纯净。

---

### `TC-51-05`：全仓零回归与非浏览器/Direct-Attach 路径隔离验证

- **覆盖条款**：`REQ-51-01`..`REQ-51-04` → `DD-51-01`..`DD-51-04`
- **风险目标**：改动波及 `Cli`（Stage 4a）、`BackendService`、`Tauri`、Direct-Attach 连续复用外部 CDP 端点（`tc03`）或破坏 `splitflowd` / `splitflow-tauri-qa` / `splitflow-core` 既有契约。
- **测试层级与位置**：全仓回归测试套件（`cargo test --workspace`），重点锚定 `crates/splitflow-verifier-cdp/src/lib.rs` 中既有 `tc03_electron_anti_spoofing_hash_route_and_file_root_escape`、`tc05_backend_service_and_cli_probes`、`tc59_01`..`tc59_05` 及跨 crate 测试。
- **执行方式与精确通过标准**：
  - 执行 `cargo test --workspace`；
  - 退出码必须为 `0`，所有 crate 单元测试、集成测试与文档测试 `0 failed`；
  - Direct-Attach 用例 `tc03` 中外部 mock CDP 服务在第一次探针结束后不被误发 `Browser.close`，第二次复用同一端口探针正常完成；`tc59_04` 双实例 Web 探针在新的 `--remote-debugging-port=0` + `DevToolsActivePort` 机制下 100% 通过。

---

## 3. 针对性变异测试清单（Targeted Mutation Checklist）

在实现验证阶段，作者与审查者对以下 4 个核心条件进行针对性变异检验（人工或脚本核验条件反转时对应 `TC` 必然失败，确保零存活无效断言）：

1. **M-51-01（端口下界与上界门禁）**：若将 `parse_devtools_active_port` 中 `port == 0` 放行，则 `TC-51-01` 中 `"0\n/devtools/browser/x"` 断言必须立即失败。
2. **M-51-02（严格 `127.0.0.1` 主机锁定）**：若将 `verify_cdp_ws_loopback_url` 放宽为调用允许 `localhost` / `[::1]` 的 `verify_loopback_url`，则 `TC-51-01` 中 `ws://localhost:9222/...` 与 `ws://[::1]:9222/...` 拒绝断言必须立即失败。
3. **M-51-03（启动前陈旧 `DevToolsActivePort` 清理）**：若注释掉 `prepare_isolated_cdp_profile_dir` 中删除既有 `DevToolsActivePort` 的逻辑（或在 `run_electron_probe` / `run_web_probe` 中漏调该函数），则 `TC-51-01` 与 `TC-51-02` 子场景 A（预置指向存活非 Electron 诱饵端口的陈旧 `DevToolsActivePort` + 新宿主 `80ms` 延迟写盘）在 `80ms` 窗口内命中诱饵并触发反欺骗失败，`decoy_hits > 0` 立即必红。
4. **M-51-04（优雅退出优先于 `SIGTERM` 与超时强杀兜底）**：若跳过 `Browser.close` 直接调 `ProcessGroupGuard::shutdown`，则 `TC-51-04` 子场景 A（断言 `sigterm_received == false && graceful_flushed == true`）立即失败；若跳过超时后的 `self.shutdown(kill_grace)` 兜底，则 `TC-51-04` 子场景 C（断言忽略 `Browser.close` 的 `leader_pid` 与 `grandchild_pid` 均消亡）立即失败。
