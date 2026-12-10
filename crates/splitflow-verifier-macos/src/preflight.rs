use async_trait::async_trait;
use splitflow_core::{SplitFlowError, SplitFlowResult};

use crate::config::MacOsGuiVerifierConfig;

/// Observed desktop GUI session and application readiness (`DD-1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopSessionStatus {
    pub is_macos: bool,
    pub has_active_gui_console: bool,
    pub screen_locked: bool,
    pub app_installed: bool,
}

/// Trait-abstracted desktop/lock-screen/app probe for cross-platform headless testing (`DD-1`, `REQ-4`).
#[async_trait]
pub trait DesktopSessionProbe: Send + Sync {
    async fn inspect_desktop(&self, app_name: &str) -> SplitFlowResult<DesktopSessionStatus>;
}

/// Production macOS desktop session probe (`DD-1`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemMacOsDesktopProbe;

#[async_trait]
impl DesktopSessionProbe for SystemMacOsDesktopProbe {
    async fn inspect_desktop(&self, app_name: &str) -> SplitFlowResult<DesktopSessionStatus> {
        #[cfg(not(target_os = "macos"))]
        {
            let _ = app_name;
            Ok(DesktopSessionStatus {
                is_macos: false,
                has_active_gui_console: false,
                screen_locked: true,
                app_installed: false,
            })
        }

        #[cfg(target_os = "macos")]
        {
            inspect_macos_desktop(app_name).await
        }
    }
}

/// Execute sequential fail-closed preflight Gates ①–③ (`DD-1`).
///
/// Gate ④ (single-active-GUI-session mutual exclusion) is enforced atomically in
/// `MacOsGeminiGuiVerifier::dispatch_gui_playbook`.
pub async fn run_preflight_gates(
    config: &MacOsGuiVerifierConfig,
    probe: &dyn DesktopSessionProbe,
) -> SplitFlowResult<()> {
    // Gate ①: Bridge Enablement
    if !config.enabled {
        return Err(SplitFlowError::Verifier(
            "macOS Gemini GUI bridge is disabled (SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE=false); fallback to Track A 'run_integration_probe'"
                .into(),
        ));
    }

    // Gate ②: Platform & Unlocked Active GUI Session
    let status = probe.inspect_desktop(&config.app_name).await?;
    if !status.is_macos {
        return Err(SplitFlowError::Verifier(
            "macOS Gemini GUI bridge requires macOS host; fallback to Track A 'run_integration_probe'"
                .into(),
        ));
    }
    if !status.has_active_gui_console || status.screen_locked {
        return Err(SplitFlowError::Verifier(
            "macOS desktop session is locked or has no active GUI console; fallback to Track A 'run_integration_probe'"
                .into(),
        ));
    }

    // Gate ③: Target Application Existence
    if !status.app_installed {
        return Err(SplitFlowError::Verifier(format!(
            "target application '{}.app' not found on macOS host; fallback to Track A 'run_integration_probe'",
            config.app_name
        )));
    }

    Ok(())
}

/// Parse `ioreg -n Root -d1 -a` XML plist output for lock-screen indicators (`DD-1`).
///
/// Returns `true` if `CGSSessionScreenIsLocked` or `IOConsoleLocked` is `<true/>`.
pub fn parse_ioreg_screen_locked(plist_xml: &str) -> bool {
    for key in ["CGSSessionScreenIsLocked", "IOConsoleLocked"] {
        if plist_bool_key_is_true(plist_xml, key) {
            return true;
        }
    }
    false
}

fn plist_bool_key_is_true(plist_xml: &str, key: &str) -> bool {
    let needle = format!("<key>{key}</key>");
    let mut rest = plist_xml;
    while let Some(pos) = rest.find(&needle) {
        let after = &rest[pos + needle.len()..];
        let trimmed = after.trim_start();
        if trimmed.starts_with("<true/>") || trimmed.starts_with("<true />") {
            return true;
        }
        rest = after;
    }
    false
}

#[cfg(target_os = "macos")]
async fn inspect_macos_desktop(app_name: &str) -> SplitFlowResult<DesktopSessionStatus> {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::time::Duration;

    use tokio::process::Command;

    const PROBE_CMD_TIMEOUT: Duration = Duration::from_secs(3);

    // 1. Check /dev/console ownership against current euid.
    let has_active_gui_console = match fs::metadata("/dev/console") {
        Ok(meta) => {
            let euid = unsafe { libc::geteuid() };
            meta.uid() == euid
        }
        Err(_) => false,
    };

    // 2. Check screen lock via `/usr/sbin/ioreg -n Root -d1 -a` (fail-closed on any error/timeout).
    let ioreg_res = tokio::time::timeout(
        PROBE_CMD_TIMEOUT,
        Command::new("/usr/sbin/ioreg")
            .args(["-n", "Root", "-d1", "-a"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;

    let screen_locked = match ioreg_res {
        Ok(Ok(output)) if output.status.success() => {
            let xml = String::from_utf8_lossy(&output.stdout);
            parse_ioreg_screen_locked(&xml)
        }
        _ => true,
    };

    // 3. Check target application bundle in /Applications, $HOME/Applications, or `open -Ra`.
    let bundle_name = format!("{app_name}.app");
    let sys_app = PathBuf::from("/Applications").join(&bundle_name);
    let user_app = std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| PathBuf::from(h).join("Applications").join(&bundle_name));

    let app_installed = if sys_app.exists() || user_app.as_ref().is_some_and(|p| p.exists()) {
        true
    } else {
        let open_res = tokio::time::timeout(
            PROBE_CMD_TIMEOUT,
            Command::new("/usr/bin/open")
                .args(["-Ra", app_name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await;
        matches!(open_res, Ok(Ok(status)) if status.success())
    };

    Ok(DesktopSessionStatus {
        is_macos: true,
        has_active_gui_console,
        screen_locked,
        app_installed,
    })
}
