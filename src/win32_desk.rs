//! Private Win32 Hidden Desktop worker (`CreateDesktopW` + `SetThreadDesktop`).
//!
//! Zero-interference guarantee:
//!   - NEVER calls `SetCursorPos`, `SendInput`, `mouse_event`, `keybd_event`,
//!     `SetForegroundWindow`, or `SwitchDesktop`.
//!   - All window enumeration, child inspection, `PrintWindow` / `BitBlt` capture,
//!     and `PostMessageW` mouse/keyboard events run on a dedicated OS thread bound
//!     to the sandbox's private hidden desktop (`WinSta0\SandboxMcp_<id>`).

use crate::bitmap::RgbaImage;
use crate::models::{CropRect, RectInfo, UiElement, WindowInfo};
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
const PRF_ALL: isize = 0x0001 | 0x0002 | 0x0004 | 0x0008 | 0x0010 | 0x0020;
const PRF_CLIENT_ALL: isize = 0x0004 | 0x0008 | 0x0010;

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
    pub post_delay_ms: u64,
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
    Capture {
        hwnd: Option<u64>,
        save_path: String,
        downscale: f32,
        crop: Option<CropRect>,
        annotate_elements: Option<Vec<UiElement>>,
        return_base64: bool,
        reply: Sender<Result<crate::models::CaptureResult>>,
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

    pub fn capture(
        &self,
        hwnd: Option<u64>,
        save_path: String,
        downscale: f32,
        crop: Option<CropRect>,
        annotate_elements: Option<Vec<UiElement>>,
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
                return_base64,
                reply: rtx,
            })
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
            DeskCmd::Capture {
                hwnd,
                save_path,
                downscale,
                crop,
                annotate_elements,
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
                    return_base64,
                ));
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
}

fn capture_impl(
    hdesk: HDESK,
    hwnd_opt: Option<u64>,
    save_path: &str,
    downscale: f32,
    crop: Option<CropRect>,
    annotate_elements: Option<&[UiElement]>,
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
        image_base64,
    })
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

fn mouse_impl(spec: MouseEventSpec) -> Result<serde_json::Value> {
    let top_hwnd = spec.top_hwnd as usize as HWND;
    if unsafe { IsWindow(top_hwnd) == 0 } {
        bail!("top HWND {} is no longer valid", spec.top_hwnd);
    }

    let (target_hwnd, cx, cy) = if let Some(explicit_child) = spec.target_hwnd {
        let ch = explicit_child as usize as HWND;
        if unsafe { IsWindow(ch) != 0 } {
            let top_rect = get_window_rect_info(top_hwnd);
            let mut pt = POINT {
                x: top_rect.x + spec.rel_x,
                y: top_rect.y + spec.rel_y,
            };
            unsafe { ScreenToClient(ch, &mut pt) };
            (ch, pt.x, pt.y)
        } else {
            resolve_deepest_child_and_client_pt(top_hwnd, spec.rel_x, spec.rel_y)
        }
    } else {
        resolve_deepest_child_and_client_pt(top_hwnd, spec.rel_x, spec.rel_y)
    };

    let lparam = make_lparam(cx, cy);
    let mod_w = modifier_wparam(&spec.modifiers);
    let act = spec.action.to_ascii_lowercase();
    let class_name = get_class_name(target_hwnd);

    unsafe {
        match act.as_str() {
            "move" => {
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
            }
            "down" => {
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                PostMessageW(target_hwnd, WM_LBUTTONDOWN, mod_w | (MK_LBUTTON as usize), lparam);
            }
            "up" => {
                PostMessageW(target_hwnd, WM_LBUTTONUP, mod_w, lparam);
            }
            "click" => {
                if spec.button_mode.eq_ignore_ascii_case("bm_click")
                    || (spec.button_mode.eq_ignore_ascii_case("auto")
                        && class_name.eq_ignore_ascii_case("Button"))
                {
                    SendMessageW(target_hwnd, BM_CLICK, 0, 0);
                } else {
                    PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                    PostMessageW(target_hwnd, WM_LBUTTONDOWN, mod_w | (MK_LBUTTON as usize), lparam);
                    thread::sleep(Duration::from_millis(20));
                    PostMessageW(target_hwnd, WM_LBUTTONUP, mod_w, lparam);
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
                let tx = spec.to_rel_x.ok_or_else(|| anyhow!("drag requires to_x/to_y or to_tag"))?;
                let ty = spec.to_rel_y.ok_or_else(|| anyhow!("drag requires to_x/to_y or to_tag"))?;
                let top_rect = get_window_rect_info(top_hwnd);
                let mut end_pt = POINT {
                    x: top_rect.x + tx,
                    y: top_rect.y + ty,
                };
                ScreenToClient(target_hwnd, &mut end_pt);
                let steps = spec.steps.max(1).min(60);
                PostMessageW(target_hwnd, WM_MOUSEMOVE, mod_w, lparam);
                PostMessageW(target_hwnd, WM_LBUTTONDOWN, mod_w | (MK_LBUTTON as usize), lparam);
                for s in 1..=steps {
                    let ix = cx + ((end_pt.x - cx) * (s as i32)) / (steps as i32);
                    let iy = cy + ((end_pt.y - cy) * (s as i32)) / (steps as i32);
                    PostMessageW(
                        target_hwnd,
                        WM_MOUSEMOVE,
                        mod_w | (MK_LBUTTON as usize),
                        make_lparam(ix, iy),
                    );
                    thread::sleep(Duration::from_millis(12));
                }
                PostMessageW(target_hwnd, WM_LBUTTONUP, mod_w, make_lparam(end_pt.x, end_pt.y));
            }
            "scroll" => {
                let delta = if spec.delta == 0 { -120 } else { spec.delta };
                let top_rect = get_window_rect_info(top_hwnd);
                let scr_lparam = make_lparam(top_rect.x + spec.rel_x, top_rect.y + spec.rel_y);
                PostMessageW(
                    target_hwnd,
                    WM_MOUSEWHEEL,
                    make_wheel_wparam(delta, mod_w),
                    scr_lparam,
                );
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
        "client_x": cx,
        "client_y": cy,
        "method": if spec.button_mode.eq_ignore_ascii_case("bm_click") { "BM_CLICK" } else { "PostMessageW" },
        "touches_user_cursor": false
    }))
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
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "ctrl" | "control" => VK_CONTROL,
        "shift" => VK_SHIFT,
        "alt" => VK_MENU,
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
    unsafe {
        match act.as_str() {
            "type" | "type_text" => {
                let text = spec.text.unwrap_or_default();
                for unit in text.encode_utf16() {
                    if unit == b'\n' as u16 {
                        PostMessageW(hwnd, WM_KEYDOWN, VK_RETURN as usize, 0);
                        PostMessageW(hwnd, WM_CHAR, VK_RETURN as usize, 0);
                        PostMessageW(hwnd, WM_KEYUP, VK_RETURN as usize, 0);
                    } else if unit == b'\r' as u16 {
                        continue;
                    } else {
                        PostMessageW(hwnd, WM_CHAR, unit as usize, 0);
                    }
                }
            }
            "key" | "press_key" => {
                let key = spec.key.ok_or_else(|| anyhow!("missing 'key'"))?;
                let vk = vk_from_name(&key)?;
                PostMessageW(hwnd, WM_KEYDOWN, vk as usize, 0);
                thread::sleep(Duration::from_millis(15));
                PostMessageW(hwnd, WM_KEYUP, vk as usize, 0);
            }
            "hotkey" => {
                let hk = spec.hotkey.ok_or_else(|| anyhow!("missing 'hotkey'"))?;
                let parts: Vec<&str> = hk.split('+').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
                if parts.is_empty() {
                    bail!("empty hotkey");
                }
                let class_name = get_class_name(hwnd);
                // Convenience: Ctrl+A on classic Win32 Edit control works reliably via EM_SETSEL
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
                        PostMessageW(hwnd, WM_KEYDOWN, vk as usize, 0);
                    }
                    thread::sleep(Duration::from_millis(15));
                    for &vk in vks.iter().rev() {
                        PostMessageW(hwnd, WM_KEYUP, vk as usize, 0);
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
