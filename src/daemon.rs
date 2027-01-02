//! Localhost TCP daemon for persistent multi-sandbox CLI sessions.
//!
//! Stores connection info & random bearer token in
//! `%LOCALAPPDATA%\Temp\sandbox_mcp\daemon.json`.

use crate::manager::SandboxManager;
use crate::mcp::call_tool;
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::mem::{size_of, zeroed};
use std::net::{TcpListener, TcpStream};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
};

const DEFAULT_PORT: u16 = 17892;
const DETACHED_PROCESS: u32 = 0x0000_0008;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub version: String,
    pub started_at: String,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub fn daemon_state_path() -> PathBuf {
    std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("Temp")
        .join("sandbox_mcp")
        .join("daemon.json")
}

fn read_daemon_info() -> Option<DaemonInfo> {
    let raw = std::fs::read_to_string(daemon_state_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_daemon_info(info: &DaemonInfo) -> Result<()> {
    let path = daemon_state_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(info)?)?;
    let _ = std::fs::rename(&tmp, &path).or_else(|_| {
        std::fs::copy(&tmp, &path).map(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    });
    Ok(())
}

fn remove_daemon_info() {
    let _ = std::fs::remove_file(daemon_state_path());
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn send_request(info: &DaemonInfo, payload: &Value, read_timeout_secs: u64) -> Result<Value> {
    let addr = format!("127.0.0.1:{}", info.port);
    let mut stream = TcpStream::connect_timeout(&addr.parse()?, Duration::from_millis(800))
        .with_context(|| format!("failed connecting to sandbox-mcp daemon at {addr}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(read_timeout_secs)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let mut line = serde_json::to_string(payload)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line)?;
    if n == 0 {
        bail!("daemon closed connection without responding");
    }
    Ok(serde_json::from_str(resp_line.trim())?)
}

fn ping_info(info: &DaemonInfo) -> bool {
    let req = json!({
        "token": info.token,
        "op": "ping"
    });
    send_request(info, &req, 2)
        .ok()
        .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
        .unwrap_or(false)
}

fn spawn_detached_daemon(port: Option<u16>) -> Result<()> {
    let exe = std::env::current_exe().context("failed locating current_exe")?;
    let mut cmd = format!("\"{}\" daemon --serve", exe.to_string_lossy());
    if let Some(p) = port {
        cmd.push_str(&format!(" --port {p}"));
    }
    let mut cmd_w = to_wide_null(&cmd);
    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };
    let flags = CREATE_NO_WINDOW | DETACHED_PROCESS;
    let ok = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmd_w.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            flags,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        bail!("failed spawning detached sandbox-mcp daemon");
    }
    unsafe {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(())
}

pub fn ensure_daemon_running() -> Result<DaemonInfo> {
    if let Some(info) = read_daemon_info() {
        if ping_info(&info) {
            return Ok(info);
        }
    }
    spawn_detached_daemon(None)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if let Some(info) = read_daemon_info() {
            if ping_info(&info) {
                return Ok(info);
            }
        }
        thread::sleep(Duration::from_millis(80));
    }
    bail!("timed out waiting for sandbox-mcp daemon to start")
}

pub fn start_daemon(port: Option<u16>) -> Result<Value> {
    if let Some(info) = read_daemon_info() {
        if ping_info(&info) {
            return Ok(json!({
                "ok": true,
                "already_running": true,
                "pid": info.pid,
                "port": info.port,
                "version": info.version,
                "state_file": daemon_state_path().to_string_lossy()
            }));
        }
    }
    spawn_detached_daemon(port)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if let Some(info) = read_daemon_info() {
            if ping_info(&info) {
                return Ok(json!({
                    "ok": true,
                    "already_running": false,
                    "pid": info.pid,
                    "port": info.port,
                    "version": info.version,
                    "state_file": daemon_state_path().to_string_lossy()
                }));
            }
        }
        thread::sleep(Duration::from_millis(80));
    }
    bail!("timed out waiting for sandbox-mcp daemon to start")
}

pub fn daemon_status() -> Result<Value> {
    let path = daemon_state_path();
    let Some(info) = read_daemon_info() else {
        return Ok(json!({
            "running": false,
            "state_file": path.to_string_lossy()
        }));
    };
    if !ping_info(&info) {
        return Ok(json!({
            "running": false,
            "stale_state_file": true,
            "pid": info.pid,
            "port": info.port,
            "state_file": path.to_string_lossy()
        }));
    }
    let sb_status = call_daemon_tool("sandbox_status", &json!({}))
        .map(|(v, _)| v)
        .unwrap_or_else(|e| json!({"error": e.to_string()}));
    Ok(json!({
        "running": true,
        "pid": info.pid,
        "port": info.port,
        "version": info.version,
        "started_at": info.started_at,
        "state_file": path.to_string_lossy(),
        "engine": sb_status
    }))
}

pub fn stop_daemon() -> Result<Value> {
    let Some(info) = read_daemon_info() else {
        return Ok(json!({"ok": true, "was_running": false}));
    };
    if !ping_info(&info) {
        remove_daemon_info();
        return Ok(json!({"ok": true, "was_running": false, "cleaned_stale": true}));
    }
    let req = json!({
        "token": info.token,
        "op": "shutdown"
    });
    let resp = send_request(&info, &req, 5)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && daemon_state_path().exists() {
        thread::sleep(Duration::from_millis(50));
    }
    Ok(json!({
        "ok": resp.get("ok").and_then(|b| b.as_bool()).unwrap_or(true),
        "was_running": true,
        "pid": info.pid,
        "port": info.port
    }))
}

pub fn call_daemon_tool(tool: &str, args: &Value) -> Result<(Value, Option<(String, String)>)> {
    let info = ensure_daemon_running()?;
    let req = json!({
        "token": info.token,
        "op": "tool",
        "tool": tool,
        "args": args
    });
    let resp = send_request(&info, &req, 600)?;
    if !resp.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
        let msg = resp
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown daemon error");
        return Err(anyhow!("{msg}"));
    }
    let result = resp.get("result").cloned().unwrap_or(json!({}));
    let img = resp.get("image").and_then(|im| {
        let mime = im.get("mime")?.as_str()?.to_string();
        let b64 = im.get("base64")?.as_str()?.to_string();
        Some((mime, b64))
    });
    Ok((result, img))
}

fn handle_client(
    mut stream: TcpStream,
    token: Arc<String>,
    mgr: Arc<SandboxManager>,
    shutdown: Arc<AtomicBool>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }

    let resp = match serde_json::from_str::<Value>(line.trim()) {
        Err(e) => json!({"ok": false, "error": format!("invalid JSON: {e}")}),
        Ok(req) => {
            let req_token = req.get("token").and_then(|v| v.as_str()).unwrap_or("");
            if !ct_eq(req_token, &token) {
                json!({"ok": false, "error": "unauthorized"})
            } else {
                let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("tool");
                match op {
                    "ping" => json!({
                        "ok": true,
                        "pid": std::process::id(),
                        "version": env!("CARGO_PKG_VERSION")
                    }),
                    "shutdown" => {
                        shutdown.store(true, Ordering::Release);
                        json!({"ok": true, "shutting_down": true})
                    }
                    "tool" => {
                        let tname = req.get("tool").and_then(|v| v.as_str()).unwrap_or("");
                        let targs = req.get("args").cloned().unwrap_or(json!({}));
                        match call_tool(&mgr, tname, &targs) {
                            Ok((val, maybe_img)) => {
                                let mut obj = json!({"ok": true, "result": val});
                                if let Some((mime, b64)) = maybe_img {
                                    obj.as_object_mut().unwrap().insert(
                                        "image".into(),
                                        json!({"mime": mime, "base64": b64}),
                                    );
                                }
                                obj
                            }
                            Err(e) => json!({"ok": false, "error": e.to_string()}),
                        }
                    }
                    other => json!({"ok": false, "error": format!("unknown op: {other}")}),
                }
            }
        }
    };

    let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| r#"{"ok":false,"error":"serialize failed"}"#.into());
    out.push('\n');
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

pub fn run_daemon_server(port: Option<u16>) -> Result<()> {
    let bind_port = port.unwrap_or(DEFAULT_PORT);
    let listener = match TcpListener::bind(("127.0.0.1", bind_port)) {
        Ok(l) => l,
        Err(_) if port.is_none() => TcpListener::bind(("127.0.0.1", 0))?,
        Err(e) => return Err(e.into()),
    };
    listener.set_nonblocking(true)?;
    let actual_port = listener.local_addr()?.port();
    let token = Arc::new(Uuid::new_v4().to_string());
    let info = DaemonInfo {
        pid: std::process::id(),
        port: actual_port,
        token: (*token).clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        started_at: Utc::now().to_rfc3339(),
    };
    write_daemon_info(&info)?;

    let mgr = Arc::new(SandboxManager::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();

    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let tok = token.clone();
                let m = mgr.clone();
                let sd = shutdown.clone();
                workers.push(thread::spawn(move || handle_client(stream, tok, m, sd)));
                // Prune finished handles periodically to avoid unbounded growth
                if workers.len() > 64 {
                    workers.retain(|h| !h.is_finished());
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(30));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(30));
            }
        }
    }

    for h in workers {
        let _ = h.join();
    }
    remove_daemon_info();
    // Explicit drop cleans up all active Job Objects & hidden desktops
    drop(mgr);
    Ok(())
}
