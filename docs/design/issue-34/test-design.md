# Issue #34 Test Design & Independent Oracle (`test-design.md`)

- **Issue**: `#34`
- **Principle**: Every test case defines an explicit, deterministic Independent Oracle prior to implementation. No test derives expected outputs from the implementation under test.

---

## 1. Test Matrix

| TC ID | Target Module / Integration Suite | Scenario | Input / Stimulus | Independent Expected Oracle |
| :--- | :--- | :--- | :--- | :--- |
| `TC-34-01` | `gateway_contract` | MCP `initialize` returns workflow `instructions` | `POST /mcp` `method="initialize"` with valid Bearer token | HTTP `200`; `result.instructions` is a non-empty string containing `"dplan"`, `"dtask"`, `"DAccept"`, `"dclose"`, and `"allowed_paths"`, and byte length `<= 1500`. |
| `TC-34-02` | `gateway_contract` | Backward compatibility: default config exposes 8 core tools matching `contracts/mcp-tools.schema.json["tools"]` | Default `full_env_map()` (`SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS` unset/`false`), call `tools/list` | `result.tools.len() == 8`; `poll_job.inputSchema.properties` contains `job_id`, `tail_lines`, and `wait_seconds` (`maximum: 30`, `default: 0`). |
| `TC-34-03` | `gateway_contract` | `poll_job` server-side long-polling (`wait_seconds`) wakes immediately on terminal transition & bounds timeout | (a) Mock supervisor returns `RUNNING` for first 2 polls then `SUCCEEDED` on 3rd poll; call `poll_job(wait_seconds=5)`. (b) Mock supervisor stays `RUNNING`; call `poll_job(wait_seconds=1)`. (c) Call `poll_job(wait_seconds=31)`. | (a) Returns `status == "SUCCEEDED"` in `< 2.5s` (proving early exit on terminal transition) and evicts active job. (b) Returns `status == "RUNNING"` after `>= 0.9s` and `< 2.5s`. (c) Returns JSON-RPC error `-32602` (`Invalid params`). |
| `TC-34-04` | `config` / `gateway_contract` | Built-in GitHub config parsing & fail-closed public allowlist invariant | (a) `SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true` on `tailscale` ingress with both `SPLITFLOW_ALLOWED_GITHUB_USERS` and `SPLITFLOW_ALLOWED_GITHUB_OWNERS` empty. (b) `SPLITFLOW_GITHUB_DEFAULT_OWNER=mallory` when `SPLITFLOW_ALLOWED_GITHUB_USERS=lzh840723`. (c) Single allowed user `lzh840723` with `owner` omitted. | (a) Fails closed with `SplitFlowError::ContractViolation`. (b) Fails closed with `SplitFlowError::ContractViolation` or `Unauthorized`. (c) `resolve_github_owner(None)` resolves deterministically to `"lzh840723"`. |
| `TC-34-05` | `github_tools_e2e` | 17-tool registration (`8 core + 9 gh_*`) & schema parity with `contracts/mcp-tools.schema.json["optionalGithubTools"]` | `SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true`, call `tools/list` | `result.tools.len() == 17`; exact 9 `gh_*` names match `optionalGithubTools` 1:1 on `name`, `required`, and `properties` keys. |
| `TC-34-06` | `github_tools_e2e` | Owner allowlist & input injection / path traversal rejection | With allowed owner `lzh840723`: (a) Call `gh_issue_list(owner="evil-org", repo="SplitFlow")`. (b) Call `gh_branch_push` with file path `"../etc/passwd"` or `".git/config"`. (c) Call `gh_repo_read` with `repo="--help"` or `branch="-f"`. | (a) Returns tool error (`isError: true`, `"error": "unauthorized"`), fake `gh` binary receives **0** invocations. (b) & (c) Return JSON-RPC `-32602` Invalid Params, fake `gh` binary receives **0** invocations. |
| `TC-34-07` | `github_tools_e2e` | End-to-end execution of all 9 `gh_*` tools against deterministic fake `gh` binary | Sequential MCP `tools/call` for `gh_issue_list`, `gh_issue_read`, `gh_issue_write` (`create` & `update`), `gh_issue_comment`, `gh_repo_read` (base64 file decoded to UTF-8 + directory array), `gh_branch_push` (multi-file Git Data API ref->commit->tree->commit->ref sequence), `gh_pr_create`, `gh_pr_read` (metadata + reviews + bounded diff), and `gh_pr_merge` (`squash` + branch ref delete) | Every tool returns `isError: false` with exact expected JSON fields: `gh_repo_read` returns decoded UTF-8 `"hello splitflow\n"` (not raw base64); `gh_branch_push` records exact 5 REST API steps in fake `gh` log and returns `{ "branch": "docs/34-dplan", "commit_sha": "commit-sha-34", "created_branch": true, "file_count": 2 }`; `gh_pr_merge` returns `{ "merged": true, "pull_number": 35 }`. |
| `TC-34-08` | `cli_and_assembly` / `doctor` | `splitflowd doctor` validates `SPLITFLOW_GH_BIN` when built-in GitHub tools are enabled | Run `run_doctor(&cfg, true)` with `enable_builtin_github_tools=true` and (a) missing `/nonexistent/gh`, (b) executable fake `gh` script | (a) `local_toolchains.severity == CheckSeverity::Fail` mentioning `gh`. (b) `local_toolchains.severity != CheckSeverity::Fail` and summary includes `gh(`. |

---

## 2. Regression Gate

- `cargo test --workspace` must pass across all 8 workspace crates with 0 warnings/failures.
- Existing `gateway_contract` (`tc_01`..`tc_11`) and `cli_and_assembly` (`tc01`..`tc07`) must remain green without weakening any security assertions.
