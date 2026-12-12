use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use splitflow_core::{SplitFlowError, SplitFlowResult};

const DEFAULT_LAUNCHD_PATH_ENV: &str =
    "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
const LAUNCHD_LABEL: &str = "com.splitflow.daemon";

/// Options for generating a macOS `launchd` LaunchAgent plist (`DD-5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchdOptions {
    pub bin_path: PathBuf,
    pub working_dir: PathBuf,
    pub env_file: Option<PathBuf>,
    pub log_dir: PathBuf,
    pub caffeinate: bool,
    pub home_dir: Option<PathBuf>,
}

impl LaunchdOptions {
    /// Resolve CLI optional paths into validated absolute paths (`DD-5`).
    pub fn resolve(
        bin_path: Option<PathBuf>,
        working_dir: Option<PathBuf>,
        env_file: Option<PathBuf>,
        log_dir: Option<PathBuf>,
        caffeinate: bool,
    ) -> SplitFlowResult<Self> {
        let resolved_bin = match bin_path {
            Some(p) => p,
            None => std::env::current_exe().map_err(SplitFlowError::Io)?,
        };
        let resolved_cwd = match working_dir {
            Some(p) => p,
            None => std::env::current_dir().map_err(SplitFlowError::Io)?,
        };
        let home_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let resolved_log_dir = match log_dir {
            Some(p) => p,
            None => {
                let home = home_dir.clone().ok_or_else(|| {
                    SplitFlowError::ContractViolation(
                        "HOME is unset; specify --log-dir explicitly".into(),
                    )
                })?;
                home.join("Library/Logs/splitflow")
            }
        };

        Ok(Self {
            bin_path: resolved_bin,
            working_dir: resolved_cwd,
            env_file,
            log_dir: resolved_log_dir,
            caffeinate,
            home_dir,
        })
    }
}

/// Strictly escape XML 1.0 special characters (`DD-5`).
pub fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Render an XML-escaped macOS `launchd` plist (`com.splitflow.daemon`) (`DD-5`).
pub fn render_launchd_plist(options: &LaunchdOptions) -> SplitFlowResult<String> {
    let bin_str = validate_abs_path(&options.bin_path, "bin_path")?;
    let cwd_str = validate_abs_path(&options.working_dir, "working_dir")?;
    let log_dir_str = validate_abs_path(&options.log_dir, "log_dir")?;
    let env_file_str = match &options.env_file {
        Some(path) => Some(validate_abs_path(path, "env_file")?),
        None => None,
    };

    let stdout_log = options.log_dir.join("splitflowd.out.log");
    let stderr_log = options.log_dir.join("splitflowd.err.log");
    let stdout_log_str = validate_abs_path(&stdout_log, "stdout_log")?;
    let stderr_log_str = validate_abs_path(&stderr_log, "stderr_log")?;

    let mut program_args: Vec<String> = Vec::new();
    if options.caffeinate {
        program_args.push("/usr/bin/caffeinate".to_owned());
        program_args.push("-s".to_owned());
    }
    program_args.push(bin_str);
    program_args.push("serve".to_owned());
    if let Some(env_path) = env_file_str {
        program_args.push("--env-file".to_owned());
        program_args.push(env_path);
    }

    let mut args_xml = String::new();
    for arg in &program_args {
        args_xml.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
    }

    let valid_home = options
        .home_dir
        .as_deref()
        .and_then(|home| validate_abs_path(home, "HOME").ok());
    let path_env = match &valid_home {
        Some(home_str) => format!("{home_str}/.cargo/bin:{DEFAULT_LAUNCHD_PATH_ENV}"),
        None => DEFAULT_LAUNCHD_PATH_ENV.to_owned(),
    };
    let mut env_xml = format!(
        "        <key>PATH</key>\n        <string>{}</string>\n",
        xml_escape(&path_env)
    );
    if let Some(home_str) = valid_home {
        env_xml.push_str(&format!(
            "        <key>HOME</key>\n        <string>{}</string>\n",
            xml_escape(&home_str)
        ));
    }

    let _ = log_dir_str;

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args_xml}    </array>
    <key>WorkingDirectory</key>
    <string>{working_dir}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{stdout_log}</string>
    <key>StandardErrorPath</key>
    <string>{stderr_log}</string>
    <key>EnvironmentVariables</key>
    <dict>
{env_xml}    </dict>
</dict>
</plist>
"#,
        label = xml_escape(LAUNCHD_LABEL),
        args_xml = args_xml,
        working_dir = xml_escape(&cwd_str),
        stdout_log = xml_escape(&stdout_log_str),
        stderr_log = xml_escape(&stderr_log_str),
        env_xml = env_xml,
    ))
}

/// Write rendered plist XML to `stdout` (default) or atomically to an explicit `--output` path (`DD-5`).
///
/// Rejects direct writes into system `/Library/LaunchDaemons` to enforce Out-of-Scope safety.
pub fn write_launchd_plist(output: Option<&Path>, plist_xml: &str) -> SplitFlowResult<()> {
    match output {
        None => {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(plist_xml.as_bytes())?;
            stdout.flush()?;
            Ok(())
        }
        Some(path) => {
            if path.starts_with("/Library/LaunchDaemons") {
                return Err(SplitFlowError::ContractViolation(format!(
                    "refusing to write directly into system LaunchDaemons directory '{}'; write to a user path and install manually",
                    path.display()
                )));
            }
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let tmp_path = path.with_extension("plist.tmp");
            fs::write(&tmp_path, plist_xml.as_bytes())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o644))?;
            }
            fs::rename(&tmp_path, path)?;
            Ok(())
        }
    }
}

fn validate_abs_path(path: &Path, label: &str) -> SplitFlowResult<String> {
    if !path.is_absolute() {
        return Err(SplitFlowError::ContractViolation(format!(
            "launchd {label} '{}' must be an absolute path",
            path.display()
        )));
    }
    let s = path.to_str().ok_or_else(|| {
        SplitFlowError::ContractViolation(format!(
            "launchd {label} '{}' must be valid UTF-8",
            path.display()
        ))
    })?;
    if s.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(SplitFlowError::ContractViolation(format!(
            "launchd {label} contains forbidden control or NUL characters"
        )));
    }
    Ok(s.to_owned())
}
