//! Full CLI frontend for `sandbox-mcp` v0.2.0 (multi-sandbox & Computer Use).
//!
//! All stateful commands auto-start and communicate with the lightweight
//! localhost daemon (`127.0.0.1`) so sandboxes persist across CLI invocations.

use crate::daemon;
use anyhow::{anyhow, bail, Result};
use base64::Engine;
use serde_json::{json, Map, Value};
use std::path::Path;

pub fn print_help(topic: Option<&str>) {
    match topic {
        Some("create") => {
            println!("Usage: sandbox-mcp create [OPTIONS]
  --name NAME               Optional human-readable name
  --project PROJECT         Project scope for multi-sandbox grouping
  --tag TAG                 Tag (repeatable)
  --mode MODE               desktop | offscreen | console (default: desktop)
  --reuse                   Reuse existing sandbox with same project+name
  --cwd DIR                 Default working directory
  --root-dir DIR            Custom sandbox root directory
  --no-ui-limits            Disable Job Object UI restrictions
  --memory-mb MB            Job Object memory cap (MB)
  --process-limit N         Job Object max process count
  --priority LEVEL          idle | below_normal | normal
  --no-win-fonts            Strip QT_QPA_FONTDIR for fallback-font testing
  --dpi SCALE               QT_SCALE_FACTOR (e.g. 1.25, 1.5)
  --isolate-appdata         Redirect APPDATA/LOCALAPPDATA inside sandbox
  --software-render         Enable Mesa/SwiftShader + sandbox_gl_mirror.dll
  --unmute-audio            Allow sandbox audio on host speakers (muted by default)
  --cargo-jobs N            CARGO_BUILD_JOBS (default: 4)
  --env K=V                 Extra env var (repeatable)");
        }
        Some("parallel-run") => {
            println!("Usage: sandbox-mcp parallel-run [OPTIONS]
  --max-concurrency N       Max concurrent sandboxes (default: 4, cap: 16)
  --fail-fast               Stop launching remaining tasks on first failure
  --file JSON               Path to JSON array of ParallelTaskSpec objects
  --task \"PROJECT::CMD\"     Quick task (repeatable); PROJECT optional via \"::\"");
        }
        Some("capture") => {
            println!("Usage: sandbox-mcp capture <window|fullscreen|region> [OPTIONS]
  --local                   Capture directly on the current desktop (default inside sandbox)
  --sandbox ID              Route capture through daemon for target sandbox ID
  --hwnd H / --title S / --class S / --pid P
  --client-only             Window mode: crop away titlebar & borders
  --fit-windows             Fullscreen mode: tight bounding box around windows
  --rect x,y,w,h            Region mode rectangle (also accepts --x/--y/--w/--h or --x1/--y1/--x2/--y2)
  --relative-to screen|window
  --coord pixel|normalized_1000
  --downscale F / --grid / --grid-norm / --show-cursor
  --out FILE                Output PNG path");
        }
        Some("computer-use") => {
            println!("Usage: sandbox-mcp computer-use <ID> [--json JSON | --file JSON]
Runs a unified observe-act-observe Computer Use call via sandbox_computer_use.");
        }
        _ => {
            println!("sandbox-mcp {} — Windows Hidden-Desktop Multi-Sandbox & Computer Use CLI/MCP

Usage: sandbox-mcp <SUBCOMMAND> [OPTIONS]

Server & Lifecycle:
  mcp [--connect-daemon]    Run MCP stdio server (default when no args)
  daemon [start|stop|status] [--port N] [--serve]
  status                    Show daemon & active sandboxes status
  selftest                  Run hidden-desktop, CUA & parallel isolation self-test
  run [FLAGS] -- <cmd...>   One-shot ephemeral sandboxed command

Multi-Sandbox Management:
  create [OPTIONS]          Create a sandbox (supports --project, --tag, --reuse)
  list [--project P] [--tag T] [--mode M]
  destroy [ID] [--id ID...] [--project P] [--all] [--keep-files]
  exec <ID> [FLAGS] -- <cmd...>
  parallel-run [OPTIONS]    Run multiple tasks concurrently in isolated sandboxes
  launch <ID> [FLAGS] -- <cmd...>

Computer Use (Zero Host Interference):
  windows <ID> [--include-hidden]
  window <ID> <focus|move|resize|set-bounds|minimize|maximize|restore|close|info|find|read-text> [...]
  scan-ui <ID> [--hwnd H] [--include-static] [--no-annotate] [--downscale F] [--out FILE]
  capture <window|fullscreen|region> [--local | --sandbox ID] [--client-only] [--fit-windows] [--rect x,y,w,h] [--out FILE]
  screenshot <ID> [--mode window|fullscreen|region] [--scope ...] [--hwnd H] [--client-only] [--region x,y,w,h] [--grid] [--grid-norm] [--show-cursor] [--out FILE]
  mouse <ID> <action> [...] (click, double_click, triple_click, right_click, middle_click, move, hover, down, up, drag, scroll, hscroll)
  keyboard <ID> <type|key|key_down|key_up|hotkey> [...]
  wait <ID> <window|ui|visual_change|idle|exit> [...]
  clipboard <ID> <get|set|clear|paste|copy-control> [...]
  computer-use <ID> [--json JSON | --file JSON]
  batch <ID> --file JSON [--no-final-shot] [--downscale F]

Files & Processes:
  file <ID> <list|read|read-image|write|delete> [--path P] [--content C | --from-file F]
  process <ID> <list|stats|kill|kill-all> [--pid P]

Flags:
  -h, --help                Show help
  -V, --version             Show version", env!("CARGO_PKG_VERSION"));
        }
    }
}

fn split_env_kv(s: &str) -> Result<(String, String)> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| anyhow!("invalid --env '{s}', expected KEY=VALUE"))?;
    Ok((k.to_string(), v.to_string()))
}

fn save_image_if_requested(out_path: Option<&str>, img: Option<(String, String)>) -> Result<()> {
    if let (Some(path), Some((_, b64))) = (out_path, img) {
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(path, bytes)?;
    }
    Ok(())
}

fn print_json(val: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string())
    );
}

fn call_and_print(tool: &str, args: Value, out_img: Option<&str>) -> Result<Value> {
    let (val, img) = daemon::call_daemon_tool(tool, &args)?;
    save_image_if_requested(out_img, img)?;
    print_json(&val);
    Ok(val)
}

fn parse_csv_i32(s: &str) -> Result<Vec<i32>> {
    s.split(',')
        .map(|p| p.trim().parse::<i32>().map_err(|e| anyhow!("invalid int '{p}': {e}")))
        .collect()
}

fn split_simple_cmd(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for ch in line.chars() {
        match ch {
            '"' => in_quote = !in_quote,
            ' ' | '\t' if !in_quote => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub fn dispatch(sub: &str, args: &[String]) -> Result<i32> {
    match sub {
        "daemon" => {
            let mut action = "status".to_string();
            let mut port: Option<u16> = None;
            let mut serve = false;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "start" | "stop" | "status" => {
                        action = args[i].clone();
                        i += 1;
                    }
                    "--serve" => {
                        serve = true;
                        i += 1;
                    }
                    "--port" if i + 1 < args.len() => {
                        port = Some(args[i + 1].parse()?);
                        i += 2;
                    }
                    other => bail!("unknown daemon arg: {other}"),
                }
            }
            if serve {
                daemon::run_daemon_server(port)?;
                return Ok(0);
            }
            let val = match action.as_str() {
                "start" => daemon::start_daemon(port)?,
                "stop" => daemon::stop_daemon()?,
                _ => daemon::daemon_status()?,
            };
            print_json(&val);
            Ok(0)
        }
        "create" => {
            let mut m = Map::new();
            let mut tags = Vec::new();
            let mut env = Map::new();
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--name" if i + 1 < args.len() => { m.insert("name".into(), json!(args[i + 1])); i += 2; }
                    "--project" if i + 1 < args.len() => { m.insert("project".into(), json!(args[i + 1])); i += 2; }
                    "--tag" if i + 1 < args.len() => { tags.push(json!(args[i + 1])); i += 2; }
                    "--mode" if i + 1 < args.len() => { m.insert("mode".into(), json!(args[i + 1])); i += 2; }
                    "--reuse" => { m.insert("reuse_if_exists".into(), json!(true)); i += 1; }
                    "--cwd" if i + 1 < args.len() => { m.insert("cwd".into(), json!(args[i + 1])); i += 2; }
                    "--root-dir" if i + 1 < args.len() => { m.insert("root_dir".into(), json!(args[i + 1])); i += 2; }
                    "--no-ui-limits" => { m.insert("ui_limits".into(), json!(false)); i += 1; }
                    "--memory-mb" if i + 1 < args.len() => { m.insert("memory_limit_mb".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--process-limit" if i + 1 < args.len() => { m.insert("process_limit".into(), json!(args[i + 1].parse::<u32>()?)); i += 2; }
                    "--priority" if i + 1 < args.len() => { m.insert("priority".into(), json!(args[i + 1])); i += 2; }
                    "--no-win-fonts" => { m.insert("use_win_fonts".into(), json!(false)); i += 1; }
                    "--dpi" if i + 1 < args.len() => { m.insert("dpi_scale".into(), json!(args[i + 1].parse::<f64>()?)); i += 2; }
                    "--isolate-appdata" => { m.insert("isolate_appdata".into(), json!(true)); i += 1; }
                    "--software-render" => { m.insert("software_render".into(), json!(true)); i += 1; }
                    "--unmute-audio" => { m.insert("mute_audio".into(), json!(false)); i += 1; }
                    "--cargo-jobs" if i + 1 < args.len() => { m.insert("cargo_jobs".into(), json!(args[i + 1].parse::<u32>()?)); i += 2; }
                    "--env" if i + 1 < args.len() => {
                        let (k, v) = split_env_kv(&args[i + 1])?;
                        env.insert(k, json!(v));
                        i += 2;
                    }
                    other => bail!("unknown create flag: {other}"),
                }
            }
            if !tags.is_empty() { m.insert("tags".into(), Value::Array(tags)); }
            if !env.is_empty() { m.insert("env".into(), Value::Object(env)); }
            call_and_print("sandbox_create", Value::Object(m), None)?;
            Ok(0)
        }
        "list" => {
            let mut m = Map::new();
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--project" if i + 1 < args.len() => { m.insert("project".into(), json!(args[i + 1])); i += 2; }
                    "--tag" if i + 1 < args.len() => { m.insert("tag".into(), json!(args[i + 1])); i += 2; }
                    "--mode" if i + 1 < args.len() => { m.insert("mode".into(), json!(args[i + 1])); i += 2; }
                    other => bail!("unknown list flag: {other}"),
                }
            }
            call_and_print("sandbox_list", Value::Object(m), None)?;
            Ok(0)
        }
        "destroy" => {
            let mut m = Map::new();
            let mut ids = Vec::new();
            let mut remove_files = true;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--id" if i + 1 < args.len() => { ids.push(json!(args[i + 1])); i += 2; }
                    "--project" if i + 1 < args.len() => { m.insert("project".into(), json!(args[i + 1])); i += 2; }
                    "--all" => { m.insert("all".into(), json!(true)); i += 1; }
                    "--keep-files" => { remove_files = false; i += 1; }
                    s if !s.starts_with('-') => {
                        if !m.contains_key("sandbox_id") && ids.is_empty() {
                            m.insert("sandbox_id".into(), json!(s));
                        } else {
                            ids.push(json!(s));
                        }
                        i += 1;
                    }
                    other => bail!("unknown destroy flag: {other}"),
                }
            }
            if !ids.is_empty() { m.insert("sandbox_ids".into(), Value::Array(ids)); }
            m.insert("remove_files".into(), json!(remove_files));
            call_and_print("sandbox_destroy", Value::Object(m), None)?;
            Ok(0)
        }
        "exec" => {
            let id = args.first().ok_or_else(|| anyhow!("exec requires <sandbox_id>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            let mut env = Map::new();
            let mut cmd_start = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--" => { cmd_start = Some(i + 1); break; }
                    "--cwd" if i + 1 < args.len() => { m.insert("cwd".into(), json!(args[i + 1])); i += 2; }
                    "--timeout-ms" if i + 1 < args.len() => { m.insert("timeout_ms".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--max-bytes" if i + 1 < args.len() => { m.insert("max_output_bytes".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--env" if i + 1 < args.len() => {
                        let (k, v) = split_env_kv(&args[i + 1])?;
                        env.insert(k, json!(v));
                        i += 2;
                    }
                    _ => { cmd_start = Some(i); break; }
                }
            }
            let cmd = cmd_start.map(|s| args[s..].to_vec()).unwrap_or_default();
            if cmd.is_empty() { bail!("exec requires a command after '--'"); }
            m.insert("cmd".into(), json!(cmd));
            if !env.is_empty() { m.insert("env".into(), Value::Object(env)); }
            let val = call_and_print("sandbox_exec", Value::Object(m), None)?;
            Ok(val.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0) as i32)
        }
        "parallel-run" => {
            let mut tasks: Vec<Value> = Vec::new();
            let mut max_conc = 4u64;
            let mut fail_fast = false;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--max-concurrency" if i + 1 < args.len() => { max_conc = args[i + 1].parse()?; i += 2; }
                    "--fail-fast" => { fail_fast = true; i += 1; }
                    "--file" if i + 1 < args.len() => {
                        let raw = std::fs::read_to_string(&args[i + 1])?;
                        let v: Value = serde_json::from_str(&raw)?;
                        if let Some(arr) = v.as_array() {
                            tasks.extend(arr.clone());
                        } else if let Some(arr) = v.get("tasks").and_then(|x| x.as_array()) {
                            tasks.extend(arr.clone());
                        } else {
                            bail!("--file must contain a JSON array or {{\"tasks\": [...]}}");
                        }
                        i += 2;
                    }
                    "--task" if i + 1 < args.len() => {
                        let spec = &args[i + 1];
                        let (proj, cmd_str) = match spec.split_once("::") {
                            Some((p, c)) => (Some(p.trim().to_string()), c.trim()),
                            None => (None, spec.trim()),
                        };
                        let cmd = split_simple_cmd(cmd_str);
                        let mut create_obj = json!({"mode": "offscreen"});
                        if let Some(ref p) = proj {
                            create_obj.as_object_mut().unwrap().insert("project".into(), json!(p));
                        }
                        tasks.push(json!({
                            "task_id": format!("cli_task_{}", tasks.len()),
                            "create": create_obj,
                            "cmd": cmd,
                            "destroy_after": true
                        }));
                        i += 2;
                    }
                    other => bail!("unknown parallel-run flag: {other}"),
                }
            }
            if tasks.is_empty() { bail!("parallel-run requires --file or --task"); }
            let val = call_and_print(
                "sandbox_parallel_exec",
                json!({
                    "tasks": tasks,
                    "max_concurrency": max_conc,
                    "fail_fast": fail_fast
                }),
                None,
            )?;
            Ok(if val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) { 0 } else { 1 })
        }
        "launch" => {
            let id = args.first().ok_or_else(|| anyhow!("launch requires <sandbox_id>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            let mut env = Map::new();
            let mut cmd_start = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--" => { cmd_start = Some(i + 1); break; }
                    "--cwd" if i + 1 < args.len() => { m.insert("cwd".into(), json!(args[i + 1])); i += 2; }
                    "--wait-window-ms" if i + 1 < args.len() => { m.insert("wait_for_window_ms".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--env" if i + 1 < args.len() => {
                        let (k, v) = split_env_kv(&args[i + 1])?;
                        env.insert(k, json!(v));
                        i += 2;
                    }
                    _ => { cmd_start = Some(i); break; }
                }
            }
            let cmd = cmd_start.map(|s| args[s..].to_vec()).unwrap_or_default();
            if cmd.is_empty() { bail!("launch requires a command"); }
            m.insert("cmd".into(), json!(cmd));
            if !env.is_empty() { m.insert("env".into(), Value::Object(env)); }
            call_and_print("sandbox_launch", Value::Object(m), None)?;
            Ok(0)
        }
        "windows" => {
            let id = args.first().ok_or_else(|| anyhow!("windows requires <sandbox_id>"))?;
            let include_hidden = args[1..].iter().any(|a| a == "--include-hidden");
            call_and_print("sandbox_windows", json!({"sandbox_id": id, "include_hidden": include_hidden}), None)?;
            Ok(0)
        }
        "window" => {
            let id = args.first().ok_or_else(|| anyhow!("window requires <sandbox_id> <op>"))?;
            let op = args.get(1).ok_or_else(|| anyhow!("window requires <op>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            m.insert("op".into(), json!(op.replace('-', "_")));
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--hwnd" if i + 1 < args.len() => { m.insert("hwnd".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--title" if i + 1 < args.len() => { m.insert("title_contains".into(), json!(args[i + 1])); i += 2; }
                    "--class" if i + 1 < args.len() => { m.insert("class_name".into(), json!(args[i + 1])); i += 2; }
                    "--pid" if i + 1 < args.len() => { m.insert("pid".into(), json!(args[i + 1].parse::<u32>()?)); i += 2; }
                    "--x" if i + 1 < args.len() => { m.insert("x".into(), json!(args[i + 1].parse::<i32>()?)); i += 2; }
                    "--y" if i + 1 < args.len() => { m.insert("y".into(), json!(args[i + 1].parse::<i32>()?)); i += 2; }
                    "--w" if i + 1 < args.len() => { m.insert("w".into(), json!(args[i + 1].parse::<i32>()?)); i += 2; }
                    "--h" if i + 1 < args.len() => { m.insert("h".into(), json!(args[i + 1].parse::<i32>()?)); i += 2; }
                    other => bail!("unknown window flag: {other}"),
                }
            }
            call_and_print("sandbox_window", Value::Object(m), None)?;
            Ok(0)
        }
        "scan-ui" => {
            let id = args.first().ok_or_else(|| anyhow!("scan-ui requires <sandbox_id>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            let mut out: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--hwnd" if i + 1 < args.len() => { m.insert("hwnd".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--include-static" => { m.insert("include_static".into(), json!(true)); i += 1; }
                    "--no-annotate" => { m.insert("annotate".into(), json!(false)); i += 1; }
                    "--downscale" if i + 1 < args.len() => { m.insert("downscale".into(), json!(args[i + 1].parse::<f64>()?)); i += 2; }
                    "--out" if i + 1 < args.len() => { out = Some(args[i + 1].clone()); m.insert("include_image".into(), json!(true)); i += 2; }
                    other => bail!("unknown scan-ui flag: {other}"),
                }
            }
            call_and_print("sandbox_scan_ui", Value::Object(m), out.as_deref())?;
            Ok(0)
        }
        "screenshot" => {
            let id = args.first().ok_or_else(|| anyhow!("screenshot requires <sandbox_id>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            let mut out: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--mode" if i + 1 < args.len() => { m.insert("mode".into(), json!(args[i + 1])); i += 2; }
                    "--scope" if i + 1 < args.len() => { m.insert("scope".into(), json!(args[i + 1])); i += 2; }
                    "--hwnd" if i + 1 < args.len() => { m.insert("hwnd".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--title" if i + 1 < args.len() => { m.insert("title_contains".into(), json!(args[i + 1])); i += 2; }
                    "--class" if i + 1 < args.len() => { m.insert("class_name".into(), json!(args[i + 1])); i += 2; }
                    "--pid" if i + 1 < args.len() => { m.insert("pid".into(), json!(args[i + 1].parse::<u32>()?)); i += 2; }
                    "--client-only" => { m.insert("client_only".into(), json!(true)); i += 1; }
                    "--fit-windows" => { m.insert("fit_windows".into(), json!(true)); i += 1; }
                    "--region" | "--rect" if i + 1 < args.len() => {
                        let c = parse_csv_i32(&args[i + 1])?;
                        if c.len() != 4 { bail!("--region expects x,y,w,h"); }
                        m.insert("region".into(), json!({"x": c[0], "y": c[1], "w": c[2], "h": c[3]}));
                        if !m.contains_key("mode") {
                            m.insert("mode".into(), json!("region"));
                        }
                        i += 2;
                    }
                    "--relative-to" if i + 1 < args.len() => { m.insert("relative_to".into(), json!(args[i + 1])); i += 2; }
                    "--coord" if i + 1 < args.len() => { m.insert("coord_space".into(), json!(args[i + 1])); i += 2; }
                    "--downscale" if i + 1 < args.len() => { m.insert("downscale".into(), json!(args[i + 1].parse::<f64>()?)); i += 2; }
                    "--crop" if i + 1 < args.len() => {
                        let c = parse_csv_i32(&args[i + 1])?;
                        if c.len() != 4 { bail!("--crop expects x,y,w,h"); }
                        m.insert("crop".into(), json!({"x": c[0], "y": c[1], "w": c[2], "h": c[3]}));
                        i += 2;
                    }
                    "--annotate" => { m.insert("annotate".into(), json!(true)); i += 1; }
                    "--grid" => { m.insert("grid".into(), json!(true)); i += 1; }
                    "--grid-norm" => { m.insert("grid".into(), json!(true)); m.insert("grid_normalized".into(), json!(true)); i += 1; }
                    "--show-cursor" => { m.insert("show_cursor".into(), json!(true)); i += 1; }
                    "--out" if i + 1 < args.len() => { out = Some(args[i + 1].clone()); m.insert("include_image".into(), json!(true)); i += 2; }
                    other => bail!("unknown screenshot flag: {other}"),
                }
            }
            call_and_print("sandbox_screenshot", Value::Object(m), out.as_deref())?;
            Ok(0)
        }
        "mouse" => {
            let id = args.first().ok_or_else(|| anyhow!("mouse requires <sandbox_id> <action>"))?;
            let action = args.get(1).ok_or_else(|| anyhow!("mouse requires <action>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            m.insert("action".into(), json!(action));
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--hwnd" if i + 1 < args.len() => { m.insert("hwnd".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--tag" if i + 1 < args.len() => { m.insert("tag".into(), json!(args[i + 1].parse::<usize>()?)); i += 2; }
                    "--x" if i + 1 < args.len() => { m.insert("x".into(), json!(args[i + 1].parse::<i32>()?)); i += 2; }
                    "--y" if i + 1 < args.len() => { m.insert("y".into(), json!(args[i + 1].parse::<i32>()?)); i += 2; }
                    "--to-tag" if i + 1 < args.len() => { m.insert("to_tag".into(), json!(args[i + 1].parse::<usize>()?)); i += 2; }
                    "--to-x" if i + 1 < args.len() => { m.insert("to_x".into(), json!(args[i + 1].parse::<i32>()?)); i += 2; }
                    "--to-y" if i + 1 < args.len() => { m.insert("to_y".into(), json!(args[i + 1].parse::<i32>()?)); i += 2; }
                    "--coord" if i + 1 < args.len() => { m.insert("coord_space".into(), json!(args[i + 1])); i += 2; }
                    "--button" if i + 1 < args.len() => { m.insert("button".into(), json!(args[i + 1])); i += 2; }
                    "--direction" if i + 1 < args.len() => { m.insert("direction".into(), json!(args[i + 1])); i += 2; }
                    "--clicks" if i + 1 < args.len() => { m.insert("clicks".into(), json!(args[i + 1].parse::<i32>()?)); i += 2; }
                    "--delta" if i + 1 < args.len() => { m.insert("delta".into(), json!(args[i + 1].parse::<i32>()?)); i += 2; }
                    "--steps" if i + 1 < args.len() => { m.insert("steps".into(), json!(args[i + 1].parse::<u32>()?)); i += 2; }
                    "--dwell-ms" if i + 1 < args.len() => { m.insert("dwell_ms".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--button-mode" if i + 1 < args.len() => { m.insert("button_mode".into(), json!(args[i + 1])); i += 2; }
                    "--mod" if i + 1 < args.len() => {
                        let mods: Vec<Value> = args[i + 1].split(',').map(|s| json!(s.trim())).collect();
                        m.insert("modifiers".into(), Value::Array(mods));
                        i += 2;
                    }
                    other => bail!("unknown mouse flag: {other}"),
                }
            }
            call_and_print("sandbox_mouse", Value::Object(m), None)?;
            Ok(0)
        }
        "keyboard" => {
            let id = args.first().ok_or_else(|| anyhow!("keyboard requires <sandbox_id> <action>"))?;
            let action = args.get(1).ok_or_else(|| anyhow!("keyboard requires <action>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            m.insert("action".into(), json!(action));
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--hwnd" if i + 1 < args.len() => { m.insert("hwnd".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--tag" if i + 1 < args.len() => { m.insert("tag".into(), json!(args[i + 1].parse::<usize>()?)); i += 2; }
                    "--text" if i + 1 < args.len() => { m.insert("text".into(), json!(args[i + 1])); i += 2; }
                    "--key" if i + 1 < args.len() => { m.insert("key".into(), json!(args[i + 1])); i += 2; }
                    "--hotkey" if i + 1 < args.len() => { m.insert("hotkey".into(), json!(args[i + 1])); i += 2; }
                    "--repeat" if i + 1 < args.len() => { m.insert("repeat".into(), json!(args[i + 1].parse::<u32>()?)); i += 2; }
                    "--clear-first" => { m.insert("clear_first".into(), json!(true)); i += 1; }
                    "--char-delay-ms" if i + 1 < args.len() => { m.insert("char_delay_ms".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    other => bail!("unknown keyboard flag: {other}"),
                }
            }
            call_and_print("sandbox_keyboard", Value::Object(m), None)?;
            Ok(0)
        }
        "wait" => {
            let id = args.first().ok_or_else(|| anyhow!("wait requires <sandbox_id> <condition>"))?;
            let cond = args.get(1).ok_or_else(|| anyhow!("wait requires <condition>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            m.insert("condition".into(), json!(cond));
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--hwnd" if i + 1 < args.len() => { m.insert("hwnd".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--title" if i + 1 < args.len() => { m.insert("title_contains".into(), json!(args[i + 1])); i += 2; }
                    "--class" if i + 1 < args.len() => { m.insert("class_name".into(), json!(args[i + 1])); i += 2; }
                    "--text" if i + 1 < args.len() => { m.insert("text_contains".into(), json!(args[i + 1])); i += 2; }
                    "--role" if i + 1 < args.len() => { m.insert("role".into(), json!(args[i + 1])); i += 2; }
                    "--pid" if i + 1 < args.len() => { m.insert("pid".into(), json!(args[i + 1].parse::<u32>()?)); i += 2; }
                    "--gone" => { m.insert("gone".into(), json!(true)); i += 1; }
                    "--timeout-ms" if i + 1 < args.len() => { m.insert("timeout_ms".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--poll-ms" if i + 1 < args.len() => { m.insert("poll_interval_ms".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--threshold" if i + 1 < args.len() => { m.insert("threshold".into(), json!(args[i + 1].parse::<f64>()?)); i += 2; }
                    "--stable" if i + 1 < args.len() => { m.insert("stable_checks".into(), json!(args[i + 1].parse::<u32>()?)); i += 2; }
                    other => bail!("unknown wait flag: {other}"),
                }
            }
            let val = call_and_print("sandbox_wait", Value::Object(m), None)?;
            Ok(if val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) { 0 } else { 1 })
        }
        "clipboard" => {
            let id = args.first().ok_or_else(|| anyhow!("clipboard requires <sandbox_id> <op>"))?;
            let op = args.get(1).ok_or_else(|| anyhow!("clipboard requires <op>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            m.insert("op".into(), json!(op.replace('-', "_")));
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--text" if i + 1 < args.len() => { m.insert("text".into(), json!(args[i + 1])); i += 2; }
                    "--hwnd" if i + 1 < args.len() => { m.insert("hwnd".into(), json!(args[i + 1].parse::<u64>()?)); i += 2; }
                    "--tag" if i + 1 < args.len() => { m.insert("tag".into(), json!(args[i + 1].parse::<usize>()?)); i += 2; }
                    other => bail!("unknown clipboard flag: {other}"),
                }
            }
            call_and_print("sandbox_clipboard", Value::Object(m), None)?;
            Ok(0)
        }
        "computer-use" => {
            let id = args.first().ok_or_else(|| anyhow!("computer-use requires <sandbox_id>"))?;
            let mut payload = json!({"sandbox_id": id});
            let mut out: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--json" if i + 1 < args.len() => {
                        payload = serde_json::from_str(&args[i + 1])?;
                        if let Some(m) = payload.as_object_mut() {
                            m.entry("sandbox_id".to_string()).or_insert_with(|| json!(id));
                        }
                        i += 2;
                    }
                    "--file" if i + 1 < args.len() => {
                        let raw = std::fs::read_to_string(&args[i + 1])?;
                        payload = serde_json::from_str(&raw)?;
                        if let Some(m) = payload.as_object_mut() {
                            m.entry("sandbox_id".to_string()).or_insert_with(|| json!(id));
                        }
                        i += 2;
                    }
                    "--out" if i + 1 < args.len() => { out = Some(args[i + 1].clone()); i += 2; }
                    other => bail!("unknown computer-use flag: {other}"),
                }
            }
            call_and_print("sandbox_computer_use", payload, out.as_deref())?;
            Ok(0)
        }
        "batch" => {
            let id = args.first().ok_or_else(|| anyhow!("batch requires <sandbox_id> --file JSON"))?;
            let mut file: Option<String> = None;
            let mut final_shot = true;
            let mut downscale = 1.0f64;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--file" if i + 1 < args.len() => { file = Some(args[i + 1].clone()); i += 2; }
                    "--no-final-shot" => { final_shot = false; i += 1; }
                    "--downscale" if i + 1 < args.len() => { downscale = args[i + 1].parse()?; i += 2; }
                    other => bail!("unknown batch flag: {other}"),
                }
            }
            let raw = std::fs::read_to_string(file.ok_or_else(|| anyhow!("batch requires --file JSON"))?)?;
            let v: Value = serde_json::from_str(&raw)?;
            let steps = if v.is_array() { v } else { v.get("steps").cloned().unwrap_or(json!([])) };
            call_and_print(
                "sandbox_batch",
                json!({
                    "sandbox_id": id,
                    "steps": steps,
                    "final_screenshot": final_shot,
                    "downscale": downscale
                }),
                None,
            )?;
            Ok(0)
        }
        "file" => {
            let id = args.first().ok_or_else(|| anyhow!("file requires <sandbox_id> <op>"))?;
            let op = args.get(1).ok_or_else(|| anyhow!("file requires <op>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            m.insert("op".into(), json!(op.replace('-', "_")));
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--path" if i + 1 < args.len() => { m.insert("path".into(), json!(args[i + 1])); i += 2; }
                    "--content" if i + 1 < args.len() => { m.insert("content".into(), json!(args[i + 1])); i += 2; }
                    "--from-file" if i + 1 < args.len() => {
                        let c = std::fs::read_to_string(&args[i + 1])?;
                        m.insert("content".into(), json!(c));
                        i += 2;
                    }
                    other => bail!("unknown file flag: {other}"),
                }
            }
            call_and_print("sandbox_file_ops", Value::Object(m), None)?;
            Ok(0)
        }
        "process" => {
            let id = args.first().ok_or_else(|| anyhow!("process requires <sandbox_id> <op>"))?;
            let op = args.get(1).ok_or_else(|| anyhow!("process requires <op>"))?;
            let mut m = Map::new();
            m.insert("sandbox_id".into(), json!(id));
            m.insert("op".into(), json!(op.replace('-', "_")));
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--pid" if i + 1 < args.len() => { m.insert("pid".into(), json!(args[i + 1].parse::<u32>()?)); i += 2; }
                    other => bail!("unknown process flag: {other}"),
                }
            }
            call_and_print("sandbox_process", Value::Object(m), None)?;
            Ok(0)
        }
        other => {
            eprintln!("Unknown subcommand '{other}'. Run 'sandbox-mcp --help' for usage.");
            Ok(2)
        }
    }
}
