//! Reusable Tauri 2 Loopback QA Driver plugin crate (`splitflow-tauri-qa`).
//!
//! Strictly gated behind `cfg!(debug_assertions)` and a valid `SPLITFLOW_TAURI_DRIVER_PORT`
//! environment variable. In release builds or normal local runs, [`configure_context`] and [`init`]
//! are complete zero-footprint no-ops.

pub mod init_script;
pub mod macos_capture;
pub mod protocol;

#[cfg(debug_assertions)]
use std::net::TcpListener;
use std::path::PathBuf;
#[cfg(debug_assertions)]
use std::sync::Arc;

#[cfg(debug_assertions)]
use rand::RngCore;
use sha2::{Digest, Sha256};
use tauri::utils::config::{Csp, CspDirectiveSources};
#[cfg(debug_assertions)]
use tauri::{AppHandle, Manager};

pub use protocol::verify_token;

#[cfg(debug_assertions)]
use protocol::{LiveWindowInfo, QaDriverBackend, QaDriverState};

const ENV_PORT: &str = "SPLITFLOW_TAURI_DRIVER_PORT";
const ENV_TOKEN: &str = "SPLITFLOW_TAURI_DRIVER_TOKEN";
const ENV_INSTANCE_INDEX: &str = "SPLITFLOW_INSTANCE_INDEX";
const ENV_DATA_DIR: &str = "SPLITFLOW_DATA_DIR";

/// Parsed QA driver runtime configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QaDriverConfig {
    pub port: u16,
    pub token: Option<String>,
    pub instance_index: u32,
}

impl QaDriverConfig {
    /// Read QA driver config from process environment, gated strictly by `cfg!(debug_assertions)`.
    pub fn from_env() -> Option<Self> {
        let port = std::env::var(ENV_PORT).ok();
        let token = std::env::var(ENV_TOKEN).ok();
        let instance = std::env::var(ENV_INSTANCE_INDEX).ok();
        parse_config_gated(
            cfg!(debug_assertions),
            port.as_deref(),
            token.as_deref(),
            instance.as_deref(),
        )
    }
}

/// Pure, testable debug-assertion activation gate.
///
/// Unconditionally returns `None` when `debug_assertions == false`.
pub fn parse_config_gated(
    debug_assertions: bool,
    port_raw: Option<&str>,
    token_raw: Option<&str>,
    instance_raw: Option<&str>,
) -> Option<QaDriverConfig> {
    if !debug_assertions {
        return None;
    }
    parse_config_from_vars(port_raw, token_raw, instance_raw)
}

/// Parse QA driver config values from raw string inputs.
pub fn parse_config_from_vars(
    port_raw: Option<&str>,
    token_raw: Option<&str>,
    instance_raw: Option<&str>,
) -> Option<QaDriverConfig> {
    let port: u16 = port_raw?.trim().parse().ok()?;
    if port == 0 {
        return None;
    }
    let token = token_raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let instance_index = instance_raw
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    Some(QaDriverConfig {
        port,
        token,
        instance_index,
    })
}

/// Derive an isolated per-port bundle identifier (`<base_id>.qa.<port>`), idempotently.
pub fn derive_qa_identifier(base_id: &str, port: u16) -> String {
    let suffix = format!(".qa.{port}");
    if base_id.ends_with(&suffix) {
        base_id.to_string()
    } else {
        format!("{base_id}{suffix}")
    }
}

/// Derive a deterministic 16-byte WebView profile identifier (`WKWebsiteDataStore` on macOS 14+
/// and WebView2 profile on Windows) from `(qa_id, port, instance_index)`.
pub fn derive_qa_profile_identifier(qa_id: &str, port: u16, instance_index: u32) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(format!("{qa_id}:{port}:{instance_index}").as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// Idempotently inject `'unsafe-eval'` into `script-src` and `http://127.0.0.1:<port>` into
/// `connect-src` for a semicolon-delimited CSP policy string.
///
/// - Strips empty/trailing directive segments so no `;;` artifacts are produced.
/// - When `script-src` or `connect-src` is absent, inherits existing `default-src` sources
///   (falling back to `'self'`) before appending the required QA source.
pub fn inject_qa_csp_policy(policy: &str, port: u16) -> String {
    let loopback_origin = format!("http://127.0.0.1:{port}");
    let mut directives: Vec<(String, Vec<String>)> = Vec::new();

    for raw_part in policy.split(';') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let mut tokens = part.split_whitespace();
        let Some(name) = tokens.next() else {
            continue;
        };
        let sources: Vec<String> = tokens.map(str::to_string).collect();
        directives.push((name.to_ascii_lowercase(), sources));
    }

    let default_sources: Vec<String> = directives
        .iter()
        .find(|(name, _)| name == "default-src")
        .map(|(_, srcs)| srcs.clone())
        .filter(|srcs| !srcs.is_empty())
        .unwrap_or_else(|| vec!["'self'".to_string()]);

    ensure_policy_source(&mut directives, "script-src", "'unsafe-eval'", &default_sources);
    ensure_policy_source(&mut directives, "connect-src", &loopback_origin, &default_sources);

    directives
        .into_iter()
        .map(|(name, srcs)| {
            if srcs.is_empty() {
                name
            } else {
                format!("{name} {}", srcs.join(" "))
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn ensure_policy_source(
    directives: &mut Vec<(String, Vec<String>)>,
    directive_name: &str,
    required_source: &str,
    default_sources: &[String],
) {
    if let Some((_, srcs)) = directives.iter_mut().find(|(n, _)| n == directive_name) {
        if !srcs.iter().any(|s| s == required_source) {
            srcs.push(required_source.to_string());
        }
    } else {
        let mut srcs = default_sources.to_vec();
        if !srcs.iter().any(|s| s == required_source) {
            srcs.push(required_source.to_string());
        }
        directives.push((directive_name.to_string(), srcs));
    }
}

/// Idempotently inject QA CSP rules into either `Csp::Policy` or `Csp::DirectiveMap`.
pub fn inject_qa_csp_rules(csp: &mut Csp, port: u16) {
    match csp {
        Csp::Policy(policy) => {
            *policy = inject_qa_csp_policy(policy, port);
        }
        Csp::DirectiveMap(map) => {
            let loopback_origin = format!("http://127.0.0.1:{port}");
            let default_sources = map
                .get("default-src")
                .map(directive_sources_to_vec)
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| vec!["'self'".to_string()]);

            ensure_map_source(map, "script-src", "'unsafe-eval'", &default_sources);
            ensure_map_source(map, "connect-src", &loopback_origin, &default_sources);
        }
    }
}

fn directive_sources_to_vec(sources: &CspDirectiveSources) -> Vec<String> {
    match sources {
        CspDirectiveSources::Inline(s) => s.split_whitespace().map(str::to_string).collect(),
        CspDirectiveSources::List(list) => list
            .iter()
            .flat_map(|item| item.split_whitespace())
            .map(str::to_string)
            .collect(),
    }
}

fn ensure_map_source(
    map: &mut std::collections::HashMap<String, CspDirectiveSources>,
    directive_name: &str,
    required_source: &str,
    default_sources: &[String],
) {
    match map.get_mut(directive_name) {
        Some(CspDirectiveSources::Inline(inline)) => {
            if !inline.split_whitespace().any(|tok| tok == required_source) {
                if !inline.trim().is_empty() {
                    inline.push(' ');
                }
                inline.push_str(required_source);
            }
        }
        Some(CspDirectiveSources::List(list)) => {
            if !list
                .iter()
                .flat_map(|s| s.split_whitespace())
                .any(|tok| tok == required_source)
            {
                list.push(required_source.to_string());
            }
        }
        None => {
            let mut srcs = default_sources.to_vec();
            if !srcs.iter().any(|s| s == required_source) {
                srcs.push(required_source.to_string());
            }
            map.insert(directive_name.to_string(), CspDirectiveSources::List(srcs));
        }
    }
}

/// Configure a Tauri `Context` for isolated QA execution before `tauri::Builder::run(ctx)`.
///
/// Returns `true` when QA mode is active and the context was configured; returns `false` without
/// mutating `ctx` in release builds or whenever `SPLITFLOW_TAURI_DRIVER_PORT` is unset/invalid.
pub fn configure_context<R: tauri::Runtime>(ctx: &mut tauri::Context<R>) -> bool {
    let Some(cfg) = QaDriverConfig::from_env() else {
        return false;
    };

    let config = ctx.config_mut();
    let qa_id = derive_qa_identifier(&config.identifier, cfg.port);
    config.identifier = qa_id.clone();

    let profile_id = derive_qa_profile_identifier(&qa_id, cfg.port, cfg.instance_index);
    let webview_data_dir = std::env::var(ENV_DATA_DIR)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|dir| PathBuf::from(dir).join("webview"));

    for window in &mut config.app.windows {
        window.profile_identifier = Some(profile_id);
        if window.data_directory.is_none() {
            if let Some(ref dir) = webview_data_dir {
                window.data_directory = Some(dir.clone());
            }
        }
    }

    if let Some(ref mut csp) = config.app.security.csp {
        inject_qa_csp_rules(csp, cfg.port);
    }
    if let Some(ref mut dev_csp) = config.app.security.dev_csp {
        inject_qa_csp_rules(dev_csp, cfg.port);
    }

    true
}

/// Build the Tauri 2 plugin for `splitflow-tauri-qa`.
///
/// In release builds (`!cfg!(debug_assertions)`) or when `SPLITFLOW_TAURI_DRIVER_PORT` is unset or
/// invalid, this returns a bare no-op plugin with zero `js_init_script`, zero threads, and zero
/// listeners.
pub fn init<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    #[cfg(not(debug_assertions))]
    {
        tauri::plugin::Builder::new("splitflow-tauri-qa").build()
    }

    #[cfg(debug_assertions)]
    {
        let Some(cfg) = QaDriverConfig::from_env() else {
            return tauri::plugin::Builder::new("splitflow-tauri-qa").build();
        };

        let internal_secret = generate_internal_secret();
        let init_js = init_script::build_init_script(cfg.port, &internal_secret);
        let state = Arc::new(QaDriverState::new(cfg.port, cfg.token.clone(), internal_secret));
        let setup_state = Arc::clone(&state);

        tauri::plugin::Builder::new("splitflow-tauri-qa")
            .js_init_script(init_js)
            .setup(move |app, _api| {
                let port = cfg.port;
                match TcpListener::bind(("127.0.0.1", port)) {
                    Ok(listener) => {
                        let backend: Arc<dyn QaDriverBackend> = Arc::new(TauriRuntimeBackend {
                            app: app.clone(),
                        });
                        let listener_state = Arc::clone(&setup_state);
                        std::thread::Builder::new()
                            .name(format!("splitflow-tauri-qa-{port}"))
                            .spawn(move || {
                                protocol::serve_on_listener(listener, listener_state, backend);
                            })
                            .ok();
                    }
                    Err(err) => {
                        eprintln!(
                            "[splitflow-tauri-qa] failed to bind 127.0.0.1:{port}: {err}"
                        );
                    }
                }
                Ok(())
            })
            .build()
    }
}

#[cfg(debug_assertions)]
fn generate_internal_secret() -> String {
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(debug_assertions)]
struct TauriRuntimeBackend<R: tauri::Runtime> {
    app: AppHandle<R>,
}

#[cfg(debug_assertions)]
impl<R: tauri::Runtime> QaDriverBackend for TauriRuntimeBackend<R> {
    fn list_live_windows(&self) -> Vec<LiveWindowInfo> {
        self.app
            .webview_windows()
            .into_iter()
            .map(|(label, win)| {
                let title = win.title().unwrap_or_default();
                let url = win.url().ok().map(|u| u.to_string());
                let visible = win.is_visible().ok();
                let cg_window_id = macos_capture::cg_window_id(&win);
                LiveWindowInfo {
                    label,
                    title,
                    url,
                    visible,
                    cg_window_id,
                }
            })
            .collect()
    }

    fn eval_js(&self, label: &str, script: &str) -> Result<(), String> {
        let win = self
            .app
            .get_webview_window(label)
            .ok_or_else(|| format!("webview window '{label}' not found"))?;
        win.eval(script).map_err(|err| err.to_string())
    }

    fn navigate(&self, label: &str, target: &str) -> Result<(), String> {
        let win = self
            .app
            .get_webview_window(label)
            .ok_or_else(|| format!("webview window '{label}' not found"))?;
        if let Ok(parsed_url) = url::Url::parse(target) {
            win.navigate(parsed_url).map_err(|err| err.to_string())
        } else {
            let escaped = serde_json::to_string(target).map_err(|err| err.to_string())?;
            win.eval(&format!("window.location.assign({escaped});"))
                .map_err(|err| err.to_string())
        }
    }

    fn capture_screenshot_png(&self, label: &str) -> Result<Vec<u8>, String> {
        let win = self
            .app
            .get_webview_window(label)
            .ok_or_else(|| format!("webview window '{label}' not found"))?;
        macos_capture::capture_window_png(&win)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::macos_capture::{is_valid_png, window_number_to_cg_window_id, PNG_MAGIC_HEADER};

    #[test]
    fn tc_64_01_config_gate_and_release_suppression() {
        // Release gate unconditionally disables driver even with valid port & token
        assert_eq!(
            parse_config_gated(false, Some("43123"), Some("tok-1"), Some("1")),
            None
        );

        // Missing / invalid port in debug mode
        assert_eq!(parse_config_gated(true, None, None, None), None);
        assert_eq!(parse_config_gated(true, Some("0"), Some("tok"), None), None);
        assert_eq!(parse_config_gated(true, Some("abc"), Some("tok"), None), None);
        assert_eq!(parse_config_gated(true, Some("70000"), None, None), None);

        // Valid config in debug mode
        assert_eq!(
            parse_config_gated(true, Some(" 43123 "), Some(" tok-1 "), Some("2")),
            Some(QaDriverConfig {
                port: 43123,
                token: Some("tok-1".to_string()),
                instance_index: 2,
            })
        );

        // Empty token treated as None, invalid instance defaults to 0
        assert_eq!(
            parse_config_gated(true, Some("43123"), Some("   "), Some("bad")),
            Some(QaDriverConfig {
                port: 43123,
                token: None,
                instance_index: 0,
            })
        );
    }

    #[test]
    fn tc_64_01_constant_time_token_verification() {
        assert!(verify_token(Some("secret-xyz"), Some("secret-xyz")));
        assert!(!verify_token(Some("secret-xyz"), Some("secret-xy0")));
        assert!(!verify_token(Some("secret-xyz"), Some("short")));
        assert!(!verify_token(Some("secret-xyz"), None));
        assert!(verify_token(None, None));
        assert!(verify_token(None, Some("anything")));
    }

    #[test]
    fn tc_64_01_identifier_and_profile_isolation() {
        let id = derive_qa_identifier("com.pyrosyncx.dropzone", 43123);
        assert_eq!(id, "com.pyrosyncx.dropzone.qa.43123");
        // Idempotent
        assert_eq!(derive_qa_identifier(&id, 43123), id);

        let p0 = derive_qa_profile_identifier(&id, 43123, 0);
        let p0_again = derive_qa_profile_identifier(&id, 43123, 0);
        let p_other_port = derive_qa_profile_identifier("com.pyrosyncx.dropzone.qa.43124", 43124, 0);
        let p_other_inst = derive_qa_profile_identifier(&id, 43123, 1);
        assert_eq!(p0, p0_again);
        assert_ne!(p0, p_other_port);
        assert_ne!(p0, p_other_inst);
    }

    #[test]
    fn tc_64_01_csp_policy_and_directive_map_injection() {
        // 1. Existing script-src & connect-src with trailing semicolon
        let raw = "default-src 'self'; script-src 'self' blob:; connect-src 'self' ws://localhost:5173; ";
        let once = inject_qa_csp_policy(raw, 43123);
        assert!(!once.contains(";;"), "should not emit double semicolons: {once}");
        assert!(once.contains("script-src 'self' blob: 'unsafe-eval'"), "got: {once}");
        assert!(
            once.contains("connect-src 'self' ws://localhost:5173 http://127.0.0.1:43123"),
            "got: {once}"
        );
        // Idempotent
        assert_eq!(inject_qa_csp_policy(&once, 43123), once);

        // 2. Missing script-src & connect-src inherits default-src
        let only_default = "default-src 'self' https://api.example.com;";
        let inherited = inject_qa_csp_policy(only_default, 44000);
        assert!(
            inherited.contains("script-src 'self' https://api.example.com 'unsafe-eval'"),
            "got: {inherited}"
        );
        assert!(
            inherited.contains("connect-src 'self' https://api.example.com http://127.0.0.1:44000"),
            "got: {inherited}"
        );
        assert_eq!(inject_qa_csp_policy(&inherited, 44000), inherited);

        // 3. Csp::DirectiveMap with mixed Inline & List variants
        let mut map = HashMap::new();
        map.insert(
            "default-src".to_string(),
            CspDirectiveSources::List(vec!["'self'".into(), "asset:".into()]),
        );
        map.insert(
            "script-src".to_string(),
            CspDirectiveSources::Inline("'self' blob:".into()),
        );
        let mut csp = Csp::DirectiveMap(map);
        inject_qa_csp_rules(&mut csp, 45001);
        inject_qa_csp_rules(&mut csp, 45001); // idempotent
        if let Csp::DirectiveMap(m) = csp {
            match m.get("script-src") {
                Some(CspDirectiveSources::Inline(s)) => {
                    assert_eq!(s, "'self' blob: 'unsafe-eval'");
                }
                other => panic!("unexpected script-src: {other:?}"),
            }
            match m.get("connect-src") {
                Some(CspDirectiveSources::List(list)) => {
                    assert_eq!(
                        list,
                        &vec![
                            "'self'".to_string(),
                            "asset:".to_string(),
                            "http://127.0.0.1:45001".to_string()
                        ]
                    );
                }
                other => panic!("unexpected connect-src: {other:?}"),
            }
        } else {
            panic!("expected DirectiveMap");
        }
    }

    #[test]
    fn tc_64_04_png_signature_and_window_number_bounds() {
        let mut valid = PNG_MAGIC_HEADER.to_vec();
        valid.extend_from_slice(&[0x00, 0x01, 0x02]);
        assert!(is_valid_png(&valid));
        assert!(!is_valid_png(b"not-png"));
        assert!(!is_valid_png(&[0x89, 0x50]));

        assert_eq!(window_number_to_cg_window_id(-1), None);
        assert_eq!(window_number_to_cg_window_id(0), None);
        assert_eq!(window_number_to_cg_window_id(42), Some(42));
        #[cfg(target_pointer_width = "64")]
        assert_eq!(
            window_number_to_cg_window_id((u32::MAX as isize) + 1),
            None
        );
    }
}
