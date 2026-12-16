# Issue #59 Independent Design Review (`review.md`)

- **Reviewer Role**: `design-reviewer` (Read-Only Contract, Security & Protocol Audit)
- **Reviewed Package**: `docs/design/issue-59/{design.md, test-design.md, traceability.json}`
- **Verdict**: **APPROVED (Frozen for `dtask`)**

## 1. Contract & Gemini Custom MCP Compatibility Audit

1. **Flat JSON Schema Preservation**: `ProbeActionStep` remains a flat JSON object (no `oneOf`/`anyOf`/`allOf`), adding optional scalar fields `dx`, `dy`, `steps_count`, `duration_ms`, and `instance`. `DblClick` carries explicit `#[serde(rename = "dblclick")]` so Rust serde and `contracts/mcp-tools.schema.json` match 1:1.
2. **100% Backward Compatibility**: `headless` and `instances` on `run_integration_probe` are optional (`None` preserves headless default on `web`/`cli`/`backend_service` and single-instance `step-XX.png` screenshot filenames), ensuring all existing tests (`tc01..06`, `tc38_01..06`, `tc39_01..07`, `gateway_contract`) remain valid.
3. **Instruction Byte-Budget Compliance**: `SPLITFLOW_MCP_INSTRUCTIONS` remains strictly `<= 1,200` UTF-8 bytes while preserving every existing contract token verified by `tc_34_01`, `tc_38_05`, and `tc_39_06`.

## 2. Security, Containment & Anti-Spoofing Audit

1. **Anti-Fallback / Anti-Spoofing Gate (`DD-59-1`)**: `AppRuntimeKind::Tauri` rejects plain browser binaries upfront and verifies `/__splitflow/v1/health` reports `runtime == "tauri"` with active native bridge metadata, preventing `vite preview` web fallbacks from ever passing as desktop native verification.
2. **Loopback Token & Origin Containment**: Managed Tauri driver spawns bind strictly to `127.0.0.1:<ephemeral_port>` with a per-instance random `x-splitflow-token`, and post-step origin containment rejects any external `http(s)://` navigation escape while permitting Tauri internal origins (`tauri://localhost`, `http(s)://tauri.localhost`) and loopback URLs.
3. **Process-Group & Multi-Instance Scratch Isolation (`DD-59-4`)**: Dual-instance (`instances=2`) runs use separate `ProcessGroupGuard` supervisors and disjoint `0o700` `profile-0` / `profile-1` scratch directories that are unconditionally reaped and removed before the post-run `WorktreePuritySnapshot` SHA-256 audit.
4. **Fail-Fast TCC & Lock-Screen Diagnostics (`DD-59-2`, `DD-59-5`)**: Locked macOS desktops on `headless=false` and macOS `tccd` `~/Documents` filesystem hangs fail fast with actionable diagnostics instead of stalling active MCP HTTP streams.
