# Issue #44 测试设计说明书（`test-design.md`）

- **Repository / Issue**: `lzh840723/SplitFlow#44`
- **基线提交**: `46198c46cdf8a9e2922f0538803fd4c21c9377ff`
- **独立判据原则（Independent Oracle）**:
  - Git 工作区、提交树与远端推送结果一律使用**外部独立 `git` CLI 进程读取裸远端仓库（`origin_bare`）与工作树原始对象库**（`git rev-parse`、`git diff-tree`、`git show`、`git status --porcelain=v1 -z -uall`）校验，禁止仅凭被测函数返回值宣称提交或推送成功。
  - 进程组终止使用**独立 OS 内核进程探针**（`libc::kill(pid, 0) == ESRCH` / macOS `sysctl` `SZOMB` + FIFO 句柄 EOF）验证孙进程真实退出。
  - MCP Wire 协议通过**真实 Loopback HTTP Streamable MCP 请求**与磁盘上的 `contracts/mcp-tools.schema.json` 原始 JSON 逐字段比对。

---

## 1. 测试用例矩阵（`TC-44-01` .. `TC-44-08`）

### `TC-44-01`：0-Token 锁文件受控更新、提交、远端推送与幂等重入（端到端正例）
- **覆盖条款**: `REQ-44-01`, `REQ-44-02` → `DD-44-01`, `DD-44-02`
- **风险**: 锁文件更新后未在特性分支正确生成单文件 commit、未推送到远端裸仓、未衔接 `install_deps` 冻结安装或重复调用产生空提交。
- **测试层级**: 集成测试（`crates/splitflow-workspace` 真实本地裸远端 `DemoRepo.git` + 受控假包管理器 runner）
- **前置状态**:
  - `origin/main` 含 `package.json`、`pnpm-lock.yaml`（`lockfileVersion: '9.0'\n`）与 `Cargo.lock`（`# v1\n`）。
  - 远端特性分支 `origin/feat/44-livekit` 模拟云端 `gh_branch_push` 新增了 `package.json` 依赖但未改锁文件。
  - 受控 `CommandRunner` 在收到 `pnpm install --no-frozen-lockfile --ignore-scripts` 时向 `pnpm-lock.yaml` 写入确定性新内容 `lockfileVersion: '9.0'\npackages:\n  livekit-client@2.9.1: {}\n`，在收到 `cargo generate-lockfile` 时保持 `Cargo.lock` 不变（测试混合仓仅实际变更锁文件入库）。
- **操作顺序**:
  1. 调用 `prepare_with_lockfile_sync("DemoRepo", 44, "feat/44-livekit", true, true, true)`。
  2. 再次以完全相同参数重入调用 `prepare_with_lockfile_sync("DemoRepo", 44, "feat/44-livekit", true, true, true)`。
- **精确预期与独立 Oracle**:
  - 第一次调用：
    - 包管理器调用序列精确包含 `("cargo", ["generate-lockfile"])` → `("pnpm", ["install", "--no-frozen-lockfile", "--ignore-scripts"])` → 提交/推送后 → `("cargo", ["fetch", "--locked"])` → `("pnpm", ["install", "--frozen-lockfile"])`。
    - 返回 `outcome.updated_lockfiles == vec!["pnpm-lock.yaml"]`、`outcome.lockfile_pushed == true`、`outcome.lockfile_commit == Some(outcome.worktree.head_commit)`。
    - **独立 Git Oracle**：对裸仓 `origin_bare` 执行 `git rev-parse refs/heads/feat/44-livekit` 精确等于 `outcome.worktree.head_commit`（且不等于初始 `C_pkg`）；`git diff-tree --no-commit-id --name-only -r <head>` 精确只含 `"pnpm-lock.yaml"`；提交消息含 `"chore(deps): sync lockfile (pnpm-lock.yaml) [Refs #44]"` 且不含 `"Closes"`。
    - 测试当 worktree 的本地 `user.name`/`user.email` 被取消配置且受控 `CommandRunner` 为 `git` 注入 `GIT_CONFIG_GLOBAL=/dev/null` 与 `GIT_CONFIG_NOSYSTEM=1`（隔离宿主机 `~/.gitconfig`）时，提交仍通过 `splitflowd` fallback 身份（`splitflowd <splitflowd@localhost>`）成功落盘。
  - 第二次调用（幂等重入）：
    - `outcome2.worktree.head_commit == outcome.worktree.head_commit`，`outcome2.updated_lockfiles.is_empty()`，`outcome2.lockfile_commit == None`，`outcome2.lockfile_pushed == false`，裸仓 commit 数不增加。
- **执行方式与通过标准**: `cargo test -p splitflow-workspace tc44_01` 退出码 `0`。

### `TC-44-02`：多包管理器（`npm` / `yarn` / `Cargo` / 无锁文件引导）自动识别与前导空格 Porcelain 解析
- **覆盖条款**: `REQ-44-02` → `DD-44-02`
- **风险**: `npm` / `yarn` 参数错误、`git status --porcelain=v1 -z -uall` 首条记录前导空格 `" M package-lock.json\0"` 被 `.trim()` 截断导致误判、或无已知清单时未 fail-closed。
- **测试层级**: 单元 + 集成测试（`crates/splitflow-workspace`）
- **前置状态与操作顺序**:
  1. 仅含 `package-lock.json` 的仓库执行 `update_lockfile=true, push_lockfile=false, install_deps=true`（runner 修改已跟踪的 `package-lock.json` 产生首条 `" M package-lock.json\0"`）。
  2. 仅含 `yarn.lock` 的仓库执行 `update_lockfile=true, push_lockfile=false, install_deps=true`（runner 修改 `yarn.lock`）。
  3. 无任何锁文件但含 `package.json` 的新仓库执行 Tier-2 引导生成 `package-lock.json`。
  4. 无任何锁文件也无 `Cargo.toml`/`package.json`/`pnpm-workspace.yaml` 的空仓库执行 `update_lockfile=true`。
- **精确预期与独立 Oracle**:
  - (1) 精确调用 `npm install --package-lock-only --ignore-scripts` 与后续 `npm ci`，正确识别 `" M package-lock.json\0"` 并生成仅含 `package-lock.json` 的本地提交（远端 `origin` 未推进，证伪未授权推送）。
  - (2) 精确调用 `yarn install --ignore-scripts` 与后续 `yarn install --frozen-lockfile`，生成仅含 `yarn.lock` 的本地提交。
  - (3) Tier-2 生成 `package-lock.json`（状态 `"?? package-lock.json\0"`）并成功纳入白名单提交。
  - (4) 空仓库无支持锁文件/清单时返回 `Err(SplitFlowError::Worktree(_))`。
- **执行方式与通过标准**: `cargo test -p splitflow-workspace tc44_02` 退出码 `0`。

### `TC-44-03`：锁文件安全门禁反例矩阵（非白名单文件、子目录伪造、符号链接替换、删除/重命名、保护分支与非法参数组合）
- **覆盖条款**: `REQ-44-01`, `REQ-44-02` → `DD-44-01`, `DD-44-02`
- **风险**: 恶意脚本或异常命令改动源码/配置/子目录文件被一并自动提交推送，或向 `main`/`master`/远端默认分支提交推送。
- **测试层级**: 安全边界与故障注入测试（`crates/splitflow-workspace`）
- **前置状态与操作顺序**:
  1. `push_lockfile=true, update_lockfile=false` 参数组合调用。
  2. 目标分支分别为 `"main"`、`"master"`、以及当主工作区临时切换到 `"develop"` 时的远端默认分支 `"main"`（及远端 `origin/HEAD -> origin/trunk` 时的 `"trunk"`）。
  3. 注入包管理器副作用：(a) 同时修改 `pnpm-lock.yaml` 与跟踪源码 `README.md`；(b) 生成未跟踪文件 `src/evil.rs` 或子目录内未跟踪文件 `nested_dir/backdoor.txt`（检验 `-uall` 展开目录能力）；(c) 生成子目录同名文件 `apps/web/pnpm-lock.yaml`；(d) 删除 `pnpm-lock.yaml`；(e) 将 `pnpm-lock.yaml` 替换为指向**仓外**机密文件的 symlink，**以及**在 Tier-2 或根目录下创建指向 **worktree 内部常规文件**的未跟踪/替换 symlink（如 `package-lock.json -> package.json`，porcelain 状态为 `?? package-lock.json\0`）；(f) 对纯函数 `audit_lockfile_only_porcelain_z` 输入含 `R  pnpm-lock.yaml\0old.txt\0` 的双字段重命名记录。
- **精确预期与独立 Oracle**:
  - (1) 与 (2) 全部返回 `Err(SplitFlowError::ContractViolation(_))`，零包管理器进程启动。
  - (3a)–(3f) 全部返回 `Err(SplitFlowError::ContractViolation(_))`；**独立 Git Oracle** 验证 worktree 的 `HEAD` 仍精确等于原基线 SHA、`git diff --cached --name-only` 为空（零暂存）、裸仓 `origin_bare` 分支引用未变、且现场污染文件未被静默 `git reset`/`clean` 销毁。
- **执行方式与通过标准**: `cargo test -p splitflow-workspace tc44_03` 退出码 `0`。

### `TC-44-04`：无输出首字节超时看门狗（0 字节熔断 vs 首字节到达后解除看门狗 + 进程组连根回收）
- **覆盖条款**: `REQ-44-03` → `DD-44-04`
- **风险**: 子进程卡死在 `0` 字节时白等整段 `max_runtime`，或子进程已输出首字节（含无换行字节块或被 `line_transform` 过滤掉的 JSON 心跳）却被首字节看门狗误杀，或超时后残留孙进程。
- **测试层级**: 监管器集成测试（`crates/splitflow-supervisor`）
- **前置状态与操作顺序**:
  1. 派发 `max_runtime = 10s`、`first_byte_timeout = Some(150ms)` 的静默挂死脚本（派生持 FIFO 写端的后台 `sleep 60` 孙进程，主进程 `sleep 60` 且不向 `stdout`/`stderr` 输出任何字节）。
  2. 派发 `max_runtime = 5s`、`first_byte_timeout = Some(150ms)` 的正常启动脚本：启动后 `20ms` 输出一行被 `line_transform` 返回 `None` 丢弃的 JSON 事件 `{"type":"system"}`，随后静默工作 `350ms`（超过 `150ms` 首字节窗口 2 倍以上），最后输出 `done` 并以 `exit 0` 结束。
- **精确预期与独立 Oracle**:
  - (1) 任务在 `< 1.5s` 内（远小于 `10s` `max_runtime`）进入 `JobStatus::TimedOut`；`snapshot.metadata["timeout_reason"] == "first_byte_timeout"`、`snapshot.metadata["raw_output_bytes"] == 0`；独立 OS 进程探针与 FIFO EOF 证明后台孙进程已被连根终止。
  - (2) 首字节到达后看门狗立即解除，任务不被误杀，最终 `JobStatus::Succeeded`（`exit_code == Some(0)`），`snapshot.metadata["raw_output_bytes"].as_u64().unwrap() > 0`，且不含 `"timeout_reason"`。
- **执行方式与通过标准**: `cargo test -p splitflow-supervisor tc_44_04` 退出码 `0`。

### `TC-44-05`：无头编码 CLI 启动前自检（缺失/不可执行二进制秒拒 & `agy usage --json` 鉴权失效秒拒 vs 普通失败 Fail-Open）
- **覆盖条款**: `REQ-44-03`, `REQ-44-04` → `DD-44-03`, `DD-44-05`
- **风险**: CLI 路径不存在、无执行权限或 `agy` 登录态过期时仍创建异步任务浪费轮询回合；或 `agy usage` 普通非零退出误阻断正常编码。
- **测试层级**: 单元 + 适配器集成测试（`crates/splitflow-coder`）
- **前置状态与操作顺序**:
  1. 配置不存在的 `agy_bin`（`/nonexistent/agy`）与存在但 `0o644` 不可执行的脚本路径调用 `dispatch_coding`。
  2. 配置 `agy_usage_preflight = true` 的假 `agy`：当 `$1 = "usage"` 时向 `stderr` 输出 `"Error: Not logged in. Please run 'agy login' (HTTP 401 Unauthorized)"` 并 `exit 1`，调用 `dispatch_coding`。
  3. 配置 `agy_usage_preflight = true` 的假 `agy`：当 `$1 = "usage"` 时输出 `"unknown subcommand usage"` 并 `exit 1`（非鉴权错误），主调用写允许路径文件并 `exit 0`。
- **精确预期与独立 Oracle**:
  - (1) 两次调用均同步返回 `Err(SplitFlowError::ProcessSupervision(msg))`，其中 `msg` 含 `"[diag:cli_unavailable]"`，零后台任务入队。
  - (2) 同步返回 `Err(SplitFlowError::ProcessSupervision(msg))`，`msg` 含 `"[diag:auth_expired]"`，主编码分支未被执行（witness 文件不存在）。
  - (3) 预检 fail-open 放行，编码任务正常执行并达到 `JobStatus::Succeeded`。
- **执行方式与通过标准**: `cargo test -p splitflow-coder tc44_05` 退出码 `0`。

### `TC-44-06`：无头编码运行期挂死与失败四分类诊断精确区分（含 JSON 业务内容防误报）
- **覆盖条款**: `REQ-44-03`, `REQ-44-04` → `DD-44-04`, `DD-44-05`
- **风险**: 云端无法区分 CLI 鉴权失效、stdin/交互阻塞、网络超时与配额耗尽，或助手输出的业务代码字符串（如测试代码中的 `"HTTP 401"`）触发假阳性诊断。
- **测试层级**: 单元 + 适配器集成测试（`crates/splitflow-coder`）
- **前置状态与操作顺序**:
  1. **场景 A（0 字节首字节挂死）**：假 `claude` CLI `sleep 30` 无任何输出，`first_byte_timeout = Some(120ms)`，`max_runtime_seconds = 10`。
  2. **场景 B（CLI 鉴权失效退出，含多字段 JSON `code: 401` + `"Unauthorized"`）**：假 `codex` CLI 输出 `{"type":"error","error":{"code":401,"message":"Unauthorized"}}`（检验多字段换行拼接 `"401\nunauthorized"` 组合匹配）及 `{"type":"error","error":{"code":401,"message":"Authentication expired, please sign in"}}` 并 `exit 1`。
  3. **场景 C（stdin / TTY 交互阻塞报错）**：假 `agy` CLI 向 `stderr` 输出 `"Error: stdin is not a TTY (ENOTTY): interactive permission prompt blocked"` 并 `exit 1`。
  4. **场景 D（网络超时，含多字段 JSON `status: 504`）**：假 `agy` CLI 输出 `{"type":"error","message":"upstream request failed: ETIMEDOUT / connection timed out"}`（及单测验证 `{"type":"error","status":504,"message":"upstream failed"}`）并 `exit 1`；另测已输出首字节后超过 `max_runtime` 超时。
  5. **场景 E（防误报反例）**：假 `agy` CLI 输出 `{"type":"assistant","message":{"content":[{"type":"text","text":"Fixing HTTP 401 Unauthorized and ETIMEDOUT handling"}]}}` + `{"type":"tool_result","is_error":true,"content":"cargo test failed: assertion failed on 401"}` 并因普通编译错误 `exit 1`。
  6. **场景 F（全部候选模型耗尽配额失败退出 → `quota_exhausted`）**：配置 2 模型链的假 `agy` CLI 对两次尝试均输出 `{"type":"error","error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You have exhausted your capacity"}}` 并 `exit 1`。
- **精确预期与独立 Oracle**:
  - 场景 A：`status == JobStatus::TimedOut`，`metadata["timeout_reason"] == "first_byte_timeout"`，`metadata["coder_diagnostic"]["category"] == "stdin_or_interactive_blocked"`，`metadata["coder_diagnostic"]["remediation"]` 含 `update_lockfile=true`，`log_tail` 末行含 `[splitflow:diagnostic] stdin_or_interactive_blocked:`。
  - 场景 B：两种 `401` 事件均满足 `status == JobStatus::Failed`，`metadata["coder_diagnostic"]["category"] == "auth_expired"`，`log_tail` 含 `[splitflow:diagnostic] auth_expired:`。
  - 场景 C：`status == JobStatus::Failed`，`metadata["coder_diagnostic"]["category"] == "stdin_or_interactive_blocked"`。
  - 场景 D：全部网络超时用例均命中 `metadata["coder_diagnostic"]["category"] == "network_timeout"`。
  - 场景 E：`status == JobStatus::Failed`，`!metadata.contains_key("coder_diagnostic")`（普通代码/单测失败绝不误报为 CLI 鉴权或网络故障！）。
  - 场景 F：`status == JobStatus::Failed`，`metadata["coder_diagnostic"]["category"] == "quota_exhausted"`，`log_tail` 末行含 `[splitflow:diagnostic] quota_exhausted:`。
- **执行方式与通过标准**: `cargo test -p splitflow-coder tc44_06` 退出码 `0`。

### `TC-44-07`：`splitflowd` MCP 网关契约 1:1 对齐、参数校验与缓存 `head_commit` 联动集成测试
- **覆盖条款**: `REQ-44-01`, `REQ-44-03`, `REQ-44-04` → `DD-44-01`, `DD-44-04`, `DD-44-05`
- **风险**: `tools.rs` 与 `contracts/mcp-tools.schema.json` 字段漂移、`push_lockfile=true, update_lockfile=false` 未返回 `-32602`、或 `GatewayState` 缓存未更新为锁文件新 commit SHA。
- **测试层级**: 网关 HTTP MCP 端到端契约与装配测试（`crates/splitflowd/tests/gateway_contract.rs` 及 `crates/splitflowd/src/{config.rs,assembly.rs}` 内联测试，不修改 `cli_and_assembly.rs`）
- **前置状态与操作顺序**:
  1. 运行 `tc_06_tools_list_matches_frozen_contract_schema_1_to_1` 核验 `workspace_prepare` Schema 属性集合与默认值。
  2. 通过真实 `/mcp` JSON-RPC 调用 `workspace_prepare`：
     - (a) 省略 `update_lockfile` / `push_lockfile` → 默认均为 `false`，返回 JSON 仅含原 6 个 `WorktreeContext` 字段；
     - (b) 传 `push_lockfile: true, update_lockfile: false` → 返回 JSON-RPC error `code == -32602`；
     - (c) 传 `update_lockfile: true, push_lockfile: true` → 适配器收到 `(true, true)` 并返回更新后的 `head_commit` + `updated_lockfiles` + `lockfile_commit` + `lockfile_pushed: true`，紧接着调用 `run_integration_probe` 核实收到的 `IntegrationProbeSpec.worktree.head_commit` 已更新为 `lockfile_commit`。
  3. 核验 `DaemonConfig::from_lookup` 解析 `SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS`（默认 `60`、`"0"` 禁用、`"-1"` / `"99999"` 拒绝）并装配至生产 `UnixProcessSupervisor` 首字节超时链路。
- **精确预期与独立 Oracle**: 全部 HTTP 状态码、JSON-RPC 错误码 `-32602`、Schema 属性集与下游 `IntegrationProbeSpec` 快照精确匹配。
- **执行方式与通过标准**: `cargo test -p splitflowd` 退出码 `0`。

### `TC-44-08`：全仓回归与针对性变异验证（Targeted Mutation Check）
- **覆盖条款**: `REQ-44-01`..`REQ-44-04` → `DD-44-01`..`DD-44-05`
- **风险**: 新增扩展破坏既有 8 个 crate 的单测/契约测试，或白名单安全门禁存在逻辑弱断言（存活变异）。
- **测试层级**: 全仓回归 + 核心安全决策针对性逻辑/变异核验
- **操作与预期**:
  1. 执行 `cargo test --workspace`：全仓所有 crate 单元测试与集成测试 100% 通过（0 failed, 0 ignored critical）。
  2. 核心安全谓词独立边界覆盖核验（等价变异杀灭检查，通过单元参数化表驱动直接验证，不在提交历史中残留污染）：
     - 白名单集合多加/少判路径（如 `"package.json"`、`"sub/Cargo.lock"`）必被 `TC-44-03` 捕获；
     - `porcelain -z` 前导空格保留（`" M Cargo.lock\0"` vs `"D  Cargo.lock\0"` vs `"T  Cargo.lock\0"` vs `"R  Cargo.lock\0a\0"`）每一种状态位翻转必被 `TC-44-02` / `TC-44-03` 捕获；
     - 保护分支集合（`"main"`, `"master"`, `default_branch`, `primary_branch`）每一分支必被 `TC-44-03` 捕获；
     - `first_byte_timeout` 的 `raw_output_bytes == 0` vs `> 0` 边界必被 `TC-44-04` 捕获。
- **执行方式与通过标准**: `cargo test --workspace` 退出码 `0`。

---

## 2. 测试分层、环境与不适用项说明

- **环境与确定性约束**: 全部测试均在离线本地临时目录（`tempfile::TempDir` + 本地 `git init --bare` + 受控进程/假 CLI 脚本 + `127.0.0.1:0` 随机回环端口）执行，零公网访问、零真实 `agy`/`pnpm` 注册表网络依赖、零随机不稳定等待。
- **不适用项说明**:
  - 金融交易精度/账本对账/跨语言 Java-Python decimal 边界：本项目为纯 Rust 本机开发调度守护进程，不涉及资金或交易参数，不适用。
  - GUI 像素截图实测：本 Issue 仅涉及通道一（Git/包管理器 CLI）与通道三（无头 CLI 进程监管）及 JSON-RPC 契约，不涉及 Tauri/Electron GUI 渲染变更。
