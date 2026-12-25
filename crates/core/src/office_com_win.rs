//! Pure-Rust Win32 COM automation runner for isolated Excel / WPS conversion.
//!
//! Replaces `powershell.exe` + `Add-Type` (`csc.exe` JIT compilation) with direct
//! `ole32` / `oleaut32` `IDispatch` calls and native Win32 Job Object / Mutex
//! process isolation. Preserves every security and ownership guarantee:
//! - Session-scoped named mutex (`Local\CELLAN.NativeOffice.<provider>`)
//! - Pre-activation PID snapshot + `GetWindowThreadProcessId` + `GetProcessTimes`
//!   + `Workbooks.Count == 0` ownership proof (never binds or quits an existing
//!   interactive Excel or WPS process)
//! - `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object bound before opening any file
//! - `AutomationSecurity = 3`, `EnableEvents = false` readback verification
//! - Responsive `LoadControl` cancellation via `TerminateJobObject` on our owned job.

#![cfg(windows)]

use crate::xlsx::{LOAD_CANCELLED_ERR, LoadControl};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::HashSet;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

const COINIT_APARTMENTTHREADED: u32 = 0x2;
const CLSCTX_LOCAL_SERVER: u32 = 0x4;
const LCID_EN_US: u32 = 0x0409;

const DISPATCH_METHOD: u16 = 0x1;
const DISPATCH_PROPERTYGET: u16 = 0x2;
const DISPATCH_PROPERTYPUT: u16 = 0x4;
const DISPID_PROPERTYPUT: i32 = -3;

const VT_EMPTY: u16 = 0;
const VT_NULL: u16 = 1;
const VT_I2: u16 = 2;
const VT_I4: u16 = 3;
const VT_R4: u16 = 4;
const VT_R8: u16 = 5;
const VT_BSTR: u16 = 8;
const VT_DISPATCH: u16 = 9;
const VT_ERROR: u16 = 10;
const VT_BOOL: u16 = 11;
const VT_UI2: u16 = 18;
const VT_UI4: u16 = 19;
const VT_I8: u16 = 20;
const VT_UI8: u16 = 21;
const VT_INT: u16 = 22;
const VT_UINT: u16 = 23;

const DISP_E_PARAMNOTFOUND: u32 = 0x8002_0004;
const RPC_E_CALL_REJECTED: i32 = 0x8001_0001u32 as i32;
const RPC_E_SERVERCALL_RETRYLATER: i32 = 0x8001_010Au32 as i32;
const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;

const ERROR_NO_MORE_FILES: i32 = 18;

const WAIT_OBJECT_0: u32 = 0x0000_0000;
const WAIT_ABANDONED: u32 = 0x0000_0080;
const WAIT_TIMEOUT: u32 = 0x0000_0102;

const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const INVALID_HANDLE_VALUE: isize = -1;
const SYNCHRONIZE: u32 = 0x0010_0000;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_SET_QUOTA: u32 = 0x0100;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
const GRACEFUL_EXIT_WAIT_MS: u32 = 2_000;

const COM_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(50);
const COM_RETRY_MAX_DELAY: Duration = Duration::from_millis(200);
const COM_RETRY_BUDGET: Duration = Duration::from_secs(3);
const COM_RETRY_CANCEL_POLL: Duration = Duration::from_millis(25);
const COM_RETRY_MAX_ATTEMPTS: usize = 20;

#[cfg(not(any(target_pointer_width = "64", target_pointer_width = "32")))]
compile_error!("office_com_win requires 32-bit or 64-bit Windows");

#[cfg(target_pointer_width = "64")]
const VARIANT_DATA_WORDS: usize = 2;
#[cfg(target_pointer_width = "32")]
const VARIANT_DATA_WORDS: usize = 1;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const IID_NULL: Guid = Guid {
    data1: 0,
    data2: 0,
    data3: 0,
    data4: [0; 8],
};

const IID_IDISPATCH: Guid = Guid {
    data1: 0x0002_0400,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

#[repr(C)]
struct Variant {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    data: [u64; VARIANT_DATA_WORDS],
}

#[repr(C)]
struct DispParams {
    rgvarg: *mut Variant,
    rgdispid_named_args: *mut i32,
    c_args: u32,
    c_named_args: u32,
}

#[repr(C)]
struct ExcepInfo {
    w_code: u16,
    w_reserved: u16,
    bstr_source: *mut u16,
    bstr_description: *mut u16,
    bstr_help_file: *mut u16,
    dw_help_context: u32,
    pv_reserved: *mut c_void,
    pfn_deferred_fill_in: *mut c_void,
    scode: i32,
}

impl Default for ExcepInfo {
    fn default() -> Self {
        Self {
            w_code: 0,
            w_reserved: 0,
            bstr_source: std::ptr::null_mut(),
            bstr_description: std::ptr::null_mut(),
            bstr_help_file: std::ptr::null_mut(),
            dw_help_context: 0,
            pv_reserved: std::ptr::null_mut(),
            pfn_deferred_fill_in: std::ptr::null_mut(),
            scode: 0,
        }
    }
}

impl ExcepInfo {
    fn description(&self) -> Option<String> {
        if self.bstr_description.is_null() {
            return None;
        }
        Some(unsafe { bstr_to_string(self.bstr_description) })
    }
}

impl Drop for ExcepInfo {
    fn drop(&mut self) {
        unsafe {
            if !self.bstr_source.is_null() {
                SysFreeString(self.bstr_source);
            }
            if !self.bstr_description.is_null() {
                SysFreeString(self.bstr_description);
            }
            if !self.bstr_help_file.is_null() {
                SysFreeString(self.bstr_help_file);
            }
        }
    }
}

#[repr(C)]
struct IDispatchVtbl {
    query_interface:
        unsafe extern "system" fn(*mut IDispatch, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut IDispatch) -> u32,
    release: unsafe extern "system" fn(*mut IDispatch) -> u32,
    get_type_info_count: unsafe extern "system" fn(*mut IDispatch, *mut u32) -> i32,
    get_type_info:
        unsafe extern "system" fn(*mut IDispatch, u32, u32, *mut *mut c_void) -> i32,
    get_ids_of_names: unsafe extern "system" fn(
        *mut IDispatch,
        *const Guid,
        *const *const u16,
        u32,
        u32,
        *mut i32,
    ) -> i32,
    invoke: unsafe extern "system" fn(
        *mut IDispatch,
        i32,
        *const Guid,
        u32,
        u16,
        *mut DispParams,
        *mut Variant,
        *mut ExcepInfo,
        *mut u32,
    ) -> i32,
}

#[repr(C)]
struct IDispatch {
    lp_vtbl: *const IDispatchVtbl,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileTime {
    low: u32,
    high: u32,
}

impl FileTime {
    fn as_u64(self) -> u64 {
        ((self.high as u64) << 32) | (self.low as u64)
    }
}

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<Variant>() == 24);
    assert!(std::mem::align_of::<Variant>() == 8);
    assert!(std::mem::size_of::<Guid>() == 16);
    assert!(std::mem::size_of::<DispParams>() == 24);
    assert!(std::mem::size_of::<ExcepInfo>() == 64);
    assert!(std::mem::size_of::<ProcessEntry32W>() == 568);
    assert!(std::mem::size_of::<JobObjectExtendedLimitInformation>() == 144);
};

#[cfg(target_pointer_width = "32")]
const _: () = {
    assert!(std::mem::size_of::<Variant>() == 16);
    assert!(std::mem::align_of::<Variant>() == 8);
    assert!(std::mem::size_of::<Guid>() == 16);
    assert!(std::mem::size_of::<DispParams>() == 16);
    assert!(std::mem::size_of::<ExcepInfo>() == 32);
    assert!(std::mem::size_of::<ProcessEntry32W>() == 556);
    assert!(std::mem::size_of::<JobObjectExtendedLimitInformation>() == 112);
};

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
    fn CoUninitialize();
    fn CLSIDFromProgID(progid: *const u16, clsid: *mut Guid) -> i32;
    fn CoCreateInstance(
        rclsid: *const Guid,
        unk_outer: *mut c_void,
        clsctx: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "oleaut32")]
unsafe extern "system" {
    fn SysAllocStringLen(str_in: *const u16, ui: u32) -> *mut u16;
    fn SysFreeString(bstr: *mut u16);
    fn SysStringLen(bstr: *const u16) -> u32;
    fn VariantInit(pvarg: *mut Variant);
    fn VariantClear(pvarg: *mut Variant) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetWindowThreadProcessId(hwnd: isize, process_id: *mut u32) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(attrs: *mut c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
    fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
    fn ReleaseMutex(handle: *mut c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
    fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
    fn OpenProcess(desired_access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn GetProcessTimes(
        process: *mut c_void,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn GetSystemTimeAsFileTime(ft: *mut FileTime);
    fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> *mut c_void;
    fn SetInformationJobObject(
        job: *mut c_void,
        info_class: i32,
        info: *const c_void,
        info_len: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn bstr_to_string(bstr: *const u16) -> String {
    if bstr.is_null() {
        return String::new();
    }
    let len = unsafe { SysStringLen(bstr) } as usize;
    let slice = unsafe { std::slice::from_raw_parts(bstr, len) };
    String::from_utf16_lossy(slice)
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_sta() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED) };
        if hr >= 0 {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            bail!("COM 初始化失败（0x{:08X}）", hr as u32);
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct Var(Variant);

impl Var {
    fn empty() -> Self {
        let mut v = Variant {
            vt: VT_EMPTY,
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data: [0; VARIANT_DATA_WORDS],
        };
        unsafe { VariantInit(&mut v) };
        Self(v)
    }

    fn i32(val: i32) -> Self {
        let mut v = Self::empty();
        v.0.vt = VT_I4;
        v.0.data[0] = (val as u32) as u64;
        v
    }

    fn f64(val: f64) -> Self {
        let mut v = Self::empty();
        v.0.vt = VT_R8;
        v.0.data[0] = val.to_bits();
        v
    }

    fn bool(val: bool) -> Self {
        let mut v = Self::empty();
        v.0.vt = VT_BOOL;
        v.0.data[0] = if val { 0xFFFF } else { 0 };
        v
    }

    fn bstr(s: &str) -> Result<Self> {
        let units: Vec<u16> = s.encode_utf16().collect();
        let len = u32::try_from(units.len()).context("COM BSTR 过长")?;
        let ptr = unsafe { SysAllocStringLen(units.as_ptr(), len) };
        ensure!(!ptr.is_null(), "COM BSTR 分配失败");
        let mut v = Self::empty();
        v.0.vt = VT_BSTR;
        v.0.data[0] = ptr as usize as u64;
        Ok(v)
    }

    fn missing() -> Self {
        let mut v = Self::empty();
        v.0.vt = VT_ERROR;
        v.0.data[0] = DISP_E_PARAMNOTFOUND as u64;
        v
    }

    fn as_bool(&self) -> Option<bool> {
        match self.0.vt {
            VT_BOOL | VT_I2 | VT_UI2 => Some((self.0.data[0] as u16) != 0),
            VT_I4 | VT_INT | VT_UI4 | VT_UINT => Some((self.0.data[0] as u32) != 0),
            VT_I8 | VT_UI8 => Some(self.0.data[0] != 0),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self.0.vt {
            VT_I2 => Some(self.0.data[0] as u16 as i16 as i64),
            VT_I4 | VT_INT => Some(self.0.data[0] as u32 as i32 as i64),
            VT_UI2 => Some(self.0.data[0] as u16 as i64),
            VT_UI4 | VT_UINT => Some(self.0.data[0] as u32 as i64),
            VT_I8 => Some(self.0.data[0] as i64),
            VT_UI8 => i64::try_from(self.0.data[0]).ok(),
            VT_R4 => Some(f32::from_bits(self.0.data[0] as u32) as i64),
            VT_R8 => Some(f64::from_bits(self.0.data[0]) as i64),
            VT_BOOL => Some(if (self.0.data[0] as u16) != 0 { -1 } else { 0 }),
            _ => None,
        }
    }

    fn as_i32(&self) -> Option<i32> {
        self.as_i64().and_then(|v| i32::try_from(v).ok())
    }

    fn as_f64(&self) -> Option<f64> {
        match self.0.vt {
            VT_R8 => Some(f64::from_bits(self.0.data[0])),
            VT_R4 => Some(f32::from_bits(self.0.data[0] as u32) as f64),
            _ => self.as_i64().map(|v| v as f64),
        }
    }

    fn as_string(&self) -> Option<String> {
        match self.0.vt {
            VT_BSTR => {
                let ptr = self.0.data[0] as usize as *const u16;
                Some(unsafe { bstr_to_string(ptr) })
            }
            VT_EMPTY | VT_NULL => Some(String::new()),
            _ => None,
        }
    }

    fn into_obj(mut self, cancel: Option<Arc<AtomicBool>>) -> Result<ComObj> {
        ensure!(
            self.0.vt == VT_DISPATCH,
            "COM 属性未返回对象（vt={}）",
            self.0.vt
        );
        let ptr = self.0.data[0] as usize as *mut IDispatch;
        ensure!(!ptr.is_null(), "COM 对象为空指针");
        // Transfer ownership out of Variant so VariantClear won't Release it.
        self.0.vt = VT_EMPTY;
        self.0.data = [0; VARIANT_DATA_WORDS];
        Ok(ComObj::from_raw(ptr, cancel))
    }
}

impl Drop for Var {
    fn drop(&mut self) {
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

fn is_transient_rpc_hr(hr: i32) -> bool {
    matches!(hr, RPC_E_CALL_REJECTED | RPC_E_SERVERCALL_RETRYLATER)
}

fn sleep_cancelable(duration: Duration, cancel: Option<&AtomicBool>) -> Result<()> {
    let deadline = Instant::now() + duration;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            bail!(LOAD_CANCELLED_ERR);
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(());
        };
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(COM_RETRY_CANCEL_POLL));
    }
}

fn retry_transient_com_with<T, F>(
    cancel: Option<&AtomicBool>,
    initial_delay: Duration,
    max_delay: Duration,
    budget: Duration,
    max_attempts: usize,
    mut sleep_fn: impl FnMut(Duration, Option<&AtomicBool>) -> Result<()>,
    mut attempt: F,
) -> Result<(i32, T)>
where
    F: FnMut() -> (i32, T),
{
    let started = Instant::now();
    let mut delay = initial_delay;
    let mut attempts = 0usize;
    loop {
        attempts += 1;
        let (hr, value) = attempt();
        if !is_transient_rpc_hr(hr) {
            return Ok((hr, value));
        }
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            bail!(LOAD_CANCELLED_ERR);
        }
        if attempts >= max_attempts {
            return Ok((hr, value));
        }
        let Some(remaining) = budget.checked_sub(started.elapsed()) else {
            return Ok((hr, value));
        };
        if remaining.is_zero() {
            return Ok((hr, value));
        }
        // Release any temporary Variant / ExcepInfo before waiting to retry.
        drop(value);
        let step = delay.min(max_delay).min(remaining);
        sleep_fn(step, cancel)?;
        delay = delay.saturating_mul(2).min(max_delay);
    }
}

fn retry_transient_com<T, F>(cancel: Option<&AtomicBool>, attempt: F) -> Result<(i32, T)>
where
    F: FnMut() -> (i32, T),
{
    retry_transient_com_with(
        cancel,
        COM_RETRY_INITIAL_DELAY,
        COM_RETRY_MAX_DELAY,
        COM_RETRY_BUDGET,
        COM_RETRY_MAX_ATTEMPTS,
        sleep_cancelable,
        attempt,
    )
}

struct ComObj {
    ptr: *mut IDispatch,
    cancel: Option<Arc<AtomicBool>>,
}

impl Drop for ComObj {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                let vtbl = &*(*self.ptr).lp_vtbl;
                (vtbl.release)(self.ptr);
            }
        }
    }
}

impl ComObj {
    fn from_raw(ptr: *mut IDispatch, cancel: Option<Arc<AtomicBool>>) -> Self {
        Self { ptr, cancel }
    }

    fn dispid(&self, name: &str) -> Result<i32> {
        let wide = to_wide_null(name);
        let (hr, id) = retry_transient_com(self.cancel.as_deref(), || {
            let mut ptr = wide.as_ptr();
            let mut id = 0i32;
            let hr = unsafe {
                let vtbl = &*(*self.ptr).lp_vtbl;
                (vtbl.get_ids_of_names)(self.ptr, &IID_NULL, &mut ptr, 1, LCID_EN_US, &mut id)
            };
            (hr, id)
        })?;
        if hr < 0 {
            bail!("COM 成员 {name} 不存在（0x{:08X}）", hr as u32);
        }
        Ok(id)
    }

    fn invoke_id(&self, dispid: i32, name: &str, flags: u16, mut args: Vec<Var>) -> Result<Var> {
        // IDispatch::Invoke expects positional arguments in reverse order.
        args.reverse();
        let raw_args: Vec<Variant> = args
            .into_iter()
            .map(|mut v| {
                let raw = Variant {
                    vt: v.0.vt,
                    reserved1: v.0.reserved1,
                    reserved2: v.0.reserved2,
                    reserved3: v.0.reserved3,
                    data: v.0.data,
                };
                v.0.vt = VT_EMPTY;
                v.0.data = [0; VARIANT_DATA_WORDS];
                raw
            })
            .collect();

        struct RawArgsGuard(Vec<Variant>);
        impl Drop for RawArgsGuard {
            fn drop(&mut self) {
                for v in &mut self.0 {
                    unsafe {
                        let _ = VariantClear(v);
                    }
                }
            }
        }
        let mut raw_guard = RawArgsGuard(raw_args);
        let mut named_put = DISPID_PROPERTYPUT;
        let is_put = (flags & DISPATCH_PROPERTYPUT) != 0;
        let (hr, (result, excep)) = retry_transient_com(self.cancel.as_deref(), || {
            let mut params = DispParams {
                rgvarg: if raw_guard.0.is_empty() {
                    std::ptr::null_mut()
                } else {
                    raw_guard.0.as_mut_ptr()
                },
                rgdispid_named_args: if is_put {
                    &mut named_put
                } else {
                    std::ptr::null_mut()
                },
                c_args: raw_guard.0.len() as u32,
                c_named_args: if is_put { 1 } else { 0 },
            };
            let mut result = Var::empty();
            let mut excep = ExcepInfo::default();
            let mut arg_err = 0u32;
            let hr = unsafe {
                let vtbl = &*(*self.ptr).lp_vtbl;
                (vtbl.invoke)(
                    self.ptr,
                    dispid,
                    &IID_NULL,
                    LCID_EN_US,
                    flags,
                    &mut params,
                    if is_put {
                        std::ptr::null_mut()
                    } else {
                        &mut result.0
                    },
                    &mut excep,
                    &mut arg_err,
                )
            };
            (hr, (result, excep))
        })?;
        drop(raw_guard);
        if hr < 0 {
            let detail = excep
                .description()
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!(" {s}"))
                .unwrap_or_default();
            bail!(
                "COM 调用 {name} 失败（0x{:08X}）{detail}",
                if excep.scode != 0 {
                    excep.scode as u32
                } else {
                    hr as u32
                }
            );
        }
        Ok(result)
    }

    fn invoke_id_obj(
        &self,
        dispid: i32,
        name: &str,
        flags: u16,
        args: Vec<Var>,
    ) -> Result<ComObj> {
        self.invoke_id(dispid, name, flags, args)?
            .into_obj(self.cancel.clone())
    }

    fn invoke(&self, name: &str, flags: u16, args: Vec<Var>) -> Result<Var> {
        let dispid = self.dispid(name)?;
        self.invoke_id(dispid, name, flags, args)
    }

    fn get(&self, name: &str) -> Result<Var> {
        self.invoke(name, DISPATCH_PROPERTYGET, Vec::new())
    }

    fn get_obj(&self, name: &str) -> Result<ComObj> {
        self.get(name)?.into_obj(self.cancel.clone())
    }

    fn get_indexed_obj(&self, name: &str, args: Vec<Var>) -> Result<ComObj> {
        self.invoke(name, DISPATCH_PROPERTYGET | DISPATCH_METHOD, args)?
            .into_obj(self.cancel.clone())
    }

    fn call_obj(&self, name: &str, args: Vec<Var>) -> Result<ComObj> {
        self.invoke(name, DISPATCH_METHOD | DISPATCH_PROPERTYGET, args)?
            .into_obj(self.cancel.clone())
    }

    fn call_void(&self, name: &str, args: Vec<Var>) -> Result<()> {
        let _ = self.invoke(name, DISPATCH_METHOD, args)?;
        Ok(())
    }

    fn put(&self, name: &str, val: Var) -> Result<()> {
        let _ = self.invoke(name, DISPATCH_PROPERTYPUT, vec![val])?;
        Ok(())
    }

    fn put_bool(&self, name: &str, val: bool) -> Result<()> {
        self.put(name, Var::bool(val))
    }

    fn put_i32(&self, name: &str, val: i32) -> Result<()> {
        self.put(name, Var::i32(val))
    }

    fn put_f64(&self, name: &str, val: f64) -> Result<()> {
        self.put(name, Var::f64(val))
    }

    fn get_bool(&self, name: &str) -> Result<bool> {
        self.get(name)?
            .as_bool()
            .with_context(|| format!("COM 属性 {name} 不是布尔值"))
    }

    fn get_i32(&self, name: &str) -> Result<i32> {
        self.get(name)?
            .as_i32()
            .with_context(|| format!("COM 属性 {name} 不是整数"))
    }

    fn get_i64(&self, name: &str) -> Result<i64> {
        self.get(name)?
            .as_i64()
            .with_context(|| format!("COM 属性 {name} 不是整数"))
    }

    fn get_f64(&self, name: &str) -> Result<f64> {
        self.get(name)?
            .as_f64()
            .with_context(|| format!("COM 属性 {name} 不是数值"))
    }

    fn get_string(&self, name: &str) -> Result<String> {
        self.get(name)?
            .as_string()
            .with_context(|| format!("COM 属性 {name} 不是文本"))
    }
}

struct SessionMutex(isize);

impl SessionMutex {
    fn acquire(provider: &str, cancel: &AtomicBool) -> Result<Self> {
        let name = to_wide_null(&format!("Local\\CELLAN.NativeOffice.{provider}"));
        let handle = unsafe { CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error()).context("无法创建办公软件互斥锁");
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if cancel.load(Ordering::Acquire) {
                unsafe { CloseHandle(handle) };
                bail!(LOAD_CANCELLED_ERR);
            }
            let wait = unsafe { WaitForSingleObject(handle, 100) };
            match wait {
                WAIT_OBJECT_0 | WAIT_ABANDONED => return Ok(Self(handle as isize)),
                WAIT_TIMEOUT => {
                    if Instant::now() >= deadline {
                        unsafe { CloseHandle(handle) };
                        bail!("本机办公软件正在处理其他工作簿");
                    }
                }
                _ => {
                    unsafe { CloseHandle(handle) };
                    bail!("等待本机办公软件互斥锁失败");
                }
            }
        }
    }
}

impl Drop for SessionMutex {
    fn drop(&mut self) {
        if self.0 != 0 {
            let h = self.0 as *mut c_void;
            unsafe {
                let _ = ReleaseMutex(h);
                let _ = CloseHandle(h);
            }
        }
    }
}

struct HandleGuard(isize);

impl HandleGuard {
    fn is_valid(&self) -> bool {
        self.0 != 0 && self.0 != INVALID_HANDLE_VALUE
    }

    fn as_raw(&self) -> *mut c_void {
        self.0 as *mut c_void
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if self.is_valid() {
            unsafe {
                let _ = CloseHandle(self.0 as *mut c_void);
            }
        }
    }
}

struct JobSlot {
    handle: Mutex<Option<isize>>,
    terminated: AtomicBool,
}

impl JobSlot {
    fn new() -> Self {
        Self {
            handle: Mutex::new(None),
            terminated: AtomicBool::new(false),
        }
    }

    fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn is_open(&self) -> bool {
        self.handle.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    fn install(&self, job: isize) -> bool {
        let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if self.terminated.load(Ordering::Acquire) {
            let h = job as *mut c_void;
            unsafe {
                let _ = TerminateJobObject(h, 1);
                let _ = CloseHandle(h);
            }
            return false;
        }
        *guard = Some(job);
        true
    }

    fn terminate(&self) {
        self.terminated.store(true, Ordering::Release);
        let guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = *guard {
            unsafe {
                let _ = TerminateJobObject(job as *mut c_void, 1);
            }
        }
    }

    fn close(&self) {
        let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = guard.take() {
            unsafe {
                let _ = CloseHandle(job as *mut c_void);
            }
        }
    }
}

impl Drop for JobSlot {
    fn drop(&mut self) {
        self.close();
    }
}

fn collect_process_snapshot<F, N>(mut first: F, mut next: N) -> Result<(HashSet<u32>, bool)>
where
    F: FnMut(&mut ProcessEntry32W) -> Result<(), std::io::Error>,
    N: FnMut(&mut ProcessEntry32W) -> Result<bool, std::io::Error>,
{
    let mut entry = ProcessEntry32W {
        dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
        cnt_usage: 0,
        th32_process_id: 0,
        th32_default_heap_id: 0,
        th32_module_id: 0,
        cnt_threads: 0,
        th32_parent_process_id: 0,
        pc_pri_class_base: 0,
        dw_flags: 0,
        sz_exe_file: [0; 260],
    };
    first(&mut entry).context("无法枚举进程列表")?;
    let mut pids = HashSet::with_capacity(256);
    let mut has_wps = false;
    loop {
        pids.insert(entry.th32_process_id);
        let nul = entry
            .sz_exe_file
            .iter()
            .position(|&u| u == 0)
            .unwrap_or(entry.sz_exe_file.len());
        if let Ok(exe) = String::from_utf16(&entry.sz_exe_file[..nul]) {
            if exe.eq_ignore_ascii_case("wps.exe") || exe.eq_ignore_ascii_case("et.exe") {
                has_wps = true;
            }
        }
        if !next(&mut entry).context("无法枚举进程列表")? {
            break;
        }
    }
    ensure!(!pids.is_empty(), "无法枚举进程列表");
    Ok((pids, has_wps))
}

fn snapshot_processes() -> Result<(HashSet<u32>, bool)> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap as isize == INVALID_HANDLE_VALUE || snap.is_null() {
        return Err(std::io::Error::last_os_error()).context("无法读取进程列表");
    }
    let _guard = HandleGuard(snap as isize);
    collect_process_snapshot(
        |entry| {
            if unsafe { Process32FirstW(snap, entry) } != 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        },
        |entry| {
            if unsafe { Process32NextW(snap, entry) } != 0 {
                Ok(true)
            } else {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_NO_MORE_FILES) {
                    Ok(false)
                } else {
                    Err(err)
                }
            }
        },
    )
}

#[cfg(test)]
fn snapshot_pids() -> Result<HashSet<u32>> {
    Ok(snapshot_processes()?.0)
}

fn now_filetime() -> u64 {
    let mut ft = FileTime::default();
    unsafe { GetSystemTimeAsFileTime(&mut ft) };
    ft.as_u64()
}

fn clsid_for_progid(provider: &str) -> Option<Guid> {
    let wide = to_wide_null(provider);
    let mut clsid = IID_NULL;
    let hr = unsafe { CLSIDFromProgID(wide.as_ptr(), &mut clsid) };
    (hr >= 0).then_some(clsid)
}

fn bind_job_object(proc_handle: *mut c_void) -> Result<isize> {
    let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
    if job.is_null() {
        return Err(std::io::Error::last_os_error()).context("Office Job unavailable");
    }
    let mut limits = JobObjectExtendedLimitInformation::default();
    limits.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok_set = unsafe {
        SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            (&limits as *const JobObjectExtendedLimitInformation).cast(),
            std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
        )
    };
    let ok_assign = if ok_set != 0 {
        unsafe { AssignProcessToJobObject(job, proc_handle) }
    } else {
        0
    };
    if ok_set == 0 || ok_assign == 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            let _ = CloseHandle(job);
        }
        return Err(err).context("Office Job unavailable");
    }
    Ok(job as isize)
}

/// Convert a path to a clean Windows path acceptable to Excel/WPS COM (`Workbooks.Open` / `SaveAs`).
fn com_path(path: &Path) -> Result<String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let resolved = if abs.exists() {
        std::fs::canonicalize(&abs).unwrap_or(abs)
    } else if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
        std::fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or(abs)
    } else {
        abs
    };
    let s = resolved.to_string_lossy().replace('/', "\\");
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        Ok(format!(r"\\{unc}"))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        Ok(stripped.to_owned())
    } else {
        Ok(s)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SheetSnapshot {
    pub(crate) code_name: String,
    pub(crate) name: String,
    pub(crate) visible: i32,
    pub(crate) protect: bool,
    pub(crate) autofilter: bool,
    pub(crate) comments_count: i32,
    pub(crate) hyperlinks_count: i32,
    pub(crate) shapes_count: i32,
    pub(crate) tables_count: i32,
    pub(crate) pivots_count: i32,
    pub(crate) cf_count: i32,
    pub(crate) charts_count: i32,
    pub(crate) charts: Vec<(i32, Vec<String>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConvertReport {
    pub(crate) provider: String,
    pub(crate) book_code_name: String,
    pub(crate) sheets: Vec<SheetSnapshot>,
}

pub(crate) struct ConvertRequest {
    pub(crate) source: PathBuf,
    pub(crate) target: PathBuf,
    pub(crate) echo: Option<PathBuf>,
    pub(crate) inherited_widths: Vec<(String, String)>,
    pub(crate) output_format: i32,
    pub(crate) password: String,
    pub(crate) manual: bool,
    pub(crate) project: bool,
    pub(crate) provider: String,
    pub(crate) fallback_provider: Option<String>,
}

enum ActivateOutcome {
    Owned {
        provider: String,
        app: ComObj,
        proc_handle: HandleGuard,
        _mutex: SessionMutex,
    },
    RetryFallback(anyhow::Error),
    Fatal(anyhow::Error),
}

impl ActivateOutcome {
    fn fail(err: anyhow::Error, can_fallback: bool) -> Self {
        if can_fallback && !crate::xlsx::is_load_cancelled_err(&err) {
            Self::RetryFallback(err)
        } else {
            Self::Fatal(err)
        }
    }
}

struct ActivationHooks {
    window_pid: fn(isize) -> u32,
    open_process: fn(u32) -> *mut c_void,
    process_creation_time: fn(*mut c_void) -> Option<u64>,
    bind_job: fn(*mut c_void) -> Result<isize>,
}

fn prod_window_pid(hwnd: isize) -> u32 {
    let mut pid = 0u32;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, &mut pid);
    }
    pid
}

fn prod_open_process(pid: u32) -> *mut c_void {
    unsafe {
        OpenProcess(
            SYNCHRONIZE
                | PROCESS_SET_QUOTA
                | PROCESS_TERMINATE
                | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    }
}

fn prod_process_creation_time(proc_handle: *mut c_void) -> Option<u64> {
    let mut creation = FileTime::default();
    let mut exit = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    if unsafe { GetProcessTimes(proc_handle, &mut creation, &mut exit, &mut kernel, &mut user) }
        == 0
    {
        None
    } else {
        Some(creation.as_u64())
    }
}

const PROD_ACTIVATION_HOOKS: ActivationHooks = ActivationHooks {
    window_pid: prod_window_pid,
    open_process: prod_open_process,
    process_creation_time: prod_process_creation_time,
    bind_job: bind_job_object,
};

#[allow(clippy::too_many_arguments)]
fn verify_and_bind_private_office(
    provider: &str,
    app: ComObj,
    mutex: SessionMutex,
    prior: &HashSet<u32>,
    started: u64,
    can_fallback: bool,
    job_slot: &Arc<JobSlot>,
    hooks: &ActivationHooks,
) -> ActivateOutcome {
    // Ownership verification: NEVER bind or Quit an existing interactive session.
    let hwnd = match app.get_i64("Hwnd") {
        Ok(h) => h,
        Err(e) => return ActivateOutcome::fail(e, can_fallback),
    };
    let pid = (hooks.window_pid)(hwnd as isize);
    if pid == 0 || prior.contains(&pid) {
        // Drop `app` without calling Quit() so any interactive user session is untouched.
        return ActivateOutcome::fail(anyhow!("工作区已有交互式办公软件实例"), can_fallback);
    }
    let proc_handle = (hooks.open_process)(pid);
    if proc_handle.is_null() {
        return ActivateOutcome::fail(anyhow!("无法验证办公软件进程归属"), can_fallback);
    }
    let proc_guard = HandleGuard(proc_handle as isize);
    let Some(creation) = (hooks.process_creation_time)(proc_handle) else {
        return ActivateOutcome::fail(anyhow!("实例归属无法确认"), can_fallback);
    };
    let wb_count = match app.get_obj("Workbooks").and_then(|w| w.get_i32("Count")) {
        Ok(c) => c,
        Err(e) => return ActivateOutcome::fail(e, can_fallback),
    };
    // 2 seconds in 100ns FILETIME ticks = 20_000_000.
    if creation.saturating_add(20_000_000) < started || wb_count != 0 {
        return ActivateOutcome::fail(anyhow!("实例归属无法确认"), can_fallback);
    }

    let job = match (hooks.bind_job)(proc_handle) {
        Ok(j) => j,
        Err(e) => {
            let _ = app.call_void("Quit", Vec::new());
            drop(app);
            return ActivateOutcome::fail(e, can_fallback);
        }
    };
    if !job_slot.install(job) {
        return ActivateOutcome::Fatal(anyhow!(LOAD_CANCELLED_ERR));
    }
    ActivateOutcome::Owned {
        provider: provider.to_owned(),
        app,
        proc_handle: proc_guard,
        _mutex: mutex,
    }
}

fn activate_private_office(
    provider: &str,
    can_fallback: bool,
    cancel: &Arc<AtomicBool>,
    job_slot: &Arc<JobSlot>,
) -> ActivateOutcome {
    let Some(clsid) = clsid_for_progid(provider) else {
        return ActivateOutcome::fail(anyhow!("未安装本机办公软件 {provider}"), can_fallback);
    };
    let mutex = match SessionMutex::acquire(provider, cancel) {
        Ok(m) => m,
        Err(e) => return ActivateOutcome::Fatal(e),
    };
    let (prior, has_wps) = match snapshot_processes() {
        Ok(p) => p,
        Err(e) => return ActivateOutcome::Fatal(e),
    };
    if cancel.load(Ordering::Acquire) {
        return ActivateOutcome::Fatal(anyhow!(LOAD_CANCELLED_ERR));
    }
    // WPS is single-instance: if interactive `wps.exe`/`et.exe` is already running and a
    // fallback provider (Excel) is available for `.xls`, avoid poking the user's WPS session
    // (which stalls ~5s in CoCreateInstance only to be rejected as an interactive PID).
    if can_fallback && has_wps && provider.eq_ignore_ascii_case("Ket.Application") {
        return ActivateOutcome::RetryFallback(anyhow!("工作区已有交互式办公软件实例"));
    }
    let started = now_filetime();
    let mut raw: *mut c_void = std::ptr::null_mut();
    let hr = unsafe {
        CoCreateInstance(
            &clsid,
            std::ptr::null_mut(),
            CLSCTX_LOCAL_SERVER,
            &IID_IDISPATCH,
            &mut raw,
        )
    };
    if hr < 0 || raw.is_null() {
        return ActivateOutcome::fail(
            anyhow!("启动本机办公软件 {provider} 失败（0x{:08X}）", hr as u32),
            can_fallback,
        );
    }
    let app = ComObj::from_raw(raw.cast::<IDispatch>(), Some(Arc::clone(cancel)));
    verify_and_bind_private_office(
        provider,
        app,
        mutex,
        &prior,
        started,
        can_fallback,
        job_slot,
        &PROD_ACTIVATION_HOOKS,
    )
}

struct OwnedSession {
    provider: String,
    app: Option<ComObj>,
    blank: Option<ComObj>,
    book: Option<ComObj>,
    check: Option<ComObj>,
    proc_handle: HandleGuard,
    job_slot: Arc<JobSlot>,
    _mutex: SessionMutex,
}

impl OwnedSession {
    fn app(&self) -> &ComObj {
        self.app.as_ref().expect("COM application active")
    }
}

impl Drop for OwnedSession {
    fn drop(&mut self) {
        let check = self.check.take();
        let book = self.book.take();
        let blank = self.blank.take();
        let app = self.app.take();

        if !self.job_slot.is_terminated() {
            if let Some(c) = check {
                let _ = c.call_void("Close", vec![Var::bool(false)]);
                drop(c);
            }
            if let Some(b) = book {
                let _ = b.call_void("Close", vec![Var::bool(false)]);
                drop(b);
            }
            if let Some(b) = blank {
                let _ = b.call_void("Close", vec![Var::bool(false)]);
                drop(b);
            }
            if let Some(a) = app {
                let _ = a.call_void("Quit", Vec::new());
                drop(a);
            }
        } else {
            // Release local COM proxies before closing the Job handle even when already terminated.
            drop(check);
            drop(book);
            drop(blank);
            drop(app);
        }

        if !self.job_slot.is_terminated() && self.proc_handle.is_valid() {
            unsafe {
                let _ = WaitForSingleObject(self.proc_handle.as_raw(), GRACEFUL_EXIT_WAIT_MS);
            }
        }

        // Close Job handle AFTER Quit + Release + graceful wait so KILL_ON_JOB_CLOSE
        // only reaps genuinely lingering servers instead of hard-killing clean exits.
        self.job_slot.close();
    }
}

/// Collect structural sheet metadata with cached `Worksheet` DISPIDs (halving
/// cross-process COM RPCs on multi-sheet workbooks).
/// - `full_charts_and_shapes == false` (OPEN): checks O(1) counts & properties needed
///   by `verify_open_report`, skipping Shapes/PivotTables/SeriesCollection IPC.
/// - `full_charts_and_shapes == true` (SAVE): also checks Shapes, PivotTables, and
///   every ChartObject's ChartType + SeriesCollection formulas for `before == after`.
fn snapshot_workbook(
    book: &ComObj,
    project: bool,
    full_charts_and_shapes: bool,
    cancel: &AtomicBool,
) -> Result<Vec<SheetSnapshot>> {
    let worksheets = book.get_obj("Worksheets")?;
    let count = worksheets.get_i32("Count")?;
    ensure!(count >= 0, "工作表数量无效");
    let item_id = worksheets.dispid("Item")?;
    let mut out = Vec::with_capacity(count as usize);

    // Cache Worksheet member DISPIDs on the first sheet and reuse across all sheets.
    struct WsIds {
        code_name: Option<i32>,
        name: i32,
        visible: i32,
        protect: i32,
        autofilter: i32,
        comments: i32,
        hyperlinks: i32,
        shapes: Option<i32>,
        list_objects: i32,
        pivot_tables: Option<i32>,
        cells: i32,
        chart_objects: i32,
    }
    let mut ids: Option<WsIds> = None;

    for idx in 1..=count {
        if cancel.load(Ordering::Acquire) {
            bail!(LOAD_CANCELLED_ERR);
        }
        let sh = worksheets.invoke_id_obj(
            item_id,
            "Item",
            DISPATCH_PROPERTYGET | DISPATCH_METHOD,
            vec![Var::i32(idx)],
        )?;
        let ws = match &ids {
            Some(w) => w,
            None => {
                ids = Some(WsIds {
                    code_name: if project {
                        Some(sh.dispid("CodeName")?)
                    } else {
                        None
                    },
                    name: sh.dispid("Name")?,
                    visible: sh.dispid("Visible")?,
                    protect: sh.dispid("ProtectContents")?,
                    autofilter: sh.dispid("AutoFilterMode")?,
                    comments: sh.dispid("Comments")?,
                    hyperlinks: sh.dispid("Hyperlinks")?,
                    shapes: if full_charts_and_shapes {
                        Some(sh.dispid("Shapes")?)
                    } else {
                        None
                    },
                    list_objects: sh.dispid("ListObjects")?,
                    pivot_tables: if full_charts_and_shapes {
                        Some(sh.dispid("PivotTables")?)
                    } else {
                        None
                    },
                    cells: sh.dispid("Cells")?,
                    chart_objects: sh.dispid("ChartObjects")?,
                });
                ids.as_ref().unwrap()
            }
        };

        let code_name = match ws.code_name {
            Some(id) => sh
                .invoke_id(id, "CodeName", DISPATCH_PROPERTYGET, Vec::new())?
                .as_string()
                .context("COM 属性 CodeName 不是文本")?,
            None => String::new(),
        };
        let name = sh
            .invoke_id(ws.name, "Name", DISPATCH_PROPERTYGET, Vec::new())?
            .as_string()
            .context("COM 属性 Name 不是文本")?;
        let visible = sh
            .invoke_id(ws.visible, "Visible", DISPATCH_PROPERTYGET, Vec::new())?
            .as_i32()
            .context("COM 属性 Visible 不是整数")?;
        let protect = sh
            .invoke_id(
                ws.protect,
                "ProtectContents",
                DISPATCH_PROPERTYGET,
                Vec::new(),
            )?
            .as_bool()
            .context("COM 属性 ProtectContents 不是布尔值")?;
        let autofilter = sh
            .invoke_id(
                ws.autofilter,
                "AutoFilterMode",
                DISPATCH_PROPERTYGET,
                Vec::new(),
            )?
            .as_bool()
            .context("COM 属性 AutoFilterMode 不是布尔值")?;
        let comments_count = sh
            .invoke_id_obj(ws.comments, "Comments", DISPATCH_PROPERTYGET, Vec::new())?
            .get_i32("Count")?;
        let hyperlinks_count = sh
            .invoke_id_obj(
                ws.hyperlinks,
                "Hyperlinks",
                DISPATCH_PROPERTYGET,
                Vec::new(),
            )?
            .get_i32("Count")?;
        let shapes_count = match ws.shapes {
            Some(id) => sh
                .invoke_id_obj(id, "Shapes", DISPATCH_PROPERTYGET, Vec::new())?
                .get_i32("Count")?,
            None => 0,
        };
        let tables_count = sh
            .invoke_id_obj(
                ws.list_objects,
                "ListObjects",
                DISPATCH_PROPERTYGET,
                Vec::new(),
            )?
            .get_i32("Count")?;
        let pivots_count = match ws.pivot_tables {
            Some(id) => sh
                .invoke_id_obj(
                    id,
                    "PivotTables",
                    DISPATCH_METHOD | DISPATCH_PROPERTYGET,
                    Vec::new(),
                )?
                .get_i32("Count")?,
            None => 0,
        };
        let cf_count = sh
            .invoke_id_obj(ws.cells, "Cells", DISPATCH_PROPERTYGET, Vec::new())?
            .get_obj("FormatConditions")?
            .get_i32("Count")?;

        let chart_objs = sh.invoke_id_obj(
            ws.chart_objects,
            "ChartObjects",
            DISPATCH_METHOD | DISPATCH_PROPERTYGET,
            Vec::new(),
        )?;
        let charts_count = chart_objs.get_i32("Count")?;
        let mut charts = Vec::new();
        if full_charts_and_shapes && charts_count > 0 {
            charts.reserve(charts_count as usize);
            let co_item_id = chart_objs.dispid("Item")?;
            for ci in 1..=charts_count {
                let co = chart_objs.invoke_id_obj(
                    co_item_id,
                    "Item",
                    DISPATCH_METHOD | DISPATCH_PROPERTYGET,
                    vec![Var::i32(ci)],
                )?;
                let ch = co.get_obj("Chart")?;
                let kind = ch.get_i32("ChartType")?;
                let sc = ch.call_obj("SeriesCollection", Vec::new())?;
                let sc_count = sc.get_i32("Count")?;
                let mut series = Vec::with_capacity(sc_count.max(0) as usize);
                if sc_count > 0 {
                    let sc_item_id = sc.dispid("Item")?;
                    for si in 1..=sc_count {
                        let line = sc.invoke_id_obj(
                            sc_item_id,
                            "Item",
                            DISPATCH_METHOD | DISPATCH_PROPERTYGET,
                            vec![Var::i32(si)],
                        )?;
                        series.push(line.get_string("Formula")?);
                    }
                }
                charts.push((kind, series));
            }
        }

        out.push(SheetSnapshot {
            code_name,
            name,
            visible,
            protect,
            autofilter,
            comments_count,
            hyperlinks_count,
            shapes_count,
            tables_count,
            pivots_count,
            cf_count,
            charts_count,
            charts,
        });
    }
    Ok(out)
}

fn run_conversion_sta(
    req: ConvertRequest,
    cancel: Arc<AtomicBool>,
    job_slot: Arc<JobSlot>,
) -> Result<ConvertReport> {
    let _com = ComGuard::init_sta()?;
    let source_path = com_path(&req.source)?;
    let target_path = com_path(&req.target)?;
    let echo_path = req.echo.as_deref().map(com_path).transpose()?;

    let mut stage = "启动本机办公软件";
    let (provider, app, proc_handle, mutex) = match activate_private_office(
        &req.provider,
        req.fallback_provider.is_some(),
        &cancel,
        &job_slot,
    ) {
        ActivateOutcome::Owned {
            provider,
            app,
            proc_handle,
            _mutex,
        } => (provider, app, proc_handle, _mutex),
        ActivateOutcome::RetryFallback(first_err) => {
            if let Some(fb) = req.fallback_provider.as_deref() {
                match activate_private_office(fb, false, &cancel, &job_slot) {
                    ActivateOutcome::Owned {
                        provider,
                        app,
                        proc_handle,
                        _mutex,
                    } => (provider, app, proc_handle, _mutex),
                    ActivateOutcome::Fatal(e) | ActivateOutcome::RetryFallback(e) => {
                        return Err(e.context(format!("{stage} 失败（主提供方：{first_err}）")));
                    }
                }
            } else {
                return Err(first_err.context(format!("{stage} 失败")));
            }
        }
        ActivateOutcome::Fatal(e) => return Err(e.context(format!("{stage} 失败"))),
    };

    let mut session = OwnedSession {
        provider,
        app: Some(app),
        blank: None,
        book: None,
        check: None,
        proc_handle,
        job_slot,
        _mutex: mutex,
    };

    let body = (|| -> Result<ConvertReport> {
        session.app().put_bool("Visible", false)?;
        let _ = session.app().put_bool("ScreenUpdating", false);
        session.app().put_bool("DisplayAlerts", false)?;
        session.app().put_bool("EnableEvents", false)?;
        session.app().put_bool("AskToUpdateLinks", false)?;
        session.app().put_i32("AutomationSecurity", 3)?;
        ensure!(
            session.app().get_i32("AutomationSecurity")? == 3
                && !session.app().get_bool("EnableEvents")?,
            "无法禁用宏或事件"
        );

        let workbooks = session.app().get_obj("Workbooks")?;
        // The first workbook sets the application's calculation mode.
        session.blank = Some(workbooks.call_obj("Add", Vec::new())?);
        session.app().put_i32("Calculation", -4135)?; // xlCalculationManual
        session.app().put_bool("CalculateBeforeSave", false)?;

        if cancel.load(Ordering::Acquire) {
            bail!(LOAD_CANCELLED_ERR);
        }

        stage = "只读打开暂存副本";
        let book = workbooks.call_obj(
            "Open",
            vec![Var::bstr(&source_path)?, Var::i32(0), Var::bool(true)],
        )?;
        // Register immediately so OwnedSession::drop closes it even on early validation errors.
        session.book = Some(book);
        let book_ref = session.book.as_ref().unwrap();
        let has_vb = book_ref.get_bool("HasVBProject")?;
        let sheets_count = book_ref.get_obj("Sheets")?.get_i32("Count")?;
        let ws_count = book_ref.get_obj("Worksheets")?.get_i32("Count")?;
        ensure!(
            has_vb == req.project && sheets_count == ws_count,
            "需要纯工作表工作簿"
        );
        let conn_count = book_ref.get_obj("Connections")?.get_i32("Count")?;
        ensure!(conn_count == 0, "工作簿含数据连接");

        if cancel.load(Ordering::Acquire) {
            bail!(LOAD_CANCELLED_ERR);
        }

        stage = "读取工作表对象";
        let book_code_name = if req.project {
            book_ref.get_string("CodeName")?
        } else {
            String::new()
        };

        if !req.inherited_widths.is_empty() {
            let worksheets = book_ref.get_obj("Worksheets")?;
            for (sheet_name, range_addr) in &req.inherited_widths {
                let sh = worksheets.get_indexed_obj("Item", vec![Var::bstr(sheet_name)?])?;
                let cols = sh
                    .get_indexed_obj("Range", vec![Var::bstr(range_addr)?])?
                    .get_obj("EntireColumn")?;
                let hidden_is_false = cols.get("Hidden").ok().and_then(|v| v.as_bool())
                    == Some(false);
                let width_is_zero = cols
                    .get("ColumnWidth")
                    .ok()
                    .and_then(|v| v.as_f64())
                    == Some(0.0);
                if !hidden_is_false || width_is_zero {
                    cols.put_bool("Hidden", false)?;
                    let default_w = sh.get_f64("StandardWidth")?;
                    let cur_w = cols.get("ColumnWidth").ok().and_then(|v| v.as_f64());
                    if cur_w != Some(default_w) {
                        cols.put_f64("ColumnWidth", default_w)?;
                    }
                }
            }
        }

        let is_save = echo_path.is_some();
        let before = snapshot_workbook(book_ref, req.project, is_save, &cancel)?;

        if cancel.load(Ordering::Acquire) {
            bail!(LOAD_CANCELLED_ERR);
        }

        stage = "生成原生格式暂存件";
        // Only switch Calculation to Automatic on SAVE (`echo.is_some()`), where the
        // target legacy file stores the application's CALCMODE. On OPEN (`echo.is_none()`),
        // stay in xlCalculationManual to preserve cached values and avoid a slow recalc;
        // `xlsx_office::load` restores `wb.calc_manual` from the original BIFF8 stream.
        if echo_path.is_some() && !req.manual {
            session.app().put_i32("Calculation", -4105)?; // xlCalculationAutomatic
        }
        book_ref.call_void(
            "SaveAs",
            vec![
                Var::bstr(&target_path)?,
                Var::i32(req.output_format),
                Var::bstr(&req.password)?,
            ],
        )?;
        if let Some(b) = session.book.take() {
            b.call_void("Close", vec![Var::bool(false)])?;
        }

        if let Some(echo_str) = echo_path {
            if cancel.load(Ordering::Acquire) {
                bail!(LOAD_CANCELLED_ERR);
            }
            stage = "复开验证工作表与对象";
            let check = if !req.password.is_empty() {
                workbooks.call_obj(
                    "Open",
                    vec![
                        Var::bstr(&target_path)?,
                        Var::i32(0),
                        Var::bool(true),
                        Var::missing(),
                        Var::bstr(&req.password)?,
                    ],
                )?
            } else {
                workbooks.call_obj(
                    "Open",
                    vec![Var::bstr(&target_path)?, Var::i32(0), Var::bool(true)],
                )?
            };
            // Register immediately so OwnedSession::drop closes it even on early validation errors.
            session.check = Some(check);
            let check_ref = session.check.as_ref().unwrap();
            let check_vb = check_ref.get_bool("HasVBProject")?;
            let check_code = if req.project {
                check_ref.get_string("CodeName")?
            } else {
                String::new()
            };
            ensure!(
                check_vb == req.project && (!req.project || book_code_name == check_code),
                "VBA project identity changed"
            );
            let after = snapshot_workbook(check_ref, req.project, true, &cancel)?;
            ensure!(after == before, "工作表或对象属性改变");
            let actual_fmt = check_ref.get_i32("FileFormat")?;
            let fmt_ok = actual_fmt == req.output_format
                || (session.provider == "Ket.Application"
                    && matches!(req.output_format, 65521 | 65522)
                    && matches!(actual_fmt, 56 | 17));
            ensure!(fmt_ok, "文件格式不匹配");
            let echo_fmt = if req.project { 52 } else { 51 };
            check_ref.call_void(
                "SaveAs",
                vec![
                    Var::bstr(&echo_str)?,
                    Var::i32(echo_fmt),
                    Var::bstr("")?,
                ],
            )?;
        }

        Ok(ConvertReport {
            provider: session.provider.clone(),
            book_code_name,
            sheets: before,
        })
    })();

    drop(session);
    body.map_err(|e| {
        if crate::xlsx::is_load_cancelled_err(&e) {
            e
        } else {
            anyhow!("本机 Office 转换失败，原件保留。{stage} 失败（{e}）")
        }
    })
}

pub(crate) fn convert(req: ConvertRequest, control: Option<&LoadControl>) -> Result<ConvertReport> {
    if control.is_some_and(LoadControl::is_cancelled) {
        bail!(LOAD_CANCELLED_ERR);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let job_slot = Arc::new(JobSlot::new());
    let (tx, rx) = mpsc::channel();
    let cancel_bg = Arc::clone(&cancel);
    let job_bg = Arc::clone(&job_slot);

    let worker = std::thread::Builder::new()
        .name("cellan-office-com".into())
        .spawn(move || {
            let res = run_conversion_sta(req, cancel_bg, job_bg);
            let _ = tx.send(res);
        })
        .context("无法启动本机 Office 转换线程")?;

    let start = Instant::now();
    let timeout = Duration::from_secs(90);
    loop {
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(res) => {
                let _ = worker.join();
                return res;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                bail!("本机 Office 转换线程异常退出");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let cancelled = control.is_some_and(LoadControl::is_cancelled);
                if cancelled || start.elapsed() > timeout {
                    cancel.store(true, Ordering::Release);
                    job_slot.terminate();
                    // Give the worker a brief window to unwind after Job termination.
                    let _ = rx.recv_timeout(Duration::from_secs(3));
                    if cancelled {
                        bail!(LOAD_CANCELLED_ERR);
                    }
                    bail!("本机 Office 转换超时");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicU32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateEventW(
            attrs: *mut c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(event: *mut c_void) -> i32;
    }

    const E_FAIL: i32 = 0x8000_4005u32 as i32;
    const DISP_E_UNKNOWNNAME: i32 = 0x8002_0006u32 as i32;

    enum FakeInvokeAction {
        OkEmpty,
        OkI32(i32),
        OkI64(i64),
        OkDispatch(*mut IDispatch),
        Fail {
            hr: i32,
            with_excep_bstr: bool,
        },
    }

    struct FakeDispatchInner {
        label: &'static str,
        events: Arc<Mutex<Vec<String>>>,
        dispid_responses: VecDeque<Result<i32, i32>>,
        invoke_responses: VecDeque<FakeInvokeAction>,
        last_bstr_arg: Option<String>,
        dispid_calls: usize,
        invoke_calls: usize,
        saw_dirty_result: bool,
        saw_dirty_excep: bool,
        on_release: Option<Box<dyn FnOnce() + Send>>,
    }

    #[repr(C)]
    struct FakeDispatch {
        vtbl: *const IDispatchVtbl,
        refcount: AtomicU32,
        inner: Mutex<FakeDispatchInner>,
    }

    static FAKE_DISPATCH_VTBL: IDispatchVtbl = IDispatchVtbl {
        query_interface: fake_qi,
        add_ref: fake_add_ref,
        release: fake_release,
        get_type_info_count: fake_get_type_info_count,
        get_type_info: fake_get_type_info,
        get_ids_of_names: fake_get_ids_of_names,
        invoke: fake_invoke,
    };

    unsafe extern "system" fn fake_qi(
        _this: *mut IDispatch,
        _riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32 {
        if !ppv.is_null() {
            unsafe { *ppv = std::ptr::null_mut() };
        }
        0x8000_4002u32 as i32 // E_NOINTERFACE
    }

    unsafe extern "system" fn fake_add_ref(this: *mut IDispatch) -> u32 {
        let obj = unsafe { &*this.cast::<FakeDispatch>() };
        obj.refcount.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn fake_release(this: *mut IDispatch) -> u32 {
        let obj = unsafe { &*this.cast::<FakeDispatch>() };
        let prev = obj.refcount.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            let boxed = unsafe { Box::from_raw(this.cast::<FakeDispatch>()) };
            let mut inner = boxed.inner.lock().unwrap();
            inner
                .events
                .lock()
                .unwrap()
                .push(format!("{}:Release", inner.label));
            if let Some(cb) = inner.on_release.take() {
                drop(inner);
                cb();
            }
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn fake_get_type_info_count(
        _this: *mut IDispatch,
        pctinfo: *mut u32,
    ) -> i32 {
        if !pctinfo.is_null() {
            unsafe { *pctinfo = 0 };
        }
        0
    }

    unsafe extern "system" fn fake_get_type_info(
        _this: *mut IDispatch,
        _itinfo: u32,
        _lcid: u32,
        pptinfo: *mut *mut c_void,
    ) -> i32 {
        if !pptinfo.is_null() {
            unsafe { *pptinfo = std::ptr::null_mut() };
        }
        E_FAIL
    }

    unsafe extern "system" fn fake_get_ids_of_names(
        this: *mut IDispatch,
        _riid: *const Guid,
        rgsz_names: *const *const u16,
        c_names: u32,
        _lcid: u32,
        rgdispid: *mut i32,
    ) -> i32 {
        let obj = unsafe { &*this.cast::<FakeDispatch>() };
        let mut inner = obj.inner.lock().unwrap();
        inner.dispid_calls += 1;
        let name = if c_names > 0 && !rgsz_names.is_null() {
            let p = unsafe { *rgsz_names };
            if p.is_null() {
                String::new()
            } else {
                let mut len = 0usize;
                while unsafe { *p.add(len) } != 0 {
                    len += 1;
                }
                String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
            }
        } else {
            String::new()
        };
        if let Some(resp) = inner.dispid_responses.pop_front() {
            return match resp {
                Ok(id) => {
                    if !rgdispid.is_null() {
                        unsafe { *rgdispid = id };
                    }
                    0
                }
                Err(hr) => hr,
            };
        }
        let id = match name.as_str() {
            "Close" => 1,
            "Quit" => 2,
            "Hwnd" => 3,
            "Workbooks" => 4,
            "Count" => 5,
            _ => 99,
        };
        if !rgdispid.is_null() {
            unsafe { *rgdispid = id };
        }
        0
    }

    unsafe extern "system" fn fake_invoke(
        this: *mut IDispatch,
        dispid: i32,
        _riid: *const Guid,
        _lcid: u32,
        _flags: u16,
        params: *mut DispParams,
        result: *mut Variant,
        excep: *mut ExcepInfo,
        _arg_err: *mut u32,
    ) -> i32 {
        let obj = unsafe { &*this.cast::<FakeDispatch>() };
        let mut inner = obj.inner.lock().unwrap();
        inner.invoke_calls += 1;
        if !params.is_null() {
            let dp = unsafe { &*params };
            if dp.c_args > 0 && !dp.rgvarg.is_null() {
                let first = unsafe { &*dp.rgvarg };
                if first.vt == VT_BSTR {
                    let bstr = first.data[0] as usize as *const u16;
                    inner.last_bstr_arg = Some(unsafe { bstr_to_string(bstr) });
                }
            }
        }
        let method = match dispid {
            1 => "Close",
            2 => "Quit",
            3 => "Hwnd",
            4 => "Workbooks",
            5 => "Count",
            _ => "Invoke",
        };
        inner
            .events
            .lock()
            .unwrap()
            .push(format!("{}:{method}", inner.label));

        if let Some(action) = inner.invoke_responses.pop_front() {
            return match action {
                FakeInvokeAction::OkEmpty => 0,
                FakeInvokeAction::OkI32(v) => {
                    if !result.is_null() {
                        let r = unsafe { &mut *result };
                        if r.vt != VT_EMPTY {
                            inner.saw_dirty_result = true;
                        }
                        r.vt = VT_I4;
                        r.data[0] = (v as u32) as u64;
                    }
                    0
                }
                FakeInvokeAction::OkI64(v) => {
                    if !result.is_null() {
                        let r = unsafe { &mut *result };
                        if r.vt != VT_EMPTY {
                            inner.saw_dirty_result = true;
                        }
                        r.vt = VT_I8;
                        r.data[0] = v as u64;
                    }
                    0
                }
                FakeInvokeAction::OkDispatch(ptr) => {
                    if !result.is_null() {
                        let r = unsafe { &mut *result };
                        if r.vt != VT_EMPTY {
                            inner.saw_dirty_result = true;
                        }
                        r.vt = VT_DISPATCH;
                        r.data[0] = ptr as usize as u64;
                    }
                    0
                }
                FakeInvokeAction::Fail {
                    hr,
                    with_excep_bstr,
                } => {
                    if with_excep_bstr && !excep.is_null() {
                        let e = unsafe { &mut *excep };
                        if !e.bstr_description.is_null() {
                            inner.saw_dirty_excep = true;
                        }
                        let msg: Vec<u16> = "busy".encode_utf16().collect();
                        e.bstr_description =
                            unsafe { SysAllocStringLen(msg.as_ptr(), msg.len() as u32) };
                    }
                    hr
                }
            };
        }
        0
    }

    fn make_fake_dispatch_raw(
        label: &'static str,
        events: Arc<Mutex<Vec<String>>>,
        dispid_responses: Vec<Result<i32, i32>>,
        invoke_responses: Vec<FakeInvokeAction>,
        on_release: Option<Box<dyn FnOnce() + Send>>,
    ) -> *mut IDispatch {
        let obj = Box::new(FakeDispatch {
            vtbl: &FAKE_DISPATCH_VTBL,
            refcount: AtomicU32::new(1),
            inner: Mutex::new(FakeDispatchInner {
                label,
                events,
                dispid_responses: dispid_responses.into(),
                invoke_responses: invoke_responses.into(),
                last_bstr_arg: None,
                dispid_calls: 0,
                invoke_calls: 0,
                saw_dirty_result: false,
                saw_dirty_excep: false,
                on_release,
            }),
        });
        Box::into_raw(obj).cast::<IDispatch>()
    }

    fn make_fake_com_obj(
        label: &'static str,
        events: Arc<Mutex<Vec<String>>>,
        dispid_responses: Vec<Result<i32, i32>>,
        invoke_responses: Vec<FakeInvokeAction>,
        cancel: Option<Arc<AtomicBool>>,
        on_release: Option<Box<dyn FnOnce() + Send>>,
    ) -> ComObj {
        let raw =
            make_fake_dispatch_raw(label, events, dispid_responses, invoke_responses, on_release);
        ComObj::from_raw(raw, cancel)
    }

    #[test]
    fn win32_abi_layouts_match_x64_windows() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<Variant>(), 24);
            assert_eq!(std::mem::align_of::<Variant>(), 8);
            assert_eq!(std::mem::size_of::<Guid>(), 16);
            assert_eq!(std::mem::size_of::<DispParams>(), 24);
            assert_eq!(std::mem::size_of::<ExcepInfo>(), 64);
            assert_eq!(std::mem::size_of::<ProcessEntry32W>(), 568);
            assert_eq!(std::mem::size_of::<JobObjectExtendedLimitInformation>(), 144);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(std::mem::size_of::<Variant>(), 16);
            assert_eq!(std::mem::align_of::<Variant>(), 8);
            assert_eq!(std::mem::size_of::<Guid>(), 16);
            assert_eq!(std::mem::size_of::<DispParams>(), 16);
            assert_eq!(std::mem::size_of::<ExcepInfo>(), 32);
            assert_eq!(std::mem::size_of::<ProcessEntry32W>(), 556);
            assert_eq!(std::mem::size_of::<JobObjectExtendedLimitInformation>(), 112);
        }
    }

    #[test]
    fn variant_roundtrip_and_com_path_normalization() {
        assert_eq!(Var::i32(-4135).as_i32(), Some(-4135));
        assert_eq!(Var::f64(12.5).as_f64(), Some(12.5));
        assert_eq!(Var::bool(true).as_bool(), Some(true));
        assert_eq!(Var::bool(false).as_bool(), Some(false));
        let s = Var::bstr("报表-2026年.xls").unwrap();
        assert_eq!(s.as_string().as_deref(), Some("报表-2026年.xls"));

        let pids = snapshot_pids().unwrap();
        assert!(pids.contains(&std::process::id()));
    }

    #[test]
    fn var_as_bool_masks_16bit_and_32bit_dirty_upper_union_bytes() {
        let make_raw = |vt: u16, word: u64| {
            let mut v = Var::empty();
            v.0.vt = vt;
            v.0.data[0] = word;
            v
        };

        // 16-bit variants must ignore dirty bits 16..63.
        for vt in [VT_BOOL, VT_I2, VT_UI2] {
            assert_eq!(
                make_raw(vt, 0xDEAD_BEEF_FFFF_0000).as_bool(),
                Some(false),
                "vt={vt} with low 16 bits zero must decode as false despite dirty upper bytes"
            );
            assert_eq!(
                make_raw(vt, 0xDEAD_BEEF_0000_0001).as_bool(),
                Some(true),
                "vt={vt} with non-zero low 16 bits must decode as true"
            );
            assert_eq!(
                make_raw(vt, 0x0000_0000_0000_FFFF).as_bool(),
                Some(true),
                "vt={vt} with 0xFFFF must decode as true"
            );
        }

        // 32-bit variants must ignore dirty bits 32..63.
        for vt in [VT_I4, VT_INT, VT_UI4, VT_UINT] {
            assert_eq!(
                make_raw(vt, 0xDEAD_BEEF_0000_0000).as_bool(),
                Some(false),
                "vt={vt} with low 32 bits zero must decode as false despite dirty upper bytes"
            );
            assert_eq!(
                make_raw(vt, 0x0000_0000_0001_0000).as_bool(),
                Some(true),
                "vt={vt} with non-zero low 32 bits must decode as true"
            );
        }

        // 64-bit variants inspect all 64 bits.
        for vt in [VT_I8, VT_UI8] {
            assert_eq!(make_raw(vt, 0).as_bool(), Some(false));
            assert_eq!(make_raw(vt, 1u64 << 40).as_bool(), Some(true));
        }
    }

    #[test]
    fn snapshot_processes_errors_on_first_or_next_failure_and_detects_wps() {
        // Process32FirstW == 0 must return Err instead of silently succeeding with empty PIDs.
        let err = collect_process_snapshot(
            |_| Err(std::io::Error::from_raw_os_error(6)),
            |_| Ok(false),
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("无法枚举进程列表"),
            "unexpected error: {err:#}"
        );

        // Unexpected Process32NextW error must also propagate as Err.
        let err = collect_process_snapshot(
            |entry| {
                entry.th32_process_id = 100;
                Ok(())
            },
            |_| Err(std::io::Error::from_raw_os_error(5)),
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("无法枚举进程列表"),
            "unexpected error: {err:#}"
        );

        // Normal enumeration populates PIDs and detects ET.EXE / WPS.EXE case-insensitively.
        let idx = std::cell::Cell::new(0usize);
        let rows: &[(u32, &str)] = &[(101, "explorer.exe"), (202, "ET.EXE")];
        let (pids, has_wps) = collect_process_snapshot(
            |entry| {
                let i = idx.get();
                let (pid, name) = rows[i];
                idx.set(i + 1);
                entry.th32_process_id = pid;
                entry.sz_exe_file.fill(0);
                for (dst, u) in entry.sz_exe_file.iter_mut().zip(name.encode_utf16()) {
                    *dst = u;
                }
                Ok(())
            },
            |entry| {
                let i = idx.get();
                if i >= rows.len() {
                    return Ok(false);
                }
                let (pid, name) = rows[i];
                idx.set(i + 1);
                entry.th32_process_id = pid;
                entry.sz_exe_file.fill(0);
                for (dst, u) in entry.sz_exe_file.iter_mut().zip(name.encode_utf16()) {
                    *dst = u;
                }
                Ok(true)
            },
        )
        .unwrap();
        assert!(pids.contains(&101) && pids.contains(&202));
        assert!(has_wps);
    }

    #[test]
    fn transient_rpc_retry_backoff_cancellation_and_com_obj_reinvocation() {
        // 1) Bounded exponential backoff sequence without real sleeping.
        let mut sleeps = Vec::new();
        let mut calls = 0usize;
        let (hr, ()) = retry_transient_com_with(
            None,
            Duration::from_millis(50),
            Duration::from_millis(200),
            Duration::from_secs(3),
            5,
            |d, _| {
                sleeps.push(d);
                Ok(())
            },
            || {
                calls += 1;
                (RPC_E_CALL_REJECTED, ())
            },
        )
        .unwrap();
        assert_eq!(hr, RPC_E_CALL_REJECTED);
        assert_eq!(calls, 5);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_millis(50),
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(200),
            ]
        );

        // 2) Non-transient error fails immediately on attempt 1 with zero sleeps.
        let mut non_transient_sleeps = 0usize;
        let mut non_transient_calls = 0usize;
        let (hr, ()) = retry_transient_com_with(
            None,
            Duration::from_millis(50),
            Duration::from_millis(200),
            Duration::from_secs(3),
            5,
            |_, _| {
                non_transient_sleeps += 1;
                Ok(())
            },
            || {
                non_transient_calls += 1;
                (DISP_E_UNKNOWNNAME, ())
            },
        )
        .unwrap();
        assert_eq!(hr, DISP_E_UNKNOWNNAME);
        assert_eq!(non_transient_calls, 1);
        assert_eq!(non_transient_sleeps, 0);

        // 3) Cancellation aborts retry immediately with LOAD_CANCELLED_ERR.
        let cancel = AtomicBool::new(true);
        let err = retry_transient_com_with(
            Some(&cancel),
            Duration::from_millis(50),
            Duration::from_millis(200),
            Duration::from_secs(3),
            5,
            |_, _| unreachable!("cancelled retry must not sleep"),
            || (RPC_E_SERVERCALL_RETRYLATER, ()),
        )
        .unwrap_err();
        assert!(crate::xlsx::is_load_cancelled_err(&err));

        // 4) Real ComObj::dispid and ComObj::invoke_id retry on transient STA errors,
        //    keep input args intact, and reinitialize Var / ExcepInfo on each attempt.
        let events = Arc::new(Mutex::new(Vec::new()));
        let obj = make_fake_com_obj(
            "retry",
            Arc::clone(&events),
            vec![
                Err(RPC_E_CALL_REJECTED),
                Err(RPC_E_SERVERCALL_RETRYLATER),
                Ok(77),
            ],
            vec![
                FakeInvokeAction::Fail {
                    hr: RPC_E_CALL_REJECTED,
                    with_excep_bstr: true,
                },
                FakeInvokeAction::Fail {
                    hr: RPC_E_SERVERCALL_RETRYLATER,
                    with_excep_bstr: true,
                },
                FakeInvokeAction::OkI32(42),
            ],
            Some(Arc::new(AtomicBool::new(false))),
            None,
        );
        let id = obj.dispid("Count").unwrap();
        assert_eq!(id, 77);
        let val = obj
            .invoke_id(
                id,
                "Count",
                DISPATCH_METHOD,
                vec![Var::bstr("payload-arg").unwrap()],
            )
            .unwrap();
        assert_eq!(val.as_i32(), Some(42));
        {
            let raw_fake = unsafe { &*obj.ptr.cast::<FakeDispatch>() };
            let inner = raw_fake.inner.lock().unwrap();
            assert_eq!(inner.dispid_calls, 3);
            assert_eq!(inner.invoke_calls, 3);
            assert_eq!(inner.last_bstr_arg.as_deref(), Some("payload-arg"));
            assert!(
                !inner.saw_dirty_result,
                "result Variant must be freshly initialized on each retry attempt"
            );
            assert!(
                !inner.saw_dirty_excep,
                "ExcepInfo must be freshly zeroed on each retry attempt"
            );
        }

        // 5) Cancelled ComObj::invoke_id aborts immediately without sleeping.
        let cancelled = Arc::new(AtomicBool::new(true));
        let obj_cancel = make_fake_com_obj(
            "cancel",
            Arc::clone(&events),
            vec![],
            vec![FakeInvokeAction::Fail {
                hr: RPC_E_CALL_REJECTED,
                with_excep_bstr: false,
            }],
            Some(cancelled),
            None,
        );
        let t0 = Instant::now();
        let res = obj_cancel.invoke_id(5, "Count", DISPATCH_PROPERTYGET, Vec::new());
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert!(crate::xlsx::is_load_cancelled_err(&res.err().unwrap()));
    }

    #[test]
    fn activate_private_office_routes_errors_to_fallback_and_preserves_cancel_fatal() {
        fn fake_window_pid(_hwnd: isize) -> u32 {
            4242
        }
        fn fake_open_event_process(_pid: u32) -> *mut c_void {
            unsafe { CreateEventW(std::ptr::null_mut(), 1, 1, std::ptr::null()) }
        }
        fn fake_times_ok(_h: *mut c_void) -> Option<u64> {
            Some(1_000_000_000)
        }
        fn fake_times_fail(_h: *mut c_void) -> Option<u64> {
            None
        }
        fn fake_bind_fail(_h: *mut c_void) -> Result<isize> {
            bail!("Office Job unavailable")
        }
        fn fake_bind_real_job(_h: *mut c_void) -> Result<isize> {
            let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            ensure!(!job.is_null(), "CreateJobObjectW failed");
            Ok(job as isize)
        }

        let prior = HashSet::new();
        let started = 1_000_000_000u64;
        let events = Arc::new(Mutex::new(Vec::new()));

        // Case 1: Hwnd error honors can_fallback, except LOAD_CANCELLED_ERR stays Fatal.
        for can_fallback in [true, false] {
            let app = make_fake_com_obj(
                "hwnd_err",
                Arc::clone(&events),
                vec![],
                vec![FakeInvokeAction::Fail {
                    hr: E_FAIL,
                    with_excep_bstr: false,
                }],
                None,
                None,
            );
            let hooks = ActivationHooks {
                window_pid: fake_window_pid,
                open_process: fake_open_event_process,
                process_creation_time: fake_times_ok,
                bind_job: fake_bind_real_job,
            };
            let out = verify_and_bind_private_office(
                "Ket.Application",
                app,
                SessionMutex(0),
                &prior,
                started,
                can_fallback,
                &Arc::new(JobSlot::new()),
                &hooks,
            );
            assert!(
                matches!(
                    (&out, can_fallback),
                    (ActivateOutcome::RetryFallback(_), true) | (ActivateOutcome::Fatal(_), false)
                ),
                "Hwnd error must route via can_fallback={can_fallback}"
            );
        }
        {
            let cancelled = Arc::new(AtomicBool::new(true));
            let app = make_fake_com_obj(
                "hwnd_cancel",
                Arc::clone(&events),
                vec![],
                vec![FakeInvokeAction::Fail {
                    hr: RPC_E_CALL_REJECTED,
                    with_excep_bstr: false,
                }],
                Some(cancelled),
                None,
            );
            let hooks = ActivationHooks {
                window_pid: fake_window_pid,
                open_process: fake_open_event_process,
                process_creation_time: fake_times_ok,
                bind_job: fake_bind_real_job,
            };
            let out = verify_and_bind_private_office(
                "Ket.Application",
                app,
                SessionMutex(0),
                &prior,
                started,
                true,
                &Arc::new(JobSlot::new()),
                &hooks,
            );
            match out {
                ActivateOutcome::Fatal(e) => assert!(crate::xlsx::is_load_cancelled_err(&e)),
                _ => panic!("cancelled Hwnd lookup must remain Fatal even when can_fallback=true"),
            }
        }

        // Case 2: GetProcessTimes failure honors can_fallback.
        for can_fallback in [true, false] {
            let app = make_fake_com_obj(
                "times_err",
                Arc::clone(&events),
                vec![],
                vec![FakeInvokeAction::OkI64(1234)],
                None,
                None,
            );
            let hooks = ActivationHooks {
                window_pid: fake_window_pid,
                open_process: fake_open_event_process,
                process_creation_time: fake_times_fail,
                bind_job: fake_bind_real_job,
            };
            let out = verify_and_bind_private_office(
                "Ket.Application",
                app,
                SessionMutex(0),
                &prior,
                started,
                can_fallback,
                &Arc::new(JobSlot::new()),
                &hooks,
            );
            assert!(
                matches!(
                    (&out, can_fallback),
                    (ActivateOutcome::RetryFallback(_), true) | (ActivateOutcome::Fatal(_), false)
                ),
                "GetProcessTimes error must route via can_fallback={can_fallback}"
            );
        }

        // Case 3: Workbooks.Count failure honors can_fallback.
        for can_fallback in [true, false] {
            let wb_raw = make_fake_dispatch_raw(
                "wb_err",
                Arc::clone(&events),
                vec![],
                vec![FakeInvokeAction::Fail {
                    hr: E_FAIL,
                    with_excep_bstr: false,
                }],
                None,
            );
            let app = make_fake_com_obj(
                "app_wb_err",
                Arc::clone(&events),
                vec![],
                vec![
                    FakeInvokeAction::OkI64(1234),
                    FakeInvokeAction::OkDispatch(wb_raw),
                ],
                None,
                None,
            );
            let hooks = ActivationHooks {
                window_pid: fake_window_pid,
                open_process: fake_open_event_process,
                process_creation_time: fake_times_ok,
                bind_job: fake_bind_real_job,
            };
            let out = verify_and_bind_private_office(
                "Ket.Application",
                app,
                SessionMutex(0),
                &prior,
                started,
                can_fallback,
                &Arc::new(JobSlot::new()),
                &hooks,
            );
            assert!(
                matches!(
                    (&out, can_fallback),
                    (ActivateOutcome::RetryFallback(_), true) | (ActivateOutcome::Fatal(_), false)
                ),
                "Workbooks.Count error must route via can_fallback={can_fallback}"
            );
        }

        // Case 4: bind_job_object failure calls Quit() + Release() and honors can_fallback.
        for can_fallback in [true, false] {
            let bind_events = Arc::new(Mutex::new(Vec::new()));
            let wb_raw = make_fake_dispatch_raw(
                "wb_ok",
                Arc::clone(&bind_events),
                vec![],
                vec![FakeInvokeAction::OkI32(0)],
                None,
            );
            let app = make_fake_com_obj(
                "app_bind_err",
                Arc::clone(&bind_events),
                vec![],
                vec![
                    FakeInvokeAction::OkI64(1234),
                    FakeInvokeAction::OkDispatch(wb_raw),
                    FakeInvokeAction::OkEmpty, // Quit
                ],
                None,
                None,
            );
            let hooks = ActivationHooks {
                window_pid: fake_window_pid,
                open_process: fake_open_event_process,
                process_creation_time: fake_times_ok,
                bind_job: fake_bind_fail,
            };
            let out = verify_and_bind_private_office(
                "Ket.Application",
                app,
                SessionMutex(0),
                &prior,
                started,
                can_fallback,
                &Arc::new(JobSlot::new()),
                &hooks,
            );
            assert!(
                matches!(
                    (&out, can_fallback),
                    (ActivateOutcome::RetryFallback(_), true) | (ActivateOutcome::Fatal(_), false)
                ),
                "bind_job error must route via can_fallback={can_fallback}"
            );
            let log = bind_events.lock().unwrap();
            let quit_pos = log.iter().position(|e| e == "app_bind_err:Quit");
            let rel_pos = log.iter().position(|e| e == "app_bind_err:Release");
            assert!(
                quit_pos.is_some() && rel_pos.is_some() && quit_pos < rel_pos,
                "bind_job failure must Quit then Release app: {log:?}"
            );
        }

        // Case 5: job_slot.install failure (pre-cancelled) stays Fatal even with can_fallback=true.
        {
            let job_slot = Arc::new(JobSlot::new());
            job_slot.terminate();
            let wb_raw = make_fake_dispatch_raw(
                "wb_cancel",
                Arc::clone(&events),
                vec![],
                vec![FakeInvokeAction::OkI32(0)],
                None,
            );
            let app = make_fake_com_obj(
                "app_install_cancel",
                Arc::clone(&events),
                vec![],
                vec![
                    FakeInvokeAction::OkI64(1234),
                    FakeInvokeAction::OkDispatch(wb_raw),
                ],
                None,
                None,
            );
            let hooks = ActivationHooks {
                window_pid: fake_window_pid,
                open_process: fake_open_event_process,
                process_creation_time: fake_times_ok,
                bind_job: fake_bind_real_job,
            };
            let out = verify_and_bind_private_office(
                "Ket.Application",
                app,
                SessionMutex(0),
                &prior,
                started,
                true,
                &job_slot,
                &hooks,
            );
            match out {
                ActivateOutcome::Fatal(e) => assert!(crate::xlsx::is_load_cancelled_err(&e)),
                _ => panic!("job_slot.install cancellation must remain Fatal"),
            }
        }
    }

    #[test]
    fn owned_session_drop_releases_app_and_waits_before_closing_job_slot() {
        // 1) Graceful drop: Close check/book/blank -> Quit app -> Release app (while Job is
        //    STILL OPEN!) -> wait on proc_handle -> close Job.
        let events = Arc::new(Mutex::new(Vec::new()));
        let job_slot = Arc::new(JobSlot::new());
        let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        assert!(!job.is_null());
        assert!(job_slot.install(job as isize));
        assert!(!job_slot.is_terminated());
        assert!(job_slot.is_open());

        let exit_event = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        assert!(!exit_event.is_null());
        let exit_event_raw = exit_event as isize;
        let job_for_cb = Arc::clone(&job_slot);
        let events_for_cb = Arc::clone(&events);
        let job_open_at_release = Arc::new(AtomicBool::new(false));
        let job_open_for_cb = Arc::clone(&job_open_at_release);

        let session = OwnedSession {
            provider: "Excel.Application".to_owned(),
            check: Some(make_fake_com_obj(
                "check",
                Arc::clone(&events),
                vec![],
                vec![FakeInvokeAction::OkEmpty],
                None,
                None,
            )),
            book: Some(make_fake_com_obj(
                "book",
                Arc::clone(&events),
                vec![],
                vec![FakeInvokeAction::OkEmpty],
                None,
                None,
            )),
            blank: Some(make_fake_com_obj(
                "blank",
                Arc::clone(&events),
                vec![],
                vec![FakeInvokeAction::OkEmpty],
                None,
                None,
            )),
            app: Some(make_fake_com_obj(
                "app",
                Arc::clone(&events),
                vec![],
                vec![FakeInvokeAction::OkEmpty],
                None,
                Some(Box::new(move || {
                    let still_open = job_for_cb.is_open();
                    job_open_for_cb.store(still_open, Ordering::Release);
                    if still_open {
                        events_for_cb
                            .lock()
                            .unwrap()
                            .push("job_still_open_at_app_release".to_owned());
                    }
                    // Simulate Excel exiting cleanly right after receiving final Release().
                    unsafe {
                        let _ = SetEvent(exit_event_raw as *mut c_void);
                    }
                })),
            )),
            proc_handle: HandleGuard(exit_event_raw),
            job_slot: Arc::clone(&job_slot),
            _mutex: SessionMutex(0),
        };

        let t0 = Instant::now();
        drop(session);
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "graceful drop should wake immediately once proc_handle signals"
        );
        assert!(
            job_open_at_release.load(Ordering::Acquire),
            "Job handle must STILL be open when app IDispatch::Release runs"
        );
        assert!(
            !job_slot.is_open(),
            "Job handle must be closed after OwnedSession::drop completes"
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "check:Close",
                "check:Release",
                "book:Close",
                "book:Release",
                "blank:Close",
                "blank:Release",
                "app:Quit",
                "app:Release",
                "job_still_open_at_app_release",
            ]
        );

        // 2) Terminated job: skips Close/Quit RPCs and skips 2s graceful wait,
        //    still releases COM proxies and closes Job handle promptly.
        let term_events = Arc::new(Mutex::new(Vec::new()));
        let term_job_slot = Arc::new(JobSlot::new());
        let term_job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        assert!(!term_job.is_null());
        assert!(term_job_slot.install(term_job as isize));
        term_job_slot.terminate();
        assert!(term_job_slot.is_terminated());

        // Unsignaled event: if OwnedSession::drop waited 2000ms, elapsed would exceed 1500ms.
        let unsignaled = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        assert!(!unsignaled.is_null());
        let term_session = OwnedSession {
            provider: "Excel.Application".to_owned(),
            check: Some(make_fake_com_obj(
                "check",
                Arc::clone(&term_events),
                vec![],
                vec![],
                None,
                None,
            )),
            book: Some(make_fake_com_obj(
                "book",
                Arc::clone(&term_events),
                vec![],
                vec![],
                None,
                None,
            )),
            blank: None,
            app: Some(make_fake_com_obj(
                "app",
                Arc::clone(&term_events),
                vec![],
                vec![],
                None,
                None,
            )),
            proc_handle: HandleGuard(unsignaled as isize),
            job_slot: Arc::clone(&term_job_slot),
            _mutex: SessionMutex(0),
        };

        let t1 = Instant::now();
        drop(term_session);
        assert!(
            t1.elapsed() < Duration::from_millis(500),
            "terminated session must NOT block waiting for graceful exit"
        );
        assert!(!term_job_slot.is_open());
        assert_eq!(
            *term_events.lock().unwrap(),
            vec!["check:Release", "book:Release", "app:Release"]
        );
    }
}
