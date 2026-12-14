# Issue #39 Independent Design Review (`review.md`)

- **Reviewer Role**: `design-reviewer` (Read-Only Contract, Security & Protocol Audit)
- **Reviewed Package**: `docs/design/issue-39/{design.md, test-design.md, traceability.json}`
- **Verdict**: **APPROVED (Frozen for `dtask`)**

## 1. Contract & Gemini Custom MCP Compatibility Audit

1. **Flat JSON Schema Compatibility**: `ProbeActionStep` uses a flat JSON object (`action` enum + optional scalar properties `route`, `selector`, `value`, `timeout_ms`, `label`) rather than `oneOf`/`anyOf` polymorphic unions, guaranteeing clean ingestion by Gemini Custom MCP and strict 1:1 parity in `tc_06_tools_list_matches_frozen_contract_schema_1_to_1`.
2. **Zero-Break Backward Compatibility**: `steps` defaults to `[]` on `run_integration_probe`, and `include_screenshots` defaults to `false` on `poll_job`. Existing callers and tests passing only `routes_or_scenarios` or polling without `include_screenshots` observe identical wire behavior.
3. **In-Flight Long-Polling Efficiency**: `ImageContent` blocks are attached only when `include_screenshots == true` **and** `snapshot.status` is terminal (`Succeeded | Failed | Stopped | TimedOut`), ensuring repeated `poll_job(wait_seconds=25)` calls while `RUNNING` remain ~300-byte JSON responses.

## 2. Security & Containment Audit

1. **Zero JavaScript Source Injection**: All selectors, input values, and expected substrings are passed exclusively via CDP `Runtime.callFunctionOn` `arguments: [{"value": ...}]` against `&'static str` helper declarations; arbitrary quotes, backticks, newlines, or `${...}` sequences in tool arguments are never parsed as code.
2. **Interactive Navigation Escape Guard**: Monitoring both `Page.frameNavigated` top-frame events and post-action `window.location.href` ensures an element `click` or `press_key` triggering an external `http(s)://` or out-of-worktree `file://` redirect fails closed immediately.
3. **Arbitrary File Read Prevention on `poll_job`**: Screenshot attachment strictly validates `job_id`, rejects symlinks across `<state_dir>/<channel>/<job_id>/screenshots/` and target files via `fs::symlink_metadata`, verifies `fs::canonicalize(file).starts_with(canonical_screenshots_dir)`, checks the 8-byte PNG header, and caps both per-file (4 MiB) and total (8 MiB) bytes.
4. **Traceability Completeness**: `REQ-39-1..4` map completely to `DD-39-1..4` and independent test oracles `TC-39-01..06`.
