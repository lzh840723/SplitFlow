use std::process::ExitCode;

use clap::Parser;
use splitflowd::{
    build_production_adapters, load_env_file, os_shutdown_signal, render_launchd_plist,
    run_doctor_from_lookup, serve_gateway_with_oauth_and_shutdown, write_launchd_plist,
    CliCommand, DaemonConfig, LaunchdOptions, SplitFlowCli,
};
use tokio::net::TcpListener;
use tracing::info;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = SplitFlowCli::parse();

    match cli.resolved_command() {
        CliCommand::Serve { env_file } => {
            if let Err(err) = run_serve(env_file.as_deref()).await {
                eprintln!("splitflowd serve error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        CliCommand::Doctor {
            env_file,
            json,
            offline,
        } => run_doctor_cmd(env_file.as_deref(), json, offline).await,
        CliCommand::PrintLaunchd {
            bin_path,
            working_dir,
            env_file,
            log_dir,
            caffeinate,
            output,
        } => {
            let result = (|| -> Result<(), Box<dyn std::error::Error>> {
                let options =
                    LaunchdOptions::resolve(bin_path, working_dir, env_file, log_dir, caffeinate)?;
                let plist_xml = render_launchd_plist(&options)?;
                write_launchd_plist(output.as_deref(), &plist_xml)?;
                Ok(())
            })();
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("splitflowd print-launchd error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

async fn run_serve(env_file: Option<&std::path::Path>) -> Result<(), Box<dyn std::error::Error>> {
    load_env_file(env_file)?;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "splitflowd=info,splitflow_core=info".into()),
        )
        .init();

    let config = DaemonConfig::from_env()?;
    let (adapters, oauth_guard) = build_production_adapters(&config)?;

    let bind_addr = format!("{}:{}", config.bind_ip, config.port);
    let listener = TcpListener::bind((config.bind_ip, config.port)).await?;

    info!(
        bind_addr = %bind_addr,
        mcp_path = %config.mcp_path,
        ingress_mode = ?config.ingress_mode,
        auth_provider = ?config.auth_provider,
        "splitflowd Streamable HTTP MCP + OAuth 2.1 gateway listening"
    );

    serve_gateway_with_oauth_and_shutdown(
        listener,
        config,
        adapters,
        oauth_guard,
        os_shutdown_signal(),
    )
    .await?;

    info!("splitflowd exited cleanly");
    Ok(())
}

async fn run_doctor_cmd(env_file: Option<&std::path::Path>, json: bool, offline: bool) -> ExitCode {
    if let Err(err) = load_env_file(env_file) {
        eprintln!("splitflowd doctor error: {err}");
        return ExitCode::FAILURE;
    }

    let report = run_doctor_from_lookup(|k| std::env::var(k).ok(), offline).await;
    if json {
        match report.render_json() {
            Ok(serialized) => println!("{serialized}"),
            Err(err) => {
                eprintln!("splitflowd doctor serialization error: {err}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        print!("{}", report.render_human());
    }

    if report.overall_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
