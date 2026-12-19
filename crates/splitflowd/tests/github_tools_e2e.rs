use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, Response};
use serde_json::{json, Value};
use splitflow_core::{
    AuthGuardAdapter, GuiPlaybookSpec, IntegrationProbeSpec, JobSnapshot, JobStatus, JobSupervisor,
    LocalVerifierAdapter, NotificationHookAdapter, SplitFlowError, SplitFlowResult,
    WorkspaceInspection, WorkspaceManagerAdapter, WorktreeContext,
};
use splitflowd::{
    serve_gateway_with_shutdown, DaemonConfig, GatewayAdapters, GhCliControlPlane,
    GitHubControlPlaneAdapter,
};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

// ---------------------------------------------------------------------------
// Minimal Stub Adapters for Focused GitHub Control-Plane E2E Tests
// ---------------------------------------------------------------------------

struct StubAuthGuard;

#[async_trait]
impl AuthGuardAdapter for StubAuthGuard {
    async fn verify_bearer_token(&self, token: &str) -> SplitFlowResult<String> {
        if token == "tok-lzh" {
            Ok("lzh840723".into())
        } else {
            Err(SplitFlowError::Unauthorized("invalid token".into()))
        }
    }

    fn oauth_protected_resource_metadata(&self, public_base_url: &str) -> Value {
        let base = public_base_url.trim_end_matches('/');
        json!({
            "resource": format!("{base}/mcp"),
            "authorization_servers": [base],
            "bearer_methods_supported": ["header"],
            "scopes_supported": ["mcp:tools"]
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedCleanupCall {
    repo: String,
    issue_number: u64,
    sync_main: bool,
    verified_merged_head_sha: Option<String>,
}

#[derive(Default)]
struct StubWorkspace {
    cleanup_calls: Mutex<Vec<RecordedCleanupCall>>,
}

#[async_trait]
impl WorkspaceManagerAdapter for StubWorkspace {
    async fn prepare(
        &self,
        repo_name: &str,
        issue_number: u64,
        branch_name: &str,
        _install_deps: bool,
    ) -> SplitFlowResult<WorktreeContext> {
        Ok(WorktreeContext {
            repo_name: repo_name.to_owned(),
            issue_number,
            branch_name: branch_name.to_owned(),
            worktree_path: PathBuf::from(format!("/tmp/{repo_name}-wt-{issue_number}")),
            base_commit: "0000000".into(),
            head_commit: "0000000".into(),
        })
    }

    async fn inspect(
        &self,
        repo_name: &str,
        issue_number: Option<u64>,
        _log_relpath: Option<&str>,
        _tail_lines: usize,
    ) -> SplitFlowResult<WorkspaceInspection> {
        Ok(WorkspaceInspection {
            repo_name: repo_name.to_owned(),
            issue_number,
            active_worktrees: vec![],
            head_commit: None,
            diff_stat: None,
            log_tail: vec![],
        })
    }

    async fn cleanup(
        &self,
        repo_name: &str,
        issue_number: u64,
        sync_main: bool,
    ) -> SplitFlowResult<Value> {
        self.cleanup_verified_pr_merge(repo_name, issue_number, sync_main, None)
            .await
    }

    async fn cleanup_verified_pr_merge(
        &self,
        repo_name: &str,
        issue_number: u64,
        sync_main: bool,
        verified_merged_head_sha: Option<&str>,
    ) -> SplitFlowResult<Value> {
        self.cleanup_calls.lock().unwrap().push(RecordedCleanupCall {
            repo: repo_name.to_owned(),
            issue_number,
            sync_main,
            verified_merged_head_sha: verified_merged_head_sha.map(ToOwned::to_owned),
        });
        Ok(json!({
            "repo": repo_name,
            "issue_number": issue_number,
            "sync_main": sync_main,
            "worktree_removed": true,
            "verified_merged_head_sha": verified_merged_head_sha,
        }))
    }
}

struct StubVerifier;

#[async_trait]
impl LocalVerifierAdapter for StubVerifier {
    fn verifier_name(&self) -> &'static str {
        "stub"
    }

    async fn dispatch_probe(&self, _spec: IntegrationProbeSpec) -> SplitFlowResult<String> {
        Ok("probe-1".into())
    }

    async fn dispatch_gui_playbook(&self, _spec: GuiPlaybookSpec) -> SplitFlowResult<String> {
        Ok("gui-1".into())
    }
}

struct StubSupervisor;

#[async_trait]
impl JobSupervisor for StubSupervisor {
    async fn poll(&self, job_id: &str, _tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        Err(SplitFlowError::JobNotFound(job_id.to_owned()))
    }

    async fn stop(&self, job_id: &str, _reason: &str) -> SplitFlowResult<JobSnapshot> {
        Ok(JobSnapshot {
            job_id: job_id.to_owned(),
            channel: "stub".into(),
            engine: "stub".into(),
            status: JobStatus::Stopped,
            started_at: "2026-12-12T00:00:00Z".into(),
            finished_at: None,
            exit_code: None,
            modified_files: vec![],
            screenshot_paths: vec![],
            uncaught_exceptions: vec![],
            console_errors: vec![],
            log_tail: vec![],
            metadata: BTreeMap::new(),
        })
    }
}

struct StubNotify;

#[async_trait]
impl NotificationHookAdapter for StubNotify {
    async fn notify_job_completed(&self, _snapshot: &JobSnapshot) -> SplitFlowResult<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Deterministic Local Fake `gh` Executable Harness
// ---------------------------------------------------------------------------

struct FakeGhHarness {
    _tmp: TempDir,
    gh_bin: PathBuf,
    log_path: PathBuf,
}

impl FakeGhHarness {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let base = fs::canonicalize(tmp.path()).expect("canonicalize tempdir");
        let gh_bin = base.join("fake-gh");
        let log_path = base.join("gh-invocations.log");
        let state_dir = base.join("state");
        fs::create_dir_all(&state_dir).expect("create fake-gh state dir");

        let second_b64 = BASE64_STANDARD.encode("second file content\n");
        let large1_b64 = BASE64_STANDARD.encode("A".repeat(700));
        let large2_b64 = BASE64_STANDARD.encode("B".repeat(700));
        let third_b64 = BASE64_STANDARD.encode("C".repeat(700));

        // Deterministic POSIX sh fake `gh` CLI recording every invocation and
        // returning canned GitHub REST / CLI JSON responses.
        let script = r#"#!/bin/sh
set -eu
LOG="__LOG__"
STATE_DIR="__STATE_DIR__"

STDIN_DATA=""
HAS_INPUT=0
for arg in "$@"; do
  if [ "$arg" = "-" ]; then
    HAS_INPUT=1
  fi
done
if [ "$HAS_INPUT" = "1" ]; then
  STDIN_DATA="$(cat)"
fi

printf '%s\t%s\n' "$*" "$STDIN_DATA" >> "$LOG"

case "$1" in
  issue)
    case "$2" in
      list)
        cat <<'EOF'
[{"number":34,"title":"Single-MCP built-in GitHub tools","state":"OPEN","labels":[{"name":"enhancement"}],"updatedAt":"2026-12-12T00:00:00Z","url":"https://github.com/lzh840723/SplitFlow/issues/34"}]
EOF
        exit 0
        ;;
      view)
        cat <<'EOF'
{"number":34,"title":"Single-MCP built-in GitHub tools","state":"OPEN","stateReason":null,"body":"Issue body","labels":[],"url":"https://github.com/lzh840723/SplitFlow/issues/34","createdAt":"2026-12-12T00:00:00Z","updatedAt":"2026-12-12T00:00:00Z","comments":[{"body":"first comment"}]}
EOF
        exit 0
        ;;
    esac
    ;;
  pr)
    if [ "$2" = "diff" ]; then
      printf 'diff --git a/README.md b/README.md\n+hello splitflow diff\n'
      exit 0
    fi
    ;;
  api)
    ENDPOINT="$2"
    METHOD="GET"
    shift 2
    while [ "$#" -gt 0 ]; do
      if [ "$1" = "--method" ]; then
        METHOD="$2"
        shift 2
      else
        shift 1
      fi
    done

    case "$METHOD:$ENDPOINT" in
      POST:repos/lzh840723/SplitFlow/issues)
        printf '{"number":99,"html_url":"https://github.com/lzh840723/SplitFlow/issues/99","state":"open","title":"Created Issue"}\n'
        exit 0
        ;;
      PATCH:repos/lzh840723/SplitFlow/issues/99)
        printf '{"number":99,"html_url":"https://github.com/lzh840723/SplitFlow/issues/99","state":"closed","state_reason":"completed","title":"Updated Issue"}\n'
        exit 0
        ;;
      POST:repos/lzh840723/SplitFlow/issues/99/comments)
        printf '{"id":5001,"html_url":"https://github.com/lzh840723/SplitFlow/issues/99#issuecomment-5001"}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/contents/hello.txt*)
        # base64("hello splitflow\n") = "aGVsbG8gc3BsaXRmbG93Cg=="
        printf '%s\n' '{"type":"file","path":"hello.txt","sha":"blob-sha-1","size":16,"content":"aGVsbG8g\nc3BsaXRmbG93Cg==\n"}'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/contents/second.txt*)
        printf '%s\n' '{"type":"file","path":"second.txt","sha":"blob-sha-2","size":20,"content":"__SECOND_B64__"}'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/contents/missing.txt*)
        echo "gh: Not Found (HTTP 404)" >&2
        exit 1
        ;;
      GET:repos/lzh840723/SplitFlow/contents/large1.txt*)
        printf '%s\n' '{"type":"file","path":"large1.txt","sha":"blob-sha-l1","size":700,"content":"__LARGE1_B64__"}'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/contents/large2.txt*)
        printf '%s\n' '{"type":"file","path":"large2.txt","sha":"blob-sha-l2","size":700,"content":"__LARGE2_B64__"}'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/contents/third.txt*)
        printf '%s\n' '{"type":"file","path":"third.txt","sha":"blob-sha-l3","size":700,"content":"__THIRD_B64__"}'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/contents)
        printf '[{"name":"README.md","path":"README.md","type":"file","size":123,"sha":"sha-readme"},{"name":"crates","path":"crates","type":"dir","size":0,"sha":"sha-crates"}]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/git/ref/heads/docs/34-dplan)
        echo "gh: Not Found (HTTP 404)" >&2
        exit 1
        ;;
      GET:repos/lzh840723/SplitFlow/git/ref/heads/main)
        printf '{"ref":"refs/heads/main","object":{"sha":"base-main-sha-001"}}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/git/commits/base-main-sha-001)
        printf '{"sha":"base-main-sha-001","tree":{"sha":"base-tree-sha-001"}}\n'
        exit 0
        ;;
      POST:repos/lzh840723/SplitFlow/git/trees)
        printf '{"sha":"new-tree-sha-34"}\n'
        exit 0
        ;;
      POST:repos/lzh840723/SplitFlow/git/commits)
        printf '{"sha":"commit-sha-34"}\n'
        exit 0
        ;;
      POST:repos/lzh840723/SplitFlow/git/refs)
        printf '{"ref":"refs/heads/docs/34-dplan","object":{"sha":"commit-sha-34"}}\n'
        exit 0
        ;;
      POST:repos/lzh840723/SplitFlow/pulls)
        printf '{"number":35,"html_url":"https://github.com/lzh840723/SplitFlow/pull/35","state":"open","head":{"sha":"commit-sha-34","ref":"docs/34-dplan"}}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/35)
        printf '{"number":35,"title":"docs: issue 34 dplan","state":"open","merged":false,"mergeable":true,"mergeable_state":"clean","head":{"ref":"docs/34-dplan","sha":"commit-sha-34","repo":{"full_name":"lzh840723/SplitFlow"}},"base":{"ref":"main"},"additions":42,"deletions":2,"changed_files":2,"html_url":"https://github.com/lzh840723/SplitFlow/pull/35","body":"Refs #34"}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/35/reviews)
        printf '[{"id":701,"user":{"login":"reviewer-bot"},"state":"APPROVED","body":"LGTM","submitted_at":"2026-12-12T01:00:00Z"}]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/35/comments)
        printf '[{"id":801,"user":{"login":"reviewer-bot"},"path":"docs/design/issue-34/design.md","line":10,"body":"Nice spec","created_at":"2026-12-12T01:00:00Z"}]\n'
        exit 0
        ;;
      PUT:repos/lzh840723/SplitFlow/pulls/35/merge)
        printf '{"merged":true,"sha":"merge-commit-sha-35","message":"Pull Request successfully merged"}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/36)
        printf '{"number":36,"title":"feat: fork PR with paginated reviews","state":"open","merged":false,"mergeable":true,"mergeable_state":"clean","head":{"ref":"docs/34-dplan","sha":"fork-sha","repo":{"full_name":"someone-else/SplitFlow"}},"base":{"ref":"main"},"additions":10,"deletions":1,"changed_files":1,"html_url":"https://github.com/lzh840723/SplitFlow/pull/36","body":"Fork PR"}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/36/reviews)
        printf '[[{"id":711,"user":{"login":"reviewer-p1"},"state":"COMMENTED","body":"Page 1 review","submitted_at":"2026-12-12T01:00:00Z"}],[{"id":712,"user":{"login":"reviewer-p2"},"state":"APPROVED","body":"Page 2 approval","submitted_at":"2026-12-12T02:00:00Z"}]]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/36/comments)
        printf '[[{"id":811,"user":{"login":"reviewer-p1"},"path":"crates/splitflowd/src/github_tools.rs","line":10,"body":"Page 1 comment","created_at":"2026-12-12T01:00:00Z"}],[{"id":812,"user":{"login":"reviewer-p2"},"path":"crates/splitflowd/src/github_tools.rs","line":20,"body":"Page 2 comment","created_at":"2026-12-12T02:00:00Z"}]]\n'
        exit 0
        ;;
      PUT:repos/lzh840723/SplitFlow/pulls/36/merge)
        printf '{"merged":true,"sha":"merge-commit-sha-36","message":"Fork Pull Request successfully merged"}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/37)
        printf '{"number":37,"title":"feat: deleted fork PR","state":"open","merged":false,"mergeable":true,"mergeable_state":"clean","head":{"ref":"docs/34-dplan","sha":"deleted-fork-sha","repo":null},"base":{"ref":"main"},"additions":5,"deletions":0,"changed_files":1,"html_url":"https://github.com/lzh840723/SplitFlow/pull/37","body":"Deleted fork PR"}\n'
        exit 0
        ;;
      PUT:repos/lzh840723/SplitFlow/pulls/37/merge)
        printf '{"merged":true,"sha":"merge-commit-sha-37","message":"Deleted fork Pull Request successfully merged"}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/38)
        printf '{"number":38,"title":"feat: issue 56 review wait","state":"open","merged":false,"mergeable":true,"mergeable_state":"clean","head":{"ref":"feat/56","sha":"head-sha-38","repo":{"full_name":"lzh840723/SplitFlow"}},"base":{"ref":"main"},"additions":12,"deletions":2,"changed_files":2,"html_url":"https://github.com/lzh840723/SplitFlow/pull/38","body":"Refs #56"}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/38/reviews)
        COUNT_FILE="$STATE_DIR/pr38_reviews_count"
        COUNT=0
        if [ -f "$COUNT_FILE" ]; then
          COUNT="$(cat "$COUNT_FILE")"
        fi
        COUNT=$((COUNT + 1))
        printf '%s' "$COUNT" > "$COUNT_FILE"
        if [ "$COUNT" -lt 2 ]; then
          printf '[[{"id":901,"user":{"login":"chatgpt-codex-connector[bot]"},"state":"COMMENTED","body":"Prior review","submitted_at":"2026-12-16T00:00:00Z"}]]\n'
        else
          printf '[[{"id":901,"user":{"login":"chatgpt-codex-connector[bot]"},"state":"COMMENTED","body":"Prior review","submitted_at":"2026-12-16T00:00:00Z"},{"id":902,"user":{"login":"chatgpt-codex-connector[bot]"},"state":"APPROVED","body":"LGTM on poll 2","submitted_at":"2026-12-16T00:01:00Z"}]]\n'
        fi
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/38/comments)
        printf '[[]]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/39)
        printf '{"number":39,"title":"feat: timeout PR","state":"open","merged":false,"mergeable":true,"mergeable_state":"clean","head":{"ref":"feat/39","sha":"head-sha-39","repo":{"full_name":"lzh840723/SplitFlow"}},"base":{"ref":"main"},"additions":1,"deletions":0,"changed_files":1,"html_url":"https://github.com/lzh840723/SplitFlow/pull/39","body":"Timeout test"}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/39/reviews)
        printf '[[]]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/39/comments)
        printf '[[]]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/40)
        printf '{"number":40,"title":"feat: closed PR","state":"closed","merged":true,"mergeable":false,"mergeable_state":"clean","head":{"ref":"feat/40","sha":"head-sha-40","repo":{"full_name":"lzh840723/SplitFlow"}},"base":{"ref":"main"},"additions":1,"deletions":0,"changed_files":1,"html_url":"https://github.com/lzh840723/SplitFlow/pull/40","body":"Closed PR test"}\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/40/reviews)
        printf '[[]]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/40/comments)
        printf '[[]]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/41)
        COUNT_FILE="$STATE_DIR/pr41_pr_count"
        COUNT=0
        if [ -f "$COUNT_FILE" ]; then
          COUNT="$(cat "$COUNT_FILE")"
        fi
        COUNT=$((COUNT + 1))
        printf '%s' "$COUNT" > "$COUNT_FILE"
        if [ "$COUNT" -lt 2 ]; then
          printf '{"number":41,"title":"feat: slow subsequent poll PR","state":"open","merged":false,"mergeable":true,"mergeable_state":"clean","head":{"ref":"feat/41","sha":"head-sha-41","repo":{"full_name":"lzh840723/SplitFlow"}},"base":{"ref":"main"},"additions":1,"deletions":0,"changed_files":1,"html_url":"https://github.com/lzh840723/SplitFlow/pull/41","body":"Slow poll 2 test"}\n'
          exit 0
        else
          exec sleep 5
        fi
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/41/reviews)
        printf '[[{"id":941,"user":{"login":"other-reviewer"},"state":"COMMENTED","body":"Prior unmatched review","submitted_at":"2026-12-16T00:00:00Z"}]]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/41/comments)
        printf '[[]]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/42)
        COUNT_FILE="$STATE_DIR/pr42_pr_count"
        COUNT=0
        if [ -f "$COUNT_FILE" ]; then
          COUNT="$(cat "$COUNT_FILE")"
        fi
        COUNT=$((COUNT + 1))
        printf '%s' "$COUNT" > "$COUNT_FILE"
        if [ "$COUNT" -lt 2 ]; then
          printf '{"number":42,"title":"feat: error on subsequent poll PR","state":"open","merged":false,"mergeable":true,"mergeable_state":"clean","head":{"ref":"feat/42","sha":"head-sha-42","repo":{"full_name":"lzh840723/SplitFlow"}},"base":{"ref":"main"},"additions":1,"deletions":0,"changed_files":1,"html_url":"https://github.com/lzh840723/SplitFlow/pull/42","body":"Error on poll 2 test"}\n'
          exit 0
        else
          echo "gh: Internal Server Error (HTTP 500)" >&2
          exit 1
        fi
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/42/reviews)
        printf '[[]]\n'
        exit 0
        ;;
      GET:repos/lzh840723/SplitFlow/pulls/42/comments)
        printf '[[]]\n'
        exit 0
        ;;
      DELETE:repos/lzh840723/SplitFlow/git/refs/heads/docs/34-dplan)
        exit 0
        ;;
    esac
    ;;
esac

echo "unexpected fake-gh invocation: $*" >&2
exit 2
"#
        .replace("__LOG__", &log_path.display().to_string())
        .replace("__STATE_DIR__", &state_dir.display().to_string())
        .replace("__SECOND_B64__", &second_b64)
        .replace("__LARGE1_B64__", &large1_b64)
        .replace("__LARGE2_B64__", &large2_b64)
        .replace("__THIRD_B64__", &third_b64);

        fs::write(&gh_bin, script).expect("write fake-gh");
        fs::set_permissions(&gh_bin, fs::Permissions::from_mode(0o755)).expect("chmod fake-gh");

        Self {
            _tmp: tmp,
            gh_bin,
            log_path,
        }
    }

    fn read_log_lines(&self) -> Vec<String> {
        if !self.log_path.exists() {
            return Vec::new();
        }
        fs::read_to_string(&self.log_path)
            .unwrap()
            .lines()
            .map(ToOwned::to_owned)
            .collect()
    }
}

struct GhTestServer {
    base_url: String,
    client: Client,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_task: tokio::task::JoinHandle<SplitFlowResult<()>>,
    workspace: Arc<StubWorkspace>,
}

impl GhTestServer {
    async fn spawn(gh_bin: &Path) -> Self {
        Self::spawn_with_full_options(gh_bin, None, None, None).await
    }

    async fn spawn_with_gh_timeout(gh_bin: &Path, gh_timeout: Option<Duration>) -> Self {
        Self::spawn_with_full_options(gh_bin, gh_timeout, None, None).await
    }

    async fn spawn_with_options(
        gh_bin: &Path,
        gh_timeout: Option<Duration>,
        max_inline_wait_seconds: Option<u64>,
    ) -> Self {
        Self::spawn_with_full_options(gh_bin, gh_timeout, max_inline_wait_seconds, None).await
    }

    async fn spawn_with_full_options(
        gh_bin: &Path,
        gh_timeout: Option<Duration>,
        max_inline_wait_seconds: Option<u64>,
        auto_cleanup_on_merge: Option<bool>,
    ) -> Self {
        let mut env: BTreeMap<String, String> = BTreeMap::from([
            ("HOME".into(), "/Users/tester".into()),
            ("SPLITFLOW_HOST".into(), "127.0.0.1".into()),
            ("SPLITFLOW_PORT".into(), "8765".into()),
            ("SPLITFLOW_MCP_PATH".into(), "/mcp".into()),
            ("SPLITFLOW_STATE_DIR".into(), "/tmp/sf-gh-e2e-state".into()),
            ("SPLITFLOW_INGRESS_MODE".into(), "tailscale".into()),
            (
                "SPLITFLOW_PUBLIC_BASE_URL".into(),
                "https://mac-mini.tail99.ts.net".into(),
            ),
            ("SPLITFLOW_AUTH_PROVIDER".into(), "github_oauth".into()),
            ("GITHUB_OAUTH_CLIENT_ID".into(), "cid".into()),
            ("GITHUB_OAUTH_CLIENT_SECRET".into(), "csec".into()),
            ("SPLITFLOW_ALLOWED_GITHUB_USERS".into(), "lzh840723".into()),
            (
                "SPLITFLOW_JWT_SIGNING_SECRET".into(),
                "0123456789abcdef0123456789abcdef".into(),
            ),
            ("SPLITFLOW_REPO_ROOTS".into(), "/tmp".into()),
            ("SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS".into(), "true".into()),
            ("SPLITFLOW_GH_BIN".into(), gh_bin.display().to_string()),
        ]);
        if let Some(cap) = max_inline_wait_seconds {
            env.insert(
                "SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS".into(),
                cap.to_string(),
            );
        }
        if let Some(auto_cleanup) = auto_cleanup_on_merge {
            env.insert(
                "SPLITFLOW_AUTO_CLEANUP_ON_MERGE".into(),
                auto_cleanup.to_string(),
            );
        }

        let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
        let mut plane = GhCliControlPlane::new(&cfg);
        if let Some(timeout) = gh_timeout {
            plane = plane.with_timeout(timeout);
        }
        let gh_plane: Arc<dyn GitHubControlPlaneAdapter> = Arc::new(plane);
        let workspace = Arc::new(StubWorkspace::default());

        let adapters = GatewayAdapters {
            auth_guard: Arc::new(StubAuthGuard),
            workspace_manager: Arc::clone(&workspace) as Arc<dyn WorkspaceManagerAdapter>,
            qa_workspace_manager: None,
            probe_verifier: Arc::new(StubVerifier),
            gui_verifier: Arc::new(StubVerifier),
            agy_qa_verifier: None,
            coder_engines: BTreeMap::new(),
            job_supervisor: Arc::new(StubSupervisor),
            notification_hook: Arc::new(StubNotify),
            shutdown_hook: None,
            github_control_plane: Some(gh_plane),
            railway_ops: None,
            livekit_ops: None,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel::<()>();

        let server_task = tokio::spawn(async move {
            serve_gateway_with_shutdown(listener, cfg, adapters, async move {
                let _ = rx.await;
            })
            .await
        });

        Self {
            base_url: format!("http://{addr}"),
            client: Client::new(),
            shutdown_tx: Some(tx),
            server_task,
            workspace,
        }
    }

    async fn mcp_initialize(&self) -> String {
        let resp = self
            .client
            .post(format!("{}/mcp", self.base_url))
            .header(AUTHORIZATION, "Bearer tok-lzh")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "gh-e2e-test", "version": "1.0.0" }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let session_id = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let _ = parse_mcp_body(resp).await;

        let mut notif = self
            .client
            .post(format!("{}/mcp", self.base_url))
            .header(AUTHORIZATION, "Bearer tok-lzh")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream");
        if !session_id.is_empty() {
            notif = notif.header("mcp-session-id", &session_id);
        }
        let notif_resp = notif
            .json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .send()
            .await
            .unwrap();
        assert!(notif_resp.status().is_success());
        session_id
    }

    async fn mcp_rpc(&self, session_id: &str, body: Value) -> (u16, Value) {
        let mut req = self
            .client
            .post(format!("{}/mcp", self.base_url))
            .header(AUTHORIZATION, "Bearer tok-lzh")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream");
        if !session_id.is_empty() {
            req = req.header("mcp-session-id", session_id);
        }
        let resp = req.json(&body).send().await.unwrap();
        let status = resp.status().as_u16();
        let parsed = parse_mcp_body(resp).await;
        (status, parsed)
    }

    async fn call_tool(&self, session_id: &str, id: u64, name: &str, arguments: Value) -> Value {
        let (status, resp) = self
            .mcp_rpc(
                session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": {
                        "name": name,
                        "arguments": arguments
                    }
                }),
            )
            .await;
        assert_eq!(status, 200, "HTTP status for tool {name} must be 200");
        resp
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        tokio::time::timeout(Duration::from_secs(2), self.server_task)
            .await
            .expect("server shutdown timeout")
            .expect("server join")
            .expect("server result");
    }
}

async fn parse_mcp_body(resp: Response) -> Value {
    let ct = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let text = resp.text().await.unwrap();
    if ct.contains("text/event-stream") {
        let mut last_json = None;
        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data:") {
                let trimmed = data.trim();
                if !trimmed.is_empty() {
                    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                        last_json = Some(val);
                    }
                }
            }
        }
        last_json.unwrap_or_else(|| panic!("no JSON-RPC payload in SSE: {text}"))
    } else {
        serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("failed to parse JSON ({e}): {text}"))
    }
}

fn unwrap_tool_ok_json(resp: &Value, tool_name: &str) -> Value {
    assert!(
        resp.get("error").is_none(),
        "{tool_name} returned JSON-RPC error: {resp}"
    );
    assert_ne!(
        resp["result"]["isError"],
        json!(true),
        "{tool_name} returned isError=true: {resp}"
    );
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{tool_name} missing text content: {resp}"));
    serde_json::from_str(text)
        .unwrap_or_else(|e| panic!("{tool_name} returned invalid JSON ({e}): {text}"))
}

// ---------------------------------------------------------------------------
// TC-34-05 / TC-56-06 / TC-62-08: 19-Tool Registration (9 core + 10 gh_*) & Schema Parity
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_34_05_17_tools_registration_and_schema_parity() {
    let schema_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/mcp-tools.schema.json");
    let contract_json: Value =
        serde_json::from_str(&fs::read_to_string(&schema_path).unwrap()).unwrap();
    let expected_core = contract_json["tools"].as_array().unwrap();
    let expected_gh = contract_json["optionalGithubTools"].as_array().unwrap();
    assert_eq!(expected_core.len(), 9);
    assert_eq!(expected_gh.len(), 10);

    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn(&harness.gh_bin).await;
    let session_id = server.mcp_initialize().await;

    let (status, resp) = server
        .mcp_rpc(
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {}
            }),
        )
        .await;
    assert_eq!(status, 200);

    let actual_tools = resp["result"]["tools"].as_array().unwrap();
    assert_eq!(actual_tools.len(), 19);

    let actual_by_name: BTreeMap<&str, &Value> = actual_tools
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t))
        .collect();

    let expected_gh_names: BTreeSet<&str> = expected_gh
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    let actual_gh_names: BTreeSet<&str> = actual_tools
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .filter(|name| name.starts_with("gh_"))
        .collect();
    assert_eq!(actual_gh_names, expected_gh_names);

    for expected in expected_gh {
        let name = expected["name"].as_str().unwrap();
        let actual = actual_by_name[name];

        let exp_req: BTreeSet<&str> = expected["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let act_req: BTreeSet<&str> = actual["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(act_req, exp_req, "required mismatch for '{name}'");

        let exp_props: BTreeSet<&str> = expected["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let act_props: BTreeSet<&str> = actual["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(act_props, exp_props, "properties mismatch for '{name}'");
        assert_eq!(
            actual["description"], expected["description"],
            "description mismatch for '{name}'"
        );
        assert_eq!(
            actual["inputSchema"], expected["inputSchema"],
            "inputSchema mismatch for '{name}'"
        );
        assert_eq!(
            actual["annotations"], expected["annotations"],
            "annotations mismatch for '{name}'"
        );
    }

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// TC-34-06: Owner Allowlist & Input Injection / Path Traversal Rejection
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_34_06_owner_allowlist_and_input_sanitization_fail_closed() {
    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn(&harness.gh_bin).await;
    let session_id = server.mcp_initialize().await;

    // (a) Unauthorized owner -> tool error (isError: true, error: "unauthorized"), 0 gh calls
    let unauth_resp = server
        .call_tool(
            &session_id,
            10,
            "gh_issue_list",
            json!({
                "owner": "evil-org",
                "repo": "SplitFlow"
            }),
        )
        .await;
    assert_eq!(unauth_resp["result"]["isError"], json!(true));
    let unauth_payload: Value =
        serde_json::from_str(unauth_resp["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(unauth_payload["error"], json!("unauthorized"));

    // (b) Path traversal & .git rejection in gh_branch_push -> JSON-RPC -32602
    for (id, bad_path) in [(11, "../etc/passwd"), (12, ".git/config"), (13, "/abs/path")] {
        let resp = server
            .call_tool(
                &session_id,
                id,
                "gh_branch_push",
                json!({
                    "repo": "SplitFlow",
                    "branch": "docs/34-bad",
                    "message": "bad push",
                    "files": [{ "path": bad_path, "content": "nope" }]
                }),
            )
            .await;
        assert_eq!(
            resp["error"]["code"],
            json!(-32602),
            "expected -32602 for bad file path '{bad_path}', got {resp}"
        );
    }

    // (c) Flag-like repo / ref_name / branch rejection -> JSON-RPC -32602
    let bad_repo = server
        .call_tool(
            &session_id,
            14,
            "gh_repo_read",
            json!({ "repo": "--help", "path": "README.md" }),
        )
        .await;
    assert_eq!(bad_repo["error"]["code"], json!(-32602));

    let bad_ref = server
        .call_tool(
            &session_id,
            15,
            "gh_repo_read",
            json!({ "repo": "SplitFlow", "path": "README.md", "ref_name": "-f" }),
        )
        .await;
    assert_eq!(bad_ref["error"]["code"], json!(-32602));

    let bad_branch = server
        .call_tool(
            &session_id,
            16,
            "gh_branch_push",
            json!({
                "repo": "SplitFlow",
                "branch": "-f",
                "message": "bad branch",
                "files": [{ "path": "README.md", "content": "x" }]
            }),
        )
        .await;
    assert_eq!(bad_branch["error"]["code"], json!(-32602));

    // Confirm fake `gh` binary received ZERO invocations across all rejected calls.
    assert!(
        harness.read_log_lines().is_empty(),
        "fake gh must receive 0 invocations on rejected inputs, got: {:?}",
        harness.read_log_lines()
    );

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// TC-34-07: End-to-End Execution of All 9 gh_* Tools Against Fake `gh`
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_34_07_all_9_gh_tools_end_to_end() {
    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn(&harness.gh_bin).await;
    let session_id = server.mcp_initialize().await;

    // 1. gh_issue_list (omitting owner -> resolves to lzh840723)
    let list_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                101,
                "gh_issue_list",
                json!({ "repo": "SplitFlow", "state": "open", "limit": 10 }),
            )
            .await,
        "gh_issue_list",
    );
    assert_eq!(list_res["owner"], json!("lzh840723"));
    assert_eq!(list_res["issues"][0]["number"], json!(34));

    // 2. gh_issue_read
    let read_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                102,
                "gh_issue_read",
                json!({ "repo": "SplitFlow", "issue_number": 34, "include_comments": true }),
            )
            .await,
        "gh_issue_read",
    );
    assert_eq!(read_res["number"], json!(34));
    assert_eq!(read_res["comments"][0]["body"], json!("first comment"));

    // 3a. gh_issue_write (create)
    let create_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                103,
                "gh_issue_write",
                json!({
                    "repo": "SplitFlow",
                    "action": "create",
                    "title": "Created Issue",
                    "body": "Issue details",
                    "labels": ["enhancement"]
                }),
            )
            .await,
        "gh_issue_write(create)",
    );
    assert_eq!(create_res["number"], json!(99));
    assert_eq!(create_res["state"], json!("open"));

    // 3b. gh_issue_write (update)
    let update_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                104,
                "gh_issue_write",
                json!({
                    "repo": "SplitFlow",
                    "action": "update",
                    "issue_number": 99,
                    "state": "closed",
                    "state_reason": "completed"
                }),
            )
            .await,
        "gh_issue_write(update)",
    );
    assert_eq!(update_res["number"], json!(99));
    assert_eq!(update_res["state"], json!("closed"));
    assert_eq!(update_res["state_reason"], json!("completed"));

    // 4. gh_issue_comment
    let comment_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                105,
                "gh_issue_comment",
                json!({
                    "repo": "SplitFlow",
                    "issue_number": 99,
                    "body": "Acceptance summary recorded."
                }),
            )
            .await,
        "gh_issue_comment",
    );
    assert_eq!(comment_res["id"], json!(5001));

    // 5a. gh_repo_read (base64 file decoded to UTF-8 inline)
    let file_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                106,
                "gh_repo_read",
                json!({ "repo": "SplitFlow", "path": "hello.txt", "ref_name": "main" }),
            )
            .await,
        "gh_repo_read(file)",
    );
    assert_eq!(file_res["content"], json!("hello splitflow\n"));
    assert_eq!(file_res["truncated"], json!(false));
    assert_eq!(file_res["sha"], json!("blob-sha-1"));

    // 5b. gh_repo_read (directory listing)
    let dir_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                107,
                "gh_repo_read",
                json!({ "repo": "SplitFlow", "path": "" }),
            )
            .await,
        "gh_repo_read(dir)",
    );
    assert_eq!(dir_res["kind"], json!("dir"));
    let entries = dir_res["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["name"], json!("README.md"));
    assert_eq!(entries[1]["kind"], json!("dir"));

    // 6. gh_branch_push (5-step Git Data REST API sequence)
    let log_before_push = harness.read_log_lines().len();
    let push_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                108,
                "gh_branch_push",
                json!({
                    "repo": "SplitFlow",
                    "branch": "docs/34-dplan",
                    "message": "docs(issue-34): freeze design package",
                    "files": [
                        { "path": "docs/design/issue-34/design.md", "content": "# Design\n" },
                        { "path": "docs/design/issue-34/test-design.md", "content": "# Tests\n" }
                    ],
                    "base_branch": "main",
                    "create_branch": true
                }),
            )
            .await,
        "gh_branch_push",
    );
    assert_eq!(
        push_res,
        json!({
            "branch": "docs/34-dplan",
            "commit_sha": "commit-sha-34",
            "created_branch": true,
            "file_count": 2
        })
    );

    let push_logs = &harness.read_log_lines()[log_before_push..];
    // Step 1a (404 check on target branch), Step 1b (GET base main ref),
    // Step 2 (GET parent commit), Step 3 (POST git/trees),
    // Step 4 (POST git/commits), Step 5 (POST git/refs).
    assert_eq!(push_logs.len(), 6, "unexpected push log sequence: {push_logs:?}");
    assert!(push_logs[0].contains("git/ref/heads/docs/34-dplan"));
    assert!(push_logs[1].contains("git/ref/heads/main"));
    assert!(push_logs[2].contains("git/commits/base-main-sha-001"));
    assert!(push_logs[3].contains("git/trees") && push_logs[3].contains("--method POST"));
    assert!(push_logs[4].contains("git/commits") && push_logs[4].contains("--method POST"));
    assert!(push_logs[5].contains("git/refs") && push_logs[5].contains("--method POST"));

    // 7. gh_pr_create
    let pr_create_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                109,
                "gh_pr_create",
                json!({
                    "repo": "SplitFlow",
                    "title": "docs: issue 34 dplan",
                    "head": "docs/34-dplan",
                    "base": "main",
                    "body": "Refs #34"
                }),
            )
            .await,
        "gh_pr_create",
    );
    assert_eq!(pr_create_res["number"], json!(35));
    assert_eq!(pr_create_res["head_sha"], json!("commit-sha-34"));

    // 8. gh_pr_read (metadata + reviews + review_comments + bounded diff)
    let pr_read_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                110,
                "gh_pr_read",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 35,
                    "include_diff": true,
                    "include_reviews": true
                }),
            )
            .await,
        "gh_pr_read",
    );
    assert_eq!(pr_read_res["number"], json!(35));
    assert_eq!(pr_read_res["mergeable"], json!(true));
    assert_eq!(pr_read_res["reviews"][0]["state"], json!("APPROVED"));
    assert_eq!(pr_read_res["review_comments"][0]["id"], json!(801));
    assert!(pr_read_res["diff"]
        .as_str()
        .unwrap()
        .contains("+hello splitflow diff"));
    assert_eq!(pr_read_res["diff_truncated"], json!(false));

    // 9. gh_pr_merge (squash + delete head branch ref)
    let log_before_merge = harness.read_log_lines().len();
    let merge_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                111,
                "gh_pr_merge",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 35,
                    "merge_method": "squash",
                    "delete_branch": true
                }),
            )
            .await,
        "gh_pr_merge",
    );
    assert_eq!(merge_res["merged"], json!(true));
    assert_eq!(merge_res["pull_number"], json!(35));
    assert_eq!(merge_res["sha"], json!("merge-commit-sha-35"));

    let merge_logs = &harness.read_log_lines()[log_before_merge..];
    assert!(
        merge_logs
            .iter()
            .any(|l| l.contains("pulls/35/merge") && l.contains("--method PUT")),
        "expected PUT pulls/35/merge in log: {merge_logs:?}"
    );
    assert!(
        merge_logs
            .iter()
            .any(|l| l.contains("git/refs/heads/docs/34-dplan") && l.contains("--method DELETE")),
        "expected DELETE git/refs/heads/docs/34-dplan in log: {merge_logs:?}"
    );

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Regression: Fork PR Merge Must Not Delete Same-Named Base Repo Branch (P1)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_34_08_fork_pr_merge_skips_base_repo_branch_deletion() {
    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn(&harness.gh_bin).await;
    let session_id = server.mcp_initialize().await;

    // Fork PR (#36) has head.ref="docs/34-dplan" but head.repo.full_name="someone-else/SplitFlow"
    let log_before_fork_merge = harness.read_log_lines().len();
    let fork_merge_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                201,
                "gh_pr_merge",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 36,
                    "merge_method": "squash",
                    "delete_branch": true
                }),
            )
            .await,
        "gh_pr_merge(fork)",
    );
    assert_eq!(fork_merge_res["merged"], json!(true));
    assert_eq!(fork_merge_res["pull_number"], json!(36));
    assert_eq!(fork_merge_res["sha"], json!("merge-commit-sha-36"));

    let fork_logs = &harness.read_log_lines()[log_before_fork_merge..];
    assert!(
        fork_logs
            .iter()
            .any(|l| l.contains("pulls/36/merge") && l.contains("--method PUT")),
        "expected PUT pulls/36/merge in log: {fork_logs:?}"
    );
    assert!(
        !fork_logs
            .iter()
            .any(|l| l.contains("git/refs/heads/") && l.contains("--method DELETE")),
        "fork PR merge must issue ZERO DELETE git/refs/heads calls, got: {fork_logs:?}"
    );

    // Deleted-fork PR (#37) has head.repo=null -> must also skip DELETE
    let log_before_null_repo_merge = harness.read_log_lines().len();
    let null_repo_merge_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                202,
                "gh_pr_merge",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 37,
                    "merge_method": "squash",
                    "delete_branch": true
                }),
            )
            .await,
        "gh_pr_merge(null-head-repo)",
    );
    assert_eq!(null_repo_merge_res["merged"], json!(true));
    assert_eq!(null_repo_merge_res["pull_number"], json!(37));

    let null_repo_logs = &harness.read_log_lines()[log_before_null_repo_merge..];
    assert!(
        !null_repo_logs
            .iter()
            .any(|l| l.contains("git/refs/heads/") && l.contains("--method DELETE")),
        "PR merge with null head.repo must issue ZERO DELETE git/refs/heads calls, got: {null_repo_logs:?}"
    );

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Regression: gh_pr_read Paginates & Flattens Multi-Page Reviews/Comments (P2)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_34_09_pr_read_flattens_paginated_slurped_reviews_and_comments() {
    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn(&harness.gh_bin).await;
    let session_id = server.mcp_initialize().await;

    let pr_read_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                301,
                "gh_pr_read",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 36,
                    "include_diff": false,
                    "include_reviews": true
                }),
            )
            .await,
        "gh_pr_read(paginated)",
    );

    let reviews = pr_read_res["reviews"].as_array().unwrap();
    assert_eq!(reviews.len(), 2, "expected both pages of reviews: {reviews:?}");
    assert_eq!(reviews[0]["id"], json!(711));
    assert_eq!(reviews[0]["user"], json!("reviewer-p1"));
    assert_eq!(reviews[1]["id"], json!(712));
    assert_eq!(reviews[1]["state"], json!("APPROVED"));

    let comments = pr_read_res["review_comments"].as_array().unwrap();
    assert_eq!(comments.len(), 2, "expected both pages of review comments: {comments:?}");
    assert_eq!(comments[0]["id"], json!(811));
    assert_eq!(comments[0]["body"], json!("Page 1 comment"));
    assert_eq!(comments[1]["id"], json!(812));
    assert_eq!(comments[1]["body"], json!("Page 2 comment"));

    let logs = harness.read_log_lines();
    assert!(
        logs.iter().any(|l| {
            l.contains("pulls/36/reviews")
                && l.contains("--paginate")
                && l.contains("--slurp")
        }),
        "expected --paginate --slurp for pulls/36/reviews, got: {logs:?}"
    );
    assert!(
        logs.iter().any(|l| {
            l.contains("pulls/36/comments")
                && l.contains("--paginate")
                && l.contains("--slurp")
        }),
        "expected --paginate --slurp for pulls/36/comments, got: {logs:?}"
    );

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// TC-56-04: gh_repo_read Batch paths Mode, Budget Truncation & Error Isolation
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_56_04_gh_repo_read_batch_paths_budget_and_isolation() {
    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn(&harness.gh_bin).await;
    let session_id = server.mcp_initialize().await;

    // 1. Validation failures return JSON-RPC -32602 with 0 gh invocations
    let too_many_paths: Vec<String> = (1..=21).map(|i| format!("file-{i}.txt")).collect();
    let bad_args = vec![
        json!({ "repo": "SplitFlow", "path": "hello.txt", "paths": ["second.txt"] }),
        json!({ "repo": "SplitFlow", "paths": [] }),
        json!({ "repo": "SplitFlow", "paths": too_many_paths }),
        json!({ "repo": "SplitFlow", "paths": ["hello.txt", "../secret"] }),
    ];
    for (idx, args) in bad_args.into_iter().enumerate() {
        let resp = server
            .call_tool(&session_id, 56040 + idx as u64, "gh_repo_read", args)
            .await;
        assert_eq!(
            resp["error"]["code"],
            json!(-32602),
            "bad batch args #{idx} must return -32602, got {resp}"
        );
    }
    assert!(
        harness.read_log_lines().is_empty(),
        "rejected batch inputs must trigger 0 gh calls, got: {:?}",
        harness.read_log_lines()
    );

    // 2. Per-file error isolation in request order: ["hello.txt", "missing.txt", "second.txt"]
    let batch_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                56045,
                "gh_repo_read",
                json!({
                    "repo": "SplitFlow",
                    "paths": ["hello.txt", "missing.txt", "second.txt"],
                    "ref_name": "main"
                }),
            )
            .await,
        "gh_repo_read(batch)",
    );
    assert_eq!(batch_res["kind"], json!("batch"));
    assert_eq!(batch_res["ref_name"], json!("main"));
    assert_eq!(batch_res["truncated"], json!(false));
    let files = batch_res["files"].as_array().unwrap();
    assert_eq!(files.len(), 3);

    assert_eq!(files[0]["path"], json!("hello.txt"));
    assert_eq!(files[0]["ok"], json!(true));
    assert_eq!(files[0]["content"], json!("hello splitflow\n"));

    assert_eq!(files[1]["path"], json!("missing.txt"));
    assert_eq!(files[1]["ok"], json!(false));
    assert!(
        !files[1]["error"].as_str().unwrap_or("").is_empty(),
        "missing.txt must include non-empty error: {:?}",
        files[1]
    );

    assert_eq!(files[2]["path"], json!("second.txt"));
    assert_eq!(files[2]["ok"], json!(true));
    assert_eq!(files[2]["content"], json!("second file content\n"));

    // 3. Cumulative max_bytes budget truncation & omission without spawning gh once budget hits 0
    let log_before_budget = harness.read_log_lines().len();
    let budget_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                56046,
                "gh_repo_read",
                json!({
                    "repo": "SplitFlow",
                    "paths": ["large1.txt", "large2.txt", "third.txt"],
                    "max_bytes": 1024
                }),
            )
            .await,
        "gh_repo_read(budget)",
    );
    assert_eq!(budget_res["kind"], json!("batch"));
    assert_eq!(budget_res["max_bytes"], json!(1024));
    assert_eq!(budget_res["total_bytes"], json!(1024));
    assert_eq!(budget_res["truncated"], json!(true));

    let bfiles = budget_res["files"].as_array().unwrap();
    assert_eq!(bfiles.len(), 3);
    assert_eq!(bfiles[0]["ok"], json!(true));
    assert_eq!(bfiles[0]["truncated"], json!(false));
    assert_eq!(bfiles[0]["content"].as_str().unwrap().len(), 700);

    assert_eq!(bfiles[1]["ok"], json!(true));
    assert_eq!(bfiles[1]["truncated"], json!(true));
    assert_eq!(bfiles[1]["content"].as_str().unwrap().len(), 324);

    assert_eq!(bfiles[2]["path"], json!("third.txt"));
    assert_eq!(bfiles[2]["ok"], json!(true));
    assert_eq!(bfiles[2]["truncated"], json!(true));
    assert_eq!(bfiles[2]["omitted_due_to_budget"], json!(true));
    assert_eq!(bfiles[2]["content"], json!(""));

    let budget_logs = &harness.read_log_lines()[log_before_budget..];
    assert!(
        !budget_logs.iter().any(|l| l.contains("third.txt")),
        "third.txt must not spawn gh once remaining_budget==0: {budget_logs:?}"
    );

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// TC-56-05: gh_pr_wait_review Blocking Poll, Reviewer Filter & Timeout
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_56_05_gh_pr_wait_review_polling_and_filtering() {
    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn(&harness.gh_bin).await;
    let session_id = server.mcp_initialize().await;

    // 1. Validation failures -> JSON-RPC -32602 with 0 gh invocations
    for (idx, args) in [
        json!({ "repo": "SplitFlow", "pull_number": 38, "wait_seconds": 181 }),
        json!({ "repo": "SplitFlow", "pull_number": 38, "poll_interval_seconds": 0 }),
        json!({ "repo": "SplitFlow", "pull_number": 38, "poll_interval_seconds": 61 }),
    ]
    .into_iter()
    .enumerate()
    {
        let resp = server
            .call_tool(&session_id, 56050 + idx as u64, "gh_pr_wait_review", args)
            .await;
        assert_eq!(
            resp["error"]["code"],
            json!(-32602),
            "invalid gh_pr_wait_review case #{idx} must return -32602, got {resp}"
        );
    }
    assert!(
        harness.read_log_lines().is_empty(),
        "rejected gh_pr_wait_review calls must trigger 0 gh calls, got: {:?}",
        harness.read_log_lines()
    );

    // 2. PR #38: poll 1 returns only id=901, poll 2 adds id=902 from chatgpt-codex-connector[bot]
    let (status_match, match_rpc) = server
        .mcp_rpc(
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 56055,
                "method": "tools/call",
                "params": {
                    "name": "gh_pr_wait_review",
                    "arguments": {
                        "repo": "SplitFlow",
                        "pull_number": 38,
                        "reviewer": "chatgpt-codex-connector",
                        "since_review_id": 901,
                        "wait_seconds": 5,
                        "poll_interval_seconds": 1
                    },
                    "_meta": {
                        "progressToken": "pr-wait-56-05"
                    }
                }
            }),
        )
        .await;
    assert_eq!(status_match, 200);
    let match_res = unwrap_tool_ok_json(&match_rpc, "gh_pr_wait_review(match)");
    assert_eq!(match_res["number"], json!(38));
    assert_eq!(match_res["matched"], json!(true));
    assert_eq!(match_res["timed_out"], json!(false));
    assert_eq!(match_res["pr_closed"], json!(false));
    assert_eq!(match_res["polls_executed"], json!(2));
    assert_eq!(match_res["head_sha"], json!("head-sha-38"));
    let matched_reviews = match_res["matched_reviews"].as_array().unwrap();
    assert_eq!(matched_reviews.len(), 1);
    assert_eq!(matched_reviews[0]["id"], json!(902));
    assert_eq!(
        matched_reviews[0]["user"],
        json!("chatgpt-codex-connector[bot]")
    );

    // 3. PR #39: no matching review arrives within wait_seconds=1 -> timed_out=true
    let timeout_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                56056,
                "gh_pr_wait_review",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 39,
                    "wait_seconds": 1,
                    "poll_interval_seconds": 1
                }),
            )
            .await,
        "gh_pr_wait_review(timeout)",
    );
    assert_eq!(timeout_res["matched"], json!(false));
    assert_eq!(timeout_res["timed_out"], json!(true));
    assert_eq!(timeout_res["pr_closed"], json!(false));
    assert_eq!(timeout_res["polls_executed"], json!(1));

    // 4. PR #40: already closed/merged -> exits immediately with pr_closed=true
    let closed_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                56057,
                "gh_pr_wait_review",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 40,
                    "wait_seconds": 5,
                    "poll_interval_seconds": 1
                }),
            )
            .await,
        "gh_pr_wait_review(closed)",
    );
    assert_eq!(closed_res["matched"], json!(false));
    assert_eq!(closed_res["timed_out"], json!(false));
    assert_eq!(closed_res["pr_closed"], json!(true));
    assert_eq!(closed_res["polls_executed"], json!(1));

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Regression: gh_pr_wait_review Enforces Deadline Before Subsequent Polls (P2)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_56_07_gh_pr_wait_review_enforces_deadline_before_subsequent_poll() {
    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn(&harness.gh_bin).await;
    let session_id = server.mcp_initialize().await;

    let log_before = harness.read_log_lines().len();
    let res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                56070,
                "gh_pr_wait_review",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 39,
                    "wait_seconds": 1,
                    "poll_interval_seconds": 1
                }),
            )
            .await,
        "gh_pr_wait_review(deadline-before-poll2)",
    );

    assert_eq!(res["number"], json!(39));
    assert_eq!(res["head_sha"], json!("head-sha-39"));
    assert_eq!(res["matched"], json!(false));
    assert_eq!(res["timed_out"], json!(true));
    assert_eq!(res["pr_closed"], json!(false));
    assert_eq!(res["polls_executed"], json!(1));

    let added_logs = &harness.read_log_lines()[log_before..];
    assert_eq!(
        added_logs.len(),
        3,
        "must execute exactly 1 poll (3 gh API calls) and no extra poll after deadline, got: {added_logs:?}"
    );

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Regression: gh_pr_wait_review Bounds Subsequent Polls by Remaining Budget (P2)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_56_08_gh_pr_wait_review_bounds_subsequent_poll_by_remaining_budget() {
    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn(&harness.gh_bin).await;
    let session_id = server.mcp_initialize().await;

    // 1. Poll #1 succeeds quickly with an unmatched review; poll #2 sleeps 5s.
    //    With wait_seconds=2 and poll_interval_seconds=1, poll #2 must abort at
    //    the 2s deadline and return last_fetched with timed_out=true.
    let started = Instant::now();
    let res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                56080,
                "gh_pr_wait_review",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 41,
                    "reviewer": "chatgpt-codex-connector",
                    "wait_seconds": 2,
                    "poll_interval_seconds": 1
                }),
            )
            .await,
        "gh_pr_wait_review(remaining-budget-bound)",
    );
    let elapsed = started.elapsed();

    assert_eq!(res["number"], json!(41));
    assert_eq!(res["head_sha"], json!("head-sha-41"));
    assert_eq!(res["matched"], json!(false));
    assert_eq!(res["timed_out"], json!(true));
    assert_eq!(res["pr_closed"], json!(false));
    assert_eq!(res["polls_executed"], json!(1));
    let saved_reviews = res["reviews"].as_array().unwrap();
    assert_eq!(saved_reviews.len(), 1);
    assert_eq!(saved_reviews[0]["id"], json!(941));
    assert!(
        elapsed >= Duration::from_millis(1800) && elapsed < Duration::from_millis(3800),
        "expected gh_pr_wait_review to return near 2s budget instead of blocking 5s+, elapsed={elapsed:?}"
    );

    let logs = harness.read_log_lines();
    let pr41_view_calls = logs
        .iter()
        .filter(|l| l.contains("pulls/41 ") || l.ends_with("pulls/41\t"))
        .count();
    let pr41_reviews_calls = logs
        .iter()
        .filter(|l| l.contains("pulls/41/reviews"))
        .count();
    assert_eq!(
        pr41_view_calls, 2,
        "poll #2 should have attempted pulls/41 once before budget expiry: {logs:?}"
    );
    assert_eq!(
        pr41_reviews_calls, 1,
        "poll #2 must abort after pulls/41 budget expiry without calling pulls/41/reviews: {logs:?}"
    );

    // 2. Real gh non-zero exit error on subsequent poll still propagates (not masked as timed_out).
    let err_resp = server
        .call_tool(
            &session_id,
            56081,
            "gh_pr_wait_review",
            json!({
                "repo": "SplitFlow",
                "pull_number": 42,
                "wait_seconds": 2,
                "poll_interval_seconds": 1
            }),
        )
        .await;
    assert_eq!(
        err_resp["result"]["isError"],
        json!(true),
        "real gh non-zero exit on poll #2 must propagate as tool error, got: {err_resp}"
    );

    server.shutdown().await;

    // 3. When remaining >= self.timeout on a subsequent poll, self.timeout still propagates as an error.
    let harness_timeout = FakeGhHarness::new();
    let server_timeout =
        GhTestServer::spawn_with_gh_timeout(&harness_timeout.gh_bin, Some(Duration::from_secs(1)))
            .await;
    let session_timeout = server_timeout.mcp_initialize().await;

    let timeout_err_resp = server_timeout
        .call_tool(
            &session_timeout,
            56082,
            "gh_pr_wait_review",
            json!({
                "repo": "SplitFlow",
                "pull_number": 41,
                "reviewer": "chatgpt-codex-connector",
                "wait_seconds": 5,
                "poll_interval_seconds": 1
            }),
        )
        .await;
    assert_eq!(
        timeout_err_resp["result"]["isError"],
        json!(true),
        "self.timeout expiration when remaining >= self.timeout must propagate as tool error, got: {timeout_err_resp}"
    );
    let err_text = timeout_err_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        err_text.contains("timed out"),
        "expected gh CLI timeout message, got: {err_text}"
    );

    server_timeout.shutdown().await;
}

// ---------------------------------------------------------------------------
// TC-62-07 (GitHub Control Plane): gh_pr_wait_review Server-Side Inline Wait Clamp
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_62_07_gh_pr_wait_review_clamps_wait_seconds_server_side() {
    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn_with_options(&harness.gh_bin, None, Some(1)).await;
    let session_id = server.mcp_initialize().await;

    let started = Instant::now();
    let res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                62070,
                "gh_pr_wait_review",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 39,
                    "wait_seconds": 120,
                    "poll_interval_seconds": 15
                }),
            )
            .await,
        "gh_pr_wait_review(clamped)",
    );
    let elapsed = started.elapsed();

    assert_eq!(res["timed_out"], json!(true));
    assert_eq!(res["effective_wait_seconds"], json!(1));
    assert_eq!(res["wait_clamped_to_seconds"], json!(1));
    assert!(
        elapsed < Duration::from_millis(2800),
        "clamped gh_pr_wait_review(120 -> 1s) must return quickly, took {elapsed:?}"
    );

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// TC-73-03: Opaque-ID gh_pr_merge One-Step Closeout (Auto Cleanup & Issue Close)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_73_03_opaque_id_pr_merge_auto_worktree_cleanup_and_issue_close() {
    let harness = FakeGhHarness::new();
    let server = GhTestServer::spawn(&harness.gh_bin).await;
    let session_id = server.mcp_initialize().await;

    // 1. Upfront fail-closed validation (JSON-RPC -32602 with 0 gh invocations)
    let log_before_validation = harness.read_log_lines().len();
    let missing_issue_resp = server
        .call_tool(
            &session_id,
            73030,
            "gh_pr_merge",
            json!({
                "repo": "SplitFlow",
                "pull_number": 35,
                "close_issue": true
            }),
        )
        .await;
    assert_eq!(
        missing_issue_resp["error"]["code"],
        json!(-32602),
        "close_issue=true without issue_number must return -32602: {missing_issue_resp}"
    );

    let zero_issue_resp = server
        .call_tool(
            &session_id,
            73031,
            "gh_pr_merge",
            json!({
                "repo": "SplitFlow",
                "pull_number": 35,
                "issue_number": 0
            }),
        )
        .await;
    assert_eq!(
        zero_issue_resp["error"]["code"],
        json!(-32602),
        "issue_number=0 must return -32602: {zero_issue_resp}"
    );
    assert_eq!(
        harness.read_log_lines().len(),
        log_before_validation,
        "fail-closed validation must spawn 0 gh subprocesses"
    );

    // 2. Pure Opaque-ID one-step closeout: prepare worktree first to verify cache eviction
    let _ = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                73032,
                "workspace_prepare",
                json!({
                    "repo": "SplitFlow",
                    "issue_number": 99,
                    "branch": "docs/34-dplan"
                }),
            )
            .await,
        "workspace_prepare",
    );

    let log_before_merge = harness.read_log_lines().len();
    let merge_res = unwrap_tool_ok_json(
        &server
            .call_tool(
                &session_id,
                73033,
                "gh_pr_merge",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 35,
                    "issue_number": 99,
                    "close_issue": true
                }),
            )
            .await,
        "gh_pr_merge(opaque-id-closeout)",
    );

    assert_eq!(merge_res["merged"], json!(true));
    assert_eq!(merge_res["pull_number"], json!(35));
    assert_eq!(merge_res["pr_head_sha"], json!("commit-sha-34"));
    assert_eq!(merge_res["issue_number"], json!(99));
    assert_eq!(merge_res["issue_closed"], json!(true));
    assert_eq!(
        merge_res["workspace_cleanup"]["worktree_removed"],
        json!(true)
    );
    assert!(merge_res.get("workspace_cleanup_error").is_none());

    let merge_logs = &harness.read_log_lines()[log_before_merge..];
    let get_idx = merge_logs
        .iter()
        .position(|l| l.contains("repos/lzh840723/SplitFlow/pulls/35 ") && l.contains("--method GET"))
        .unwrap_or_else(|| panic!("expected pre-merge GET pulls/35 in {merge_logs:?}"));
    let put_idx = merge_logs
        .iter()
        .position(|l| {
            l.contains("repos/lzh840723/SplitFlow/pulls/35/merge")
                && l.contains("--method PUT")
                && l.contains("\"merge_method\":\"squash\"")
        })
        .unwrap_or_else(|| panic!("expected PUT pulls/35/merge in {merge_logs:?}"));
    assert!(
        get_idx < put_idx,
        "GET pulls/35 must execute before PUT pulls/35/merge: {merge_logs:?}"
    );
    assert!(
        merge_logs
            .iter()
            .any(|l| l.contains("git/refs/heads/docs/34-dplan") && l.contains("--method DELETE")),
        "expected automatic DELETE git/refs/heads/docs/34-dplan: {merge_logs:?}"
    );
    assert!(
        merge_logs.iter().any(|l| {
            l.contains("repos/lzh840723/SplitFlow/issues/99")
                && l.contains("--method PATCH")
                && l.contains("\"state\":\"closed\"")
                && l.contains("\"state_reason\":\"completed\"")
        }),
        "expected PATCH issues/99 closed/completed: {merge_logs:?}"
    );

    let cleanup_calls = server.workspace.cleanup_calls.lock().unwrap().clone();
    assert_eq!(
        cleanup_calls,
        vec![RecordedCleanupCall {
            repo: "SplitFlow".to_owned(),
            issue_number: 99,
            sync_main: true,
            verified_merged_head_sha: Some("commit-sha-34".to_owned()),
        }]
    );

    // Verify (SplitFlow, 99) was evicted from GatewayState prepared_worktrees
    let probe_after_evict = server
        .call_tool(
            &session_id,
            73034,
            "run_integration_probe",
            json!({
                "repo": "SplitFlow",
                "issue_number": 99,
                "runtime_kind": "cli"
            }),
        )
        .await;
    assert_eq!(
        probe_after_evict["result"]["isError"],
        json!(true),
        "prepared worktree (SplitFlow, 99) must be evicted after auto-cleanup: {probe_after_evict}"
    );

    server.shutdown().await;

    // 3. SPLITFLOW_AUTO_CLEANUP_ON_MERGE=false disables default remote branch delete & local auto-cleanup
    let server_disabled =
        GhTestServer::spawn_with_full_options(&harness.gh_bin, None, None, Some(false)).await;
    let session_disabled = server_disabled.mcp_initialize().await;

    let log_before_disabled = harness.read_log_lines().len();
    let disabled_merge_res = unwrap_tool_ok_json(
        &server_disabled
            .call_tool(
                &session_disabled,
                73035,
                "gh_pr_merge",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 35,
                    "issue_number": 99
                }),
            )
            .await,
        "gh_pr_merge(auto_cleanup=false)",
    );
    assert_eq!(disabled_merge_res["merged"], json!(true));
    assert!(disabled_merge_res.get("workspace_cleanup").is_none());
    assert!(
        server_disabled
            .workspace
            .cleanup_calls
            .lock()
            .unwrap()
            .is_empty(),
        "auto_cleanup_on_merge=false must skip automatic workspace_cleanup"
    );
    let disabled_logs = &harness.read_log_lines()[log_before_disabled..];
    assert!(
        !disabled_logs
            .iter()
            .any(|l| l.contains("git/refs/heads/") && l.contains("--method DELETE")),
        "auto_cleanup_on_merge=false without delete_branch=true must skip DELETE branch ref: {disabled_logs:?}"
    );

    // Explicit delete_branch=true still deletes remote branch ref when auto_cleanup_on_merge=false
    let log_before_explicit = harness.read_log_lines().len();
    let _ = unwrap_tool_ok_json(
        &server_disabled
            .call_tool(
                &session_disabled,
                73036,
                "gh_pr_merge",
                json!({
                    "repo": "SplitFlow",
                    "pull_number": 35,
                    "issue_number": 99,
                    "delete_branch": true
                }),
            )
            .await,
        "gh_pr_merge(explicit-delete_branch=true)",
    );
    let explicit_logs = &harness.read_log_lines()[log_before_explicit..];
    assert!(
        explicit_logs
            .iter()
            .any(|l| l.contains("git/refs/heads/docs/34-dplan") && l.contains("--method DELETE")),
        "explicit delete_branch=true must still delete remote branch ref: {explicit_logs:?}"
    );
    assert!(
        server_disabled
            .workspace
            .cleanup_calls
            .lock()
            .unwrap()
            .is_empty(),
        "auto_cleanup_on_merge=false must still skip automatic local workspace_cleanup"
    );

    server_disabled.shutdown().await;
}
