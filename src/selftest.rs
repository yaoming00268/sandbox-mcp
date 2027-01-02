//! Self-contained Win32 hidden-desktop GUI fixture & zero-interference selftest.
//!
//! `sandbox-mcp selftest-gui <state_file>` renders a crisp Win32 dialog with a
//! clickable Button and Edit control (writing live clicks/text to `<state_file>`).
//! `sandbox-mcp selftest` creates a hidden-desktop sandbox, launches the fixture,
//! captures a screenshot + SoM scan, clicks the button via `PostMessageW`, types
//! Unicode Chinese text via `WM_CHAR`, verifies zero drift in real `GetCursorPos`
//! and `GetForegroundWindow`, destroys the sandbox, and verifies zero orphans.

use crate::manager::SandboxManager;
use crate::models::{CreateSandboxRequest, MouseRequest, SandboxMode};
use crate::win32_audio;
use anyhow::{anyhow, Result};
use serde_json::json;
use std::ffi::OsStr;
use std::mem::zeroed;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos, GetForegroundWindow,
    GetMessageW, GetWindowTextLengthW, GetWindowTextW, PostQuitMessage, RegisterClassW,
    SetWindowTextW, ShowWindow, TranslateMessage, MSG, SW_SHOWNOACTIVATE,
    WM_COMMAND, WM_DESTROY, WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE,
    WS_BORDER,
};

const ID_BUTTON: usize = 1001;
const ID_EDIT: usize = 1002;
const ID_LABEL: usize = 1003;

static CLICK_COUNT: AtomicU32 = AtomicU32::new(0);
static STATE_PATH: OnceLock<String> = OnceLock::new();
static LABEL_HWND: OnceLock<usize> = OnceLock::new();
static EDIT_HWND: OnceLock<usize> = OnceLock::new();

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn read_text(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let got = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if got <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..got as usize])
    }
}

fn flush_state() {
    if let Some(p) = STATE_PATH.get() {
        let clicks = CLICK_COUNT.load(Ordering::SeqCst);
        let text = EDIT_HWND
            .get()
            .map(|&h| read_text(h as HWND))
            .unwrap_or_default();
        let data = json!({"clicks": clicks, "text": text}).to_string();
        let _ = std::fs::write(p, data);
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            let code = (wparam >> 16) & 0xFFFF;
            if id == ID_BUTTON {
                let n = CLICK_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some(&lh) = LABEL_HWND.get() {
                    let s = wide(&format!("Clicked: {n} times"));
                    SetWindowTextW(lh as HWND, s.as_ptr());
                }
                flush_state();
                return 0;
            }
            if id == ID_EDIT && code == 0x0300 {
                // EN_CHANGE
                flush_state();
                return 0;
            }
        }
        WM_DESTROY => {
            flush_state();
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub fn run_gui_fixture(state_file: &str) -> Result<()> {
    let _ = STATE_PATH.set(state_file.to_string());
    flush_state();

    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls_name = wide("SandboxMcpSelftestWnd");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: (COLOR_WINDOW + 1) as isize as HBRUSH,
            lpszMenuName: std::ptr::null(),
            lpszClassName: cls_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let title = wide("SandboxMCP SelfTest Fixture");
        let hwnd = CreateWindowExW(
            0,
            cls_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            40,
            40,
            460,
            260,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return Err(anyhow!("CreateWindowExW failed"));
        }

        let static_cls = wide("STATIC");
        let lbl_txt = wide("Clicked: 0 times");
        let lbl = CreateWindowExW(
            0,
            static_cls.as_ptr(),
            lbl_txt.as_ptr(),
            WS_CHILD | WS_VISIBLE,
            24,
            24,
            380,
            28,
            hwnd,
            ID_LABEL as isize as _,
            hinst,
            std::ptr::null(),
        );
        let _ = LABEL_HWND.set(lbl as usize);

        let btn_cls = wide("BUTTON");
        let btn_txt = wide("Click Me");
        CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            btn_txt.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            24,
            70,
            160,
            44,
            hwnd,
            ID_BUTTON as isize as _,
            hinst,
            std::ptr::null(),
        );

        let edit_cls = wide("EDIT");
        let edit_txt = wide("");
        let edit = CreateWindowExW(
            0,
            edit_cls.as_ptr(),
            edit_txt.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER,
            24,
            132,
            380,
            34,
            hwnd,
            ID_EDIT as isize as _,
            hinst,
            std::ptr::null(),
        );
        let _ = EDIT_HWND.set(edit as usize);

        ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

#[repr(C)]
struct WaveFormatEx {
    w_format_tag: u16,
    n_channels: u16,
    n_samples_per_sec: u32,
    n_avg_bytes_per_sec: u32,
    n_block_align: u16,
    w_bits_per_sample: u16,
    cb_size: u16,
}

#[repr(C)]
struct WaveHdr {
    lp_data: *mut u8,
    dw_buffer_length: u32,
    dw_bytes_recorded: u32,
    dw_user: usize,
    dw_flags: u32,
    dw_loops: u32,
    lp_next: *mut WaveHdr,
    reserved: usize,
}

#[link(name = "winmm")]
extern "system" {
    fn waveOutOpen(
        phwo: *mut *mut std::ffi::c_void,
        u_device_id: u32,
        pwfx: *const WaveFormatEx,
        dw_callback: usize,
        dw_instance: usize,
        fdw_open: u32,
    ) -> u32;
    fn waveOutPrepareHeader(hwo: *mut std::ffi::c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutWrite(hwo: *mut std::ffi::c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutReset(hwo: *mut std::ffi::c_void) -> u32;
    fn waveOutUnprepareHeader(hwo: *mut std::ffi::c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutClose(hwo: *mut std::ffi::c_void) -> u32;
}

/// Opens the default render device via WinMM and plays an all-zero (silent) PCM
/// buffer so Windows creates a real active WASAPI render session under this PID
/// with zero audible sound even before the mute notification arrives.
pub fn run_audio_fixture(duration_ms: u64) -> Result<()> {
    let clamped_ms = duration_ms.clamp(200, 10_000);
    let sample_rate: u32 = 44_100;
    let wfx = WaveFormatEx {
        w_format_tag: 1, // WAVE_FORMAT_PCM
        n_channels: 1,
        n_samples_per_sec: sample_rate,
        n_avg_bytes_per_sec: sample_rate * 2,
        n_block_align: 2,
        w_bits_per_sample: 16,
        cb_size: 0,
    };
    let sample_count = ((sample_rate as u64) * clamped_ms / 1000) as usize;
    let mut pcm = vec![0u8; sample_count * 2]; // all zeros = complete silence

    let mut hwo: *mut std::ffi::c_void = std::ptr::null_mut();
    // WAVE_MAPPER = 0xFFFF_FFFF, CALLBACK_NULL = 0
    let rc = unsafe { waveOutOpen(&mut hwo, 0xFFFF_FFFF, &wfx, 0, 0, 0) };
    if rc != 0 || hwo.is_null() {
        // Headless machines without audio render devices simply exit cleanly.
        return Ok(());
    }

    let mut hdr = WaveHdr {
        lp_data: pcm.as_mut_ptr(),
        dw_buffer_length: pcm.len() as u32,
        dw_bytes_recorded: 0,
        dw_user: 0,
        dw_flags: 0,
        dw_loops: 0,
        lp_next: std::ptr::null_mut(),
        reserved: 0,
    };
    let hdr_sz = std::mem::size_of::<WaveHdr>() as u32;
    unsafe {
        if waveOutPrepareHeader(hwo, &mut hdr, hdr_sz) == 0 {
            let _ = waveOutWrite(hwo, &mut hdr, hdr_sz);
            std::thread::sleep(std::time::Duration::from_millis(clamped_ms));
            let _ = waveOutReset(hwo);
            let _ = waveOutUnprepareHeader(hwo, &mut hdr, hdr_sz);
        }
        let _ = waveOutClose(hwo);
    }
    Ok(())
}

pub fn run_selftest() -> Result<serde_json::Value> {
    let mut pt_before = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut pt_before) };
    let fg_before = unsafe { GetForegroundWindow() } as usize as u64;

    let mgr = SandboxManager::new();
    let summary = mgr.create(CreateSandboxRequest {
        name: Some("selftest".into()),
        project: Some("selftest".into()),
        tags: vec!["selftest".into()],
        reuse_if_exists: false,
        cwd: None,
        root_dir: None,
        mode: SandboxMode::Desktop,
        ui_limits: true,
        memory_limit_mb: Some(512),
        process_limit: Some(16),
        priority: crate::models::PriorityLevel::BelowNormal,
        use_win_fonts: true,
        dpi_scale: None,
        isolate_appdata: false,
        software_render: false,
        mute_audio: true,
        cargo_jobs: 2,
        env: Default::default(),
    })?;
    let sb_id = summary.sandbox_id.clone();

    let state_file = Path::new(&summary.dirs.tmp)
        .join("selftest_state.json")
        .to_string_lossy()
        .into_owned();
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let launch_res = mgr.launch(
        &sb_id,
        &[exe.clone(), "selftest-gui".into(), state_file.clone()],
        None,
        5000,
        None,
    )?;
    let launched_pid = launch_res["pid"].as_u64().unwrap_or(0) as u32;
    let windows = launch_res["windows"].as_array().cloned().unwrap_or_default();
    if windows.is_empty() {
        let _ = mgr.destroy(&sb_id, true);
        return Err(anyhow!("selftest GUI window did not appear on hidden desktop"));
    }

    let wait_win = mgr.wait_for(&crate::models::WaitRequest {
        sandbox_id: sb_id.clone(),
        condition: "window".into(),
        hwnd: None,
        title_contains: Some("SandboxMcp".into()),
        class_name: None,
        text_contains: None,
        role: None,
        pid: Some(launched_pid),
        gone: false,
        timeout_ms: 3000,
        poll_interval_ms: 80,
        threshold: 0.01,
        stable_checks: 2,
        include_image: false,
        downscale: 1.0,
    })?;

    let scan = mgr.scan_ui(&sb_id, None, true, true, 1.0, false)?;
    let btn_tag = scan
        .elements
        .iter()
        .find(|e| e.role == "button")
        .map(|e| e.tag)
        .ok_or_else(|| anyhow!("no button tag found in selftest scan"))?;
    let edit_tag = scan
        .elements
        .iter()
        .find(|e| e.role == "input")
        .map(|e| e.tag)
        .ok_or_else(|| anyhow!("no input tag found in selftest scan"))?;

    // Test both raw PostMessageW click and BM_CLICK
    let _ = mgr.mouse(&MouseRequest {
        sandbox_id: sb_id.clone(),
        action: "click".into(),
        hwnd: Some(scan.hwnd),
        tag: Some(btn_tag),
        x: None,
        y: None,
        to_tag: None,
        to_x: None,
        to_y: None,
        coord_space: "pixel".into(),
        button: None,
        direction: None,
        clicks: None,
        dwell_ms: None,
        steps: 1,
        delta: None,
        button_mode: "post".into(),
        modifiers: vec![],
        post_delay_ms: 80,
    })?;
    let _ = mgr.mouse(&MouseRequest {
        sandbox_id: sb_id.clone(),
        action: "click".into(),
        hwnd: Some(scan.hwnd),
        tag: Some(btn_tag),
        x: None,
        y: None,
        to_tag: None,
        to_x: None,
        to_y: None,
        coord_space: "pixel".into(),
        button: None,
        direction: None,
        clicks: None,
        dwell_ms: None,
        steps: 1,
        delta: None,
        button_mode: "bm_click".into(),
        modifiers: vec![],
        post_delay_ms: 80,
    })?;

    // Test isolated virtual clipboard set -> paste into input control
    let test_text = "沙箱测试OK_123";
    let _ = mgr.clipboard_op(&crate::models::ClipboardRequest {
        sandbox_id: sb_id.clone(),
        op: "set".into(),
        text: Some(test_text.into()),
        hwnd: None,
        tag: None,
    })?;
    let _ = mgr.clipboard_op(&crate::models::ClipboardRequest {
        sandbox_id: sb_id.clone(),
        op: "paste".into(),
        text: None,
        hwnd: Some(scan.hwnd),
        tag: Some(edit_tag),
    })?;

    // Test zero-interference window resize + info + composite desktop screenshot with grid & cursor
    let win_resize = mgr.window_op(&crate::models::WindowOpRequest {
        sandbox_id: sb_id.clone(),
        op: "resize".into(),
        hwnd: Some(scan.hwnd),
        title_contains: None,
        class_name: None,
        pid: None,
        x: None,
        y: None,
        w: Some(460),
        h: Some(260),
    })?;
    let desktop_shot = mgr.screenshot_ext(
        &sb_id,
        None,
        "desktop",
        1.0,
        None,
        false,
        true,
        true,
        true,
        false,
    )?;

    let after_shot = mgr.screenshot(&sb_id, Some(scan.hwnd), 1.0, None, false, false)?;

    // Built-in capture verification: window(client_only), fullscreen, region, and in-sandbox `sandbox-capture`
    let win_client_shot = mgr.capture(
        &sb_id,
        &crate::models::CaptureRequest {
            mode: "window".into(),
            hwnd: Some(scan.hwnd),
            client_only: true,
            ..Default::default()
        },
    )?;
    let full_shot = mgr.capture(
        &sb_id,
        &crate::models::CaptureRequest {
            mode: "fullscreen".into(),
            fit_windows: Some(false),
            ..Default::default()
        },
    )?;
    let wx = win_resize["window"]["x"].as_i64().unwrap_or(0) as i32;
    let wy = win_resize["window"]["y"].as_i64().unwrap_or(0) as i32;
    let ww = win_resize["window"]["w"].as_i64().unwrap_or(460) as i32;
    let wh = win_resize["window"]["h"].as_i64().unwrap_or(260) as i32;
    let reg_shot = mgr.capture(
        &sb_id,
        &crate::models::CaptureRequest {
            mode: "region".into(),
            relative_to: Some("screen".into()),
            region: Some(crate::models::CaptureRegion {
                x: Some(wx),
                y: Some(wy),
                w: Some(ww),
                h: Some(wh),
                ..Default::default()
            }),
            ..Default::default()
        },
    )?;
    let in_sb_cmd = format!(
        "sandbox-capture fullscreen --out %SANDBOX_MCP_SHOTS%\\in_sb_full.png && sandbox-capture region --rect {wx},{wy},{ww},{wh} --out %SANDBOX_MCP_SHOTS%\\in_sb_reg.png && sandbox-capture window --client-only --out %SANDBOX_MCP_SHOTS%\\in_sb_win.png"
    );
    let in_sb_exec = mgr.exec(&sb_id, &["cmd".into(), "/c".into(), in_sb_cmd], None, 15_000, 16_384, None)?;
    let is_valid_png = |p: &Path| {
        std::fs::read(p)
            .map(|b| b.len() > 64 && b.starts_with(b"\x89PNG\r\n\x1a\n"))
            .unwrap_or(false)
    };
    let shots_dir = Path::new(&summary.dirs.shots);
    let in_sb_ok = in_sb_exec.exit_code == 0
        && is_valid_png(&shots_dir.join("in_sb_full.png"))
        && is_valid_png(&shots_dir.join("in_sb_reg.png"))
        && is_valid_png(&shots_dir.join("in_sb_win.png"));
    let full_rect = full_shot.window_rect.as_ref();
    let builtin_capture_passed = win_client_shot.capture_mode.as_deref() == Some("window")
        && win_client_shot.non_blank_ratio > 0.05
        && win_client_shot.height < after_shot.height
        && full_shot.capture_mode.as_deref() == Some("fullscreen")
        && full_rect.map(|r| r.x == 0 && r.y == 0).unwrap_or(false)
        && full_shot.width >= 1280
        && full_shot.height >= 720
        && full_shot.non_blank_ratio > 0.05
        && reg_shot.capture_mode.as_deref() == Some("region")
        && reg_shot.width as i32 == ww
        && reg_shot.height as i32 == wh
        && reg_shot.non_blank_ratio > 0.05
        && in_sb_ok;

    let state_raw = std::fs::read_to_string(&state_file).unwrap_or_default();
    let state_json: serde_json::Value = serde_json::from_str(&state_raw).unwrap_or(json!({}));
    let clicks = state_json["clicks"].as_u64().unwrap_or(0);
    let typed = state_json["text"].as_str().unwrap_or("").to_string();

    let destroy_res = mgr.destroy(&sb_id, false)?;

    // Multi-sandbox parallel isolation test (2 distinct projects concurrently)
    let par_tasks = vec![
        crate::models::ParallelTaskSpec {
            task_id: Some("par_alpha".into()),
            sandbox_id: None,
            create: Some(CreateSandboxRequest {
                name: Some("worker".into()),
                project: Some("proj_alpha".into()),
                tags: vec!["parallel_selftest".into()],
                reuse_if_exists: false,
                cwd: None,
                root_dir: None,
                mode: SandboxMode::Offscreen,
                ui_limits: true,
                memory_limit_mb: Some(256),
                process_limit: Some(8),
                priority: crate::models::PriorityLevel::BelowNormal,
                use_win_fonts: true,
                dpi_scale: None,
                isolate_appdata: false,
                software_render: false,
                mute_audio: true,
                cargo_jobs: 2,
                env: Default::default(),
            }),
            cmd: vec!["cmd".into(), "/c".into(), "echo alpha:%SANDBOX_MCP_PROJECT%".into()],
            cwd: None,
            timeout_ms: 15_000,
            max_output_bytes: 4096,
            env: Default::default(),
            destroy_after: Some(true),
        },
        crate::models::ParallelTaskSpec {
            task_id: Some("par_beta".into()),
            sandbox_id: None,
            create: Some(CreateSandboxRequest {
                name: Some("worker".into()),
                project: Some("proj_beta".into()),
                tags: vec!["parallel_selftest".into()],
                reuse_if_exists: false,
                cwd: None,
                root_dir: None,
                mode: SandboxMode::Offscreen,
                ui_limits: true,
                memory_limit_mb: Some(256),
                process_limit: Some(8),
                priority: crate::models::PriorityLevel::BelowNormal,
                use_win_fonts: true,
                dpi_scale: None,
                isolate_appdata: false,
                software_render: false,
                mute_audio: true,
                cargo_jobs: 2,
                env: Default::default(),
            }),
            cmd: vec!["cmd".into(), "/c".into(), "echo beta:%SANDBOX_MCP_PROJECT%".into()],
            cwd: None,
            timeout_ms: 15_000,
            max_output_bytes: 4096,
            env: Default::default(),
            destroy_after: Some(true),
        },
    ];
    let par_res = mgr.parallel_exec(par_tasks, 2, false)?;
    let parallel_passed = par_res.ok
        && par_res.results.iter().any(|r| r.stdout.contains("alpha:proj_alpha"))
        && par_res.results.iter().any(|r| r.stdout.contains("beta:proj_beta"))
        && mgr.list().is_empty();

    // Real silent WASAPI audio session mute verification (default mute_audio=true)
    let aud_sb = mgr.create(CreateSandboxRequest {
        name: Some("audio_selftest".into()),
        project: Some("selftest_audio".into()),
        tags: vec!["audio".into()],
        reuse_if_exists: false,
        cwd: None,
        root_dir: None,
        mode: SandboxMode::Offscreen,
        ui_limits: true,
        memory_limit_mb: Some(256),
        process_limit: Some(8),
        priority: crate::models::PriorityLevel::BelowNormal,
        use_win_fonts: true,
        dpi_scale: None,
        isolate_appdata: false,
        software_render: false,
        mute_audio: true,
        cargo_jobs: 2,
        env: Default::default(),
    })?;
    let aud_launch = mgr.launch(
        &aud_sb.sandbox_id,
        &[exe, "selftest-audio".into(), "1400".into()],
        None,
        0,
        None,
    )?;
    let aud_pid = aud_launch["pid"].as_u64().unwrap_or(0) as u32;
    let mut audio_pid_muted = false;
    let mut audio_endpoints = 0usize;
    let poll_deadline = std::time::Instant::now() + std::time::Duration::from_millis(1200);
    while std::time::Instant::now() < poll_deadline {
        let (muted, eps) = win32_audio::is_pid_muted(aud_pid);
        audio_endpoints = audio_endpoints.max(eps);
        if muted {
            audio_pid_muted = true;
            break;
        }
        if eps == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    let _ = mgr.destroy(&aud_sb.sandbox_id, true)?;
    std::thread::sleep(std::time::Duration::from_millis(150));
    let audio_stats = mgr.audio_guard_stats();
    let audio_mute_passed = if audio_endpoints > 0 {
        audio_pid_muted
            && audio_stats.muted_sessions_total >= 1
            && audio_stats.currently_muted_sessions == 0
            && audio_stats.restored_sessions_total >= 1
    } else {
        true
    };

    let mut pt_after = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut pt_after) };
    let fg_after = unsafe { GetForegroundWindow() } as usize as u64;

    let passed = clicks >= 2
        && typed == test_text
        && after_shot.non_blank_ratio > 0.05
        && desktop_shot.non_blank_ratio > 0.05
        && wait_win["ok"].as_bool().unwrap_or(false)
        && win_resize["ok"].as_bool().unwrap_or(false)
        && parallel_passed
        && audio_mute_passed
        && builtin_capture_passed
        && pt_before.x == pt_after.x
        && pt_before.y == pt_after.y
        && fg_before == fg_after;

    Ok(json!({
        "passed": passed,
        "version": env!("CARGO_PKG_VERSION"),
        "launched_pid": launched_pid,
        "desktop_name": summary.desktop_name,
        "elements_found": scan.elements.len(),
        "clicks_recorded": clicks,
        "typed_recorded": typed,
        "expected_text": test_text,
        "wait_window_ok": wait_win["ok"],
        "window_resize_ok": win_resize["ok"],
        "desktop_shot_path": desktop_shot.path,
        "desktop_shot_scope": desktop_shot.scope,
        "scan_annotated_shot": scan.screenshot.map(|s| s.path),
        "after_shot": after_shot.path,
        "after_non_blank_ratio": after_shot.non_blank_ratio,
        "after_content_variance_ratio": after_shot.content_variance_ratio,
        "after_client_content_variance_ratio": after_shot.client_content_variance_ratio,
        "after_client_is_uniform": after_shot.client_is_uniform,
        "after_is_uniform": after_shot.is_uniform,
        "capture_method": after_shot.method,
        "parallel_passed": parallel_passed,
        "parallel_duration_ms": par_res.duration_ms,
        "audio_mute_passed": audio_mute_passed,
        "audio_endpoints_present": audio_endpoints > 0,
        "audio_endpoints_count": audio_endpoints,
        "audio_pid_muted_in_mixer": audio_pid_muted,
        "audio_guard_stats": audio_stats,
        "builtin_capture_passed": builtin_capture_passed,
        "win_client_shot_dims": [win_client_shot.width, win_client_shot.height],
        "fullscreen_shot_dims": [full_shot.width, full_shot.height],
        "region_shot_dims": [reg_shot.width, reg_shot.height],
        "in_sandbox_capture_exit": in_sb_exec.exit_code,
        "in_sandbox_capture_ok": in_sb_ok,
        "active_sandboxes_after": mgr.list().len(),
        "cursor_before": [pt_before.x, pt_before.y],
        "cursor_after": [pt_after.x, pt_after.y],
        "cursor_unchanged": pt_before.x == pt_after.x && pt_before.y == pt_after.y,
        "foreground_unchanged": fg_before == fg_after,
        "destroy": destroy_res
    }))
}
