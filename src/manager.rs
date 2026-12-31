//! Sandbox lifecycle manager, isolated env builder, suspended Job-assigned
//! `CreateProcessW`, pipe-drained `exec`, persistent GUI `launch`, SoM cache,
//! batch automation, and sandbox-scoped file operations.

use crate::models::{
    CachedTag, CaptureResult, CreateSandboxRequest, CropRect, ExecResult, JobStats,
    KeyboardRequest, MouseRequest, PriorityLevel, SandboxDirs, SandboxMode, SandboxSummary,
    ScanUiResult, WindowInfo,
};
use crate::win32_desk::{HiddenDesktop, KeyboardEventSpec, MouseEventSpec};
use crate::win32_job::SandboxJob;
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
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

fn build_env_map(req: &CreateSandboxRequest, dirs: &SandboxDirs) -> HashMap<String, String> {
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
    pub mode: SandboxMode,
    pub ui_limits: bool,
    pub priority: PriorityLevel,
    pub use_win_fonts: bool,
    pub dpi_scale: Option<f64>,
    pub isolate_appdata: bool,
    pub software_render: bool,
    pub cwd: Option<String>,
    pub dirs: SandboxDirs,
    pub env_map: HashMap<String, String>,
    pub created_at: String,
    pub job: SandboxJob,
    pub desktop: Option<HiddenDesktop>,
    pub cached_tags: HashMap<usize, CachedTag>,
    pub last_top_hwnd: Option<u64>,
}

impl SandboxInstance {
    pub fn summary(&self) -> SandboxSummary {
        SandboxSummary {
            sandbox_id: self.id.clone(),
            name: self.name.clone(),
            mode: self.mode,
            desktop_name: self.desktop.as_ref().map(|d| d.lp_desktop.clone()),
            ui_limits: self.ui_limits,
            priority: self.priority,
            use_win_fonts: self.use_win_fonts,
            dpi_scale: self.dpi_scale,
            isolate_appdata: self.isolate_appdata,
            software_render: self.software_render,
            cwd: self.cwd.clone(),
            dirs: self.dirs.clone(),
            created_at: self.created_at.clone(),
            active_pids: self.job.list_pids().len(),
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
}

impl SandboxManager {
    pub fn new() -> Self {
        Self {
            sandboxes: Mutex::new(HashMap::new()),
        }
    }

    fn get_sb(&self, sandbox_id: &str) -> Result<Arc<Mutex<SandboxInstance>>> {
        let guard = self.sandboxes.lock();
        guard
            .get(sandbox_id)
            .cloned()
            .ok_or_else(|| anyhow!("sandbox '{sandbox_id}' not found"))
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
            "active_sandboxes": summaries.len(),
            "sandboxes": summaries
        })
    }

    pub fn create(&self, req: CreateSandboxRequest) -> Result<SandboxSummary> {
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
            .unwrap_or_else(|| base_tmp.join(&id));
        let dirs = SandboxDirs::from_root(&root_dir);
        dirs.ensure_all().context("failed creating sandbox directories")?;

        let desktop = if req.mode == SandboxMode::Desktop {
            Some(HiddenDesktop::create(&format!("SandboxMcp_{short}"))?)
        } else {
            None
        };

        let job = SandboxJob::new(
            req.ui_limits,
            req.mode == SandboxMode::Desktop,
            req.memory_limit_mb,
            req.process_limit,
        )?;

        let env_map = build_env_map(&req, &dirs);
        let inst = SandboxInstance {
            id: id.clone(),
            name,
            mode: req.mode,
            ui_limits: req.ui_limits,
            priority: req.priority,
            use_win_fonts: req.use_win_fonts,
            dpi_scale: req.dpi_scale,
            isolate_appdata: req.isolate_appdata,
            software_render: req.software_render,
            cwd: req.cwd,
            dirs,
            env_map,
            created_at: Utc::now().to_rfc3339(),
            job,
            desktop,
            cached_tags: HashMap::new(),
            last_top_hwnd: None,
        };
        let summary = inst.summary();
        self.sandboxes.lock().insert(id, Arc::new(Mutex::new(inst)));
        Ok(summary)
    }

    pub fn list(&self) -> Vec<SandboxSummary> {
        self.sandboxes
            .lock()
            .values()
            .map(|sb| sb.lock().summary())
            .collect()
    }

    pub fn destroy(&self, sandbox_id: &str, remove_files: bool) -> Result<Value> {
        let sb_arc = self
            .sandboxes
            .lock()
            .remove(sandbox_id)
            .ok_or_else(|| anyhow!("sandbox '{sandbox_id}' not found"))?;
        let root_dir = {
            let sb = sb_arc.lock();
            sb.job.terminate_all(1);
            sb.dirs.root.clone()
        };
        // Explicit drop terminates Job Object and joins hidden desktop worker thread
        drop(sb_arc);

        let mut removed = false;
        if remove_files {
            // Brief wait for OS handles from terminated child to release
            thread::sleep(Duration::from_millis(80));
            let _ = std::fs::remove_dir_all(&root_dir);
            removed = !Path::new(&root_dir).exists();
        }
        Ok(json!({
            "destroyed": true,
            "sandbox_id": sandbox_id,
            "root_dir": root_dir,
            "files_removed": removed
        }))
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
            sb.spawn_process(cmd, cwd, extra_env, true, false)?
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
        let sb_arc = self.get_sb(sandbox_id)?;
        let sb = sb_arc.lock();
        let desk = sb.require_desktop()?;
        let target_hwnd = hwnd.or(sb.last_top_hwnd);
        let annotate_els = if annotate {
            let (_, els) = desk.scan_ui(target_hwnd, false)?;
            Some(els)
        } else {
            None
        };
        let fname = format!("shot_{}.png", Utc::now().format("%H%M%S_%3f"));
        let save_path = Path::new(&sb.dirs.shots).join(fname).to_string_lossy().into_owned();
        desk.capture(target_hwnd, save_path, downscale, crop, annotate_els, return_base64)
    }

    pub fn mouse(&self, req: &MouseRequest) -> Result<Value> {
        let sb_arc = self.get_sb(&req.sandbox_id)?;
        let sb = sb_arc.lock();
        let desk = sb.require_desktop()?;

        let (top_hwnd, target_hwnd, rel_x, rel_y) = if let Some(tag) = req.tag {
            let cached = sb
                .cached_tags
                .get(&tag)
                .ok_or_else(|| anyhow!("tag #{tag} not found; call sandbox_scan_ui first"))?;
            (req.hwnd.unwrap_or(cached.top_hwnd), Some(cached.hwnd), cached.center_x, cached.center_y)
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
            let x = req.x.ok_or_else(|| anyhow!("mouse requires either 'tag' or 'x'+'y'"))?;
            let y = req.y.ok_or_else(|| anyhow!("mouse requires either 'tag' or 'x'+'y'"))?;
            (top, None, x, y)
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

        desk.mouse(MouseEventSpec {
            action: req.action.clone(),
            top_hwnd,
            target_hwnd,
            rel_x,
            rel_y,
            to_rel_x,
            to_rel_y,
            steps: req.steps,
            delta: req.delta.unwrap_or(-120),
            button_mode: req.button_mode.clone(),
            modifiers: req.modifiers.clone(),
            post_delay_ms: req.post_delay_ms,
        })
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
            post_delay_ms: req.post_delay_ms,
        })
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
                "click" | "double_click" | "dblclick" | "right_click" | "middle_click"
                | "move" | "down" | "up" | "drag" | "scroll" => {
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
                        steps: step.get("steps").and_then(|v| v.as_u64()).unwrap_or(8) as u32,
                        delta: step.get("delta").and_then(|v| v.as_i64()).map(|n| n as i32),
                        button_mode: step.get("button_mode").and_then(|v| v.as_str()).unwrap_or("post").to_string(),
                        modifiers: step
                            .get("modifiers")
                            .and_then(|v| v.as_array())
                            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                            .unwrap_or_default(),
                        post_delay_ms: step.get("post_delay_ms").and_then(|v| v.as_u64()).unwrap_or(30),
                    };
                    self.mouse(&req)
                }
                "type" | "type_text" | "key" | "press_key" | "hotkey" => {
                    let req = KeyboardRequest {
                        sandbox_id: sandbox_id.to_string(),
                        action: action.clone(),
                        hwnd: step.get("hwnd").and_then(|v| v.as_u64()),
                        tag: step.get("tag").and_then(|v| v.as_u64()).map(|n| n as usize),
                        text: step.get("text").and_then(|v| v.as_str()).map(String::from),
                        key: step.get("key").and_then(|v| v.as_str()).map(String::from),
                        hotkey: step.get("hotkey").and_then(|v| v.as_str()).map(String::from),
                        post_delay_ms: step.get("post_delay_ms").and_then(|v| v.as_u64()).unwrap_or(30),
                    };
                    self.keyboard(&req)
                }
                "wait" | "sleep" => {
                    let ms = step.get("ms").and_then(|v| v.as_u64()).unwrap_or(200).min(15_000);
                    thread::sleep(Duration::from_millis(ms));
                    Ok(json!({"ok": true, "action": "wait", "ms": ms}))
                }
                "scan_ui" => {
                    let hwnd = step.get("hwnd").and_then(|v| v.as_u64());
                    let annotate = step.get("annotate").and_then(|v| v.as_bool()).unwrap_or(false);
                    self.scan_ui(sandbox_id, hwnd, false, annotate, downscale, false)
                        .and_then(|r| Ok(serde_json::to_value(r)?))
                }
                "screenshot" => {
                    let hwnd = step.get("hwnd").and_then(|v| v.as_u64());
                    let annotate = step.get("annotate").and_then(|v| v.as_bool()).unwrap_or(false);
                    self.screenshot(sandbox_id, hwnd, downscale, None, annotate, false)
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

impl Default for SandboxManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_software_render_env_injection_and_append() {
        let mut req_env = HashMap::new();
        req_env.insert("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS".into(), "--lang=zh-CN".into());
        let req = CreateSandboxRequest {
            name: Some("sw_test".into()),
            cwd: None,
            root_dir: None,
            mode: SandboxMode::Desktop,
            ui_limits: true,
            memory_limit_mb: None,
            process_limit: None,
            priority: PriorityLevel::BelowNormal,
            use_win_fonts: false,
            dpi_scale: Some(1.25),
            isolate_appdata: false,
            software_render: true,
            cargo_jobs: 2,
            env: req_env,
        };
        let dirs = SandboxDirs::from_root(&PathBuf::from(r"C:\tmp\sb_sw_test"));
        let env = build_env_map(&req, &dirs);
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
    fn test_detect_image_mime() {
        assert_eq!(detect_image_mime(Path::new("a.bin"), b"\x89PNG\r\n\x1a\n1234"), Some("image/png"));
        assert_eq!(detect_image_mime(Path::new("a.jpg"), b"\xFF\xD8\xFF\xE0"), Some("image/jpeg"));
        assert_eq!(detect_image_mime(Path::new("a.bin"), b"RIFF1234WEBPxxxx"), Some("image/webp"));
        assert_eq!(detect_image_mime(Path::new("a.bin"), b"GIF89a"), Some("image/gif"));
        assert_eq!(detect_image_mime(Path::new("a.bin"), b"BM\x00\x00"), Some("image/bmp"));
        assert_eq!(detect_image_mime(Path::new("note.txt"), b"hello"), None);
    }
}
