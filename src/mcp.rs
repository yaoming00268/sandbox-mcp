//! Concurrent JSON-RPC 2.0 MCP stdio server (19 orthogonal sandbox & Computer Use tools).

use crate::daemon;
use crate::manager::SandboxManager;
use crate::models::{
    CaptureRegion, CaptureRequest, ClipboardRequest, CreateSandboxRequest, CropRect,
    KeyboardRequest, MouseRequest, ParallelTaskSpec, SandboxMode, WaitRequest, WindowOpRequest,
};
use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::thread;

fn tool_definitions() -> Value {
    json!([
        {
            "name": "sandbox_status",
            "description": "Report sandbox-mcp capabilities, active sandboxes, multi-sandbox/Computer Use flags, and zero-interference guarantees.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "sandbox_create",
            "description": "Create a Win32 Job Object isolated sandbox (supports project scoping, tags, reuse_if_exists, and private hidden desktop via mode='desktop').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "project": { "type": "string", "description": "Optional project scope for grouping multiple sandboxes." },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "reuse_if_exists": { "type": "boolean", "default": false, "description": "Reuse an active sandbox matching (project, name)." },
                    "cwd": { "type": "string" },
                    "root_dir": { "type": "string" },
                    "mode": { "type": "string", "enum": ["desktop", "offscreen", "console"], "default": "desktop" },
                    "ui_limits": { "type": "boolean", "default": true },
                    "memory_limit_mb": { "type": "integer" },
                    "process_limit": { "type": "integer" },
                    "priority": { "type": "string", "enum": ["idle", "below_normal", "normal"], "default": "below_normal" },
                    "use_win_fonts": { "type": "boolean", "default": true },
                    "dpi_scale": { "type": "number" },
                    "isolate_appdata": { "type": "boolean", "default": false },
                    "software_render": { "type": "boolean", "default": false },
                    "mute_audio": { "type": "boolean", "default": true, "description": "Mute audio output of processes inside this sandbox on the host desktop (WASAPI per-PID mute + WebView2/SDL hints; restores Windows mixer state cleanly on exit)." },
                    "cargo_jobs": { "type": "integer", "default": 4 },
                    "env": { "type": "object" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_list",
            "description": "List active sandboxes with optional filtering by project, tag, or mode.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "tag": { "type": "string" },
                    "mode": { "type": "string", "enum": ["desktop", "offscreen", "console"] }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_destroy",
            "description": "Destroy one sandbox (by id/name/project-name), multiple sandbox_ids, an entire project, or all sandboxes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "sandbox_ids": { "type": "array", "items": { "type": "string" } },
                    "project": { "type": "string" },
                    "all": { "type": "boolean", "default": false },
                    "remove_files": { "type": "boolean", "default": true }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_exec",
            "description": "Run a build/test/script synchronously inside the sandbox Job Object with timeout and pipe draining.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "cmd"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "cmd": { "type": "array", "items": { "type": "string" } },
                    "cwd": { "type": "string" },
                    "timeout_ms": { "type": "integer", "default": 120000 },
                    "max_output_bytes": { "type": "integer", "default": 65536 },
                    "env": { "type": "object" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_parallel_exec",
            "description": "Run multiple commands concurrently across isolated sandboxes (reusing existing sandbox_id or creating ephemeral sandboxes automatically).",
            "inputSchema": {
                "type": "object",
                "required": ["tasks"],
                "properties": {
                    "tasks": { "type": "array", "items": { "type": "object" } },
                    "max_concurrency": { "type": "integer", "default": 4 },
                    "fail_fast": { "type": "boolean", "default": false }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_launch",
            "description": "Launch a persistent GUI or daemon process onto the sandbox's private hidden desktop without stealing focus or appearing on the user's taskbar.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "cmd"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "cmd": { "type": "array", "items": { "type": "string" } },
                    "cwd": { "type": "string" },
                    "wait_for_window_ms": { "type": "integer", "default": 5000 },
                    "env": { "type": "object" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_windows",
            "description": "Enumerate top-level windows inside the sandbox's hidden desktop only.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "include_hidden": { "type": "boolean", "default": false }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_window",
            "description": "Zero-interference window management inside the hidden desktop (focus without SetForegroundWindow, move, resize, set_bounds, minimize, maximize, restore, close, info, find, read_text).",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "op"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "op": { "type": "string", "enum": ["focus", "move", "resize", "set_bounds", "minimize", "maximize", "restore", "close", "info", "find", "read_text"] },
                    "hwnd": { "type": "integer" },
                    "title_contains": { "type": "string" },
                    "class_name": { "type": "string" },
                    "pid": { "type": "integer" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "w": { "type": "integer" },
                    "h": { "type": "integer" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_scan_ui",
            "description": "Parse child controls of a sandbox window into Set-of-Marks numbered tags (#1, #2...) with window-relative rects; optionally saves an annotated PNG screenshot.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "hwnd": { "type": "integer" },
                    "include_static": { "type": "boolean", "default": false },
                    "annotate": { "type": "boolean", "default": true },
                    "downscale": { "type": "number", "default": 1.0 },
                    "include_image": { "type": "boolean", "default": false }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_screenshot",
            "description": "Built-in leak-free screenshot tool for hidden desktops supporting mode='window' (optional client_only), 'fullscreen'/'desktop' (virtual screen or tight fit_windows composite), and 'region' (xywh or x1y1x2y2, screen- or window-relative, pixel or normalized_1000 coords). Never leaks the host desktop via BitBlt.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "mode": { "type": "string", "enum": ["window", "fullscreen", "desktop", "region"], "description": "Screenshot mode (overrides scope if provided)." },
                    "scope": { "type": "string", "enum": ["window", "desktop", "fullscreen", "region"], "default": "window" },
                    "hwnd": { "type": "integer" },
                    "title_contains": { "type": "string" },
                    "class_name": { "type": "string" },
                    "pid": { "type": "integer" },
                    "client_only": { "type": "boolean", "default": false },
                    "fit_windows": { "type": "boolean", "description": "For fullscreen/desktop mode: true fits bounding box around visible windows; false captures full (0,0,screen_w,screen_h) canvas." },
                    "region": {
                        "type": "object",
                        "description": "Region rectangle: either {x, y, w, h} or {x1, y1, x2, y2}.",
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "w": { "type": "integer" },
                            "h": { "type": "integer" },
                            "x1": { "type": "integer" },
                            "y1": { "type": "integer" },
                            "x2": { "type": "integer" },
                            "y2": { "type": "integer" }
                        }
                    },
                    "relative_to": { "type": "string", "enum": ["screen", "window"] },
                    "coord_space": { "type": "string", "enum": ["pixel", "normalized_1000"], "default": "pixel" },
                    "save_path": { "type": "string", "description": "Optional sandbox-confined output PNG path." },
                    "downscale": { "type": "number", "default": 1.0 },
                    "crop": {
                        "type": "object",
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "w": { "type": "integer" },
                            "h": { "type": "integer" }
                        }
                    },
                    "annotate": { "type": "boolean", "default": false },
                    "grid": { "type": "boolean", "default": false },
                    "grid_normalized": { "type": "boolean", "default": false },
                    "show_cursor": { "type": "boolean", "default": false },
                    "include_image": { "type": "boolean", "default": false }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_mouse",
            "description": "Zero-interference mouse actions (pixel or normalized_1000 coords, or #tag): click, double_click, triple_click, right_click, middle_click, move, hover, down, up, drag, scroll, hscroll.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "action"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["click", "double_click", "triple_click", "right_click", "middle_click", "move", "hover", "down", "up", "drag", "scroll", "hscroll"] },
                    "hwnd": { "type": "integer" },
                    "tag": { "type": "integer" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "to_tag": { "type": "integer" },
                    "to_x": { "type": "integer" },
                    "to_y": { "type": "integer" },
                    "coord_space": { "type": "string", "enum": ["pixel", "normalized_1000"], "default": "pixel" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                    "clicks": { "type": "integer" },
                    "dwell_ms": { "type": "integer" },
                    "steps": { "type": "integer", "default": 8 },
                    "delta": { "type": "integer", "default": -120 },
                    "button_mode": { "type": "string", "enum": ["post", "auto", "bm_click"], "default": "post" },
                    "modifiers": { "type": "array", "items": { "type": "string" } },
                    "post_delay_ms": { "type": "integer", "default": 30 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_keyboard",
            "description": "Zero-interference keyboard input (full VK table + scan-code lParam): type, key, key_down, key_up, hotkey with repeat, clear_first, and char_delay_ms.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "action"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["type", "key", "key_down", "key_up", "hotkey"] },
                    "hwnd": { "type": "integer" },
                    "tag": { "type": "integer" },
                    "text": { "type": "string" },
                    "key": { "type": "string" },
                    "hotkey": { "type": "string" },
                    "repeat": { "type": "integer", "default": 1 },
                    "clear_first": { "type": "boolean", "default": false },
                    "char_delay_ms": { "type": "integer", "default": 0 },
                    "post_delay_ms": { "type": "integer", "default": 30 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_wait",
            "description": "Smart condition wait inside a sandbox: window (appear/gone), ui (control text/role), visual_change (frame diff), idle (visual settle), or exit (Job PIDs).",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "condition"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "condition": { "type": "string", "enum": ["window", "ui", "visual_change", "idle", "exit"] },
                    "hwnd": { "type": "integer" },
                    "title_contains": { "type": "string" },
                    "class_name": { "type": "string" },
                    "text_contains": { "type": "string" },
                    "role": { "type": "string" },
                    "pid": { "type": "integer" },
                    "gone": { "type": "boolean", "default": false },
                    "timeout_ms": { "type": "integer", "default": 10000 },
                    "poll_interval_ms": { "type": "integer", "default": 150 },
                    "threshold": { "type": "number", "default": 0.01 },
                    "stable_checks": { "type": "integer", "default": 3 },
                    "include_image": { "type": "boolean", "default": false },
                    "downscale": { "type": "number", "default": 1.0 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_clipboard",
            "description": "Per-sandbox isolated virtual clipboard (get, set, clear, paste, copy_control). Never touches the host Windows clipboard.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "op"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "op": { "type": "string", "enum": ["get", "set", "clear", "paste", "copy_control"] },
                    "text": { "type": "string" },
                    "hwnd": { "type": "integer" },
                    "tag": { "type": "integer" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_computer_use",
            "description": "Unified observe-act-observe Computer Use loop supporting single or multi-action batches, normalized_1000 coords, grid/cursor overlays, and inline PNG observation.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "action": { "type": "string" },
                    "actions": { "type": "array", "items": { "type": "object" } },
                    "hwnd": { "type": "integer" },
                    "tag": { "type": "integer" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "to_x": { "type": "integer" },
                    "to_y": { "type": "integer" },
                    "text": { "type": "string" },
                    "key": { "type": "string" },
                    "hotkey": { "type": "string" },
                    "coord_space": { "type": "string", "enum": ["pixel", "normalized_1000"], "default": "normalized_1000" },
                    "observe": { "type": "string", "enum": ["screenshot", "scan_ui", "none"], "default": "screenshot" },
                    "scope": { "type": "string", "enum": ["window", "desktop", "fullscreen", "region"], "default": "window" },
                    "client_only": { "type": "boolean", "default": false },
                    "region": {
                        "type": "object",
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "w": { "type": "integer" },
                            "h": { "type": "integer" },
                            "x1": { "type": "integer" },
                            "y1": { "type": "integer" },
                            "x2": { "type": "integer" },
                            "y2": { "type": "integer" }
                        }
                    },
                    "grid": { "type": "boolean", "default": false },
                    "grid_normalized": { "type": "boolean", "default": true },
                    "show_cursor": { "type": "boolean", "default": true },
                    "downscale": { "type": "number", "default": 1.0 },
                    "include_image": { "type": "boolean", "default": true }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_batch",
            "description": "Execute a sequence of UI actions (mouse, keyboard, window_*, clipboard_*, wait, wait_for, scan_ui, screenshot) in one turn with optional final screenshot.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "steps"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "steps": { "type": "array", "items": { "type": "object" } },
                    "final_screenshot": { "type": "boolean", "default": true },
                    "downscale": { "type": "number", "default": 1.0 },
                    "include_image": { "type": "boolean", "default": false }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_file_ops",
            "description": "List, read, write, or delete files strictly confined inside a sandbox's root directory ('read' auto-returns MCP image blocks for png/jpg/webp/gif/bmp).",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "op"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "op": { "type": "string", "enum": ["list", "read", "read_image", "write", "delete"] },
                    "path": { "type": "string", "default": "." },
                    "content": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_process",
            "description": "Inspect Job Object process list & peak memory stats, kill a specific PID inside the sandbox, or terminate all sandbox processes.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "op"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "op": { "type": "string", "enum": ["list", "stats", "kill", "kill_all"] },
                    "pid": { "type": "integer" }
                },
                "additionalProperties": false
            }
        }
    ])
}

fn parse_env_map(v: Option<&Value>) -> Option<HashMap<String, String>> {
    v.and_then(|x| x.as_object()).map(|m| {
        m.iter()
            .map(|(k, val)| {
                let s = val.as_str().map(String::from).unwrap_or_else(|| val.to_string());
                (k.clone(), s)
            })
            .collect()
    })
}

fn parse_cmd_vec(args: &Value) -> Result<Vec<String>> {
    let arr = args
        .get("cmd")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("missing required 'cmd' string array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str().ok_or_else(|| anyhow!("'cmd' entries must be strings"))?;
        out.push(s.to_string());
    }
    Ok(out)
}

fn parse_mode_opt(v: Option<&Value>) -> Option<SandboxMode> {
    match v.and_then(|x| x.as_str()) {
        Some("desktop") => Some(SandboxMode::Desktop),
        Some("offscreen") => Some(SandboxMode::Offscreen),
        Some("console") => Some(SandboxMode::Console),
        _ => None,
    }
}

pub fn call_tool(
    mgr: &Arc<SandboxManager>,
    name: &str,
    args: &Value,
) -> Result<(Value, Option<(String, String)>)> {
    let sb_id = || {
        args.get("sandbox_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing required 'sandbox_id'"))
    };

    match name {
        "sandbox_status" => Ok((mgr.status(), None)),
        "sandbox_create" => {
            let req: CreateSandboxRequest = serde_json::from_value(args.clone())?;
            Ok((serde_json::to_value(mgr.create(req)?)?, None))
        }
        "sandbox_list" => {
            let project = args.get("project").and_then(|v| v.as_str());
            let tag = args.get("tag").and_then(|v| v.as_str());
            let mode = parse_mode_opt(args.get("mode"));
            Ok((json!({"sandboxes": mgr.list_filtered(project, tag, mode)}), None))
        }
        "sandbox_destroy" => {
            let remove = args.get("remove_files").and_then(|v| v.as_bool()).unwrap_or(true);
            let single = args.get("sandbox_id").and_then(|v| v.as_str());
            let many: Option<Vec<String>> = args
                .get("sandbox_ids")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect());
            let project = args.get("project").and_then(|v| v.as_str());
            let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok((mgr.destroy_many(single, many.as_deref(), project, all, remove)?, None))
        }
        "sandbox_exec" => {
            let cmd = parse_cmd_vec(args)?;
            let cwd = args.get("cwd").and_then(|v| v.as_str());
            let timeout_ms = args.get("timeout_ms").and_then(|v| v.as_u64()).unwrap_or(120_000);
            let max_bytes = args.get("max_output_bytes").and_then(|v| v.as_u64()).unwrap_or(65_536) as usize;
            let extra_env = parse_env_map(args.get("env"));
            let res = mgr.exec(sb_id()?, &cmd, cwd, timeout_ms, max_bytes, extra_env.as_ref())?;
            Ok((serde_json::to_value(res)?, None))
        }
        "sandbox_parallel_exec" => {
            let tasks_val = args
                .get("tasks")
                .ok_or_else(|| anyhow!("missing required 'tasks' array"))?;
            let tasks: Vec<ParallelTaskSpec> = serde_json::from_value(tasks_val.clone())?;
            let max_conc = args.get("max_concurrency").and_then(|v| v.as_u64()).unwrap_or(4) as usize;
            let fail_fast = args.get("fail_fast").and_then(|v| v.as_bool()).unwrap_or(false);
            let res = mgr.parallel_exec(tasks, max_conc, fail_fast)?;
            Ok((serde_json::to_value(res)?, None))
        }
        "sandbox_launch" => {
            let cmd = parse_cmd_vec(args)?;
            let cwd = args.get("cwd").and_then(|v| v.as_str());
            let wait_ms = args.get("wait_for_window_ms").and_then(|v| v.as_u64()).unwrap_or(5_000);
            let extra_env = parse_env_map(args.get("env"));
            Ok((mgr.launch(sb_id()?, &cmd, cwd, wait_ms, extra_env.as_ref())?, None))
        }
        "sandbox_windows" => {
            let inc = args.get("include_hidden").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok((json!({"windows": mgr.list_windows(sb_id()?, inc)?}), None))
        }
        "sandbox_window" => {
            let req: WindowOpRequest = serde_json::from_value(args.clone())?;
            Ok((mgr.window_op(&req)?, None))
        }
        "sandbox_scan_ui" => {
            let hwnd = args.get("hwnd").and_then(|v| v.as_u64());
            let inc_static = args.get("include_static").and_then(|v| v.as_bool()).unwrap_or(false);
            let annotate = args.get("annotate").and_then(|v| v.as_bool()).unwrap_or(true);
            let downscale = args.get("downscale").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
            let inc_img = args.get("include_image").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut res = mgr.scan_ui(sb_id()?, hwnd, inc_static, annotate, downscale, inc_img)?;
            let img = res
                .screenshot
                .as_mut()
                .and_then(|s| s.image_base64.take())
                .map(|b64| ("image/png".to_string(), b64));
            Ok((serde_json::to_value(res)?, img))
        }
        "sandbox_screenshot" => {
            let mode = args
                .get("mode")
                .or_else(|| args.get("scope"))
                .and_then(|v| v.as_str())
                .unwrap_or("window")
                .to_string();
            let scope_opt = args.get("scope").and_then(|v| v.as_str());
            let fit_windows = args.get("fit_windows").and_then(|v| v.as_bool()).or_else(|| {
                if args.get("mode").is_none() && scope_opt == Some("desktop") {
                    Some(true)
                } else {
                    None
                }
            });
            let crop = args.get("crop").and_then(|c| {
                Some(CropRect {
                    x: c.get("x")?.as_u64()? as u32,
                    y: c.get("y")?.as_u64()? as u32,
                    w: c.get("w")?.as_u64()? as u32,
                    h: c.get("h")?.as_u64()? as u32,
                })
            });
            let region: Option<CaptureRegion> = args
                .get("region")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let mut res = mgr.capture(
                sb_id()?,
                &CaptureRequest {
                    mode,
                    hwnd: args.get("hwnd").and_then(|v| v.as_u64()),
                    title_contains: args.get("title_contains").and_then(|v| v.as_str()).map(String::from),
                    class_name: args.get("class_name").and_then(|v| v.as_str()).map(String::from),
                    pid: args.get("pid").and_then(|v| v.as_u64()).map(|n| n as u32),
                    client_only: args.get("client_only").and_then(|v| v.as_bool()).unwrap_or(false),
                    fit_windows,
                    region,
                    relative_to: args.get("relative_to").and_then(|v| v.as_str()).map(String::from),
                    coord_space: args
                        .get("coord_space")
                        .and_then(|v| v.as_str())
                        .unwrap_or("pixel")
                        .to_string(),
                    save_path: args.get("save_path").and_then(|v| v.as_str()).map(String::from),
                    crop,
                    downscale: args.get("downscale").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32,
                    annotate: args.get("annotate").and_then(|v| v.as_bool()).unwrap_or(false),
                    grid: args.get("grid").and_then(|v| v.as_bool()).unwrap_or(false),
                    grid_normalized: args.get("grid_normalized").and_then(|v| v.as_bool()).unwrap_or(false),
                    show_cursor: args.get("show_cursor").and_then(|v| v.as_bool()).unwrap_or(false),
                    include_image: args.get("include_image").and_then(|v| v.as_bool()).unwrap_or(false),
                },
            )?;
            let img = res
                .image_base64
                .take()
                .map(|b64| ("image/png".to_string(), b64));
            Ok((serde_json::to_value(res)?, img))
        }
        "sandbox_mouse" => {
            let req: MouseRequest = serde_json::from_value(args.clone())?;
            Ok((mgr.mouse(&req)?, None))
        }
        "sandbox_keyboard" => {
            let req: KeyboardRequest = serde_json::from_value(args.clone())?;
            Ok((mgr.keyboard(&req)?, None))
        }
        "sandbox_wait" => {
            let req: WaitRequest = serde_json::from_value(args.clone())?;
            let mut val = mgr.wait_for(&req)?;
            let img = val
                .get_mut("screenshot")
                .and_then(|s| s.as_object_mut())
                .and_then(|m| m.remove("image_base64"))
                .and_then(|v| v.as_str().map(|s| ("image/png".to_string(), s.to_string())));
            Ok((val, img))
        }
        "sandbox_clipboard" => {
            let req: ClipboardRequest = serde_json::from_value(args.clone())?;
            Ok((mgr.clipboard_op(&req)?, None))
        }
        "sandbox_computer_use" => {
            let mut val = mgr.computer_use(args)?;
            let img = val
                .get_mut("observation")
                .and_then(|obs| obs.as_object_mut())
                .and_then(|m| {
                    if let Some(b64) = m.remove("image_base64").and_then(|v| v.as_str().map(String::from)) {
                        Some(("image/png".to_string(), b64))
                    } else {
                        m.get_mut("screenshot")
                            .and_then(|s| s.as_object_mut())
                            .and_then(|sm| sm.remove("image_base64"))
                            .and_then(|v| v.as_str().map(|s| ("image/png".to_string(), s.to_string())))
                    }
                });
            Ok((val, img))
        }
        "sandbox_batch" => {
            let steps = args
                .get("steps")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("missing 'steps' array"))?;
            let final_shot = args.get("final_screenshot").and_then(|v| v.as_bool()).unwrap_or(true);
            let downscale = args.get("downscale").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
            let inc_img = args.get("include_image").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut val = mgr.batch(sb_id()?, steps, final_shot, downscale, inc_img)?;
            let img = val
                .get_mut("final_screenshot")
                .and_then(|s| s.as_object_mut())
                .and_then(|m| m.remove("image_base64"))
                .and_then(|v| v.as_str().map(|s| ("image/png".to_string(), s.to_string())));
            Ok((val, img))
        }
        "sandbox_file_ops" => {
            let op = args.get("op").and_then(|v| v.as_str()).ok_or_else(|| anyhow!("missing 'op'"))?;
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let content = args.get("content").and_then(|v| v.as_str());
            let mut val = mgr.file_ops(sb_id()?, op, path, content)?;
            let img = val.as_object_mut().and_then(|m| {
                let b64 = m.remove("image_base64")?.as_str()?.to_string();
                let mime = m
                    .get("mime_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("image/png")
                    .to_string();
                Some((mime, b64))
            });
            Ok((val, img))
        }
        "sandbox_process" => {
            let op = args.get("op").and_then(|v| v.as_str()).ok_or_else(|| anyhow!("missing 'op'"))?;
            let pid = args.get("pid").and_then(|v| v.as_u64()).map(|n| n as u32);
            Ok((mgr.process_op(sb_id()?, op, pid)?, None))
        }
        other => Err(anyhow!("unknown tool: {other}")),
    }
}

fn write_resp(out: &Arc<Mutex<io::Stdout>>, resp: &Value) {
    let mut guard = out.lock();
    let _ = writeln!(guard, "{resp}");
    let _ = guard.flush();
}

pub fn run_stdio_server(connect_daemon: bool) -> Result<()> {
    let mgr = Arc::new(SandboxManager::new());
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let stdin = io::stdin();
    let mut workers = Vec::new();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_resp(
                    &stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("Parse error: {e}") }
                    }),
                );
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(json!({}));

        if id.is_none() {
            continue;
        }
        let id = id.unwrap();

        match method {
            "initialize" => {
                let proto = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or("2024-11-05");
                write_resp(
                    &stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": proto,
                            "capabilities": { "tools": {} },
                            "serverInfo": {
                                "name": "sandbox-mcp",
                                "version": env!("CARGO_PKG_VERSION")
                            }
                        }
                    }),
                );
            }
            "ping" => write_resp(&stdout, &json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
            "tools/list" => write_resp(
                &stdout,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": tool_definitions() }
                }),
            ),
            "tools/call" => {
                let tname = params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let targs = params.get("arguments").cloned().unwrap_or(json!({}));
                let mgr_c = mgr.clone();
                let out_c = stdout.clone();
                workers.push(thread::spawn(move || {
                    let res = if connect_daemon {
                        daemon::call_daemon_tool(&tname, &targs)
                    } else {
                        call_tool(&mgr_c, &tname, &targs)
                    };
                    let resp = match res {
                        Ok((val, maybe_img)) => {
                            let mut content = vec![json!({
                                "type": "text",
                                "text": serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                            })];
                            if let Some((mime, b64)) = maybe_img {
                                content.push(json!({
                                    "type": "image",
                                    "data": b64,
                                    "mimeType": mime
                                }));
                            }
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "content": content, "isError": false }
                            })
                        }
                        Err(e) => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": format!("ERROR: {e}") }],
                                "isError": true
                            }
                        }),
                    };
                    write_resp(&out_c, &resp);
                }));
                if workers.len() > 64 {
                    workers.retain(|h| !h.is_finished());
                }
            }
            _ => write_resp(
                &stdout,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("Method not found: {method}") }
                }),
            ),
        }
    }

    for h in workers {
        let _ = h.join();
    }
    Ok(())
}
