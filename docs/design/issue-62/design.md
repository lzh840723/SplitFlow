# Issue #62 详细设计书 — `dispatch_agy_qa` 免改仓真机实测、持久化 429 冷却账本 (#54)、滑动空闲看门狗 (#52) 与网关等待钳制

## 1. 身份、基线与范围

- **Repository**: `lzh840723/SplitFlow`
- **Issue**: `#62`（收敛关联 `Refs #52`、`Refs #54`；本工作流授权仅关闭 `#62`）
- **代码基线 (`main`)**: `46198c46cdf8a9e2922f0538803fd4c21c9377ff`（含已合入的 `crates/splitflow-tauri-qa` PR `#66`）
- **历史审计说明**: PR `#63`（`e2fd0f3490062c5e2cf54ed128da29d6daed2846`）曾合入一版由早期无头任务生成的初稿，但缺少 `dflow` v3 `scope.md`、`execution-plan.json`，且 `traceability.json` 结构不符合 `design_workflow_check.py` 规范、基线落后于 `#66`。本文档在保留 Git 历史可追溯性的前提下，对齐最新 `main`（`46198c4`）并补齐全部 `dflow` v3 精确契约、快进与 Fail-Closed 边界及独立子代理审查记录。
- **规范性依赖与固定版本**:
  - `crates/splitflow-core/src/{models.rs,traits.rs}` @ `46198c46cdf8a9e2922f0538803fd4c21c9377ff`（冻结公开 Trait 与 `JobStatus` 枚举，**零破坏性变更**）
  - `crates/splitflow-workspace/src/manager.rs` @ `46198c46cdf8a9e2922f0538803fd4c21c9377ff`（`GitWorkspaceManager::prepare` 场地隔离与锁文件依赖安装语义）
  - 本机实测 CLI 基线：`Antigravity CLI (agy) 1.5.32`（支持 `-p/--print`、`--output-format stream-json`、`--dangerously-skip-permissions`、`--disable-slash-commands`、`--add-dir`、`--model`、`usage --json`）
- **非目标 (Out of Scope)**:
  - 不修改 `splitflow-core` 既有公开 Trait 签名与 `JobStatus` 枚举变体；
  - 不修改 `splitflow-auth` OAuth 2.1 鉴权实现；
  - 金融交易、跨语言 Java/Python 浮点/Decimal 协议条款在本纯 Rust 本地开发守护进程工程中**不适用**（无资金账本、行情或跨语言数值序列化）。

---

## 2. 需求映射与未决问题 (REQ / AC / DQ)

| REQ ID | 原始来源 | 核心业务规则与验收判据摘要 | 未决 DQ |
| :--- | :--- | :--- | :--- |
| `REQ-62-01` | Issue `#62` Goal 1 & AC-1 | 新增第 9 个核心 MCP 工具 `dispatch_agy_qa`，免 `dplan`、免改被测仓库直接委派本机 `agy` 在未锁屏 macOS 桌面（`CI=false`）拉起真机 APP 实测；省略 `issue_number` 时自动准备并快进独立 QA worktree（槽位 `999999`），指定 `issue_number` 时复用对应隔离 worktree；强制采集并校验 `qa-report.json` 与 `screenshots/*.png`；被测仓库跟踪源码或非豁免文件发生任何篡改、报告缺失或报告失败均 Fail-Closed 置 `FAILED`；终态 `poll_job(include_screenshots=true)` 内联回传 PNG `ImageContent`。 | 无 (`blocking: []`) |
| `REQ-62-02` | Issue `#62` Goal 2 & AC-2 (`Refs #54`) | 落地 `<state_dir>/model_cooldowns.json`（`0o600` 原子落盘、防符号链接、损坏 JSON Fail-Open 自愈）；兼容解析 `AGY_ERROR` 中 `Resets in XhYmZs` 及 `agy 1.5.32` `usage --json` 的多组标签（`"Claude and GPT models"`）、`remaining_fraction <= 0.0`、`disabled: true` 忽略与 `reset_time`；冷却期内 `O(1)` 跳过冷却模型并在仅剩 `<= 1` 未冷却候选时免除 `agy usage` 子进程开销，记录 `cooldown_skipped_models`；全员冷却时按最早 `cooldown_until_epoch_secs` Fail-Open 尝试，执行成功（`exit 0`）自动清除冷却；默认禁用 `codex` 引擎（`SPLITFLOW_ENABLE_CODEX_ENGINE=false`）。 | 无 (`blocking: []`) |
| `REQ-62-03` | Issue `#62` Goal 3 & AC-3 (`Refs #52`) | `UnixProcessSupervisor` 实现 `idle_timeout`（滑动空闲看门狗）+ `max_runtime`（总硬顶）双层超时与 `raw_output_bytes` / `last_activity_at` 实时字节级活动遥测，区分 `timeout_reason = "idle_timeout" \| "max_runtime"`，模型 429 回退切换子进程时重置空闲计时器并共享总 `max_runtime`；`agy -p` 补齐 `--dangerously-skip-permissions --disable-slash-commands`；`stream_filter.rs` 提炼 Antigravity/Gemini `stream-json` 工具调用、工具结果、进度与 `AGY_ERROR: {...}` 摘要。 | 无 (`blocking: []`) |
| `REQ-62-04` | Issue `#62` Goal 4 & AC-4 | 引入 `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS`（默认 `25`，范围 `1..=180`）在服务端钳制 `poll_job`、`dispatch_coder_job`、`run_integration_probe`、`dispatch_agy_qa`、`gh_pr_wait_review` 的实际阻塞等待时长，保持 Wire Schema `0..=180` 兼容并标注钳制元数据；`SPLITFLOW_MCP_INSTRUCTIONS <= 1200` 字节；`tools/list` 与 `contracts/mcp-tools.schema.json` 9 个核心工具 1:1 严格对齐；外科手术式同步 `README.md`、`skills/splitflow-orchestrator/SKILL.md` 与 `.env.example`。 | 无 (`blocking: []`) |

---

## 3. 系统结构、修改范围与项目级视图维护计划

### 3.1 跨组件调用与数据流

```mermaid
flowchart LR
    Cloud["Cloud Gemini MCP Client"] -->|"tools/call (wait_seconds<=180, clamped to 25s)"| Handler["SplitFlowMcpHandler (splitflowd::tools)"]
    Handler -->|"auto-prepare & ff origin/HEAD"| WS["GitWorkspaceManager (../repo-wt-999999)"]
    Handler -->|"dispatch_agy_qa"| QA["AgyLiveQaAdapter (splitflow-coder::qa)"]
    Handler -->|"dispatch_coder_job"| Coder["HeadlessCoderAdapter (splitflow-coder::adapter)"]
    QA <-->|"O(1) read / 0o600 atomic write"| Ledger["ModelCooldownLedger (<state_dir>/model_cooldowns.json)"]
    Coder <-->|"O(1) read / 0o600 atomic write"| Ledger
    QA -->|"SupervisorQaSpawner (<state_dir>/qa/<job_id>)"| Sup["UnixProcessSupervisor (idle_timeout + max_runtime)"]
    Coder -->|"SupervisorCoderSpawner (<state_dir>/coder/<job_id>)"| Sup
    Sup -->|"poll_job(include_screenshots=true)"| Handler
```

### 3.2 模块级修改范围

1. `crates/splitflow-supervisor/src/{lib.rs,supervisor.rs}`：双层超时、`ActivityTracker`（`raw_output_bytes` / `last_activity_at`）、`job_id` 指定、`create_subdirs`（`0o700`）、`AttemptOutcomeHook`。
2. `crates/splitflow-coder/{Cargo.toml,src/{lib.rs,config.rs,diff_guard.rs,prompt.rs,qa.rs,quota.rs,spawner.rs,stream_filter.rs,adapter.rs}}`：`ModelCooldownLedger`、`agy 1.5.32` 用量与 `Resets in` 解析、`codex` 默认停用守卫、非交互 CLI 参数、流式事件提炼器、`AgyLiveQaAdapter` 与只读源码防篡改守卫（新增豁免构建缓存目录 `"out"`、`".vite"`）。
3. `crates/splitflowd/src/{lib.rs,config.rs,state.rs,assembly.rs,doctor.rs,tools.rs,github_tools.rs}` 与 `crates/splitflowd/tests/{cli_and_assembly.rs,gateway_contract.rs,github_tools_e2e.rs,ops_tools_e2e.rs}`：第 9 核心工具 `dispatch_agy_qa`、免改仓 QA worktree 自动准备与远端快进、`CompositeJobSupervisor` 第 4 通道 `JobChannelOwner::AgyQa`（`<state_dir>/qa`）、截图 `ImageContent` 映射、25s 内联等待钳制、`doctor` 对禁用引擎的一致性诊断与端到端契约测试。
4. `contracts/mcp-tools.schema.json`、`skills/splitflow-orchestrator/SKILL.md`、`.env.example`、`README.md`。

### 3.3 面向人的项目级视图更新计划（按 `documents.md`）

本仓库以根 `README.md`（含系统拓扑 Mermaid 图、五步敏捷职责表、本地验证轨道说明、MCP 工具表与 Workspace 目录树）作为面向人的项目级设计总览。**在设计阶段上述业务能力标为“待实现”；在实现 PR 中必须外科手术式就地更新以下受影响区块（严禁删减既有架构图、`splitflow-tauri-qa` 目录项或部署章节）**：
- `README.md` §3.1 Mermaid 架构图与 §3.2 职责表：在通道二补充 `dispatch_agy_qa` 免改仓真机实测入口，将同回合轮询示例更新为 `wait_seconds=25`；
- `README.md` §4 本地结合测试设计：新增与轨道 A/B 并列的本机 `Antigravity (agy)` 免改仓真机实测模式说明（只读源码守卫 + `ImageContent` 截图回传）；
- `README.md` §5.1 标准三通道 MCP 工具清单与 §7 目录树：核心工具数由 8 更新为 **9**（新增 `dispatch_agy_qa`；开启内置 GitHub 工具时总计 **19**），补充 `#54` 持久化 `model_cooldowns.json`、`codex` 默认禁用、`#52` `idle_timeout` 与 `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS=25`；
- `skills/splitflow-orchestrator/SKILL.md` 与 `.env.example`：保留完整五阶段协议正文，增量补充 `dispatch_agy_qa` 选择准则、25s 轮询建议与新增环境变量模板。

---

## 4. 详细设计条款 (Design Decisions)

### `DD-62-01`: 本机 Antigravity 免改仓真机 QA 通道 (`dispatch_agy_qa` & `AgyLiveQaAdapter`, 对应 `REQ-62-01`)

1. **MCP 入参契约 (`DispatchAgyQaArgs`)**：
   - `repo: String`（必填，非空白）：`SPLITFLOW_REPO_ROOTS` 白名单下的本地仓库名。
   - `issue_number: Option<u64>`（可选，存在时 `>= 1`）：目标隔离 worktree 槽位号。
   - `branch: Option<String>`（可选，存在时须通过 `validate_git_ref_or_branch`，拒绝前导 `-`、空白、`..`、控制字符）：目标测试分支。
   - `install_deps: bool`（默认 `true`）：自动准备或快进更新 worktree 时是否执行锁文件依赖安装。
   - `test_playbook: String`（必填，`trim()` 非空且不含 `\0`）：真机拉起、UI/音频走查与截图采集剧本。
   - `model_hint: Option<String>`（可选，存在时须通过 `validate_hint_token`）：单任务模型覆写；省略时走 `SPLITFLOW_AGY_MODEL_CHAIN` + `ModelCooldownLedger` + 按需 `agy usage --json` + 429 运行期回退。
   - `wait_seconds: u64`（默认 `0`，合法范围 `0..=180`，越界返回 JSON-RPC `-32602`；`> 0` 时由服务端按 `mcp_max_inline_wait_seconds` 钳制）。
   - `tail_lines: usize`（默认 `40`，合法范围 `0..=200`，越界返回 `-32602`）。

2. **零仪式 Worktree 解析与远端最新分支快进算法（免 `workflow_checker_bin`、防误测、防并发竞态）**：
   - **免 `dplan` 专属准备器与并发互斥**：在 `splitflowd` (`assembly.rs` / `state.rs`) 为 `dispatch_agy_qa` 装配独立的 `qa_workspace_manager`（`WorkspaceConfig { workflow_checker_bin: None, .. }`，测试未注入时回退 `workspace_manager`），确保即便环境配置了 `SPLITFLOW_WORKFLOW_CHECKER_BIN`，`dispatch_agy_qa` 也不会因缺少 `docs/design/` 被拦截。`GatewayState` 为每个仓库维护共享的异步互斥锁（`qa_repo_mutex(&repo)`），将 `prepare`、远端引用解析、洁净校验与 `checkout -B` 串行包裹在同一临界区内；同时跟踪活跃作业占用的 `(repo, issue_number)`，若目标 `(repo, effective_issue_number)` 上已有运行中作业，直接 Fail-Closed 拒绝并发篡改同一 worktree。
   - `(Some(issue), Some(branch))`：在仓储临界区内检查无活跃冲突作业后，调用 `qa_workspace_manager.prepare(&repo, issue, branch, install_deps)` 并写入 `GatewayState::record_prepared_worktree`。
   - `(Some(issue), None)`：调用 `GatewayState::get_prepared_worktree(&repo, issue)` 复用已准备的隔离 worktree（未准备则返回领域错误引导先 `workspace_prepare` 或传 `branch`）。
   - `(None, maybe_branch)`（**免开单零仪式模式**）：
     - 固定使用保留隔离槽位 `DEFAULT_QA_WORKTREE_ISSUE_NUMBER = 999_999`（即 `../<repo>-wt-999999`）并**始终**检出专用只读 QA 分支 `DEFAULT_QA_BRANCH = "qa/splitflow-live-verify"`（绝不在槽位 `999_999` 直接检出用户传入的 `branch`，从而彻底避免与主工作区 `main` 或其他活跃 issue worktree 的分支双检出冲突、以及远端 force-push/rebase 导致的分叉拒绝）。
     - 第一步：在仓储临界区且确认槽位 `(repo, 999_999)` 无运行中作业后，调用 `qa_workspace_manager.prepare(&repo, 999_999, DEFAULT_QA_BRANCH, false)` 完成白名单校验、创建/复用 worktree 与 `git fetch --prune origin`（暂不安装依赖，避免在旧提交上做无用安装）。
     - 第二步（**确定性远端对齐/快进与 Fail-Closed 存在性校验**，保留 `target/` 与 `node_modules/` 编译缓存）：
       - 当返回目录为真实 Git 工作树（`wt.worktree_path.join(".git").exists()`）时：
         - 解析目标远端基准引用 `target_remote_ref`：
           - 若 `maybe_branch == Some(b)`：严格解析 `refs/remotes/origin/<b>^{commit}`；**若不存在则立即 Fail-Closed 返回 `SplitFlowError::Worktree("remote branch 'origin/<b>' not found")`（绝不静默回退到 `main`）**；
           - 若 `maybe_branch == None`：按 `refs/remotes/origin/HEAD` → `refs/remotes/origin/main` → `refs/remotes/origin/master` 顺序解析远端默认分支；均无法解析时 Fail-Closed 返回 `SplitFlowError::Worktree`。
         - 若解析出的 40 位 commit SHA `remote_sha != wt.head_commit`：
           - 核实 `git -C <wt> status --porcelain` 为空（非空则 Fail-Closed 返回 `SplitFlowError::Worktree` 绝不覆盖未提交文件）；
           - 执行 `git -C <wt> checkout -B qa/splitflow-live-verify <remote_sha>` 将专用只读 QA 分支精确对齐至最新 `remote_sha`，更新 `wt.head_commit = remote_sha`、`wt.base_commit = remote_sha`。
       - 若 `install_deps == true`：若为真实 Git 工作树则在对齐后的树上调用一次 `qa_workspace_manager.prepare(&repo, 999_999, DEFAULT_QA_BRANCH, true)` 完成锁文件依赖安装（若为无 `.git` 的 Mock 测试替身，则直接在第一步传 `install_deps` 以保持单次 `prepare` 调用语义）。
     - 将最终 `WorktreeContext` 登记至 `record_prepared_worktree`。

3. **桌面未锁屏预检、进程组启动与环境变量注入**：
   - `QaDesktopProbe` 抽象（生产实现 `SystemMacOsQaDesktopProbe`）：在 `qa_require_unlocked_desktop == true`（`SPLITFLOW_QA_REQUIRE_UNLOCKED_DESKTOP`，默认 `true`）时校验 `/dev/console` 属主 UID 等于当前 `geteuid()`，且 `/usr/sbin/ioreg -n Root -d1 -a`（3s 超时，`kill_on_drop(true)`）XML 中 `CGSSessionScreenIsLocked` 与 `IOConsoleLocked` 均不为 `<true/>`。任一不满足立即在派生 `agy` 前返回 `SplitFlowError::Verifier`（0 Token 损耗）。
   - 独立状态目录：`<state_dir>/qa/<job_id>/`（`0o700`，`job_id` 格式 `qa-<epoch_ms>-<12hex>`），预先创建 `<job_dir>/screenshots/`（`0o700`），注册至 `CompositeJobSupervisor` 的 `JobChannelOwner::AgyQa`（`channel = "verifier_agy_qa"`, `engine = "agy_live_qa"`）。
   - 直接 `argv` 调用（无 shell）：
     `[agy_bin, "-p", compiled_prompt, "--output-format", "stream-json", "--dangerously-skip-permissions", "--disable-slash-commands", "--add-dir", <job_dir>, ...optional ["--model", candidate]]`
   - 注入环境变量：`GIT_TERMINAL_PROMPT=0`、`CI=false`、`SPLITFLOW_QA_JOB_DIR=<job_dir>`、`SPLITFLOW_QA_SCREENSHOT_DIR=<job_dir>/screenshots`、`SPLITFLOW_QA_REPORT_PATH=<job_dir>/qa-report.json`。

4. **退出后只读源码防篡改守卫、强制结构化报告校验与截图桥接**：
   - 启动前采集 `WorktreeBaseline::capture(&canonical_worktree)`；退出后执行 `audit_post_run_changes(&canonical_worktree, &baseline, &[])`（`allowed_paths = []`，`EXEMPT_IGNORED_BUILD_DIRS` 为 `["target", "node_modules", "dist", "build", "out", ".vite"]`）。任何跟踪文件、`HEAD` 或非豁免未跟踪文件变动均置 `override_failed = true`，写入 `metadata["boundary_violations"]`。
   - **强制校验 `<job_dir>/qa-report.json`（Fail-Closed）与错误字段映射**：
     - 必须存在且为非符号链接普通文件、大小 `<= 2 MiB`、合法 JSON 反序列化为 `AgyQaReport { verdict, summary, #[serde(default)] findings, #[serde(default)] ui_exceptions, #[serde(default)] console_errors, #[serde(default)] screenshot_paths }`；
     - 将 `report.ui_exceptions` 映射至 `JobSnapshot.uncaught_exceptions`，将 `report.console_errors` 映射至 `JobSnapshot.console_errors`（与 `run_integration_probe` 契约完全一致）；
     - **若文件缺失、为符号链接、超 2 MiB、JSON 损坏、`verdict.trim().to_ascii_lowercase() != "passed"`、`!ui_exceptions.is_empty()` 或 `!console_errors.is_empty()`**：一律置 `override_failed = true` 并写入明确 `failure_reason`（缺失时 `qa_report_present = false`, `failure_reason = "missing required qa-report.json after agy QA run"`）。
   - 截图归集与 `poll_job` 内联回传：校验报告声明及 `<job_dir>/screenshots/*.png` 自动发现的图片（非符号链接普通文件、 canonical 路径严格位于 `<job_dir>/screenshots/` 内、8 字节 PNG 魔数 `\x89PNG\r\n\x1a\n`、单张 `<= 4 MiB`、排序去重最多 `10` 张）；`tools.rs` 中 `load_terminal_screenshot_blocks` 新增 `"verifier_agy_qa" => Some("qa")`，使 `poll_job(include_screenshots=true)` 直接产出 `ContentBlock::Image`（`image/png`，单张 `<= 4 MiB`、总计 `<= 8 MiB`）。

---

### `DD-62-02`: 跨任务持久化 429 模型冷却账本 (`#54`)、`agy 1.5.32` 用量解析与 `codex` 默认停用 (对应 `REQ-62-02`)

1. **持久化账本格式、进程内并发串行与原子 I/O (`ModelCooldownLedger`)**：
   - 路径：`<state_dir>/model_cooldowns.json`。
   - 并发与时间注入：所有核心读写方法（`active_cooldowns(now_epoch_secs: u64)`、`record_exhaustion(..., now_epoch_secs: u64, ...)`、`record_success(...)`）均接受显式 `now_epoch_secs: u64`（确保单测完全不依赖真实墙钟日期），并在进程内通过全局/静态路径级 `std::sync::Mutex` 串行化 read-modify-write，避免同进程并发任务更新丢写。
   - 写入协议：拒绝目标文件或父目录为符号链接；在同父目录创建 `.model_cooldowns.json.tmp.<uuid>`（`OpenOptions::create_new(true)` + Unix `mode(0o600)` + `set_permissions(0o600)`），`write_all` + `sync_all` + `rename` 原子替换；失败清理临时文件。
   - 读取协议（Fail-Open）：文件不存在、为符号链接或 JSON 损坏时返回空账本，绝不阻塞任务派发；下次写入时自动覆盖自愈。
   - 规范化键 `canonical_cooldown_key(model_or_group)`：`infer_agy_model_group` 命中 `"claude" | "gemini" | "gpt"` 时取组名（其中 `"gemini"` 覆盖 `gemini/neon/hydrogen/carbon/argon`），否则取 `trim().to_ascii_lowercase()`。
   - JSON Schema：
     `{ "version": 1, "entries": { "<key>": { "cooldown_until_epoch_secs": u64, "consecutive_exhaustions": u32, "reason": String, "updated_at_epoch_secs": u64 } } }`。

2. **冷却时长计算公式与算例**：
   - **显式上游重置窗口优先**：
     - 从输出行提取 `Resets in (\d+d)?(\d+h)?(\d+m)?(\d+s)?`（大小写不敏感，支持空白分隔及嵌套在 `AGY_ERROR: {...}` 字符串中）：
       算例：`"Resets in 146h46m21s."` → `146 * 3600 + 46 * 60 + 21 = 528,381` 秒；
     - 或从 `agy usage --json` 耗尽桶提取 RFC 3339 `reset_time` 减去 `now_epoch_secs`；
     - 显式时长钳制在 `[base_secs, 14 * 86_400]`（`MAX_UPSTREAM_RESET_COOLDOWN_SECS = 1,209,600` 秒）。
   - **无显式重置窗口时的封顶指数退避**：
     - `duration_secs = min(max_secs, base_secs * 2^(min(16, consecutive_exhaustions - 1)))`，默认 `base_secs = 300`（`SPLITFLOW_MODEL_COOLDOWN_BASE_SECS`，合法范围 `1..=3600`），`max_secs = 3600`；
     - 算例：`consecutive_exhaustions = 1, 2, 3, 4, 5` 时分别为 `300s, 600s, 1200s, 2400s, 3600s`（封顶 `3600s`）。
   - `cooldown_until_epoch_secs = max(prev_until, now_epoch_secs + duration_secs)`；当某候选以 `exit_code == Some(0)` 正常完成（`is_quota == false`）时，调用 `record_success(label)` 移除对应键。

3. **真实 `agy 1.5.32` `usage --json` 解析与 `O(1)` 预检跳过**：
   - `infer_agy_model_groups_all(label)` 提取字符串中出现的**全部**模型组（例如 `"Claude and GPT models"` 同时产出 `{"claude", "gpt"}`），`inspect_usage_node` 向下传播集合至嵌套 `buckets` 数组。
   - `is_entry_exhausted(map)`：若 `"disabled": true` 直接返回 `false`；若 `"remaining_fraction" <= 0.0`（或既有 `remaining* <= 0.0`、`used_percent >= 100.0`、`exhausted == true`）判定耗尽，并提取 `reset_time` 同步写入 `ModelCooldownLedger`。
   - `should_run_usage_preflight(model_hint, chain, active_cooldowns)`：当 `model_hint.is_some()`、`chain.len() <= 1`、或经本地 `active_cooldowns` 过滤后剩余未冷却候选数 `<= 1` 时返回 `false`（**0 子进程开销直接路由**）。
   - **全员冷却 Fail-Open**：当链中所有候选均在 `active_cooldowns` 中时，按 `(cooldown_until_epoch_secs, chain_index)` 升序挑选**最早到期**的单个候选尝试，并在元数据标记 `"cooldown_fail_open": true`。

4. **默认停用 `codex` 引擎**：
   - `DaemonConfig.enable_codex_engine`（`SPLITFLOW_ENABLE_CODEX_ENGINE`，默认 `false`）与 `CoderConfig.enable_codex_engine`（默认 `false`）。
   - `DaemonConfig::from_lookup` 中若 `SPLITFLOW_CODER_ENGINE=codex` 且 `!enable_codex_engine`，Fail-Closed 返回 `ContractViolation`；`assembly.rs` 默认不注册 `CoderEngineKind::Codex`；`HeadlessCoderAdapter::dispatch_coding` 在 `spec.engine == CoderEngineKind::Codex && !self.config.enable_codex_engine` 时亦拒绝并返回清晰 `SplitFlowError::Unsupported`（提示开启 `SPLITFLOW_ENABLE_CODEX_ENGINE=true` 或改用 `engine='agy'`）。

---

### `DD-62-03`: 滑动空闲看门狗 (`#52`)、无头非交互参数与 `stream-json` 可见性 (对应 `REQ-62-03`)

1. **双层超时状态机与尝试结果钩子 (`UnixProcessSupervisor` & `LocalTestSupervisor`)**：
   - `SpawnJobRequest` 扩展：`job_id: Option<String>`、`create_subdirs: Vec<String>`、`idle_timeout: Option<Duration>`（`Some(d)` 要求 `d >= 50ms`；`DaemonConfig` 中 `SPLITFLOW_CODER_IDLE_TIMEOUT_SECS` 默认 `300`，范围 `0..=7200`，`0` 表示禁用 `None`）、`attempt_outcome_hook: Option<AttemptOutcomeHook>`。
   - **`AttemptOutcomeHook` 精确契约与透传**：
     - 签名：`pub type AttemptOutcomeHook = Arc<dyn Fn(&str, Option<i32>, &[String], bool) + Send + Sync>;`（参数依次为 `(attempt_label, exit_code, captured_raw_lines, is_quota_exhausted)`）。
     - **无条件原始输出采集**：在 `UnixProcessSupervisor`（`supervisor.rs`）与 `LocalTestSupervisor`（`spawner.rs`）中，只要 `(retry_on_failure.is_some() && !fallback_candidates.is_empty()) || attempt_outcome_hook.is_some()` 为真，**即使 `fallback_candidates` 为空**（包含链尾最后候选、冷却跳过后仅剩单候选、全员冷却 Fail-Open 单候选或显式 `model_hint`），也必须启用 `raw_capture` 捕获最近原始输出行。
     - **触发语义**：仅在进程**自然退出**（主尝试与每次回退尝试）时触发：`provisional_status == JobStatus::Succeeded` 时传 `is_quota = false`（调用方仅当 `exit_code == Some(0)` 时清除冷却）；`provisional_status == JobStatus::Failed` 时先按 `retry_on_failure` 判定 `is_quota` 并调用 `attempt_outcome_hook`（调用方仅当 `is_quota == true` 时持久化写入/延长冷却）。`Stopped` 与 `TimedOut` 绝不触发 `record_success`。
     - **透传链路**：`CoderSpawnRequest`（`spawner.rs`）与 `AgyQaSpawnRequest`（`qa.rs`）均透传 `idle_timeout` 与 `attempt_outcome_hook`，并由 `SupervisorCoderSpawner` / `SupervisorQaSpawner`（`assembly.rs`）1:1 转发至 `SpawnJobRequest`。
   - `ActivityTracker`：
     - `pump_stream` 在 `BufReader` 循环中读取并消费字节时，**严格按传递给 `buf_reader.consume(n)` 的精确消费字节数 `n`**（而非重复累加 `fill_buf().len()`，杜绝多行缓冲双计数）在 `line_transform` 过滤前原子累加 `raw_output_bytes: AtomicU64` 并刷新单调时钟偏移 `last_activity_offset_ms` 与墙钟 `last_activity_epoch_ms`；即使 `line_transform` 返回 `None`（例如连续思考 delta），活跃字节流仍顺延 `idle_timeout`！
     - `poll`（运行态）与终态落盘快照自动注入 `metadata["raw_output_bytes"]`（`u64`）与 `metadata["last_activity_at"]`（毫秒精度 RFC 3339 UTC 字符串）。
   - 仲裁优先级：`overall_deadline = started + max_runtime` 贯穿整个 `job_id`；每次启动主进程或 429 回退新子进程时调用 `activity.touch()` 重置空闲基准。
     - 连续静默达 `idle_timeout`：级联终止 `-pgid`（`SIGTERM -> grace -> SIGKILL`），置 `JobStatus::TimedOut`、`metadata["timeout_reason"] = "idle_timeout"`、`metadata["idle_timeout_seconds"]`、`metadata["idle_elapsed_seconds"]`。
     - 持续输出但总墙钟达 `max_runtime`：级联终止 `-pgid`，置 `JobStatus::TimedOut`、`metadata["timeout_reason"] = "max_runtime"`。

2. **本机 `agy 1.5.32` 非交互参数与 `stream_filter.rs` / `quota.rs` 升级**：
   - `prompt::build_engine_command` 对 `CoderEngineKind::Agy` 固定生成：`["-p", compiled_prompt, "--output-format", "stream-json", "--dangerously-skip-permissions", "--disable-slash-commands", ...optional --model / --effort]`。
   - `stream_filter::condense_coder_output_line`：
     - 识别 `AGY_ERROR: {...}` 前缀行并提炼 `[error] <short_error|message>`（单行 `<= 320` 字符）；
     - 识别 Antigravity / Gemini `function_call` / `functionCall`、`function_response` / `functionResponse`、`tool_call` / `tool_calls`、`progress` / `status` / `step` 以及 `assistant`/`model` 消息内嵌工具块，输出紧凑 `[tool] <name>: <target>` / `[result] ...` / `[progress] ...`，屏蔽文件内容大字段，继续丢弃 `content_block_delta` / `thinking_delta` 噪音；
   - `quota::is_quota_exhausted_output` 支持剥离前导 `AGY_ERROR:` 前缀后解析 JSON 错误对象，并新增 `"third-party quota reached"` 耗尽特征词。

---

### `DD-62-04`: 服务端 MCP 内联等待安全钳制与 1:1 契约同步 (对应 `REQ-62-04`)

1. **`SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS` 钳制规则**：
   - `DaemonConfig.mcp_max_inline_wait_seconds: u64`（默认 `DEFAULT_MCP_MAX_INLINE_WAIT_SECONDS = 25`，合法范围 `1..=180`）。
   - Wire 层入参校验保持 `0..=180`（`> 180` 仍返回 `-32602`），不破坏历史客户端调用 `wait_seconds=120`。
   - 当请求 `wait_seconds > mcp_max_inline_wait_seconds` 时：
     - `poll_job`、`dispatch_coder_job`、`run_integration_probe`、`dispatch_agy_qa` 实际仅阻塞 `effective_wait = mcp_max_inline_wait_seconds`，并在返回的 `JobSnapshot.metadata` 写入 `"wait_clamped_to_seconds": effective_wait`（`dispatch_coder_job` 的 `auto_run_cli_probe` 共享该钳制后的 `deadline`）；
     - `gh_pr_wait_review` 同样将 `args.wait_seconds` 钳制至 `effective_wait`，并在返回 JSON 中包含 `"effective_wait_seconds": effective_wait`（发生钳制时附带 `"wait_clamped_to_seconds": effective_wait`）。
2. **契约与指令字节门禁**：
   - `contracts/mcp-tools.schema.json` 顶层 `tools` 精确包含 9 个核心工具（新增 `dispatch_agy_qa`），与 `build_tool_definitions()` 在 `name`、`description`、`inputSchema` 上 1:1 完全相等；
   - `SPLITFLOW_MCP_INSTRUCTIONS` 编译期静态断言 `<= 1200` 字节，明确写入 `dispatch_agy_qa` 与 `poll_job(wait_seconds=25, tail_lines=10)`。

---

## 5. 状态机、并发与幂等边界

- **作业状态转换**：`Queued -> Running -> { Succeeded | Failed | Stopped | TimedOut }`（严格单调终态不可逆：`PostExitHook` 只能将 `Succeeded` 降级为 `Failed`，绝不能将 `Failed` / `Stopped` / `TimedOut` 升级为 `Succeeded`）。
- **并发与事务边界**：
  - 同仓库 worktree 准备与 QA 远端快进由 `GatewayState` 仓库级异步互斥锁串行保护，并在活跃作业占用 `(repo, issue_number)` 时 Fail-Closed 拒绝覆盖同一 worktree；
  - `CompositeJobSupervisor` 通过 `JobOwnerRegistry`（`Coder | CdpProbe | MacOsGui | AgyQa`）与四个物理隔离 `0o700` 子目录（`coder/`, `cdp/`, `gui/`, `qa/`）路由；`maybe_notify_terminal` 跳过 `JobChannelOwner::Coder | JobChannelOwner::AgyQa`（因二者已由各自 `UnixProcessSupervisor` 推送终态通知，防止 `poll_job` 重复通知）；守护进程重启后 `AgyQa` 直接委托 `qa_supervisor` 幂等自愈收敛孤儿 `RUNNING` 快照为 `FAILED`（`reconciled_after_restart: true`）；
  - `model_cooldowns.json` 结合进程内互斥锁与同目录唯一 UUID 临时文件 + `fsync` + POSIX `rename` 原子替换，并发写入不会丢失更新或产生半截 JSON。

---

## 6. 故障处理、超时恢复与人工介入条件

| 故障场景 | 确定性处置策略 | 人工介入条件 |
| :--- | :--- | :--- |
| macOS 屏幕已锁定或无活跃 GUI 控制台 | `dispatch_agy_qa` 预检直接返回 `SplitFlowError::Verifier`（0 子进程派生） | 用户解锁 Mac 桌面（或测试环境显式设 `SPLITFLOW_QA_REQUIRE_UNLOCKED_DESKTOP=false`） |
| `agy` 静默挂起（无字节输出超 `idle_timeout`） | 级联 `SIGTERM -> SIGKILL` 清理整个 `-pgid`（含被测 Tauri/Vite 子进程），标记 `TimedOut` + `timeout_reason="idle_timeout"` | 无需人工杀进程；云端审阅 `log_tail` 后重派或排查 |
| `agy` 改动被测仓库源码或漏写 `qa-report.json` | `harvest_qa_post_exit` Fail-Closed 覆写为 `JobStatus::Failed` 并报告 `boundary_violations` 或缺失报告原因 | 云端按需清理/重置脏 worktree 或修正剧本 |
| 首选模型触发 429 / `RESOURCE_EXHAUSTED` | 持久化写入 `model_cooldowns.json`，同 `job_id` 内重置空闲计时器并无缝切换至下一候选模型 | 仅当全部候选配额真实耗尽（含 Fail-Open 重试仍 429）时等待配额重置 |
| `model_cooldowns.json` 损坏 | 读取时 Fail-Open 视为空账本，下次写入原子重建 | 无需人工介入 |

---

## 7. 接口、持久化、安全权限与可观测性

- **新增/更新配置项**：
  - `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS`（默认 `25`，范围 `1..=180`）
  - `SPLITFLOW_CODER_IDLE_TIMEOUT_SECS`（默认 `300`，范围 `0..=7200`）
  - `SPLITFLOW_MODEL_COOLDOWN_BASE_SECS`（默认 `300`，范围 `1..=3600`）
  - `SPLITFLOW_ENABLE_CODEX_ENGINE`（默认 `false`）
  - `SPLITFLOW_QA_REQUIRE_UNLOCKED_DESKTOP`（默认 `true`）
- **文件系统权限与沙箱**：
  - `<state_dir>/{coder,cdp,gui,qa}` 及 `<job_dir>/screenshots` 强制 `0o700` 且拒绝符号链接；
  - `<state_dir>/model_cooldowns.json` 强制 `0o600` 且拒绝符号链接；
  - `poll_job(include_screenshots=true)` 仅读取 canonical 路径严格位于 `<state_dir>/<channel_dir>/<job_id>/screenshots/` 下的 8 字节 PNG 魔数普通文件。
- **可观测性字段 (`JobSnapshot.metadata`)**：`raw_output_bytes`、`last_activity_at`、`timeout_reason`、`idle_timeout_seconds`、`idle_elapsed_seconds`、`cooldown_skipped_models`、`cooldown_fail_open`、`wait_clamped_to_seconds`、`qa_report_present`、`qa_verdict`、`qa_summary`、`qa_findings`、`boundary_violations`。

---

## 8. 发布与回退前提、风险与设计决定依据

1. **发布前提**：`cargo test --workspace` 全量通过；9 个核心工具 JSON Schema 与 `tools/list` 1:1 对齐；`SPLITFLOW_MCP_INSTRUCTIONS.len() <= 1200`；独立 `implementation-reviewer` 审查通过且无未决 finding。
2. **回退策略**：所有新增持久化文件（`model_cooldowns.json` 与 `<state_dir>/qa/`）均完全向后兼容且与既有通道目录解耦；回退该提交不会破坏既有 `coder/`、`cdp/`、`gui/` 快照或 OAuth 配置。
3. **关键设计决定依据**：
   - **专用槽位 `999_999` + 本地 `qa/splitflow-live-verify` 快进**：既避免污染用户主干工作区、避免与主工作区 `main` 分支产生 Git 双检出冲突，又保留 `target/` 与 `node_modules/` 增量构建缓存并保证每次免参数 QA 均对齐最新远端默认分支；
   - **`qa-report.json` 缺失即 Fail-Closed**：防止 `agy -p` 仅输出文本回答而未真正执行剧本时产生假阳性 `SUCCEEDED`；
   - **字节级 `ActivityTracker` 置于 `line_transform` 之前**：保证模型长思考期间虽然 `stream-json` delta 行被日志提炼器过滤不落盘，但底层活跃输出仍准确续期 `idle_timeout`。
