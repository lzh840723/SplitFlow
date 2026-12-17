# Issue #51 独立设计审查记录（`dflow` / `dplan`）

- **Repository / Issue**：`lzh840723/SplitFlow#51`
- **基线提交**：`46198c46cdf8a9e2922f0538803fd4c21c9377ff`（`main`）
- **独立审查角色**：`design-reviewer`（只读 `research` 子代理 `9de30f69-6ec3-49b6-b052-a4e24e0e8d0b`，完整指令适配 `d-design-reviewer`，`allowed_paths: []`）
- **Authorized Scope SHA-256 (`scope.md`)**：`91b8b5166878c623236d35e3747fab409dd1ab4b6c008bc992285b9631eeee50`
- **Approved Design Bundle Digest (`v3`)**：`41b927efcb4f845e5244af73ff8e6045ecb3efb7eec57cb82f696b65e5460790`
  - `docs/design/issue-51/design.md`: `a5f0e35d2377f860692038efa9b44b620a7d0d32e7ece30d30ffefe6c4a4bc99`
  - `docs/design/issue-51/test-design.md`: `30b1596b3fe1d19f12a1eb64947eb5601069f399a04d28440626c7dd605bcfa8`
  - `docs/design/issue-51/traceability.json`: `72a1a01d04f61aefbc86680d468debe215a68a8750a775de7ed32eaa89bd7641`
- **Engineering Execution Plan SHA-256 (`execution-plan.json`)**：`5d0b992ff7ac2af2eace260b1b7a18251b43e70e886778957d359555ae6a5f8e`

## 审查轮次汇总

| 轮次 | Design Bundle (`v3`) | Role Bundle SHA-256 | 结论 | 发现项 | `design_conformance` |
|---|---|---|---|---|---|
| Round 1 | `dd5d8cfdf60d3ea6cdada963d5010f467e37aa8982f6cce9a9bc23f3bbee3f98` | `04da2d3d18ab55ba9364cd1c71d3144943704e20cd0143e74f57d2b3c92c3679` | `CHANGES_REQUESTED` | 0 `blocking`, 3 `major` (`DR1-51-01`..`03`), 2 `minor` (`DR1-51-04`..`05`) | `within_scope: true` |
| Round 2 | `41b927efcb4f845e5244af73ff8e6045ecb3efb7eec57cb82f696b65e5460790` | `c323a2b0678ccf3bfca1df70291ec844a2052e23d894bea0ecf9aa1c282f440c` | **`APPROVED`** | **5/5 CLOSED，0 未决项** | `within_scope: true` |

## 逐项收敛矩阵（Round 1 → Round 2）

- **`DR1-51-01` (`major`) — CLOSED**：解决 `url::Url` 对 `ws://127.0.0.1:80/...` 剥离默认端口 `:80` 后与 `CdpSession::connect`（`expected_port = None`）重校验冲突。新增 `CdpSession::connect_with_expected_port(ws_url, expected_port, timeout)`，保持 `CdpSession::connect` 传入 `None` 纵深拒绝无显式端口 URL，并在已完成原始字符串端口校验的内部调用链（`launcher.rs`、`switch_window_session`、`send_browser_close_to_endpoint`）统一传入 `Some(cdp_port)`；`TC-51-01` 同步补齐 `("ws://127.0.0.1/devtools/page/1", Some(80))` 拒绝断言。
- **`DR1-51-02` (`major`) — CLOSED**：消除页面 WebSocket 提前断开或假死时 `CdpSession.pending` 满额挂起 `400ms` 饿死 `browser_ws_url` 回退的缺陷。将 `pending` 升级为 `PendingRpcMap { closed, callers }`，在 `reader_handle` 退出与 `writer_handle` 发送失败时原子置 `closed = true`（发送前已断连 `0ms` 立即返回 `Err`）；引入 `BrowserCloseOutcome::{Acknowledged, SocketClosedAfterSend}`；当存在 `browser_ws_url` 时将步骤 A 子预算上限限制为 `min(browser_close_timeout * 3 / 8)`（`150ms`），并在步骤 A 报错或 `SocketClosedAfterSend` 后 `50ms` 宿主仍存活时自动触发步骤 B 浏览器级端点回退；`TC-51-04` 子场景 B 扩展 B1/B2 双路径覆盖。
- **`DR1-51-03` (`major`) — CLOSED**：强化 `TC-51-02` 子场景 A 与变异点 `M-51-03` 的必杀能力。通过 `create_job_layout` 预置指向**存活非 Electron 诱饵服务**（`decoy_srv`，原子计数 `decoy_hits`）的陈旧 `DevToolsActivePort`，并令 `mock_atomic_cdp_host.py` 启动后先延迟 `80ms` 再写文件，确保一旦漏调启动前清理立即在 `80ms` 窗口内命中诱饵并触发反欺骗失败。
- **`DR1-51-04` (`minor`) — CLOSED**：在 `DD-51-01.4` 与 `DD-51-02.4` 明确不可重试结构违规（符号链接、非普通文件、`> 4096` 字节）统一返回 `SplitFlowError::ProcessSupervision` 立即中止，瞬态半写/格式错误返回 `Verifier` / `ContractViolation` 按 `50ms` 重试；并在 Unix 下采用 `O_NOFOLLOW | O_NONBLOCK` 打开后二次校验 fd `file.metadata()` 阻断符号链接/FIFO TOCTOU。
- **`DR1-51-05` (`minor`) — CLOSED**：在 `DD-51-02.3`（E-5）与 `TC-51-03` 子场景 B 明确拦截尾随缺值及空 `=` 的 `--remote-debugging-{port,address}` / `--user-data-dir` 参数（返回 `ContractViolation`）；在 `DD-51-04.2` 明确 `wait_graceful_exit` 每轮优先 `leader_rx.try_recv()` 非阻塞探测并对非零睡眠步长采用 `tokio::select! { biased; ... }`。
