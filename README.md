# SplitFlow

> **一脑双工（One Cloud Brain, Dual Local Engines）** —— 面向以 GitHub 为中心的敏捷开发工作流，采用 **Rust** 构建的高可靠 macOS 本地 MCP 调度守护进程（`splitflowd`），将 **移动端/云端思考规划（Gemini）**、**本机真机测试与画面确认（原生 Tauri/CDP 探针、`dispatch_agy_qa` 本机 Antigravity 免改仓真机实测与 Local Gemini）** 与 **纯粹确定性编码（Antigravity Headless）** 彻底解耦。

---

## 1. 背景与痛点 (Background & Motivation)

在 AI 辅助软件工程进入 Agent 时代后，开发者普遍面临两个结构性矛盾：

### 1.1 高阶编码 Agent 的 Token 严重失衡
以 **Google Antigravity (`agy`)**、Claude Code、Codex CLI 为代表的本地工程 Agent 拥有完整的工作区读写和本地终端执行权，但代价是**极高的单轮上下文底噪**（自动挂载代码树索引、打开的文件、终端历史堆栈、多轮工具调用返回，甚至内置受控浏览器的高分截图与庞大 DOM 树）。

如果把“需求头脑风暴、编写详细设计文档、搭建测试环境、点击画面做结合测试、翻看数百行报错日志、审查 PR 收尾”全部塞给同一个本地编码 Agent：
- **额度被非编码任务迅速榨干**：真正花在核心源码编写上的 Token 往往不到 25%，其余全消耗在探索、陪聊和 UI 试错上；
- **同会话自审失真**：同一个 Agent 既写代码又自己验收关单，极易顺着自身的上下文惯性漏掉边界缺陷。

### 1.2 跨端协同存在“断头路”
理想的全天候敏捷体验是：**出门在外用手机端 AI 随时语音聊思路、开单、做架构审批与任务派发，家里的 Mac 自动完成本地编码与真机测试。** 但现有官方工具链之间缺少统一的调度拼图：
- **手机端 Gemini App**：具备强大的云端推理能力，且支持挂载远程 `GitHub MCP` 与自定义 `Skills`，但**无法直接触达 Mac 本机的编译环境与未推送代码**；
- **桌面端 `Gemini for macOS`**：拥有独立的常规对话额度与桌面跨窗口感知 / `@Computer use` 能力，但作为纯 GUI 应用，**没有暴露官方远程调用 API**；
- **终端 `Antigravity CLI (agy)`**：个人订阅体系下终端认证已统一收敛至 `agy`，直接拿它跑日常运维与结合测试会继续挤占宝贵的编程周限额。

**SplitFlow** 用一个常驻 Mac 后台、内存占用低于 15MB 的 **Rust 原生单二进制 MCP 守护进程（`splitflowd`）** 补齐这块缺失的拼图，让每一种 AI 工具只干它最擅长、性价比最高的那一段活。

---

## 2. 核心工程思想 (Engineering Philosophy)

1. **算力与职责解耦（Coding Agent 纯粹编译器化）**
   剥夺高阶编码 Agent 的“聊天伴侣”和“测试运维”身份，将其压缩为**只消费冻结规格书（Frozen Spec）的黑盒编译器**——Stage 3 (`dtask`) 进场只写指定范围（`allowed_paths`）的业务源码与单元测试源码（禁止在 `agy` 内运行全仓测试套件或生产构建打包），且在编译期与派工期双重拦截对 `docs/design/` 冻结基准的越界修改；全仓单测与构建全部下沉至 Stage 4a 0-Agy-Token CLI 门禁。
2. **以 GitHub 为中心的契约式敏捷（Spec-as-Contract）**
   围绕 `聊思路 → 开 Issue → 冻结设计与独立审查 (dplan) → 隔离施工 (dtask) → 真机结合测试与画面确认 (DAccept) → 验收合并清场 (dclose)` 运转。编码前必须先冻结修改边界与独立验收判据（Independent Oracle），杜绝编码 Agent 在仓库里盲目 `grep` 猜需求。
3. **确定性脚手架优先于 AI 盲探（Deterministic Harness First）**
   创建 `git worktree`、安装锁文件依赖、拉起本地前后端/Electron 宿主、采集 CDP 控制台异常与截图，本质都是确定性工程动作，应由 **0 Token 的原生 Rust 逻辑**完成，只把“架构决策、视觉判断、代码生成”留给 AI。
4. **隔离优先与 Fail-Closed 真机门禁（Runtime Parity 反欺骗）**
   一切自动化编码与结合测试均在主工作区同级的独立 `git worktree`（如 `../<repo>-wt-<issue>`）中运行，绝不污染主干工作区。桌面应用（`runtime_kind="tauri"` Tauri 2 回环 QA Driver / `runtime_kind="electron"` Electron + CDP）默认以 `headless=false` 启动真实可见硬件 GPU 桌面窗口并校验原生桥接与反欺骗门禁（禁止用普通浏览器冒充桌面宿主，锁屏态 Fail-Closed 拦截），严格断言 `0 未捕获异常` + `0 console.error` 后才允许合并。
5. **系统级异步监管与进程树熔断（Unix Process-Group Kill-Switch）**
   远程 Streamable HTTP MCP 请求的网关超时通常在数十秒级，而一次完整的本地构建或无头编码往往耗时数分钟。所有长耗时任务采用 **`dispatch`（秒回 `job_id`）+ `poll`（状态轮询）+ `stop`（基于 Unix `pgid` 进程组连根清理子进程树）**，杜绝僵尸端口与失控烧额度。

### 为什么选择 Rust 实现？
- **零环境依赖的 `launchd` 守护体验**：编译为单一原生 `aarch64-apple-darwin` 静态二进制文件，彻底杜绝 Python/Node 升级或虚拟环境损坏导致的后台服务静默崩溃；
- **系统级进程树控制**：依托 `tokio::process` 与 Unix `pgid` 信号管理，精准回收 Electron / Dev Server / CLI 派生的多层子进程树；
- **极低常驻开销**：7×24 小时后台待机内存低于 15MB，不抢占本地 IDE 与编译资源；
- **类型即契约**：通过 `serde` + `schemars` 直接从核心结构体导出 JSON Schema，编译期锁死 Fail-Closed 边界。

---

## 3. 系统架构与工作流切分 (Architecture & Workflow)

### 3.1 拓扑架构图

```mermaid
flowchart TB
    subgraph Cloud["☁️ 云端总控大脑 (Mobile / Web)"]
        MobileApp["手机端 Gemini App\n(挂载 splitflow-orchestrator Skill)"]
        GHMCP["GitHub MCP Server\n(Issue / PR / Diff / Merge)"]
        MobileApp <-->|"云端直连"| GHMCP
    end

    subgraph Ingress["🔒 可选接入层 (Pluggable Ingress & Auth)"]
        Tunnel["HTTPS 反向隧道 / 网关\n(Tailscale Funnel | Cloudflare Tunnel | VPS Relay | Local)"]
        OAuth["OAuth 2.1 单用户白名单守卫\n(GitHub OAuth Allowlist)"]
        Tunnel --> OAuth
    end

    subgraph MacHost["💻 Mac 本机执行平面 (Rust Daemon: splitflowd @ 127.0.0.1)"]
        MCPServer["splitflowd\n(Axum + RMCP Streamable HTTP / Tokio Job Supervisor)"]

        subgraph Ch1["通道一：0-Token 确定性场地管理"]
            Worktree["Git Worktree 隔离器\n依赖安装 & 契约门禁校验"]
        end

        subgraph Ch2["通道二：真机测试与画面确认"]
            CDPProbe["原生 Tauri / CDP 真机探针\n(Tauri Loopback / Electron CDP / Web / CLI)"]
            AgyLiveQA["本机 Antigravity 免改仓真机实测\n(dispatch_agy_qa 只读源码守卫 + PNG 截图)"]
            LocalGemini["Gemini for macOS 桥接器\n(Accessibility / osascript + @Computer use)"]
        end

        subgraph Ch3["通道三：纯粹编码引擎 (受控消耗)"]
            AgyCLI["Antigravity Headless\n(agy -p 严格限定 allowed_paths)"]
        end

        MCPServer --> Ch1
        MCPServer --> Ch2
        MCPServer --> Ch3
    end

    MobileApp <-->|"Streamable HTTP (/mcp)"| Tunnel
    OAuth --> MCPServer
```

### 3.2 五步敏捷开发职责切分表

| 敏捷阶段 | 对应工作流阶段 | ☁️ 手机端 Gemini（云端大脑） | 🧪 本地测试探针 + 本地 Gemini | 🛠️ 本地 Antigravity (`agy -p`) | Agy 额度消耗 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **1. 聊思路 & 开单** | 需求探索 | **100% 主导**：语音沟通想法，调 `GitHub MCP` 查重并创建带明确 AC 与 Scope 的 Issue | 待命（按需只读查看本地未提交草稿） | **休眠** | **0%** |
| **2. 设计与审查** | `dplan` | **主导独立审查**：扮演只读 `design-reviewer`，核准后直接远端提纯文档 PR 并合入主干 | 按需读取本地代码基线、运行本地文档/追踪一致性检查器 | **休眠** | **0%** |
| **3. 开始制造** | `dtask` | **异步派单与同回合监工**：下发冻结后的设计文档路径，同回合循环 `poll_job(wait_seconds=25, tail_lines=10)` 直至终态 | 自动切出隔离 `git worktree`、校验开工门禁，准备干净场地 | **纯粹编译器主力出场**：仅在限定 `allowed_paths` 内编写实现源码与单元测试源码（不跑全仓测试套件或生产打包），写完即提交并推分支 | **100% 花在写代码刀刃上** |
| **4. 0-Agy 两段式验证** | `DAccept` (Stage 4a → 4b) | **多模态视觉与日志裁决**：审阅 Stage 4a 全量测试/构建日志，并通过 `poll_job(job_id, wait_seconds=25, include_screenshots=true)` 直收 Stage 4b 真机内联 `ImageContent` 像素截图与错误栈；若需改代码，提炼成**精确到文件/符号的窄范围热修指令** | **100% 扛下测试与构建重活**：**Stage 4a** 以 `run_integration_probe(runtime_kind="cli")` 0-Agy-Token 跑通全仓单测与构建；**Stage 4b** 启动真实 Tauri 2 (`runtime_kind="tauri"`)/Electron/Web/Backend 宿主（桌面默认 `headless=false` 可见真机窗，支持 `instances=1..=2` 双实例对联）执行交互剧本 `steps`（`wait_for`/`click`/`dblclick`/`hover`/`drag`/`fill`/`press_key`/`assert_text`/`assert_eval`/`switch_window`/`screenshot`）或本机 `Gemini.app` 做真机验证与截图采集 | **休眠**（仅在抓出真实代码缺陷时被点射唤醒做最小热修，不参与全量跑测与排查） | **极低（仅热修）** |
| **5. 合并收尾** | `DAccept` (Step 4) / `dclose` | **单据闭环**：调 `GitHub MCP` 核查行内 Review、Squash Merge PR、回填验收记录并关闭 Issue | 执行确定性清场：强制移除临时 worktree 与分支，主工作区 `git pull --ff-only` | **休眠** | **0%** |

---

## 4. 双轨制本地结合测试设计 (Dual-Track Local Verification)

为了在不消耗 Antigravity 额度的前提下完成本地结合测试（IT）与画面确认，架构提供两条互补的本地验证轨道：

### 轨道 A（默认主干）：原生 Tauri / CDP 真机探针 + 云端 `ImageContent` 多模态验收
- **原理**：结合测试中 90% 的操作（分配空闲端口起后端、拉起真实 `runtime_kind="tauri"` 回环 QA Driver / Electron `--remote-debugging-port` / Web 浏览器、支持 `headless=false` 可见硬件 GPU 桌面窗口与 Runtime Parity 反欺骗门禁、支持 `instances=1..=2` 双隔离对联实例、执行 14 类结构化交互动作序列 `steps`：`navigate` / `wait_for` / `click` / `dblclick` / `hover` / `drag` / `fill` / `press_key` / `assert_visible` / `assert_text` / `assert_eval` / `switch_window` / `sleep_ms` / `screenshot`，监听 `Runtime.exceptionThrown` / `console.error` / 进程 `stdout` 并采集真机 PNG 截图）由 `splitflowd` 内置探针以 **0 Token** 完成，随后由云端在 Stage 4b 终态通过 `poll_job(job_id, wait_seconds=25, include_screenshots=true)` 直接接收沙箱校验后的内联 MCP `ImageContent`（`image/png`）像素截图与异常摘要，在 `dclose` 前完成视觉裁决。
- **优势**：零外部庞大测试运行时依赖、无随机幻觉、无头 Web/CLI 模式不受锁屏限制，可见桌面模式（`headless=false`）在锁屏态快速 Fail-Closed 提示，适合作为每次 PR 合并前的硬性发布门禁。

### 轨道 B（可选扩展，适合探索性 UI 测试）：`Gemini for macOS` 原生 GUI 桥接
- **原理**：针对尚未编写固定探针的新界面交互，由 `splitflowd` 调用 macOS `osascript` / Accessibility 唤醒本机已打开的 `Gemini.app`，注入测试剧本（可联动 `@Computer use` 在独立后台窗口点击本地测试页），并监听共享 worktree 下的结构化报告文件（如 `.splitflow/it-report.json`）异步回收结果。
- **运行前提**：由于 macOS 图形安全机制限制，轨道 B 要求 Mac 处于**已登录且未锁屏**状态（可配合 `caffeinate` 及 HDMI 虚拟欺骗器息屏运行）。

### 轨道 C（免改仓真机探索与缺陷复现）：本机 `Antigravity (agy)` 真机实测 (`dispatch_agy_qa`)
- **原理**：针对尚未接入 `/__splitflow/v1/*` 回环驱动或无需先开编码单/改仓的目标仓库，云端可直接调用 `dispatch_agy_qa(repo, test_playbook, ...)` 将真实应用拉起、可见桌面窗口走查（`CI=false` + macOS 未锁屏预检）、原生 `screencapture` 截图采集与结构化 `qa-report.json` 报告委派给本机 `Antigravity (agy)` 执行。省略 `issue_number` 时自动准备并快进专用隔离只读 QA worktree（槽位 `999999`，分支 `qa/splitflow-live-verify`），退出后由 Post-Run 只读源码守卫强制拦截任何源码篡改与缺失报告（Fail-Closed），终态通过 `poll_job(job_id, include_screenshots=true)` 内联回传 PNG `ImageContent` 截图。

---

## 5. 开放接口契约 (Rust Traits & MCP Tool Contracts)

本项目将**核心协议层（`splitflow-core`）**与**具体适配器/部署实现**彻底解耦：
- Rust 核心 Trait 与 Fail-Closed 契约校验见 [`crates/splitflow-core/src/`](crates/splitflow-core/src/)；
- 暴露给云端大脑的跨语言 MCP 工具 JSON Schema 规范见 [`contracts/mcp-tools.schema.json`](contracts/mcp-tools.schema.json)。

### 5.1 标准三通道 MCP 工具清单

| 所属通道 | 工具名称 | 调用模式 | 核心职责 |
| :--- | :--- | :--- | :--- |
| **通道一：场地与门禁** | `workspace_prepare` | 同步 | 拉取远端分支，创建隔离 `git worktree`，按需受控更新与推送依赖锁文件（`update_lockfile` / `push_lockfile` 显式 opt-in，默认 `false`，强制 4 锁文件白名单与非 `main`/`master` 分支门禁，0 AI Token），按锁文件装依赖并执行前置门禁检查 |
| **通道一：场地与门禁** | `workspace_inspect` | 同步（只读） | 查看本机 worktree 列表、当前 HEAD、`git diff --stat` 或读取指定本地日志文件尾部 |
| **通道一：场地与门禁** | `workspace_cleanup` | 同步 | 验证代码已安全合入远端后，销毁对应临时 worktree 与分支，同步主干 |
| **通道二：测试与构建门禁** | `run_integration_probe` | 异步 (`job_id`) / 可选内联首等 | 0-Agy-Token 两段式验证：Stage 4a CLI 全量单测/构建门禁（`runtime_kind="cli"`，支持 `.splitflow/probe.json` 命名场景与 `package.json` 自动探测）→ Stage 4b 真实应用宿主（`runtime_kind="tauri"` Tauri 2 回环驱动 / Electron CDP / Web / Backend；桌面端默认 `headless=false` 可见硬件 GPU 窗口并强制反欺骗，支持 `instances=1..=2` 双实例对联）支持 14 类多步交互剧本 `steps`（`navigate`/`wait_for`/`click`/`dblclick`/`hover`/`drag`/`fill`/`press_key`/`assert_visible`/`assert_text`/`assert_eval`/`switch_window`/`sleep_ms`/`screenshot`）、冒烟断言、抓截图与全链路日志；支持可选 `wait_seconds`（`0..=180`，服务端按 `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS` 默认 `25s` 安全钳制）与 `tail_lines`（`0..=200`）内联首等并直接返回 `JobSnapshot` |
| **通道二：免改仓真机 QA** | `dispatch_agy_qa` | 异步 (`job_id`) / 可选内联首等 | 免 `dplan`、免改被测仓库直接委派本机 `Antigravity (agy)` 在未锁屏 macOS 桌面（`CI=false`）拉起真机 APP 实测并采集截图与 `qa-report.json`；省略 `issue_number` 时自动准备并快进独立 QA worktree（槽位 `999999`），强制只读源码防篡改守卫，终态经 `poll_job(include_screenshots=true)` 内联回传 PNG `ImageContent` |
| **通道二：测试与画面** | `dispatch_local_gemini_gui` | 异步 (`job_id`) | （可选）通过 GUI 桥接驱动本机 `Gemini for macOS` 执行探索性画面交互测试并回收报告 |
| **通道三：纯粹编码与控制** | `dispatch_coder_job` | 异步 (`job_id`) / 可选内联首等与链路触发 | 在指定隔离 worktree 中唤醒无头编码引擎（默认 `agy -p --dangerously-skip-permissions --disable-slash-commands`，`codex` 默认停用除非设置 `SPLITFLOW_ENABLE_CODEX_ENGINE=true`）仅编写实现与单测源码（禁止全仓测试/打包），强制校验 `CoderTaskSpec::validate_contract()` 与启动前 CLI 可执行/鉴权自检，内置无输出首字节超时看门狗（`SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS`，默认 `60s`）与四分类确定性故障诊断（`auth_expired` / `stdin_or_interactive_blocked` / `network_timeout` / `quota_exhausted`）；支持可选 `model_hint` 单次覆写，默认按 `SPLITFLOW_AGY_MODEL_CHAIN` 结合跨任务持久化 429 冷却账本（`<state_dir>/model_cooldowns.json`，`0o600` 原子写入）与按需 `agy usage --json` 预检执行 `O(1)` 跳过与同 `job_id` 自动降级回退，并受 `SPLITFLOW_CODER_IDLE_TIMEOUT_SECS`（默认 `300s`）滑动空闲看门狗与 `max_runtime` 多层超时保护；支持 `wait_seconds`（服务端默认钳制至 `25s`）与 `auto_run_cli_probe=true` |
| **通道三：编码与控制** | `poll_job` | 同步 / 同回合长轮询（进度心跳） | 查询任意异步任务的运行状态、实时活动遥测（`raw_output_bytes` / `last_activity_at`）、已修改文件清单、截图产物及尾部日志；`wait_seconds` Wire 范围 `0..=180`（服务端按 `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS` 默认 `25s` 钳制以防云端 ~45s 网关断连，内部 100ms 步进、`<200ms` 终态唤醒，每 15s 发送 SSE Keep-Alive 与 MCP `notifications/progress` 进度心跳），推荐同回合调用 `poll_job(wait_seconds=25, tail_lines=10)`，并在 Stage 4b / `dispatch_agy_qa` 终态开启 `include_screenshots=true`（`max_screenshots` 默认 `4`、上限 `10`）内联直传 MCP `ImageContent`（`image/png`）截图 |
| **通道三：编码与控制** | `stop_job` | 同步 | 向指定 `job_id` 的后台进程组发送 `SIGTERM`/`SIGKILL` 熔断中止，并清理残留测试子进程 |

### 5.1.1 可选单 MCP 模式：内置精简 GitHub 控制面（通道零 `gh_*`）

在 `~/.splitflow/.env` 中开启 `SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true`（并确认本机 `gh auth status` 已登录、`SPLITFLOW_ALLOWED_GITHUB_OWNERS` / `SPLITFLOW_ALLOWED_GITHUB_USERS` 已配置白名单）后，`splitflowd` 会在 `tools/list` 中额外暴露 10 个精简 GitHub 工具（总计 19 个工具，完整 Schema 见 [`contracts/mcp-tools.schema.json`](contracts/mcp-tools.schema.json) 的 `optionalGithubTools`），并结合 MCP `InitializeResult.instructions` 自动引导手机端 Gemini 完成端到端闭环，无需再额外挂载独立的 GitHub MCP：

- **Issue 管理**：`gh_issue_list`、`gh_issue_read`、`gh_issue_write`、`gh_issue_comment`
- **仓库与原子推送**：`gh_repo_read`（直接内联解码 UTF-8 文本、列目录，或通过 `paths` 批量一次读取最多 20 个文件并共享 `max_bytes` 累积预算与单文件错误隔离）、`gh_branch_push`（单次调用通过 Git Data API 原子建分支并提交多文件）
- **PR 评审与一步原子收尾**：`gh_pr_create`、`gh_pr_read`（一次聚合元数据 + Review + 截断保护 Diff）、`gh_pr_wait_review`（服务端本地阻塞轮询 PR 新 Review / 行内评论，支持 `reviewer` 过滤（兼容 `[bot]` 后缀）、`since_review_id` / `since_comment_id` / `since_timestamp` 游标与 15s MCP 进度心跳，最长 `wait_seconds=180`）、`gh_pr_merge`（默认 Squash，支持纯标识符一步原子收尾 `gh_pr_merge(repo, pull_number, issue_number, close_issue=true)`：在 `SPLITFLOW_AUTO_CLEANUP_ON_MERGE=true` 下自动清理同仓远端分支、按预捕获 `pr_head_sha` 回收本机已合并 worktree 并快进 `main`、关闭关联 Issue）

### 5.1.2 26 工具显式 `ToolAnnotations` 安全矩阵与只读运维工具

`splitflowd` 在 `tools/list` 中为全部 **26 个 MCP 工具**（9 核心 + 10 GitHub + 4 Railway + 3 LiveKit）显式输出完整 `annotations`（`title`、`readOnlyHint`、`destructiveHint`、`idempotentHint`、`openWorldHint`），消除客户端因缺失布尔提示字段引发的误判弹窗，并拆分独立只读运维工具 `railway_variables_list` 与 `livekit_room_list`：

| 风险分级 | `ToolAnnotations` 标志 | 工具清单 |
| :--- | :--- | :--- |
| **只读查询与长轮询（11 个）** | `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false` | `workspace_inspect`、`poll_job`、`gh_issue_list`、`gh_issue_read`、`gh_repo_read`、`gh_pr_read`、`gh_pr_wait_review`、`railway_status`、`railway_variables_list`、`livekit_project_list`、`livekit_room_list` |
| **闭域可逆研发流程（12 个）** | `readOnlyHint: false`, `destructiveHint: false`, `openWorldHint: false` | `workspace_prepare`、`workspace_cleanup`、`run_integration_probe`、`dispatch_agy_qa`、`dispatch_local_gemini_gui`、`dispatch_coder_job`、`stop_job`、`gh_issue_write`、`gh_issue_comment`、`gh_branch_push`、`gh_pr_create`、`gh_pr_merge` |
| **生产 / 破坏性运维（3 个）** | `readOnlyHint: false`, `destructiveHint: true`（仅 `railway_deploy` 标 `openWorldHint: true`） | `railway_deploy`、`railway_variables`、`livekit_room` |

### 5.2 核心可插拔 Rust Traits (`splitflow-core::traits`)

1. **`AuthGuardAdapter`（鉴权守卫层）**：对接远程 AI 客户端（如 Gemini Custom Apps）所需的 OAuth 2.1 授权码流与 RFC 9728 元数据，支持基于 GitHub OAuth 的单用户 `ALLOWED_GITHUB_USERS` 白名单。
2. **`WorkspaceManagerAdapter`（场地隔离层）**：封装同级 `git worktree` 创建、状态巡检与合并后安全清理。
3. **`LocalVerifierAdapter`（零编码额度验证层）**：统一抽象轨道 A（CDP/进程真机探针）与轨道 B（`Gemini for macOS` GUI 剧本执行）。
4. **`CoderEngineAdapter`（无头编码引擎层）**：默认面向 `Antigravity (agy -p --output-format stream-json)` 设计，实现同一 Trait 即可无缝切换为 `Claude Code`、`Codex CLI` 或自定义 Runner。
5. **`JobSupervisor` & `NotificationHookAdapter`（进程组监管与推送钩子）**：统一管理后台任务生命周期，支持在长任务结束时推送至 Webhook、LINE Messaging API 或 Telegram。

---

## 6. 可选部署方案 (Optional Deployment Topologies)

**SplitFlow 不强制绑定任何云厂商，也无需购买云端 VPS。** 使用者可根据自身网络与域名条件任选其一搭建（配置项模板见 [`.env.example`](.env.example)）：

| 部署方案 | 是否需要自有域名 | 是否需要 VPS | 适用人群与特点 |
| :--- | :---: | :---: | :--- |
| **方案 A：Tailscale Funnel**（个人首选） | 否 | 否 | **0 成本、5 分钟跑通**。自动分配永久固定的 `https://<machine>.<tailnet>.ts.net` 公网域名与受信任 TLS 证书，重启不变，一次绑定永久可用。 |
| **方案 B：Cloudflare Named Tunnel** | 是 | 否 | **低延迟、高防护**。适合已有托管在 Cloudflare 域名的开发者，通过 `cloudflared` 守护进程直连本机 `127.0.0.1:8765`，自带边缘 WAF 与访问限流。 |
| **方案 C：自建 VPS + FRP / WireGuard** | 可选（或固定 IP 证书） | 是 | **离线队列扩展**。仅适合手里已有闲置 VPS，或希望在 Mac 关机休眠期间也能先在云端暂存派单队列的进阶场景。 |
| **方案 D：纯本机回环 (`127.0.0.1`)** | 否 | 否 | **纯桌面双开联调**。不暴露任何公网入口，仅供 Mac 本机客户端在本地直接联动调试。 |

### 本机安全与保活铁律
- **编译期/启动期强制回环校验**：`splitflowd` 启动时默认强制校验绑定地址必须为 `is_loopback()`（`127.0.0.1` 或 `::1`），若配置为 `0.0.0.0` 将直接拒绝启动（Fail-Closed），杜绝局域网横向扫描风险；
- **非交互权限范围收敛**：无头 CLI 在后台运行无法弹窗确认权限，必须配合**独立 `git worktree` 目录锁死 `cwd`** + `CoderTaskSpec::validate_contract()` 路径校验；
- **原生单二进制守护自启**：直接将 `cargo build --release` 产出的 `splitflowd` 二进制注册到 `~/Library/LaunchAgents/com.splitflow.daemon.plist`（开启 `KeepAlive`），并在插电待机场景配合 `caffeinate -s` 保持隧道常驻在线。

---

## 7. Cargo Workspace 目录结构与快速验证

```text
SplitFlow/
├── Cargo.toml                           # Rust Cargo Workspace 根配置
├── README.md                            # 架构设计、工程思想、工作流切分与可选部署指南
├── .env.example                         # 可选部署模式、OAuth 白名单与本地引擎配置模板
├── LICENSE                              # MIT 开源协议
├── crates/
│   ├── splitflow-core/                  # 核心领域模型、Fail-Closed 契约校验器与六大可插拔 Traits
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── error.rs                 # 统一错误分类体系
│   │       ├── models.rs                # 带 JsonSchema 派生的任务规格与路径越界拦截器
│   │       └── traits.rs                # Auth / Workspace / Verifier / Coder / Supervisor 抽象协议
│   ├── splitflow-tauri-qa/              # 可复用 Tauri 2 通用 Loopback QA 插件 crate（免录屏权限 WKWebView 截屏与回环协议）
│   └── splitflowd/                      # macOS 本地常驻守护进程入口（强制 Loopback 绑定守卫）
│       ├── Cargo.toml
│       └── src/
│           └── main.rs
├── contracts/
│   └── mcp-tools.schema.json            # 暴露给云端大脑的三通道 9 个核心 MCP 工具标准 JSON Schema
└── skills/
    ├── README.md                        # 手机端 Gemini App 绑定双端 MCP 与启用指南
    └── splitflow-orchestrator/
        └── SKILL.md                     # 挂载于手机端/网页端 Gemini 的云端总控调度 Skill
```

### 本地编译与契约单测验证

```bash
git clone https://github.com/lzh840723/SplitFlow.git
cd SplitFlow

# 检查全部 Workspace Crates 类型契约并运行 Fail-Closed 单元测试
cargo test --workspace
```

---

## 8. 演进路线图 (Roadmap)

- [x] **Phase 0 — 架构冻结与 Rust Workspace 契约底座**：确立“一脑双工”职责边界、Rust `splitflow-core` 六大可插拔 Traits、Fail-Closed 路径/回环校验单测与手机端总控 Skill 模板
- [ ] **Phase 1 — Streamable HTTP 网关与场地通道 (`splitflowd`)**：基于 `axum` + `rmcp` 实现 `/mcp` 端点、GitHub OAuth 2.1 单用户白名单守卫与 `git worktree` 确定性管理适配器
- [ ] **Phase 2 — Unix 进程组监管器与 Agy 编码适配器**：基于 `tokio::process` 与 `pgid` 实现非阻塞 `job_id` 队列、JSON 事件流落盘、`stop_job` 进程树熔断与 `agy -p` 适配器
- [ ] **Phase 3 — 原生 CDP 真机探针与本地 Gemini 桥接**：基于 `chromiumoxide` / CDP WebSocket 落地 Electron & Web 零编码额度冒烟探针，以及可选的 `Gemini for macOS` `osascript` 桥接器
- [ ] **Phase 4 — 一键安装与 `launchd` 守护套件**：提供 `launchd` plist 生成命令、Homebrew 分发配置与端到端联调自检命令（`splitflowd doctor`）

---

## License

Released under the [MIT License](LICENSE).
