# Issue #44 详细设计说明书（`design.md`）

## 1. 身份、范围与代码基线

- **Repository**: `lzh840723/SplitFlow`
- **Issue**: `#44` — `feat(workspace): 支持 0-Token 受控更新与推送依赖锁文件（解除云端新增依赖后的 --frozen-lockfile 阻塞）`
- **代码基线（`main`）**: `46198c46cdf8a9e2922f0538803fd4c21c9377ff`
- **规范性依赖与固定版本**:
  - `contracts/mcp-tools.schema.json` @ `46198c46cdf8a9e2922f0538803fd4c21c9377ff`（三通道 8 个核心 MCP 工具的跨语言 JSON Schema 契约；本设计保持核心工具集 8 个名称不变，仅在 `workspace_prepare` 新增两个默认 `false` 的可选布尔参数）。
- **设计目标（In-Scope）**:
  1. 在 `workspace_prepare`（通道一，0 AI Token）中引入显式 opt-in 参数 `update_lockfile: bool`（默认 `false`）与 `push_lockfile: bool`（默认 `false`），在隔离 `git worktree` 内自动识别包管理器、受控生成锁文件、执行严格 4 文件白名单 `git status --porcelain=v1 -z -uall` 门禁、自动提交并在特性分支推送远端，随后无缝衔接冻结依赖安装与 Stage 4a/4b 验收。
  2. 在 `splitflow-coder` 与 `splitflow-supervisor`（通道三）中引入子进程启动前可执行/鉴权自检、无输出首字节看门狗（`first_byte_timeout`，默认 `60s`）及确定性故障诊断分类器（区分 `auth_expired`、`stdin_or_interactive_blocked`、`network_timeout`、`quota_exhausted`），杜绝无头 CLI 挂死时白等整段 `max_runtime`（默认 `900s`）。
- **非目标（Out-of-Scope）**:
  - 不允许调用方传入自定义包管理器命令、shell 脚本或非锁文件写入白名单。
  - 不允许在 `main`、`master`、本地主工作区当前分支或远端默认分支（`origin/HEAD`）上执行任何锁文件写入、提交或推送，也不使用 `--force` 推送。
  - 不破坏既有 `WorkspaceManagerAdapter::prepare` 四参数签名（通过带默认实现的 `prepare_with_lockfile_sync` 扩展，保证全部现有测试桩与并发分支零破坏编译）。
  - 不涉及实盘/生产守护进程重启或公网隧道变更。
- **项目级文档维护计划（遵循 `documents.md`）**:
  - 纯文档阶段（`dplan` PR）仅合入 `docs/design/issue-44/{scope.md,design.md,test-design.md,traceability.json,execution-plan.json,review.md}`，因为 `contracts/mcp-tools.schema.json` 受 `crates/splitflowd/tests/gateway_contract.rs`（`tc_06_tools_list_matches_frozen_contract_schema_1_to_1`）1:1 编译期/测试期一致性门禁保护，且 `README.md` 在代码落地前不得把待实现参数写成已交付能力。
  - 实现阶段（`dtask` PR）随代码同步更新：
    1. `contracts/mcp-tools.schema.json`：`workspace_prepare.inputSchema.properties` 新增 `update_lockfile` 与 `push_lockfile`。
    2. `README.md`：更新 5.1 `workspace_prepare` 与 `dispatch_coder_job` 能力说明（记录 0-Token 受控锁文件同步/推送门禁与首字节超时诊断）。
    3. `.env.example`：在 Section 6 新增 `SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS=60` 说明。
    4. `skills/splitflow-orchestrator/SKILL.md`：补充云端 `gh_branch_push` 改依赖后的 `workspace_prepare(update_lockfile=true, push_lockfile=true)` 0-Token 标准闭环与编码器挂死降级指引。

---

## 2. 需求、验收映射与未决问题

| REQ ID | 原始来源 | 验收标准（AC）与确定性业务/安全规则 | 未决问题（DQ） |
|---|---|---|---|
| `REQ-44-01` | Issue #44 背景 1–2、解法方向 1、AC-1 | `workspace_prepare` 新增 `update_lockfile: bool = false` 与 `push_lockfile: bool = false`；默认维持 `--frozen-lockfile` fail-closed；`push_lockfile=true && !update_lockfile` 返回 `-32602` / `ContractViolation`；单次调用可完成 worktree 准备/快进、0-Token 锁文件更新、提交推送、依赖安装及 `GatewayState` 最新 `head_commit` 缓存更新。 | 无（`DQ: []`） |
| `REQ-44-02` | Issue #44 解法方向 1（安全门禁）、AC-2 | 按工作区根锁文件自动选择固定 `argv` 命令（禁止 shell，Node 包管理器强制带 `--ignore-scripts` 阻断生命周期脚本污染或 RCE）；执行后用 `git status --porcelain=v1 -z -uall` 逐项审计，**仅允许**根路径 `Cargo.lock`、`package-lock.json`、`pnpm-lock.yaml`、`yarn.lock` 发生常规文件修改/新增；对 `main`/`master`/默认分支/主工作区分支，或任何源码、配置、子目录、删除、重命名、符号链接变更立即拒绝提交与推送（fail-closed，且不执行破坏性 `git reset`/`git clean`）。 | 无（`DQ: []`） |
| `REQ-44-03` | Issue #44 背景 3、解法方向 2 | `dispatch_coder_job` 启动前校验目标 CLI 二进制存在且可执行，并在 `agy` 预检返回明确鉴权失效信号时同步秒拒；进程监管层支持 `first_byte_timeout`（`SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS`，默认 `60s`，`0` 为禁用），在 `stdout`/`stderr` 原始字节数为 `0` 超时后连根终止 `-pgid` 并标记 `JobStatus::TimedOut` 与 `metadata["timeout_reason"] = "first_byte_timeout"`。 | 无（`DQ: []`） |
| `REQ-44-04` | Issue #44 解法方向 2、AC-1/AC-2 | 对失败或超时的无头编码任务输出确定性诊断 `metadata["coder_diagnostic"]`（`auth_expired` \| `stdin_or_interactive_blocked` \| `network_timeout` \| `quota_exhausted`）、`metadata["raw_output_bytes"]` 及 `[splitflow:diagnostic]` 尾部日志，明确给出修复与 0-Token 锁文件同步降级建议；JSON Schema、文档与全仓 `cargo test --workspace` 全绿。 | 无（`DQ: []`） |

---

## 3. 组件结构与调用时序

### 3.1 主链路与异常门禁时序图

```mermaid
sequenceDiagram
    participant Cloud as "Cloud Brain (Gemini)"
    participant MCP as "splitflowd (tools.rs / GatewayState)"
    participant WS as "GitWorkspaceManager (splitflow-workspace)"
    participant Git as "Local Git & Package Manager"
    participant Origin as "Remote Origin (feature branch)"

    Cloud->>MCP: workspace_prepare(repo, issue, branch, install_deps=true, update_lockfile=true, push_lockfile=true)
    MCP->>MCP: Validate args (reject push_lockfile && !update_lockfile -> -32602)
    MCP->>WS: prepare_with_lockfile_sync(...)
    WS->>Git: git fetch --prune origin & resolve origin/HEAD default_branch
    WS->>WS: Reject branch in {main, master, default_branch, primary_branch}
    WS->>Git: Create or fast-forward isolated worktree & assert clean (-z -uall)
    WS->>Git: Run allowlisted lockfile argv (stdin=/dev/null, --ignore-scripts)
    WS->>Git: git status --porcelain=v1 -z -uall
    alt Touched any path outside {Cargo.lock, package-lock.json, pnpm-lock.yaml, yarn.lock}
        WS-->>MCP: Err(ContractViolation) — zero add/commit/push
        MCP-->>Cloud: isError=true (contract_violation)
    else Only allowlisted regular lockfiles changed (or idempotent empty diff)
        opt Changed lockfiles non-empty
            WS->>Git: git add -- <lockfiles> & verify cached diff 1:1
            WS->>Git: git commit -m "chore(deps): sync lockfile (...) [Refs #N]"
            opt push_lockfile == true
                WS->>Origin: git push origin HEAD:refs/heads/<branch>
            end
        end
        opt install_deps == true
            WS->>Git: install_frozen_dependencies (--locked / --frozen-lockfile / npm ci)
        end
        WS-->>MCP: Ok(WorkspacePrepareOutcome { worktree(new head_commit), updated_lockfiles, lockfile_commit, lockfile_pushed })
        MCP->>MCP: record_prepared_worktree(outcome.worktree)
        MCP-->>Cloud: JSON outcome (ready for Stage 4a/4b run_integration_probe)
    end
```

### 3.2 修改范围（文件与符号级）

1. **`crates/splitflow-core`**:
   - `src/models.rs`: 新增 `WorkspacePrepareOutcome`（`#[serde(flatten)] pub worktree: WorktreeContext` + 条件序列化的 `updated_lockfiles`、`lockfile_commit`、`lockfile_pushed`）。
   - `src/traits.rs`: `WorkspaceManagerAdapter` 新增带默认实现的 `prepare_with_lockfile_sync`（保留原 `prepare` 签名完全不变）。
   - `src/lib.rs`: 导出 `WorkspacePrepareOutcome`。
2. **`crates/splitflow-workspace`**:
   - `src/manager.rs`:
     - 定义常量 `ALLOWED_LOCKFILE_RELPATHS: &[&str] = &["Cargo.lock", "package-lock.json", "pnpm-lock.yaml", "yarn.lock"]`。
     - 增强保护分支门禁（同时拦截 `"main"`、`"master"`、`primary_branch` 及远端 `default_branch`）。
     - 实现内部共享流水线 `prepare_internal`、包管理器识别与执行 `run_lockfile_update_commands`、NUL 分隔 porcelain 审计解析器 `audit_lockfile_only_porcelain_z`、受控提交与推送 `sync_and_seal_lockfiles`，并在 `install_frozen_dependencies` 补齐 `yarn.lock -> yarn install --frozen-lockfile`。
   - `src/lib.rs`: 新增锁文件同步、多包管理器识别、非锁文件污染拒绝、符号链接锁文件拒绝、保护分支拒绝、幂等空 diff 与远端裸仓推送验证单测。
3. **`crates/splitflow-supervisor`**:
   - `src/supervisor.rs`:
     - `SpawnJobRequest` 新增 `pub first_byte_timeout: Option<Duration>`（当 `Some(d)` 时校验 `d >= Duration::from_millis(10)`）。
     - `PostExitContext` 新增 `pub raw_output_bytes: u64` 与 `pub captured_raw_lines: Vec<String>`；`PostExitOutcome` 新增 `pub append_log_lines: Vec<String>`（`supervise_job` 保持 `log_writer` 存活至 `post_exit_hook` 返回之后，在持久化终态 `snapshot.json`、`watch_tx.send` 与触发通知钩子**之前**将 `append_log_lines` 写入并 `flush` 到 `output.log`）。
     - `pump_stream` 在 `BufReader::fill_buf()` 读到非空字节块的第一时间更新原子计数 `attempt_raw_bytes: AtomicU64` 并在 `prev == 0` 时调用 `first_byte_notify.notify_one()`（留存唤醒 permit，消除多线程启动竞态；不依赖换行符或 `line_transform`），且始终维护最多 `256` 行原始输出缓冲；`supervise_job` 实现无竞态首字节超时看门狗，超时连根终止 `-pgid`，写入 `metadata["timeout_reason"] = "first_byte_timeout" | "max_runtime"` 与 `metadata["raw_output_bytes"]`。
   - `src/lib.rs`: 更新现有 `sh_request` / `PostExitOutcome` 测试辅助并新增首字节超时（0 字节触发 vs 首字节到达后解除看门狗）及进程组清理单测。
4. **`crates/splitflow-coder`**:
   - `src/config.rs`: `CoderConfig` 新增 `pub first_byte_timeout: Option<Duration>`（默认 `Some(Duration::from_secs(60))`，环境变量 `SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS`，`0` 禁用，`1..=MAX_RUNTIME_SECONDS` 启用）。
   - `src/diagnostics.rs`（新增模块）:
     - `CoderDiagnosticCategory`（`AuthExpired`、`StdinOrInteractiveBlocked`、`NetworkTimeout`、`QuotaExhausted`）与 `CoderDiagnostic { category, summary, remediation }`。
     - `verify_coder_executable(engine, program)`：检查含路径分隔符的二进制或 `PATH` 中的可执行常规文件，失败返回 `SplitFlowError::ProcessSupervision("[diag:cli_unavailable] ...")`。
     - `classify_coder_error_lines(lines)` 与 `diagnose_coder_outcome(status, exit_code, raw_output_bytes, timeout_reason, lines)`：仅匹配引擎级 JSON 错误事件或纯文本错误行（忽略 `assistant`/`tool_result` 普通内容行），生成结构化诊断与 `[splitflow:diagnostic]` 日志行。
   - `src/quota.rs`: 新增 `AgyPreflightOutcome { exhausted_groups, auth_error }` 与 `probe_agy_preflight`（同时捕获 `stdout` 与 `stderr`；若退出码非 0 且明确命中 `AuthExpired` 标记则返回 `auth_error` 供启动前秒拒，其余异常仍 fail-open；原 `probe_agy_exhausted_groups` 保留兼容包装）。
   - `src/spawner.rs`: `CoderSpawnRequest` 新增 `pub first_byte_timeout: Option<Duration>`；新增 `CoderPostExitContext`；`PostRunAuditOutcome`（或 `LocalTestSupervisor`）对齐首字节看门狗、`raw_output_bytes`、`timeout_reason`、扩展 metadata 与诊断日志追加。
   - `src/adapter.rs` & `src/lib.rs`: 串联 Gate 4 `verify_coder_executable`、`probe_agy_preflight` 鉴权秒拒、`first_byte_timeout` 传递及 `post_exit_audit` 诊断注入，并新增覆盖全部诊断分支的离线测试。
5. **`crates/splitflowd`、契约与文档**:
   - `src/config.rs`: `DaemonConfig` 新增 `pub coder_first_byte_timeout_seconds: u64`（环境变量 `SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS`，默认 `60`，合法范围 `0..=7200`）。
   - `src/assembly.rs`: 将 `coder_first_byte_timeout_seconds` 装配进 `CoderConfig.first_byte_timeout`，并在 `SupervisorCoderSpawner` 中透传 `first_byte_timeout`、`PostExitContext.{raw_output_bytes, captured_raw_lines}`、`extra_metadata` 与 `append_log_lines`。
   - `src/tools.rs`: `WorkspacePrepareArgs` 与 `build_tool_definitions` 新增 `update_lockfile: bool`（`#[serde(default)]`）与 `push_lockfile: bool`（`#[serde(default)]`）；校验 `if args.push_lockfile && !args.update_lockfile` 返回 `ErrorData::invalid_params`（JSON-RPC `-32602`）；调用 `workspace_manager.prepare_with_lockfile_sync(...)` 并缓存 `outcome.worktree`。
   - `tests/gateway_contract.rs`: 验证 `tools/list` Schema 一致性、`workspace_prepare` 默认参数向后兼容、`update_lockfile`/`push_lockfile` 透传与 `push_lockfile=true, update_lockfile=false` 的 `-32602` 拒绝。
   - `contracts/mcp-tools.schema.json`、`.env.example`、`README.md`、`skills/splitflow-orchestrator/SKILL.md`: 1:1 同步。

---

## 4. 详细设计条款（DD）

### `DD-44-01`：`workspace_prepare` 核心模型、Trait 与 MCP Wire 契约扩展（对应 `REQ-44-01`）

1. **`splitflow_core::WorkspacePrepareOutcome`**：
   ```rust
   #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
   pub struct WorkspacePrepareOutcome {
       #[serde(flatten)]
       pub worktree: WorktreeContext,
       #[serde(default, skip_serializing_if = "Vec::is_empty")]
       pub updated_lockfiles: Vec<String>,
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub lockfile_commit: Option<String>,
       #[serde(default, skip_serializing_if = "std::ops::Not::not")]
       pub lockfile_pushed: bool,
   }
   ```
   - `WorkspacePrepareOutcome::from_worktree(worktree: WorktreeContext) -> Self` 将扩展字段置为空/`None`/`false`。
   - **序列化不变性**：当 `updated_lockfiles` 为空、`lockfile_commit` 为 `None`、`lockfile_pushed == false` 时，`WorkspacePrepareOutcome` 的 JSON 输出与原 `WorktreeContext` 字节级等价（仅含 `repo_name`、`issue_number`、`branch_name`、`worktree_path`、`base_commit`、`head_commit`），100% 兼容既有调用方。
   - 当锁文件产生新提交 `C_lock` 时，`worktree.head_commit` 与 `lockfile_commit` 均更新为 `C_lock`（40 位小写十六进制 SHA）。
2. **`WorkspaceManagerAdapter::prepare_with_lockfile_sync`**：
   - 在 `WorkspaceManagerAdapter` Trait 上提供默认方法：
     - 输入：`(repo_name: &str, issue_number: u64, branch_name: &str, install_deps: bool, update_lockfile: bool, push_lockfile: bool)`。
     - 前置参数约束：若 `push_lockfile && !update_lockfile`，立即返回 `Err(SplitFlowError::ContractViolation("push_lockfile=true requires update_lockfile=true".into()))`。
     - 默认实现在 `!update_lockfile` 时委托 `self.prepare(repo_name, issue_number, branch_name, install_deps).await.map(WorkspacePrepareOutcome::from_worktree)`；在 `update_lockfile == true` 且具体适配器未覆写时返回 `Err(SplitFlowError::Unsupported(...))`。
3. **MCP 工具契约与缓存一致性（`splitflowd::tools` & `contracts/mcp-tools.schema.json`）**：
   - `WorkspacePrepareArgs` 新增：
     - `#[serde(default)] pub update_lockfile: bool`（Schema: `{"type": "boolean", "default": false, "description": "Explicit opt-in (0 AI tokens): regenerate out-of-date lockfiles via allowlisted package managers, verify git diff touches only lockfiles, and commit on the feature branch."}`）
     - `#[serde(default)] pub push_lockfile: bool`（Schema: `{"type": "boolean", "default": false, "description": "Explicit opt-in (requires update_lockfile=true): push the verified lockfile-only commit to origin/<branch> (never main/master)."}`）
   - `required` 保持 `["repo", "issue_number", "branch"]` 不变。
   - 当 `args.push_lockfile && !args.update_lockfile` 时，`tools.rs` 在调用适配器前直接返回 `Err(ErrorData::invalid_params("parameter 'push_lockfile=true' requires 'update_lockfile=true'", None))`（JSON-RPC `-32602`）。
   - `prepare_with_lockfile_sync` 成功后，调用 `self.state.record_prepared_worktree(outcome.worktree.clone())`，确保后续 `run_integration_probe` / `dispatch_coder_job` 获取到的缓存 `head_commit` 已包含最新锁文件提交。

### `DD-44-02`：0-Token 包管理器识别、严格白名单审计、提交与推送流水线（对应 `REQ-44-01`, `REQ-44-02`）

`GitWorkspaceManager::prepare_with_lockfile_sync` 在同一把仓库级互斥锁（`repo_mutex(&resolved.canonical_repo)`）内执行以下确定性步骤：

1. **前置校验与保护分支双重锁定**：
   - 若 `push_lockfile && !update_lockfile`，返回 `Err(SplitFlowError::ContractViolation(...))`。
   - `validate_branch_name(&canonical_repo, branch_name)`：除既有 `git check-ref-format --branch` 与 `branch_name == primary_branch` 拦截外，显式拒绝 `branch_name == "main" || branch_name == "master"`（返回 `SplitFlowError::ContractViolation`）。
   - 在 `git fetch --prune origin` 并解析 `(default_base_ref, default_branch)` 后，再次校验 `branch_name != default_branch`，若相等同样返回 `SplitFlowError::ContractViolation`（防止远端默认分支名为 `trunk` / `develop` 或本地主仓处于其他分支时绕过保护）。
2. **Worktree 检出/快进与同步前洁净度核验**：
   - 复用既有 worktree 创建或无损分支快进逻辑（`CreateNew` / `UseExistingLocal` / `FastForwardToRemote`）。
   - 当 `update_lockfile == true` 时，在执行任何包管理器命令前运行 `git -C <target_path> status --porcelain=v1 -z -uall`：注意**严禁对 `stdout` 调用 `.trim()` 或 `.trim_start()`**（否则首条未暂存修改 `" M foo"` 的前导空格 `' '` 会被截断导致列偏移错位！）；仅当原始 `stdout` 为空字符串 `""` 时通过，否则返回 `Err(SplitFlowError::Worktree(...))`。
3. **两级包管理器白名单命令自动识别（禁止 Shell，强制 `--ignore-scripts`）**：
   - 在 `crates/splitflow-workspace/src/manager.rs` 内定义专用非符号链接常规文件校验辅助函数 `verify_regular_non_symlink_lockfile(worktree: &Path, filename: &str) -> SplitFlowResult<bool>`：
     - 先对 `candidate = worktree.join(filename)` 调用 `std::fs::symlink_metadata(&candidate)`：
       - `Err(e) if e.kind() == ErrorKind::NotFound` → 返回 `Ok(false)`；
       - 若 `meta.file_type().is_symlink()` → **立即返回 `Err(SplitFlowError::ContractViolation(...))`**（同时拦截指向仓外和**指向 worktree 内部其他常规文件**的符号链接，弥补既有 `paths::verify_safe_worktree_file` 仅做 `canonicalize` 边界检查而不拦截仓内 symlink 的盲区）；
       - 若 `!meta.file_type().is_file()` → 返回 `Err(SplitFlowError::ContractViolation(...))`；
     - 再叠加调用 `verify_safe_worktree_file(worktree, filename)?` 完成路径规范化防越界核验。
   - **第一级（按已存在根锁文件精确匹配，统一通过 `verify_regular_non_symlink_lockfile(target_path, name)?` 校验常规非符号链接文件）**：
     - 若存在 `Cargo.lock`：加入命令 `("cargo", ["generate-lockfile"])`。
     - Node 生态（按既有互斥优先级）：
       - 若存在 `pnpm-lock.yaml`：加入命令 `("pnpm", ["install", "--no-frozen-lockfile", "--ignore-scripts"])`。
       - 否则若存在 `package-lock.json`：加入命令 `("npm", ["install", "--package-lock-only", "--ignore-scripts"])`。
       - 否则若存在 `yarn.lock`：加入命令 `("yarn", ["install", "--ignore-scripts"])`。
   - **第二级（仅当第一级命中数为 0 时的引导回退，清单文件同样通过 `verify_regular_non_symlink_lockfile` 校验）**：
     - 若存在 `Cargo.toml`：加入 `("cargo", ["generate-lockfile"])`。
     - 若存在 `pnpm-workspace.yaml`：加入 `("pnpm", ["install", "--no-frozen-lockfile", "--ignore-scripts"])`；否则若存在 `package.json`：加入 `("npm", ["install", "--package-lock-only", "--ignore-scripts"])`。
   - 若两级识别后命令列表仍为空：返回 `Err(SplitFlowError::Worktree("update_lockfile=true found no supported lockfile or manifest (Cargo.lock, pnpm-lock.yaml, package-lock.json, yarn.lock) in worktree".into()))`。
   - 顺序执行所选命令（通过 `self.run_cmd`，`stdin = Stdio::null()`, `GIT_TERMINAL_PROMPT=0`, `CI=true`，受 `command_timeout` 约束）；任一命令退出码非 0 立即返回 `Err(SplitFlowError::Worktree(...))`。
4. **后置 `git status --porcelain=v1 -z -uall` 严格 4 文件白名单审计（`audit_lockfile_only_porcelain_z`）**：
   - 常量白名单：`ALLOWED_LOCKFILE_RELPATHS = ["Cargo.lock", "package-lock.json", "pnpm-lock.yaml", "yarn.lock"]`（仅限工作区根级精确相对路径，拒绝任何子目录路径如 `apps/foo/pnpm-lock.yaml`）。
   - 对原始 `stdout` 按 `'\0'` 切分迭代器解析记录（末尾空切片忽略）：
     - 每条记录长度必须 `>= 4` 且第 3 个字节 `bytes[2] == b' '`；取 `x = bytes[0] as char`、`y = bytes[1] as char`、`path = &entry[3..]`；格式异常直接返回 `SplitFlowError::ContractViolation`。
     - 若 `matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C')`（重命名或复制）：在 `porcelain -z` 协议中紧跟下一个 NUL 字段为 `orig_path`，解析器**必须先消费该附加字段**防止后续字段错位，并将该重命名/复制记录记为违规。
     - 若 `!ALLOWED_LOCKFILE_RELPATHS.contains(&path)`：记为非白名单路径违规（如 `src/lib.rs`、`package.json`、`.npmrc`、`evil.sh`）。
     - 若状态包含删除、类型变更（普通文件变符号链接）、未合并冲突或非法状态（即只允许 `(x, y)` 属于 `{(' ', 'M'), ('M', ' '), ('M', 'M'), ('?', '?'), ('A', ' '), ('A', 'M')}`）：记为非法状态变更违规。
   - 若存在任何一条违规：立即返回 `Err(SplitFlowError::ContractViolation(format!("lockfile sync security gate rejected unexpected changes: {}", violations.join(", "))))`；**不执行 `git add`、`git commit` 或 `git push`，也不对工作区执行破坏性 `git reset`/`git clean`**。
   - 对每个通过初审的锁文件路径调用 `verify_regular_non_symlink_lockfile(target_path, path)?`：不仅拦截指向仓外的 symlink，也**显式通过 `symlink_metadata(...).file_type().is_symlink()` 拦截指向 worktree 内部文件的新建未跟踪 symlink（如 `?? package-lock.json -> package.json`）或非常规文件**，若为 `Ok(false)` 或 `Err(_)` 立即以 `SplitFlowError::ContractViolation` 拒绝。
5. **幂等判断、精确暂存提交与远端推送**：
   - 将通过校验的锁文件集合按字典序去重得到 `updated_lockfiles: Vec<String>`。
   - **空 diff 幂等分支**：若 `updated_lockfiles.is_empty()`，说明锁文件已与清单一致；不创建空提交、不执行 `git push`，保持 `lockfile_commit = None`、`lockfile_pushed = false`。
   - **非空 diff 提交分支**：
     - 仅精确暂存白名单变更文件：`git -C <target_path> add -- <updated_lockfiles...>`。
     - 二次核验暂存区：`git -C <target_path> diff --cached --name-only -z` 解析出的文件集合必须与 `updated_lockfiles` 完全相等，否则返回 `SplitFlowError::ContractViolation`。
     - Git 身份兜底：检查 `git -C <target_path> config user.name` 与 `git -C <target_path> config user.email`；若任一未配置或为空（常见于 `launchd` 无全局 gitconfig 环境），为本次 `commit` 附加 `-c user.name=splitflowd -c user.email=splitflowd@localhost`；若用户本机已配置 Git 身份则沿用本机身份。
     - 提交消息固定格式：`chore(deps): sync lockfile (<updated_lockfiles.join(", ")>) [Refs #<issue_number>]`（严禁包含 `Closes`/`Fixes`）。
     - 读取新 `head_commit = rev-parse --verify HEAD^{commit}`（40 位 hex 校验），置 `lockfile_commit = Some(head_commit.clone())`。
     - 若 `push_lockfile == true`：再次断言 `!matches!(branch_name, "main" | "master") && branch_name != default_branch`，执行 `git -C <target_path> push origin HEAD:refs/heads/<branch_name>`（禁止 `--force`），成功后置 `lockfile_pushed = true`；推送失败返回 `Err(SplitFlowError::Worktree(...))`。
6. **衔接冻结依赖安装与前置检查器**：
   - 若 `install_deps == true`：在锁文件密封提交后执行 `self.install_frozen_dependencies(&target_path).await?`（其中 `install_frozen_dependencies` 在 `pnpm-lock.yaml`、`package-lock.json` 之后新增 `else if verify_safe_worktree_file(target_path, "yarn.lock")?` 分支，执行 `yarn install --frozen-lockfile`）。
   - 若配置了 `workflow_checker_bin`，按原契约执行前置检查器。

### `DD-44-03`：无头编码 CLI 启动前自检（对应 `REQ-44-03`）

在 `HeadlessCoderAdapter::dispatch_coding` 中，在 Gate 1（`validate_task_hygiene`）、Gate 2（`verify_isolated_worktree`）、Gate 3（`verify_frozen_spec_on_disk`）通过之后、创建后台任务之前执行 Gate 4 启动自检：

1. **二进制存在性与可执行权限自检（`verify_coder_executable`）**：
   - 解析当前 `spec.engine` 对应的目标程序路径（`Agy -> config.agy_bin`, `Claude -> config.claude_bin`, `Codex -> config.codex_bin`, `Custom -> config.custom_bin`）：
     - 若路径含目录分隔符（如 `/usr/local/bin/agy` 或 `./bin/fake-agy.sh`），检查 `fs::metadata(path)` 存在、`is_file()` 为真且（Unix 下）`permissions().mode() & 0o111 != 0`。
     - 若路径为裸程序名（如 `"agy"`、`"claude"`、`"codex"`），遍历 `std::env::var_os("PATH")`（使用 `std::env::split_paths`）查找首个满足 `is_file()` 且可执行的文件。
   - 若未找到或不可执行，同步返回 `Err(SplitFlowError::ProcessSupervision(format!("[diag:cli_unavailable] coder CLI '{}' ('{}') is missing or not executable; verify installation via 'splitflowd doctor' or update SPLITFLOW_<ENGINE>_BIN", engine_label, program_display)))`，不产生挂死后台任务。
2. **`agy usage --json` 预检鉴权失效快拒（`probe_agy_preflight`）**：
   - 当 `spec.engine == CoderEngineKind::Agy && self.config.agy_usage_preflight` 为真时，以 `stdin = Stdio::null()`、`stdout = Stdio::piped()`、`stderr = Stdio::piped()` 及 `self.config.usage_preflight_timeout`（默认 `3s`）执行 `<agy_bin> usage --json`：
     - 若退出码为 `0`：按既有逻辑解析 `exhausted_groups`（仅当 `spec.model_hint.is_none() && self.config.agy_model_chain.len() > 1` 时用于跳过耗尽分组）。
     - 若退出码非 `0`：将 `stdout` 与 `stderr` 按行送入 `classify_coder_error_lines`；**仅当明确命中 `CoderDiagnosticCategory::AuthExpired`**（例如 `401 Unauthorized`、`not logged in`、`please sign in`、`authentication expired`）时，同步返回 `Err(SplitFlowError::ProcessSupervision(format!("[diag:auth_expired] agy startup preflight detected invalid/expired authentication: {detail}; run 'agy login' on Mac host or use gh_branch_push + workspace_prepare(update_lockfile=true, push_lockfile=true)")))`；若输出为空（如测试桩 `exit 1`）或未命中明确鉴权错误，以及超时，均保持 **fail-open** 不阻断派单。

### `DD-44-04`：子进程无输出首字节超时看门狗（`first_byte_timeout`，对应 `REQ-44-03`）

1. **配置契约**：
   - `splitflow_coder::DEFAULT_FIRST_BYTE_TIMEOUT_SECS: u64 = 60`。
   - `CoderConfig.first_byte_timeout: Option<Duration>`：默认 `Some(Duration::from_secs(60))`；`CoderConfig::from_env()` 读取 `SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS`：
     - `"0"` → `None`（显式禁用首字节看门狗，仅受 `max_runtime` 约束）；
     - `1..=MAX_RUNTIME_SECONDS`（`1..=7200`）→ `Some(Duration::from_secs(n))`；
     - 非数字或 `> 7200` → `Err(SplitFlowError::ContractViolation(...))`。
   - `DaemonConfig.coder_first_byte_timeout_seconds: u64`：默认 `60`，合法范围 `0..=7200`；在 `assembly.rs` 中当 `== 0` 映射为 `None`，`> 0` 映射为 `Some(Duration::from_secs(v))`。
2. **进程组监管行为（`UnixProcessSupervisor` 与 `LocalTestSupervisor` 对齐）**：
   - `SpawnJobRequest` 与 `CoderSpawnRequest` 新增 `pub first_byte_timeout: Option<Duration>`（`SpawnJobRequest::validate` 要求当 `Some(d)` 时 `d >= Duration::from_millis(10)`，默认非编码通道传 `None`）。
   - 每次尝试（含 429 模型回退产生的新子进程尝试）独立初始化 `attempt_raw_bytes = AtomicU64::new(0)` 与 `first_byte_notify = Notify::new()`。
   - 流读取器（`stdout` 与 `stderr`）一旦从管道读到非空原始字节块（在换行切分和 `line_transform` 过滤**之前**），立即执行 `fetch_add(len)` 并在 `prev == 0` 时调用 `first_byte_notify.notify_one()`（留存单次唤醒 permit，配合 `select!` 前 `attempt_raw_bytes.load(Ordering::Acquire) > 0` 双重检查彻底消除多线程首次轮询前丢唤醒窗口）。因此即便 CLI 首行输出的是被 `stream_filter` 丢弃的 `{"type":"system"}` 心跳事件，只要进程真正吐出了任何字节，首字节看门狗即立即解除，绝不误杀正常推理中的任务。
   - 若在 `first_byte_deadline = Instant::now() + first_byte_timeout` 到期（且早于 `overall_deadline`）时 `attempt_raw_bytes == 0`：
     - 调用 `terminate_process_group`（`SIGTERM` → `grace_period` → `SIGKILL` 连根清理 `-pgid`）；
     - 终态设为 `JobStatus::TimedOut`；
     - `snapshot.metadata` 写入：
       - `"timeout_reason": "first_byte_timeout"`
       - `"first_byte_timeout_ms": first_byte_timeout.as_millis() as u64`
       - `"first_byte_timeout_seconds": first_byte_timeout.as_secs()`
       - `"raw_output_bytes": 0`
   - 若 `overall_deadline`（`max_runtime`）到期：
     - 终态设为 `JobStatus::TimedOut`，`snapshot.metadata` 写入 `"timeout_reason": "max_runtime"` 与 `"raw_output_bytes": attempt_raw_bytes`。
   - 正常或异常退出时，`snapshot.metadata` 同样记录 `"raw_output_bytes": attempt_raw_bytes`。

### `DD-44-05`：确定性故障与挂死诊断分类器（对应 `REQ-44-04`）

1. **分类枚举与输出结构（`crates/splitflow-coder/src/diagnostics.rs`）**：
   ```rust
   #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
   #[serde(rename_all = "snake_case")]
   pub enum CoderDiagnosticCategory {
       AuthExpired,
       StdinOrInteractiveBlocked,
       NetworkTimeout,
       QuotaExhausted,
   }

   #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
   pub struct CoderDiagnostic {
       pub category: CoderDiagnosticCategory,
       pub summary: String,
       pub remediation: String,
   }
   ```
2. **无误报决策表（仅在终态为 `JobStatus::Failed` 或 `JobStatus::TimedOut` 时触发；`Succeeded` 与用户主动 `Stopped` 不生成错误诊断）**：
   - 行提取规则：与 `quota::is_quota_exhausted_output` 一致，JSON 行仅在 `is_engine_error_event(&map)` 为真时提取错误字段文本（忽略 `assistant`、`tool_use`、`tool_result` 等业务代码/测试输出行，防止待测代码里包含 `"401"` 或 `"ETIMEDOUT"` 字符串造成误报）；非 JSON 行按纯文本 stderr/stdout 诊断行匹配（大小写不敏感）：
   - **优先级 1 — `auth_expired`**：命中连续短语 `"401 unauthorized"`、`"http 401"`、`"status 401"`、`"status: 401"`、`"unauthenticated"`、`"authentication failed"`、`"authentication required"`、`"authentication expired"`、`"auth token expired"`、`"oauth token expired"`、`"invalid api key"`、`"api key invalid"`、`"not logged in"`、`"please log in"`、`"please sign in"`、`"login required"`，**或**命中多字段换行拼接组合条件 `lower.contains("401") && (lower.contains("unauthorized") || lower.contains("auth") || lower.contains("token") || lower.contains("credential") || lower.contains("login") || lower.contains("sign in"))`（确保 `{"type":"error","error":{"code":401,"message":"Unauthorized"}}` 等多字段 JSON 错误对象稳定命中，同时对 `"assertion failed on 401"` 等单数字错误零误报）。
   - **优先级 2 — `stdin_or_interactive_blocked`**：
     - (a) 文本命中 `"inappropriate ioctl for device"`、`"enotty"`、`"stdin is not a tty"`、`"not a tty"`、`"cannot read from stdin"`、`"eof on stdin"`、`"unexpected eof reading stdin"`、`"waiting for user confirmation"`、`"waiting for approval"`、`"interactive mode required"`、`"permission prompt"`、`"trust this directory"`、`"trust this folder"`；**或**
     - (b) `status == JobStatus::TimedOut && timeout_reason == Some("first_byte_timeout") && raw_output_bytes == 0`（无输出首字节挂死，明确提示 CLI 在 `stdin=/dev/null` 下卡在交互式登录/权限/TTY 门禁或启动前假死）。
   - **优先级 3 — `quota_exhausted`**：`is_quota_exhausted_output(lines)` 为真（所有回退模型均耗尽配额）。
   - **优先级 4 — `network_timeout`**：
     - (a) 文本命中 `"etimedout"`、`"econnreset"`、`"econnrefused"`、`"ehostunreach"`、`"enetunreach"`、`"enotfound"`、`"temporary failure in name resolution"`、`"dns error"`、`"tls handshake eof"`、`"connection timed out"`、`"request timed out"`、`"upstream timeout"`、`"gateway timeout"`、`"http 504"`、`"deadline_exceeded"`、`"deadline exceeded"`、`"socket hang up"`，**或**命中多字段组合条件 `lower.contains("504") && (lower.contains("timeout") || lower.contains("gateway") || lower.contains("upstream"))`；**或**
     - (b) `status == JobStatus::TimedOut && timeout_reason == Some("max_runtime") && raw_output_bytes > 0`（已收到首字节流但后续上游响应超时耗尽 `max_runtime`）。
3. **可观测性注入**：
   - 若 `diagnose_coder_outcome` 返回 `Some(diag)`：
     - 在 `snapshot.metadata` 写入 `"coder_diagnostic": serde_json::to_value(&diag)`；
     - 向任务日志末尾追加单行：`[splitflow:diagnostic] <category>: <summary> | remediation: <remediation>`（在 `UnixProcessSupervisor` 中保持 `log_writer` 打开直至 `post_exit_hook` 完成，必须在 `write_snapshot_atomic` 持久化终态 `snapshot.json`、`watch_tx.send` 广播终态及 `dispatch_notification` 之前写入并 `flush` 到 `output.log`；其中 `remediation` 明确包含本机登录/权限排查指令及 `gh_branch_push + workspace_prepare(update_lockfile=true, push_lockfile=true)` 0-Token 锁文件兜底通道）。

---

## 5. 状态机、并发与幂等性

- **仓库级串行互斥**：`prepare_with_lockfile_sync` 全程持有 `GitWorkspaceManager::repo_mutex(&resolved.canonical_repo)`，同一仓库并发 `workspace_prepare` / `workspace_cleanup` 严格串行，不会交错执行 `git add`/`commit`/`push`。
- **幂等键与重入**：
  - 当锁文件已与 `package.json`/`Cargo.toml` 同步时，重复调用 `workspace_prepare(..., update_lockfile=true, push_lockfile=true)` 产生空 porcelain diff，不生成重复提交、不触发远端空推，返回当前 `head_commit`、`updated_lockfiles: []`、`lockfile_pushed: false`。
  - 当本地提交已生成但前次 `push_lockfile=true` 因瞬态网络失败时，再次调用 `workspace_prepare(..., update_lockfile=false, push_lockfile=false)` 会按 `UseExistingLocal` 无损保留本地锁文件提交（`local_sha` 是 `remote_sha` 的后代，符合 `tc03` 无损保留不变量）。

---

## 6. 故障、回退与安全边界

1. **包管理器中途失败或产生越界文件**：
   - 命令非 0 退出 → 直接返回 `SplitFlowError::Worktree`，不提交、不推送。
   - 产生非白名单文件（如恶意脚本或构建钩子写出 `src/hack.rs` 或 `.npmrc`）→ `audit_lockfile_only_porcelain_z` 返回 `SplitFlowError::ContractViolation`，保留现场供 `workspace_inspect` 取证，绝不自动提交，也绝不调 `git reset --hard` / `git clean -fd` 误删文件。
2. **远端推送被拒（如远端分支已有新提交导致 non-fast-forward 或权限不足）**：
   - `git push origin HEAD:refs/heads/<branch>` 不带 `--force`，直接失败并返回 `SplitFlowError::Worktree`（附 `stderr` 详情），不静默吞错、不把 `GatewayState` 标记为已推送。
3. **首字节超时子进程残留防护**：
   - `first_byte_timeout` 复用 `UnixProcessSupervisor::terminate_process_group`（`WNOWAIT` 锚定 leader zombie + `-pgid` `SIGTERM` → `SIGKILL`），确保 CLI 派生的任何多层孙进程全部被内核回收，零僵尸残留。

---

## 7. 接口兼容性、配置与可观测性

- **MCP Wire 100% 向后兼容**：`workspace_prepare` 新增的两个字段均为可选且默认 `false`；不传时入参与出参 JSON 与基线完全一致。
- **新增环境变量**：`SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS`（可选整数，默认 `60`，`0` 表示关闭首字节超时，上限 `7200`）。
- **新增 `JobSnapshot.metadata` 可观测键**（仅通道三/监管器增量补充，不破坏现有键）：
  - `raw_output_bytes: u64`
  - `timeout_reason: "first_byte_timeout" | "max_runtime"`（仅 `TIMED_OUT` 时存在）
  - `first_byte_timeout_ms: u64`、`first_byte_timeout_seconds: u64`（仅 `first_byte_timeout` 触发时存在）
  - `coder_diagnostic: { category, summary, remediation }`（仅非成功且命中确定性分类时存在）

---

## 8. 发布与回退前提、风险与设计决策依据

- **为什么选择扩展 `workspace_prepare` 而非拆出第 9 个 `workspace_sync_lockfile` 工具？**
  1. 云端在 `gh_branch_push` 推送 `package.json` 后进入 Stage 4a/4b 前**必须**调用 `workspace_prepare` 以在 `GatewayState` 注册 `WorktreeContext` 并安装依赖；若拆成两个工具，调用方需先 `workspace_prepare(install_deps=false)` → `workspace_sync_lockfile` → `workspace_prepare(install_deps=true)` 共 3 次跨洋 MCP 往返，违背移动端单回合步数收敛原则（`#56`）。
  2. 保持 8 个核心工具名不变，对现有 Schema 测试与并行演进分支冲突最小，且默认 `false` 严格保持 fail-closed。
- **回退方案**：代码变更全部收敛在单仓库 Workspace Crates 与 JSON Schema 内，无数据库迁移或外部持久化格式破坏；如需回退，直接 revert 实现 PR 即可恢复原基线行为。
