# SplitFlow

> **一脑双工（One Cloud Brain, Dual Local Engines）** —— 面向以 GitHub 为中心的敏捷开发工作流，采用 **Rust** 构建的高可靠 macOS 本地 MCP 调度守护进程（`splitflowd`），将 **移动端/云端思考规划（Gemini）**、**本机真机测试与画面确认（原生 Tauri/CDP 探针 + `dispatch_agy_qa` 本机 Antigravity 免改仓真机实测）** 与 **纯粹确定性编码（Antigravity Headless）** 彻底解耦。

---

## 核心能力亮点

1. **三轨互补的本机真机验证（Channel 2）**
   - **Stage 4a（0-Agy-Token CLI 门禁）**：`run_integration_probe(runtime_kind="cli")` 执行全仓单测与生产构建。
   - **Stage 4b（0-Agy-Token 原生宿主探针）**：`run_integration_probe(runtime_kind="tauri"|"electron"|"web"|"backend_service")` 支持可见硬件 GPU 窗口（`headless=false`）、双实例对联（`instances=1..=2`）与 14 类连续交互原语 `steps`（`navigate` / `wait_for` / `click` / `dblclick` / `hover` / `drag` / `fill` / `press_key` / `assert_visible` / `assert_text` / `assert_eval` / `switch_window` / `sleep_ms` / `screenshot`）。
   - **免改仓本机 Antigravity 真机实测（`dispatch_agy_qa`）**：无需先为被测工程编写 `dplan` 或植入探针代码，直接委派 Mac 本机 `Antigravity (agy)` 在隔离只读 worktree 中拉起真实前台 APP、采集 macOS `screencapture` 截图并输出结构化 `qa-report.json`，执行后通过 Git Diff 守卫强制确保被测仓库源码零篡改，并支持 `poll_job(include_screenshots=true)` 直传内联 MCP `ImageContent`（`image/png`）真机截图。
2. **跨任务持久化 429 模型冷却账本（#54）与非交互无头稳定性**
   - 自动解析 `AGY_ERROR`（含 `Resets in XhYmZs`）与 `agy 1.5.32` `usage --json`（`remaining_fraction` / `reset_time`），以 `0o600` 原子持久化 `<state_dir>/model_cooldowns.json`，冷却期内 `O(1)` 零子进程开销直达健康 Gemini 模型（全员冷却自动挑选最早到期模型 Fail-Open 兜底）；默认禁用无额度的 `codex` 引擎（`SPLITFLOW_ENABLE_CODEX_ENGINE=false`）。
   - 无头调用自动注入 `--dangerously-skip-permissions` 与 `--disable-slash-commands`，配合 Antigravity/Gemini `stream-json` 实时工具摘要提炼，彻底消除后台 `stdin=/dev/null` 交互审批假死与日志黑盒。
3. **滑动空闲看门狗 + 安全总上限双层超时（#52）与网关等待钳制**
   - `UnixProcessSupervisor` 原子追踪 `raw_output_bytes` 与 `last_activity_at`，区分 `timeout_reason = "idle_timeout" | "max_runtime"` 级联清理整棵 Unix `pgid` 进程树；服务端默认通过 `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS=25` 钳制单次内联阻塞时长，免疫云端 Custom MCP 网关 ~45s 硬超时断连。

---

## 标准三通道 9 个核心 MCP 工具（及可选 10 个内置 `gh_*` 工具）

完整 JSON Schema 见 [`contracts/mcp-tools.schema.json`](contracts/mcp-tools.schema.json)，云端总控技能见 [`skills/splitflow-orchestrator/SKILL.md`](skills/splitflow-orchestrator/SKILL.md)：

- **通道一（0-Token 场地）**：`workspace_prepare`、`workspace_inspect`、`workspace_cleanup`
- **通道二（真机门禁与实测）**：`run_integration_probe`、`dispatch_agy_qa`、`dispatch_local_gemini_gui`
- **通道三（纯编码与进程组控制）**：`dispatch_coder_job`、`poll_job`（支持 `include_screenshots=true` 直传 `ImageContent`）、`stop_job`
- **通道零（可选内置 GitHub 控制面，`SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true`）**：`gh_issue_list`、`gh_issue_read`、`gh_issue_write`、`gh_issue_comment`、`gh_repo_read`、`gh_branch_push`、`gh_pr_create`、`gh_pr_read`、`gh_pr_wait_review`、`gh_pr_merge`

## 快速编译与全量契约测试

```bash
cargo test --workspace
cargo install --path crates/splitflowd --force
```

## License

Released under the [MIT License](LICENSE).
