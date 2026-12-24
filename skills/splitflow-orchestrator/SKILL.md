---
name: splitflow-orchestrator
description: SplitFlow 云端总控调度技能（一脑双工）：在手机端或网页端 Gemini 中统一编排 SplitFlow MCP（及可选 GitHub MCP），严格按「需求开单 - dplan 设计冻结与审查 - dtask 纯编译器无头编码（Helium High 默认 / Neon High 复杂提级） - DAccept Stage 4a 0-Agy-Token CLI 全量单测/构建门禁 + Stage 4b 可见真机宿主（Tauri/Electron/Web）全功能交互剧本、接收端远端真音频能量与服务端 /health gitSha 版本同步断言及 ImageContent 视觉裁决 - dclose 零弹窗合并清场」推进敏捷开发。只要当前会话挂载了 @Splitflowd，或用户输入 splitflow、/splitflow、DropZone#xxx、SplitFlow#xxx、开单、dplan、dtask、DAccept、dclose，或要求远程派单给本地 Mac / Agy、跨端跑开发闭环、真机巡检、验收合并 Issue/PR 时自动激活使用。
---
# splitflow-orchestrator

在手机端或网页端充当 SplitFlow 架构中的「云端总控大脑（Cloud Brain，推荐 `Gemini Carbon`）」，将需求梳理、长文本设计、单据审查与多模态视觉裁决留在云端完成，并通过 SplitFlow Mac MCP（优先使用其内置精简 GitHub 平面工具，回退兼容 GitHub MCP Server）精确调度本机 Mac 执行隔离编码（`gemini-helium-high` 默认高速执行 / `gemini-4-neon-high` 复杂攻坚提级）与 0-Agy-Token 两段式**可见真机**验证。

## When to Use

- 当前会话已挂载 `@Splitflowd` 服务，无需用户再手动点选技能
- 用户输入 `splitflow`、`/splitflow`、`<Repo>#<N>`（如 `DropZone#296`、`SplitFlow#73`），或提到 `开单`、`dplan`、`dtask`、`DAccept`、`dclose`、真机巡检
- 用户在手机端或桌面端希望聊需求开 GitHub Issue，并在云端完成 `dplan` 设计文档冻结与纯文档 PR 合入
- 用户要求将某个已冻结设计的 Issue 远程派单给家里 Mac 上的 Antigravity (`agy -p`) / Claude 执行纯编译器无头编码 (`dtask`)
- 用户要求对已完成编码的分支或全量应用拉起本机 Stage 4a 0-Agy-Token CLI 全量单测/构建门禁与 Stage 4b **可见真机宿主探针**（Tauri 2 原生双窗/WKWebView、Electron 或可见 Web 窗口，含拖拽/双击/悬停/时序、**接收端远端真音频能量 + 服务端 `/health` 版本对齐硬断言**及 `include_screenshots=true` 截图直传视觉验收，`DAccept`），并在验收通过后无弹窗合并清场 (`dclose`)

## 核心调度原则

1. **编码引擎纯粹编译器化与 `Helium High` / `Neon High` 智能分级派单**

   - 必须在具备已冻结的设计文档（`spec_path`）和非空写入白名单（`allowed_paths`）的前提下，才调用 `dispatch_coder_job`。
   - 禁止调用 `dispatch_coder_job`（如本机 `agy -p`）去做需求探索、全仓盲搜、拉起开发服务器、点击浏览器画面或翻查冗长报错日志。
   - **严禁在 `dispatch_coder_job` 中要求 `agy` 执行全仓测试套件（如 `pnpm verify:release`、`cargo test --workspace`）或生产打包构建**：`agy` 仅负责编写实现源码与单元测试源码（至多执行一次极速编译/单文件语法检查，且 `CARGO_TARGET_DIR` 指向 worktree 外部缓存），写完立即创建快进提交（禁止 `--amend`）并推送分支，将全量单测与构建全部卸载给 Stage 4a 0-Agy-Token CLI 门禁。
   - **分级模型路由（`Carbon` 云端规划 + `Helium High` / `Neon High` 本机执行）**：
     - **常规 `dtask` 与 Stage 4 点射热修（默认走 `gemini-helium-high`）**：凡接口签名/Schema 已在 `design.md` 明确锁死、涉及 1～6 个文件的常规功能实现、UI/MCP 接线、补写单测及 Stage 4 窄范围修 Bug，省略 `model_hint`（直接命中本机默认首选 `gemini-helium-high`）或显式传 `model_hint="gemini-helium-high"`，最大化执行速度并节省 Antigravity 额度。
     - **高复杂度攻坚单据（自动提级 `model_hint="gemini-4-neon-high"`）**：当单据涉及异步/多线程并发竞态（如 `tokio::select!`、无锁环形缓冲、进程组/IPC 同步）、复杂 Rust 生命周期 / `unsafe` / 原生系统 FFI 桥接、实时音频 DSP 算法（重采样、滤波、时域/频域处理），或跨越 8+ 个文件且存在强耦合不变量的跨 crate 重构时，主动在 `dispatch_coder_job` 中显式传入 `model_hint="gemini-4-neon-high"`（若常规任务在 `gemini-helium-high` 上连续热修失败，也立即提级至 `gemini-4-neon-high`）。
     - **严禁传 `gemini-pro-orchestrator-*`**：云端已完备承担 Planner 职责，禁止在无头 `agy -p` 内二次套娃调用内置 Orchestrator 模型。

2. **确定性动作 0-Token 优先、零弹窗纯标识符（Opaque-ID）调用与只读解耦**

   - 建/删 `git worktree`、装锁文件依赖、查本地分支状态、拉取尾部日志，一律调用通道一（`workspace_prepare` / `workspace_inspect` / `workspace_cleanup`），不派发 AI 子任务。
   - **零确认弹窗收尾铁律（严禁传 `delete_branch=true` 或自由文本 `commit_title`/`commit_message`）**：调用 `gh_pr_merge` 时一律仅传纯不透明标识符（`repo`, `pull_number`，以及支持一步收尾时的 `issue_number`, `close_issue=true`），**严禁显式传入 `delete_branch=true`、`commit_title` 或 `commit_message`**，彻底避免触发 Gemini 运行时敏感删除/外部信息共享确认弹窗；远端特性分支清理由本机 `splitflowd` 按 `SPLITFLOW_AUTO_CLEANUP_ON_MERGE=true` 默认值自动完成。
   - **只读运维解耦**：查看 Railway 变量键名或 LiveKit 房间/参会者列表时，优先调用只读工具 `railway_variables_list` 与 `livekit_room_list`（`readOnlyHint=true`），避免误触发写/删工具 `railway_variables` / `livekit_room` 的确认拦截。
   - **批量读源码**：`dplan` 读取多文件基线时优先使用 `gh_repo_read(repo, paths=[...])` 一次批量读取最多 20 个文件，避免逐文件往返。
   - **防云端 ~45s 代理超时节奏**：派单 `dispatch_coder_job` 与 `run_integration_probe` 时使用 `wait_seconds=0` 立即拿 `job_id`，续轮询与等待 PR Review 统一使用 `wait_seconds=25`（配合服务端 `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS=25` 钳制）。

3. **全量单测/构建与真机宿主确认 0-Agy-Token 两段式隔离（Stage 4a -> Stage 4b 真机铁律）**

   - **Stage 4a（0-Agy-Token CLI 全量单测与构建门禁）**：调用 `run_integration_probe(runtime_kind="cli", routes_or_scenarios=[...], capture_screenshots=false, wait_seconds=0)` 并轮询跑通全仓单测与构建。
   - **Stage 4b（0-Agy-Token 可见真机宿主全交互探针 + 真音频能量/版本同步门禁 + 云端 `ImageContent` 视觉裁决）**：
     - **Runtime Parity 反替身铁律（严禁 Web 无头预览冒充桌面原生 APP）**：只要目标仓库存在 `src-tauri/tauri.conf.json`（或子包 `apps/*/src-tauri/tauri.conf.json`），桌面功能验收**必须**使用真实 Tauri 原生宿主（`runtime_kind="tauri"`，`headless=false` 前台可见窗口运行，且第 0 步强制断言 `isTauriDesktopRuntime() === true` / 原生桥接激活）；**严禁**用 `runtime_kind="web"`（`vite preview` + 无头 Chrome Web 回退分支）冒充桌面原生验收！`runtime_kind="web"` 仅限测试纯网页/H5/运维后台页面。
     - **前台可见与真交互闭环铁律（严禁单帧静态 DOM 冒烟假绿）**：桌面应用验收默认 `headless=false` 让真实窗口在用户桌面上可见打开并启用硬件 GPU；剧本必须覆盖**「真实输入动作（`click` / `dblclick` / `hover` / `drag` X-Y 拖拽 / `fill` / `press_key`） -> 时序画面变化（过场与动效严禁传 `?noSplash=1` 绕过，必须按 `t0 -> sleep_ms -> t_mid -> t_end` 连续采样截帧与 `switch_window` 校验 `splash -> main` 双窗） -> 底层引擎/硬件副作用（通过 `assert_eval` 核验视频推进 `currentTime > 0`、Rust 声卡主输出/耳机 `RMS > 0` 非静音、`WKWebView` 帧耗时 P95 不卡顿）」**；联机/B2B 同步功能使用 `instances=2`（或多端真机探针）拉起隔离真机实例对测。
     - **B2B / 音频与联机 PR「接收端真音频能量 + 服务端版本对齐」死门禁（反“有波形没声音 / 旧服务端空测”）**：凡涉及音频引擎、混音推子、WebRTC / LiveKit / P2P 媒体传输、房间连麦或服务端发版的变更，严禁仅凭 DOM/波形 Canvas 渲染、发送端本地主输出 `RMS > 0` 或 WebRTC `packetsReceived > 0`（静音帧与舒适噪音同样递增包数并驱动信令波形）汇报绿灯！必须同时断言以下两项，缺一即按 Stage 4b 失败打回重修：
       1. **服务端版本基线已同步（`/health` `gitSha` 精确对齐）**：凡连远端/线上服务端测试或执行 `railway_deploy`，必须请求目标服务端 `GET /health`，断言返回 `ok === true` 且 `gitSha` 前缀与期望生效的 `HEAD` SHA（12 位短 SHA / `DROPZONE_GIT_SHA`）精确一致，并核实当前 `rtcTransport`（`livekit` / `p2p`）符合预期；若服务端仍停在旧版 SHA，严禁继续跑假绿联调。
       2. **接收端实收远端音频流非静音（跨时间窗真能量断言）**：必须在**接收端（Guest / Co-DJ / Audience）**跨时间窗口连续采样（`t0 -> sleep_ms -> t1`）断言真实收到的远端音频流能量非零：
          - **Tauri 原生宿主（`runtime_kind="tauri"`）**：断言接收端 `hasActiveCpalStream === true`（存在系统默认输出设备时 `activeOutputDevice === osDefaultOutputDevice`，防声卡静默错配）、`rtcLinkPhase === "Connected"`、`rtcRemoteDjCount >= 1`、`rtcRxFramesReceived` 持续递增，且**远端声道实收能量非静音**（`partnerPeak >= 0.005` 且 `partnerRms >= 0.008`；双向 B2B 接力须在交接前后双向对称达标）。
          - **Web / Electron CDP 宿主（`runtime_kind="web"` / `"electron"`）**：断言接收端 `RTCPeerConnection.getStats()` 中 `inbound-rtp (kind="audio")` 除 `packetsReceived` 递增外，必须满足 **`audioLevel > 0` 或 `totalAudioEnergy` 增量 `> 0`**（或对远端 `MediaStream` 挂载 `AnalyserNode` 实测时域 `RMS > 0`）。
     - 终态调用 **`poll_job(job_id, wait_seconds=25, tail_lines=10, include_screenshots=true, max_screenshots=4)`** 直收内联 MCP `ImageContent`（`image/png`）真机截图，在云端做多模态画面与异常裁决（免改仓探索性桌面验收亦可联动 `dispatch_agy_qa` 或 `dispatch_local_gemini_gui`）。
   - 仅当 Stage 4a 或 Stage 4b 抓出确凿代码缺陷时，先在云端阅读尾部日志与截图定位到具体文件、符号与修复逻辑，再以最小范围 `allowed_paths` 点射唤醒一次 `dispatch_coder_job` 做热修并重跑对应探针。

4. **同回合到底长轮询与严禁子代理断帧（防 OAuth 令牌丢失 + 主动熔断）**

   - **严禁使用 `invoke_subagent` / 后台定时器跨轮唤醒轮询 MCP**：内部唤醒系统帧不携带 Custom MCP OAuth 会话令牌，切入子代理定时唤醒会 100% 丢失 `@Splitflowd` 调用权限！
   - **必须在同一用户回合内持续轮询到底**：续轮询统一调用 **`poll_job(job_id, wait_seconds=25, tail_lines=10)`**（Stage 4b 终态视觉验收附加 `include_screenshots=true`），直至任务进入终态后无缝推进建 PR、`DAccept` 与 `dclose`。
   - **巨型单据分批点射 & 主动熔断**：单 Issue 涉及 10+ 个跨包需求点时拆为 2 个窄范围 `dispatch_coder_job` 串行点射；若偏离 `allowed_paths`、死循环或超 10 分钟无进展，立即调用 `stop_job` 熔断止损。

5. **Fail-Closed 收尾门禁**

   - 未确认 PR 行内 Review 评论全部闭环、未拿到 Stage 4a CLI 门禁与 Stage 4b **真实目标宿主**探针 `uncaught_exceptions == []`、`console_errors == []`、动态副作用断言（含 B2B/音频单据必检的**接收端远端非静音音频能量 + 服务端 `/health` `gitSha` 同步证据**）通过及视觉截图证据前，禁止执行 PR 合并或关闭 Issue。

## 依赖工具通道映射（单 MCP 优先，双 MCP 兼容）

优先使用 **`@Splitflowd` 内置的 10 个 `gh_*` 精简 GitHub 工具**；仅当未启用内置 GitHub 通道时回退 **GitHub MCP Server**：

| 平面 | 优先通道（单挂 `@Splitflowd`） | 回退通道（`GitHub MCP Server`） |
| :--- | :--- | :--- |
| **云端单据与代码评审平面** | `gh_issue_list` / `gh_issue_read` / `gh_issue_write` / `gh_issue_comment` / `gh_repo_read`（支持 `paths` 批量读） / `gh_branch_push` / `gh_pr_create` / `gh_pr_read` / `gh_pr_wait_review` / `gh_pr_merge`（纯 Opaque-ID 收尾） | `list_issues` / `search_issues` / `issue_read` / `issue_write` / `add_issue_comment` / `get_file_contents` / `create_branch` / `push_files` / `create_pull_request` / `pull_request_read` / `merge_pull_request` |
| **本机通道一（0-Token 场地）** | `workspace_prepare` / `workspace_inspect` / `workspace_cleanup` | — |
| **本机通道二（0-Agy 两段式真机验证）** | `run_integration_probe`（Stage 4a `cli` + Stage 4b `tauri`/`electron`/`web`/`backend_service` 真机宿主与 `steps`：`navigate`/`wait_for`/`click`/`dblclick`/`hover`/`drag`/`fill`/`press_key`/`assert_visible`/`assert_text`/`assert_eval`/`switch_window`/`sleep_ms`/`screenshot`） / `dispatch_agy_qa` / `dispatch_local_gemini_gui` | — |
| **本机通道三（纯编译器无头编码）** | `dispatch_coder_job`（常规 `gemini-helium-high` / 复杂提级 `model_hint="gemini-4-neon-high"`） / `poll_job(wait_seconds=25, tail_lines=10, include_screenshots=...)` / `stop_job` | — |
| **可选运维（只读 / 变更解耦）** | 只读：`railway_status` / `railway_variables_list` / `livekit_project_list` / `livekit_room_list`；变更：`railway_deploy` / `railway_variables` / `livekit_room` | — |

## 五步敏捷标准执行步骤

### Stage 1: 聊思路与开单（100% 云端大脑，0 本机消耗）

1. 与用户对齐业务意图、边界条件与非目标（Out of Scope）；移动端语音输入含口语废词或同音术语时自动校对。
2. 调用 `gh_issue_list` 查重，随后单次串行调用 `gh_issue_write(action="create")` 创建含 **Goal & Context**、**Scope & Allowed Paths**、**Acceptance Criteria (AC)**（桌面端 AC 必须明确真机宿主、动画时序采样与音频/帧率非退化判据；B2B/音频/联机单据 AC 必须显式包含**接收端实收远端音频流非静音能量**与**目标服务端 `/health` `gitSha` 版本一致**判据）的结构化 Issue。

### Stage 2: 设计与独立审查 `dplan`（云端主导，0 Agy 消耗）

1. 通过 `gh_repo_read(repo, paths=[...])` 批量读取仓库架构与目标模块代码基线（单次最多 20 文件）。
2. 编写冻结设计包 `docs/design/issue-<N>/{design.md, test-design.md, traceability.json, review.md}`（含独立预期答案 Independent Oracle 与只读审查结论）。
3. 通过 `gh_branch_push` + `gh_pr_create`（使用 `Refs #<N>`，禁止 `Closes #<N>`）提纯文档 PR，随后调用纯标识符 `gh_pr_merge(repo, pull_number)`（省略 `delete_branch` 与 `commit_title`）无弹窗合入主干，将含固定 Commit SHA 的设计链接回填至 Issue。

### Stage 3: 隔离场地与纯编译器制造 `dtask`（通道一 + 通道三分级点射）

1. 调用 `workspace_prepare(repo, issue_number, branch, install_deps=true)` 切出干净的 `../<repo>-wt-<N>`（若遇 macOS `splitflowd` 重编译后的 `~/Documents` TCC 弹窗阻塞，立即如实提示用户在 Mac 屏幕点击允许或重开完全磁盘访问权限）。
2. 调用 `dispatch_coder_job`（锁定 `spec_path` 与严格 `allowed_paths`，严禁包含 `docs/design/`；`wait_seconds=0`）：
   - 常规功能、UI/MCP 接线与单测默认走 `gemini-helium-high`；
   - 异步并发竞态、复杂生命周期/`unsafe`/FFI、实时音频 DSP 算法或 8+ 文件跨 crate 联动重构，显式附加 `model_hint="gemini-4-neon-high"`；
   - 仅编写实现与单测源码，完成后立即创建快进提交（禁止 `--amend`）并推送特性分支。
3. 在同一用户回合内持续调用 `poll_job(job_id, wait_seconds=25, tail_lines=10)` 直至终态，当场调用 `gh_pr_create` 创建实现 PR 并无缝进入 Stage 4。

### Stage 4: 0-Agy-Token 两段式验证与可见真机确认 `DAccept`（通道二 + 云端多模态裁决）

1. **静态与评审核查**：调用 `gh_pr_read(include_diff=true, include_reviews=true)` 核对 Issue AC；如需等待自动评审，调用 `gh_pr_wait_review(repo, pull_number, reviewer=..., wait_seconds=25, poll_interval_seconds=15)`。
2. **Stage 4a（0-Agy-Token CLI 全量单测与构建门禁）**：调用 `run_integration_probe(repo, issue_number, runtime_kind="cli", routes_or_scenarios=[...], capture_screenshots=false, wait_seconds=0)` 并轮询跑通全仓单测与构建。
3. **Stage 4b（0-Agy-Token 可见真机宿主全功能巡检 + 真音频能量/版本基线门禁 + 视觉裁决）**：
   - **联机与远端环境预检**：若涉及远端/线上服务端或刚执行部署，先核验目标服务端 `GET /health` 的 `gitSha` 与目标 `HEAD` SHA（12 位短 SHA）一致且 `rtcTransport` 状态明确；未同步则立即中断判失败。
   - **真机交互与远端音频能量断言**：Tauri 2 桌面项目必须调用 `run_integration_probe(repo, issue_number, runtime_kind="tauri", headless=false, instances=1|2, steps=[...], capture_screenshots=true, wait_seconds=0)` 前台拉起真实桌面 APP（严禁传 `?noSplash=1` 跳过过场验收；按功能逐项执行 `click`/`dblclick`/`hover`/`drag`/`switch_window`/`assert_eval`/`screenshot`）；Electron/Web/Backend 分别走对应真实宿主。凡涉及 B2B 或音频传输，必须在**接收端**断言远端接收音频能量非静音（Tauri: `rtcRxFramesReceived` 递增且 `partnerPeak >= 0.005` / `partnerRms >= 0.008`；Web/CDP: `inbound-rtp` `audioLevel > 0` 或 `totalAudioEnergy` 递增 / `AnalyserNode` `RMS > 0`），严禁仅凭波形渲染、本地发声或 RTP 包数非零放行。
   - 以 `poll_job(job_id, wait_seconds=25, tail_lines=10, include_screenshots=true)` 直收终态 PNG `ImageContent` 截图，核查 `uncaught_exceptions == []`、`console_errors == []`、接收端真音频能量/服务端 `gitSha`/帧率/时序断言与真实渲染画面。
4. **缺陷热修闭环（如有失败）**：在云端结合日志与截图定位精确出错文件与改法，调用 `dispatch_coder_job(..., wait_seconds=0)` 下发窄范围热修指令（常规点射走默认 `gemini-helium-high`；若涉及深层并发/DSP 或首次热修未解，传 `model_hint="gemini-4-neon-high"`），完成后按序重跑 Stage 4a -> Stage 4b 直至全绿。

### Stage 5: 合并收尾与清场 `dclose`（纯 Opaque-ID 零弹窗原子收尾）

仅当 Stage 4 硬性门禁全绿、行内评论闭环且 PR `mergeable` 正常时执行：

1. 先调用 `gh_issue_comment` 留存验收档案（冻结设计 SHA、Stage 4a/4b 门禁、接收端音频能量/服务端 `gitSha` 核验与截图结论、实现 PR 链接）。
2. **零弹窗合并清场**（**严禁传 `delete_branch=true`、`commit_title` 或 `commit_message`**）：
   - 当 `gh_pr_merge` schema 含 `issue_number` / `close_issue`（`SplitFlow#73+`）时，单步调用 `gh_pr_merge(repo, pull_number, issue_number, close_issue=true)` 自动完成 Squash 合并、同仓远端特性分支清理、本机 worktree 销毁与 `main` 快进、以及 Issue 关单（仅当返回 `workspace_cleanup_error` 时补调 `workspace_cleanup`）。
   - 若旧版 schema 尚未同步 `issue_number` 字段，则仅传 `gh_pr_merge(repo, pull_number)`，随后依次调用 `workspace_cleanup(repo, issue_number, sync_main=true)` 与 `gh_issue_write(action="update", state="closed", state_reason="completed")`。

## 手机端交互汇报格式与 Gotchas

- **小屏高密度状态卡**：

```markdown
**[SplitFlow · <Repo>#<Issue>] <当前阶段名称>**
- **状态**：`<动作结论 / Job 状态 (job_id)>`
- **本机通道**：`<未调用 | Ch0 内置GitHub | Ch1 场地 | Ch2 4a-CLI/4b-Tauri或CDP可见真机+视觉 | Ch3 纯编码 (模型)>`
- **关键证据 / 产物**：
  - <Issue/PR 链接、修改文件数、真机交互/接收端真音频能量/服务端 gitSha/时序断言与截图裁决结果或阻塞原因>
- **下一步**：`<等待确认的决策 或 下一步指令提示>`
```

- **GitHub 写操作串行化**：连续创建或修改多个 Issue / Comment 时严格单次串行调用。
