# Issue #62 测试设计书 — 独立预期判据与风险验证矩阵

## 1. 测试策略与风险分级理由

按 `workflow.md` 与 `documents.md` 按风险定制验证（所有 Oracle 均来自手算公式、操作系统内核进程探针、逐字节 PNG 常量或 JSON Schema 契约独立对账，**绝不调用待测实现生成预期答案**）：

- **状态机与故障注入 (`TC-62-01`)**：针对 `UnixProcessSupervisor` 双层超时与进程组级联回收，构造慢速活跃流、静默挂起（带孙进程 FIFO/内核 PID 探针）、无限刷屏死循环、429 回退重置计时器四类时序与故障场景。
- **核心计算、持久化崩溃/损坏自愈与对账 (`TC-62-02`)**：针对 `ModelCooldownLedger` 与 `agy 1.5.32` `usage --json` 解析，使用手算秒数（`146*3600 + 46*60 + 21 = 528381`）、固定退避序列（`300 -> 600 -> 1200 -> 2400 -> 3600`）、真实 `agy 1.5.32` 多组嵌套桶样例、损坏 JSON（`"{corrupt"`）注入与 Unix `0o600` 权限位校验。
- **配置与权限边界 (`TC-62-03`, `TC-62-04`)**：针对 `codex` 默认禁用、`doctor` 诊断一致性、`agy` 非交互 CLI 参数与 `stream-json` 提炼器边界。
- **端到端防篡改与免改仓快进闭环 (`TC-62-05`, `TC-62-06`)**：使用可控伪 `agy` 可执行脚本与真实本地裸 Git 远端仓库（推进 `origin/main` `C0 -> C1`），验证正常 QA + PNG 采集、缺 `qa-report.json` Fail-Closed、篡改跟踪源码 Fail-Closed、锁屏预检拦截、免开单槽位 `999999` 自动快进及 `poll_job(include_screenshots=true)` Base64 PNG `ImageContent` 逐字节相等。
- **网关钳制与跨层契约一致性 (`TC-62-07`, `TC-62-08`)**：验证 `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS` 服务端阻塞上限钳制及 `tools/list` 与 `contracts/mcp-tools.schema.json` 9 工具 1:1 严格对齐。
- **不适用项说明**：本仓库为纯 Rust 单语言本地守护进程，无金融资金/订单计算，亦无 Java/Python 跨语言小数协议；针对关键条件（如 `disabled: true` 桶忽略、`qa-report.json` 缺失/篡改降级、`idle_timeout` vs `max_runtime` 分支），通过下述正反对照断言实现等价逻辑分流保护。

---

## 2. 测试用例规格 (TC-62-01 .. TC-62-08)

### `TC-62-01`: 双层 `idle_timeout` + `max_runtime` 看门狗与实时字节遥测
- **关联条款**: `REQ-62-03` / `DD-62-03`
- **风险与测试层级**: 高风险（后台进程组泄漏或误杀健康长任务）/ `splitflow-supervisor` 单元+进程组集成测试
- **前置状态**: 独立 `TempDir` 状态目录与工作目录，`kill_grace_period = 100ms`。
- **确定输入与操作顺序**:
  1. *活跃心跳越过单次空闲窗口*：`idle_timeout = 180ms`, `max_runtime = 2000ms`，`line_transform` 丢弃前 3 行（返回 `None`），子进程每 `80ms` 输出 1 行共 4 行（总耗时 `~320ms > 180ms`）。
  2. *静默假死触发 `idle_timeout` 并回收孙进程*：`idle_timeout = 150ms`, `max_runtime = 5000ms`，子进程派生持有命名 FIFO 写端的 `sleep 30` 孙进程并输出 `"START"` 后静默等待。
  3. *持续刷屏死循环触发 `max_runtime`*：`idle_timeout = 600ms`, `max_runtime = 220ms`，子进程每 `30ms` 持续输出 `"noisy"`。
  4. *429 回退重置空闲计时器*：`idle_timeout = 180ms`, `max_runtime = 3000ms`，主候选耗时 `100ms` 后输出 429 退出，备选候选每 `80ms` 输出 2 次后 `exit 0`。
- **精确预期输出与副作用**:
  1. 子场景 1：运行中途至少一次 `poll()` 观测到 `status == JobStatus::Running` 且 `metadata["raw_output_bytes"].as_u64() > 0`、`metadata["last_activity_at"]` 为合法 RFC 3339 字符串；终态 `status == JobStatus::Succeeded`，`metadata["raw_output_bytes"].as_u64() >= 16`（精确等于消费字节数，无 `BufReader` 重复计数），`metadata["last_activity_at"]` 为合法 RFC 3339 字符串。
  2. 子场景 2：在 `< 1.5s` 内收敛为 `JobStatus::TimedOut`，`metadata["timeout_reason"] == "idle_timeout"`，`metadata["idle_timeout_seconds"]` 存在，孙进程 FIFO 达 EOF 且内核探针确认 PID 已回收。
  3. 子场景 3：`status == JobStatus::TimedOut`，`metadata["timeout_reason"] == "max_runtime"`。
  4. 子场景 4：`status == JobStatus::Succeeded`，`metadata["fallback_triggered"] == true`。
- **独立 Oracle 来源**: 时钟不等式（`320ms > 180ms`、`< 1500ms < 5000ms`）+ Unix FIFO EOF 与 `libc::sysctl` / `kill(pid, 0)` 内核进程表独立观测。
- **容差与理由**: 调度器唤醒容差 `+1250ms`（避免 CI/macOS 负载抖动误报，同时远小于 `5000ms` `max_runtime` 以严格区分哪一层看门狗触发）。
- **执行命令与通过标准**: `cargo test -p splitflow-supervisor tc_62_01` 退出码 `0`。

### `TC-62-02`: 持久化 `ModelCooldownLedger`、`Resets in` 与 `agy 1.5.32` `usage --json` 解析
- **关联条款**: `REQ-62-02` / `DD-62-02`
- **风险与测试层级**: 高风险（配额重复撞 429、锁死或权限泄露）/ `splitflow-coder` 单元与跨实例持久化集成测试
- **前置状态**: 独立 `TempDir` 状态目录与隔离 Git worktree 夹具，注入计数型伪 `agy` 脚本。
- **确定输入与操作顺序**:
  1. 输入真实 `agy 1.5.32` `usage --json` 样本（`"Claude and GPT models"` 含桶 1 `remaining_fraction: 0, reset_time: "2026-12-23T03:03:53Z"` 与桶 2 `disabled: true, remaining_fraction: 1`；`"Gemini Models"` `remaining_fraction: 0.5668`）。
  2. 输入 `AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Third-party quota reached. Resets in 146h46m21s."}` 调用 `is_quota_exhausted_output` 与 `parse_quota_reset_duration_secs`。
  3. Job A 首选 `claude-opus-5-5-high` 触发上述 429 并回退 `gemini-4-neon-high` 成功；随后新建第二个 `HeadlessCoderAdapter` 实例派发 Job B（链为 `["claude-opus-5-5-high", "gemini-4-neon-high"]`）。
  4. 注入无显式重置时间的连续耗尽（显式传入固定 `now = 1_000_000`, `base = 300`, `max = 3600`）验证 5 次退避、写入 `"{corrupt"` 验证 Fail-Open 自愈、双模型同时冷却（`claude` 到期 `1_000_900`、`gemini` 到期 `1_000_120`）验证最早到期 Fail-Open、以及 `record_success` 清零。
  5. *单/尾候选无回退 429 持久化*：构造 `fallback_candidates` 为空（单模型链或仅剩最后候选）的作业命中 `AGY_ERROR` 429 失败，验证 `model_cooldowns.json` 依然记录其冷却条目（不受 `fallback_candidates.is_empty()` 跳过影响）。
- **精确预期输出与副作用**:
  1. 耗尽组精确等于 `{"claude", "gpt"}`（不含 `"gemini"`），且提取的 `reset_time` 等于 `1797995033`。
  2. `is_quota_exhausted_output == true`，解析秒数精确等于 `528_381`。
  3. `<state_dir>/model_cooldowns.json` 权限 `(mode & 0o777) == 0o600`；Job B 期间伪 `agy` 收到 **0 次** `usage --json` 调用与 **0 次** `--model claude-opus-5-5-high` 调用，直接执行 `gemini-4-neon-high`，`metadata["cooldown_skipped_models"] == ["claude-opus-5-5-high"]`。
  4. 5 次无重置串退避窗口依次为 `[300, 600, 1200, 2400, 3600]` 秒；损坏 JSON 读取不报错且下次写入恢复合法 JSON；全员冷却返回 `candidates == [Some("gemini-4-neon-high")]` 且 `fail_open_earliest == true`；`record_success("claude-opus-5-5-high")` 后 `"claude"` 键从账本移除。
  5. 单/尾候选命中 429 后，`model_cooldowns.json` 包含对应模型组的活跃冷却条目。
- **独立 Oracle 来源**: 手算算术常量（`146*3600+46*60+21 = 528381`、RFC 3339 `2026-12-23T03:03:53Z -> 1797995033`、`300 * 2^k`）与 POSIX `stat` 权限位。
- **容差与理由**: 精确整数相等（0 容差）。
- **执行命令与通过标准**: `cargo test -p splitflow-coder tc_62_02` 退出码 `0`。

### `TC-62-03`: `codex` 引擎默认停用守卫与显式重开开关
- **关联条款**: `REQ-62-02` / `DD-62-02`
- **风险与测试层级**: 中风险（误调无额度 `codex` 空转）/ `splitflow-coder` + `splitflowd` 契约测试
- **前置状态**: 默认环境表（未设置 `SPLITFLOW_ENABLE_CODEX_ENGINE`）。
- **确定输入与操作顺序**:
  1. 解析默认 `DaemonConfig::from_lookup`，检查 `enable_codex_engine`；再传入 `SPLITFLOW_CODER_ENGINE=codex`（未开 `SPLITFLOW_ENABLE_CODEX_ENGINE`）并运行 `DaemonConfig::from_lookup` 与 `run_doctor_from_lookup`。
  2. 在默认网关上调用 MCP `dispatch_coder_job(engine="codex", ...)`；在默认 `HeadlessCoderAdapter` 上直接调用 `dispatch_coding`（`CoderEngineKind::Codex`）。
  3. 设置 `SPLITFLOW_ENABLE_CODEX_ENGINE=true` 重新构建 `DaemonConfig` 与 `build_production_adapters`。
- **精确预期输出与副作用**:
  1. 默认 `cfg.enable_codex_engine == false`；`SPLITFLOW_CODER_ENGINE=codex` 返回 `ContractViolation` 且 `doctor` 报告 ` overall_ok == false`。
  2. MCP 返回 HTTP `200` + `result.isError == true`，JSON 错误码 `"unsupported"` 且消息含 `"SPLITFLOW_ENABLE_CODEX_ENGINE"`，0 子进程派生；`HeadlessCoderAdapter` 同样返回 `SplitFlowError::Unsupported`。
  3. 开启 `SPLITFLOW_ENABLE_CODEX_ENGINE=true` 后 `adapters.coder_engine(CoderEngineKind::Codex).is_some() == true`。
- **独立 Oracle 来源**: Issue `#62` Goal 2 & AC-2 明确布尔门禁真值表。
- **容差与理由**: 精确布尔与错误枚举匹配（0 容差）。
- **执行命令与通过标准**: `cargo test --workspace tc_62_03` 退出码 `0`。

### `TC-62-04`: `agy` 非交互无头参数与 Antigravity/Gemini `stream-json` 事件提炼
- **关联条款**: `REQ-62-03` / `DD-62-03`
- **风险与测试层级**: 中风险（后台审批卡死或 `output.log` 空白盲区）/ `splitflow-coder` 单元测试
- **前置状态**: 纯函数调用，无外部 I/O。
- **确定输入与操作顺序**:
  1. 调用 `build_engine_command(&CoderConfig::default(), &spec, "PROMPT")`（`CoderEngineKind::Agy`）。
  2. 向 `condense_coder_output_line` 依次输入：`AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED: quota"}`、Gemini `{"type":"functionCall","name":"run_command","args":{"command":"cargo check","content":"HUGE_SECRET"}}`、`{"type":"functionResponse","name":"run_command","status":"ok","output":"Finished dev"}`、`{"type":"progress","message":"Inspecting Tauri window"}`、以及 `{"type":"thinking_delta","delta":"..."}`。
- **精确预期输出与副作用**:
  1. 生成的 `argv` 包含 `"-p"`, `"--output-format"`, `"stream-json"`, `"--dangerously-skip-permissions"`, `"--disable-slash-commands"`。
  2. 前 4 条分别产出以 `"[error] RESOURCE_EXHAUSTED"`, `"[tool] run_command: cargo check"`, `"[result] run_command"`, `"[progress] Inspecting Tauri window"` 开头的单行（长度 `<= 320` 且不含 `"HUGE_SECRET"`），第 5 条 `thinking_delta` 返回 `None`。
- **独立 Oracle 来源**: 本机 `agy 1.5.32 --help` 实测 flag 契约与固定前缀格式规范。
- **容差与理由**: 精确子串与长度上限断言（0 容差）。
- **执行命令与通过标准**: `cargo test -p splitflow-coder tc_62_04` 退出码 `0`。

### `TC-62-05`: `AgyLiveQaAdapter` 端到端 — 正常实测、漏写报告拦截、篡改源码拦截与锁屏拦截
- **关联条款**: `REQ-62-01` / `DD-62-01`
- **风险与测试层级**: 高风险（真机 QA 污染被测源码、假阳性通过或锁屏黑屏空跑）/ `splitflow-coder` + `UnixProcessSupervisor` 集成测试
- **前置状态**: 真实初始化的本地主 Git 仓库 + 隔离 linked worktree（含跟踪文件 `src/app.rs` 与 `.gitignore` 忽略的 `target/`、`out/`、`.vite/`）。
- **确定输入与操作顺序**:
  1. *Happy Path*：伪 `agy` 校验环境变量 `CI == "false"` 及 `--add-dir`，在 `target/cache.bin` 与 `.vite/deps` 写入构建缓存，向 `$SPLITFLOW_QA_SCREENSHOT_DIR/01-main.png` 写入合法 1x1 PNG 字节，向 `$SPLITFLOW_QA_REPORT_PATH` 写入 `{"verdict":"passed","summary":"UI ok","findings":[{"severity":"low","title":"minor spacing","detail":"2px"}],"ui_exceptions":[],"console_errors":[],"screenshot_paths":["screenshots/01-main.png"]}` 后 `exit 0`。
  2. *Missing Report Fail-Closed*：伪 `agy` 仅打印 `"looks good"` 并 `exit 0`，不写 `qa-report.json`。
  3. *Source Mutation Fail-Closed*：伪 `agy` 向跟踪文件 `src/app.rs` 追加注释，同时写入 `verdict: "passed"` 的 `qa-report.json` 并 `exit 0`。
  4. *Locked Screen Fail-Fast*：注入返回 `QaDesktopStatus { has_active_gui_console: true, screen_locked: true }` 的 `QaDesktopProbe` 调用 `dispatch_qa`。
  5. *UI/Console Error Fail-Closed*：伪 `agy` 写入 `verdict: "passed"` 但 `ui_exceptions: ["TypeError: undefined"]`（或非空 `console_errors`）并 `exit 0`。
- **精确预期输出与副作用**:
  1. 子场景 1：`status == JobStatus::Succeeded`，`screenshot_paths` 含 canonical `01-main.png`，`metadata["qa_verdict"] == "passed"`，`metadata["qa_findings"][0]["title"] == "minor spacing"`。
  2. 子场景 2：`status == JobStatus::Failed`，`metadata["qa_report_present"] == false`，`metadata["failure_reason"]` 含 `"qa-report.json"`。
  3. 子场景 3：`status == JobStatus::Failed`，`metadata["boundary_violations"]` 包含 `"src/app.rs"`。
  4. 子场景 4：`dispatch_qa` 立即返回 `Err(SplitFlowError::Verifier(_))`，伪 `agy` 调用计数为 `0`。
  5. 子场景 5：`status == JobStatus::Failed`，`uncaught_exceptions == ["TypeError: undefined"]`。
- **独立 Oracle 来源**: Git 工作树树哈希基线对比 + `AgyQaReport` 必填契约 + 锁屏布尔门禁。
- **容差与理由**: 精确状态枚举匹配（0 容差）。
- **执行命令与通过标准**: `cargo test -p splitflow-coder tc_62_05` 退出码 `0`。

### `TC-62-06`: MCP `dispatch_agy_qa` 免开单建树、远端推进自动快进与 `poll_job(include_screenshots=true)` 内联截图回传
- **关联条款**: `REQ-62-01` / `DD-62-01`
- **风险与测试层级**: 高风险（二次 QA 停留在旧提交或云端收不到 PNG 截图块）/ `splitflowd` 全栈 HTTP Streamable MCP E2E 测试
- **前置状态**: 启动挂载真实 `build_production_adapters` 的本地 Axum Streamable HTTP `/mcp` 服务，配置含裸远端 `origin`（初始提交 `C0`）与本地主克隆（检出 `main`）的白名单 `DemoRepo`，以及伪 `agy` 二进制（将当前 worktree `git rev-parse HEAD` 写入 `qa-report.json` 的 `summary` 并写出固定 67 字节合法 `VALID_PNG_BYTES` 到 `$SPLITFLOW_QA_SCREENSHOT_DIR/01-live.png`）。
- **确定输入与操作顺序**:
  1. **不调用** `workspace_prepare`、**省略** `issue_number`，直接通过 HTTP `/mcp` 调用 `dispatch_agy_qa(repo="DemoRepo", test_playbook="Verify C0", install_deps=false, wait_seconds=10)`，随后调用 `poll_job(job_id, include_screenshots=true)`。
  2. 在外部克隆向 `origin/main` 推送新提交 `C1`（`C1 != C0`）；再次调用 `dispatch_agy_qa(repo="DemoRepo", test_playbook="Verify C1", install_deps=false, wait_seconds=10)`（以及一次显式 `branch="main"` 调用）。
  3. 调用 `dispatch_agy_qa(repo="DemoRepo", branch="feat/nonexistent", test_playbook="Should fail closed", install_deps=false)`（并在配置了始终返回非零退出码的 `SPLITFLOW_WORKFLOW_CHECKER_BIN` 环境下再次验证 `dispatch_agy_qa` 仍免 `dplan` 正常执行）。
- **精确预期输出与副作用**:
  1. 第一次调用自动创建 `../DemoRepo-wt-999999`（分支 `qa/splitflow-live-verify`），终态 `SUCCEEDED`，`metadata["qa_summary"]` 含 `C0`；`poll_job(include_screenshots=true)` 返回 `content.len() == 2`：`content[0]` 为快照 JSON，`content[1]` 为 `{"type":"image","mimeType":"image/png","data":"<base64>"}`，Base64 解码后与 `VALID_PNG_BYTES` **逐字节完全一致**。
  2. `origin/main` 推进到 `C1` 后的第二次免参数调用（及 `branch="main"` 调用）不报分支冲突，自动将 `../DemoRepo-wt-999999` 快进至 `C1`，终态 `SUCCEEDED` 且 `metadata["qa_summary"]` 精确包含 `C1`！
  3. `branch="feat/nonexistent"` 返回 `result.isError == true`（`"worktree"` 错误，绝不静默测试 `main`）；且配置 `SPLITFLOW_WORKFLOW_CHECKER_BIN` 不阻塞 `dispatch_agy_qa`。
- **独立 Oracle 来源**: 外部独立 `git rev-parse HEAD` 的 40 位 SHA（`C0` vs `C1`）与固定常量 `VALID_PNG_BYTES` 逐字节对比。
- **容差与理由**: 字节级与 40 位 SHA 精确相等（0 容差）。
- **执行命令与通过标准**: `cargo test -p splitflowd --test cli_and_assembly tc_62_06` 退出码 `0`。

### `TC-62-07`: 服务端 `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS` 内联阻塞钳制
- **关联条款**: `REQ-62-04` / `DD-62-04`
- **风险与测试层级**: 中高风险（云端 ~45s 网关断连或破坏 `0..=180` 客户端兼容性）/ `splitflowd` HTTP MCP 契约测试
- **前置状态**: 默认 `DaemonConfig` 校验默认值 `25`；另启一个配置 `mcp_max_inline_wait_seconds = 1` 的 MCP 测试服务端，预置持续处于 `JobStatus::Running` 的任务 `job-running-clamp`。
- **确定输入与操作顺序**:
  1. 断言默认 `DaemonConfig` 的 `mcp_max_inline_wait_seconds == 25`。
  2. 通过 HTTP `/mcp` 调用 `poll_job(job_id="job-running-clamp", wait_seconds=120)`、`dispatch_coder_job(..., wait_seconds=120)`、`run_integration_probe(..., wait_seconds=120)`、`dispatch_agy_qa(..., wait_seconds=120)` 与 `gh_pr_wait_review(..., wait_seconds=120)` 并计时；另验证 `wait_seconds=181` 仍返回 `-32602`。
- **精确预期输出与副作用**:
  1. 以上 5 个工具传入 `wait_seconds=120` 均返回 HTTP `200 OK`（绝非 `-32602`），总耗时均在 `[900ms, 3000ms]` 内（远小于 `120s`），并返回 `wait_clamped_to_seconds == 1`（`gh_pr_wait_review` 同步包含 `effective_wait_seconds == 1`）。
  2. `wait_seconds=181` 返回 JSON-RPC 错误码 `-32602`。
- **独立 Oracle 来源**: 单调墙钟计时边界 `[0.9s, 3.0s] << 120s` 与固定配置值 `1`。
- **容差与理由**: 上界留 `2.0s` 调度余量，相对 `120s` 未钳制耗时具有 40 倍以上信噪比。
- **执行命令与通过标准**: `cargo test -p splitflowd --test gateway_contract tc_62_07` 退出码 `0`。

### `TC-62-08`: 9 核心工具 JSON Schema 1:1 严格对齐与 `SPLITFLOW_MCP_INSTRUCTIONS <= 1200` 字节门禁
- **关联条款**: `REQ-62-04` / `DD-62-04`
- **风险与测试层级**: 中风险（Schema 漂移导致远程客户端参数序列化失败）/ `splitflowd` 契约门禁测试
- **前置状态**: 读取仓库磁盘 `contracts/mcp-tools.schema.json` 与运行时 HTTP `/mcp` `initialize` + `tools/list` 响应。
- **确定输入与操作顺序**:
  1. 检查 `InitializeResult.instructions` UTF-8 字节长度及关键指引词（`dispatch_agy_qa`, `wait_seconds=25`）。
  2. 对比默认模式 `tools/list` 与 `contracts/mcp-tools.schema.json` 顶层 `tools` 数组（长度均为 `9`），以及开启 `enable_builtin_github_tools=true` 时 `tools/list`（长度 `19`）与 `tools + optionalGithubTools` 拼接结果。
- **精确预期输出与副作用**:
  1. `instructions.len() <= 1200` 且非空。
  2. 9 个核心工具（及开启 GitHub 工具时的 19 个工具）在 `name`、`description`、`inputSchema` JSON 对象上 **1:1 深度相等**。
- **独立 Oracle 来源**: 独立契约文件 `contracts/mcp-tools.schema.json` 静态 JSON 树与字节上限常量 `1200`。
- **容差与理由**: JSON AST 精确相等（0 容差）。
- **执行命令与通过标准**: `cargo test -p splitflowd --test gateway_contract` 与 `cargo test --workspace` 退出码均为 `0`。

---

## 3. 全量门禁与验证环境

- **单元、集成与端到端统一门禁命令**：`cargo test --workspace`（覆盖全部 9 个 workspace crates 的单测、进程组故障测试与 Streamable HTTP E2E 契约测试，要求 0 失败、0 跳过关键 TC）。
- **依赖替身与真机边界说明**：自动化测试中以确定性本地可执行脚本替身模拟 `agy` CLI 行为、以可注入 `QaDesktopProbe` 覆盖锁屏分支，避免在自动化回归内递归消耗线上 Antigravity 模型配额；本机 `agy 1.5.32 --help` 参数兼容性已在 macOS 实机核实。
