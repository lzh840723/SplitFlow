use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use splitflow_core::{SplitFlowError, SplitFlowResult};

/// SplitFlow macOS local MCP daemon CLI (`DD-1`).
#[derive(Debug, Clone, Parser, PartialEq, Eq)]
#[command(
    name = "splitflowd",
    version,
    about = "SplitFlow macOS local MCP daemon: Streamable HTTP gateway, doctor self-check, and launchd generator"
)]
pub struct SplitFlowCli {
    /// Subcommand to execute. Defaults to `serve` when omitted for backward compatibility.
    #[command(subcommand)]
    pub command: Option<CliCommand>,
}

impl SplitFlowCli {
    /// Resolve `None` to `CliCommand::Serve { env_file: None }`.
    pub fn resolved_command(&self) -> CliCommand {
        self.command
            .clone()
            .unwrap_or(CliCommand::Serve { env_file: None })
    }
}

/// Supported `splitflowd` subcommands (`DD-1`).
#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub enum CliCommand {
    /// Start the loopback Streamable HTTP MCP + OAuth 2.1 daemon.
    Serve {
        /// Explicit `.env` file path (fails closed if missing or unreadable).
        #[arg(long)]
        env_file: Option<PathBuf>,
    },
    /// Run structured local environment, toolchain, and security self-checks.
    Doctor {
        /// Explicit `.env` file path (fails closed if missing or unreadable).
        #[arg(long)]
        env_file: Option<PathBuf>,
        /// Emit machine-readable JSON report instead of human-readable table.
        #[arg(long)]
        json: bool,
        /// Skip outbound HTTPS reachability probe to `SPLITFLOW_PUBLIC_BASE_URL`.
        #[arg(long)]
        offline: bool,
    },
    /// Generate an XML-escaped macOS `launchd` LaunchAgent plist (`com.splitflow.daemon`).
    PrintLaunchd {
        /// Absolute path to the `splitflowd` binary (defaults to `std::env::current_exe()`).
        #[arg(long)]
        bin_path: Option<PathBuf>,
        /// Absolute working directory for the daemon (defaults to `std::env::current_dir()`).
        #[arg(long)]
        working_dir: Option<PathBuf>,
        /// Optional absolute path to `.env` file passed via `--env-file`.
        #[arg(long)]
        env_file: Option<PathBuf>,
        /// Absolute directory for stdout/stderr logs (defaults to `$HOME/Library/Logs/splitflow`).
        #[arg(long)]
        log_dir: Option<PathBuf>,
        /// Wrap `splitflowd` with `/usr/bin/caffeinate -s` to prevent idle sleep while plugged in.
        #[arg(long)]
        caffeinate: bool,
        /// Explicit output file path (writes to stdout by default).
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

/// Fail-closed `.env` loader (`DD-1`).
///
/// - When `env_file` is `Some(path)`, verifies `path` exists and is a regular file and loads it
///   with `dotenvy::from_path_override` / `dotenvy::from_path` (failing closed on any error).
/// - When `env_file` is `None`, loads an optional `.env` from the current working directory.
pub fn load_env_file(env_file: Option<&Path>) -> SplitFlowResult<()> {
    match env_file {
        Some(path) => {
            let meta = std::fs::metadata(path).map_err(|err| {
                SplitFlowError::ContractViolation(format!(
                    "explicit --env-file '{}' is missing or unreadable: {err}",
                    path.display()
                ))
            })?;
            if !meta.is_file() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "explicit --env-file '{}' is not a regular file",
                    path.display()
                )));
            }
            dotenvy::from_path(path).map_err(|err| {
                SplitFlowError::ContractViolation(format!(
                    "failed to parse explicit --env-file '{}': {err}",
                    path.display()
                ))
            })?;
            Ok(())
        }
        None => {
            let _ = dotenvy::dotenv();
            Ok(())
        }
    }
}
