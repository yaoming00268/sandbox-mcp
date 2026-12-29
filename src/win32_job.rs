//! Win32 Job Object isolation wrapper:
//! - KILL_ON_JOB_CLOSE (zero orphan processes guaranteed)
//! - DIE_ON_UNHANDLED_EXCEPTION
//! - Full or GUI-compatible Win32 UI restrictions (blocks clipboard, display,
//!   system params, exit windows, global atoms, desktop switching, external HWNDs)
//! - Optional memory & active process limits
//! - Live PID listing & peak memory accounting

use crate::models::JobStats;
use anyhow::{bail, Result};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
    JobObjectBasicProcessIdList, JobObjectBasicUIRestrictions,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS,
    JOB_OBJECT_UILIMIT_EXITWINDOWS, JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES,
    JOB_OBJECT_UILIMIT_READCLIPBOARD, JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS,
    JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

const ALL_UI_RESTRICTIONS: u32 = JOB_OBJECT_UILIMIT_HANDLES
    | JOB_OBJECT_UILIMIT_READCLIPBOARD
    | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
    | JOB_OBJECT_UILIMIT_GLOBALATOMS
    | JOB_OBJECT_UILIMIT_DESKTOP
    | JOB_OBJECT_UILIMIT_EXITWINDOWS;

/// Desktop-GUI restriction set: keeps user clipboard, desktop switching,
/// display settings, system params, ExitWindows, and external HWNDs blocked.
const DESKTOP_GUI_UI_RESTRICTIONS: u32 = JOB_OBJECT_UILIMIT_HANDLES
    | JOB_OBJECT_UILIMIT_READCLIPBOARD
    | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
    | JOB_OBJECT_UILIMIT_DESKTOP
    | JOB_OBJECT_UILIMIT_EXITWINDOWS;

pub struct SandboxJob {
    handle: HANDLE,
}

unsafe impl Send for SandboxJob {}
unsafe impl Sync for SandboxJob {}

impl SandboxJob {
    pub fn new(
        ui_limits: bool,
        desktop_gui_mode: bool,
        memory_limit_mb: Option<u64>,
        process_limit: Option<u32>,
    ) -> Result<Self> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            bail!("CreateJobObjectW failed (error {})", unsafe { GetLastError() });
        }

        let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        let mut flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
        if let Some(mb) = memory_limit_mb {
            if mb > 0 {
                flags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                ext.JobMemoryLimit = (mb as usize).saturating_mul(1024 * 1024);
            }
        }
        if let Some(max_procs) = process_limit {
            if max_procs > 0 {
                flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
                ext.BasicLimitInformation.ActiveProcessLimit = max_procs;
            }
        }
        ext.BasicLimitInformation.LimitFlags = flags;

        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &ext as *const _ as *const c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(handle) };
            bail!("SetInformationJobObject(ExtendedLimit) failed (error {err})");
        }

        if ui_limits {
            let ui_flags = if desktop_gui_mode {
                DESKTOP_GUI_UI_RESTRICTIONS
            } else {
                ALL_UI_RESTRICTIONS
            };
            let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
                UIRestrictionsClass: ui_flags,
            };
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectBasicUIRestrictions,
                    &ui as *const _ as *const c_void,
                    size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                unsafe { CloseHandle(handle) };
                bail!("SetInformationJobObject(UIRestrictions) failed (error {err})");
            }
        }

        Ok(Self { handle })
    }

    pub fn assign_process(&self, proc_handle: HANDLE) -> Result<()> {
        let ok = unsafe { AssignProcessToJobObject(self.handle, proc_handle) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            bail!("AssignProcessToJobObject failed (error {err})");
        }
        Ok(())
    }

    pub fn list_pids(&self) -> Vec<u32> {
        let max_ids = 256usize;
        // Layout: DWORD NumberOfAssignedProcesses; DWORD NumberOfProcessIdsInList; ULONG_PTR ProcessIdList[max_ids];
        let header_size = size_of::<u32>() * 2;
        let ptr_align = size_of::<usize>();
        let aligned_header = (header_size + ptr_align - 1) & !(ptr_align - 1);
        let buf_len = aligned_header + max_ids * size_of::<usize>();
        let mut buf = vec![0u8; buf_len];

        let ok = unsafe {
            QueryInformationJobObject(
                self.handle,
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr() as *mut c_void,
                buf_len as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Vec::new();
        }
        let in_list = unsafe { *(buf.as_ptr().add(4) as *const u32) } as usize;
        let count = in_list.min(max_ids);
        let mut pids = Vec::with_capacity(count);
        for i in 0..count {
            let pid = unsafe { *(buf.as_ptr().add(aligned_header + i * size_of::<usize>()) as *const usize) };
            if pid > 0 {
                pids.push(pid as u32);
            }
        }
        pids
    }

    pub fn stats(&self) -> JobStats {
        let mut acct: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { zeroed() };
        let _ = unsafe {
            QueryInformationJobObject(
                self.handle,
                JobObjectBasicAccountingInformation,
                &mut acct as *mut _ as *mut c_void,
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        let _ = unsafe {
            QueryInformationJobObject(
                self.handle,
                JobObjectExtendedLimitInformation,
                &mut ext as *mut _ as *mut c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        JobStats {
            active_processes: acct.ActiveProcesses,
            total_processes: acct.TotalProcesses,
            total_terminated_processes: acct.TotalTerminatedProcesses,
            peak_process_memory_bytes: ext.PeakProcessMemoryUsed,
            peak_job_memory_bytes: ext.PeakJobMemoryUsed,
            pids: self.list_pids(),
        }
    }

    pub fn kill_pid_if_member(&self, pid: u32, exit_code: u32) -> Result<()> {
        let pids = self.list_pids();
        if !pids.contains(&pid) {
            bail!("PID {pid} does not belong to this sandbox job (active: {pids:?})");
        }
        let h_proc = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SET_QUOTA, 0, pid) };
        if h_proc.is_null() {
            bail!("OpenProcess({pid}) failed (error {})", unsafe { GetLastError() });
        }
        let ok = unsafe { windows_sys::Win32::System::Threading::TerminateProcess(h_proc, exit_code) };
        let err = unsafe { GetLastError() };
        unsafe { CloseHandle(h_proc) };
        if ok == 0 {
            bail!("TerminateProcess({pid}) failed (error {err})");
        }
        Ok(())
    }

    pub fn terminate_all(&self, exit_code: u32) {
        unsafe {
            let _ = TerminateJobObject(self.handle, exit_code);
        }
    }
}

impl Drop for SandboxJob {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = TerminateJobObject(self.handle, 1);
                let _ = CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}
