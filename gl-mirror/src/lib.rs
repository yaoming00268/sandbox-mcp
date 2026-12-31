//! Lightweight OpenGL framebuffer mirror DLL for `sandbox-mcp`.
//!
//! When a hardware-accelerated OpenGL/WGL app runs on a private Windows hidden
//! desktop (`CreateDesktopW`), DWM does not composite its ICD swapchain into the
//! window's redirection surface, causing `PrintWindow` to return a white/blank
//! client area even though the GPU rendered a full frame.
//!
//! This DLL (loaded only inside `sandbox-mcp` hidden-desktop child processes
//! with `software_render=true`) hooks `gdi32full.dll!SwapBuffers` and
//! `opengl32.dll!wglSwapBuffers`. On the first two frames per HWND and whenever
//! `sandbox_screenshot` bumps `req_seq` in `Local\SandboxMcpGl_<hwnd_hex>`, it
//! reads the current OpenGL back buffer via `glReadPixels` (preserving GL state)
//! into a seqlock-protected shared memory mapping so `sandbox-mcp` can composite
//! the exact pixels into the captured window frame without touching the user's
//! desktop, cursor, focus, or clipboard.

#![cfg(target_os = "windows")]

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{c_char, c_void, OsStr};
use std::mem::zeroed;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, HMODULE, HWND, RECT,
};
use windows_sys::Win32::Graphics::Gdi::{WindowFromDC, HDC};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, VirtualAlloc, VirtualProtect, FILE_MAP_ALL_ACCESS,
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::CreateThread;
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

const MAGIC: u32 = 0x474C_4D52; // "GLMR"
const VERSION: u32 = 1;
const FMT_RGBA_BOTTOM_UP: u32 = 1;
const HEADER_SIZE: usize = 64;
const MAX_PIXEL_BYTES: usize = 3840 * 2160 * 4; // ~33 MB virtual (demand-paged)
const MAP_BYTES: usize = HEADER_SIZE + MAX_PIXEL_BYTES;

const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_PACK_ALIGNMENT: u32 = 0x0D05;
const GL_PACK_ROW_LENGTH: u32 = 0x0D02;
const GL_PACK_SKIP_ROWS: u32 = 0x0D03;
const GL_PACK_SKIP_PIXELS: u32 = 0x0D04;
const GL_PIXEL_PACK_BUFFER: u32 = 0x88EB;
const GL_PIXEL_PACK_BUFFER_BINDING: u32 = 0x88ED;

const DLL_PROCESS_ATTACH: u32 = 1;

#[repr(C)]
struct ShmHeader {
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
    write_lock: AtomicU32, // seqlock: odd = writing, even = stable
    reserved: [u32; 5],
}

type SwapBuffersFn = unsafe extern "system" fn(HDC) -> i32;
type WglGetCurrentContextFn = unsafe extern "system" fn() -> *mut c_void;
type GlGetIntegervFn = unsafe extern "system" fn(u32, *mut i32);
type GlPixelStoreiFn = unsafe extern "system" fn(u32, i32);
type GlReadPixelsFn = unsafe extern "system" fn(i32, i32, i32, i32, u32, u32, *mut c_void);
type GlBindBufferFn = unsafe extern "system" fn(u32, u32);
type WglGetProcAddressFn = unsafe extern "system" fn(*const c_char) -> *mut c_void;

#[derive(Copy, Clone)]
struct GlFns {
    wgl_get_current_context: WglGetCurrentContextFn,
    gl_get_integerv: GlGetIntegervFn,
    gl_pixel_storei: GlPixelStoreiFn,
    gl_read_pixels: GlReadPixelsFn,
    gl_bind_buffer: Option<GlBindBufferFn>,
}

struct MappingEntry {
    handle: HANDLE,
    ptr: *mut u8,
    initial_captures: u32,
}

unsafe impl Send for MappingEntry {}

struct MirrorState {
    mappings: HashMap<usize, MappingEntry>,
    gl: Option<GlFns>,
}

impl MirrorState {
    fn new() -> Self {
        Self {
            mappings: HashMap::new(),
            gl: None,
        }
    }
}

static STATE: OnceLock<Mutex<MirrorState>> = OnceLock::new();
static ORIG_GDI_SWAP: OnceLock<SwapBuffersFn> = OnceLock::new();
static ORIG_WGL_SWAP: OnceLock<SwapBuffersFn> = OnceLock::new();
static INIT_STARTED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IN_HOOK: Cell<bool> = const { Cell::new(false) };
}

extern "system" {
    fn GetCurrentProcess() -> HANDLE;
    fn FlushInstructionCache(h_process: HANDLE, lp_base_address: *const c_void, dw_size: usize) -> i32;
    fn GetCurrentProcessId() -> u32;
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

unsafe fn resolve_gl_fns() -> Option<GlFns> {
    let gl_mod = GetModuleHandleW(to_wide_null("opengl32.dll").as_ptr());
    if gl_mod.is_null() {
        return None;
    }
    let wgl_cur = GetProcAddress(gl_mod, b"wglGetCurrentContext\0".as_ptr())?;
    let get_int = GetProcAddress(gl_mod, b"glGetIntegerv\0".as_ptr())?;
    let pix_store = GetProcAddress(gl_mod, b"glPixelStorei\0".as_ptr())?;
    let read_pix = GetProcAddress(gl_mod, b"glReadPixels\0".as_ptr())?;

    let mut bind_buf: Option<GlBindBufferFn> = None;
    if let Some(gpa) = GetProcAddress(gl_mod, b"wglGetProcAddress\0".as_ptr()) {
        let gpa_fn: WglGetProcAddressFn = std::mem::transmute(gpa);
        let p = gpa_fn(b"glBindBuffer\0".as_ptr() as *const c_char);
        // Per WGL spec, non-extension/error sentinel values can be 0, 1, 2, 3, -1.
        let pv = p as isize;
        if pv != 0 && pv != 1 && pv != 2 && pv != 3 && pv != -1 {
            bind_buf = Some(std::mem::transmute(p));
        }
    }

    Some(GlFns {
        wgl_get_current_context: std::mem::transmute(wgl_cur),
        gl_get_integerv: std::mem::transmute(get_int),
        gl_pixel_storei: std::mem::transmute(pix_store),
        gl_read_pixels: std::mem::transmute(read_pix),
        gl_bind_buffer: bind_buf,
    })
}

unsafe fn get_or_create_mapping<'a>(
    map: &'a mut HashMap<usize, MappingEntry>,
    hwnd: HWND,
) -> Option<&'a mut MappingEntry> {
    let key = hwnd as usize;
    if !map.contains_key(&key) {
        let name = format!("Local\\SandboxMcpGl_{key:x}");
        let name_w = to_wide_null(&name);
        let handle = CreateFileMappingW(
            -1isize as HANDLE, // INVALID_HANDLE_VALUE
            ptr::null(),
            PAGE_READWRITE,
            ((MAP_BYTES as u64) >> 32) as u32,
            (MAP_BYTES as u64 & 0xFFFF_FFFF) as u32,
            name_w.as_ptr(),
        );
        if handle.is_null() {
            return None;
        }
        let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, MAP_BYTES);
        let ptr = view.Value as *mut u8;
        if ptr.is_null() {
            CloseHandle(handle);
            return None;
        }
        let hdr = &mut *(ptr as *mut ShmHeader);
        if hdr.magic != MAGIC {
            ptr::write_bytes(ptr, 0, HEADER_SIZE);
            hdr.magic = MAGIC;
            hdr.version = VERSION;
            hdr.pid = GetCurrentProcessId();
        }
        map.insert(
            key,
            MappingEntry {
                handle,
                ptr,
                initial_captures: 0,
            },
        );
    }
    map.get_mut(&key)
}

unsafe fn capture_current_gl_backbuffer(hdc: HDC) {
    let hwnd = WindowFromDC(hdc);
    if hwnd.is_null() {
        return;
    }
    let mut rc: RECT = zeroed();
    if GetClientRect(hwnd, &mut rc) == 0 {
        return;
    }
    let cw = (rc.right - rc.left).max(0) as u32;
    let ch = (rc.bottom - rc.top).max(0) as u32;
    if cw < 4 || ch < 4 {
        return;
    }
    let data_len = (cw as usize).saturating_mul(ch as usize).saturating_mul(4);
    if data_len == 0 || data_len > MAX_PIXEL_BYTES {
        return;
    }

    let state_mutex = STATE.get_or_init(|| Mutex::new(MirrorState::new()));
    let mut guard = match state_mutex.try_lock() {
        Ok(g) => g,
        Err(_) => return,
    };

    if guard.gl.is_none() {
        guard.gl = resolve_gl_fns();
    }
    let gl = match guard.gl {
        Some(f) => f,
        None => return,
    };
    if (gl.wgl_get_current_context)().is_null() {
        return;
    }

    let entry = match get_or_create_mapping(&mut guard.mappings, hwnd) {
        Some(e) => e,
        None => return,
    };
    let hdr = &*(entry.ptr as *const ShmHeader);
    let req = hdr.req_seq.load(Ordering::Acquire);
    let ack = hdr.ack_seq.load(Ordering::Acquire);

    // Snapshot first 3 frames per HWND (handles static/single-shot apps) + whenever host requests a frame.
    let need_capture = entry.initial_captures < 3 || req != ack;
    if !need_capture {
        return;
    }

    let mut prev_align: i32 = 4;
    let mut prev_row_len: i32 = 0;
    let mut prev_skip_rows: i32 = 0;
    let mut prev_skip_pix: i32 = 0;
    let mut prev_pbo: i32 = 0;
    (gl.gl_get_integerv)(GL_PACK_ALIGNMENT, &mut prev_align);
    (gl.gl_get_integerv)(GL_PACK_ROW_LENGTH, &mut prev_row_len);
    (gl.gl_get_integerv)(GL_PACK_SKIP_ROWS, &mut prev_skip_rows);
    (gl.gl_get_integerv)(GL_PACK_SKIP_PIXELS, &mut prev_skip_pix);

    if gl.gl_bind_buffer.is_some() {
        (gl.gl_get_integerv)(GL_PIXEL_PACK_BUFFER_BINDING, &mut prev_pbo);
        if prev_pbo != 0 {
            if let Some(bb) = gl.gl_bind_buffer {
                bb(GL_PIXEL_PACK_BUFFER, 0);
            }
        }
    }

    (gl.gl_pixel_storei)(GL_PACK_ALIGNMENT, 1);
    (gl.gl_pixel_storei)(GL_PACK_ROW_LENGTH, 0);
    (gl.gl_pixel_storei)(GL_PACK_SKIP_ROWS, 0);
    (gl.gl_pixel_storei)(GL_PACK_SKIP_PIXELS, 0);

    // Seqlock write begin (odd)
    let hdr_mut = &mut *(entry.ptr as *mut ShmHeader);
    let lock_val = hdr_mut.write_lock.load(Ordering::Relaxed);
    hdr_mut.write_lock.store(lock_val.wrapping_add(1) | 1, Ordering::Release);

    let pix_ptr = entry.ptr.add(HEADER_SIZE) as *mut c_void;
    (gl.gl_read_pixels)(0, 0, cw as i32, ch as i32, GL_RGBA, GL_UNSIGNED_BYTE, pix_ptr);

    hdr_mut.width = cw;
    hdr_mut.height = ch;
    hdr_mut.format = FMT_RGBA_BOTTOM_UP;
    hdr_mut.data_len = data_len as u32;
    hdr_mut.pid = GetCurrentProcessId();
    hdr_mut.frame_seq.fetch_add(1, Ordering::Release);
    hdr_mut.ack_seq.store(req, Ordering::Release);

    // Seqlock write end (even)
    let lock_done = hdr_mut.write_lock.load(Ordering::Relaxed).wrapping_add(1) & !1;
    hdr_mut.write_lock.store(lock_done, Ordering::Release);

    // Restore caller GL pack state
    (gl.gl_pixel_storei)(GL_PACK_ALIGNMENT, prev_align);
    (gl.gl_pixel_storei)(GL_PACK_ROW_LENGTH, prev_row_len);
    (gl.gl_pixel_storei)(GL_PACK_SKIP_ROWS, prev_skip_rows);
    (gl.gl_pixel_storei)(GL_PACK_SKIP_PIXELS, prev_skip_pix);
    if prev_pbo != 0 {
        if let Some(bb) = gl.gl_bind_buffer {
            bb(GL_PIXEL_PACK_BUFFER, prev_pbo as u32);
        }
    }

    if entry.initial_captures < 3 {
        entry.initial_captures += 1;
    }
    let _ = entry.handle;
}

unsafe extern "system" fn hooked_gdi_swap(hdc: HDC) -> i32 {
    let reenter = IN_HOOK.with(|f| {
        let prev = f.get();
        f.set(true);
        prev
    });
    if !reenter {
        capture_current_gl_backbuffer(hdc);
    }
    let ret = match ORIG_GDI_SWAP.get() {
        Some(f) => f(hdc),
        None => 0,
    };
    IN_HOOK.with(|f| f.set(reenter));
    ret
}

unsafe extern "system" fn hooked_wgl_swap(hdc: HDC) -> i32 {
    let reenter = IN_HOOK.with(|f| {
        let prev = f.get();
        f.set(true);
        prev
    });
    if !reenter {
        capture_current_gl_backbuffer(hdc);
    }
    let ret = match ORIG_WGL_SWAP.get() {
        Some(f) => f(hdc),
        None => 0,
    };
    IN_HOOK.with(|f| f.set(reenter));
    ret
}

/// Write a 14-byte absolute indirect jump `FF 25 00 00 00 00 <u64 addr>` at `dst`.
unsafe fn write_abs_jmp(dst: *mut u8, target: usize) {
    let mut patch = [0u8; 14];
    patch[0] = 0xFF;
    patch[1] = 0x25;
    patch[6..14].copy_from_slice(&(target as u64).to_le_bytes());
    ptr::copy_nonoverlapping(patch.as_ptr(), dst, 14);
}

/// Install hook on `gdi32full.dll!SwapBuffers`:
/// Expected Windows 10/11 x64 prologue (15 bytes, zero RIP-relative ops):
///   48 89 5C 24 08  mov [rsp+8], rbx
///   48 89 74 24 10  mov [rsp+10], rsi
///   57              push rdi
///   48 83 EC 20     sub rsp, 20
unsafe fn try_hook_gdi32full() -> bool {
    if ORIG_GDI_SWAP.get().is_some() {
        return true;
    }
    let hmod = GetModuleHandleW(to_wide_null("gdi32full.dll").as_ptr());
    if hmod.is_null() {
        return false;
    }
    let Some(proc_ptr) = GetProcAddress(hmod, b"SwapBuffers\0".as_ptr()) else {
        return false;
    };
    let target = proc_ptr as *mut u8;
    let orig: [u8; 15] = ptr::read(target as *const [u8; 15]);
    let expected: [u8; 15] = [
        0x48, 0x89, 0x5C, 0x24, 0x08,
        0x48, 0x89, 0x74, 0x24, 0x10,
        0x57,
        0x48, 0x83, 0xEC, 0x20,
    ];
    if orig != expected {
        return false;
    }

    let tramp = VirtualAlloc(ptr::null(), 64, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
    if tramp.is_null() {
        return false;
    }
    ptr::copy_nonoverlapping(orig.as_ptr(), tramp, 15);
    write_abs_jmp(tramp.add(15), (target as usize) + 15);
    FlushInstructionCache(GetCurrentProcess(), tramp as *const c_void, 64);

    let orig_fn: SwapBuffersFn = std::mem::transmute(tramp);
    let _ = ORIG_GDI_SWAP.set(orig_fn);

    let mut old_prot = 0u32;
    if VirtualProtect(target as *const c_void, 16, PAGE_EXECUTE_READWRITE, &mut old_prot) == 0 {
        return false;
    }
    write_abs_jmp(target, hooked_gdi_swap as *const () as usize);
    target.add(14).write(0x90); // NOP padding byte 15
    VirtualProtect(target as *const c_void, 16, old_prot, &mut old_prot);
    FlushInstructionCache(GetCurrentProcess(), target as *const c_void, 16);
    true
}

/// Install hook on `opengl32.dll!wglSwapBuffers`:
/// Expected Windows 11 x64 prologue (14 bytes):
///   40 55                 push rbp
///   57                    push rdi
///   48 83 EC 58           sub rsp, 58
///   48 8B 05 <disp32>     mov rax, [rip + disp32]
unsafe fn try_hook_wgl() -> bool {
    if ORIG_WGL_SWAP.get().is_some() {
        return true;
    }
    let hmod = GetModuleHandleW(to_wide_null("opengl32.dll").as_ptr());
    if hmod.is_null() {
        return false;
    }
    let Some(proc_ptr) = GetProcAddress(hmod, b"wglSwapBuffers\0".as_ptr()) else {
        return false;
    };
    let target = proc_ptr as *mut u8;
    let orig: [u8; 14] = ptr::read(target as *const [u8; 14]);
    let prefix: [u8; 10] = [0x40, 0x55, 0x57, 0x48, 0x83, 0xEC, 0x58, 0x48, 0x8B, 0x05];
    if orig[..10] != prefix {
        return false;
    }
    let disp = i32::from_le_bytes([orig[10], orig[11], orig[12], orig[13]]) as isize;
    let abs_slot = ((target as isize) + 14 + disp) as u64;

    let tramp = VirtualAlloc(ptr::null(), 64, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
    if tramp.is_null() {
        return false;
    }
    let mut off = 0usize;
    // push rbp; push rdi; sub rsp, 58
    ptr::copy_nonoverlapping(orig.as_ptr(), tramp, 7);
    off += 7;
    // mov rax, abs_slot (48 B8 <u64>)
    tramp.add(off).write(0x48);
    tramp.add(off + 1).write(0xB8);
    ptr::copy_nonoverlapping(abs_slot.to_le_bytes().as_ptr(), tramp.add(off + 2), 8);
    off += 10;
    // mov rax, [rax] (48 8B 00)
    tramp.add(off).write(0x48);
    tramp.add(off + 1).write(0x8B);
    tramp.add(off + 2).write(0x00);
    off += 3;
    write_abs_jmp(tramp.add(off), (target as usize) + 14);
    FlushInstructionCache(GetCurrentProcess(), tramp as *const c_void, 64);

    let orig_fn: SwapBuffersFn = std::mem::transmute(tramp);
    let _ = ORIG_WGL_SWAP.set(orig_fn);

    let mut old_prot = 0u32;
    if VirtualProtect(target as *const c_void, 16, PAGE_EXECUTE_READWRITE, &mut old_prot) == 0 {
        return false;
    }
    write_abs_jmp(target, hooked_wgl_swap as *const () as usize);
    VirtualProtect(target as *const c_void, 16, old_prot, &mut old_prot);
    FlushInstructionCache(GetCurrentProcess(), target as *const c_void, 16);
    true
}

unsafe extern "system" fn init_thread_proc(_param: *mut c_void) -> u32 {
    let mut gdi_ok = false;
    let mut wgl_ok = false;
    // Poll briefly until both gdi32full.dll and opengl32.dll are loaded (if ever).
    for _ in 0..400 {
        if !gdi_ok {
            gdi_ok = try_hook_gdi32full();
        }
        if !wgl_ok {
            wgl_ok = try_hook_wgl();
        }
        if gdi_ok && wgl_ok {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    0
}

#[no_mangle]
pub extern "system" fn DllMain(_hinst: HMODULE, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH && !INIT_STARTED.swap(true, Ordering::SeqCst) {
        // Use raw Win32 CreateThread under loader lock (never std::thread::spawn in DllMain).
        unsafe {
            let th = CreateThread(
                ptr::null(),
                0,
                Some(init_thread_proc),
                ptr::null(),
                0,
                ptr::null_mut(),
            );
            if !th.is_null() {
                CloseHandle(th);
            }
        }
    }
    1
}
