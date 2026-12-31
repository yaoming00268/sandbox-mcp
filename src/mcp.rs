//! Compact JSON-RPC 2.0 MCP stdio server (14 orthogonal sandbox tools).

use crate::manager::SandboxManager;
use crate::models::{CreateSandboxRequest, CropRect, KeyboardRequest, MouseRequest};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};

fn tool_definitions() -> Value {
    json!([
        {
            "name": "sandbox_status",
            "description": "Report sandbox-mcp capabilities, active sandboxes, and zero-interference guarantees (never touches user cursor/focus/clipboard).",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "sandbox_create",
            "description": "Create a Win32 Job Object isolated sandbox (optional private hidden desktop via mode='desktop' so real GUI apps run & accept mouse clicks invisibly).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "cwd": { "type": "string" },
                    "root_dir": { "type": "string" },
                    "mode": { "type": "string", "enum": ["desktop", "offscreen", "console"], "default": "desktop" },
                    "ui_limits": { "type": "boolean", "default": true },
                    "memory_limit_mb": { "type": "integer" },
                    "process_limit": { "type": "integer" },
                    "priority": { "type": "string", "enum": ["idle", "below_normal", "normal"], "default": "below_normal" },
                    "use_win_fonts": { "type": "boolean", "default": true, "description": "Set false to strip QT_QPA_FONTDIR for fallback-font testing." },
                    "dpi_scale": { "type": "number", "description": "Optional QT_SCALE_FACTOR (e.g. 1.0, 1.25, 1.5)." },
                    "isolate_appdata": { "type": "boolean", "default": false },
                    "software_render": { "type": "boolean", "default": false, "description": "Enable software-rasterizer env hints (QT_OPENGL=software, QSG_RHI_BACKEND=software, SDL_RENDER_DRIVER=software, WebView2 SwiftShader, Mesa vars) AND attach sandbox_gl_mirror.dll so hardware OpenGL/WGL ICD apps capture non-white frames on a hidden desktop." },
                    "cargo_jobs": { "type": "integer", "default": 4 },
                    "env": { "type": "object" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_list",
            "description": "List all active sandboxes, running PID counts, and cached UI tag counts.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "sandbox_destroy",
            "description": "Terminate all processes in a sandbox Job Object (zero orphans), close its hidden desktop, and optionally remove files.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id"],
                "properties": {
                    "sandbox_id": { "type": "string" },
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
            "description": "Capture a window inside the hidden desktop via PrintWindow(PW_RENDERFULLCONTENT) with client-area uniform/white-frame detection, PrintWindow(0)/WM_PRINT/WM_PRINTCLIENT fallbacks, and sandbox OpenGL framebuffer mirror fallback (never leaks the user desktop via BitBlt).",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "hwnd": { "type": "integer" },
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
                    "include_image": { "type": "boolean", "default": false }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_mouse",
            "description": "Zero-interference window-relative mouse action inside the hidden desktop via PostMessageW/BM_CLICK (never moves the real user cursor).",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "action"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["click", "double_click", "right_click", "middle_click", "move", "down", "up", "drag", "scroll"] },
                    "hwnd": { "type": "integer" },
                    "tag": { "type": "integer" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "to_tag": { "type": "integer" },
                    "to_x": { "type": "integer" },
                    "to_y": { "type": "integer" },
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
            "description": "Zero-interference keyboard input (Unicode/Chinese text, named keys, or hotkeys) inside the hidden desktop via PostMessageW.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "action"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["type", "key", "hotkey"] },
                    "hwnd": { "type": "integer" },
                    "tag": { "type": "integer" },
                    "text": { "type": "string" },
                    "key": { "type": "string" },
                    "hotkey": { "type": "string" },
                    "post_delay_ms": { "type": "integer", "default": 30 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_batch",
            "description": "Execute a sequence of UI actions (click, drag, scroll, type, key, hotkey, wait, scan_ui, screenshot) in one turn with optional final screenshot and inline MCP image block.",
            "inputSchema": {
                "type": "object",
                "required": ["sandbox_id", "steps"],
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "steps": { "type": "array", "items": { "type": "object" } },
                    "final_screenshot": { "type": "boolean", "default": true },
                    "downscale": { "type": "number", "default": 1.0 },
                    "include_image": { "type": "boolean", "default": false, "description": "Return final_screenshot inline as an MCP image/png content block." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "sandbox_file_ops",
            "description": "List, read, write, or delete files strictly confined inside a sandbox's root directory. 'read' auto-detects image files (png/jpg/webp/gif/bmp) and returns an MCP image content block instead of garbled text; 'read_image' requires an image file.",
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

fn call_tool(mgr: &SandboxManager, name: &str, args: &Value) -> Result<(Value, Option<(String, String)>)> {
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
        "sandbox_list" => Ok((json!({"sandboxes": mgr.list()}), None)),
        "sandbox_destroy" => {
            let remove = args.get("remove_files").and_then(|v| v.as_bool()).unwrap_or(true);
            Ok((mgr.destroy(sb_id()?, remove)?, None))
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
            let hwnd = args.get("hwnd").and_then(|v| v.as_u64());
            let downscale = args.get("downscale").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
            let annotate = args.get("annotate").and_then(|v| v.as_bool()).unwrap_or(false);
            let inc_img = args.get("include_image").and_then(|v| v.as_bool()).unwrap_or(false);
            let crop = args.get("crop").and_then(|c| {
                Some(CropRect {
                    x: c.get("x")?.as_u64()? as u32,
                    y: c.get("y")?.as_u64()? as u32,
                    w: c.get("w")?.as_u64()? as u32,
                    h: c.get("h")?.as_u64()? as u32,
                })
            });
            let mut res = mgr.screenshot(sb_id()?, hwnd, downscale, crop, annotate, inc_img)?;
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
            let img = val
                .as_object_mut()
                .and_then(|m| {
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

pub fn run_stdio_server() -> Result<()> {
    let mgr = SandboxManager::new();
    let stdin = io::stdin();
    let mut stdout = io::stdout();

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
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                let _ = writeln!(stdout, "{err_resp}");
                let _ = stdout.flush();
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(json!({}));

        // Notifications have no id
        if id.is_none() {
            continue;
        }
        let id = id.unwrap();

        let response = match method {
            "initialize" => {
                let proto = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or("2024-11-05");
                json!({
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
                })
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions() }
            }),
            "tools/call" => {
                let tname = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let targs = params.get("arguments").cloned().unwrap_or(json!({}));
                match call_tool(&mgr, tname, &targs) {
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
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        if writeln!(stdout, "{response}").is_err() {
            break;
        }
        let _ = stdout.flush();
    }

    Ok(())
}
