//! Self-contained Win32 hidden-desktop GUI fixture & zero-interference selftest.
//!
//! `sandbox-mcp selftest-gui <state_file>` renders a crisp Win32 dialog with a
//! clickable Button and Edit control (writing live clicks/text to `<state_file>`).
//! `sandbox-mcp selftest` creates a hidden-desktop sandbox, launches the fixture,
//! captures a screenshot + SoM scan, clicks the button via `PostMessageW`, types
//! Unicode Chinese text via `WM_CHAR`, verifies zero drift in real `GetCursorPos`
//! and `GetForegroundWindow`, destroys the sandbox, and verifies zero orphans.

use crate::manager::SandboxManager;
use crate::models::{CreateSandboxRequest, KeyboardRequest, MouseRequest, SandboxMode};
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

pub fn run_selftest() -> Result<serde_json::Value> {
    let mut pt_before = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut pt_before) };
    let fg_before = unsafe { GetForegroundWindow() } as usize as u64;

    let mgr = SandboxManager::new();
    let summary = mgr.create(CreateSandboxRequest {
        name: Some("selftest".into()),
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
        &[exe, "selftest-gui".into(), state_file.clone()],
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

    // Test both raw PostMessageW click and typing Unicode text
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
        steps: 1,
        delta: None,
        button_mode: "bm_click".into(),
        modifiers: vec![],
        post_delay_ms: 80,
    })?;
    let test_text = "沙箱测试OK_123";
    let _ = mgr.keyboard(&KeyboardRequest {
        sandbox_id: sb_id.clone(),
        action: "type".into(),
        hwnd: Some(scan.hwnd),
        tag: Some(edit_tag),
        text: Some(test_text.into()),
        key: None,
        hotkey: None,
        post_delay_ms: 100,
    })?;

    let after_shot = mgr.screenshot(&sb_id, Some(scan.hwnd), 1.0, None, false, false)?;
    let state_raw = std::fs::read_to_string(&state_file).unwrap_or_default();
    let state_json: serde_json::Value = serde_json::from_str(&state_raw).unwrap_or(json!({}));
    let clicks = state_json["clicks"].as_u64().unwrap_or(0);
    let typed = state_json["text"].as_str().unwrap_or("").to_string();

    let mut pt_after = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut pt_after) };
    let fg_after = unsafe { GetForegroundWindow() } as usize as u64;

    let destroy_res = mgr.destroy(&sb_id, false)?;
    let passed = clicks >= 2
        && typed == test_text
        && after_shot.non_blank_ratio > 0.05
        && pt_before.x == pt_after.x
        && pt_before.y == pt_after.y
        && fg_before == fg_after;

    Ok(json!({
        "passed": passed,
        "launched_pid": launched_pid,
        "desktop_name": summary.desktop_name,
        "elements_found": scan.elements.len(),
        "clicks_recorded": clicks,
        "typed_recorded": typed,
        "expected_text": test_text,
        "scan_annotated_shot": scan.screenshot.map(|s| s.path),
        "after_shot": after_shot.path,
        "after_non_blank_ratio": after_shot.non_blank_ratio,
        "after_content_variance_ratio": after_shot.content_variance_ratio,
        "after_client_content_variance_ratio": after_shot.client_content_variance_ratio,
        "after_client_is_uniform": after_shot.client_is_uniform,
        "after_is_uniform": after_shot.is_uniform,
        "capture_method": after_shot.method,
        "cursor_before": [pt_before.x, pt_before.y],
        "cursor_after": [pt_after.x, pt_after.y],
        "cursor_unchanged": pt_before.x == pt_after.x && pt_before.y == pt_after.y,
        "foreground_unchanged": fg_before == fg_after,
        "destroy": destroy_res
    }))
}
