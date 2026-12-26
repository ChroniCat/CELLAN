use super::{DialogSelection, DriverSettings, NativePrintOptions, win_gdi};
use anyhow::{Context, Result, ensure};
use std::{mem::size_of, ptr};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HGLOBAL},
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
    },
    UI::{Controls::Dialogs::*, Input::KeyboardAndMouse::GetActiveWindow},
};

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

struct Dialog(PRINTDLGEXW);
impl Drop for Dialog {
    fn drop(&mut self) {
        // PrintDlgEx may replace either input handle when the chosen driver changes.
        unsafe {
            GlobalFree(self.0.hDevMode);
            GlobalFree(self.0.hDevNames);
        }
    }
}

fn movable(bytes: &[u8]) -> Result<HGLOBAL> {
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
        ensure!(!handle.is_null(), "系统打印对话框内存不足");
        let dst = GlobalLock(handle);
        if dst.is_null() {
            GlobalFree(handle);
            anyhow::bail!("无法准备系统打印对话框");
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), dst.cast(), bytes.len());
        GlobalUnlock(handle);
        Ok(handle)
    }
}

fn bytes_from_global(handle: HGLOBAL) -> Result<Vec<u8>> {
    ensure!(!handle.is_null(), "系统没有返回打印机信息");
    unsafe {
        let len = GlobalSize(handle);
        let address = GlobalLock(handle);
        ensure!(!address.is_null(), "读取打印机设置失败");
        let bytes = std::slice::from_raw_parts(address.cast::<u8>(), len).to_vec();
        GlobalUnlock(handle);
        Ok(bytes)
    }
}

fn printer_names(name: &str) -> Result<Vec<u8>> {
    // DEVNAMES offsets count UTF-16 units from the beginning of its four WORD header.
    let mut words = vec![4, 0, 0, 0];
    words.extend(win_gdi::to_wide("WINSPOOL"));
    words[1] = words.len().try_into()?;
    words.extend(win_gdi::to_wide(name));
    words[2] = words.len().try_into()?;
    words.push(0);
    Ok(words.into_iter().flat_map(u16::to_le_bytes).collect())
}

fn device_name(bytes: &[u8]) -> Result<String> {
    ensure!(bytes.len() >= 8, "驱动返回了无效的打印机名称");
    let start = usize::from(u16::from_le_bytes([bytes[2], bytes[3]])) * 2;
    ensure!(start >= 8 && start < bytes.len(), "打印机名称位置无效");
    let words: Vec<_> = bytes[start..]
        .chunks_exact(2)
        .map(|p| u16::from_le_bytes([p[0], p[1]]))
        .collect();
    let end = words
        .iter()
        .position(|&w| w == 0)
        .context("打印机名称没有结束符")?;
    ensure!(end > 0, "驱动没有返回打印机名称");
    Ok(String::from_utf16(&words[..end])?)
}

/// Asks the driver for the settings the dialog starts with. The driver may wait for a printer that
/// does not answer, so this belongs on a worker. `None` lets the dialog use its own defaults.
pub fn prepare_print_dialog(opts: &NativePrintOptions, media: (u16, bool)) -> Option<Vec<u8>> {
    if opts.printer.is_empty() {
        return None;
    }
    // Allow the user to select another queue even if the previous driver is offline.
    win_gdi::build_devmode(&opts.printer, Some(media), opts)
        .or_else(|_| win_gdi::build_devmode(&opts.printer, None, opts))
        .ok()
}

/// Whether a window of this thread is in front, so that the dialog has an owner.
pub fn can_open_dialog() -> bool {
    !unsafe { GetActiveWindow() }.is_null()
}

/// Shows the dialog on the calling thread with settings from [`prepare_print_dialog`].
pub fn system_print_dialog(
    opts: &NativePrintOptions,
    prepared: Option<&[u8]>,
) -> Result<Option<DialogSelection>> {
    let owner = unsafe { GetActiveWindow() };
    ensure!(!owner.is_null(), "请先激活 CELLAN 窗口");
    let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    ensure!(hr >= 0, "系统打印对话框初始化失败（HRESULT 0x{hr:08X}）");
    let _apartment = Apartment;
    let mut dialog = Dialog(PRINTDLGEXW {
        lStructSize: size_of::<PRINTDLGEXW>() as u32,
        hwndOwner: owner,
        Flags: PD_NOPAGENUMS
            | PD_NOSELECTION
            | PD_NOCURRENTPAGE
            | PD_HIDEPRINTTOFILE
            | PD_USEDEVMODECOPIESANDCOLLATE
            | PD_EXCLUSIONFLAGS,
        ExclusionFlags: win_gdi::DM_COPIES | win_gdi::DM_COLLATE,
        nStartPage: START_PAGE_GENERAL,
        nCopies: u32::from(opts.copies),
        ..Default::default()
    });
    if !opts.printer.is_empty() {
        dialog.0.hDevNames = movable(&printer_names(&opts.printer)?)?;
        if let Some(mode) = prepared {
            dialog.0.hDevMode = movable(mode)?;
        }
    }
    let hr = {
        let _wait = crate::slow_frame::Wait::NativeDialog.begin();
        unsafe { PrintDlgExW(&mut dialog.0) }
    };
    ensure!(hr >= 0, "无法显示系统打印对话框（HRESULT 0x{hr:08X}）");
    if dialog.0.dwResultAction == PD_RESULT_CANCEL {
        return Ok(None);
    }
    ensure!(
        matches!(dialog.0.dwResultAction, PD_RESULT_PRINT | PD_RESULT_APPLY),
        "未知打印对话框操作"
    );
    let printer = device_name(&bytes_from_global(dialog.0.hDevNames)?)?;
    let mut bytes = bytes_from_global(dialog.0.hDevMode)?;
    let header = win_gdi::mode_header(&bytes)?;
    bytes.truncate(usize::from(header.dm_size) + usize::from(header.dm_driver_extra));
    Ok(Some(DialogSelection {
        settings: DriverSettings { printer, bytes },
        print: dialog.0.dwResultAction == PD_RESULT_PRINT,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devnames_roundtrips_full_queue_name_and_rejects_invalid_offsets() {
        let name = r"\\会计部\中文打印机 012345678901234567890123456789";
        let mut encoded = printer_names(name).unwrap();
        assert_eq!(device_name(&encoded).unwrap(), name);
        encoded[2..4].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(device_name(&encoded).is_err());
    }

    #[test]
    #[ignore = "requires Windows interactive services; exercises the modal dialog on a private desktop"]
    fn system_dialog_cancels_without_submitting_a_job() {
        use windows_sys::Win32::{
            Foundation::HWND,
            System::StationsAndDesktops::*,
            UI::{Input::KeyboardAndMouse::SetActiveWindow, WindowsAndMessaging::*},
        };
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThreadId() -> u32;
        }
        unsafe extern "system" fn cancel_owned_dialog(hwnd: HWND, owner: isize) -> i32 {
            unsafe {
                if GetWindow(hwnd, GW_OWNER) as isize == owner
                    && !GetDlgItem(hwnd, IDCANCEL).is_null()
                {
                    PostMessageW(hwnd, WM_COMMAND, IDCANCEL as usize, 0);
                }
            }
            1
        }
        let _env = crate::test_env::TestEnv::new("print-dialog-cancel");
        let name = win_gdi::to_wide(&format!("CellanPrinterTest{}", std::process::id()));
        let opts = NativePrintOptions {
            printer: "Microsoft Print to PDF".into(),
            ..Default::default()
        };
        unsafe {
            let tid = GetCurrentThreadId();
            let original = GetThreadDesktop(tid);
            let desktop = CreateDesktopW(
                name.as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                0x0200_0000,
                ptr::null(),
            );
            assert!(!desktop.is_null());
            assert_ne!(SetThreadDesktop(desktop), 0);
            let class = win_gdi::to_wide("STATIC");
            let owner = CreateWindowExW(
                0,
                class.as_ptr(),
                name.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                320,
                200,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            );
            assert!(!owner.is_null());
            ShowWindow(owner, SW_SHOW);
            SetActiveWindow(owner);
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = stop.clone();
            let desk = desktop as usize;
            let owner_id = owner as isize;
            let closer = std::thread::spawn(move || {
                assert_ne!(SetThreadDesktop(desk as _), 0);
                while !flag.load(std::sync::atomic::Ordering::Acquire) {
                    EnumThreadWindows(tid, Some(cancel_owned_dialog), owner_id);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            });
            let answer = super::system_print_dialog(
                &opts,
                super::prepare_print_dialog(&opts, (9, false)).as_deref(),
            );
            stop.store(true, std::sync::atomic::Ordering::Release);
            closer.join().unwrap();
            DestroyWindow(owner);
            SetThreadDesktop(original);
            CloseDesktop(desktop);
            assert!(answer.unwrap().is_none());
        }
    }
}
