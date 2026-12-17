# Issue #44 独立设计审查记录（`dflow` / `dplan`）

- **Repository / Issue**：`lzh840723/SplitFlow#44`
- **基线提交**：`46198c46cdf8a9e2922f0538803fd4c21c9377ff`
- **独立审查角色**：`design-reviewer`（只读 `research` 子代理 `f7ea38e3-4791-4f00-a6c6-bf149f3ea8b1`，`allowed_paths: []`）
- **Scope SHA-256 (`scope.md`)**：`e6597d50a6be4e074a126dafe2d40b96a7a086339052548a4e33c5d17996a3af`
- **Approved Design Bundle Digest (`v3`)**：`44c9d0ae71c8cec53e63be54553bae5cacd42bdcbd558adf736122236af08bff`
- **Round-2 Role Bundle SHA-256**：`7030ccd80e107f4d20651a95b615cbba64a53aa4e72c0f3dd7718a3f170bc215`

## 受审产物固定摘要

| 角色 | 路径 | SHA-256 |
|---|---|---|
| `scope` | `docs/design/issue-44/scope.md` | `e6597d50a6be4e074a126dafe2d40b96a7a086339052548a4e33c5d17996a3af` |
| `design`（入 bundle） | `docs/design/issue-44/design.md` | `4bfbe8d3e320b8f9b0487d77bdd74e93cfb99fff17ba8e7ddc865922fb683288` |
| `test-design`（入 bundle） | `docs/design/issue-44/test-design.md` | `4c464156a6766370485e2f3aaf2703ac44749dbdb8a87fe598aba5407faf184e` |
| `traceability`（入 bundle） | `docs/design/issue-44/traceability.json` | `ff11492ddc192171b2a2c2a8e7bb7e3e01a133aed7a347fa32ad00f94c6061c5` |
| `baseline-schema`（`U-44-03` 待更新目标，不入冻结只读 bundle） | `contracts/mcp-tools.schema.json` | `63cb859920d497575a0334e4263379f7494df01ba10caa742abb5e0ba5f8e04e` |
| `execution-plan`（独立工程计划） | `docs/design/issue-44/execution-plan.json` | `baba08e7006e87aa06ff435542956550991da8207c35de54c8275dfbcbbba371` |

## 审查轮次汇总

| 轮次 | Role Bundle SHA-256 | 结论 | 发现项 | `design_conformance` |
|---|---|---|---|---|
| Round 1 | `0277fb424179811932add2bd58549a1a9ec29cb11da48e98add35e188c462abf` | `CHANGES_REQUESTED` | 1 `blocking` (`F-44-01`), 2 `major` (`F-44-02`, `F-44-03`), 1 `minor` (`F-44-04`) | `within_scope: false`（`TC-44-07`/`execution-plan.json` 含未授权路径） |
| Round 2 | `7030ccd80e107f4d20651a95b615cbba64a53aa4e72c0f3dd7718a3f170bc215` | **`APPROVED`** | **4/4 CLOSED，0 新发现** | **`within_scope: true`** |

## 逐项收敛矩阵（Round 1 → Round 2）

- **`F-44-01` (`blocking`) — CLOSED**：`crates/splitflow-workspace/src/paths.rs::verify_safe_worktree_file` 仅检查 `canonicalize` 边界而不拒绝指向 worktree 内部常规文件的 symlink。已在 `DD-44-02.3` 与 `DD-44-02.4` 中规定于 `crates/splitflow-workspace/src/manager.rs` 实现 `verify_regular_non_symlink_lockfile`，先通过 `std::fs::symlink_metadata` 显式拒绝 `meta.file_type().is_symlink()` 与 `!meta.file_type().is_file()`（返回 `SplitFlowError::ContractViolation`），并在 `TC-44-03(3e)` 同时覆盖指向仓外与指向仓内常规文件（含未跟踪 `??` 状态）的 symlink 双反例。
- **`F-44-02` (`major`) — CLOSED**：`TC-44-07` 已移除未授权文件 `cli_and_assembly.rs`，收敛至 `crates/splitflowd/tests/gateway_contract.rs` 与 `crates/splitflowd/src/{config.rs,assembly.rs}` 内联测试；`execution-plan.json` 中 `U-44-01`..`U-44-03` 的 `write_paths`/`allowed_paths` 已全部收窄至 `scope.md` 精确授权文件清单。
- **`F-44-03` (`major`) — CLOSED**：`DD-44-05.2` 在优先级 1 与优先级 4 分别补充了 `401` 与 `504` 多字段换行拼接组合匹配谓词（覆盖 `{"type":"error","error":{"code":401,"message":"Unauthorized"}}` 等多字段 JSON 错误对象且对普通单测 `"assertion failed on 401"` 零误报），并在 `TC-44-06` 新增场景 F（双模型链全部 429 失败退出 → `quota_exhausted`）及多字段 `401`/`504` 用例。
- **`F-44-04` (`minor`) — CLOSED**：`DD-44-04.2` 改用留存唤醒 permit 的 `first_byte_notify.notify_one()` 配合 `attempt_raw_bytes` 双重检查；`DD-44-05.3` 明确 `UnixProcessSupervisor` 在 `write_snapshot_atomic` / `watch_tx.send` / `dispatch_notification` 前将 `append_log_lines` 写入并 `flush` 至 `output.log`；`TC-44-01` 明确通过 `GIT_CONFIG_GLOBAL=/dev/null` 与 `GIT_CONFIG_NOSYSTEM=1` 隔离宿主机全局 `~/.gitconfig`。
