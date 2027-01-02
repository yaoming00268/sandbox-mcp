//! Private Win32 Hidden Desktop worker (`CreateDesktopW` + `SetThreadDesktop`).
//!
//! Zero-interference guarantee:
//!   - NEVER calls `SetCursorPos`, `SendInput`, `mouse_event`, `keybd_event`,
//!     `SetForegroundWindow`, or `SwitchDesktop`.
//!   - All window enumeration, child inspection, `PrintWindow` / `BitBlt` capture,
//!     and `PostMessageW` mouse/keyboard events run on a dedicated OS thread bound
//!     to the sandbox's private hidden desktop (`WinSta0\SandboxMcp_<id>`).

use crate::bitmap::RgbaImage;
use crate::models::{CaptureRegion, CaptureResult, CropRect, RectInfo, UiElement, WindowInfo};
use anyhow::{anyhow, bail, Result};
use std::ffi::OsStr;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    GetDIBits, GetWindowDC, InvalidateRect, ReleaseDC, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows_sys::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, EnumDesktopWindows, SetThreadDesktop, HDESK,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    IsWindowEnabled, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F10,
    VK_F11, VK_F12, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_HOME, VK_LEFT,
    VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ChildWindowFromPointEx, EnumChildWindows, GetClassNameW, GetClientRect, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, PostMessageW, SendMessageW, BM_CLICK, CWP_SKIPINVISIBLE,
    CWP_SKIPTRANSPARENT, PW_RENDERFULLCONTENT, WM_CHAR, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP,
};

const MK_LBUTTON: u32 = 0x0001;
const MK_RBUTTON: u32 = 0x0002;
const MK_SHIFT: u32 = 0x0004;
const MK_CONTROL: u32 = 0x0008;
const MK_MBUTTON: u32 = 0x0010;

const DESKTOP_ALL_ACCESS: u32 = 0x01FF;
const EM_SETSEL: u32 = 0x00B1;
const WM_PRINT: u32 = 0x0317;
const WM_PRINTCLIENT: u32 = 0x0318;
const WM_MOUSEHWHEEL: u32 = 0x020E;
const WM_ACTIVATE: u32 = 0x0006;
const WM_CLOSE: u32 = 0x0010;
const WM_SYSCOMMAND: u32 = 0x0112;
const SC_MINIMIZE: usize = 0xF020;
const SC_MAXIMIZE: usize = 0xF030;
const SC_RESTORE: usize = 0xF120;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const HWND_TOP: HWND = std::ptr::null_mut();
const PRF_ALL: isize = 0x0001 | 0x0002 | 0x0004 | 0x0008 | 0x0010 | 0x0020;
const PRF_CLIENT_ALL: isize = 0x0004 | 0x0008 | 0x0010;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;

const GL_MIRROR_MAGIC: u32 = 0x474C_4D52; // "GLMR"
const GL_MIRROR_HEADER_SIZE: usize = 64;
const GL_MIRROR_MAX_PIXEL_BYTES: usize = 3840 * 2160 * 4;
const GL_MIRROR_MAP_BYTES: usize = GL_MIRROR_HEADER_SIZE + GL_MIRROR_MAX_PIXEL_BYTES;

#[repr(C)]
struct GlMirrorHeader {
    magic: u32,
    version: u32,
    req_seq: AtomicU32,
    ack_seq: AtomicU32,
    frame_seq: AtomicU32,
    width: u32,
    height: u32,
    format: u32,
    data_len: u32,
    pid: u32,
    write_lock: AtomicU32,
    reserved: [u32; 5],
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn make_lparam(x: i32, y: i32) -> LPARAM {
    let lx = (x as i16) as u16 as usize;
    let ly = (y as i16) as u16 as usize;
    (lx | (ly << 16)) as isize
}

fn make_wheel_wparam(delta: i32, mods: usize) -> WPARAM {
    let d = (delta as i16) as u16 as usize;
    (d << 16) | (mods & 0xFFFF)
}

#[derive(Debug, Clone)]
pub struct MouseEventSpec {
    pub action: String,
    pub top_hwnd: u64,
    pub target_hwnd: Option<u64>,
    pub rel_x: i32,
    pub rel_y: i32,
    pub to_rel_x: Option<i32>,
    pub to_rel_y: Option<i32>,
    pub coord_space: String,
    pub button: Option<String>,
    pub direction: Option<String>,
    pub clicks: Option<i32>,
    pub dwell_ms: Option<u64>,
    pub steps: u32,
    pub delta: i32,
    pub button_mode: String,
    pub modifiers: Vec<String>,
    pub post_delay_ms: u64,
}

#[derive(Debug, Clone)]
pub struct KeyboardEventSpec {
    pub action: String,
    pub top_hwnd: u64,
    pub target_hwnd: Option<u64>,
    pub text: Option<String>,
    pub key: Option<String>,
    pub hotkey: Option<String>,
    pub repeat: u32,
    pub clear_first: bool,
    pub char_delay_ms: u64,
    pub post_delay_ms: u64,
}

#[derive(Debug, Clone)]
pub struct WindowOpSpec {
    pub op: String,
    pub hwnd: Option<u64>,
    pub title_contains: Option<String>,
    pub class_name: Option<String>,
    pub pid: Option<u32>,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub w: Option<i32>,
    pub h: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct CaptureSpec {
    pub mode: String,
    pub hwnd: Option<u64>,
    pub title_contains: Option<String>,
    pub class_name: Option<String>,
    pub pid: Option<u32>,
    pub client_only: bool,
    pub fit_windows: Option<bool>,
    pub region: Option<CaptureRegion>,
    pub relative_to: Option<String>,
    pub coord_space: String,
    pub crop: Option<CropRect>,
    pub save_path: String,
    pub downscale: f32,
    pub annotate_elements: Option<Vec<UiElement>>,
    pub draw_grid: bool,
    pub grid_normalized: bool,
    pub cursor_pos: Option<(i32, i32)>,
    pub return_base64: bool,
}

enum DeskCmd {
    ListWindows {
        include_hidden: bool,
        reply: Sender<Result<Vec<WindowInfo>>>,
    },
    ScanUi {
        hwnd: Option<u64>,
        include_static: bool,
        reply: Sender<Result<(WindowInfo, Vec<UiElement>)>>,
    },
    CaptureUnified {
        spec: CaptureSpec,
        reply: Sender<Result<CaptureResult>>,
    },
    Capture {
        hwnd: Option<u64>,
        save_path: String,
        downscale: f32,
        crop: Option<CropRect>,
        annotate_elements: Option<Vec<UiElement>>,
        draw_grid: bool,
        grid_normalized: bool,
        cursor_pos: Option<(i32, i32)>,
        return_base64: bool,
        reply: Sender<Result<crate::models::CaptureResult>>,
    },
    #[allow(dead_code)]
    CaptureDesktop {
        save_path: String,
        downscale: f32,
        crop: Option<CropRect>,
        draw_grid: bool,
        grid_normalized: bool,
        cursor_pos: Option<(i32, i32)>,
        return_base64: bool,
        reply: Sender<Result<crate::models::CaptureResult>>,
    },
    WindowOp {
        spec: WindowOpSpec,
        reply: Sender<Result<serde_json::Value>>,
    },
    CaptureRgba {
        hwnd: Option<u64>,
        reply: Sender<Result<RgbaImage>>,
    },
    Mouse {
        spec: MouseEventSpec,
        reply: Sender<Result<serde_json::Value>>,
    },
    Keyboard {
        spec: KeyboardEventSpec,
        reply: Sender<Result<serde_json::Value>>,
    },
    Shutdown,
}

pub struct HiddenDesktop {
    pub lp_desktop: String,
    tx: Sender<DeskCmd>,
    worker: Option<JoinHandle<()>>,
}

impl HiddenDesktop {
    pub fn create(desktop_short_name: &str) -> Result<Self> {
        let short = desktop_short_name.to_string();
        let lp_desktop = format!("WinSta0\\{short}");
        let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
        let (tx, rx) = mpsc::channel::<DeskCmd>();

        let short_for_thread = short.clone();
        let worker = thread::Builder::new()
            .name(format!("desk-{short}"))
            .spawn(move || desktop_worker_main(&short_for_thread, init_tx, rx))
            .map_err(|e| anyhow!("failed spawning hidden desktop thread: {e}"))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                lp_desktop,
                tx,
                worker: Some(worker),
            }),
            Ok(Err(e)) => {
                let _ = worker.join();
                Err(e)
            }
            Err(_) => {
                let _ = worker.join();
                Err(anyhow!("hidden desktop worker exited prematurely"))
            }
        }
    }

    pub fn list_windows(&self, include_hidden: bool) -> Result<Vec<WindowInfo>> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(DeskCmd::ListWindows {
                include_hidden,
                reply: rtx,
            })
            .map_err(|_| anyhow!("hidden desktop worker closed"))?;
        rrx.recv().map_err(|_| anyhow!("desktop reply dropped"))?
    }

    pub fn scan_ui(&self, hwnd: Option<u64>, include_static: bool) -> Result<(WindowInfo, Vec<UiElement>)> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(DeskCmd::ScanUi {
                hwnd,
                include_static,
                reply: rtx,
            })
            .map_err(|_| anyhow!("hidden desktop worker closed"))?;
        rrx.recv().map_err(|_| anyhow!("desktop reply dropped"))?
    }

    pub fn capture_unified(&self, spec: CaptureSpec) -> Result<CaptureResult> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(DeskCmd::CaptureUnified { spec, reply: rtx })
            .map_err(|_| anyhow!("hidden desktop worker closed"))?;
        rrx.recv().map_err(|_| anyhow!("desktop reply dropped"))?
    }

    pub fn capture(
        &self,
        hwnd: Option<u64>,
        save_path: String,
        downscale: f32,
        crop: Option<CropRect>,
        annotate_elements: Option<Vec<UiElement>>,
        draw_grid: bool,
        grid_normalized: bool,
        cursor_pos: Option<(i32, i32)>,
        return_base64: bool,
    ) -> Result<crate::models::CaptureResult> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(DeskCmd::Capture {
                hwnd,
                save_path,
                downscale,
                crop,
                annotate_elements,
                draw_grid,
                grid_normalized,
                cursor_pos,
                return_base64,
                reply: rtx,
            })
            .map_err(|_| anyhow!("hidden desktop worker closed"))?;
        rrx.recv().map_err(|_| anyhow!("desktop reply dropped"))?
    }

    #[allow(dead_code)]
    pub fn capture_desktop(
        &self,
        save_path: String,
        downscale: f32,
        crop: Option<CropRect>,
        draw_grid: bool,
        grid_normalized: bool,
        cursor_pos: Option<(i32, i32)>,
        return_base64: bool,
    ) -> Result<crate::models::CaptureResult> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(DeskCmd::CaptureDesktop {
                save_path,
                downscale,
                crop,
                draw_grid,
                grid_normalized,
                cursor_pos,
                return_base64,
                reply: rtx,
            })
            .map_err(|_| anyhow!("hidden desktop worker closed"))?;
        rrx.recv().map_err(|_| anyhow!("desktop reply dropped"))?
    }

    pub fn window_op(&self, spec: WindowOpSpec) -> Result<serde_json::Value> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(DeskCmd::WindowOp { spec, reply: rtx })
            .map_err(|_| anyhow!("hidden desktop worker closed"))?;
        rrx.recv().map_err(|_| anyhow!("desktop reply dropped"))?
    }

    pub fn capture_rgba(&self, hwnd: Option<u64>) -> Result<RgbaImage> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(DeskCmd::CaptureRgba { hwnd, reply: rtx })
            .map_err(|_| anyhow!("hidden desktop worker closed"))?;
        rrx.recv().map_err(|_| anyhow!("desktop reply dropped"))?
    }

    pub fn mouse(&self, spec: MouseEventSpec) -> Result<serde_json::Value> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(DeskCmd::Mouse { spec, reply: rtx })
            .map_err(|_| anyhow!("hidden desktop worker closed"))?;
        rrx.recv().map_err(|_| anyhow!("desktop reply dropped"))?
    }

    pub fn keyboard(&self, spec: KeyboardEventSpec) -> Result<serde_json::Value> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(DeskCmd::Keyboard { spec, reply: rtx })
            .map_err(|_| anyhow!("hidden desktop worker closed"))?;
        rrx.recv().map_err(|_| anyhow!("desktop reply dropped"))?
    }
}

impl Drop for HiddenDesktop {
    fn drop(&mut self) {
        let _ = self.tx.send(DeskCmd::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn desktop_worker_main(short_name: &str, init_tx: Sender<Result<()>>, rx: Receiver<DeskCmd>) {
    let name_w = to_wide_null(short_name);
    let hdesk: HDESK = unsafe {
        CreateDesktopW(
            name_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            DESKTOP_ALL_ACCESS,
            std::ptr::null(),
        )
    };
    if hdesk.is_null() {
        let err = unsafe { GetLastError() };
        let _ = init_tx.send(Err(anyhow!("CreateDesktopW('{short_name}') failed (error {err})")));
        return;
    }

    let ok = unsafe { SetThreadDesktop(hdesk) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        unsafe { CloseDesktop(hdesk) };
        let _ = init_tx.send(Err(anyhow!("SetThreadDesktop('{short_name}') failed (error {err})")));
        return;
    }

    let _ = init_tx.send(Ok(()));

    while let Ok(cmd) = rx.recv() {
        match cmd {
            DeskCmd::ListWindows {
                include_hidden,
                reply,
            } => {
                let _ = reply.send(Ok(enum_windows_on_desk(hdesk, include_hidden)));
            }
            DeskCmd::ScanUi {
                hwnd,
                include_static,
                reply,
            } => {
                let _ = reply.send(scan_ui_impl(hdesk, hwnd, include_static));
            }
            DeskCmd::CaptureUnified { spec, reply } => {
                let _ = reply.send(capture_unified_impl(hdesk, spec));
            }
            DeskCmd::Capture {
                hwnd,
                save_path,
                downscale,
                crop,
                annotate_elements,
                draw_grid,
                grid_normalized,
                cursor_pos,
                return_base64,
                reply,
            } => {
                let _ = reply.send(capture_impl(
                    hdesk,
                    hwnd,
                    &save_path,
                    downscale,
                    crop,
                    annotate_elements.as_deref(),
                    draw_grid,
                    grid_normalized,
                    cursor_pos,
                    return_base64,
                ));
            }
            DeskCmd::CaptureDesktop {
                save_path,
                downscale,
                crop,
                draw_grid,
                grid_normalized,
                cursor_pos,
                return_base64,
                reply,
            } => {
                let _ = reply.send(capture_desktop_impl(
                    hdesk,
                    &save_path,
                    downscale,
                    crop,
                    draw_grid,
                    grid_normalized,
                    cursor_pos,
                    return_base64,
                ));
            }
            DeskCmd::WindowOp { spec, reply } => {
                let _ = reply.send(window_op_impl(hdesk, spec));
            }
            DeskCmd::CaptureRgba { hwnd, reply } => {
                let res = resolve_target_window(hdesk, hwnd).and_then(|win| {
                    let w = win.rect.w.max(1) as u32;
                    let h = win.rect.h.max(1) as u32;
                    let ((img, _), _) = capture_hwnd_rgba(win.hwnd as usize as HWND, &win.rect, w, h)?;
                    Ok(img)
                });
                let _ = reply.send(res);
            }
            DeskCmd::Mouse { spec, reply } => {
                let _ = reply.send(mouse_impl(spec));
            }
            DeskCmd::Keyboard { spec, reply } => {
                let _ = reply.send(keyboard_impl(spec));
            }
            DeskCmd::Shutdown => break,
        }
    }

    unsafe {
        let _ = CloseDesktop(hdesk);
    }
}

fn get_window_title(hwnd: HWND) -> String {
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

fn get_class_name(hwnd: HWND) -> String {
    let mut buf = vec![0u16; 256];
    let got = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if got <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..got as usize])
    }
}

fn get_window_rect_info(hwnd: HWND) -> RectInfo {
    let mut r: RECT = unsafe { zeroed() };
    let ok = unsafe { GetWindowRect(hwnd, &mut r) };
    if ok == 0 {
        return RectInfo { x: 0, y: 0, w: 0, h: 0 };
    }
    RectInfo {
        x: r.left,
        y: r.top,
        w: (r.right - r.left).max(0),
        h: (r.bottom - r.top).max(0),
    }
}

fn build_window_info(hwnd: HWND) -> WindowInfo {
    let mut pid: u32 = 0;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    WindowInfo {
        hwnd: hwnd as usize as u64,
        pid,
        title: get_window_title(hwnd),
        class_name: get_class_name(hwnd),
        rect: get_window_rect_info(hwnd),
        visible: unsafe { IsWindowVisible(hwnd) != 0 },
        enabled: unsafe { IsWindowEnabled(hwnd) != 0 },
    }
}

unsafe extern "system" fn enum_top_windows_cb(hwnd: HWND, lparam: LPARAM) -> i32 {
    let ctx = &mut *(lparam as *mut (bool, Vec<WindowInfo>));
    let info = build_window_info(hwnd);
    if ctx.0 || (info.visible && info.rect.w > 0 && info.rect.h > 0) {
        ctx.1.push(info);
    }
    1
}

fn enum_windows_on_desk(hdesk: HDESK, include_hidden: bool) -> Vec<WindowInfo> {
    let mut ctx = (include_hidden, Vec::<WindowInfo>::new());
    unsafe {
        EnumDesktopWindows(
            hdesk,
            Some(enum_top_windows_cb),
            &mut ctx as *mut _ as LPARAM,
        );
    }
    ctx.1
}

fn resolve_target_window(hdesk: HDESK, hwnd_opt: Option<u64>) -> Result<WindowInfo> {
    if let Some(h) = hwnd_opt {
        let hwnd = h as usize as HWND;
        if unsafe { IsWindow(hwnd) == 0 } {
            bail!("HWND {h} is not a valid window");
        }
        return Ok(build_window_info(hwnd));
    }
    let wins = enum_windows_on_desk(hdesk, false);
    // Pick largest visible titled window first, else largest visible window
    let best = wins
        .iter()
        .max_by_key(|w| {
            let area = (w.rect.w as i64) * (w.rect.h as i64);
            let titled = if !w.title.trim().is_empty() { 1i64 } else { 0i64 };
            (titled, area)
        })
        .cloned();
    best.ok_or_else(|| anyhow!("no visible window found on sandbox hidden desktop"))
}

fn classify_role(class_name: &str) -> (&'static str, bool) {
    let c = class_name.to_ascii_lowercase();
    if c.contains("button") || c.contains("pushbutton") {
        ("button", true)
    } else if c.contains("edit") || c.contains("richedit") || c.contains("textedit") {
        ("input", true)
    } else if c.contains("combobox") {
        ("combobox", true)
    } else if c.contains("listbox") || c.contains("listview") || c.contains("treeview") {
        ("list", true)
    } else if c.contains("tabcontrol") || c.contains("systabcontrol") {
        ("tab", true)
    } else if c.contains("scrollbar") {
        ("scrollbar", true)
    } else if c.contains("static") {
        ("label", false)
    } else if c.contains("qt") {
        ("qt_widget", true)
    } else {
        ("control", true)
    }
}

unsafe extern "system" fn enum_child_cb(hwnd: HWND, lparam: LPARAM) -> i32 {
    let out = &mut *(lparam as *mut Vec<HWND>);
    out.push(hwnd);
    1
}

fn scan_ui_impl(hdesk: HDESK, hwnd_opt: Option<u64>, include_static: bool) -> Result<(WindowInfo, Vec<UiElement>)> {
    let win = resolve_target_window(hdesk, hwnd_opt)?;
    let top_hwnd = win.hwnd as usize as HWND;
    let mut children: Vec<HWND> = Vec::new();
    unsafe {
        EnumChildWindows(top_hwnd, Some(enum_child_cb), &mut children as *mut _ as LPARAM);
    }

    let mut elements = Vec::new();
    let mut tag = 1usize;
    for child in children {
        let visible = unsafe { IsWindowVisible(child) != 0 };
        if !visible {
            continue;
        }
        let rect_abs = get_window_rect_info(child);
        if rect_abs.w <= 2 || rect_abs.h <= 2 {
            continue;
        }
        let rel = RectInfo {
            x: rect_abs.x - win.rect.x,
            y: rect_abs.y - win.rect.y,
            w: rect_abs.w,
            h: rect_abs.h,
        };
        let class_name = get_class_name(child);
        let text = get_window_title(child);
        let (role, interactive) = classify_role(&class_name);
        if !include_static && !interactive && text.trim().is_empty() {
            continue;
        }
        let enabled = unsafe { IsWindowEnabled(child) != 0 };
        elements.push(UiElement {
            tag,
            hwnd: child as usize as u64,
            parent_hwnd: win.hwnd,
            class_name,
            text,
            role: role.to_string(),
            center_x: rel.x + rel.w / 2,
            center_y: rel.y + rel.h / 2,
            rect: rel,
            visible,
            enabled,
            interactive,
        });
        tag += 1;
    }

    Ok((win, elements))
}

fn client_box_in_window(hwnd: HWND, win_rect: &RectInfo) -> (u32, u32, u32, u32) {
    let mut cr: RECT = unsafe { zeroed() };
    let mut pt = POINT { x: 0, y: 0 };
    let ok_cr = unsafe { GetClientRect(hwnd, &mut cr) } != 0;
    let ok_pt = unsafe { ClientToScreen(hwnd, &mut pt) } != 0;
    let w = win_rect.w.max(1) as u32;
    let h = win_rect.h.max(1) as u32;
    if !ok_cr || !ok_pt || cr.right <= 0 || cr.bottom <= 0 {
        return (0, 0, w, h);
    }
    let x0 = (pt.x - win_rect.x).max(0) as u32;
    let y0 = (pt.y - win_rect.y).max(0) as u32;
    let x1 = x0.saturating_add(cr.right as u32).min(w);
    let y1 = y0.saturating_add(cr.bottom as u32).min(h);
    if x1 <= x0 || y1 <= y0 {
        (0, 0, w, h)
    } else {
        (x0, y0, x1, y1)
    }
}

fn capture_score(img: &RgbaImage, cbox: (u32, u32, u32, u32)) -> (u8, i32, u8, i32) {
    let (x0, y0, x1, y1) = cbox;
    let client_non_uniform = u8::from(!img.is_uniform_or_blank_in_rect(x0, y0, x1, y1));
    let client_var = (img.content_variance_ratio_in_rect(x0, y0, x1, y1) * 100_000.0) as i32;
    let full_non_uniform = u8::from(!img.is_uniform_or_blank());
    let full_var = (img.content_variance_ratio() * 100_000.0) as i32;
    (client_non_uniform, client_var, full_non_uniform, full_var)
}

fn consider_capture(
    best: &mut Option<(RgbaImage, &'static str)>,
    img: RgbaImage,
    label: &'static str,
    cbox: (u32, u32, u32, u32),
) {
    let replace = match best {
        None => true,
        Some((cur, _)) => capture_score(&img, cbox) > capture_score(cur, cbox),
    };
    if replace {
        *best = Some((img, label));
    }
}

fn try_read_gl_mirror_hwnd(hwnd: HWND) -> Option<RgbaImage> {
    unsafe {
        let name = format!("Local\\SandboxMcpGl_{:x}", hwnd as usize);
        let name_w = to_wide_null(&name);
        let handle: HANDLE = OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, name_w.as_ptr());
        if handle.is_null() {
            return None;
        }
        let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, GL_MIRROR_MAP_BYTES);
        let ptr = view.Value as *mut u8;
        if ptr.is_null() {
            CloseHandle(handle);
            return None;
        }

        let hdr = &*(ptr as *const GlMirrorHeader);
        if hdr.magic != GL_MIRROR_MAGIC {
            let _ = UnmapViewOfFile(view);
            CloseHandle(handle);
            return None;
        }

        // Request a fresh frame from the hook on next SwapBuffers, nudging a repaint without stealing focus.
        let prev_frame = hdr.frame_seq.load(Ordering::Acquire);
        let req = hdr.req_seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
        let deadline = Instant::now() + Duration::from_millis(220);
        while Instant::now() < deadline {
            if hdr.ack_seq.load(Ordering::Acquire) == req
                || hdr.frame_seq.load(Ordering::Acquire) != prev_frame
            {
                break;
            }
            thread::sleep(Duration::from_millis(12));
        }

        // Read frame consistently via seqlock
        let mut out: Option<RgbaImage> = None;
        for _ in 0..8 {
            let s1 = hdr.write_lock.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            let w = hdr.width;
            let h = hdr.height;
            let len = hdr.data_len as usize;
            let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
            if w >= 4 && h >= 4 && len == expected && len <= GL_MIRROR_MAX_PIXEL_BYTES {
                let slice = std::slice::from_raw_parts(ptr.add(GL_MIRROR_HEADER_SIZE), len);
                let img = RgbaImage::from_rgba_bottom_up(w, h, slice);
                let s2 = hdr.write_lock.load(Ordering::Acquire);
                if s1 == s2 {
                    out = Some(img);
                    break;
                }
            } else {
                break;
            }
        }

        let _ = UnmapViewOfFile(view);
        CloseHandle(handle);
        out
    }
}

fn try_apply_gl_mirror(
    hwnd: HWND,
    win_rect: &RectInfo,
    cbox: (u32, u32, u32, u32),
    base: &mut Option<(RgbaImage, &'static str)>,
) {
    // 1. Top-level window OpenGL mirror (raw WGL, GLFW, SDL, Qt QOpenGLWidget, glow/egui)
    if let Some(gl_img) = try_read_gl_mirror_hwnd(hwnd) {
        if !gl_img.is_uniform_or_blank() {
            if let Some((ref mut frame, _)) = base {
                frame.composite_at(&gl_img, cbox.0, cbox.1);
                let next = frame.clone_image();
                *base = Some((next, "PrintWindow+GlMirror"));
            } else {
                *base = Some((gl_img, "GlMirror"));
            }
            return;
        }
    }

    // 2. Embedded child-HWND OpenGL viewport (e.g. CAD/3D editor canvas inside Win32 frame)
    let mut children: Vec<HWND> = Vec::new();
    unsafe {
        EnumChildWindows(hwnd, Some(enum_child_cb), &mut children as *mut _ as LPARAM);
    }
    let mut composited_any = false;
    for child in children {
        if unsafe { IsWindowVisible(child) == 0 } {
            continue;
        }
        if let Some(gl_img) = try_read_gl_mirror_hwnd(child) {
            if gl_img.is_uniform_or_blank() {
                continue;
            }
            let cr = get_window_rect_info(child);
            let dx = (cr.x - win_rect.x).max(0) as u32;
            let dy = (cr.y - win_rect.y).max(0) as u32;
            if let Some((ref mut frame, _)) = base {
                frame.composite_at(&gl_img, dx, dy);
                composited_any = true;
            }
        }
    }
    if composited_any {
        if let Some((ref frame, _)) = base {
            let next = frame.clone_image();
            *base = Some((next, "PrintWindow+ChildGlMirror"));
        }
    }
}

fn capture_hwnd_rgba(hwnd: HWND, win_rect: &RectInfo, w: u32, h: u32) -> Result<((RgbaImage, &'static str), (u32, u32, u32, u32))> {
    let cbox = client_box_in_window(hwnd, win_rect);
    let client_needs_fallback = |b: &Option<(RgbaImage, &'static str)>| {
        b.as_ref()
            .map(|(img, _)| img.is_uniform_or_blank_in_rect(cbox.0, cbox.1, cbox.2, cbox.3))
            .unwrap_or(true)
    };

    unsafe {
        let hdc_src = GetWindowDC(hwnd);
        if hdc_src.is_null() {
            bail!("GetWindowDC failed");
        }
        let hdc_mem = CreateCompatibleDC(hdc_src);
        let hbmp = CreateCompatibleBitmap(hdc_src, w as i32, h as i32);
        if hdc_mem.is_null() || hbmp.is_null() {
            if !hbmp.is_null() {
                DeleteObject(hbmp);
            }
            if !hdc_mem.is_null() {
                DeleteDC(hdc_mem);
            }
            ReleaseDC(hwnd, hdc_src);
            bail!("failed creating compatible DC/bitmap");
        }
        let old = SelectObject(hdc_mem, hbmp);

        let mut best: Option<(RgbaImage, &'static str)> = None;

        // 1. PW_RENDERFULLCONTENT (best for GDI, QtQuick/D3D11, Mesa software GL, WebView2 SwiftShader)
        if PrintWindow(hwnd, hdc_mem, PW_RENDERFULLCONTENT) != 0 {
            if let Ok(img) = extract_dib_rgba(hdc_mem, hbmp, w, h) {
                consider_capture(&mut best, img, "PrintWindow(PW_RENDERFULLCONTENT)", cbox);
            }
        }

        // 2. Fallback: classic PrintWindow(0) if client area is still blank or flat single-color
        if client_needs_fallback(&best) {
            if PrintWindow(hwnd, hdc_mem, 0) != 0 {
                if let Ok(img) = extract_dib_rgba(hdc_mem, hbmp, w, h) {
                    consider_capture(&mut best, img, "PrintWindow(0)", cbox);
                }
            }
        }

        // 3. Fallback: WM_PRINT with full non-client/client/children flags
        if client_needs_fallback(&best) {
            let _ = SendMessageW(hwnd, WM_PRINT, hdc_mem as usize, PRF_ALL);
            if let Ok(img) = extract_dib_rgba(hdc_mem, hbmp, w, h) {
                consider_capture(&mut best, img, "WM_PRINT", cbox);
            }
        }

        // 4. Fallback: WM_PRINTCLIENT (never BitBlt(GetDC(hwnd)) — on an inactive hidden desktop
        //    BitBlt reads straight through to the user's real desktop!).
        if client_needs_fallback(&best) {
            let _ = SendMessageW(hwnd, WM_PRINTCLIENT, hdc_mem as usize, PRF_CLIENT_ALL);
            if let Ok(img) = extract_dib_rgba(hdc_mem, hbmp, w, h) {
                consider_capture(&mut best, img, "WM_PRINTCLIENT", cbox);
            }
        }

        SelectObject(hdc_mem, old);
        DeleteObject(hbmp);
        DeleteDC(hdc_mem);
        ReleaseDC(hwnd, hdc_src);

        // 5. Fallback for hardware OpenGL/WGL ICDs on hidden desktop: read sandbox GL mirror shm.
        if client_needs_fallback(&best) {
            try_apply_gl_mirror(hwnd, win_rect, cbox, &mut best);
        }

        let chosen = best.ok_or_else(|| anyhow!("all capture methods failed for HWND {}", hwnd as usize))?;
        Ok((chosen, cbox))
    }
}

unsafe fn extract_dib_rgba(
    hdc_mem: windows_sys::Win32::Graphics::Gdi::HDC,
    hbmp: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    w: u32,
    h: u32,
) -> Result<RgbaImage> {
    let mut bi: BITMAPINFO = zeroed();
    bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = w as i32;
    bi.bmiHeader.biHeight = -(h as i32); // negative => top-down
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = BI_RGB;

    let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
    let lines = GetDIBits(
        hdc_mem,
        hbmp,
        0,
        h,
        bgra.as_mut_ptr() as *mut _,
        &mut bi,
        DIB_RGB_COLORS,
    );
    if lines == 0 {
        bail!("GetDIBits failed");
    }
    Ok(RgbaImage::from_bgra_top_down(w, h, &bgra))
}

#[link(name = "user32")]
extern "system" {
    fn PrintWindow(hwnd: HWND, hdc_blt: windows_sys::Win32::Graphics::Gdi::HDC, n_flags: u32) -> i32;
    fn ScreenToClient(hwnd: HWND, lp_point: *mut POINT) -> i32;
    fn ClientToScreen(hwnd: HWND, lp_point: *mut POINT) -> i32;
    fn SetWindowPos(
        hwnd: HWND,
        hwnd_insert_after: HWND,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        u_flags: u32,
    ) -> i32;
    fn MapVirtualKeyW(u_code: u32, u_map_type: u32) -> u32;
    fn IsIconic(hwnd: HWND) -> i32;
    fn GetSystemMetrics(n_index: i32) -> i32;
    fn GetThreadDesktop(dw_thread_id: u32) -> HDESK;
}

extern "system" {
    fn GetCurrentThreadId() -> u32;
}

/// Capture directly on the calling thread's current Win32 desktop.
/// Used by in-sandbox `sandbox-capture` so sandboxed processes can take
/// leak-free `window` / `fullscreen` / `region` screenshots without touching
/// native `BitBlt(GetDC)` or spawning a host daemon.
pub fn capture_current_desktop(spec: CaptureSpec) -> Result<CaptureResult> {
    let hdesk = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    if hdesk.is_null() {
        bail!("GetThreadDesktop failed (error {})", unsafe { GetLastError() });
    }
    capture_unified_impl(hdesk, spec)
}

fn screen_metrics_dims() -> (i32, i32) {
    let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1280);
    let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(720);
    (sw, sh)
}

fn rects_intersect(a: &RectInfo, bx: i32, by: i32, bw: i32, bh: i32) -> bool {
    a.x < bx + bw && a.x + a.w > bx && a.y < by + bh && a.y + a.h > by
}

fn finalize_capture_image(
    mut img: RgbaImage,
    save_path: &str,
    crop: Option<&CropRect>,
    downscale: f32,
    draw_grid: bool,
    grid_normalized: bool,
    cursor_pos: Option<(i32, i32)>,
    return_base64: bool,
) -> Result<(RgbaImage, Option<String>, f32, f32, bool)> {
    if draw_grid {
        img.draw_coord_grid(grid_normalized, 100);
    }
    if let Some((cx, cy)) = cursor_pos {
        img.draw_cursor_reticle(cx, cy);
    }
    if let Some(cr) = crop {
        img = img.crop(cr);
    }
    if downscale > 1.01 {
        img = img.downscale(downscale);
    }
    let non_blank = img.non_blank_ratio();
    let content_variance = img.content_variance_ratio();
    let full_is_uniform = img.is_uniform_or_blank();
    let path = Path::new(save_path);
    img.save_png(path)?;
    let image_base64 = if return_base64 {
        use base64::Engine;
        let bytes = img.encode_png()?;
        Some(base64::engine::general_purpose::STANDARD.encode(bytes))
    } else {
        None
    };
    Ok((img, image_base64, non_blank, content_variance, full_is_uniform))
}

fn capture_unified_impl(hdesk: HDESK, spec: CaptureSpec) -> Result<CaptureResult> {
    let raw_mode = spec.mode.trim().to_ascii_lowercase();
    let has_win_filter = spec.hwnd.is_some()
        || spec.title_contains.is_some()
        || spec.class_name.is_some()
        || spec.pid.is_some();

    let resolve_win = || -> Result<WindowInfo> {
        if has_win_filter {
            find_matching_windows(
                hdesk,
                spec.hwnd,
                spec.title_contains.as_deref(),
                spec.class_name.as_deref(),
                spec.pid,
                true,
            )
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("no window matched filter on sandbox desktop"))
        } else {
            resolve_target_window(hdesk, None)
        }
    };

    match raw_mode.as_str() {
        "fullscreen" | "desktop" => {
            let fit_windows = spec.fit_windows.unwrap_or(raw_mode == "desktop");
            let wins: Vec<WindowInfo> = enum_windows_on_desk(hdesk, false)
                .into_iter()
                .filter(|w| {
                    let hwnd = w.hwnd as usize as HWND;
                    w.visible && w.rect.w > 0 && w.rect.h > 0 && unsafe { IsIconic(hwnd) == 0 }
                })
                .collect();

            if fit_windows && wins.is_empty() {
                bail!("no visible non-minimized window found on sandbox hidden desktop");
            }

            let (origin_x, origin_y, canvas_w, canvas_h) = if fit_windows {
                let min_x = wins.iter().map(|w| w.rect.x).min().unwrap_or(0);
                let min_y = wins.iter().map(|w| w.rect.y).min().unwrap_or(0);
                let max_x = wins.iter().map(|w| w.rect.x + w.rect.w).max().unwrap_or(1);
                let max_y = wins.iter().map(|w| w.rect.y + w.rect.h).max().unwrap_or(1);
                (
                    min_x,
                    min_y,
                    (max_x - min_x).max(1).min(4096) as u32,
                    (max_y - min_y).max(1).min(2160) as u32,
                )
            } else {
                let (sw, sh) = screen_metrics_dims();
                let max_win_r = wins.iter().map(|w| w.rect.x + w.rect.w).max().unwrap_or(0);
                let max_win_b = wins.iter().map(|w| w.rect.y + w.rect.h).max().unwrap_or(0);
                (
                    0,
                    0,
                    sw.max(max_win_r).max(1).min(4096) as u32,
                    sh.max(max_win_b).max(1).min(2160) as u32,
                )
            };

            let mut canvas = RgbaImage::new_filled(canvas_w, canvas_h, [24, 24, 28, 255]);
            for w in wins.iter().rev() {
                let hwnd = w.hwnd as usize as HWND;
                let ww = w.rect.w.max(1) as u32;
                let wh = w.rect.h.max(1) as u32;
                if let Ok(((img, _), _)) = capture_hwnd_rgba(hwnd, &w.rect, ww, wh) {
                    canvas.composite_signed(&img, w.rect.x - origin_x, w.rect.y - origin_y);
                }
            }

            let orig_w = canvas.width;
            let orig_h = canvas.height;
            let top_hwnd = wins.first().map(|w| w.hwnd).unwrap_or(0);
            let desktop_cursor = spec.cursor_pos.and_then(|(cx, cy)| {
                let tw = wins.first()?;
                Some((tw.rect.x - origin_x + cx, tw.rect.y - origin_y + cy))
            });

            let (img, image_base64, non_blank, content_variance, is_uniform) =
                finalize_capture_image(
                    canvas,
                    &spec.save_path,
                    spec.crop.as_ref(),
                    spec.downscale,
                    spec.draw_grid,
                    spec.grid_normalized,
                    desktop_cursor,
                    spec.return_base64,
                )?;

            Ok(CaptureResult {
                hwnd: top_hwnd,
                title: format!("HiddenDesktop ({} windows)", wins.len()),
                path: spec.save_path,
                orig_width: orig_w,
                orig_height: orig_h,
                width: img.width,
                height: img.height,
                method: "DesktopComposite(PrintWindow)".to_string(),
                non_blank_ratio: non_blank,
                content_variance_ratio: content_variance,
                is_uniform,
                client_content_variance_ratio: content_variance,
                client_is_uniform: is_uniform,
                scope: Some("desktop".to_string()),
                capture_mode: Some("fullscreen".to_string()),
                coord_space: Some(
                    if spec.grid_normalized { "normalized_1000" } else { "pixel" }.to_string(),
                ),
                window_rect: Some(RectInfo {
                    x: origin_x,
                    y: origin_y,
                    w: canvas_w as i32,
                    h: canvas_h as i32,
                }),
                cursor_pos: desktop_cursor.map(|(x, y)| [x, y]),
                windows: Some(wins),
                image_base64,
            })
        }
        "region" | "rect" => {
            let region = spec
                .region
                .clone()
                .or_else(|| spec.crop.as_ref().map(CaptureRegion::from_crop))
                .ok_or_else(|| anyhow!("region capture requires 'region' or 'crop'"))?;
            let rel_to = spec
                .relative_to
                .as_deref()
                .unwrap_or(if has_win_filter { "window" } else { "screen" })
                .to_ascii_lowercase();

            if rel_to == "window" {
                let win = resolve_win()?;
                let w = win.rect.w.max(1) as u32;
                let h = win.rect.h.max(1) as u32;
                let hwnd = win.hwnd as usize as HWND;
                let ((mut img, method), cbox) = capture_hwnd_rgba(hwnd, &win.rect, w, h)?;
                let mut base_rect = win.rect.clone();
                if spec.client_only {
                    let cw = cbox.2.saturating_sub(cbox.0).max(1);
                    let ch = cbox.3.saturating_sub(cbox.1).max(1);
                    img = img.crop(&CropRect {
                        x: cbox.0,
                        y: cbox.1,
                        w: cw,
                        h: ch,
                    });
                    base_rect = RectInfo {
                        x: win.rect.x + cbox.0 as i32,
                        y: win.rect.y + cbox.1 as i32,
                        w: cw as i32,
                        h: ch as i32,
                    };
                }
                let r = region.to_rect_xywh(img.width as i32, img.height as i32, &spec.coord_space)?;
                let rx = r.x.max(0).min(img.width.saturating_sub(1) as i32) as u32;
                let ry = r.y.max(0).min(img.height.saturating_sub(1) as i32) as u32;
                let rw = (r.w as u32).max(1).min(img.width.saturating_sub(rx));
                let rh = (r.h as u32).max(1).min(img.height.saturating_sub(ry));
                let cropped = img.crop(&CropRect {
                    x: rx,
                    y: ry,
                    w: rw,
                    h: rh,
                });
                let orig_w = cropped.width;
                let orig_h = cropped.height;
                let local_cursor = spec
                    .cursor_pos
                    .map(|(cx, cy)| (cx - rx as i32, cy - ry as i32));
                let (out_img, image_base64, non_blank, content_variance, is_uniform) =
                    finalize_capture_image(
                        cropped,
                        &spec.save_path,
                        None,
                        spec.downscale,
                        spec.draw_grid,
                        spec.grid_normalized,
                        local_cursor,
                        spec.return_base64,
                    )?;
                return Ok(CaptureResult {
                    hwnd: win.hwnd,
                    title: win.title,
                    path: spec.save_path,
                    orig_width: orig_w,
                    orig_height: orig_h,
                    width: out_img.width,
                    height: out_img.height,
                    method: format!("{method}+Region"),
                    non_blank_ratio: non_blank,
                    content_variance_ratio: content_variance,
                    is_uniform,
                    client_content_variance_ratio: content_variance,
                    client_is_uniform: is_uniform,
                    scope: Some("region".to_string()),
                    capture_mode: Some("region".to_string()),
                    coord_space: Some(spec.coord_space),
                    window_rect: Some(RectInfo {
                        x: base_rect.x + rx as i32,
                        y: base_rect.y + ry as i32,
                        w: rw as i32,
                        h: rh as i32,
                    }),
                    cursor_pos: local_cursor.map(|(x, y)| [x, y]),
                    windows: None,
                    image_base64,
                });
            }

            // Screen-relative region composited across intersecting hidden-desktop windows
            let (sw, sh) = screen_metrics_dims();
            let r = region.to_rect_xywh(sw, sh, &spec.coord_space)?;
            let rx = r.x;
            let ry = r.y;
            let rw = r.w.max(1).min(4096) as u32;
            let rh = r.h.max(1).min(2160) as u32;

            let wins: Vec<WindowInfo> = enum_windows_on_desk(hdesk, false)
                .into_iter()
                .filter(|w| {
                    let hwnd = w.hwnd as usize as HWND;
                    w.visible
                        && w.rect.w > 0
                        && w.rect.h > 0
                        && unsafe { IsIconic(hwnd) == 0 }
                        && rects_intersect(&w.rect, rx, ry, rw as i32, rh as i32)
                })
                .collect();

            let mut canvas = RgbaImage::new_filled(rw, rh, [24, 24, 28, 255]);
            for w in wins.iter().rev() {
                let hwnd = w.hwnd as usize as HWND;
                let ww = w.rect.w.max(1) as u32;
                let wh = w.rect.h.max(1) as u32;
                if let Ok(((img, _), _)) = capture_hwnd_rgba(hwnd, &w.rect, ww, wh) {
                    canvas.composite_signed(&img, w.rect.x - rx, w.rect.y - ry);
                }
            }

            let orig_w = canvas.width;
            let orig_h = canvas.height;
            let top_hwnd = wins.first().map(|w| w.hwnd).unwrap_or(0);
            let local_cursor = spec.cursor_pos.and_then(|(cx, cy)| {
                let tw = wins.first()?;
                Some((tw.rect.x - rx + cx, tw.rect.y - ry + cy))
            });
            let (out_img, image_base64, non_blank, content_variance, is_uniform) =
                finalize_capture_image(
                    canvas,
                    &spec.save_path,
                    None,
                    spec.downscale,
                    spec.draw_grid,
                    spec.grid_normalized,
                    local_cursor,
                    spec.return_base64,
                )?;
            Ok(CaptureResult {
                hwnd: top_hwnd,
                title: format!("Region ({rw}x{rh} @ {rx},{ry})"),
                path: spec.save_path,
                orig_width: orig_w,
                orig_height: orig_h,
                width: out_img.width,
                height: out_img.height,
                method: "RegionComposite(PrintWindow)".to_string(),
                non_blank_ratio: non_blank,
                content_variance_ratio: content_variance,
                is_uniform,
                client_content_variance_ratio: content_variance,
                client_is_uniform: is_uniform,
                scope: Some("region".to_string()),
                capture_mode: Some("region".to_string()),
                coord_space: Some(spec.coord_space),
                window_rect: Some(RectInfo {
                    x: rx,
                    y: ry,
                    w: rw as i32,
                    h: rh as i32,
                }),
                cursor_pos: local_cursor.map(|(x, y)| [x, y]),
                windows: Some(wins),
                image_base64,
            })
        }
        _ => {
            // Window mode
            let win = resolve_win()?;
            let w = win.rect.w.max(1) as u32;
            let h = win.rect.h.max(1) as u32;
            let hwnd = win.hwnd as usize as HWND;
            let ((mut img, method), cbox) = capture_hwnd_rgba(hwnd, &win.rect, w, h)?;
            let client_content_variance =
                img.content_variance_ratio_in_rect(cbox.0, cbox.1, cbox.2, cbox.3);
            let client_is_uniform = img.is_uniform_or_blank_in_rect(cbox.0, cbox.1, cbox.2, cbox.3);

            let mut out_rect = win.rect.clone();
            let mut local_cursor = spec.cursor_pos;
            if spec.client_only {
                let cw = cbox.2.saturating_sub(cbox.0).max(1);
                let ch = cbox.3.saturating_sub(cbox.1).max(1);
                img = img.crop(&CropRect {
                    x: cbox.0,
                    y: cbox.1,
                    w: cw,
                    h: ch,
                });
                out_rect = RectInfo {
                    x: win.rect.x + cbox.0 as i32,
                    y: win.rect.y + cbox.1 as i32,
                    w: cw as i32,
                    h: ch as i32,
                };
                local_cursor = local_cursor.map(|(cx, cy)| (cx - cbox.0 as i32, cy - cbox.1 as i32));
            } else if let Some(ref els) = spec.annotate_elements {
                img.draw_som_tags(els);
            }

            let orig_w = img.width;
            let orig_h = img.height;
            let (out_img, image_base64, non_blank, content_variance, full_is_uniform) =
                finalize_capture_image(
                    img,
                    &spec.save_path,
                    spec.crop.as_ref(),
                    spec.downscale,
                    spec.draw_grid,
                    spec.grid_normalized,
                    local_cursor,
                    spec.return_base64,
                )?;
            let is_uniform =
                full_is_uniform || (spec.crop.is_none() && !spec.client_only && client_is_uniform);

            Ok(CaptureResult {
                hwnd: win.hwnd,
                title: win.title,
                path: spec.save_path,
                orig_width: orig_w,
                orig_height: orig_h,
                width: out_img.width,
                height: out_img.height,
                method: if spec.client_only {
                    format!("{method}+ClientOnly")
                } else {
                    method.to_string()
                },
                non_blank_ratio: non_blank,
                content_variance_ratio: content_variance,
                is_uniform,
                client_content_variance_ratio: client_content_variance,
                client_is_uniform,
                scope: Some("window".to_string()),
                capture_mode: Some("window".to_string()),
                coord_space: Some(
                    if spec.grid_normalized { "normalized_1000" } else { "pixel" }.to_string(),
                ),
                window_rect: Some(out_rect),
                cursor_pos: local_cursor.map(|(x, y)| [x, y]),
                windows: None,
                image_base64,
            })
        }
    }
}

fn capture_impl(
    hdesk: HDESK,
    hwnd_opt: Option<u64>,
    save_path: &str,
    downscale: f32,
    crop: Option<CropRect>,
    annotate_elements: Option<&[UiElement]>,
    draw_grid: bool,
    grid_normalized: bool,
    cursor_pos: Option<(i32, i32)>,
    return_base64: bool,
) -> Result<crate::models::CaptureResult> {
    let win = resolve_target_window(hdesk, hwnd_opt)?;
    let w = win.rect.w.max(1) as u32;
    let h = win.rect.h.max(1) as u32;
    let hwnd = win.hwnd as usize as HWND;

    let ((mut img, method), cbox) = capture_hwnd_rgba(hwnd, &win.rect, w, h)?;
    let orig_w = img.width;
    let orig_h = img.height;
    let client_content_variance = img.content_variance_ratio_in_rect(cbox.0, cbox.1, cbox.2, cbox.3);
    let client_is_uniform = img.is_uniform_or_blank_in_rect(cbox.0, cbox.1, cbox.2, cbox.3);

    if let Some(els) = annotate_elements {
        img.draw_som_tags(els);
    }
    if draw_grid {
        img.draw_coord_grid(grid_normalized, 100);
    }
    if let Some((cx, cy)) = cursor_pos {
        img.draw_cursor_reticle(cx, cy);
    }
    if let Some(cr) = &crop {
        img = img.crop(cr);
    }
    if downscale > 1.01 {
        img = img.downscale(downscale);
    }

    let non_blank = img.non_blank_ratio();
    let content_variance = img.content_variance_ratio();
    let full_is_uniform = img.is_uniform_or_blank();
    let is_uniform = full_is_uniform || (crop.is_none() && client_is_uniform);
    let path = Path::new(save_path);
    img.save_png(path)?;
    let image_base64 = if return_base64 {
        use base64::Engine;
        let bytes = img.encode_png()?;
        Some(base64::engine::general_purpose::STANDARD.encode(bytes))
    } else {
        None
    };

    Ok(crate::models::CaptureResult {
        hwnd: win.hwnd,
        title: win.title,
        path: save_path.to_string(),
        orig_width: orig_w,
        orig_height: orig_h,
        width: img.width,
        height: img.height,
        method: method.to_string(),
        non_blank_ratio: non_blank,
        content_variance_ratio: content_variance,
        is_uniform,
        client_content_variance_ratio: client_content_variance,
        client_is_uniform,
        scope: Some("window".to_string()),
        capture_mode: Some("window".to_string()),
        coord_space: Some(if grid_normalized { "normalized_1000" } else { "pixel" }.to_string()),
        window_rect: Some(win.rect),
        cursor_pos: cursor_pos.map(|(x, y)| [x, y]),
        windows: None,
        image_base64,
    })
}

fn capture_desktop_impl(
    hdesk: HDESK,
    save_path: &str,
    downscale: f32,
    crop: Option<CropRect>,
    draw_grid: bool,
    grid_normalized: bool,
    cursor_pos: Option<(i32, i32)>,
    return_base64: bool,
) -> Result<crate::models::CaptureResult> {
    let wins: Vec<WindowInfo> = enum_windows_on_desk(hdesk, false)
        .into_iter()
        .filter(|w| {
            let hwnd = w.hwnd as usize as HWND;
            w.visible && w.rect.w > 0 && w.rect.h > 0 && unsafe { IsIconic(hwnd) == 0 }
        })
        .collect();
    if wins.is_empty() {
        bail!("no visible non-minimized window found on sandbox hidden desktop");
    }

    let min_x = wins.iter().map(|w| w.rect.x).min().unwrap_or(0);
    let min_y = wins.iter().map(|w| w.rect.y).min().unwrap_or(0);
    let max_x = wins.iter().map(|w| w.rect.x + w.rect.w).max().unwrap_or(1);
    let max_y = wins.iter().map(|w| w.rect.y + w.rect.h).max().unwrap_or(1);
    let canvas_w = (max_x - min_x).max(1).min(4096) as u32;
    let canvas_h = (max_y - min_y).max(1).min(2160) as u32;

    let mut canvas = RgbaImage::new_filled(canvas_w, canvas_h, [24, 24, 28, 255]);
    // EnumDesktopWindows returns top-to-bottom z-order; draw bottom-to-top.
    for w in wins.iter().rev() {
        let hwnd = w.hwnd as usize as HWND;
        let ww = w.rect.w.max(1) as u32;
        let wh = w.rect.h.max(1) as u32;
        if let Ok(((img, _), _)) = capture_hwnd_rgba(hwnd, &w.rect, ww, wh) {
            let dx = (w.rect.x - min_x).max(0) as u32;
            let dy = (w.rect.y - min_y).max(0) as u32;
            canvas.composite_at(&img, dx, dy);
        }
    }

    let orig_w = canvas.width;
    let orig_h = canvas.height;
    let top_win = &wins[0];
    let desktop_cursor = cursor_pos.map(|(cx, cy)| {
        let ox = top_win.rect.x - min_x + cx;
        let oy = top_win.rect.y - min_y + cy;
        (ox, oy)
    });

    if draw_grid {
        canvas.draw_coord_grid(grid_normalized, 100);
    }
    if let Some((cx, cy)) = desktop_cursor {
        canvas.draw_cursor_reticle(cx, cy);
    }
    if let Some(cr) = &crop {
        canvas = canvas.crop(cr);
    }
    if downscale > 1.01 {
        canvas = canvas.downscale(downscale);
    }

    let non_blank = canvas.non_blank_ratio();
    let content_variance = canvas.content_variance_ratio();
    let is_uniform = canvas.is_uniform_or_blank();
    let path = Path::new(save_path);
    canvas.save_png(path)?;
    let image_base64 = if return_base64 {
        use base64::Engine;
        let bytes = canvas.encode_png()?;
        Some(base64::engine::general_purpose::STANDARD.encode(bytes))
    } else {
        None
    };

    Ok(crate::models::CaptureResult {
        hwnd: top_win.hwnd,
        title: format!("HiddenDesktop ({} windows)", wins.len()),
        path: save_path.to_string(),
        orig_width: orig_w,
        orig_height: orig_h,
        width: canvas.width,
        height: canvas.height,
        method: "DesktopComposite(PrintWindow)".to_string(),
        non_blank_ratio: non_blank,
        content_variance_ratio: content_variance,
        is_uniform,
        client_content_variance_ratio: content_variance,
        client_is_uniform: is_uniform,
        scope: Some("desktop".to_string()),
        capture_mode: Some("fullscreen".to_string()),
        coord_space: Some(if grid_normalized { "normalized_1000" } else { "pixel" }.to_string()),
        window_rect: Some(RectInfo {
            x: min_x,
            y: min_y,
            w: canvas_w as i32,
            h: canvas_h as i32,
        }),
        cursor_pos: desktop_cursor.map(|(x, y)| [x, y]),
        windows: Some(wins),
        image_base64,
    })
}

fn find_matching_windows(
    hdesk: HDESK,
    hwnd_opt: Option<u64>,
    title_contains: Option<&str>,
    class_name: Option<&str>,
    pid: Option<u32>,
    include_hidden: bool,
) -> Vec<WindowInfo> {
    if let Some(h) = hwnd_opt {
        let hwnd = h as usize as HWND;
        if unsafe { IsWindow(hwnd) != 0 } {
            return vec![build_window_info(hwnd)];
        }
        return Vec::new();
    }
    let title_l = title_contains.map(|s| s.to_ascii_lowercase());
    let class_l = class_name.map(|s| s.to_ascii_lowercase());
    enum_windows_on_desk(hdesk, include_hidden)
        .into_iter()
        .filter(|w| {
            if let Some(p) = pid {
                if w.pid != p {
                    return false;
                }
            }
            if let Some(ref tl) = title_l {
                if !w.title.to_ascii_lowercase().contains(tl) {
                    return false;
                }
            }
            if let Some(ref cl) = class_l {
                if !w.class_name.to_ascii_lowercase().contains(cl) {
                    return false;
                }
            }
            true
        })
        .collect()
}

fn window_op_impl(hdesk: HDESK, spec: WindowOpSpec) -> Result<serde_json::Value> {
    let op = spec.op.trim().to_ascii_lowercase();
    if op == "find" {
        let matches = find_matching_windows(
            hdesk,
            spec.hwnd,
            spec.title_contains.as_deref(),
            spec.class_name.as_deref(),
            spec.pid,
            false,
        );
        return Ok(serde_json::json!({
            "ok": true,
            "op": "find",
            "count": matches.len(),
            "windows": matches
        }));
    }

    let win = if spec.hwnd.is_some()
        || spec.title_contains.is_some()
        || spec.class_name.is_some()
        || spec.pid.is_some()
    {
        find_matching_windows(
            hdesk,
            spec.hwnd,
            spec.title_contains.as_deref(),
            spec.class_name.as_deref(),
            spec.pid,
            true,
        )
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no window matched criteria on sandbox hidden desktop"))?
    } else {
        resolve_target_window(hdesk, None)?
    };
    let hwnd = win.hwnd as usize as HWND;
    if unsafe { IsWindow(hwnd) == 0 } {
        bail!("HWND {} is no longer valid", win.hwnd);
    }

    unsafe {
        match op.as_str() {
            "focus" | "raise" => {
                // Zero-interference focus: NEVER calls SetForegroundWindow!
                SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                PostMessageW(hwnd, WM_ACTIVATE, 1, 0);
            }
            "move" => {
                let nx = spec.x.unwrap_or(win.rect.x);
                let ny = spec.y.unwrap_or(win.rect.y);
                SetWindowPos(hwnd, HWND_TOP, nx, ny, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            "resize" => {
                let nw = spec.w.unwrap_or(win.rect.w).max(50);
                let nh = spec.h.unwrap_or(win.rect.h).max(50);
                SetWindowPos(hwnd, HWND_TOP, 0, 0, nw, nh, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            "set_bounds" | "set-bounds" => {
                let nx = spec.x.unwrap_or(win.rect.x);
                let ny = spec.y.unwrap_or(win.rect.y);
                let nw = spec.w.unwrap_or(win.rect.w).max(50);
                let nh = spec.h.unwrap_or(win.rect.h).max(50);
                SetWindowPos(hwnd, HWND_TOP, nx, ny, nw, nh, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            "minimize" => {
                PostMessageW(hwnd, WM_SYSCOMMAND, SC_MINIMIZE, 0);
            }
            "maximize" => {
                PostMessageW(hwnd, WM_SYSCOMMAND, SC_MAXIMIZE, 0);
            }
            "restore" => {
                PostMessageW(hwnd, WM_SYSCOMMAND, SC_RESTORE, 0);
            }
            "close" => {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            "info" => {
                let mut cr: RECT = zeroed();
                let _ = GetClientRect(hwnd, &mut cr);
                let mut children: Vec<HWND> = Vec::new();
                EnumChildWindows(hwnd, Some(enum_child_cb), &mut children as *mut _ as LPARAM);
                let updated = build_window_info(hwnd);
                return Ok(serde_json::json!({
                    "ok": true,
                    "op": "info",
                    "window": updated,
                    "minimized": IsIconic(hwnd) != 0,
                    "client_rect": { "w": cr.right - cr.left, "h": cr.bottom - cr.top },
                    "child_count": children.len(),
                    "touches_user_focus": false
                }));
            }
            "read_text" | "read-text" => {
                let text = get_window_title(hwnd);
                return Ok(serde_json::json!({
                    "ok": true,
                    "op": "read_text",
                    "hwnd": win.hwnd,
                    "text": text
                }));
            }
            other => bail!("unsupported window op: {other}"),
        }
    }

    thread::sleep(Duration::from_millis(40));
    Ok(serde_json::json!({
        "ok": true,
        "op": op,
        "window": build_window_info(hwnd),
        "touches_user_focus": false
    }))
}

fn resolve_deepest_child_and_client_pt(top_hwnd: HWND, rel_x: i32, rel_y: i32) -> (HWND, i32, i32) {
    let top_rect = get_window_rect_info(top_hwnd);
    let screen_pt = POINT {
        x: top_rect.x + rel_x,
        y: top_rect.y + rel_y,
    };
    let mut cur = top_hwnd;
    // Walk visible non-transparent children strictly inside `top_hwnd`
    for _ in 0..16 {
        let mut parent_pt = screen_pt;
        unsafe { ScreenToClient(cur, &mut parent_pt) };
        let child = unsafe {
            ChildWindowFromPointEx(cur, parent_pt, CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT)
        };
        if child.is_null() || child == cur {
            break;
        }
        cur = child;
    }
    let mut client_pt = screen_pt;
    unsafe { ScreenToClient(cur, &mut client_pt) };
    (cur, client_pt.x, client_pt.y)
}

fn modifier_wparam(mods: &[String]) -> usize {
    let mut w = 0usize;
    for m in mods {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => w |= MK_CONTROL as usize,
            "shift" => w |= MK_SHIFT as usize,
            _ => {}
        }
    }
    w
}

fn map_coord_value(val: i32, extent: i32, coord_space: &str) -> i32 {
    if coord_space.eq_ignore_ascii_case("normalized_1000") || coord_space.eq_ignore_ascii_case("norm1000") {
        let clamped = val.clamp(0, 1000);
        ((clamped as i64 * extent.max(1) as i64) / 1000) as i32
    } else {
        val
    }
}

fn mouse_impl(spec: MouseEventSpec) -> Result<serde_json::Value> {
    let top_hwnd = spec.top_hwnd as usize as HWND;
    if unsafe { IsWindow(top_hwnd) == 0 } {
        bail!("top HWND {} is no longer valid", spec.top_hwnd);
    }

    let top_rect = get_window_rect_info(top_hwnd);
    let eff_rel_x = if spec.target_hwnd.is_some() {
        spec.rel_x
    } else {
        map_coord_value(spec.rel_x, top_rect.w, &spec.coord_space)
    };
    let eff_rel_y = if spec.target_hwnd.is_some() {
        spec.rel_y
    } else {
        map_coord_value(spec.rel_y, top_rect.h, &spec.coord_space)
    };
    let eff_to_x = spec.to_rel_x.map(|v| map_coord_value(v, top_rect.w, &spec.coord_space));
    let eff_to_y = spec.to_rel_y.map(|v| map_coord_value(v, top_rect.h, &spec.coord_space));

    let (target_hwnd, cx, cy) = if let Some(explicit_child) = spec.target_hwnd {
        let ch = explicit_child as usize as HWND;
        if unsafe { IsWindow(ch) != 0 } {
            let mut pt = POINT {
                x: top_rect.x + eff_rel_x,
                y: top_rect.y + eff_rel_y,
            };
            unsafe { ScreenToClient(ch, &mut pt) };
            (ch, pt.x, pt.y)
        } else {
            resolve_deepest_child_and_client_pt(top_hwnd, eff_rel_x, eff_rel_y)
        }
    } else {
        resolve_deepest_child_and_client_pt(top_hwnd, eff_rel_x, eff_rel_y)
    };

    let lparam = make_lparam(cx, cy);
    let mod_w = modifier_wparam(&spec.modifiers);
    let act = spec.action.to_ascii_lowercase();
    let btn = spec.button.as_deref().unwrap_or("left").to_ascii_lowercase();
    let (btn_down_msg, btn_up_msg, btn_mk) = match btn.as_str() {
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON as usize),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON as usize),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON as usize),
    };
    let class_name = get_class_name(target_hwnd);

    unsafe {
        match act.as_str() {
            "move" => {
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
            }
            "hover" => {
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                let dwell = spec.dwell_ms.unwrap_or(200).min(10_000);
                if dwell > 0 {
                    thread::sleep(Duration::from_millis(dwell));
                }
            }
            "down" => {
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                PostMessageW(target_hwnd, btn_down_msg, mod_w | btn_mk, lparam);
            }
            "up" => {
                PostMessageW(target_hwnd, btn_up_msg, mod_w, lparam);
            }
            "click" => {
                if btn == "left"
                    && (spec.button_mode.eq_ignore_ascii_case("bm_click")
                        || (spec.button_mode.eq_ignore_ascii_case("auto")
                            && class_name.eq_ignore_ascii_case("Button")))
                {
                    SendMessageW(target_hwnd, BM_CLICK, 0, 0);
                } else {
                    PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                    PostMessageW(target_hwnd, btn_down_msg, mod_w | btn_mk, lparam);
                    thread::sleep(Duration::from_millis(20));
                    PostMessageW(target_hwnd, btn_up_msg, mod_w, lparam);
                }
            }
            "double_click" | "dblclick" => {
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                PostMessageW(target_hwnd, WM_LBUTTONDOWN, mod_w | (MK_LBUTTON as usize), lparam);
                PostMessageW(target_hwnd, WM_LBUTTONUP, mod_w, lparam);
                thread::sleep(Duration::from_millis(20));
                PostMessageW(target_hwnd, WM_LBUTTONDBLCLK, mod_w | (MK_LBUTTON as usize), lparam);
                PostMessageW(target_hwnd, WM_LBUTTONUP, mod_w, lparam);
            }
            "triple_click" => {
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                PostMessageW(target_hwnd, WM_LBUTTONDOWN, mod_w | (MK_LBUTTON as usize), lparam);
                PostMessageW(target_hwnd, WM_LBUTTONUP, mod_w, lparam);
                thread::sleep(Duration::from_millis(20));
                PostMessageW(target_hwnd, WM_LBUTTONDBLCLK, mod_w | (MK_LBUTTON as usize), lparam);
                PostMessageW(target_hwnd, WM_LBUTTONUP, mod_w, lparam);
                thread::sleep(Duration::from_millis(20));
                PostMessageW(target_hwnd, WM_LBUTTONDOWN, mod_w | (MK_LBUTTON as usize), lparam);
                PostMessageW(target_hwnd, WM_LBUTTONUP, mod_w, lparam);
            }
            "right_click" => {
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                PostMessageW(target_hwnd, WM_RBUTTONDOWN, mod_w | (MK_RBUTTON as usize), lparam);
                thread::sleep(Duration::from_millis(20));
                PostMessageW(target_hwnd, WM_RBUTTONUP, mod_w, lparam);
            }
            "middle_click" => {
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                PostMessageW(target_hwnd, WM_MBUTTONDOWN, mod_w | (MK_MBUTTON as usize), lparam);
                thread::sleep(Duration::from_millis(20));
                PostMessageW(target_hwnd, WM_MBUTTONUP, mod_w, lparam);
            }
            "drag" => {
                let tx = eff_to_x.ok_or_else(|| anyhow!("drag requires to_x/to_y or to_tag"))?;
                let ty = eff_to_y.ok_or_else(|| anyhow!("drag requires to_x/to_y or to_tag"))?;
                let mut end_pt = POINT {
                    x: top_rect.x + tx,
                    y: top_rect.y + ty,
                };
                ScreenToClient(target_hwnd, &mut end_pt);
                let steps = spec.steps.max(1).min(60);
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                PostMessageW(target_hwnd, btn_down_msg, mod_w | btn_mk, lparam);
                for s in 1..=steps {
                    let ix = cx + ((end_pt.x - cx) * (s as i32)) / (steps as i32);
                    let iy = cy + ((end_pt.y - cy) * (s as i32)) / (steps as i32);
                    PostMessageW(
                        target_hwnd,
                        WM_MOUSEMOVE,
                        mod_w | btn_mk,
                        make_lparam(ix, iy),
                    );
                    thread::sleep(Duration::from_millis(12));
                }
                PostMessageW(target_hwnd, btn_up_msg, mod_w, make_lparam(end_pt.x, end_pt.y));
            }
            "scroll" | "hscroll" => {
                let dir = spec.direction.as_deref().unwrap_or(if act == "hscroll" { "right" } else { "down" }).to_ascii_lowercase();
                let notches = spec.clicks.unwrap_or(1).max(1).min(20);
                let (msg, delta) = match dir.as_str() {
                    "up" => (WM_MOUSEWHEEL, if spec.clicks.is_some() { 120 * notches } else { spec.delta.abs().max(120) }),
                    "down" => (WM_MOUSEWHEEL, if spec.clicks.is_some() { -120 * notches } else if spec.delta != 0 { spec.delta } else { -120 }),
                    "left" => (WM_MOUSEHWHEEL, if spec.clicks.is_some() { -120 * notches } else if spec.delta < 0 { spec.delta } else { -120 }),
                    "right" => (WM_MOUSEHWHEEL, if spec.clicks.is_some() { 120 * notches } else if spec.delta > 0 { spec.delta } else { 120 }),
                    _ => (if act == "hscroll" { WM_MOUSEHWHEEL } else { WM_MOUSEWHEEL }, if spec.delta == 0 { -120 } else { spec.delta }),
                };
                let scr_lparam = make_lparam(top_rect.x + eff_rel_x, top_rect.y + eff_rel_y);
                PostMessageW(target_hwnd, msg, make_wheel_wparam(delta, mod_w), scr_lparam);
            }
            other => bail!("unsupported mouse action: {other}"),
        }
    }

    if spec.post_delay_ms > 0 {
        thread::sleep(Duration::from_millis(spec.post_delay_ms));
    }

    Ok(serde_json::json!({
        "ok": true,
        "action": act,
        "top_hwnd": spec.top_hwnd,
        "target_hwnd": target_hwnd as usize as u64,
        "target_class": class_name,
        "rel_x": eff_rel_x,
        "rel_y": eff_rel_y,
        "client_x": cx,
        "client_y": cy,
        "coord_space": spec.coord_space,
        "method": if btn == "left" && spec.button_mode.eq_ignore_ascii_case("bm_click") { "BM_CLICK" } else { "PostMessageW" },
        "touches_user_cursor": false
    }))
}

fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        VK_PRIOR | VK_NEXT | VK_END | VK_HOME | VK_LEFT | VK_UP | VK_RIGHT | VK_DOWN | 0x2D | VK_DELETE | 0x5B | 0x5C | 0x5D | 0xA3 | 0xA5
    )
}

fn key_lparam(vk: u16, is_up: bool) -> LPARAM {
    let scan = unsafe { MapVirtualKeyW(vk as u32, 0) } & 0xFF;
    let mut lp: u32 = 1 | (scan << 16);
    if is_extended_vk(vk) {
        lp |= 1 << 24;
    }
    if is_up {
        lp |= (1 << 30) | (1 << 31);
    }
    lp as isize
}

fn vk_from_name(name: &str) -> Result<u16> {
    let n = name.trim().to_ascii_lowercase();
    let vk = match n.as_str() {
        "enter" | "return" => VK_RETURN,
        "esc" | "escape" => VK_ESCAPE,
        "tab" => VK_TAB,
        "space" => VK_SPACE,
        "backspace" | "bs" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "insert" | "ins" => 0x2D,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "ctrl" | "control" => VK_CONTROL,
        "lctrl" => 0xA2,
        "rctrl" => 0xA3,
        "shift" => VK_SHIFT,
        "lshift" => 0xA0,
        "rshift" => 0xA1,
        "alt" | "menu" => VK_MENU,
        "lalt" => 0xA4,
        "ralt" => 0xA5,
        "win" | "meta" | "super" | "lwin" => 0x5B,
        "rwin" => 0x5C,
        "apps" | "contextmenu" => 0x5D,
        "capslock" | "caps" => 0x14,
        "numlock" => 0x90,
        "scrolllock" => 0x91,
        "pause" | "break" => 0x13,
        "printscreen" | "prtsc" | "snapshot" => 0x2C,
        "f1" => VK_F1,
        "f2" => VK_F2,
        "f3" => VK_F3,
        "f4" => VK_F4,
        "f5" => VK_F5,
        "f6" => VK_F6,
        "f7" => VK_F7,
        "f8" => VK_F8,
        "f9" => VK_F9,
        "f10" => VK_F10,
        "f11" => VK_F11,
        "f12" => VK_F12,
        "numpad0" | "num0" => 0x60,
        "numpad1" | "num1" => 0x61,
        "numpad2" | "num2" => 0x62,
        "numpad3" | "num3" => 0x63,
        "numpad4" | "num4" => 0x64,
        "numpad5" | "num5" => 0x65,
        "numpad6" | "num6" => 0x66,
        "numpad7" | "num7" => 0x67,
        "numpad8" | "num8" => 0x68,
        "numpad9" | "num9" => 0x69,
        "multiply" | "numpad*" => 0x6A,
        "add" | "numpad+" => 0x6B,
        "subtract" | "numpad-" => 0x6D,
        "decimal" | "numpad." => 0x6E,
        "divide" | "numpad/" => 0x6F,
        ";" | "semicolon" => 0xBA,
        "=" | "equal" | "plus" => 0xBB,
        "," | "comma" => 0xBC,
        "-" | "minus" | "dash" => 0xBD,
        "." | "period" => 0xBE,
        "/" | "slash" => 0xBF,
        "`" | "grave" | "backtick" | "tilde" => 0xC0,
        "[" | "lbracket" => 0xDB,
        "\\" | "backslash" => 0xDC,
        "]" | "rbracket" => 0xDD,
        "'" | "quote" | "apostrophe" => 0xDE,
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_alphanumeric() {
                b.to_ascii_uppercase() as u16
            } else {
                bail!("unsupported single-char key name: '{name}'");
            }
        }
        other => bail!("unsupported key name: '{other}'"),
    };
    Ok(vk)
}

fn keyboard_impl(spec: KeyboardEventSpec) -> Result<serde_json::Value> {
    let hwnd = spec.target_hwnd.unwrap_or(spec.top_hwnd) as usize as HWND;
    if unsafe { IsWindow(hwnd) == 0 } {
        bail!("target HWND {} is no longer valid", hwnd as usize);
    }

    let act = spec.action.to_ascii_lowercase();
    let class_name = get_class_name(hwnd);
    unsafe {
        match act.as_str() {
            "type" | "type_text" => {
                if spec.clear_first {
                    if class_name.eq_ignore_ascii_case("Edit") {
                        SendMessageW(hwnd, EM_SETSEL, 0, -1);
                    } else {
                        PostMessageW(hwnd, WM_KEYDOWN, VK_CONTROL as usize, key_lparam(VK_CONTROL, false));
                        PostMessageW(hwnd, WM_KEYDOWN, b'A' as usize, key_lparam(b'A' as u16, false));
                        PostMessageW(hwnd, WM_KEYUP, b'A' as usize, key_lparam(b'A' as u16, true));
                        PostMessageW(hwnd, WM_KEYUP, VK_CONTROL as usize, key_lparam(VK_CONTROL, true));
                        thread::sleep(Duration::from_millis(15));
                    }
                    PostMessageW(hwnd, WM_KEYDOWN, VK_BACK as usize, key_lparam(VK_BACK, false));
                    PostMessageW(hwnd, WM_KEYUP, VK_BACK as usize, key_lparam(VK_BACK, true));
                    thread::sleep(Duration::from_millis(15));
                }
                let text = spec.text.unwrap_or_default();
                let delay = spec.char_delay_ms.min(200);
                for unit in text.encode_utf16() {
                    if unit == b'\n' as u16 {
                        PostMessageW(hwnd, WM_KEYDOWN, VK_RETURN as usize, key_lparam(VK_RETURN, false));
                        PostMessageW(hwnd, WM_CHAR, VK_RETURN as usize, 1);
                        PostMessageW(hwnd, WM_KEYUP, VK_RETURN as usize, key_lparam(VK_RETURN, true));
                    } else if unit == b'\r' as u16 {
                        continue;
                    } else {
                        PostMessageW(hwnd, WM_CHAR, unit as usize, 1);
                    }
                    if delay > 0 {
                        thread::sleep(Duration::from_millis(delay));
                    }
                }
            }
            "key" | "press_key" => {
                let key = spec.key.ok_or_else(|| anyhow!("missing 'key'"))?;
                let vk = vk_from_name(&key)?;
                let repeat = spec.repeat.clamp(1, 200);
                for _ in 0..repeat {
                    PostMessageW(hwnd, WM_KEYDOWN, vk as usize, key_lparam(vk, false));
                    thread::sleep(Duration::from_millis(15));
                    PostMessageW(hwnd, WM_KEYUP, vk as usize, key_lparam(vk, true));
                }
            }
            "key_down" | "key-down" => {
                let key = spec.key.ok_or_else(|| anyhow!("missing 'key'"))?;
                let vk = vk_from_name(&key)?;
                PostMessageW(hwnd, WM_KEYDOWN, vk as usize, key_lparam(vk, false));
            }
            "key_up" | "key-up" => {
                let key = spec.key.ok_or_else(|| anyhow!("missing 'key'"))?;
                let vk = vk_from_name(&key)?;
                PostMessageW(hwnd, WM_KEYUP, vk as usize, key_lparam(vk, true));
            }
            "hotkey" => {
                let hk = spec.hotkey.ok_or_else(|| anyhow!("missing 'hotkey'"))?;
                let parts: Vec<&str> = hk.split('+').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
                if parts.is_empty() {
                    bail!("empty hotkey");
                }
                if parts.len() == 2
                    && matches!(parts[0].to_ascii_lowercase().as_str(), "ctrl" | "control")
                    && parts[1].eq_ignore_ascii_case("a")
                    && class_name.eq_ignore_ascii_case("Edit")
                {
                    SendMessageW(hwnd, EM_SETSEL, 0, -1);
                } else {
                    let mut vks = Vec::with_capacity(parts.len());
                    for p in &parts {
                        vks.push(vk_from_name(p)?);
                    }
                    for &vk in &vks {
                        PostMessageW(hwnd, WM_KEYDOWN, vk as usize, key_lparam(vk, false));
                    }
                    thread::sleep(Duration::from_millis(15));
                    for &vk in vks.iter().rev() {
                        PostMessageW(hwnd, WM_KEYUP, vk as usize, key_lparam(vk, true));
                    }
                }
            }
            other => bail!("unsupported keyboard action: {other}"),
        }
    }

    if spec.post_delay_ms > 0 {
        thread::sleep(Duration::from_millis(spec.post_delay_ms));
    }

    Ok(serde_json::json!({
        "ok": true,
        "action": act,
        "target_hwnd": hwnd as usize as u64,
        "method": "PostMessageW",
        "touches_user_keyboard": false
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vk_and_normalized_coords() {
        assert_eq!(vk_from_name("enter").unwrap(), VK_RETURN);
        assert_eq!(vk_from_name("insert").unwrap(), 0x2D);
        assert_eq!(vk_from_name("win").unwrap(), 0x5B);
        assert_eq!(vk_from_name("numpad5").unwrap(), 0x65);
        assert_eq!(vk_from_name("-").unwrap(), 0xBD);
        assert_eq!(vk_from_name("slash").unwrap(), 0xBF);
        assert!(is_extended_vk(VK_LEFT));
        assert!(is_extended_vk(0x5B));
        assert_eq!(map_coord_value(500, 1280, "normalized_1000"), 640);
        assert_eq!(map_coord_value(1200, 800, "normalized_1000"), 800);
        assert_eq!(map_coord_value(123, 800, "pixel"), 123);
    }

    #[test]
    fn test_capture_region_conversion() {
        let r1 = CaptureRegion {
            x: Some(10),
            y: Some(20),
            w: Some(300),
            h: Some(200),
            ..Default::default()
        };
        let xywh = r1.to_rect_xywh(1920, 1080, "pixel").unwrap();
        assert_eq!((xywh.x, xywh.y, xywh.w, xywh.h), (10, 20, 300, 200));

        // Reversed corners normalized cleanly
        let r2 = CaptureRegion {
            x1: Some(500),
            y1: Some(500),
            x2: Some(100),
            y2: Some(250),
            ..Default::default()
        };
        let nr = r2.to_rect_xywh(1000, 800, "normalized_1000").unwrap();
        assert_eq!((nr.x, nr.y, nr.w, nr.h), (100, 200, 400, 200));
    }
}
