# Issue #44 实现与测试验证证据 (`verification.md`)

- **仓库 / Issue**: `lzh840723/SplitFlow` / [#44](https://github.com/lzh840723/SplitFlow/issues/44)
- **分支 / 工作区**: `codex/44-zero-token-lockfile-sync`（`/Users/lzh/Documents/dev/SplitFlow-wt-44`）
- **基线提交 (`base`)**: `8c82da1f654021938eac896616af467a027d6ab5`（已变基同步并发合入的 `#70` 与 `#71`）
- **冻结规范包摘要 (`bundle`)**: `44c9d0ae71c8cec53e63be54553bae5cacd42bdcbd558adf736122236af08bff`
- **授权范围摘要 (`scope_sha256`)**: `e6597d50a6be4e074a126dafe2d40b96a7a086339052548a4e33c5d17996a3af`
- **测试补充 (`test_supplement`)**: 无（精确执行全部已批准 `TC-44-01`..`TC-44-08`）

---

## 1. 受测环境与依赖锁定标识

| 项目 | 实测值 |
| :--- | :--- |
| 操作系统 | `macOS 26.7.3 (Build 25G342)` |
| Rust 编译器 | `rustc 1.99.1 (58cf8f9c3 2026-10-13)` |
| Cargo 版本 | `cargo 1.99.1 (5f94df478 2026-08-27)` |
| `Cargo.lock` SHA-256 | `f269f782403a81a0dc7aafb3c47e3d7f573e3a06ed6e2bb02026e14711ea0702` |
| 环境标识 (`environment`) | `macos-26.7.3-25G342/rustc-1.99.1-58cf8f9c3/cargo-lock-f269f782403a81a0dc7aafb3c47e3d7f573e3a06ed6e2bb02026e14711ea0702` |

---

## 2. 执行单元与波次调度执行记录

依据 `docs/design/issue-44/execution-plan.json`（`topology_identity: f5ea9987ea0d190ef2c5488558daf7894ad4c797fd8b806d73f5c762a22fd4a7`，`workspace_mode: primary_serial`）分三波串行完成：

1. **Wave 1 — `U-44-01`（`splitflow-core` & `splitflow-workspace` 0-Token 锁文件同步、白名单与安全推送）**
   - 新增 `WorkspacePrepareOutcome`（`#[serde(flatten)] pub worktree: WorktreeContext` + `updated_lockfiles` / `lockfile_commit` / `lockfile_pushed` 条件序列化，默认关闭时 Wire JSON 与旧版 `WorktreeContext` 100% 一致）及 `WorkspaceManagerAdapter::prepare_with_lockfile_sync` 默认委派方法。
   - 在 `GitWorkspaceManager` 中实现 `push_lockfile => update_lockfile` 前置门禁、受保护分支拦截（`main` / `master` / 主工作区分支 / `origin/HEAD` 默认分支）、四锁文件根级白名单（`pnpm-lock.yaml` / `package-lock.json` / `yarn.lock` / `Cargo.lock`）、两级 `--ignore-scripts` 受控锁文件生成、工作区内软硬符号链接拒绝（`verify_regular_non_symlink_lockfile`）、保留首字节空格的 `git status --porcelain=v1 -z -uall` 逐条审计、暂存区 1:1 二次核验、无头 Git 身份回退（`splitflowd <splitflowd@localhost>`）、幂等重入以及 `git push origin HEAD:refs/heads/<branch>`。同时补齐 `yarn.lock` 冻结安装（`yarn install --frozen-lockfile`）。
2. **Wave 2 — `U-44-02`（`splitflow-supervisor` 首字节看门狗 & `splitflow-coder` 启动自检与四分类诊断）**
   - 在 `SpawnJobRequest` / `UnixProcessSupervisor` 中新增 `first_byte_timeout: Option<Duration>`、`PostExitContext.{raw_output_bytes, captured_raw_lines}` 与 `PostExitOutcome.append_log_lines`（在终态落盘前刷入 `JobSnapshot.log_tail` 与 `output.log`），使用 `Notify::notify_one()` 单许可机制在 `line_transform` 过滤前精确统计首字节并解除首字节定时器。
   - 在 `splitflow-coder` 中新增 `CoderConfig.first_byte_timeout`（`SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS`，默认 `60s`，`0` 禁用）、`diagnostics.rs`（`verify_coder_executable` 预派工可执行性自检、`CoderDiagnosticCategory` 四分类优先级裁决 `auth_expired > stdin_or_interactive_blocked > quota_exhausted > network_timeout` 且严禁扫描 `assistant`/`tool_result` 载荷避免误报）、`probe_agy_preflight` 鉴权过期前置快失败拦截，以及 `LocalTestSupervisor` 同构实现。
3. **Wave 3 — `U-44-03`（`splitflowd` MCP 网关契约、缓存一致性、Schema 与编排文档同步）**
   - 扩展 `WorkspacePrepareArgs`、`DaemonConfig`、`assembly::build_production_adapters_with_auth_guard`、`contracts/mcp-tools.schema.json`、`.env.example`、`README.md` 与 `skills/splitflow-orchestrator/SKILL.md`，并在 `tools::workspace_prepare` 中将最终 `outcome.worktree`（含锁文件同步产生的新 `head_commit`）写入 `worktrees` 内存缓存，确保后续 `dispatch_coder_job` / `run_integration_probe` 基线一致。

---

## 3. 全量验证命令与测试用例映射（`TC-44-01` .. `TC-44-08`）

### 执行命令与退出码

```sh
set -o pipefail && cargo test --manifest-path /Users/lzh/Documents/dev/SplitFlow-wt-44/Cargo.toml --workspace -- --test-threads=2
```

- **退出码**: `0`
- **汇总结果**: 全工作区 9 个 Crates 共 **164 个测试全部通过，0 失败，0 跳过**：
  - `splitflow-auth`: `13 passed`
  - `splitflow-coder`: `21 passed`
  - `splitflow-core`: `8 passed`
  - `splitflow-supervisor`: `12 passed`
  - `splitflow-tauri-qa`: `5 passed` + `verifier_interop`: `2 passed`
  - `splitflow-verifier-cdp`: `26 passed`
  - `splitflow-verifier-macos`: `7 passed`
  - `splitflow-workspace`: `12 passed`
  - `splitflowd`: unit `2 passed` + `cli_and_assembly` `9 passed` + `gateway_contract` `29 passed` + `github_tools_e2e` `10 passed` + `ops_tools_e2e` `8 passed`

### 批准测试用例逐项核对表

| TC ID | 状态 | 实现与测试代码定位 (`file:symbol`) | 实测验证摘要 |
| :--- | :---: | :--- | :--- |
| `TC-44-01` | `passed` | `crates/splitflow-workspace/src/manager.rs:prepare_with_lockfile_sync`<br>`crates/splitflow-workspace/src/manager.rs:maybe_push_pending_lockfile_commits`<br>`crates/splitflow-workspace/src/lib.rs:tc44_01_zero_token_lockfile_sync_commit_push_and_idempotent_reentry` | 验证 `update_lockfile=false` 保持 `--frozen-lockfile` 拒绝；开启 `update_lockfile=true, push_lockfile=true` 后自动生成锁文件（含 `pnpm` 与 `cargo generate-lockfile` 路径）、校验无头 Git fallback 身份提交、推送 `origin/feat/44-livekit`、随后通过冻结安装；已同步时二次重入幂等无空提交无重推；若首次 `git push` 瞬态失败导致本地锁文件提交尚未推送，重入调用在工作树空 diff 下自动核验仅含白名单锁文件提交并补推恢复。 |
| `TC-44-02` | `passed` | `crates/splitflow-workspace/src/manager.rs:select_lockfile_update_commands`<br>`crates/splitflow-workspace/src/manager.rs:audit_lockfile_only_porcelain_z`<br>`crates/splitflow-workspace/src/lib.rs:tc44_02_multi_package_manager_detection_and_leading_space_porcelain` | 覆盖 `npm`（`--package-lock-only --ignore-scripts` + `npm ci`）、`yarn`（`yarn install --ignore-scripts` 生成 + `yarn install --frozen-lockfile` 冻结安装）、Tier-2 `package.json -> package-lock.json` 首次引导及无清单空仓 Fail-Closed。 |
| `TC-44-03` | `passed` | `crates/splitflow-workspace/src/manager.rs:verify_regular_non_symlink_lockfile`<br>`crates/splitflow-workspace/src/manager.rs:sync_and_seal_lockfiles`<br>`crates/splitflow-workspace/src/lib.rs:tc44_03_lockfile_security_gate_rejects_non_lockfiles_symlinks_and_protected_branches` | 验证 `push_lockfile=true && update_lockfile=false` 直接报 `ContractViolation`；验证 `audit_lockfile_only_porcelain_z` 首字节空格（`" M package-lock.json\0"`）、多锁文件及双 token `R`/`C` 解析；包管理器越界改动 `README.md` / `nested_dir/backdoor.txt`、外部符号链接与**指向工作区内部 `package.json` 的 `package-lock.json` 软链接**均被 `ContractViolation` 拦截（零 `git add`/提交/推送，且不执行破坏性 `git reset`/`git clean` 保留现场取证），远端引用零推进；`main`/`master`/`develop`/`trunk` 保护分支均被 Fail-Closed 拒绝。 |
| `TC-44-04` | `passed` | `crates/splitflow-supervisor/src/supervisor.rs:spawn_job`<br>`crates/splitflow-supervisor/src/lib.rs:tc_44_04_first_byte_timeout_reaps_silent_hang_and_disarms_on_first_raw_byte` | 验证零输出进程及子孙进程树在 `first_byte_timeout` 到期后被 `SIGTERM -> SIGKILL` 回收，状态为 `TimedOut`、`metadata.timeout_reason == "first_byte_timeout"`、`raw_output_bytes == 0`，且 `append_log_lines` 在终态快照落盘前可见；首字节被 `line_transform` 过滤掉的 JSON 噪声仍能通过 `Notify::notify_one()` 解除首字节看门狗直至自然 `Succeeded`。 |
| `TC-44-05` | `passed` | `crates/splitflow-coder/src/diagnostics.rs:verify_coder_executable`<br>`crates/splitflow-coder/src/quota.rs:probe_agy_preflight`<br>`crates/splitflow-coder/src/adapter.rs:tc44_05_startup_cli_executable_and_agy_auth_preflight_fast_fail` | 验证 CLI 二进制缺失、非可执行权限（`0644`）或指向目录时在派工前同步返回含 `[diag:cli_unavailable]` 的 `ProcessSupervision`；`agy usage --json` 返回未登录/401 时同步快失败返回 `[diag:auth_expired]` 且不拉起 `agy -p`；普通非鉴权错误（如未知子命令）保持 Fail-Open 正常派工。 |
| `TC-44-06` | `passed` | `crates/splitflow-coder/src/diagnostics.rs:diagnose_coder_outcome`<br>`crates/splitflow-coder/src/adapter.rs:tc44_06_four_category_coder_diagnostics_and_no_assistant_false_positives` | 精确覆盖四分类结构化诊断：`stdin_or_interactive_blocked`（首字节超时）、`auth_expired`（`Unauthorized` / 401）、`network_timeout`（`ETIMEDOUT` / `504`）、`quota_exhausted`（`429 RESOURCE_EXHAUSTED` 全部候选耗尽）；同时验证 `assistant`/`tool_result` 消息内包含 `"HTTP 401 Unauthorized and ETIMEDOUT 504"` 文本并以 `exit 1` 失败（`JobStatus::Failed`）时零误报 `coder_diagnostic`，以及首字节输出后挂起触发 `max_runtime` 时不会误判为 `stdin_or_interactive_blocked`。 |
| `TC-44-07` | `passed` | `crates/splitflow-core/src/models.rs:workspace_prepare_outcome_preserves_wire_parity_when_lockfile_sync_inactive`<br>`crates/splitflowd/src/tools.rs:workspace_prepare`<br>`crates/splitflowd/src/assembly.rs:build_production_adapters_with_auth_guard`<br>`crates/splitflowd/tests/gateway_contract.rs:tc_44_07_workspace_prepare_lockfile_sync_wire_cache_and_first_byte_assembly` | 验证 MCP `workspace_prepare` 默认省略新参数时 Wire JSON 与旧版 `WorktreeContext` 键集合完全一致；`push_lockfile=true, update_lockfile=false` 返回 JSON-RPC `-32602`；`update_lockfile=true, push_lockfile=true` 返回新增 3 字段并将更新后的 `head_commit` 写入 `state.worktrees` 缓存；同时组装真实 `UnixProcessSupervisor` + `HeadlessCoderAdapter` 验证 `SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS=1` 端到端生效。 |
| `TC-44-08` | `passed` | `crates/splitflowd/tests/gateway_contract.rs:tc_06_tools_list_matches_frozen_contract_schema_1_to_1`<br>`crates/splitflowd/tests/gateway_contract.rs:tc_01_config_parses_env_example_and_redacts_secrets`<br>`crates/splitflowd/tests/gateway_contract.rs:tc_38_05_mcp_instructions_budget_tokens_and_tool_description_parity`<br>`crates/splitflowd/tests/gateway_contract.rs:tc_38_06_skill_md_and_probe_json_contract_assertions` | 全工作区 164 项单测与契约集成测试全绿通过：`tools/list` 实时运行时 Schema 与 `contracts/mcp-tools.schema.json` 1:1 对齐，`.env.example` 完整解析无遗漏，`initialize.instructions` Token 预算与 `SKILL.md` 编排契约全部通过断言。 |

---

## 4. 关键边界条件与变异点针对性复核

| 关键安全/确定性不变量 | 代码防线位置 | 变异复核结论 |
| :--- | :--- | :--- |
| 保留 `git status --porcelain=v1 -z -uall` 首字节空格 | `crates/splitflow-workspace/src/manager.rs:audit_lockfile_only_porcelain_z` | 仅去尾部 `\0` 后按 `\0` 切分，绝不调用 `.trim()` / `.trim_start()`；`tc44_03` 实测首个未暂存修改 `" M package-lock.json\0"` 精确解析出 `relpath == "package-lock.json"`。 |
| 工作区内软链接（In-Worktree Symlink）越界拦截（`F-44-01`） | `crates/splitflow-workspace/src/manager.rs:verify_regular_non_symlink_lockfile` | 先对目标锁文件路径调用 `fs::symlink_metadata` 拒绝 `is_symlink()`，再调用 `verify_safe_worktree_file` 与 `is_file()`；`tc44_03` 实测将 `package-lock.json` 软链接至工作区内 `package.json` 被确定性拒绝且零提交零推送。 |
| 首字节看门狗唤醒竞态与过滤前计数（`F-44-04`） | `crates/splitflow-supervisor/src/supervisor.rs:pump_stream` | 在 `line_transform` 之前累加 `attempt_raw_bytes` 并调用 `Notify::notify_one()`（保留单许可避免 `select!` 间隙丢失通知）；`tc_44_04` 实测全噪声流不会误触发超时。 |
| 结构化 JSON 多字段匹配与防 `assistant` 载荷误报（`F-44-03`） | `crates/splitflow-coder/src/diagnostics.rs:extract_engine_error_texts` | JSON 行仅在 `is_engine_error_event(&map)` 为真时提取 `ERROR_BEARING_FIELDS` 文本，忽略 `assistant`/`tool_use`/`tool_result`；`tc44_06` 实测 `assistant`/`tool_result` 输出含 `"HTTP 401 Unauthorized and ETIMEDOUT 504"` 并以 `exit 1` 失败时零误报 `coder_diagnostic`。 |
| 无头环境缺少全局 Git user 配置 | `crates/splitflow-workspace/src/manager.rs:sync_and_seal_lockfiles` + `GIT_CONFIG_GLOBAL=/dev/null` 测试隔离 | 读取本地/环境 `user.name` & `user.email` 缺失时自动显式注入 `-c user.name=splitflowd -c user.email=splitflowd@localhost`；`tc44_01` 在 `GIT_CONFIG_GLOBAL=/dev/null` 下实测通过。 |

---

## 5. 项目级文档、图表与链接核对

1. **已同步更新的项目入口与契约文档**（均在 `scope.md` 授权路径内）：
   - `README.md`: 更新第 5.1 节工具职责总表中 `workspace_prepare`（0-Token 受控锁文件更新与推送）与 `dispatch_coder_job`（首字节超时看门狗与四分类结构化诊断），保持原有 Mermaid `flowchart TB` 架构图语法完整无损。
   - `.env.example`: 新增 `SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS=60` 模板项及注释，经 `tc_01_config_parses_env_example_and_redacts_secrets` 自动解析校验。
   - `contracts/mcp-tools.schema.json`: 补充 `workspace_prepare.inputSchema.properties.{update_lockfile,push_lockfile}`，经 Python `json.load` 与 `tc_06_tools_list_matches_frozen_contract_schema_1_to_1` 1:1 校验。
   - `skills/splitflow-orchestrator/SKILL.md`: 更新铁律 2（云端 `gh_branch_push` 改清单后调用 `workspace_prepare(update_lockfile=true, push_lockfile=true)` 0-Token 同步锁文件）与铁律 4（命中 `metadata.coder_diagnostic` 时的熔断与降级兜底路径），经 `tc_38_06_skill_md_and_probe_json_contract_assertions` 校验。
2. **无需新建独立 `docs/architecture/` 概览的依据**：仓库当前采用单 `README.md` 架构总览 + `contracts/mcp-tools.schema.json` + `skills/splitflow-orchestrator/SKILL.md` 三位一体入口，不存在独立 `docs/architecture/` 目录；已在上述既有入口完成完整同步。
3. **图表与链接核对**：核对 `docs/design/issue-44/design.md`（`flowchart TD`、`sequenceDiagram`）、`docs/design/issue-44/test-design.md` 及 `README.md`（`flowchart TB`）代码块闭合、节点引号转义与站内相对路径（`LICENSE`、`contracts/mcp-tools.schema.json`、`skills/splitflow-orchestrator/SKILL.md`），无断链或未闭合代码块。
