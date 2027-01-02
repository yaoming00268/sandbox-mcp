#![recursion_limit = "256"]
//! `sandbox-mcp` CLI & MCP stdio server entry point (v0.2.0).

mod bitmap;
mod cli;
mod daemon;
mod manager;
mod mcp;
mod models;
mod selftest;
mod win32_audio;
mod win32_desk;
mod win32_job;

use anyhow::Result;
use manager::SandboxManager;
use models::{CreateSandboxRequest, PriorityLevel, SandboxMode};
use std::collections::HashMap;

fn run_oneshot_exec(args: &[String]) -> Result<i32> {
    let mut mode = SandboxMode::Offscreen;
    let mut cwd: Option<String> = None;
    let mut project: Option<String> = None;
    let mut use_win_fonts = true;
    let mut dpi_scale: Option<f64> = None;
    let mut software_render = false;
    let mut mute_audio = true;
    let mut timeout_ms = 300_000u64;
    let mut cmd_start = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                cmd_start = Some(i + 1);
                break;
            }
            "--mode" if i + 1 < args.len() => {
                mode = match args[i + 1].as_str() {
                    "desktop" => SandboxMode::Desktop,
                    "console" => SandboxMode::Console,
                    _ => SandboxMode::Offscreen,
                };
                i += 2;
            }
            "--cwd" if i + 1 < args.len() => {
                cwd = Some(args[i + 1].clone());
                i += 2;
            }
            "--project" if i + 1 < args.len() => {
                project = Some(args[i + 1].clone());
                i += 2;
            }
            "--no-win-fonts" => {
                use_win_fonts = false;
                i += 1;
            }
            "--dpi" if i + 1 < args.len() => {
                dpi_scale = args[i + 1].parse().ok();
                i += 2;
            }
            "--software-render" => {
                software_render = true;
                i += 1;
            }
            "--unmute-audio" => {
                mute_audio = false;
                i += 1;
            }
            "--timeout-ms" if i + 1 < args.len() => {
                timeout_ms = args[i + 1].parse().unwrap_or(timeout_ms);
                i += 2;
            }
            _ => {
                cmd_start = Some(i);
                break;
            }
        }
    }

    let cmd: Vec<String> = cmd_start
        .map(|s| args[s..].to_vec())
        .unwrap_or_default();
    if cmd.is_empty() {
        eprintln!("Usage: sandbox-mcp run [--mode offscreen|desktop|console] [--project P] [--cwd DIR] [--no-win-fonts] [--dpi 1.25] [--software-render] [--unmute-audio] -- <command...>");
        return Ok(2);
    }

    let mgr = SandboxManager::new();
    let sb = mgr.create(CreateSandboxRequest {
        name: Some("oneshot".into()),
        project,
        tags: vec!["oneshot".into()],
        reuse_if_exists: false,
        cwd: cwd.clone(),
        root_dir: None,
        mode,
        ui_limits: true,
        memory_limit_mb: None,
        process_limit: None,
        priority: PriorityLevel::BelowNormal,
        use_win_fonts,
        dpi_scale,
        isolate_appdata: false,
        software_render,
        mute_audio,
        cargo_jobs: 4,
        env: HashMap::new(),
    })?;
    let res = mgr.exec(&sb.sandbox_id, &cmd, cwd.as_deref(), timeout_ms, 2 * 1024 * 1024, None)?;
    if !res.stdout.is_empty() {
        print!("{}", res.stdout);
    }
    if !res.stderr.is_empty() {
        eprint!("{}", res.stderr);
    }
    let _ = mgr.destroy(&sb.sandbox_id, true);
    Ok(res.exit_code)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let sub = args.get(1).map(|s| s.as_str()).unwrap_or("mcp");

    match sub {
        "mcp" | "" => {
            let connect_daemon = args[2..].iter().any(|a| a == "--connect-daemon");
            mcp::run_stdio_server(connect_daemon)
        }
        "-V" | "--version" => {
            println!("sandbox-mcp {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "-h" | "--help" | "help" => {
            cli::print_help(args.get(2).map(|s| s.as_str()));
            Ok(())
        }
        "selftest" => {
            let report = selftest::run_selftest()?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report["passed"].as_bool().unwrap_or(false) {
                std::process::exit(1);
            }
            Ok(())
        }
        "selftest-gui" => {
            let state_file = args
                .get(2)
                .map(|s| s.as_str())
                .unwrap_or("sandbox_selftest_state.json");
            selftest::run_gui_fixture(state_file)
        }
        "selftest-audio" => {
            let duration_ms: u64 = args
                .get(2)
                .and_then(|s| s.parse().ok())
                .unwrap_or(1200);
            selftest::run_audio_fixture(duration_ms)
        }
        "run" => {
            let code = run_oneshot_exec(&args[2..])?;
            std::process::exit(code);
        }
        "status" => {
            let val = daemon::daemon_status()?;
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(())
        }
        other => {
            let code = cli::dispatch(other, &args[2..])?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
    }
}
