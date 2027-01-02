//! Sandbox lifecycle manager, isolated env builder, suspended Job-assigned
//! `CreateProcessW`, pipe-drained `exec`, persistent GUI `launch`, SoM cache,
//! batch automation, and sandbox-scoped file operations.

use crate::models::{
    CachedTag, CaptureRegion, CaptureRequest, CaptureResult, ClipboardRequest,
    CreateSandboxRequest, CropRect, ExecResult, JobStats, KeyboardRequest, MouseRequest,
    ParallelExecResult, ParallelTaskResult, ParallelTaskSpec, PriorityLevel, SandboxDirs,
    SandboxMode, SandboxSummary, ScanUiResult, WaitRequest, WindowInfo, WindowOpRequest,
};
use crate::win32_audio::{AudioGuardStats, AudioMuteGuard};
use crate::win32_desk::{CaptureSpec, HiddenDesktop, KeyboardEventSpec, MouseEventSpec, WindowOpSpec};
use crate::win32_job::SandboxJob;
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, ResumeThread, TerminateProcess, WaitForSingleObject,
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, PROCESS_INFORMATION, STARTF_USESHOWWINDOW,
    STARTF_USESTDHANDLES, STARTUPINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE;

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn quote_win_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg.chars().any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '"')) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn build_command_line(cmd: &[String]) -> Result<String> {
    if cmd.is_empty() {
        bail!("command list cannot be empty");
    }
    Ok(cmd.iter().map(|s| quote_win_arg(s)).collect::<Vec<_>>().join(" "))
}

fn sanitize_segment(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches(|c| c == '.' || c == '_');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn build_env_map(
    id: &str,
    name: &str,
    req: &CreateSandboxRequest,
    dirs: &SandboxDirs,
) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    for (k, v) in std::env::vars() {
        map.insert(k, v);
    }

    let set = |m: &mut HashMap<String, String>, key: &str, val: String| {
        // Remove case-insensitive existing entry so Windows env block has no duplicates
        let lower = key.to_ascii_lowercase();
        m.retain(|ek, _| ek.to_ascii_lowercase() != lower);
        m.insert(key.to_string(), val);
    };
    let remove = |m: &mut HashMap<String, String>, key: &str| {
        let lower = key.to_ascii_lowercase();
        m.retain(|ek, _| ek.to_ascii_lowercase() != lower);
    };

    set(&mut map, "TEMP", dirs.tmp.clone());
    set(&mut map, "TMP", dirs.tmp.clone());
    set(&mut map, "TMPDIR", dirs.tmp.clone());
    // Neutral v0.2.0 env vars
    set(&mut map, "SANDBOX_MCP_ID", id.to_string());
    set(&mut map, "SANDBOX_MCP_NAME", name.to_string());
    if let Some(ref proj) = req.project {
        set(&mut map, "SANDBOX_MCP_PROJECT", proj.clone());
    }
    set(&mut map, "SANDBOX_MCP_ROOT", dirs.root.clone());
    set(&mut map, "SANDBOX_MCP_BIN", dirs.bin.clone());
    set(&mut map, "SANDBOX_MCP_TMP", dirs.tmp.clone());
    set(&mut map, "SANDBOX_MCP_SHOTS", dirs.shots.clone());
    if let Ok(exe_path) = std::env::current_exe() {
        set(&mut map, "SANDBOX_MCP_EXE", exe_path.to_string_lossy().into_owned());
    }
    // Prepend `<root>/bin` to PATH so scripts inside the sandbox can call `sandbox-capture`.
    let path_key = map
        .keys()
        .find(|k| k.eq_ignore_ascii_case("PATH"))
        .cloned();
    let old_path = path_key
        .and_then(|k| map.get(&k).cloned())
        .unwrap_or_default();
    let new_path = if old_path.is_empty() {
        dirs.bin.clone()
    } else if old_path.to_ascii_lowercase().starts_with(&dirs.bin.to_ascii_lowercase()) {
        old_path
    } else {
        format!("{};{old_path}", dirs.bin)
    };
    set(&mut map, "PATH", new_path);
    // Legacy compatibility env vars preserved
    set(&mut map, "CHIERI_SANDBOX_MODE", "1".into());
    set(&mut map, "CHIERI_SANDBOX_ROOT", dirs.root.clone());
    set(&mut map, "CHIERI_MODELS_DIR", dirs.models.clone());
    set(&mut map, "CHIERI_CONFIG_DIR", dirs.config.clone());
    set(&mut map, "CHIERI_DROP_DIR", dirs.drop.clone());
    set(&mut map, "CARGO_BUILD_JOBS", req.cargo_jobs.max(1).to_string());
    set(&mut map, "PYTHONUTF8", "1".into());
    set(&mut map, "QT_LOGGING_RULES", "*.debug=false".into());

    if req.isolate_appdata {
        set(&mut map, "APPDATA", dirs.appdata.clone());
        set(&mut map, "LOCALAPPDATA", dirs.localappdata.clone());
    }

    match req.mode {
        SandboxMode::Offscreen => {
            set(&mut map, "QT_QPA_PLATFORM", "offscreen".into());
        }
        SandboxMode::Desktop => {
            set(&mut map, "QT_QPA_PLATFORM", "windows".into());
        }
        SandboxMode::Console => {
            remove(&mut map, "QT_QPA_PLATFORM");
        }
    }

    // Explicit font handling (fixes PowerShell empty-string re-injection bug)
    if req.use_win_fonts {
        let has_custom = req.env.keys().any(|k| k.eq_ignore_ascii_case("QT_QPA_FONTDIR"));
        if !has_custom {
            let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
            let fonts = Path::new(&windir).join("Fonts");
            if fonts.is_dir() {
                set(&mut map, "QT_QPA_FONTDIR", fonts.to_string_lossy().into_owned());
            }
        }
    } else {
        remove(&mut map, "QT_QPA_FONTDIR");
    }

    if let Some(scale) = req.dpi_scale {
        if scale.is_finite() && scale > 0.2 && scale <= 5.0 {
            set(&mut map, "QT_SCALE_FACTOR", format!("{scale:.2}"));
        }
    }

    for (k, v) in &req.env {
        if v.is_empty() && k.eq_ignore_ascii_case("QT_QPA_FONTDIR") {
            remove(&mut map, k);
        } else {
            set(&mut map, k, v.clone());
        }
    }

    if req.software_render {
        set(&mut map, "LIBGL_ALWAYS_SOFTWARE", "1".into());
        set(&mut map, "GALLIUM_DRIVER", "llvmpipe".into());
        set(&mut map, "QT_OPENGL", "software".into());
        set(&mut map, "QT_QUICK_BACKEND", "software".into());
        set(&mut map, "QSG_RHI_BACKEND", "software".into());
        set(&mut map, "QSG_RENDER_LOOP", "basic".into());
        set(&mut map, "SDL_RENDER_DRIVER", "software".into());

        let sw_flags = [
            "--disable-gpu",
            "--use-gl=angle",
            "--use-angle=swiftshader",
            "--enable-unsafe-swiftshader",
        ];
        let existing_key = map
            .keys()
            .find(|k| k.eq_ignore_ascii_case("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"))
            .cloned();
        let mut combined = existing_key
            .and_then(|k| map.get(&k).cloned())
            .unwrap_or_default();
        for flag in sw_flags {
            if !combined.split_whitespace().any(|tok| tok == flag) {
                if !combined.is_empty() {
                    combined.push(' ');
                }
                combined.push_str(flag);
            }
        }
        set(&mut map, "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", combined);
    }

    if req.mute_audio {
        set(&mut map, "SANDBOX_MCP_MUTE_AUDIO", "1".into());
        let has_sdl_audio = map.keys().any(|k| k.eq_ignore_ascii_case("SDL_AUDIODRIVER"));
        if !has_sdl_audio {
            set(&mut map, "SDL_AUDIODRIVER", "dummy".into());
        }
        let existing_key = map
            .keys()
            .find(|k| k.eq_ignore_ascii_case("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"))
            .cloned();
        let mut combined = existing_key
            .and_then(|k| map.get(&k).cloned())
            .unwrap_or_default();
        if !combined.split_whitespace().any(|tok| tok == "--mute-audio") {
            if !combined.is_empty() {
                combined.push(' ');
            }
            combined.push_str("--mute-audio");
        }
        set(&mut map, "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", combined);
    }

    map
}

fn detect_image_mime(path: &Path, bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"BM") {
        return Some("image/bmp");
    }
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("webp") => Some("image/webp"),
        Some("gif") => Some("image/gif"),
        Some("bmp") => Some("image/bmp"),
        _ => None,
    }
}

fn encode_image_file_response(target: &Path, bytes: &[u8], mime: &'static str) -> Result<Value> {
    use base64::Engine;
    const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
    if bytes.len() > MAX_IMAGE_BYTES {
        bail!(
            "image '{}' is {} bytes (exceeds {} MB limit)",
            target.display(),
            bytes.len(),
            MAX_IMAGE_BYTES / (1024 * 1024)
        );
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(json!({
        "ok": true,
        "path": target.to_string_lossy(),
        "size": bytes.len(),
        "mime_type": mime,
        "is_image": true,
        "image_base64": b64
    }))
}

fn encode_env_block(env_map: &HashMap<String, String>) -> Vec<u16> {
    let mut pairs: Vec<(&String, &String)> = env_map.iter().collect();
    pairs.sort_by_key(|(k, _)| k.to_ascii_lowercase());
    let mut wide = Vec::new();
    for (k, v) in pairs {
        let line = format!("{k}={v}");
        wide.extend(OsStr::new(&line).encode_wide());
        wide.push(0);
    }
    wide.push(0);
    wide
}

fn find_gl_mirror_dll() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let cand = dir.join("sandbox_gl_mirror.dll");
    if cand.is_file() {
        Some(cand)
    } else {
        None
    }
}

/// Load `sandbox_gl_mirror.dll` into a suspended child process before `ResumeThread`.
fn try_inject_gl_mirror(h_proc: HANDLE) -> Result<()> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::Memory::{
        VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
    };
    use windows_sys::Win32::System::Threading::CreateRemoteThread;

    extern "system" {
        fn WriteProcessMemory(
            h_process: HANDLE,
            lp_base_address: *mut std::ffi::c_void,
            lp_buffer: *const std::ffi::c_void,
            n_size: usize,
            lp_number_of_bytes_written: *mut usize,
        ) -> i32;
    }

    let Some(dll_path) = find_gl_mirror_dll() else {
        return Ok(());
    };
    let path_w = to_wide_null(&dll_path.to_string_lossy());
    let byte_len = path_w.len() * 2;

    unsafe {
        let remote = VirtualAllocEx(
            h_proc,
            std::ptr::null(),
            byte_len,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if remote.is_null() {
            bail!("VirtualAllocEx failed ({})", GetLastError());
        }
        let mut written = 0usize;
        if WriteProcessMemory(
            h_proc,
            remote,
            path_w.as_ptr() as *const _,
            byte_len,
            &mut written,
        ) == 0
        {
            VirtualFreeEx(h_proc, remote, 0, MEM_RELEASE);
            bail!("WriteProcessMemory failed ({})", GetLastError());
        }

        let k32 = GetModuleHandleW(to_wide_null("kernel32.dll").as_ptr());
        let Some(load_lib) = GetProcAddress(k32, b"LoadLibraryW\0".as_ptr()) else {
            VirtualFreeEx(h_proc, remote, 0, MEM_RELEASE);
            bail!("GetProcAddress(LoadLibraryW) failed");
        };
        type ThreadProc = unsafe extern "system" fn(*mut std::ffi::c_void) -> u32;
        let start: ThreadProc = std::mem::transmute(load_lib);
        let h_thread = CreateRemoteThread(
            h_proc,
            std::ptr::null(),
            0,
            Some(start),
            remote,
            0,
            std::ptr::null_mut(),
        );
        if h_thread.is_null() {
            VirtualFreeEx(h_proc, remote, 0, MEM_RELEASE);
            bail!("CreateRemoteThread failed ({})", GetLastError());
        }
        let _ = WaitForSingleObject(h_thread, 3000);
        CloseHandle(h_thread);
        VirtualFreeEx(h_proc, remote, 0, MEM_RELEASE);
    }
    Ok(())
}

fn priority_flag(p: PriorityLevel) -> u32 {
    match p {
        PriorityLevel::Idle => IDLE_PRIORITY_CLASS,
        PriorityLevel::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
        PriorityLevel::Normal => NORMAL_PRIORITY_CLASS,
    }
}

fn read_handle_to_vec(h: HANDLE, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    let mut read_bytes: u32 = 0;
    loop {
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::ReadFile(
                h,
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                &mut read_bytes,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || read_bytes == 0 {
            break;
        }
        let n = read_bytes as usize;
        if out.len() + n <= max_bytes {
            out.extend_from_slice(&buf[..n]);
        } else {
            let remain = max_bytes.saturating_sub(out.len());
            if remain > 0 {
                out.extend_from_slice(&buf[..remain]);
            }
            truncated = true;
            // Continue draining pipe so child never blocks on a full pipe buffer
        }
    }
    unsafe { CloseHandle(h) };
    (out, truncated)
}

pub struct SandboxInstance {
    pub id: String,
    pub name: String,
    pub project: Option<String>,
    pub tags: Vec<String>,
    pub mode: SandboxMode,
    pub ui_limits: bool,
    pub priority: PriorityLevel,
    pub use_win_fonts: bool,
    pub dpi_scale: Option<f64>,
    pub isolate_appdata: bool,
    pub software_render: bool,
    pub mute_audio: bool,
    pub cwd: Option<String>,
    pub dirs: SandboxDirs,
    pub env_map: HashMap<String, String>,
    pub created_at: String,
    pub last_used_at: String,
    pub virtual_clipboard: String,
    pub last_cursor: Option<(i32, i32)>,
    pub job: Arc<SandboxJob>,
    pub desktop: Option<HiddenDesktop>,
    pub cached_tags: HashMap<usize, CachedTag>,
    pub last_top_hwnd: Option<u64>,
}

impl SandboxInstance {
    pub fn touch(&mut self) {
        self.last_used_at = Utc::now().to_rfc3339();
    }

    pub fn summary(&self) -> SandboxSummary {
        let stats = self.job.stats();
        let window_count = self
            .desktop
            .as_ref()
            .and_then(|d| d.list_windows(false).ok())
            .map(|v| v.len())
            .unwrap_or(0);
        let peak_memory_mb = ((stats.peak_job_memory_bytes.max(stats.peak_process_memory_bytes)) as f64)
            / (1024.0 * 1024.0);
        SandboxSummary {
            sandbox_id: self.id.clone(),
            name: self.name.clone(),
            project: self.project.clone(),
            tags: self.tags.clone(),
            mode: self.mode,
            desktop_name: self.desktop.as_ref().map(|d| d.lp_desktop.clone()),
            ui_limits: self.ui_limits,
            priority: self.priority,
            use_win_fonts: self.use_win_fonts,
            dpi_scale: self.dpi_scale,
            isolate_appdata: self.isolate_appdata,
            software_render: self.software_render,
            mute_audio: self.mute_audio,
            cwd: self.cwd.clone(),
            dirs: self.dirs.clone(),
            created_at: self.created_at.clone(),
            last_used_at: self.last_used_at.clone(),
            active_pids: stats.active_processes as usize,
            window_count,
            peak_memory_mb: (peak_memory_mb * 100.0).round() / 100.0,
            cached_tags: self.cached_tags.len(),
        }
    }

    fn require_desktop(&self) -> Result<&HiddenDesktop> {
        self.desktop.as_ref().ok_or_else(|| {
            anyhow!(
                "sandbox '{}' is in {:?} mode without a hidden desktop; create it with mode='desktop'",
                self.id,
                self.mode
            )
        })
    }

    fn resolve_safe_sandbox_path(&self, rel_or_abs: &str) -> Result<PathBuf> {
        if rel_or_abs.contains('\0') {
            bail!("null byte in path");
        }
        let root_path = Path::new(&self.dirs.root);
        let root_canon = std::fs::canonicalize(root_path).unwrap_or_else(|_| root_path.to_path_buf());
        let cand = Path::new(rel_or_abs);
        let mut cur = if cand.is_absolute() {
            PathBuf::new()
        } else {
            root_canon.clone()
        };
        for comp in cand.components() {
            match comp {
                Component::Prefix(p) => cur.push(p.as_os_str()),
                Component::RootDir => cur.push(comp.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    if cur.exists() {
                        if let Ok(c) = std::fs::canonicalize(&cur) {
                            cur = c;
                        }
                    }
                    if !cur.pop() {
                        bail!("path escapes sandbox root");
                    }
                }
                Component::Normal(s) => {
                    cur.push(s);
                    if std::fs::symlink_metadata(&cur).is_ok() {
                        cur = std::fs::canonicalize(&cur)
                            .with_context(|| format!("canonicalize failed for {}", cur.display()))?;
                    }
                }
            }
        }
        let norm_root = root_canon.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
        let norm_root = norm_root.strip_prefix(r"\\?\").unwrap_or(&norm_root).trim_end_matches('\\').to_string();
        let norm_cur = cur.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
        let norm_cur = norm_cur.strip_prefix(r"\\?\").unwrap_or(&norm_cur).to_string();
        if norm_cur != norm_root && !norm_cur.starts_with(&(norm_root.clone() + r"\")) {
            bail!("path '{}' escapes sandbox root '{}'", rel_or_abs, self.dirs.root);
        }
        Ok(cur)
    }

    pub fn spawn_process(
        &self,
        cmd: &[String],
        cwd_override: Option<&str>,
        extra_env: Option<&HashMap<String, String>>,
        capture_output: bool,
        show_no_activate: bool,
    ) -> Result<(HANDLE, HANDLE, u32, Option<HANDLE>, Option<HANDLE>)> {
        let cmd_line = build_command_line(cmd)?;
        let mut cmd_w = to_wide_null(&cmd_line);

        let mut env_merged = self.env_map.clone();
        if let Some(extra) = extra_env {
            for (k, v) in extra {
                let lower = k.to_ascii_lowercase();
                env_merged.retain(|ek, _| ek.to_ascii_lowercase() != lower);
                if !(v.is_empty() && k.eq_ignore_ascii_case("QT_QPA_FONTDIR")) {
                    env_merged.insert(k.clone(), v.clone());
                }
            }
        }
        let env_block = encode_env_block(&env_merged);

        let effective_cwd = cwd_override.or(self.cwd.as_deref());
        let cwd_w = effective_cwd.map(to_wide_null);
        let desk_w = self.desktop.as_ref().map(|d| to_wide_null(&d.lp_desktop));

        let mut si: STARTUPINFOW = unsafe { zeroed() };
        si.cb = size_of::<STARTUPINFOW>() as u32;
        if let Some(ref dw) = desk_w {
            si.lpDesktop = dw.as_ptr() as *mut u16;
        }

        let mut out_rd: HANDLE = std::ptr::null_mut();
        let mut err_rd: HANDLE = std::ptr::null_mut();
        let mut out_wr: HANDLE = std::ptr::null_mut();
        let mut err_wr: HANDLE = std::ptr::null_mut();
        let mut inherit_handles = 0i32;

        if capture_output {
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: std::ptr::null_mut(),
                bInheritHandle: 1,
            };
            unsafe {
                if CreatePipe(&mut out_rd, &mut out_wr, &sa, 0) == 0 {
                    bail!("CreatePipe(stdout) failed (error {})", GetLastError());
                }
                if CreatePipe(&mut err_rd, &mut err_wr, &sa, 0) == 0 {
                    CloseHandle(out_rd);
                    CloseHandle(out_wr);
                    bail!("CreatePipe(stderr) failed (error {})", GetLastError());
                }
                SetHandleInformation(out_rd, HANDLE_FLAG_INHERIT, 0);
                SetHandleInformation(err_rd, HANDLE_FLAG_INHERIT, 0);
            }
            si.dwFlags |= STARTF_USESTDHANDLES;
            si.hStdOutput = out_wr;
            si.hStdError = err_wr;
            si.hStdInput = std::ptr::null_mut();
            inherit_handles = 1;
        }

        if show_no_activate {
            si.dwFlags |= STARTF_USESHOWWINDOW;
            si.wShowWindow = SW_SHOWNOACTIVATE as u16;
        }

        let mut flags = CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED | priority_flag(self.priority);
        if self.mode != SandboxMode::Desktop || capture_output {
            flags |= CREATE_NO_WINDOW;
        }

        let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };
        let ok = unsafe {
            CreateProcessW(
                std::ptr::null(),
                cmd_w.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                inherit_handles,
                flags,
                env_block.as_ptr() as *const _,
                cwd_w.as_ref().map(|v| v.as_ptr()).unwrap_or(std::ptr::null()),
                &si,
                &mut pi,
            )
        };

        if capture_output {
            unsafe {
                CloseHandle(out_wr);
                CloseHandle(err_wr);
            }
        }

        if ok == 0 {
            let err = unsafe { GetLastError() };
            if capture_output {
                unsafe {
                    CloseHandle(out_rd);
                    CloseHandle(err_rd);
                }
            }
            bail!("CreateProcessW failed (error {err}) for cmd: {cmd_line}");
        }

        // Assign to Job Object BEFORE resuming thread so zero escape window exists
        if let Err(e) = self.job.assign_process(pi.hProcess) {
            unsafe {
                TerminateProcess(pi.hProcess, 1);
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
                if capture_output {
                    CloseHandle(out_rd);
                    CloseHandle(err_rd);
                }
            }
            return Err(e);
        }

        // For hidden-desktop GUI apps with software_render enabled, attach the
        // lightweight GL framebuffer mirror DLL so hardware OpenGL/WGL ICDs
        // (which DWM skips on inactive desktops) can still be captured cleanly.
        if self.mode == SandboxMode::Desktop && self.software_render && !capture_output {
            let _ = try_inject_gl_mirror(pi.hProcess);
        }

        unsafe {
            ResumeThread(pi.hThread);
        }

        Ok((
            pi.hProcess,
            pi.hThread,
            pi.dwProcessId,
            if capture_output { Some(out_rd) } else { None },
            if capture_output { Some(err_rd) } else { None },
        ))
    }
}

pub struct SandboxManager {
    sandboxes: Mutex<HashMap<String, Arc<Mutex<SandboxInstance>>>>,
    audio_guard: AudioMuteGuard,
}

impl SandboxManager {
    pub fn new() -> Self {
        Self {
            sandboxes: Mutex::new(HashMap::new()),
            audio_guard: AudioMuteGuard::new(),
        }
    }

    pub fn audio_guard_stats(&self) -> AudioGuardStats {
        self.audio_guard.stats()
    }

    fn resolve_sb(&self, id_or_name: &str) -> Result<Arc<Mutex<SandboxInstance>>> {
        let guard = self.sandboxes.lock();
        if let Some(sb) = guard.get(id_or_name) {
            return Ok(sb.clone());
        }
        // Try project/name match
        if let Some((proj, name)) = id_or_name.split_once('/') {
            let mut hits: Vec<Arc<Mutex<SandboxInstance>>> = Vec::new();
            for sb_arc in guard.values() {
                let sb = sb_arc.lock();
                if sb.project.as_deref() == Some(proj) && sb.name == name {
                    hits.push(sb_arc.clone());
                }
            }
            if hits.len() == 1 {
                return Ok(hits.pop().unwrap());
            }
            if hits.len() > 1 {
                bail!("ambiguous sandbox selector '{id_or_name}' matched {} sandboxes", hits.len());
            }
        }
        // Try unique name match
        let mut name_hits: Vec<Arc<Mutex<SandboxInstance>>> = Vec::new();
        for sb_arc in guard.values() {
            let sb = sb_arc.lock();
            if sb.name == id_or_name {
                name_hits.push(sb_arc.clone());
            }
        }
        match name_hits.len() {
            1 => Ok(name_hits.pop().unwrap()),
            0 => Err(anyhow!("sandbox '{id_or_name}' not found")),
            n => bail!("ambiguous sandbox name '{id_or_name}' matched {n} sandboxes; use sandbox_id or project/name"),
        }
    }

    fn get_sb(&self, sandbox_id: &str) -> Result<Arc<Mutex<SandboxInstance>>> {
        let sb_arc = self.resolve_sb(sandbox_id)?;
        sb_arc.lock().touch();
        Ok(sb_arc)
    }

    pub fn status(&self) -> Value {
        let guard = self.sandboxes.lock();
        let summaries: Vec<SandboxSummary> = guard.values().map(|sb| sb.lock().summary()).collect();
        let win_sandbox_exe = Path::new(r"C:\Windows\System32\WindowsSandbox.exe").is_file();
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "win32_job_object_plus_hidden_desktop",
            "windows_sandbox_exe_present": win_sandbox_exe,
            "touches_user_cursor": false,
            "touches_user_focus": false,
            "touches_user_clipboard": false,
            "mutes_sandbox_audio_by_default": true,
            "touches_user_audio_mixer_persistently": false,
            "audio_guard": self.audio_guard.stats(),
            "active_sandboxes": summaries.len(),
            "supports_multi_sandbox": true,
            "supports_parallel_exec": true,
            "supports_computer_use": true,
            "sandboxes": summaries
        })
    }

    pub fn create(&self, req: CreateSandboxRequest) -> Result<SandboxSummary> {
        if req.reuse_if_exists {
            if let Some(ref target_name) = req.name {
                let guard = self.sandboxes.lock();
                for sb_arc in guard.values() {
                    let mut sb = sb_arc.lock();
                    if &sb.name == target_name && sb.project == req.project {
                        sb.touch();
                        return Ok(sb.summary());
                    }
                }
            }
        }

        let short = &Uuid::new_v4().to_string()[..8];
        let id = format!("sb_{short}");
        let name = req.name.clone().unwrap_or_else(|| id.clone());

        let base_tmp = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("Temp")
            .join("sandbox_mcp");
        let root_dir = req
            .root_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if let Some(ref proj) = req.project {
                    base_tmp.join(sanitize_segment(proj)).join(&id)
                } else {
                    base_tmp.join(&id)
                }
            });
        let dirs = SandboxDirs::from_root(&root_dir);
        dirs.ensure_all().context("failed creating sandbox directories")?;
        let shim_path = Path::new(&dirs.bin).join("sandbox-capture.cmd");
        let shim_body = "@echo off\r\n\"%SANDBOX_MCP_EXE%\" capture %* --local\r\n";
        let _ = std::fs::write(&shim_path, shim_body);

        let desktop = if req.mode == SandboxMode::Desktop {
            Some(HiddenDesktop::create(&format!("SandboxMcp_{short}"))?)
        } else {
            None
        };

        let job = Arc::new(SandboxJob::new(
            req.ui_limits,
            req.mode == SandboxMode::Desktop,
            req.memory_limit_mb,
            req.process_limit,
        )?);
        let mute_audio = req.mute_audio;

        let env_map = build_env_map(&id, &name, &req, &dirs);
        let now = Utc::now().to_rfc3339();
        let inst = SandboxInstance {
            id: id.clone(),
            name,
            project: req.project,
            tags: req.tags,
            mode: req.mode,
            ui_limits: req.ui_limits,
            priority: req.priority,
            use_win_fonts: req.use_win_fonts,
            dpi_scale: req.dpi_scale,
            isolate_appdata: req.isolate_appdata,
            software_render: req.software_render,
            mute_audio,
            cwd: req.cwd,
            dirs,
            env_map,
            created_at: now.clone(),
            last_used_at: now,
            virtual_clipboard: String::new(),
            last_cursor: None,
            job: job.clone(),
            desktop,
            cached_tags: HashMap::new(),
            last_top_hwnd: None,
        };
        let summary = inst.summary();
        if mute_audio {
            self.audio_guard.register_job(&id, job);
        }
        self.sandboxes.lock().insert(id, Arc::new(Mutex::new(inst)));
        Ok(summary)
    }

    pub fn list(&self) -> Vec<SandboxSummary> {
        self.list_filtered(None, None, None)
    }

    pub fn list_filtered(
        &self,
        project: Option<&str>,
        tag: Option<&str>,
        mode: Option<SandboxMode>,
    ) -> Vec<SandboxSummary> {
        self.sandboxes
            .lock()
            .values()
            .filter_map(|sb_arc| {
                let sb = sb_arc.lock();
                if let Some(p) = project {
                    if sb.project.as_deref() != Some(p) {
                        return None;
                    }
                }
                if let Some(t) = tag {
                    if !sb.tags.iter().any(|x| x == t) {
                        return None;
                    }
                }
                if let Some(m) = mode {
                    if sb.mode != m {
                        return None;
                    }
                }
                Some(sb.summary())
            })
            .collect()
    }

    pub fn destroy(&self, sandbox_id: &str, remove_files: bool) -> Result<Value> {
        let resolved_id = {
            let sb_arc = self.resolve_sb(sandbox_id)?;
            let id = sb_arc.lock().id.clone();
            id
        };
        let sb_arc = self
            .sandboxes
            .lock()
            .remove(&resolved_id)
            .ok_or_else(|| anyhow!("sandbox '{sandbox_id}' not found"))?;
        let root_dir = {
            let sb = sb_arc.lock();
            sb.job.terminate_all(1);
            sb.dirs.root.clone()
        };
        // Give audio service a moment to notice process exit, then restore mixer state cleanly
        thread::sleep(Duration::from_millis(40));
        self.audio_guard.unregister_job(&resolved_id);
        // Explicit drop terminates Job Object and joins hidden desktop worker thread
        drop(sb_arc);

        let mut removed = false;
        if remove_files {
            thread::sleep(Duration::from_millis(80));
            let _ = std::fs::remove_dir_all(&root_dir);
            removed = !Path::new(&root_dir).exists();
        }
        Ok(json!({
            "destroyed": true,
            "sandbox_id": resolved_id,
            "root_dir": root_dir,
            "files_removed": removed
        }))
    }

    pub fn destroy_many(
        &self,
        sandbox_id: Option<&str>,
        sandbox_ids: Option<&[String]>,
        project: Option<&str>,
        all: bool,
        remove_files: bool,
    ) -> Result<Value> {
        if let (Some(id), None, None, false) = (sandbox_id, sandbox_ids, project, all) {
            return self.destroy(id, remove_files);
        }
        let mut target_ids: Vec<String> = Vec::new();
        if all {
            target_ids = self.sandboxes.lock().keys().cloned().collect();
        } else {
            if let Some(id) = sandbox_id {
                let resolved = self.resolve_sb(id)?.lock().id.clone();
                if !target_ids.contains(&resolved) {
                    target_ids.push(resolved);
                }
            }
            if let Some(ids) = sandbox_ids {
                for id in ids {
                    if let Ok(sb_arc) = self.resolve_sb(id) {
                        let resolved = sb_arc.lock().id.clone();
                        if !target_ids.contains(&resolved) {
                            target_ids.push(resolved);
                        }
                    }
                }
            }
            if let Some(p) = project {
                let guard = self.sandboxes.lock();
                for (id, sb_arc) in guard.iter() {
                    if sb_arc.lock().project.as_deref() == Some(p) && !target_ids.contains(id) {
                        target_ids.push(id.clone());
                    }
                }
            }
        }
        let mut destroyed = Vec::new();
        let mut errors = Vec::new();
        for id in target_ids {
            match self.destroy(&id, remove_files) {
                Ok(v) => destroyed.push(v),
                Err(e) => errors.push(json!({"sandbox_id": id, "error": e.to_string()})),
            }
        }
        Ok(json!({
            "ok": errors.is_empty(),
            "destroyed_count": destroyed.len(),
            "destroyed": destroyed,
            "errors": errors
        }))
    }

    pub fn parallel_exec(
        &self,
        tasks: Vec<ParallelTaskSpec>,
        max_concurrency: usize,
        fail_fast: bool,
    ) -> Result<ParallelExecResult> {
        let total = tasks.len();
        if total == 0 {
            return Ok(ParallelExecResult {
                ok: true,
                total: 0,
                succeeded: 0,
                failed: 0,
                duration_ms: 0,
                results: Vec::new(),
            });
        }
        let workers = max_concurrency.max(1).min(16).min(total);
        let overall_start = Instant::now();
        let queue = Arc::new(Mutex::new(
            tasks
                .into_iter()
                .enumerate()
                .collect::<VecDeque<(usize, ParallelTaskSpec)>>(),
        ));
        let results_slot: Arc<Mutex<Vec<Option<ParallelTaskResult>>>> =
            Arc::new(Mutex::new(vec![None; total]));
        let aborted = Arc::new(AtomicBool::new(false));

        thread::scope(|scope| {
            for _ in 0..workers {
                let q = queue.clone();
                let slots = results_slot.clone();
                let ab = aborted.clone();
                scope.spawn(move || {
                    loop {
                        if fail_fast && ab.load(Ordering::Acquire) {
                            break;
                        }
                        let Some((idx, task)) = q.lock().pop_front() else {
                            break;
                        };
                        let tid = task
                            .task_id
                            .clone()
                            .unwrap_or_else(|| format!("task_{idx}"));
                        let t_start = Instant::now();
                        let (sb_id_res, is_ephemeral, proj) = if let Some(ref existing_id) = task.sandbox_id {
                            let resolved = self.resolve_sb(existing_id).map(|arc| {
                                let sb = arc.lock();
                                (sb.id.clone(), sb.project.clone())
                            });
                            match resolved {
                                Ok((rid, p)) => (Ok(rid), false, p),
                                Err(e) => (Err(e), false, None),
                            }
                        } else {
                            let mut creq = task.create.clone().unwrap_or_else(|| CreateSandboxRequest {
                                name: Some(tid.clone()),
                                project: None,
                                tags: vec!["parallel".into()],
                                reuse_if_exists: false,
                                cwd: task.cwd.clone(),
                                root_dir: None,
                                mode: SandboxMode::Offscreen,
                                ui_limits: true,
                                memory_limit_mb: None,
                                process_limit: None,
                                priority: PriorityLevel::BelowNormal,
                                use_win_fonts: true,
                                dpi_scale: None,
                                isolate_appdata: false,
                                software_render: false,
                                mute_audio: true,
                                cargo_jobs: 2,
                                env: HashMap::new(),
                            });
                            if creq.name.is_none() {
                                creq.name = Some(tid.clone());
                            }
                            let p = creq.project.clone();
                            (self.create(creq).map(|s| s.sandbox_id), true, p)
                        };

                        let task_result = match sb_id_res {
                            Err(e) => ParallelTaskResult {
                                task_id: tid,
                                sandbox_id: task.sandbox_id.clone(),
                                project: proj,
                                ok: false,
                                exit_code: -1,
                                timed_out: false,
                                duration_ms: t_start.elapsed().as_millis() as u64,
                                stdout: String::new(),
                                stderr: String::new(),
                                truncated: false,
                                error: Some(e.to_string()),
                            },
                            Ok(sid) => {
                                let exec_res = self.exec(
                                    &sid,
                                    &task.cmd,
                                    task.cwd.as_deref(),
                                    task.timeout_ms,
                                    task.max_output_bytes,
                                    if task.env.is_empty() { None } else { Some(&task.env) },
                                );
                                let should_destroy = task.destroy_after.unwrap_or(is_ephemeral);
                                if should_destroy {
                                    let _ = self.destroy(&sid, true);
                                }
                                match exec_res {
                                    Ok(er) => ParallelTaskResult {
                                        task_id: tid,
                                        sandbox_id: Some(sid),
                                        project: proj,
                                        ok: er.exit_code == 0 && !er.timed_out,
                                        exit_code: er.exit_code,
                                        timed_out: er.timed_out,
                                        duration_ms: er.duration_ms,
                                        stdout: er.stdout,
                                        stderr: er.stderr,
                                        truncated: er.truncated,
                                        error: None,
                                    },
                                    Err(e) => ParallelTaskResult {
                                        task_id: tid,
                                        sandbox_id: Some(sid),
                                        project: proj,
                                        ok: false,
                                        exit_code: -1,
                                        timed_out: false,
                                        duration_ms: t_start.elapsed().as_millis() as u64,
                                        stdout: String::new(),
                                        stderr: String::new(),
                                        truncated: false,
                                        error: Some(e.to_string()),
                                    },
                                }
                            }
                        };

                        if !task_result.ok && fail_fast {
                            ab.store(true, Ordering::Release);
                        }
                        slots.lock()[idx] = Some(task_result);
                    }
                });
            }
        });

        let results: Vec<ParallelTaskResult> = results_slot
            .lock()
            .drain(..)
            .enumerate()
            .map(|(i, opt)| {
                opt.unwrap_or_else(|| ParallelTaskResult {
                    task_id: format!("task_{i}"),
                    sandbox_id: None,
                    project: None,
                    ok: false,
                    exit_code: -1,
                    timed_out: false,
                    duration_ms: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    truncated: false,
                    error: Some("skipped due to fail_fast".into()),
                })
            })
            .collect();
        let succeeded = results.iter().filter(|r| r.ok).count();
        let failed = total - succeeded;
        Ok(ParallelExecResult {
            ok: failed == 0,
            total,
            succeeded,
            failed,
            duration_ms: overall_start.elapsed().as_millis() as u64,
            results,
        })
    }

    pub fn exec(
        &self,
        sandbox_id: &str,
        cmd: &[String],
        cwd: Option<&str>,
        timeout_ms: u64,
        max_output_bytes: usize,
        extra_env: Option<&HashMap<String, String>>,
    ) -> Result<ExecResult> {
        let sb_arc = self.get_sb(sandbox_id)?;
        let start = Instant::now();
        let (h_proc, h_thread, _pid, out_rd, err_rd) = {
            let sb = sb_arc.lock();
            let res = sb.spawn_process(cmd, cwd, extra_env, true, false)?;
            if sb.mute_audio {
                self.audio_guard.notify_process_spawn();
            }
            res
        };
        let out_h = out_rd.unwrap() as usize;
        let err_h = err_rd.unwrap() as usize;
        let limit = max_output_bytes.max(1024).min(4 * 1024 * 1024);

        let out_thread = thread::spawn(move || read_handle_to_vec(out_h as HANDLE, limit));
        let err_thread = thread::spawn(move || read_handle_to_vec(err_h as HANDLE, limit));

        let wait_ms = timeout_ms.min(u32::MAX as u64) as u32;
        let wait_res = unsafe { WaitForSingleObject(h_proc, wait_ms) };
        let timed_out = wait_res == WAIT_TIMEOUT;
        let mut exit_code = -1i32;
        if timed_out {
            unsafe { TerminateProcess(h_proc, 124) };
            let _ = unsafe { WaitForSingleObject(h_proc, 2000) };
            exit_code = 124;
        } else if wait_res == WAIT_OBJECT_0 {
            let mut raw_code: u32 = 0;
            unsafe { GetExitCodeProcess(h_proc, &mut raw_code) };
            exit_code = raw_code as i32;
        }
        unsafe {
            CloseHandle(h_thread);
            CloseHandle(h_proc);
        }

        let (out_bytes, out_trunc) = out_thread.join().unwrap_or_default();
        let (err_bytes, err_trunc) = err_thread.join().unwrap_or_default();

        Ok(ExecResult {
            exit_code,
            timed_out,
            duration_ms: start.elapsed().as_millis() as u64,
            stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&err_bytes).into_owned(),
            truncated: out_trunc || err_trunc,
        })
    }

    pub fn launch(
        &self,
        sandbox_id: &str,
        cmd: &[String],
        cwd: Option<&str>,
        wait_for_window_ms: u64,
        extra_env: Option<&HashMap<String, String>>,
    ) -> Result<Value> {
        let sb_arc = self.get_sb(sandbox_id)?;
        let pid = {
            let sb = sb_arc.lock();
            let (h_proc, h_thread, pid, _, _) = sb.spawn_process(cmd, cwd, extra_env, false, true)?;
            if sb.mute_audio {
                self.audio_guard.notify_process_spawn();
            }
            unsafe {
                CloseHandle(h_thread);
                CloseHandle(h_proc);
            }
            pid
        };

        let mut windows = Vec::new();
        if wait_for_window_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(wait_for_window_ms.min(30_000));
            while Instant::now() < deadline {
                let found = {
                    let sb = sb_arc.lock();
                    if let Some(d) = &sb.desktop {
                        d.list_windows(false)
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|w| w.pid == pid)
                            .collect::<Vec<_>>()
                    } else {
                        break;
                    }
                };
                if !found.is_empty() {
                    let mut sb = sb_arc.lock();
                    sb.last_top_hwnd = Some(found[0].hwnd);
                    windows = found;
                    break;
                }
                thread::sleep(Duration::from_millis(80));
            }
        }

        Ok(json!({
            "ok": true,
            "sandbox_id": sandbox_id,
            "pid": pid,
            "windows": windows,
            "touches_user_desktop": false
        }))
    }

    pub fn list_windows(&self, sandbox_id: &str, include_hidden: bool) -> Result<Vec<WindowInfo>> {
        let sb_arc = self.get_sb(sandbox_id)?;
        let sb = sb_arc.lock();
        sb.require_desktop()?.list_windows(include_hidden)
    }

    pub fn scan_ui(
        &self,
        sandbox_id: &str,
        hwnd: Option<u64>,
        include_static: bool,
        annotate: bool,
        downscale: f32,
        return_base64: bool,
    ) -> Result<ScanUiResult> {
        let sb_arc = self.get_sb(sandbox_id)?;
        let mut sb = sb_arc.lock();
        let (win, elements, screenshot) = {
            let desk = sb.require_desktop()?;
            let (win, elements) = desk.scan_ui(hwnd, include_static)?;
            let shot = if annotate {
                let fname = format!("scan_{}_{}.png", win.hwnd, Utc::now().format("%H%M%S_%3f"));
                let save_path = Path::new(&sb.dirs.shots).join(fname).to_string_lossy().into_owned();
                Some(desk.capture(
                    Some(win.hwnd),
                    save_path,
                    downscale,
                    None,
                    Some(elements.clone()),
                    false,
                    false,
                    sb.last_cursor,
                    return_base64,
                )?)
            } else {
                None
            };
            (win, elements, shot)
        };

        sb.last_top_hwnd = Some(win.hwnd);
        sb.cached_tags.clear();
        for el in &elements {
            sb.cached_tags.insert(
                el.tag,
                CachedTag {
                    tag: el.tag,
                    top_hwnd: win.hwnd,
                    hwnd: el.hwnd,
                    class_name: el.class_name.clone(),
                    center_x: el.center_x,
                    center_y: el.center_y,
                },
            );
        }

        Ok(ScanUiResult {
            hwnd: win.hwnd,
            title: win.title,
            window_rect: win.rect,
            elements,
            screenshot,
        })
    }

    pub fn screenshot(
        &self,
        sandbox_id: &str,
        hwnd: Option<u64>,
        downscale: f32,
        crop: Option<CropRect>,
        annotate: bool,
        return_base64: bool,
    ) -> Result<CaptureResult> {
        self.screenshot_ext(
            sandbox_id,
            hwnd,
            "window",
            downscale,
            crop,
            annotate,
            false,
            false,
            false,
            return_base64,
        )
    }

    pub fn capture(&self, sandbox_id: &str, req: &CaptureRequest) -> Result<CaptureResult> {
        let sb_arc = self.get_sb(sandbox_id)?;
        let sb = sb_arc.lock();
        let desk = sb.require_desktop()?;
        let mode_l = req.mode.trim().to_ascii_lowercase();
        let cursor_pos = if req.show_cursor { sb.last_cursor } else { None };
        let save_path = match req.save_path.as_deref() {
            Some(p) if !p.trim().is_empty() => sb
                .resolve_safe_sandbox_path(p)?
                .to_string_lossy()
                .into_owned(),
            _ => {
                let tag = match mode_l.as_str() {
                    "fullscreen" | "desktop" => "full",
                    "region" | "rect" => "region",
                    _ => "shot",
                };
                let fname = format!("{tag}_{}.png", Utc::now().format("%H%M%S_%3f"));
                Path::new(&sb.dirs.shots)
                    .join(fname)
                    .to_string_lossy()
                    .into_owned()
            }
        };
        let target_hwnd = if mode_l == "window"
            && req.title_contains.is_none()
            && req.class_name.is_none()
            && req.pid.is_none()
        {
            req.hwnd.or(sb.last_top_hwnd)
        } else {
            req.hwnd
        };
        let annotate_elements = if req.annotate && !req.client_only && mode_l == "window" {
            let (_, els) = desk.scan_ui(target_hwnd, false)?;
            Some(els)
        } else {
            None
        };
        desk.capture_unified(CaptureSpec {
            mode: mode_l,
            hwnd: target_hwnd,
            title_contains: req.title_contains.clone(),
            class_name: req.class_name.clone(),
            pid: req.pid,
            client_only: req.client_only,
            fit_windows: req.fit_windows,
            region: req.region.clone(),
            relative_to: req.relative_to.clone(),
            coord_space: req.coord_space.clone(),
            crop: req.crop.clone(),
            save_path,
            downscale: req.downscale,
            annotate_elements,
            draw_grid: req.grid,
            grid_normalized: req.grid_normalized,
            cursor_pos,
            return_base64: req.include_image,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn screenshot_ext(
        &self,
        sandbox_id: &str,
        hwnd: Option<u64>,
        scope: &str,
        downscale: f32,
        crop: Option<CropRect>,
        annotate: bool,
        grid: bool,
        grid_normalized: bool,
        show_cursor: bool,
        return_base64: bool,
    ) -> Result<CaptureResult> {
        let fit_windows = if scope.eq_ignore_ascii_case("desktop") {
            Some(true)
        } else if scope.eq_ignore_ascii_case("fullscreen") {
            Some(false)
        } else {
            None
        };
        self.capture(
            sandbox_id,
            &CaptureRequest {
                mode: scope.to_string(),
                hwnd,
                fit_windows,
                crop,
                downscale,
                annotate,
                grid,
                grid_normalized,
                show_cursor,
                include_image: return_base64,
                ..Default::default()
            },
        )
    }

    pub fn mouse(&self, req: &MouseRequest) -> Result<Value> {
        let sb_arc = self.get_sb(&req.sandbox_id)?;
        let (res, new_cursor, top_hwnd) = {
            let sb = sb_arc.lock();
            let desk = sb.require_desktop()?;

            let (top_hwnd, target_hwnd, rel_x, rel_y, effective_coord_space) =
                if let Some(tag) = req.tag {
                    let cached = sb
                        .cached_tags
                        .get(&tag)
                        .ok_or_else(|| anyhow!("tag #{tag} not found; call sandbox_scan_ui first"))?;
                    (
                        req.hwnd.unwrap_or(cached.top_hwnd),
                        Some(cached.hwnd),
                        cached.center_x,
                        cached.center_y,
                        "pixel".to_string(),
                    )
                } else {
                    let top = match req.hwnd.or(sb.last_top_hwnd) {
                        Some(h) => h,
                        None => {
                            let wins = desk.list_windows(false)?;
                            wins.first()
                                .ok_or_else(|| anyhow!("no visible window on sandbox desktop"))?
                                .hwnd
                        }
                    };
                    let (x, y, cs) = match (req.x, req.y) {
                        (Some(x), Some(y)) => (x, y, req.coord_space.clone()),
                        _ => {
                            if let Some((lx, ly)) = sb.last_cursor {
                                (lx, ly, "pixel".to_string())
                            } else {
                                return Err(anyhow!(
                                    "mouse requires either 'tag', 'x'+'y', or a prior cursor position"
                                ));
                            }
                        }
                    };
                    (top, None, x, y, cs)
                };

            let (to_rel_x, to_rel_y) = if let Some(to_tag) = req.to_tag {
                let c = sb
                    .cached_tags
                    .get(&to_tag)
                    .ok_or_else(|| anyhow!("to_tag #{to_tag} not found"))?;
                (Some(c.center_x), Some(c.center_y))
            } else {
                (req.to_x, req.to_y)
            };

            let r = desk.mouse(MouseEventSpec {
                action: req.action.clone(),
                top_hwnd,
                target_hwnd,
                rel_x,
                rel_y,
                to_rel_x,
                to_rel_y,
                coord_space: effective_coord_space,
                button: req.button.clone(),
                direction: req.direction.clone(),
                clicks: req.clicks,
                dwell_ms: req.dwell_ms,
                steps: req.steps,
                delta: req.delta.unwrap_or(-120),
                button_mode: req.button_mode.clone(),
                modifiers: req.modifiers.clone(),
                post_delay_ms: req.post_delay_ms,
            })?;
            let cx = r.get("rel_x").and_then(|v| v.as_i64()).map(|n| n as i32);
            let cy = r.get("rel_y").and_then(|v| v.as_i64()).map(|n| n as i32);
            let cur = cx.zip(cy);
            (r, cur, top_hwnd)
        };
        let mut sb = sb_arc.lock();
        sb.last_top_hwnd = Some(top_hwnd);
        if new_cursor.is_some() {
            sb.last_cursor = new_cursor;
        }
        Ok(res)
    }

    pub fn keyboard(&self, req: &KeyboardRequest) -> Result<Value> {
        let sb_arc = self.get_sb(&req.sandbox_id)?;
        let sb = sb_arc.lock();
        let desk = sb.require_desktop()?;

        let (top_hwnd, target_hwnd) = if let Some(tag) = req.tag {
            let cached = sb
                .cached_tags
                .get(&tag)
                .ok_or_else(|| anyhow!("tag #{tag} not found; call sandbox_scan_ui first"))?;
            (req.hwnd.unwrap_or(cached.top_hwnd), Some(cached.hwnd))
        } else {
            let top = match req.hwnd.or(sb.last_top_hwnd) {
                Some(h) => h,
                None => {
                    let wins = desk.list_windows(false)?;
                    wins.first()
                        .ok_or_else(|| anyhow!("no visible window on sandbox desktop"))?
                        .hwnd
                }
            };
            (top, req.hwnd)
        };

        desk.keyboard(KeyboardEventSpec {
            action: req.action.clone(),
            top_hwnd,
            target_hwnd,
            text: req.text.clone(),
            key: req.key.clone(),
            hotkey: req.hotkey.clone(),
            repeat: req.repeat,
            clear_first: req.clear_first,
            char_delay_ms: req.char_delay_ms,
            post_delay_ms: req.post_delay_ms,
        })
    }

    pub fn window_op(&self, req: &WindowOpRequest) -> Result<Value> {
        let sb_arc = self.get_sb(&req.sandbox_id)?;
        let res = {
            let sb = sb_arc.lock();
            let desk = sb.require_desktop()?;
            desk.window_op(WindowOpSpec {
                op: req.op.clone(),
                hwnd: req.hwnd,
                title_contains: req.title_contains.clone(),
                class_name: req.class_name.clone(),
                pid: req.pid,
                x: req.x,
                y: req.y,
                w: req.w,
                h: req.h,
            })?
        };
        if let Some(h) = res
            .get("window")
            .and_then(|w| w.get("hwnd"))
            .and_then(|v| v.as_u64())
        {
            sb_arc.lock().last_top_hwnd = Some(h);
        }
        Ok(res)
    }

    pub fn clipboard_op(&self, req: &ClipboardRequest) -> Result<Value> {
        let sb_arc = self.get_sb(&req.sandbox_id)?;
        let op = req.op.trim().to_ascii_lowercase();
        match op.as_str() {
            "get" => {
                let sb = sb_arc.lock();
                Ok(json!({
                    "ok": true,
                    "op": "get",
                    "text": sb.virtual_clipboard,
                    "len": sb.virtual_clipboard.len(),
                    "touches_user_clipboard": false
                }))
            }
            "set" => {
                let text = req.text.clone().unwrap_or_default();
                let mut sb = sb_arc.lock();
                sb.virtual_clipboard = text.clone();
                Ok(json!({
                    "ok": true,
                    "op": "set",
                    "len": text.len(),
                    "touches_user_clipboard": false
                }))
            }
            "clear" => {
                let mut sb = sb_arc.lock();
                sb.virtual_clipboard.clear();
                Ok(json!({
                    "ok": true,
                    "op": "clear",
                    "touches_user_clipboard": false
                }))
            }
            "paste" => {
                let text = {
                    let sb = sb_arc.lock();
                    sb.virtual_clipboard.clone()
                };
                let kb = KeyboardRequest {
                    sandbox_id: req.sandbox_id.clone(),
                    action: "type".into(),
                    hwnd: req.hwnd,
                    tag: req.tag,
                    text: Some(text.clone()),
                    key: None,
                    hotkey: None,
                    repeat: 1,
                    clear_first: false,
                    char_delay_ms: 0,
                    post_delay_ms: 30,
                };
                let kb_res = self.keyboard(&kb)?;
                Ok(json!({
                    "ok": true,
                    "op": "paste",
                    "pasted_len": text.len(),
                    "keyboard": kb_res,
                    "touches_user_clipboard": false
                }))
            }
            "copy_control" | "copy-control" => {
                let target_hwnd = {
                    let sb = sb_arc.lock();
                    if let Some(tag) = req.tag {
                        let cached = sb
                            .cached_tags
                            .get(&tag)
                            .ok_or_else(|| anyhow!("tag #{tag} not found; call sandbox_scan_ui first"))?;
                        cached.hwnd
                    } else {
                        req.hwnd.or(sb.last_top_hwnd).ok_or_else(|| {
                            anyhow!("copy_control requires 'tag' or 'hwnd'")
                        })?
                    }
                };
                let wres = self.window_op(&WindowOpRequest {
                    sandbox_id: req.sandbox_id.clone(),
                    op: "read_text".into(),
                    hwnd: Some(target_hwnd),
                    title_contains: None,
                    class_name: None,
                    pid: None,
                    x: None,
                    y: None,
                    w: None,
                    h: None,
                })?;
                let text = wres
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                sb_arc.lock().virtual_clipboard = text.clone();
                Ok(json!({
                    "ok": true,
                    "op": "copy_control",
                    "hwnd": target_hwnd,
                    "text": text,
                    "touches_user_clipboard": false
                }))
            }
            other => bail!("unsupported clipboard op: {other}"),
        }
    }

    pub fn wait_for(&self, req: &WaitRequest) -> Result<Value> {
        let sb_arc = self.get_sb(&req.sandbox_id)?;
        let cond = req.condition.trim().to_ascii_lowercase();
        let timeout = Duration::from_millis(req.timeout_ms.clamp(100, 120_000));
        let poll = Duration::from_millis(req.poll_interval_ms.clamp(30, 5_000));
        let start = Instant::now();
        let deadline = start + timeout;

        match cond.as_str() {
            "window" => {
                let title_l = req.title_contains.as_deref().map(|s| s.to_ascii_lowercase());
                let class_l = req.class_name.as_deref().map(|s| s.to_ascii_lowercase());
                loop {
                    let matches: Vec<WindowInfo> = {
                        let sb = sb_arc.lock();
                        let desk = sb.require_desktop()?;
                        desk.list_windows(false)?
                            .into_iter()
                            .filter(|w| {
                                if let Some(h) = req.hwnd {
                                    if w.hwnd != h {
                                        return false;
                                    }
                                }
                                if let Some(p) = req.pid {
                                    if w.pid != p {
                                        return false;
                                    }
                                }
                                if let Some(ref t) = title_l {
                                    if !w.title.to_ascii_lowercase().contains(t) {
                                        return false;
                                    }
                                }
                                if let Some(ref c) = class_l {
                                    if !w.class_name.to_ascii_lowercase().contains(c) {
                                        return false;
                                    }
                                }
                                true
                            })
                            .collect()
                    };
                    let satisfied = if req.gone {
                        matches.is_empty()
                    } else {
                        !matches.is_empty()
                    };
                    if satisfied {
                        if let Some(first) = matches.first() {
                            sb_arc.lock().last_top_hwnd = Some(first.hwnd);
                        }
                        return Ok(json!({
                            "ok": true,
                            "condition": "window",
                            "gone": req.gone,
                            "waited_ms": start.elapsed().as_millis() as u64,
                            "windows": matches
                        }));
                    }
                    if Instant::now() >= deadline {
                        return Ok(json!({
                            "ok": false,
                            "timed_out": true,
                            "condition": "window",
                            "gone": req.gone,
                            "waited_ms": start.elapsed().as_millis() as u64,
                            "windows": matches
                        }));
                    }
                    thread::sleep(poll);
                }
            }
            "ui" => {
                let text_l = req.text_contains.as_deref().map(|s| s.to_ascii_lowercase());
                let role_l = req.role.as_deref().map(|s| s.to_ascii_lowercase());
                loop {
                    let scan = self.scan_ui(&req.sandbox_id, req.hwnd, true, false, 1.0, false)?;
                    let hits: Vec<_> = scan
                        .elements
                        .into_iter()
                        .filter(|e| {
                            if let Some(ref t) = text_l {
                                if !e.text.to_ascii_lowercase().contains(t) {
                                    return false;
                                }
                            }
                            if let Some(ref r) = role_l {
                                if e.role.to_ascii_lowercase() != *r {
                                    return false;
                                }
                            }
                            true
                        })
                        .collect();
                    let satisfied = if req.gone { hits.is_empty() } else { !hits.is_empty() };
                    if satisfied {
                        return Ok(json!({
                            "ok": true,
                            "condition": "ui",
                            "gone": req.gone,
                            "hwnd": scan.hwnd,
                            "waited_ms": start.elapsed().as_millis() as u64,
                            "elements": hits
                        }));
                    }
                    if Instant::now() >= deadline {
                        return Ok(json!({
                            "ok": false,
                            "timed_out": true,
                            "condition": "ui",
                            "gone": req.gone,
                            "waited_ms": start.elapsed().as_millis() as u64
                        }));
                    }
                    thread::sleep(poll);
                }
            }
            "visual_change" | "visual-change" => {
                let base = {
                    let sb = sb_arc.lock();
                    sb.require_desktop()?.capture_rgba(req.hwnd.or(sb.last_top_hwnd))?
                };
                let threshold = req.threshold.max(0.0005);
                loop {
                    thread::sleep(poll);
                    let cur = {
                        let sb = sb_arc.lock();
                        sb.require_desktop()?.capture_rgba(req.hwnd.or(sb.last_top_hwnd))?
                    };
                    let diff = base.diff_ratio(&cur);
                    if diff >= threshold {
                        let shot = if req.include_image {
                            Some(self.screenshot_ext(
                                &req.sandbox_id,
                                req.hwnd,
                                "window",
                                req.downscale,
                                None,
                                false,
                                false,
                                false,
                                false,
                                true,
                            )?)
                        } else {
                            None
                        };
                        return Ok(json!({
                            "ok": true,
                            "condition": "visual_change",
                            "diff_ratio": diff,
                            "threshold": threshold,
                            "waited_ms": start.elapsed().as_millis() as u64,
                            "screenshot": shot
                        }));
                    }
                    if Instant::now() >= deadline {
                        return Ok(json!({
                            "ok": false,
                            "timed_out": true,
                            "condition": "visual_change",
                            "diff_ratio": diff,
                            "threshold": threshold,
                            "waited_ms": start.elapsed().as_millis() as u64
                        }));
                    }
                }
            }
            "idle" => {
                let mut prev = {
                    let sb = sb_arc.lock();
                    sb.require_desktop()?.capture_rgba(req.hwnd.or(sb.last_top_hwnd))?
                };
                let threshold = req.threshold.max(0.0005);
                let needed = req.stable_checks.max(1);
                let mut streak = 0u32;
                loop {
                    thread::sleep(poll);
                    let cur = {
                        let sb = sb_arc.lock();
                        sb.require_desktop()?.capture_rgba(req.hwnd.or(sb.last_top_hwnd))?
                    };
                    let diff = prev.diff_ratio(&cur);
                    if diff <= threshold {
                        streak += 1;
                        if streak >= needed {
                            return Ok(json!({
                                "ok": true,
                                "condition": "idle",
                                "diff_ratio": diff,
                                "stable_checks": streak,
                                "waited_ms": start.elapsed().as_millis() as u64
                            }));
                        }
                    } else {
                        streak = 0;
                    }
                    prev = cur;
                    if Instant::now() >= deadline {
                        return Ok(json!({
                            "ok": false,
                            "timed_out": true,
                            "condition": "idle",
                            "stable_checks": streak,
                            "waited_ms": start.elapsed().as_millis() as u64
                        }));
                    }
                }
            }
            "exit" => {
                loop {
                    let pids = sb_arc.lock().job.list_pids();
                    let alive = match req.pid {
                        Some(p) => pids.contains(&p),
                        None => !pids.is_empty(),
                    };
                    if !alive {
                        return Ok(json!({
                            "ok": true,
                            "condition": "exit",
                            "pid": req.pid,
                            "waited_ms": start.elapsed().as_millis() as u64
                        }));
                    }
                    if Instant::now() >= deadline {
                        return Ok(json!({
                            "ok": false,
                            "timed_out": true,
                            "condition": "exit",
                            "pid": req.pid,
                            "remaining_pids": pids,
                            "waited_ms": start.elapsed().as_millis() as u64
                        }));
                    }
                    thread::sleep(poll);
                }
            }
            other => bail!("unsupported wait condition: {other}"),
        }
    }

    pub fn computer_use(&self, args: &Value) -> Result<Value> {
        let sandbox_id = args
            .get("sandbox_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing required 'sandbox_id'"))?;
        let coord_space = args
            .get("coord_space")
            .and_then(|v| v.as_str())
            .unwrap_or("normalized_1000");
        let observe = args
            .get("observe")
            .and_then(|v| v.as_str())
            .unwrap_or("screenshot");
        let scope = args.get("scope").and_then(|v| v.as_str()).unwrap_or("window");
        let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(false);
        let grid_norm = args
            .get("grid_normalized")
            .and_then(|v| v.as_bool())
            .unwrap_or(coord_space.eq_ignore_ascii_case("normalized_1000"));
        let show_cursor = args.get("show_cursor").and_then(|v| v.as_bool()).unwrap_or(true);
        let downscale = args.get("downscale").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
        let include_image = args.get("include_image").and_then(|v| v.as_bool()).unwrap_or(true);

        let steps: Vec<Value> = if let Some(arr) = args.get("actions").and_then(|v| v.as_array()) {
            arr.iter()
                .map(|item| {
                    let mut obj = item.clone();
                    if let Some(m) = obj.as_object_mut() {
                        m.entry("coord_space".to_string())
                            .or_insert_with(|| json!(coord_space));
                    }
                    obj
                })
                .collect()
        } else if args.get("action").and_then(|v| v.as_str()).is_some() {
            let mut single = args.clone();
            if let Some(m) = single.as_object_mut() {
                m.entry("coord_space".to_string())
                    .or_insert_with(|| json!(coord_space));
            }
            vec![single]
        } else {
            Vec::new()
        };

        let batch_res = if !steps.is_empty() {
            self.batch(sandbox_id, &steps, false, downscale, false)?
        } else {
            json!({"ok": true, "completed_steps": 0, "results": []})
        };

        let mut out = json!({
            "ok": batch_res.get("ok").and_then(|v| v.as_bool()).unwrap_or(true),
            "sandbox_id": sandbox_id,
            "coord_space": coord_space,
            "batch": batch_res
        });

        match observe.to_ascii_lowercase().as_str() {
            "screenshot" | "screen" => {
                let hwnd = args.get("hwnd").and_then(|v| v.as_u64());
                let region: Option<CaptureRegion> = args
                    .get("region")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                let client_only = args.get("client_only").and_then(|v| v.as_bool()).unwrap_or(false);
                let mode = if region.is_some() && scope == "window" {
                    "region".to_string()
                } else {
                    scope.to_string()
                };
                let shot = self.capture(
                    sandbox_id,
                    &CaptureRequest {
                        mode,
                        hwnd,
                        client_only,
                        region,
                        coord_space: coord_space.to_string(),
                        downscale,
                        grid,
                        grid_normalized: grid_norm,
                        show_cursor,
                        include_image,
                        ..Default::default()
                    },
                )?;
                out.as_object_mut()
                    .unwrap()
                    .insert("observation".into(), serde_json::to_value(shot)?);
            }
            "scan_ui" | "scan-ui" => {
                let hwnd = args.get("hwnd").and_then(|v| v.as_u64());
                let scan = self.scan_ui(sandbox_id, hwnd, true, true, downscale, include_image)?;
                out.as_object_mut()
                    .unwrap()
                    .insert("observation".into(), serde_json::to_value(scan)?);
            }
            _ => {}
        }
        Ok(out)
    }

    pub fn batch(
        &self,
        sandbox_id: &str,
        steps: &[Value],
        final_screenshot: bool,
        downscale: f32,
        include_image: bool,
    ) -> Result<Value> {
        let mut results = Vec::with_capacity(steps.len());
        for (idx, step) in steps.iter().enumerate() {
            let action = step
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let step_res: Result<Value> = match action.as_str() {
                "click" | "double_click" | "dblclick" | "triple_click" | "right_click"
                | "middle_click" | "move" | "hover" | "down" | "up" | "drag" | "scroll"
                | "hscroll" => {
                    let req = MouseRequest {
                        sandbox_id: sandbox_id.to_string(),
                        action: action.clone(),
                        hwnd: step.get("hwnd").and_then(|v| v.as_u64()),
                        tag: step.get("tag").and_then(|v| v.as_u64()).map(|n| n as usize),
                        x: step.get("x").and_then(|v| v.as_i64()).map(|n| n as i32),
                        y: step.get("y").and_then(|v| v.as_i64()).map(|n| n as i32),
                        to_tag: step.get("to_tag").and_then(|v| v.as_u64()).map(|n| n as usize),
                        to_x: step.get("to_x").and_then(|v| v.as_i64()).map(|n| n as i32),
                        to_y: step.get("to_y").and_then(|v| v.as_i64()).map(|n| n as i32),
                        coord_space: step
                            .get("coord_space")
                            .and_then(|v| v.as_str())
                            .unwrap_or("pixel")
                            .to_string(),
                        button: step.get("button").and_then(|v| v.as_str()).map(String::from),
                        direction: step.get("direction").and_then(|v| v.as_str()).map(String::from),
                        clicks: step.get("clicks").and_then(|v| v.as_i64()).map(|n| n as i32),
                        dwell_ms: step.get("dwell_ms").and_then(|v| v.as_u64()),
                        steps: step.get("steps").and_then(|v| v.as_u64()).unwrap_or(8) as u32,
                        delta: step.get("delta").and_then(|v| v.as_i64()).map(|n| n as i32),
                        button_mode: step
                            .get("button_mode")
                            .and_then(|v| v.as_str())
                            .unwrap_or("post")
                            .to_string(),
                        modifiers: step
                            .get("modifiers")
                            .and_then(|v| v.as_array())
                            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                            .unwrap_or_default(),
                        post_delay_ms: step.get("post_delay_ms").and_then(|v| v.as_u64()).unwrap_or(30),
                    };
                    self.mouse(&req)
                }
                "type" | "type_text" | "key" | "press_key" | "key_down" | "key_up" | "hotkey" => {
                    let req = KeyboardRequest {
                        sandbox_id: sandbox_id.to_string(),
                        action: action.clone(),
                        hwnd: step.get("hwnd").and_then(|v| v.as_u64()),
                        tag: step.get("tag").and_then(|v| v.as_u64()).map(|n| n as usize),
                        text: step.get("text").and_then(|v| v.as_str()).map(String::from),
                        key: step.get("key").and_then(|v| v.as_str()).map(String::from),
                        hotkey: step.get("hotkey").and_then(|v| v.as_str()).map(String::from),
                        repeat: step.get("repeat").and_then(|v| v.as_u64()).unwrap_or(1) as u32,
                        clear_first: step.get("clear_first").and_then(|v| v.as_bool()).unwrap_or(false),
                        char_delay_ms: step.get("char_delay_ms").and_then(|v| v.as_u64()).unwrap_or(0),
                        post_delay_ms: step.get("post_delay_ms").and_then(|v| v.as_u64()).unwrap_or(30),
                    };
                    self.keyboard(&req)
                }
                "wait" | "sleep" => {
                    let ms = step.get("ms").and_then(|v| v.as_u64()).unwrap_or(200).min(15_000);
                    thread::sleep(Duration::from_millis(ms));
                    Ok(json!({"ok": true, "action": "wait", "ms": ms}))
                }
                "wait_for" => {
                    let mut wv = step.clone();
                    if let Some(m) = wv.as_object_mut() {
                        m.insert("sandbox_id".into(), json!(sandbox_id));
                    }
                    let req: WaitRequest = serde_json::from_value(wv)?;
                    self.wait_for(&req)
                }
                "clipboard_set" | "clipboard_get" | "clipboard_clear" | "clipboard_paste"
                | "clipboard_copy_control" => {
                    let op = action.strip_prefix("clipboard_").unwrap_or("get").to_string();
                    self.clipboard_op(&ClipboardRequest {
                        sandbox_id: sandbox_id.to_string(),
                        op,
                        text: step.get("text").and_then(|v| v.as_str()).map(String::from),
                        hwnd: step.get("hwnd").and_then(|v| v.as_u64()),
                        tag: step.get("tag").and_then(|v| v.as_u64()).map(|n| n as usize),
                    })
                }
                "window_focus" | "window_move" | "window_resize" | "window_set_bounds"
                | "window_minimize" | "window_maximize" | "window_restore" | "window_close"
                | "window_info" | "window_find" | "window_read_text" => {
                    let op = action.strip_prefix("window_").unwrap_or("info").to_string();
                    self.window_op(&WindowOpRequest {
                        sandbox_id: sandbox_id.to_string(),
                        op,
                        hwnd: step.get("hwnd").and_then(|v| v.as_u64()),
                        title_contains: step.get("title_contains").and_then(|v| v.as_str()).map(String::from),
                        class_name: step.get("class_name").and_then(|v| v.as_str()).map(String::from),
                        pid: step.get("pid").and_then(|v| v.as_u64()).map(|n| n as u32),
                        x: step.get("x").and_then(|v| v.as_i64()).map(|n| n as i32),
                        y: step.get("y").and_then(|v| v.as_i64()).map(|n| n as i32),
                        w: step.get("w").and_then(|v| v.as_i64()).map(|n| n as i32),
                        h: step.get("h").and_then(|v| v.as_i64()).map(|n| n as i32),
                    })
                }
                "scan_ui" => {
                    let hwnd = step.get("hwnd").and_then(|v| v.as_u64());
                    let annotate = step.get("annotate").and_then(|v| v.as_bool()).unwrap_or(false);
                    self.scan_ui(sandbox_id, hwnd, false, annotate, downscale, false)
                        .and_then(|r| Ok(serde_json::to_value(r)?))
                }
                "screenshot" | "screenshot_window" | "screenshot_fullscreen"
                | "screenshot_region" => {
                    let default_mode = match action.as_str() {
                        "screenshot_fullscreen" => "fullscreen",
                        "screenshot_region" => "region",
                        _ => "window",
                    };
                    let mode = step
                        .get("mode")
                        .or_else(|| step.get("scope"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(default_mode)
                        .to_string();
                    let region: Option<CaptureRegion> = step
                        .get("region")
                        .and_then(|v| serde_json::from_value(v.clone()).ok());
                    self.capture(
                        sandbox_id,
                        &CaptureRequest {
                            mode,
                            hwnd: step.get("hwnd").and_then(|v| v.as_u64()),
                            title_contains: step.get("title_contains").and_then(|v| v.as_str()).map(String::from),
                            class_name: step.get("class_name").and_then(|v| v.as_str()).map(String::from),
                            pid: step.get("pid").and_then(|v| v.as_u64()).map(|n| n as u32),
                            client_only: step.get("client_only").and_then(|v| v.as_bool()).unwrap_or(false),
                            fit_windows: step.get("fit_windows").and_then(|v| v.as_bool()),
                            region,
                            relative_to: step.get("relative_to").and_then(|v| v.as_str()).map(String::from),
                            coord_space: step.get("coord_space").and_then(|v| v.as_str()).unwrap_or("pixel").to_string(),
                            downscale,
                            annotate: step.get("annotate").and_then(|v| v.as_bool()).unwrap_or(false),
                            grid: step.get("grid").and_then(|v| v.as_bool()).unwrap_or(false),
                            grid_normalized: step.get("grid_normalized").and_then(|v| v.as_bool()).unwrap_or(false),
                            show_cursor: step.get("show_cursor").and_then(|v| v.as_bool()).unwrap_or(false),
                            include_image: false,
                            ..Default::default()
                        },
                    )
                    .and_then(|r| Ok(serde_json::to_value(r)?))
                }
                other => Err(anyhow!("unsupported batch action '{other}' at step {idx}")),
            };
            match step_res {
                Ok(v) => results.push(json!({"step": idx, "ok": true, "result": v})),
                Err(e) => {
                    results.push(json!({"step": idx, "ok": false, "error": e.to_string()}));
                    return Ok(json!({
                        "ok": false,
                        "completed_steps": idx,
                        "results": results
                    }));
                }
            }
        }

        let shot = if final_screenshot {
            Some(self.screenshot(sandbox_id, None, downscale, None, false, include_image)?)
        } else {
            None
        };

        Ok(json!({
            "ok": true,
            "completed_steps": steps.len(),
            "results": results,
            "final_screenshot": shot
        }))
    }

    pub fn file_ops(&self, sandbox_id: &str, op: &str, rel_path: &str, content: Option<&str>) -> Result<Value> {
        let sb_arc = self.get_sb(sandbox_id)?;
        let sb = sb_arc.lock();
        let target = sb.resolve_safe_sandbox_path(if rel_path.is_empty() { "." } else { rel_path })?;

        match op {
            "list" => {
                if !target.is_dir() {
                    bail!("not a directory: {}", target.display());
                }
                let mut entries = Vec::new();
                for entry in std::fs::read_dir(&target)? {
                    let e = entry?;
                    let meta = e.metadata()?;
                    entries.push(json!({
                        "name": e.file_name().to_string_lossy(),
                        "is_dir": meta.is_dir(),
                        "size": meta.len()
                    }));
                }
                Ok(json!({"ok": true, "path": target.to_string_lossy(), "entries": entries}))
            }
            "read" => {
                let bytes = std::fs::read(&target)?;
                if let Some(mime) = detect_image_mime(&target, &bytes) {
                    return encode_image_file_response(&target, &bytes, mime);
                }
                let max = 256 * 1024;
                let truncated = bytes.len() > max;
                let slice = if truncated { &bytes[..max] } else { &bytes[..] };
                Ok(json!({
                    "ok": true,
                    "path": target.to_string_lossy(),
                    "size": bytes.len(),
                    "truncated": truncated,
                    "content": String::from_utf8_lossy(slice)
                }))
            }
            "read_image" => {
                let bytes = std::fs::read(&target)?;
                let mime = detect_image_mime(&target, &bytes)
                    .ok_or_else(|| anyhow!("file '{}' is not a recognized image (png/jpg/webp/gif/bmp)", target.display()))?;
                encode_image_file_response(&target, &bytes, mime)
            }
            "write" => {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let data = content.unwrap_or("");
                std::fs::write(&target, data.as_bytes())?;
                Ok(json!({
                    "ok": true,
                    "path": target.to_string_lossy(),
                    "written_bytes": data.len()
                }))
            }
            "delete" => {
                if target == Path::new(&sb.dirs.root) {
                    bail!("refusing to delete sandbox root via file_ops; use sandbox_destroy");
                }
                if target.is_dir() {
                    std::fs::remove_dir_all(&target)?;
                } else if target.exists() {
                    std::fs::remove_file(&target)?;
                }
                Ok(json!({"ok": true, "deleted": target.to_string_lossy()}))
            }
            other => bail!("unsupported file_ops op: {other}"),
        }
    }

    pub fn process_op(&self, sandbox_id: &str, op: &str, pid: Option<u32>) -> Result<Value> {
        let sb_arc = self.get_sb(sandbox_id)?;
        let sb = sb_arc.lock();
        match op {
            "list" | "stats" => {
                let stats: JobStats = sb.job.stats();
                Ok(serde_json::to_value(stats)?)
            }
            "kill" => {
                let target_pid = pid.ok_or_else(|| anyhow!("process kill requires 'pid'"))?;
                sb.job.kill_pid_if_member(target_pid, 1)?;
                Ok(json!({"ok": true, "killed_pid": target_pid}))
            }
            "kill_all" => {
                sb.job.terminate_all(1);
                Ok(json!({"ok": true, "sandbox_id": sandbox_id}))
            }
            other => bail!("unsupported process op: {other}"),
        }
    }
}

impl Drop for SandboxManager {
    fn drop(&mut self) {
        let map = self.sandboxes.get_mut();
        for (id, sb_arc) in map.drain() {
            sb_arc.lock().job.terminate_all(1);
            self.audio_guard.unregister_job(&id);
            drop(sb_arc);
        }
    }
}

impl Default for SandboxManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_req(name: &str, project: Option<&str>, tags: Vec<&str>) -> CreateSandboxRequest {
        CreateSandboxRequest {
            name: Some(name.into()),
            project: project.map(String::from),
            tags: tags.into_iter().map(String::from).collect(),
            reuse_if_exists: false,
            cwd: None,
            root_dir: None,
            mode: SandboxMode::Offscreen,
            ui_limits: true,
            memory_limit_mb: None,
            process_limit: None,
            priority: PriorityLevel::BelowNormal,
            use_win_fonts: false,
            dpi_scale: Some(1.25),
            isolate_appdata: false,
            software_render: true,
            mute_audio: true,
            cargo_jobs: 2,
            env: HashMap::new(),
        }
    }

    #[test]
    fn test_mute_audio_env_hints() {
        let req_muted = mk_req("m_on", Some("aud"), vec![]);
        let dirs = SandboxDirs::from_root(&PathBuf::from(r"C:\tmp\sb_aud"));
        let env_on = build_env_map("sb_a1", "m_on", &req_muted, &dirs);
        assert_eq!(env_on.get("SANDBOX_MCP_MUTE_AUDIO").map(String::as_str), Some("1"));
        assert_eq!(env_on.get("SDL_AUDIODRIVER").map(String::as_str), Some("dummy"));
        assert!(env_on.get("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").unwrap().contains("--mute-audio"));

        let mut req_unmuted = mk_req("m_off", Some("aud"), vec![]);
        req_unmuted.mute_audio = false;
        let env_off = build_env_map("sb_a2", "m_off", &req_unmuted, &dirs);
        assert!(!env_off.contains_key("SANDBOX_MCP_MUTE_AUDIO"));
        assert!(!env_off.contains_key("SDL_AUDIODRIVER"));
        assert!(!env_off.get("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").unwrap().contains("--mute-audio"));
    }

    #[test]
    fn test_builtin_capture_shim_and_env() {
        let req = mk_req("cap_shim", Some("cap"), vec![]);
        let mgr = SandboxManager::new();
        let sb = mgr.create(req).unwrap();
        let shim = Path::new(&sb.dirs.bin).join("sandbox-capture.cmd");
        assert!(shim.is_file());
        let env = build_env_map(&sb.sandbox_id, &sb.name, &mk_req("cap_shim", Some("cap"), vec![]), &sb.dirs);
        assert_eq!(env.get("SANDBOX_MCP_BIN").map(String::as_str), Some(sb.dirs.bin.as_str()));
        assert!(env.contains_key("SANDBOX_MCP_EXE"));
        assert!(env.get("PATH").unwrap().starts_with(&sb.dirs.bin));
        let _ = mgr.destroy(&sb.sandbox_id, true);
    }

    #[test]
    fn test_software_render_env_injection_and_append() {
        let mut req = mk_req("sw_test", Some("demo"), vec!["gpu"]);
        req.env.insert("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS".into(), "--lang=zh-CN".into());
        let dirs = SandboxDirs::from_root(&PathBuf::from(r"C:\tmp\sb_sw_test"));
        let env = build_env_map("sb_1234", "sw_test", &req, &dirs);
        assert_eq!(env.get("SANDBOX_MCP_ID").map(String::as_str), Some("sb_1234"));
        assert_eq!(env.get("SANDBOX_MCP_PROJECT").map(String::as_str), Some("demo"));
        assert_eq!(env.get("LIBGL_ALWAYS_SOFTWARE").map(String::as_str), Some("1"));
        assert_eq!(env.get("QT_OPENGL").map(String::as_str), Some("software"));
        assert_eq!(env.get("QT_QUICK_BACKEND").map(String::as_str), Some("software"));
        assert_eq!(env.get("QSG_RHI_BACKEND").map(String::as_str), Some("software"));
        assert_eq!(env.get("GALLIUM_DRIVER").map(String::as_str), Some("llvmpipe"));
        let wv = env.get("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").unwrap();
        assert!(wv.contains("--lang=zh-CN"));
        assert!(wv.contains("--disable-gpu"));
        assert!(wv.contains("--use-angle=swiftshader"));
    }

    #[test]
    fn test_multi_sandbox_resolve_filter_parallel_and_clipboard() {
        let mgr = SandboxManager::new();
        let a = mgr.create(mk_req("shared", Some("alpha"), vec!["ci"])).unwrap();
        let b = mgr.create(mk_req("shared", Some("beta"), vec!["dev"])).unwrap();

        // Ambiguous bare name should error
        assert!(mgr.resolve_sb("shared").is_err());
        // project/name and id resolve cleanly
        assert_eq!(mgr.resolve_sb("alpha/shared").unwrap().lock().id, a.sandbox_id);
        assert_eq!(mgr.resolve_sb(&b.sandbox_id).unwrap().lock().id, b.sandbox_id);

        // Reuse existing
        let mut reuse_req = mk_req("shared", Some("alpha"), vec!["ci"]);
        reuse_req.reuse_if_exists = true;
        assert_eq!(mgr.create(reuse_req).unwrap().sandbox_id, a.sandbox_id);

        // Filtering
        assert_eq!(mgr.list_filtered(Some("alpha"), None, None).len(), 1);
        assert_eq!(mgr.list_filtered(None, Some("dev"), None).len(), 1);
        assert_eq!(mgr.list_filtered(None, None, Some(SandboxMode::Offscreen)).len(), 2);

        // Isolated virtual clipboard
        mgr.clipboard_op(&ClipboardRequest {
            sandbox_id: a.sandbox_id.clone(),
            op: "set".into(),
            text: Some("alpha_clip".into()),
            hwnd: None,
            tag: None,
        }).unwrap();
        mgr.clipboard_op(&ClipboardRequest {
            sandbox_id: b.sandbox_id.clone(),
            op: "set".into(),
            text: Some("beta_clip".into()),
            hwnd: None,
            tag: None,
        }).unwrap();
        let ca = mgr.clipboard_op(&ClipboardRequest {
            sandbox_id: a.sandbox_id.clone(),
            op: "get".into(),
            text: None,
            hwnd: None,
            tag: None,
        }).unwrap();
        let cb = mgr.clipboard_op(&ClipboardRequest {
            sandbox_id: b.sandbox_id.clone(),
            op: "get".into(),
            text: None,
            hwnd: None,
            tag: None,
        }).unwrap();
        assert_eq!(ca["text"].as_str(), Some("alpha_clip"));
        assert_eq!(cb["text"].as_str(), Some("beta_clip"));

        // Parallel execution across 3 ephemeral sandboxes
        let tasks = (0..3)
            .map(|i| ParallelTaskSpec {
                task_id: Some(format!("p_{i}")),
                sandbox_id: None,
                create: Some(mk_req(&format!("ep_{i}"), Some("par"), vec!["test"])),
                cmd: vec!["cmd".into(), "/c".into(), format!("echo ok_{i}_%SANDBOX_MCP_PROJECT%")],
                cwd: None,
                timeout_ms: 15_000,
                max_output_bytes: 4096,
                env: HashMap::new(),
                destroy_after: Some(true),
            })
            .collect();
        let par = mgr.parallel_exec(tasks, 3, false).unwrap();
        assert!(par.ok);
        assert_eq!(par.succeeded, 3);
        for (i, r) in par.results.iter().enumerate() {
            assert!(r.stdout.contains(&format!("ok_{i}_par")));
        }

        // Destroy by project and all
        let d_alpha = mgr.destroy_many(None, None, Some("alpha"), false, true).unwrap();
        assert_eq!(d_alpha["destroyed_count"].as_u64(), Some(1));
        assert_eq!(mgr.list().len(), 1);
        let d_all = mgr.destroy_many(None, None, None, true, true).unwrap();
        assert_eq!(d_all["destroyed_count"].as_u64(), Some(1));
        assert!(mgr.list().is_empty());
    }

    #[test]
    fn test_detect_image_mime() {
        assert_eq!(detect_image_mime(Path::new("a.bin"), b"\x89PNG\r\n\x1a\n1234"), Some("image/png"));
        assert_eq!(detect_image_mime(Path::new("a.jpg"), b"\xFF\xD8\xFF\xE0"), Some("image/jpeg"));
        assert_eq!(detect_image_mime(Path::new("a.bin"), b"RIFF1234WEBPxxxx"), Some("image/webp"));
        assert_eq!(detect_image_mime(Path::new("a.bin"), b"GIF89a"), Some("image/gif"));
        assert_eq!(detect_image_mime(Path::new("a.bin"), b"BM\x00\x00"), Some("image/bmp"));
        assert_eq!(detect_image_mime(Path::new("note.txt"), b"hello"), None);
    }
}
