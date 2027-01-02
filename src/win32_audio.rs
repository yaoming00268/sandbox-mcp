//! OS-level real-time WASAPI per-PID audio mute guard for `sandbox-mcp`.
//!
//! Guarantees that processes inside a sandbox with `mute_audio = true` are
//! muted on all active Windows render endpoints without ever:
//! - touching host master volume or other processes
//! - muting Windows System Sounds (PID 0 / `IsSystemSoundsSession() == S_OK`)
//! - leaving user executables permanently muted in Windows Volume Mixer
//!   (`PolicyConfig\PropertyStore`): original mute state and grouping param are
//!   restored once the sandboxed process exits or its sandbox is destroyed.
//!
//! Uses pure `extern "system"` COM (`ole32.dll`) with vtables verified against
//! Windows SDK `10.0.26100.0` (`mmdeviceapi.h`, `audiopolicy.h`, `audioclient.h`).

use crate::win32_job::SandboxJob;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

impl Guid {
    const fn new(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
        Self {
            data1: d1,
            data2: d2,
            data3: d3,
            data4: d4,
        }
    }
}

const ZERO_GUID: Guid = Guid::new(0, 0, 0, [0; 8]);

// Verified against Windows Kits 10.0.26100.0 mmdeviceapi.h / audiopolicy.h / audioclient.h
const CLSID_MM_DEVICE_ENUMERATOR: Guid = Guid::new(
    0xBCDE0395,
    0xE52F,
    0x467C,
    [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
);
const IID_IUNKNOWN: Guid = Guid::new(
    0x00000000,
    0x0000,
    0x0000,
    [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
);
const IID_IMM_DEVICE_ENUMERATOR: Guid = Guid::new(
    0xA95664D2,
    0x9614,
    0x4F35,
    [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
);
const IID_IAUDIO_SESSION_MANAGER2: Guid = Guid::new(
    0x77AA99A0,
    0x1BD6,
    0x484F,
    [0x8B, 0xC7, 0x2C, 0x65, 0x4C, 0x9A, 0x9B, 0x6F],
);
const IID_IAUDIO_SESSION_NOTIFICATION: Guid = Guid::new(
    0x641DD20B,
    0x4D41,
    0x49CC,
    [0xAB, 0xA3, 0x17, 0x4B, 0x94, 0x77, 0xBB, 0x08],
);
const IID_IAUDIO_SESSION_CONTROL2: Guid = Guid::new(
    0xBFB7FF88,
    0x7239,
    0x4FC9,
    [0x8F, 0xA2, 0x07, 0xC9, 0x50, 0xBE, 0x9C, 0x6D],
);
const IID_ISIMPLE_AUDIO_VOLUME: Guid = Guid::new(
    0x87CE5498,
    0x68D6,
    0x44E5,
    [0x92, 0x15, 0x6D, 0xA4, 0x7E, 0xF8, 0x83, 0xD8],
);

// Custom context & grouping GUIDs isolating sandbox audio policy adjustments.
const SANDBOX_AUDIO_CTX: Guid = Guid::new(
    0x5A1B9C0D,
    0x4E3F,
    0x4A8C,
    [0xB1, 0x22, 0x9D, 0x0E, 0x7F, 0x61, 0x42, 0x01],
);
const SANDBOX_GROUP_GUID: Guid = Guid::new(
    0x5A1B9C0D,
    0x4E3F,
    0x4A8C,
    [0xB1, 0x22, 0x9D, 0x0E, 0x7F, 0x61, 0x42, 0x02],
);

const COINIT_MULTITHREADED: u32 = 0x0;
const CLSCTX_ALL: u32 = 0x17;
const E_RENDER: u32 = 0;
const DEVICE_STATE_ACTIVE: u32 = 0x1;
const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_NOINTERFACE: i32 = -2147467262; // 0x80004002

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(
        rclsid: *const Guid,
        p_unk_outer: *mut c_void,
        dw_cls_context: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32;
    fn CoTaskMemFree(pv: *mut c_void);
}

#[inline]
unsafe fn com_vtbl(obj: *mut c_void) -> *const *const c_void {
    *(obj as *const *const *const c_void)
}

#[inline]
unsafe fn com_query_interface(obj: *mut c_void, iid: &Guid) -> Option<*mut c_void> {
    if obj.is_null() {
        return None;
    }
    type QiFn = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32;
    let f: QiFn = std::mem::transmute(*com_vtbl(obj).add(0));
    let mut out: *mut c_void = ptr::null_mut();
    if f(obj, iid as *const Guid, &mut out) == S_OK && !out.is_null() {
        Some(out)
    } else {
        None
    }
}

#[inline]
unsafe fn com_add_ref(obj: *mut c_void) -> u32 {
    if obj.is_null() {
        return 0;
    }
    type AddRefFn = unsafe extern "system" fn(*mut c_void) -> u32;
    let f: AddRefFn = std::mem::transmute(*com_vtbl(obj).add(1));
    f(obj)
}

#[inline]
unsafe fn com_release(obj: *mut c_void) -> u32 {
    if obj.is_null() {
        return 0;
    }
    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
    let f: ReleaseFn = std::mem::transmute(*com_vtbl(obj).add(2));
    f(obj)
}

unsafe fn read_cotask_wide(ptr_w: *mut u16) -> String {
    if ptr_w.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr_w.add(len) != 0 {
        len += 1;
    }
    let slice = std::slice::from_raw_parts(ptr_w, len);
    let s = String::from_utf16_lossy(slice);
    CoTaskMemFree(ptr_w as *mut c_void);
    s
}

// IMMDeviceEnumerator helpers
unsafe fn enum_active_render_endpoints(enumerator: *mut c_void) -> Vec<(String, *mut c_void)> {
    // [3] EnumAudioEndpoints(dataFlow, dwStateMask, ppDevices)
    type EnumFn = unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32;
    let enum_fn: EnumFn = std::mem::transmute(*com_vtbl(enumerator).add(3));
    let mut coll: *mut c_void = ptr::null_mut();
    if enum_fn(enumerator, E_RENDER, DEVICE_STATE_ACTIVE, &mut coll) != S_OK || coll.is_null() {
        return Vec::new();
    }

    // IMMDeviceCollection: [3] GetCount, [4] Item
    type GetCountFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
    type ItemFn = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
    let get_count: GetCountFn = std::mem::transmute(*com_vtbl(coll).add(3));
    let get_item: ItemFn = std::mem::transmute(*com_vtbl(coll).add(4));

    let mut count: u32 = 0;
    let mut out = Vec::new();
    if get_count(coll, &mut count) == S_OK {
        for i in 0..count {
            let mut dev: *mut c_void = ptr::null_mut();
            if get_item(coll, i, &mut dev) == S_OK && !dev.is_null() {
                // IMMDevice: [5] GetId
                type GetIdFn = unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32;
                let get_id: GetIdFn = std::mem::transmute(*com_vtbl(dev).add(5));
                let mut id_ptr: *mut u16 = ptr::null_mut();
                let id = if get_id(dev, &mut id_ptr) == S_OK {
                    read_cotask_wide(id_ptr)
                } else {
                    String::new()
                };
                if !id.is_empty() {
                    out.push((id, dev));
                } else {
                    com_release(dev);
                }
            }
        }
    }
    com_release(coll);
    out
}

unsafe fn activate_session_manager2(device: *mut c_void) -> Option<*mut c_void> {
    // IMMDevice: [3] Activate(iid, dwClsCtx, pActivationParams, ppInterface)
    type ActivateFn = unsafe extern "system" fn(
        *mut c_void,
        *const Guid,
        u32,
        *mut c_void,
        *mut *mut c_void,
    ) -> i32;
    let act: ActivateFn = std::mem::transmute(*com_vtbl(device).add(3));
    let mut mgr2: *mut c_void = ptr::null_mut();
    if act(
        device,
        &IID_IAUDIO_SESSION_MANAGER2 as *const Guid,
        CLSCTX_ALL,
        ptr::null_mut(),
        &mut mgr2,
    ) == S_OK
        && !mgr2.is_null()
    {
        Some(mgr2)
    } else {
        None
    }
}

unsafe fn get_session_enumerator(mgr2: *mut c_void) -> Option<*mut c_void> {
    // IAudioSessionManager2: [5] GetSessionEnumerator
    type GetEnumFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
    let f: GetEnumFn = std::mem::transmute(*com_vtbl(mgr2).add(5));
    let mut en: *mut c_void = ptr::null_mut();
    if f(mgr2, &mut en) == S_OK && !en.is_null() {
        Some(en)
    } else {
        None
    }
}

unsafe fn register_session_notification(mgr2: *mut c_void, cb: *mut c_void) -> i32 {
    // IAudioSessionManager2: [6] RegisterSessionNotification
    type RegFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
    let f: RegFn = std::mem::transmute(*com_vtbl(mgr2).add(6));
    f(mgr2, cb)
}

unsafe fn unregister_session_notification(mgr2: *mut c_void, cb: *mut c_void) -> i32 {
    // IAudioSessionManager2: [7] UnregisterSessionNotification
    type UnregFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
    let f: UnregFn = std::mem::transmute(*com_vtbl(mgr2).add(7));
    f(mgr2, cb)
}

unsafe fn iter_sessions(mgr2: *mut c_void, mut f: impl FnMut(*mut c_void)) {
    let Some(en) = get_session_enumerator(mgr2) else {
        return;
    };
    // IAudioSessionEnumerator: [3] GetCount, [4] GetSession
    type GetCountFn = unsafe extern "system" fn(*mut c_void, *mut i32) -> i32;
    type GetSessionFn = unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> i32;
    let get_count: GetCountFn = std::mem::transmute(*com_vtbl(en).add(3));
    let get_sess: GetSessionFn = std::mem::transmute(*com_vtbl(en).add(4));
    let mut count: i32 = 0;
    if get_count(en, &mut count) == S_OK && count > 0 {
        for i in 0..count {
            let mut ctrl: *mut c_void = ptr::null_mut();
            if get_sess(en, i, &mut ctrl) == S_OK && !ctrl.is_null() {
                f(ctrl);
                com_release(ctrl);
            }
        }
    }
    com_release(en);
}

// IAudioSessionControl2 helpers
unsafe fn ctrl2_is_system_sounds(ctrl2: *mut c_void) -> bool {
    // [15] IsSystemSoundsSession -> S_OK (0) if system sounds
    type FnT = unsafe extern "system" fn(*mut c_void) -> i32;
    let f: FnT = std::mem::transmute(*com_vtbl(ctrl2).add(15));
    f(ctrl2) == S_OK
}

unsafe fn ctrl2_get_pid(ctrl2: *mut c_void) -> u32 {
    // [14] GetProcessId
    type FnT = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
    let f: FnT = std::mem::transmute(*com_vtbl(ctrl2).add(14));
    let mut pid: u32 = 0;
    if f(ctrl2, &mut pid) == S_OK {
        pid
    } else {
        0
    }
}

unsafe fn ctrl2_get_instance_id(ctrl2: *mut c_void) -> String {
    // [13] GetSessionInstanceIdentifier
    type FnT = unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32;
    let f: FnT = std::mem::transmute(*com_vtbl(ctrl2).add(13));
    let mut p: *mut u16 = ptr::null_mut();
    if f(ctrl2, &mut p) == S_OK {
        read_cotask_wide(p)
    } else {
        String::new()
    }
}

unsafe fn ctrl2_get_grouping_param(ctrl2: *mut c_void) -> Guid {
    // [8] GetGroupingParam
    type FnT = unsafe extern "system" fn(*mut c_void, *mut Guid) -> i32;
    let f: FnT = std::mem::transmute(*com_vtbl(ctrl2).add(8));
    let mut g = ZERO_GUID;
    let _ = f(ctrl2, &mut g);
    g
}

unsafe fn ctrl2_set_grouping_param(ctrl2: *mut c_void, g: &Guid) {
    // [9] SetGroupingParam
    type FnT = unsafe extern "system" fn(*mut c_void, *const Guid, *const Guid) -> i32;
    let f: FnT = std::mem::transmute(*com_vtbl(ctrl2).add(9));
    let _ = f(ctrl2, g as *const Guid, &SANDBOX_AUDIO_CTX as *const Guid);
}

// ISimpleAudioVolume helpers
unsafe fn vol_get_mute(vol: *mut c_void) -> Option<bool> {
    // [6] GetMute
    type FnT = unsafe extern "system" fn(*mut c_void, *mut i32) -> i32;
    let f: FnT = std::mem::transmute(*com_vtbl(vol).add(6));
    let mut muted: i32 = 0;
    if f(vol, &mut muted) == S_OK {
        Some(muted != 0)
    } else {
        None
    }
}

unsafe fn vol_set_mute(vol: *mut c_void, mute: bool) -> bool {
    // [5] SetMute
    type FnT = unsafe extern "system" fn(*mut c_void, i32, *const Guid) -> i32;
    let f: FnT = std::mem::transmute(*com_vtbl(vol).add(5));
    f(vol, if mute { 1 } else { 0 }, &SANDBOX_AUDIO_CTX as *const Guid) == S_OK
}

// ---------------------------------------------------------------------------
// IAudioSessionNotification COM implementation
// ---------------------------------------------------------------------------

#[repr(C)]
struct SessionNotificationVtbl {
    query_interface:
        unsafe extern "system" fn(*mut SessionNotificationObj, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut SessionNotificationObj) -> u32,
    release: unsafe extern "system" fn(*mut SessionNotificationObj) -> u32,
    on_session_created: unsafe extern "system" fn(*mut SessionNotificationObj, *mut c_void) -> i32,
}

#[repr(C)]
struct SessionNotificationObj {
    vtbl: *const SessionNotificationVtbl,
    ref_count: AtomicU32,
    tx: Sender<AudioCmd>,
}

static SESSION_NOTIF_VTBL: SessionNotificationVtbl = SessionNotificationVtbl {
    query_interface: notif_qi,
    add_ref: notif_add_ref,
    release: notif_release,
    on_session_created: notif_on_session_created,
};

unsafe extern "system" fn notif_qi(
    this: *mut SessionNotificationObj,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() || riid.is_null() {
        return E_NOINTERFACE;
    }
    let id = &*riid;
    if *id == IID_IUNKNOWN || *id == IID_IAUDIO_SESSION_NOTIFICATION {
        *ppv = this as *mut c_void;
        notif_add_ref(this);
        S_OK
    } else {
        *ppv = ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn notif_add_ref(this: *mut SessionNotificationObj) -> u32 {
    (*this).ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn notif_release(this: *mut SessionNotificationObj) -> u32 {
    let prev = (*this).ref_count.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        drop(Box::from_raw(this));
    }
    prev - 1
}

unsafe extern "system" fn notif_on_session_created(
    this: *mut SessionNotificationObj,
    new_session: *mut c_void,
) -> i32 {
    if !new_session.is_null() {
        // NEVER invoke IAudioSessionManager2 methods inside this callback (COM deadlock risk).
        // AddRef and bounce immediately to the MTA worker thread.
        com_add_ref(new_session);
        if (*this)
            .tx
            .send(AudioCmd::SessionCreated(new_session as usize))
            .is_err()
        {
            com_release(new_session);
        }
    }
    S_OK
}

fn new_session_notification(tx: Sender<AudioCmd>) -> *mut SessionNotificationObj {
    Box::into_raw(Box::new(SessionNotificationObj {
        vtbl: &SESSION_NOTIF_VTBL,
        ref_count: AtomicU32::new(1),
        tx,
    }))
}

// ---------------------------------------------------------------------------
// AudioMuteGuard worker
// ---------------------------------------------------------------------------

enum AudioCmd {
    RegisterJob {
        sandbox_id: String,
        job: Arc<SandboxJob>,
    },
    UnregisterJob {
        sandbox_id: String,
        reply: Sender<()>,
    },
    NotifySpawn,
    SessionCreated(usize),
    Shutdown,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioGuardStats {
    pub active: bool,
    pub muted_sandboxes: usize,
    pub endpoints_monitored: usize,
    pub currently_muted_sessions: usize,
    pub muted_sessions_total: u64,
    pub restored_sessions_total: u64,
}

struct EndpointSlot {
    mgr2: *mut c_void,
    notif: *mut SessionNotificationObj,
}

struct TrackedSession {
    sandbox_id: String,
    pid: u32,
    ctrl2: *mut c_void,
    vol: *mut c_void,
    orig_mute: bool,
    orig_grouping: Guid,
}

struct AudioGuardWorker {
    tx: Sender<AudioCmd>,
    stats: Arc<Mutex<AudioGuardStats>>,
    muted_jobs: HashMap<String, Arc<SandboxJob>>,
    endpoints: HashMap<String, EndpointSlot>,
    tracked: HashMap<String, TrackedSession>,
    enumerator: *mut c_void,
    muted_sessions_total: u64,
    restored_sessions_total: u64,
    last_endpoint_refresh: Instant,
    burst_until: Instant,
}

impl AudioGuardWorker {
    unsafe fn refresh_endpoints(&mut self) {
        self.last_endpoint_refresh = Instant::now();
        if self.enumerator.is_null() {
            let mut en: *mut c_void = ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_MM_DEVICE_ENUMERATOR,
                ptr::null_mut(),
                CLSCTX_ALL,
                &IID_IMM_DEVICE_ENUMERATOR,
                &mut en,
            );
            if hr == S_OK && !en.is_null() {
                self.enumerator = en;
            } else {
                return;
            }
        }

        let devices = enum_active_render_endpoints(self.enumerator);
        let mut alive_ids = HashSet::with_capacity(devices.len());

        for (dev_id, dev) in devices {
            alive_ids.insert(dev_id.clone());
            if self.endpoints.contains_key(&dev_id) {
                com_release(dev);
                continue;
            }
            if let Some(mgr2) = activate_session_manager2(dev) {
                let notif = new_session_notification(self.tx.clone());
                let _ = register_session_notification(mgr2, notif as *mut c_void);
                // Windows Core Audio requires at least one GetSessionEnumerator call
                // after RegisterSessionNotification so future OnSessionCreated events fire.
                let mut found = Vec::new();
                iter_sessions(mgr2, |ctrl| {
                    com_add_ref(ctrl);
                    found.push(ctrl);
                });
                self.endpoints.insert(dev_id, EndpointSlot { mgr2, notif });
                for ctrl in found {
                    self.handle_session_control(ctrl);
                    com_release(ctrl);
                }
            }
            com_release(dev);
        }

        let stale: Vec<String> = self
            .endpoints
            .keys()
            .filter(|k| !alive_ids.contains(*k))
            .cloned()
            .collect();
        for id in stale {
            if let Some(slot) = self.endpoints.remove(&id) {
                let _ = unregister_session_notification(slot.mgr2, slot.notif as *mut c_void);
                com_release(slot.mgr2);
                com_release(slot.notif as *mut c_void);
            }
        }
    }

    fn find_sandbox_for_pid(&self, pid: u32, pid_map: &HashMap<u32, String>) -> Option<String> {
        if pid == 0 {
            return None;
        }
        pid_map.get(&pid).cloned()
    }

    fn build_pid_map(&self) -> HashMap<u32, String> {
        let mut m = HashMap::new();
        for (sb_id, job) in &self.muted_jobs {
            for pid in job.list_pids() {
                if pid > 0 {
                    m.insert(pid, sb_id.clone());
                }
            }
        }
        m
    }

    unsafe fn handle_session_control(&mut self, ctrl: *mut c_void) {
        if ctrl.is_null() || self.muted_jobs.is_empty() {
            return;
        }
        let pid_map = self.build_pid_map();
        if pid_map.is_empty() {
            return;
        }
        self.handle_session_control_with_map(ctrl, &pid_map);
    }

    unsafe fn handle_session_control_with_map(
        &mut self,
        ctrl: *mut c_void,
        pid_map: &HashMap<u32, String>,
    ) {
        let Some(ctrl2) = com_query_interface(ctrl, &IID_IAUDIO_SESSION_CONTROL2) else {
            return;
        };

        // Safety: NEVER touch Windows System Sounds or PID 0.
        if ctrl2_is_system_sounds(ctrl2) {
            com_release(ctrl2);
            return;
        }
        let pid = ctrl2_get_pid(ctrl2);
        let Some(sandbox_id) = self.find_sandbox_for_pid(pid, pid_map) else {
            com_release(ctrl2);
            return;
        };

        let Some(vol) = com_query_interface(ctrl, &IID_ISIMPLE_AUDIO_VOLUME) else {
            com_release(ctrl2);
            return;
        };

        let inst_id = ctrl2_get_instance_id(ctrl2);
        let key = if !inst_id.is_empty() {
            inst_id
        } else {
            format!("pid:{pid}:{:p}", ctrl2)
        };

        if !self.tracked.contains_key(&key) {
            let orig_mute = vol_get_mute(vol).unwrap_or(false);
            let orig_grouping = ctrl2_get_grouping_param(ctrl2);
            ctrl2_set_grouping_param(ctrl2, &SANDBOX_GROUP_GUID);
            let _ = vol_set_mute(vol, true);
            com_add_ref(ctrl2);
            com_add_ref(vol);
            self.tracked.insert(
                key,
                TrackedSession {
                    sandbox_id,
                    pid,
                    ctrl2,
                    vol,
                    orig_mute,
                    orig_grouping,
                },
            );
            self.muted_sessions_total += 1;
        } else if vol_get_mute(vol) != Some(true) {
            // Re-mute immediately if a sandboxed process attempts to unmute itself.
            let _ = vol_set_mute(vol, true);
        }

        com_release(vol);
        com_release(ctrl2);
    }

    unsafe fn sweep_all_sessions(&mut self) {
        if self.muted_jobs.is_empty() {
            self.restore_dead_or_unregistered(&HashMap::new());
            return;
        }
        let pid_map = self.build_pid_map();
        if !pid_map.is_empty() {
            let mgr_ptrs: Vec<*mut c_void> = self.endpoints.values().map(|s| s.mgr2).collect();
            let mut found = Vec::new();
            for mgr2 in mgr_ptrs {
                iter_sessions(mgr2, |ctrl| {
                    com_add_ref(ctrl);
                    found.push(ctrl);
                });
            }
            for ctrl in found {
                self.handle_session_control_with_map(ctrl, &pid_map);
                com_release(ctrl);
            }
        }
        self.restore_dead_or_unregistered(&pid_map);
    }

    unsafe fn restore_dead_or_unregistered(&mut self, pid_map: &HashMap<u32, String>) {
        let to_restore: Vec<String> = self
            .tracked
            .iter()
            .filter(|(_, ts)| {
                !self.muted_jobs.contains_key(&ts.sandbox_id)
                    || pid_map.get(&ts.pid).map(String::as_str) != Some(ts.sandbox_id.as_str())
            })
            .map(|(k, _)| k.clone())
            .collect();

        for key in to_restore {
            if let Some(ts) = self.tracked.remove(&key) {
                let _ = vol_set_mute(ts.vol, ts.orig_mute);
                ctrl2_set_grouping_param(ts.ctrl2, &ts.orig_grouping);
                com_release(ts.vol);
                com_release(ts.ctrl2);
                self.restored_sessions_total += 1;
            }
        }
    }

    unsafe fn restore_all(&mut self) {
        let keys: Vec<String> = self.tracked.keys().cloned().collect();
        for key in keys {
            if let Some(ts) = self.tracked.remove(&key) {
                let _ = vol_set_mute(ts.vol, ts.orig_mute);
                ctrl2_set_grouping_param(ts.ctrl2, &ts.orig_grouping);
                com_release(ts.vol);
                com_release(ts.ctrl2);
                self.restored_sessions_total += 1;
            }
        }
    }

    unsafe fn release_all_endpoints(&mut self) {
        for (_, slot) in self.endpoints.drain() {
            let _ = unregister_session_notification(slot.mgr2, slot.notif as *mut c_void);
            com_release(slot.mgr2);
            com_release(slot.notif as *mut c_void);
        }
        if !self.enumerator.is_null() {
            com_release(self.enumerator);
            self.enumerator = ptr::null_mut();
        }
    }

    fn publish_stats(&self, active: bool) {
        let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        s.active = active;
        s.muted_sandboxes = self.muted_jobs.len();
        s.endpoints_monitored = self.endpoints.len();
        s.currently_muted_sessions = self.tracked.len();
        s.muted_sessions_total = self.muted_sessions_total;
        s.restored_sessions_total = self.restored_sessions_total;
    }
}

fn audio_worker_main(tx: Sender<AudioCmd>, rx: Receiver<AudioCmd>, stats: Arc<Mutex<AudioGuardStats>>) {
    unsafe {
        let co_hr = CoInitializeEx(ptr::null_mut(), COINIT_MULTITHREADED);
        let should_uninit = co_hr == S_OK || co_hr == S_FALSE;

        let mut worker = AudioGuardWorker {
            tx,
            stats,
            muted_jobs: HashMap::new(),
            endpoints: HashMap::new(),
            tracked: HashMap::new(),
            enumerator: ptr::null_mut(),
            muted_sessions_total: 0,
            restored_sessions_total: 0,
            last_endpoint_refresh: Instant::now() - Duration::from_secs(10),
            burst_until: Instant::now(),
        };
        worker.publish_stats(true);

        let mut running = true;
        while running {
            let cmd = if worker.muted_jobs.is_empty() {
                match rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => break,
                }
            } else {
                let wait = if Instant::now() < worker.burst_until {
                    Duration::from_millis(25)
                } else {
                    Duration::from_millis(100)
                };
                match rx.recv_timeout(wait) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            };

            if let Some(c) = cmd {
                match c {
                    AudioCmd::RegisterJob { sandbox_id, job } => {
                        worker.muted_jobs.insert(sandbox_id, job);
                        worker.burst_until = Instant::now() + Duration::from_millis(1500);
                        worker.refresh_endpoints();
                        worker.sweep_all_sessions();
                        worker.publish_stats(true);
                    }
                    AudioCmd::UnregisterJob { sandbox_id, reply } => {
                        worker.muted_jobs.remove(&sandbox_id);
                        let pid_map = worker.build_pid_map();
                        worker.restore_dead_or_unregistered(&pid_map);
                        if worker.muted_jobs.is_empty() {
                            worker.release_all_endpoints();
                        }
                        worker.publish_stats(true);
                        let _ = reply.send(());
                    }
                    AudioCmd::NotifySpawn => {
                        worker.burst_until = Instant::now() + Duration::from_millis(1500);
                        if worker.last_endpoint_refresh.elapsed() >= Duration::from_secs(2) {
                            worker.refresh_endpoints();
                        }
                        worker.sweep_all_sessions();
                        worker.publish_stats(true);
                    }
                    AudioCmd::SessionCreated(raw_ptr) => {
                        let ctrl = raw_ptr as *mut c_void;
                        worker.handle_session_control(ctrl);
                        com_release(ctrl);
                        worker.publish_stats(true);
                    }
                    AudioCmd::Shutdown => {
                        running = false;
                    }
                }
            } else if !worker.muted_jobs.is_empty() {
                if worker.last_endpoint_refresh.elapsed() >= Duration::from_secs(2) {
                    worker.refresh_endpoints();
                }
                worker.sweep_all_sessions();
                worker.publish_stats(true);
            }
        }

        worker.restore_all();
        worker.release_all_endpoints();
        worker.publish_stats(false);

        if should_uninit {
            CoUninitialize();
        }
    }
}

pub struct AudioMuteGuard {
    tx: Sender<AudioCmd>,
    stats: Arc<Mutex<AudioGuardStats>>,
    worker: Option<JoinHandle<()>>,
}

impl AudioMuteGuard {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let tx_clone = tx.clone();
        let stats = Arc::new(Mutex::new(AudioGuardStats::default()));
        let stats_clone = stats.clone();
        let worker = thread::Builder::new()
            .name("sandbox-audio-guard".into())
            .spawn(move || audio_worker_main(tx_clone, rx, stats_clone))
            .ok();
        Self { tx, stats, worker }
    }

    pub fn register_job(&self, sandbox_id: &str, job: Arc<SandboxJob>) {
        let _ = self.tx.send(AudioCmd::RegisterJob {
            sandbox_id: sandbox_id.to_string(),
            job,
        });
    }

    pub fn unregister_job(&self, sandbox_id: &str) {
        let (rtx, rrx) = mpsc::channel();
        if self
            .tx
            .send(AudioCmd::UnregisterJob {
                sandbox_id: sandbox_id.to_string(),
                reply: rtx,
            })
            .is_ok()
        {
            let _ = rrx.recv_timeout(Duration::from_secs(2));
        }
    }

    pub fn notify_process_spawn(&self) {
        let _ = self.tx.send(AudioCmd::NotifySpawn);
    }

    pub fn stats(&self) -> AudioGuardStats {
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Default for AudioMuteGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioMuteGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(AudioCmd::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Inspect active render endpoints and return `(is_pid_muted, active_endpoint_count)`.
/// Never touches System Sounds / PID 0.
pub fn is_pid_muted(pid: u32) -> (bool, usize) {
    if pid == 0 {
        return (false, 0);
    }
    unsafe {
        let co_hr = CoInitializeEx(ptr::null_mut(), COINIT_MULTITHREADED);
        let should_uninit = co_hr == S_OK || co_hr == S_FALSE;
        let mut enumerator: *mut c_void = ptr::null_mut();
        let mut muted = false;
        let mut ep_count = 0usize;

        if CoCreateInstance(
            &CLSID_MM_DEVICE_ENUMERATOR,
            ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut enumerator,
        ) == S_OK
            && !enumerator.is_null()
        {
            let devs = enum_active_render_endpoints(enumerator);
            ep_count = devs.len();
            for (_, dev) in devs {
                if let Some(mgr2) = activate_session_manager2(dev) {
                    iter_sessions(mgr2, |ctrl| {
                        if let Some(ctrl2) = com_query_interface(ctrl, &IID_IAUDIO_SESSION_CONTROL2) {
                            if !ctrl2_is_system_sounds(ctrl2) && ctrl2_get_pid(ctrl2) == pid {
                                if let Some(vol) = com_query_interface(ctrl, &IID_ISIMPLE_AUDIO_VOLUME) {
                                    if vol_get_mute(vol) == Some(true) {
                                        muted = true;
                                    }
                                    com_release(vol);
                                }
                            }
                            com_release(ctrl2);
                        }
                    });
                    com_release(mgr2);
                }
                com_release(dev);
            }
            com_release(enumerator);
        }

        if should_uninit {
            CoUninitialize();
        }
        (muted, ep_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_audio_guard_lifecycle_and_pid0_safety() {
        let guard = AudioMuteGuard::new();
        thread::sleep(Duration::from_millis(50));
        let st = guard.stats();
        assert_eq!(st.muted_sandboxes, 0);
        assert_eq!(st.currently_muted_sessions, 0);
        let (muted, _eps) = is_pid_muted(0);
        assert!(!muted);
        drop(guard);
    }
}
