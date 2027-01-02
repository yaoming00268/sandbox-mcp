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

fn parse_csv4(s: &str) -> Result<[i32; 4]> {
    let parts: Vec<i32> = s
        .split(',')
        .map(|p| {
            p.trim()
                .parse::<i32>()
                .map_err(|e| anyhow::anyhow!("invalid int '{p}': {e}"))
        })
        .collect::<Result<_>>()?;
    if parts.len() != 4 {
        anyhow::bail!("expected 4 comma-separated integers (x,y,w,h)");
    }
    Ok([parts[0], parts[1], parts[2], parts[3]])
}

fn run_capture_cli(args: &[String]) -> Result<i32> {
    use models::CaptureRegion;
    use serde_json::{json, Map, Value};
    use std::path::Path;

    let mut mode: Option<String> = None;
    let mut sandbox_id: Option<String> = None;
    let mut hwnd: Option<u64> = None;
    let mut title_contains: Option<String> = None;
    let mut class_name: Option<String> = None;
    let mut pid: Option<u32> = None;
    let mut client_only = false;
    let mut fit_windows: Option<bool> = None;
    let mut rx: Option<i32> = None;
    let mut ry: Option<i32> = None;
    let mut rw: Option<i32> = None;
    let mut rh: Option<i32> = None;
    let mut rx1: Option<i32> = None;
    let mut ry1: Option<i32> = None;
    let mut rx2: Option<i32> = None;
    let mut ry2: Option<i32> = None;
    let mut relative_to: Option<String> = None;
    let mut coord_space = "pixel".to_string();
    let mut downscale = 1.0f32;
    let mut grid = false;
    let mut grid_normalized = false;
    let mut show_cursor = false;
    let mut out_path: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--local" => { i += 1; }
            "--sandbox" if i + 1 < args.len() => { sandbox_id = Some(args[i + 1].clone()); i += 2; }
            "--hwnd" if i + 1 < args.len() => { hwnd = Some(args[i + 1].parse()?); i += 2; }
            "--title" if i + 1 < args.len() => { title_contains = Some(args[i + 1].clone()); i += 2; }
            "--class" if i + 1 < args.len() => { class_name = Some(args[i + 1].clone()); i += 2; }
            "--pid" if i + 1 < args.len() => { pid = Some(args[i + 1].parse()?); i += 2; }
            "--client-only" => { client_only = true; i += 1; }
            "--fit-windows" => { fit_windows = Some(true); i += 1; }
            "--rect" | "--region" if i + 1 < args.len() => {
                let c = parse_csv4(&args[i + 1])?;
                rx = Some(c[0]); ry = Some(c[1]); rw = Some(c[2]); rh = Some(c[3]);
                i += 2;
            }
            "--x" if i + 1 < args.len() => { rx = Some(args[i + 1].parse()?); i += 2; }
            "--y" if i + 1 < args.len() => { ry = Some(args[i + 1].parse()?); i += 2; }
            "--w" if i + 1 < args.len() => { rw = Some(args[i + 1].parse()?); i += 2; }
            "--h" if i + 1 < args.len() => { rh = Some(args[i + 1].parse()?); i += 2; }
            "--x1" if i + 1 < args.len() => { rx1 = Some(args[i + 1].parse()?); i += 2; }
            "--y1" if i + 1 < args.len() => { ry1 = Some(args[i + 1].parse()?); i += 2; }
            "--x2" if i + 1 < args.len() => { rx2 = Some(args[i + 1].parse()?); i += 2; }
            "--y2" if i + 1 < args.len() => { ry2 = Some(args[i + 1].parse()?); i += 2; }
            "--relative-to" if i + 1 < args.len() => { relative_to = Some(args[i + 1].clone()); i += 2; }
            "--coord" if i + 1 < args.len() => { coord_space = args[i + 1].clone(); i += 2; }
            "--downscale" if i + 1 < args.len() => { downscale = args[i + 1].parse()?; i += 2; }
            "--grid" => { grid = true; i += 1; }
            "--grid-norm" => { grid = true; grid_normalized = true; i += 1; }
            "--show-cursor" => { show_cursor = true; i += 1; }
            "--out" if i + 1 < args.len() => { out_path = Some(args[i + 1].clone()); i += 2; }
            s if mode.is_none() && !s.starts_with('-') => {
                mode = Some(s.to_ascii_lowercase());
                i += 1;
            }
            other => anyhow::bail!("unknown capture flag: {other}"),
        }
    }

    let mode = mode.unwrap_or_else(|| "window".to_string());
    if !matches!(mode.as_str(), "window" | "fullscreen" | "desktop" | "region" | "rect") {
        cli::print_help(Some("capture"));
        return Ok(2);
    }

    let region = if rx1.is_some() || rx.is_some() {
        Some(CaptureRegion {
            x: rx,
            y: ry,
            w: rw,
            h: rh,
            x1: rx1,
            y1: ry1,
            x2: rx2,
            y2: ry2,
        })
    } else {
        None
    };

    if let Some(sid) = sandbox_id {
        let mut m = Map::new();
        m.insert("sandbox_id".into(), json!(sid));
        m.insert("mode".into(), json!(mode));
        if let Some(h) = hwnd { m.insert("hwnd".into(), json!(h)); }
        if let Some(t) = title_contains { m.insert("title_contains".into(), json!(t)); }
        if let Some(c) = class_name { m.insert("class_name".into(), json!(c)); }
        if let Some(p) = pid { m.insert("pid".into(), json!(p)); }
        if client_only { m.insert("client_only".into(), json!(true)); }
        if let Some(fw) = fit_windows { m.insert("fit_windows".into(), json!(fw)); }
        if let Some(r) = region { m.insert("region".into(), serde_json::to_value(r)?); }
        if let Some(rt) = relative_to { m.insert("relative_to".into(), json!(rt)); }
        m.insert("coord_space".into(), json!(coord_space));
        m.insert("downscale".into(), json!(downscale));
        if grid { m.insert("grid".into(), json!(true)); }
        if grid_normalized { m.insert("grid_normalized".into(), json!(true)); }
        if show_cursor { m.insert("show_cursor".into(), json!(true)); }
        if out_path.is_some() { m.insert("include_image".into(), json!(true)); }
        let (val, img) = daemon::call_daemon_tool("sandbox_screenshot", &Value::Object(m))?;
        if let (Some(path), Some((_, b64))) = (out_path.as_deref(), img) {
            use base64::Engine;
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
            if let Some(parent) = Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(path, bytes)?;
        }
        println!("{}", serde_json::to_string_pretty(&val)?);
        return Ok(0);
    }

    // Local direct capture on current thread's desktop (NEVER spawns a daemon!)
    let save_path = out_path.unwrap_or_else(|| {
        let dir = std::env::var("SANDBOX_MCP_SHOTS").unwrap_or_else(|_| ".".to_string());
        let fname = format!("capture_{mode}_{}.png", chrono::Utc::now().format("%H%M%S_%3f"));
        Path::new(&dir).join(fname).to_string_lossy().into_owned()
    });
    let res = win32_desk::capture_current_desktop(win32_desk::CaptureSpec {
        mode,
        hwnd,
        title_contains,
        class_name,
        pid,
        client_only,
        fit_windows,
        region,
        relative_to,
        coord_space,
        crop: None,
        save_path,
        downscale,
        annotate_elements: None,
        draw_grid: grid,
        grid_normalized,
        cursor_pos: if show_cursor { Some((0, 0)) } else { None },
        return_base64: false,
    })?;
    println!("{}", serde_json::to_string_pretty(&res)?);
    Ok(0)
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
        "capture" => {
            let code = run_capture_cli(&args[2..])?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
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
