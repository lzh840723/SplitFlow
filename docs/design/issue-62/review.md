# Issue #62 独立设计审查记录（`dflow` / `dplan` v3）

- **Repository / Issue**：`lzh840723/SplitFlow#62`（`Refs #52`, `Refs #54`）
- **基线提交 (`main`)**：`46198c46cdf8a9e2922f0538803fd4c21c9377ff`
- **独立审查角色**：`design-reviewer`（只读 `research` 子代理 `8a2da368-ad72-4e38-8359-c709e63f6aed`，`allowed_paths: []`，完整指令适配 `design_workflow_roles.py`）
- **Design Bundle Digest (`v3`)**：`5b4a828288c08b449d885bee6f2912fb936ecb3c98d20ca6477c8fc6b984d941`
- **`scope.md` SHA-256**：`5173ba1899e867c1b2773fe61e38b9fd223e1f4d56f0ff8f6c97712c24000622`
- **Round-2 Role Bundle SHA-256**：`4ca66144c3679a388f7485c2c17f4fde2953acfa450b9b01b8c1364565feec58`

## 审查轮次汇总

| 轮次 | Role Bundle SHA-256 | 结论 | 发现项 | `design_conformance` |
| :--- | :--- | :--- | :--- | :--- |
| Round 1 | `af15a2375408498b6b14454e349a690ca15b807ab567d9be8ad914805d81f999` | `CHANGES_REQUESTED` | 2 `blocking` (`DR-62-01`..`02`), 1 `major` (`DR-62-03`), 1 `minor` (`DR-62-04`) | `within_scope: true` |
| Round 2 | `4ca66144c3679a388f7485c2c17f4fde2953acfa450b9b01b8c1364565feec58` | **`APPROVED`** | **4/4 CLOSED，0 新发现** | `within_scope: true` |

## 逐项收敛矩阵（Round 1 → Round 2）

- `DR-62-01` (`blocking`)：**CLOSED** — 为 `dispatch_agy_qa` 装配独立 `qa_workspace_manager`（`workflow_checker_bin: None`）避免 `SPLITFLOW_WORKFLOW_CHECKER_BIN` 阻塞免 `dplan` QA；通过 `GatewayState` 仓库级异步互斥锁与活跃 `(repo, issue_number)` 冲突拦截串行化 `prepare` 与远端对齐；槽位 `999_999` 始终检出专用 `qa/splitflow-live-verify` 并对显式 `branch` 执行 Fail-Closed `refs/remotes/origin/<b>^{commit}` 存在性校验；`TC-62-06` 增补不存在分支与 `SPLITFLOW_WORKFLOW_CHECKER_BIN` 免疫子断言。
- `DR-62-02` (`blocking`)：**CLOSED** — 明确 `AttemptOutcomeHook` 签名及仅在自然退出触发语义；在 `UnixProcessSupervisor` 与 `LocalTestSupervisor` 中只要 `attempt_outcome_hook.is_some()` 均无条件开启 `raw_capture`（即使 `fallback_candidates` 为空）；补齐 `idle_timeout` 与 `attempt_outcome_hook` 经 `CoderSpawnRequest`/`AgyQaSpawnRequest`/`Supervisor*Spawner` 透传；要求 `pump_stream` 严格按 `buf_reader.consume(n)` 累加 `raw_output_bytes` 避免双计数；`ModelCooldownLedger` 显式注入 `now_epoch_secs` 并加进程内互斥锁；`TC-62-02` 增补单/尾候选 429 持久化子断言。
- `DR-62-03` (`major`)：**CLOSED** — `scope.md` 补齐 `Cargo.lock`，`execution-plan.json` 同步对齐 `U-62-01`/`U-62-02` 的 `read_paths`、`write_paths`、`allowed_paths`、`requirements` 与 `designs`。
- `DR-62-04` (`minor`)：**CLOSED** — `DD-62-01` 补充 `AgyQaReport` 集合字段 `#[serde(default)]`、`ui_exceptions -> uncaught_exceptions` / `console_errors -> console_errors` 映射与 `CompositeJobSupervisor::maybe_notify_terminal` 跳过 `Coder | AgyQa` 防重复通知；`TC-62-01`/`05`/`07` 补齐运行中遥测、`verdict: "passed"` 含错误降级与全 5 工具等待钳制子断言。
