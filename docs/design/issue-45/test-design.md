# Issue #45 Test Design & Independent Oracle

## Test Cases

### TC-45-01: Config Defaults & Validation (`DD-45-1`)
- **Input**: Minimal valid `DaemonConfig::from_lookup` without Section 9 env vars.
- **Oracle**: `enable_railway_tools == false`, `railway_bin == "railway"`, `railway_timeout_seconds == 120`, `enable_livekit_tools == false`, `livekit_bin == "lk"`, `livekit_timeout_seconds == 30`.
- **Negative**: `SPLITFLOW_RAILWAY_TIMEOUT_SECONDS=1` or `SPLITFLOW_ENABLE_LIVEKIT_TOOLS=maybe` returns `ContractViolation`.

### TC-45-02: MCP Tool Registration & Dispatch Gating (`DD-45-4`)
- **Input**: `SplitFlowMcpHandler::new` with both flags disabled vs enabled.
- **Oracle**: Disabled omits all 5 ops tools; enabled includes `railway_deploy`, `railway_status`, `railway_variables`, `livekit_project_list`, `livekit_room`.

### TC-45-03: Railway Repo Confinement & Dirty Worktree Fail-Closed (`DD-45-2`)
- **Input**:
  - `railway_deploy` with `repo="../escape"` -> returns `InvalidParams`.
  - `railway_deploy` with `repo="missing_repo"` -> returns `Domain(Worktree)`.
  - `railway_deploy` with `sync_main=true` on a git repo with an uncommitted file -> fails closed with `Domain(Worktree)` and does NOT invoke `railway`.

### TC-45-04: Railway Deploy Happy Path with Stub CLI (`DD-45-2`)
- **Input**: Temp git repo inside `repo_roots`, `sync_main=false`, stub executable `railway` script that logs args and prints `Deployment queued`.
- **Oracle**: Returns `Ok` JSON with `repo`, `deployed_commit` (40-char SHA), `stdout_tail` containing `Deployment queued`, and stub received exact `["up", "--detach", "--service", "api", "--environment", "production"]`.

### TC-45-05: Railway Variables Zero-Leak Redaction (`DD-45-2`)
- **Input**:
  - `railway_variables(action="list")` with stub `railway` printing `{"LIVEKIT_API_SECRET":"super-secret-xyz","PORT":"3000"}`.
  - **Oracle**: Response JSON contains `keys: ["LIVEKIT_API_SECRET", "PORT"]` and does NOT contain `"super-secret-xyz"` anywhere in serialized output.
  - `railway_variables(action="set", variables={"LIVEKIT_API_SECRET":"top-secret-999"})` with stub echoing its args on stderr/stdout.
  - **Oracle**: Response JSON has `updated_keys: ["LIVEKIT_API_SECRET"]` and does NOT contain `"top-secret-999"`.
  - Invalid key `"-bad"` or `"A=B"` returns `InvalidParams`.

### TC-45-06: LiveKit Project List & Room Operations with Stub CLI (`DD-45-3`)
- **Input**: Stub executable `lk` script.
  - `livekit_project_list` where stub prints `dropzone  wss://x.livekit.cloud  API123  secret_value_abc`.
  - **Oracle**: Returns `Ok` with `redacted: true` and sensitive secret token scrubbed.
  - `livekit_room(action="list", project="dropzone")` -> stub receives `["room", "list", "--project", "dropzone"]`.
  - `livekit_room(action="participants", room="room-1")` -> stub receives `["room", "participants", "list", "room-1"]`.
  - `livekit_room(action="delete", room="room-1")` -> stub receives `["room", "delete", "room-1"]`.
  - `livekit_room(action="participants", room=None)` or `room="--evil"` -> returns `InvalidParams`.

### TC-45-07: Subprocess Timeout & Missing Binary Handling (`DD-45-2`, `DD-45-3`)
- **Input**: Non-existent binary path or stub sleeping longer than timeout.
- **Oracle**: Returns structured `Domain(ProcessSupervision)` error without panicking.

### TC-45-08: Doctor Check Integration (`DD-45-1`)
- **Input**: `run_doctor` with `enable_railway_tools=true` and missing `railway_bin`.
- **Oracle**: `local_toolchains` check reports `Fail` mentioning `railway`.
