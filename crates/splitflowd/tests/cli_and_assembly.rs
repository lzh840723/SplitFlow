use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use clap::Parser;
use reqwest::redirect::Policy;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use splitflow_auth::{GitHubOAuthClient, SplitFlowAuthGuard, SystemClock};
use splitflow_core::{
    CoderEngineKind, CoderTaskSpec, JobSnapshot, JobStatus, SplitFlowError, SplitFlowResult,
    WorktreeContext,
};
use splitflowd::{
    build_auth_config, build_production_adapters, build_production_adapters_with_auth_guard,
    build_router_with_oauth, load_env_file, render_launchd_plist, run_doctor, CheckSeverity,
    CliCommand, DaemonConfig, GatewayState, LaunchdOptions, SplitFlowCli,
};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use url::Url;

const TEST_JWT_SECRET: &str = "0123456789abcdef0123456789abcdef";
const TEST_CLIENT_ID: &str = "gemini-mobile-mcp";
const TEST_REDIRECT_URI: &str = "https://client.example.com/oauth/callback";

const VALID_PNG_BYTES: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
    b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
    0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00,
    0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I',
    b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
];

struct StubGitHubClient {
    login: String,
}

#[async_trait]
impl GitHubOAuthClient for StubGitHubClient {
    async fn exchange_code_for_login(
        &self,
        _github_code: &str,
        _redirect_uri: &str,
    ) -> SplitFlowResult<String> {
        Ok(self.login.clone())
    }
}

struct GitFixture {
    _tmp: TempDir,
    roots_dir: PathBuf,
    state_dir: PathBuf,
    fake_agy: PathBuf,
}

impl GitFixture {
    fn new(agy_script: &str) -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let base = fs::canonicalize(tmp.path()).expect("canonicalize tempdir");
        let origin_dir = base.join("origin");
        let origin_bare = origin_dir.join("DemoRepo.git");
        let roots_dir = base.join("roots");
        let repo_dir = roots_dir.join("DemoRepo");
        let state_dir = base.join("state");
        let bin_dir = base.join("bin");
        let fake_agy = bin_dir.join("agy");

        fs::create_dir_all(&origin_dir).unwrap();
        fs::create_dir_all(&roots_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        git_ok(
            &origin_dir,
            &["init", "--bare", "--initial-branch=main", "DemoRepo.git"],
        );
        git_ok(
            &roots_dir,
            &[
                "clone",
                origin_bare.to_str().unwrap(),
                repo_dir.to_str().unwrap(),
            ],
        );
        git_ok(&repo_dir, &["config", "user.email", "test@splitflow.local"]);
        git_ok(&repo_dir, &["config", "user.name", "SplitFlow Test"]);
        git_ok(&repo_dir, &["checkout", "-B", "main"]);
        fs::create_dir_all(repo_dir.join("docs/design/issue-16")).unwrap();
        fs::write(repo_dir.join("README.md"), "# DemoRepo\n").unwrap();
        fs::write(
            repo_dir.join("docs/design/issue-16/design.md"),
            "# Frozen Spec for Issue #16\n",
        )
        .unwrap();
        fs::create_dir_all(repo_dir.join("src")).unwrap();
        fs::write(repo_dir.join("src/app.txt"), "initial\n").unwrap();
        git_ok(&repo_dir, &["add", "."]);
        git_ok(&repo_dir, &["commit", "-m", "initial commit"]);
        git_ok(&repo_dir, &["push", "-u", "origin", "main"]);
        git_ok(&origin_bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git_ok(&repo_dir, &["remote", "set-head", "origin", "main"]);

        fs::write(&fake_agy, agy_script).unwrap();
        fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

        Self {
            _tmp: tmp,
            roots_dir,
            state_dir,
            fake_agy,
        }
    }

    fn base_env(&self, public_base_url: &str) -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert("SPLITFLOW_HOST".into(), "127.0.0.1".into());
        env.insert("SPLITFLOW_PORT".into(), "8765".into());
        env.insert("SPLITFLOW_MCP_PATH".into(), "/mcp".into());
        env.insert(
            "SPLITFLOW_STATE_DIR".into(),
            self.state_dir.display().to_string(),
        );
        env.insert("SPLITFLOW_INGRESS_MODE".into(), "local".into());
        env.insert("SPLITFLOW_PUBLIC_BASE_URL".into(), public_base_url.into());
        env.insert("SPLITFLOW_AUTH_PROVIDER".into(), "github_oauth".into());
        env.insert("GITHUB_OAUTH_CLIENT_ID".into(), "gh-client-16".into());
        env.insert(
            "GITHUB_OAUTH_CLIENT_SECRET".into(),
            "gh-secret-16".into(),
        );
        env.insert("SPLITFLOW_ALLOWED_GITHUB_USERS".into(), "lzh840723".into());
        env.insert(
            "SPLITFLOW_ALLOWED_REDIRECT_URIS".into(),
            TEST_REDIRECT_URI.into(),
        );
        env.insert("SPLITFLOW_ALLOWED_CLIENT_IDS".into(), TEST_CLIENT_ID.into());
        env.insert("SPLITFLOW_JWT_SIGNING_SECRET".into(), TEST_JWT_SECRET.into());
        env.insert(
            "SPLITFLOW_REPO_ROOTS".into(),
            self.roots_dir.display().to_string(),
        );
        env.insert("SPLITFLOW_CODER_ENGINE".into(), "agy".into());
        env.insert(
            "SPLITFLOW_AGY_BIN".into(),
            self.fake_agy.display().to_string(),
        );
        env.insert("SPLITFLOW_REQUIRE_FROZEN_SPEC".into(), "true".into());
        env.insert("SPLITFLOW_NOTIFY_PROVIDER".into(), "none".into());
        env
    }
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = StdCommand::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn pkce_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn extract_hidden_input(html: &str, name: &str) -> String {
    let needle = format!(r#"name="{name}" value=""#);
    let start = html
        .find(&needle)
        .unwrap_or_else(|| panic!("missing hidden input '{name}' in HTML:\n{html}"))
        + needle.len();
    let rest = &html[start..];
    let end = rest.find('"').expect("closing quote for hidden input");
    rest[..end].to_owned()
}

fn extract_query_param(url_str: &str, key: &str) -> Option<String> {
    let parsed = Url::parse(url_str).ok()?;
    parsed
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn parse_sse_or_json(body: &str) -> Value {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        return v;
    }
    for line in body.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            let trimmed = data.trim();
            if !trimmed.is_empty() {
                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                    return v;
                }
            }
        }
    }
    panic!("response was neither JSON nor SSE data payload:\n{body}");
}

#[cfg(target_os = "macos")]
fn is_pid_reaped_or_zombie(pid: i32) -> bool {
    const KINFO_PROC_SIZE: usize = 648;
    const KINFO_PROC_P_STAT_OFFSET: usize = 36;
    const SZOMB: u8 = 5;

    let rc = unsafe { libc::kill(pid, 0) };
    if rc != 0 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut buf = [0u8; KINFO_PROC_SIZE];
    let mut size = KINFO_PROC_SIZE;
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < KINFO_PROC_SIZE {
        return true;
    }
    buf[KINFO_PROC_P_STAT_OFFSET] == SZOMB
}

#[cfg(not(target_os = "macos"))]
fn is_pid_reaped_or_zombie(pid: i32) -> bool {
    let rc = unsafe { libc::kill(pid, 0) };
    rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// TC-01: `clap` CLI subcommand parsing & explicit `--env-file` fail-closed loading.
#[test]
fn tc01_cli_parsing_and_env_file_fail_closed() {
    let bare = SplitFlowCli::try_parse_from(["splitflowd"]).expect("bare splitflowd parses");
    assert_eq!(
        bare.resolved_command(),
        CliCommand::Serve { env_file: None }
    );

    let serve =
        SplitFlowCli::try_parse_from(["splitflowd", "serve", "--env-file", "/tmp/a.env"])
            .expect("serve parses");
    assert_eq!(
        serve.resolved_command(),
        CliCommand::Serve {
            env_file: Some(PathBuf::from("/tmp/a.env"))
        }
    );

    let doctor =
        SplitFlowCli::try_parse_from(["splitflowd", "doctor", "--json", "--offline"])
            .expect("doctor parses");
    assert_eq!(
        doctor.resolved_command(),
        CliCommand::Doctor {
            env_file: None,
            json: true,
            offline: true,
        }
    );

    let launchd = SplitFlowCli::try_parse_from(["splitflowd", "print-launchd", "--caffeinate"])
        .expect("print-launchd parses");
    assert_eq!(
        launchd.resolved_command(),
        CliCommand::PrintLaunchd {
            bin_path: None,
            working_dir: None,
            env_file: None,
            log_dir: None,
            caffeinate: true,
            output: None,
        }
    );

    let missing_err = load_env_file(Some(Path::new("/nonexistent/splitflow-missing-16.env")))
        .expect_err("missing explicit --env-file must fail closed");
    assert!(matches!(missing_err, SplitFlowError::ContractViolation(_)));
}

/// TC-02: Full Real-Adapter Assembly E2E: `/healthz` -> OAuth 2.1 PKCE S256 HTTP flow ->
/// authenticated MCP `initialize` -> `workspace_prepare` -> `dispatch_coder_job` -> `poll_job`.
#[tokio::test]
async fn tc02_full_real_adapter_assembly_oauth_and_mcp_e2e() {
    let agy_script = r#"#!/bin/sh
set -eu
if [ "${1:-}" = "usage" ]; then exit 1; fi
echo '{"type":"progress","msg":"editing allowed file"}'
echo "updated by fake agy" >> src/app.txt
exit 0
"#;
    let fixture = GitFixture::new(agy_script);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://127.0.0.1:{}", addr.port());

    let env = fixture.base_env(&base_url);
    let config = DaemonConfig::from_lookup(|k| env.get(k).cloned()).expect("valid config");
    let auth_cfg = build_auth_config(&config).expect("valid auth config");
    let auth_guard = Arc::new(
        SplitFlowAuthGuard::with_clock_and_github(
            auth_cfg,
            Arc::new(SystemClock),
            Some(Arc::new(StubGitHubClient {
                login: "lzh840723".into(),
            })),
        )
        .expect("build auth guard"),
    );

    let (adapters, oauth_guard) =
        build_production_adapters_with_auth_guard(&config, auth_guard).expect("assemble adapters");
    let state = Arc::new(GatewayState::new(config, adapters));
    let cancel = CancellationToken::new();
    let router = build_router_with_oauth(Arc::clone(&state), oauth_guard, cancel.clone());

    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();

    // 1. /healthz and RFC 8414 metadata
    let health = client.get(format!("{base_url}/healthz")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    let health_json: Value = health.json().await.unwrap();
    assert_eq!(health_json["status"], "ok");

    let asm = client
        .get(format!("{base_url}/.well-known/oauth-authorization-server"))
        .send()
        .await
        .unwrap();
    assert_eq!(asm.status(), 200);
    let asm_json: Value = asm.json().await.unwrap();
    assert_eq!(
        asm_json["authorization_endpoint"],
        format!("{base_url}/oauth/authorize")
    );
    assert_eq!(asm_json["token_endpoint"], format!("{base_url}/oauth/token"));

    // 2. Full HTTP OAuth 2.1 + PKCE S256 flow
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let challenge = pkce_s256(verifier);

    let auth_get = client
        .get(format!("{base_url}/oauth/authorize"))
        .query(&[
            ("response_type", "code"),
            ("client_id", TEST_CLIENT_ID),
            ("redirect_uri", TEST_REDIRECT_URI),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("state", "mobile-state-16"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(auth_get.status(), 200);
    assert!(auth_get.headers().contains_key("content-security-policy"));
    assert_eq!(
        auth_get
            .headers()
            .get("x-frame-options")
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    let set_cookie = auth_get
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .expect("set-cookie present")
        .to_owned();
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    let cookie_pair = set_cookie.split(';').next().unwrap().to_owned();
    let html = auth_get.text().await.unwrap();
    let consent_token = extract_hidden_input(&html, "consent_token");
    let csrf_nonce = extract_hidden_input(&html, "csrf_nonce");

    let approve_resp = client
        .post(format!("{base_url}/oauth/authorize"))
        .header("Cookie", &cookie_pair)
        .form(&[
            ("consent_token", consent_token.as_str()),
            ("csrf_nonce", csrf_nonce.as_str()),
            ("decision", "approve"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(approve_resp.status(), 303);
    let gh_location = approve_resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .expect("github redirect location");
    let upstream_state =
        extract_query_param(gh_location, "state").expect("upstream state in github redirect");

    let cb_resp = client
        .get(format!("{base_url}/oauth/callback"))
        .header("Cookie", &cookie_pair)
        .query(&[("code", "gh-temp-code-16"), ("state", &upstream_state)])
        .send()
        .await
        .unwrap();
    assert_eq!(cb_resp.status(), 302);
    let client_redirect = cb_resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .expect("downstream redirect location");
    let mcp_code = extract_query_param(client_redirect, "code").expect("mcp code issued");

    let token_resp = client
        .post(format!("{base_url}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", mcp_code.as_str()),
            ("client_id", TEST_CLIENT_ID),
            ("redirect_uri", TEST_REDIRECT_URI),
            ("code_verifier", verifier),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(token_resp.status(), 200);
    assert_eq!(
        token_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let token_json: Value = token_resp.json().await.unwrap();
    let bearer_jwt = token_json["access_token"]
        .as_str()
        .expect("access_token returned")
        .to_owned();

    // 3. Authenticated RMCP initialize -> workspace_prepare -> dispatch_coder_job -> poll_job
    let init_resp = client
        .post(format!("{base_url}/mcp"))
        .header("Authorization", format!("Bearer {bearer_jwt}"))
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "splitflow-test", "version": "1.0.0" }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(init_resp.status(), 200);
    assert!(
        init_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .starts_with("application/json"),
        "default stateless MCP mode should respond with application/json"
    );
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);

    let mut initialized_req = client
        .post(format!("{base_url}/mcp"))
        .header("Authorization", format!("Bearer {bearer_jwt}"))
        .header("Accept", "application/json, text/event-stream");
    if let Some(ref sid) = session_id {
        initialized_req = initialized_req.header("Mcp-Session-Id", sid);
    }
    let initialized_resp = initialized_req
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .send()
        .await
        .unwrap();
    assert!(initialized_resp.status().is_success());

    // workspace_prepare
    let mut prep_req = client
        .post(format!("{base_url}/mcp"))
        .header("Authorization", format!("Bearer {bearer_jwt}"))
        .header("Accept", "application/json, text/event-stream");
    if let Some(ref sid) = session_id {
        prep_req = prep_req.header("Mcp-Session-Id", sid);
    }
    let prep_resp = prep_req
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "workspace_prepare",
                "arguments": {
                    "repo": "DemoRepo",
                    "issue_number": 16,
                    "branch": "feat/16-e2e",
                    "install_deps": false
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(prep_resp.status(), 200);
    let prep_json = parse_sse_or_json(&prep_resp.text().await.unwrap());
    assert!(
        prep_json.get("error").is_none() && prep_json["result"]["isError"] != json!(true),
        "workspace_prepare failed: {prep_json}"
    );
    assert!(fixture.roots_dir.join("DemoRepo-wt-16").is_dir());

    // dispatch_coder_job
    let mut dispatch_req = client
        .post(format!("{base_url}/mcp"))
        .header("Authorization", format!("Bearer {bearer_jwt}"))
        .header("Accept", "application/json, text/event-stream");
    if let Some(ref sid) = session_id {
        dispatch_req = dispatch_req.header("Mcp-Session-Id", sid);
    }
    let dispatch_resp = dispatch_req
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "dispatch_coder_job",
                "arguments": {
                    "repo": "DemoRepo",
                    "issue_number": 16,
                    "engine": "agy",
                    "spec_path": "docs/design/issue-16/design.md",
                    "allowed_paths": ["src/app.txt"],
                    "instruction": "Append test line to src/app.txt"
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dispatch_resp.status(), 200);
    let dispatch_json = parse_sse_or_json(&dispatch_resp.text().await.unwrap());
    let dispatch_text = dispatch_json["result"]["content"][0]["text"]
        .as_str()
        .expect("dispatch tool content text");
    let dispatch_payload: Value = serde_json::from_str(dispatch_text).unwrap();
    let job_id = dispatch_payload["job_id"]
        .as_str()
        .expect("job_id returned")
        .to_owned();

    // Verify per-channel coder state directory isolation
    assert!(fixture.state_dir.join("coder").join(&job_id).is_dir());
    assert!(!fixture.state_dir.join("cdp").join(&job_id).exists());

    // Poll until terminal Succeeded
    let deadline = Instant::now() + Duration::from_secs(10);
    let final_snap: Value = loop {
        let mut poll_req = client
            .post(format!("{base_url}/mcp"))
            .header("Authorization", format!("Bearer {bearer_jwt}"))
            .header("Accept", "application/json, text/event-stream");
        if let Some(ref sid) = session_id {
            poll_req = poll_req.header("Mcp-Session-Id", sid);
        }
        let poll_resp = poll_req
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": { "job_id": job_id, "tail_lines": 50 }
                }
            }))
            .send()
            .await
            .unwrap();
        let poll_json = parse_sse_or_json(&poll_resp.text().await.unwrap());
        let text = poll_json["result"]["content"][0]["text"].as_str().unwrap();
        let snap: Value = serde_json::from_str(text).unwrap();
        if snap["status"] == "SUCCEEDED" || snap["status"] == "FAILED" {
            break snap;
        }
        assert!(Instant::now() < deadline, "timed out waiting for coder job: {snap}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    assert_eq!(final_snap["status"], "SUCCEEDED", "snap: {final_snap}");
    let modified = final_snap["modified_files"].as_array().unwrap();
    assert!(modified.iter().any(|v| v == "src/app.txt"), "modified: {modified:?}");

    cancel.cancel();
    server.abort();
}

/// TC-03: OAuth HTTP XSS escaping, missing session cookie / CSRF defense, and invalid_grant handling.
#[tokio::test]
async fn tc03_oauth_http_xss_cookie_and_invalid_grant_defense() {
    let fixture = GitFixture::new("#!/bin/sh\nexit 0\n");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://127.0.0.1:{}", addr.port());

    let xss_client_id = r#"bad"<script>alert(1)</script>"#;
    let mut env = fixture.base_env(&base_url);
    env.insert("SPLITFLOW_ALLOWED_CLIENT_IDS".into(), xss_client_id.into());
    let config = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let auth_cfg = build_auth_config(&config).unwrap();
    let auth_guard = Arc::new(
        SplitFlowAuthGuard::with_clock_and_github(
            auth_cfg,
            Arc::new(SystemClock),
            Some(Arc::new(StubGitHubClient {
                login: "lzh840723".into(),
            })),
        )
        .unwrap(),
    );

    let (adapters, oauth_guard) =
        build_production_adapters_with_auth_guard(&config, auth_guard).unwrap();
    let state = Arc::new(GatewayState::new(config, adapters));
    let cancel = CancellationToken::new();
    let router = build_router_with_oauth(state, oauth_guard, cancel.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .unwrap();

    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let challenge = pkce_s256(verifier);

    // (a) XSS escaping + CSP header on GET /oauth/authorize
    let get_resp = client
        .get(format!("{base_url}/oauth/authorize"))
        .query(&[
            ("response_type", "code"),
            ("client_id", xss_client_id),
            ("redirect_uri", TEST_REDIRECT_URI),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), 200);
    let csp = get_resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .expect("content-security-policy header present");
    assert!(csp.contains("default-src 'none'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    assert!(
        !csp.contains("form-action"),
        "CSP must not set form-action or browsers block multi-hop OAuth redirects: {csp}"
    );
    let set_cookie = get_resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_owned();
    let cookie_pair = set_cookie.split(';').next().unwrap().to_owned();
    let html = get_resp.text().await.unwrap();
    assert!(!html.contains("<script>"), "raw <script> leaked: {html}");
    assert!(html.contains("&lt;script&gt;"));

    let consent_token = extract_hidden_input(&html, "consent_token");
    let csrf_nonce = extract_hidden_input(&html, "csrf_nonce");

    // (b) Missing session cookie on POST /oauth/authorize -> 401
    let no_cookie_post = client
        .post(format!("{base_url}/oauth/authorize"))
        .form(&[
            ("consent_token", consent_token.as_str()),
            ("csrf_nonce", csrf_nonce.as_str()),
            ("decision", "approve"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(no_cookie_post.status(), 401);

    // Missing session cookie on GET /oauth/callback -> 401
    let no_cookie_cb = client
        .get(format!("{base_url}/oauth/callback"))
        .query(&[("code", "abc"), ("state", "def")])
        .send()
        .await
        .unwrap();
    assert_eq!(no_cookie_cb.status(), 401);

    // Complete consent + callback legitimately, then submit wrong PKCE verifier to /oauth/token
    let approve = client
        .post(format!("{base_url}/oauth/authorize"))
        .header("Cookie", &cookie_pair)
        .form(&[
            ("consent_token", consent_token.as_str()),
            ("csrf_nonce", csrf_nonce.as_str()),
            ("decision", "approve"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(approve.status(), 303);
    let upstream_state =
        extract_query_param(approve.headers().get("location").unwrap().to_str().unwrap(), "state")
            .unwrap();

    let cb = client
        .get(format!("{base_url}/oauth/callback"))
        .header("Cookie", &cookie_pair)
        .query(&[("code", "gh-code"), ("state", &upstream_state)])
        .send()
        .await
        .unwrap();
    assert_eq!(cb.status(), 302);
    let mcp_code =
        extract_query_param(cb.headers().get("location").unwrap().to_str().unwrap(), "code")
            .unwrap();

    // (c) Wrong PKCE code_verifier -> 400 invalid_grant with Cache-Control: no-store
    let bad_token = client
        .post(format!("{base_url}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", mcp_code.as_str()),
            ("client_id", xss_client_id),
            ("redirect_uri", TEST_REDIRECT_URI),
            ("code_verifier", "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXl"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(bad_token.status(), 400);
    assert_eq!(
        bad_token
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let bad_json: Value = bad_token.json().await.unwrap();
    assert_eq!(bad_json["error"], "invalid_grant");

    cancel.cancel();
    server.abort();
}

/// TC-04: `CompositeJobSupervisor` per-channel isolation, live coder `stop_job` kill,
/// `CompositeShutdownHook` reclamation, and post-restart stale `RUNNING` reconciliation.
#[tokio::test]
async fn tc04_composite_supervisor_ownership_stop_shutdown_and_stale_reconciliation() {
    let witness_tmp = TempDir::new().unwrap();
    let witness1 = witness_tmp.path().join("gpid1.txt");
    let witness2 = witness_tmp.path().join("gpid2.txt");

    let agy_script = format!(
        r#"#!/bin/sh
if [ "${{1:-}}" = "usage" ]; then exit 1; fi
sleep 60 &
GPID=$!
if [ ! -f "{w1}" ]; then
  echo "$GPID" > "{w1}"
else
  echo "$GPID" > "{w2}"
fi
wait "$GPID"
"#,
        w1 = witness1.display(),
        w2 = witness2.display()
    );
    let fixture = GitFixture::new(&agy_script);
    let env = fixture.base_env("http://127.0.0.1:8765");
    let config = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let auth_cfg = build_auth_config(&config).unwrap();
    let auth_guard = Arc::new(
        SplitFlowAuthGuard::with_clock_and_github(
            auth_cfg,
            Arc::new(SystemClock),
            Some(Arc::new(StubGitHubClient {
                login: "lzh840723".into(),
            })),
        )
        .unwrap(),
    );

    let (adapters, _) =
        build_production_adapters_with_auth_guard(&config, Arc::clone(&auth_guard)).unwrap();

    // 1. Verify isolated 0o700 per-channel state subdirectories (including `qa`)
    for sub in ["coder", "cdp", "gui", "qa"] {
        let dir = fixture.state_dir.join(sub);
        assert!(dir.is_dir(), "missing channel dir {sub}");
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "channel dir {sub} mode must be 0o700");
    }

    // Prepare real isolated worktree
    let wt: WorktreeContext = adapters
        .workspace_manager
        .prepare("DemoRepo", 16, "feat/16-tc04", false)
        .await
        .expect("prepare worktree");

    let agy_adapter = adapters
        .coder_engine(CoderEngineKind::Agy)
        .expect("agy engine registered");

    let spec = CoderTaskSpec {
        worktree: wt.clone(),
        engine: CoderEngineKind::Agy,
        spec_path: "docs/design/issue-16/design.md".into(),
        allowed_paths: vec!["src/app.txt".into()],
        instruction: "Run long-lived process for stop_job verification".into(),
        test_commands: vec![vec!["true".into()]],
        model_hint: None,
        effort_hint: None,
        max_runtime_seconds: 60,
    };

    // 2a. Dispatch live coder job #1 and stop via CompositeJobSupervisor::stop
    let job1 = agy_adapter.dispatch_coding(spec.clone()).await.unwrap();
    let gpid1 = wait_for_pid_file(&witness1, Duration::from_secs(5)).await;
    let stopped1 = adapters
        .job_supervisor
        .stop(&job1, "stop_live_coder")
        .await
        .expect("stop live coder job");
    assert_eq!(stopped1.status, JobStatus::Stopped);
    wait_until_reaped(gpid1, Duration::from_secs(5)).await;

    // 2b. Dispatch live coder job #2 and reclaim via CompositeShutdownHook
    let _job2 = agy_adapter.dispatch_coding(spec).await.unwrap();
    let gpid2 = wait_for_pid_file(&witness2, Duration::from_secs(5)).await;
    adapters
        .shutdown_hook
        .as_ref()
        .expect("shutdown_hook wired")
        .on_shutdown()
        .await
        .expect("shutdown hook succeeds");
    wait_until_reaped(gpid2, Duration::from_secs(5)).await;

    // 3. Seed orphaned RUNNING snapshots in coder/, cdp/, gui/, and qa/ and poll via a fresh CompositeJobSupervisor
    seed_running_snapshot(&fixture.state_dir.join("coder"), "job-stale-c", "coder");
    seed_running_snapshot(&fixture.state_dir.join("cdp"), "job-stale-p", "verifier_cdp");
    seed_running_snapshot(&fixture.state_dir.join("gui"), "job-stale-g", "verifier_macos_gui");
    seed_running_snapshot(&fixture.state_dir.join("qa"), "job-stale-q", "verifier_agy_qa");

    let (fresh_adapters, _) =
        build_production_adapters_with_auth_guard(&config, auth_guard).unwrap();

    for stale_id in ["job-stale-c", "job-stale-p", "job-stale-g", "job-stale-q"] {
        let rec = fresh_adapters
            .job_supervisor
            .poll(stale_id, 20)
            .await
            .unwrap_or_else(|e| panic!("poll stale job {stale_id} failed: {e}"));
        assert_eq!(rec.status, JobStatus::Failed, "stale_id={stale_id}");
        assert_eq!(
            rec.metadata.get("reconciled_after_restart"),
            Some(&json!(true)),
            "stale_id={stale_id}"
        );
    }
}

/// TC-05: `splitflowd doctor` diagnostic matrix, secret redaction, and optional tunnel warnings.
#[tokio::test]
async fn tc05_doctor_diagnostics_and_secret_redaction() {
    let fixture = GitFixture::new("#!/bin/sh\nexit 0\n");

    // (a) Valid local config -> overall_ok == true
    let valid_env = fixture.base_env("http://127.0.0.1:8765");
    let valid_cfg = DaemonConfig::from_lookup(|k| valid_env.get(k).cloned()).unwrap();
    let ok_report = run_doctor(&valid_cfg, true).await;
    assert!(
        ok_report.overall_ok(),
        "expected doctor OK, got:\n{}",
        ok_report.render_human()
    );

    // (b) Missing repo root + missing agy_bin + short JWT secret -> Fail & zero secret leakage
    let mut bad_env = fixture.base_env("http://127.0.0.1:8765");
    bad_env.insert(
        "SPLITFLOW_REPO_ROOTS".into(),
        "/nonexistent/splitflow-missing-root".into(),
    );
    bad_env.insert("SPLITFLOW_AGY_BIN".into(), "/nonexistent/missing-agy".into());
    bad_env.insert(
        "SPLITFLOW_JWT_SIGNING_SECRET".into(),
        "SUPER_SECRET_SHORT_VAL".into(),
    );
    let bad_cfg = DaemonConfig::from_lookup(|k| bad_env.get(k).cloned()).unwrap();
    let bad_report = run_doctor(&bad_cfg, true).await;
    assert!(!bad_report.overall_ok());

    let failing: Vec<&str> = bad_report
        .checks
        .iter()
        .filter(|c| c.severity == CheckSeverity::Fail)
        .map(|c| c.name.as_str())
        .collect();
    assert!(failing.contains(&"workspace_and_state_dirs"), "{failing:?}");
    assert!(failing.contains(&"local_toolchains"), "{failing:?}");
    assert!(failing.contains(&"oauth_and_public_endpoint"), "{failing:?}");

    let human = bad_report.render_human();
    let json_out = bad_report.render_json().unwrap();
    assert!(!human.contains("SUPER_SECRET_SHORT_VAL"));
    assert!(!json_out.contains("SUPER_SECRET_SHORT_VAL"));
    assert!(!human.contains("gh-secret-16"));
    assert!(!json_out.contains("gh-secret-16"));

    // (c) Public Tailscale mode offline: missing optional tailscale CLI produces at most Warn, never Fail
    let mut ts_env = fixture.base_env("https://mac-mini.tail99.ts.net");
    ts_env.insert("SPLITFLOW_INGRESS_MODE".into(), "tailscale".into());
    let ts_cfg = DaemonConfig::from_lookup(|k| ts_env.get(k).cloned()).unwrap();
    let ts_report = run_doctor(&ts_cfg, true).await;
    assert!(
        ts_report.overall_ok(),
        "tailscale offline doctor should pass (Warn allowed), got:\n{}",
        ts_report.render_human()
    );
}

/// TC-34-08: `splitflowd doctor` validates `SPLITFLOW_GH_BIN` when built-in GitHub tools are enabled.
#[tokio::test]
async fn tc_34_08_doctor_validates_gh_bin_when_builtin_github_tools_enabled() {
    let fixture = GitFixture::new("#!/bin/sh\nexit 0\n");

    // (a) Missing /nonexistent/gh -> local_toolchains Fail mentioning gh
    let mut missing_gh_env = fixture.base_env("http://127.0.0.1:8765");
    missing_gh_env.insert("SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS".into(), "true".into());
    missing_gh_env.insert("SPLITFLOW_GH_BIN".into(), "/nonexistent/gh".into());
    let missing_cfg = DaemonConfig::from_lookup(|k| missing_gh_env.get(k).cloned()).unwrap();
    let missing_report = run_doctor(&missing_cfg, true).await;
    let missing_toolchains = missing_report
        .checks
        .iter()
        .find(|c| c.name == "local_toolchains")
        .expect("local_toolchains check present");
    assert_eq!(missing_toolchains.severity, CheckSeverity::Fail);
    assert!(
        missing_toolchains.detail.contains("gh"),
        "expected failure detail to mention gh, got: {}",
        missing_toolchains.detail
    );

    // (b) Executable fake gh script -> local_toolchains != Fail and summary contains "gh("
    let fake_gh_dir = TempDir::new().unwrap();
    let fake_gh = fake_gh_dir.path().join("gh");
    fs::write(&fake_gh, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_gh, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ok_gh_env = fixture.base_env("http://127.0.0.1:8765");
    ok_gh_env.insert("SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS".into(), "true".into());
    ok_gh_env.insert("SPLITFLOW_GH_BIN".into(), fake_gh.display().to_string());
    let ok_cfg = DaemonConfig::from_lookup(|k| ok_gh_env.get(k).cloned()).unwrap();
    let ok_report = run_doctor(&ok_cfg, true).await;
    let ok_toolchains = ok_report
        .checks
        .iter()
        .find(|c| c.name == "local_toolchains")
        .expect("local_toolchains check present");
    assert_ne!(
        ok_toolchains.severity,
        CheckSeverity::Fail,
        "expected local_toolchains not to fail: {ok_toolchains:?}"
    );
    assert!(
        ok_toolchains.summary.contains("gh("),
        "expected local_toolchains summary to include 'gh(', got: {}",
        ok_toolchains.summary
    );
}

/// TC-06: `print-launchd` XML escaping, `--caffeinate` wrapper, and relative-path rejection.
#[test]
fn tc06_print_launchd_xml_escaping_caffeinate_and_relative_rejection() {
    let opts = LaunchdOptions {
        bin_path: PathBuf::from("/opt/split & flow/bin/splitflowd"),
        working_dir: PathBuf::from("/Users/dev/O'Reilly <Lab>"),
        env_file: Some(PathBuf::from("/Users/dev/config & \"env\"/.env")),
        log_dir: PathBuf::from("/Users/dev/Library/Logs/splitflow"),
        caffeinate: false,
        home_dir: Some(PathBuf::from("/Users/dev")),
    };
    let plist = render_launchd_plist(&opts).expect("render plist");
    assert!(plist.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(plist.contains("<!DOCTYPE plist PUBLIC"));
    assert!(plist.contains("<string>com.splitflow.daemon</string>"));
    assert!(plist.contains("<string>/opt/split &amp; flow/bin/splitflowd</string>"));
    assert!(plist.contains("<string>/Users/dev/O&apos;Reilly &lt;Lab&gt;</string>"));
    assert!(plist.contains("<string>/Users/dev/config &amp; &quot;env&quot;/.env</string>"));
    assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
    assert!(plist.contains("<key>KeepAlive</key>\n    <true/>"));
    assert!(plist.contains("<key>PATH</key>"));
    assert!(plist.contains(
        "<key>PATH</key>\n        <string>/Users/dev/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>"
    ));
    assert!(!plist.contains("/usr/bin/caffeinate"));

    let mut no_home_opts = opts.clone();
    no_home_opts.home_dir = None;
    let no_home_plist =
        render_launchd_plist(&no_home_opts).expect("render plist without home_dir");
    assert!(no_home_plist.contains(
        "<key>PATH</key>\n        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>"
    ));
    assert!(!no_home_plist.contains(".cargo/bin"));

    let mut caff_opts = opts.clone();
    caff_opts.caffeinate = true;
    let caff_plist = render_launchd_plist(&caff_opts).expect("render caffeinate plist");
    assert!(caff_plist.contains(
        "<string>/usr/bin/caffeinate</string>\n        <string>-s</string>\n        <string>/opt/split &amp; flow/bin/splitflowd</string>"
    ));

    let rel_opts = LaunchdOptions {
        bin_path: PathBuf::from("./splitflowd"),
        ..opts
    };
    let err = render_launchd_plist(&rel_opts).expect_err("relative bin_path must fail closed");
    assert!(matches!(err, SplitFlowError::ContractViolation(_)));
}

/// TC-07: Static `deploy/` artifacts loopback-only and shell syntax audit.
#[test]
fn tc07_static_deploy_artifacts_loopback_and_syntax_audit() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().unwrap().parent().unwrap();

    let plist_example = repo_root.join("deploy/launchd/com.splitflow.daemon.plist.example");
    let funnel_script = repo_root.join("deploy/tunnels/tailscale-funnel.sh");
    let cf_config = repo_root.join("deploy/tunnels/cloudflared-config.yml.example");
    let deploy_readme = repo_root.join("deploy/README.md");

    for path in [&plist_example, &funnel_script, &cf_config, &deploy_readme] {
        let content = fs::read_to_string(path)
            .unwrap_or_else(|err| panic!("missing deploy artifact '{}': {err}", path.display()));
        assert!(!content.trim().is_empty(), "empty file '{}'", path.display());
    }

    // Syntax check tailscale-funnel.sh with `bash -n`
    let syntax = StdCommand::new("bash")
        .arg("-n")
        .arg(&funnel_script)
        .output()
        .expect("run bash -n");
    assert!(
        syntax.status.success(),
        "bash -n failed: {}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    let funnel_body = fs::read_to_string(&funnel_script).unwrap();
    assert!(funnel_body.contains("127.0.0.1"));
    assert!(funnel_body.contains("tailscale funnel --bg"));
    assert!(!funnel_body.contains("0.0.0.0"));

    let cf_body = fs::read_to_string(&cf_config).unwrap();
    assert!(cf_body.contains("http://127.0.0.1:8765"));
    assert!(cf_body.contains("http_status:404"));
    assert!(!cf_body.contains("0.0.0.0"));
}

/// TC-62-06: Real-adapter `dispatch_agy_qa` zero-ceremony auto-worktree (`DemoRepo-wt-999999`),
/// `--dangerously-skip-permissions` + `--disable-slash-commands` + `--add-dir` flags,
/// structured `qa-report.json` ingestion, read-only source purity audit, and `poll_job(include_screenshots=true)`
/// PNG `ImageContent` delivery.
#[tokio::test]
async fn tc_62_06_full_real_adapter_dispatch_agy_qa_zero_ceremony_and_screenshots_e2e() {
    let png_tmp = TempDir::new().unwrap();
    let png_src = png_tmp.path().join("template.png");
    fs::write(&png_src, VALID_PNG_BYTES).unwrap();

    let agy_script = format!(
        r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "usage" ]; then
  cat <<'USAGE_EOF'
[{{"group_name":"Claude and GPT models","buckets":[{{"quota_id":"3p-weekly","remaining_fraction":0,"reset_time":"2099-01-01T00:00:00Z"}}]}},{{"group_name":"Gemini Models","buckets":[{{"quota_id":"gemini-weekly","remaining_fraction":0.75,"reset_time":"2099-01-01T00:00:00Z"}}]}}]
USAGE_EOF
  exit 0
fi
case "$*" in
  *--dangerously-skip-permissions*) ;;
  *) echo "missing --dangerously-skip-permissions" >&2; exit 2 ;;
esac
case "$*" in
  *--disable-slash-commands*) ;;
  *) echo "missing --disable-slash-commands" >&2; exit 2 ;;
esac
case "$*" in
  *--add-dir*) ;;
  *) echo "missing --add-dir" >&2; exit 2 ;;
esac
HEAD_SHA=$(git rev-parse HEAD)
echo '{{"type":"functionCall","name":"launch_live_app"}}'
cp "{png}" "$SPLITFLOW_QA_SCREENSHOT_DIR/01-live.png"
cat <<REPORT_EOF > "$SPLITFLOW_QA_REPORT_PATH"
{{"verdict":"passed","summary":"Live app verified at HEAD=${{HEAD_SHA}}","findings":[{{"severity":"medium","title":"Splash delay","detail":"220ms startup delay","file_or_component":"Splash.tsx"}}],"ui_exceptions":[],"console_errors":[],"screenshot_paths":["screenshots/01-live.png"]}}
REPORT_EOF
exit 0
"#,
        png = png_src.display()
    );
    // Fix trailing double bracket typo in usage JSON above before instantiating GitFixture:
    let agy_script = agy_script.replace("}}]]", "}}]");

    let fixture = GitFixture::new(&agy_script);
    let c0_sha = String::from_utf8(
        std::process::Command::new("git")
            .args([
                "-C",
                fixture.roots_dir.join("DemoRepo").to_str().unwrap(),
                "rev-parse",
                "HEAD",
            ])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://127.0.0.1:{}", addr.port());

    let mut env = fixture.base_env(&base_url);
    env.insert(
        "SPLITFLOW_AUTH_PROVIDER".into(),
        "local_bearer_dev_only".into(),
    );
    env.insert(
        "SPLITFLOW_DEV_BEARER_TOKEN".into(),
        "tok-qa-62-0123456789".into(),
    );
    env.insert(
        "SPLITFLOW_QA_REQUIRE_UNLOCKED_DESKTOP".into(),
        "false".into(),
    );
    // Configure an always-failing workflow checker to prove dispatch_agy_qa is dplan-free (`DR-62-01`).
    env.insert(
        "SPLITFLOW_WORKFLOW_CHECKER_BIN".into(),
        "/usr/bin/false".into(),
    );
    let config = DaemonConfig::from_lookup(|k| env.get(k).cloned()).expect("valid config");
    let (adapters, oauth_guard) = build_production_adapters(&config).expect("assemble adapters");
    let state = Arc::new(GatewayState::new(config, adapters));
    let cancel = CancellationToken::new();
    let router = build_router_with_oauth(Arc::clone(&state), oauth_guard, cancel.clone());

    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();
    let bearer = "Bearer tok-qa-62-0123456789";

    // 1. Initialize MCP session
    let init_resp = client
        .post(format!("{base_url}/mcp"))
        .header("Authorization", bearer)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "splitflow-qa-e2e", "version": "1.0.0" }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(init_resp.status(), 200);
    let _ = client
        .post(format!("{base_url}/mcp"))
        .header("Authorization", bearer)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .send()
        .await
        .unwrap();

    // 2. Call dispatch_agy_qa directly WITHOUT prior workspace_prepare or dplan spec
    let dispatch_resp = client
        .post(format!("{base_url}/mcp"))
        .header("Authorization", bearer)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "dispatch_agy_qa",
                "arguments": {
                    "repo": "DemoRepo",
                    "install_deps": false,
                    "test_playbook": "Launch DemoRepo live app, capture screenshot, and report findings."
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dispatch_resp.status(), 200);
    let dispatch_json = parse_sse_or_json(&dispatch_resp.text().await.unwrap());
    assert!(
        dispatch_json.get("error").is_none() && dispatch_json["result"]["isError"] != json!(true),
        "dispatch_agy_qa failed: {dispatch_json}"
    );
    let dispatch_payload: Value =
        serde_json::from_str(dispatch_json["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    let job_id = dispatch_payload["job_id"]
        .as_str()
        .expect("qa job_id")
        .to_owned();
    assert!(job_id.starts_with("qa-"), "unexpected job_id: {job_id}");

    // Auto-prepared isolated QA worktree slot 999999 exists on disk, and cooldown ledger persisted 3p exhaustion
    assert!(fixture.roots_dir.join("DemoRepo-wt-999999").is_dir());
    assert!(fixture.state_dir.join("qa").join(&job_id).is_dir());
    assert!(fixture.state_dir.join("model_cooldowns.json").is_file());

    // 3. Poll with include_screenshots=true until terminal SUCCEEDED
    let deadline = Instant::now() + Duration::from_secs(10);
    let (final_snap, content_blocks): (Value, Vec<Value>) = loop {
        let poll_resp = client
            .post(format!("{base_url}/mcp"))
            .header("Authorization", bearer)
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": {
                        "job_id": job_id,
                        "include_screenshots": true,
                        "tail_lines": 50
                    }
                }
            }))
            .send()
            .await
            .unwrap();
        let poll_json = parse_sse_or_json(&poll_resp.text().await.unwrap());
        let blocks = poll_json["result"]["content"].as_array().unwrap().clone();
        let snap: Value = serde_json::from_str(blocks[0]["text"].as_str().unwrap()).unwrap();
        if snap["status"] == "SUCCEEDED" || snap["status"] == "FAILED" {
            break (snap, blocks);
        }
        assert!(Instant::now() < deadline, "timed out waiting for QA job: {snap}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    assert_eq!(final_snap["status"], json!("SUCCEEDED"), "snap: {final_snap}");
    assert_eq!(final_snap["channel"], json!("verifier_agy_qa"));
    assert_eq!(final_snap["modified_files"], json!([]));
    assert_eq!(final_snap["metadata"]["selected_model"], json!("gemini-4-neon-high"));
    assert_eq!(
        final_snap["metadata"]["quota_preflight_skipped"],
        json!(["claude-opus-5-5-high"])
    );
    assert_eq!(final_snap["metadata"]["qa_report_present"], json!(true));
    assert_eq!(final_snap["metadata"]["qa_verdict"], json!("passed"));
    assert!(
        final_snap["metadata"]["qa_summary"]
            .as_str()
            .unwrap_or("")
            .contains(&c0_sha),
        "Run 1 must test C0 ({c0_sha}), got {:?}",
        final_snap["metadata"]["qa_summary"]
    );
    assert_eq!(
        final_snap["metadata"]["qa_findings"][0]["title"],
        json!("Splash delay")
    );
    assert_eq!(final_snap["metadata"]["attached_screenshot_count"], json!(1));
    assert!(
        final_snap["log_tail"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l.as_str().unwrap_or("").contains("launch_live_app")),
        "stream_filter should retain Antigravity functionCall line: {:?}",
        final_snap["log_tail"]
    );

    assert_eq!(content_blocks.len(), 2, "expected 1 text + 1 PNG ImageContent");
    assert_eq!(content_blocks[1]["type"], json!("image"));
    assert_eq!(content_blocks[1]["mimeType"], json!("image/png"));
    let decoded_png = BASE64_STANDARD
        .decode(content_blocks[1]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded_png, VALID_PNG_BYTES);

    // 4. Advance origin/main C0 -> C1 from an external clone and verify second dispatch_agy_qa
    //    auto-fast-forwards DemoRepo-wt-999999 to C1 (and branch="main" works without primary-branch conflict).
    let ext_clone = fixture._tmp.path().join("ext-pusher");
    let origin_bare = fixture._tmp.path().join("origin/DemoRepo.git");
    git_ok(
        fixture._tmp.path(),
        &[
            "clone",
            origin_bare.to_str().unwrap(),
            ext_clone.to_str().unwrap(),
        ],
    );
    git_ok(&ext_clone, &["config", "user.name", "SplitFlow Test"]);
    git_ok(&ext_clone, &["config", "user.email", "test@splitflow.local"]);
    fs::write(ext_clone.join("CHANGELOG.md"), "release C1\n").unwrap();
    git_ok(&ext_clone, &["add", "CHANGELOG.md"]);
    git_ok(&ext_clone, &["commit", "-m", "advance main to C1"]);
    let c1_sha = String::from_utf8(
        std::process::Command::new("git")
            .args(["-C", ext_clone.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    assert_ne!(c0_sha, c1_sha);
    git_ok(&ext_clone, &["push", "origin", "main"]);

    for (req_id, branch_arg) in [(4, Value::Null), (5, json!("main"))] {
        let mut args_obj = json!({
            "repo": "DemoRepo",
            "install_deps": false,
            "wait_seconds": 10,
            "test_playbook": "Verify fast-forwarded C1"
        });
        if let Some(b) = branch_arg.as_str() {
            args_obj["branch"] = json!(b);
        }
        let resp2 = client
            .post(format!("{base_url}/mcp"))
            .header("Authorization", bearer)
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_agy_qa",
                    "arguments": args_obj
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), 200);
        let j2 = parse_sse_or_json(&resp2.text().await.unwrap());
        assert!(
            j2.get("error").is_none() && j2["result"]["isError"] != json!(true),
            "fast-forward dispatch_agy_qa (req_id={req_id}) failed: {j2}"
        );
        let snap2: Value =
            serde_json::from_str(j2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(snap2["status"], json!("SUCCEEDED"), "snap2: {snap2}");
        assert!(
            snap2["metadata"]["qa_summary"]
                .as_str()
                .unwrap_or("")
                .contains(&c1_sha),
            "expected fast-forwarded C1 ({c1_sha}) in qa_summary, got {:?}",
            snap2["metadata"]["qa_summary"]
        );
    }

    // 5. Non-existent explicit branch must Fail-Closed (never silently test main) (`DR-62-01`)
    let bad_branch_resp = client
        .post(format!("{base_url}/mcp"))
        .header("Authorization", bearer)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "dispatch_agy_qa",
                "arguments": {
                    "repo": "DemoRepo",
                    "branch": "feat/nonexistent-qa-branch",
                    "install_deps": false,
                    "test_playbook": "Should fail closed"
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_branch_resp.status(), 200);
    let bad_branch_json = parse_sse_or_json(&bad_branch_resp.text().await.unwrap());
    assert_eq!(bad_branch_json["result"]["isError"], json!(true));
    let bad_branch_err: Value = serde_json::from_str(
        bad_branch_json["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bad_branch_err["error"], json!("worktree"));

    cancel.cancel();
    server.abort();
}

async fn wait_for_pid_file(path: &Path, timeout: Duration) -> i32 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(content) = fs::read_to_string(path) {
            if let Ok(pid) = content.trim().parse::<i32>() {
                return pid;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for PID file '{}'",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_until_reaped(pid: i32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if is_pid_reaped_or_zombie(pid) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "grandchild PID {pid} was not reaped within {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn seed_running_snapshot(channel_dir: &Path, job_id: &str, channel: &str) {
    let job_dir = channel_dir.join(job_id);
    fs::create_dir_all(&job_dir).unwrap();
    let snap = JobSnapshot {
        job_id: job_id.to_owned(),
        channel: channel.to_owned(),
        engine: "test".to_owned(),
        status: JobStatus::Running,
        started_at: "2026-12-10T00:00:00.000Z".to_owned(),
        finished_at: None,
        exit_code: None,
        modified_files: Vec::new(),
        screenshot_paths: Vec::new(),
        uncaught_exceptions: Vec::new(),
        console_errors: Vec::new(),
        log_tail: Vec::new(),
        metadata: BTreeMap::new(),
    };
    fs::write(
        job_dir.join("snapshot.json"),
        serde_json::to_vec_pretty(&snap).unwrap(),
    )
    .unwrap();
}
