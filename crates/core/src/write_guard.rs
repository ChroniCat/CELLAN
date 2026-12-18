//! 协作主持期间占住共享工作簿的写入权。
//!
//! 共享盘上的工作簿没有加锁时，同事可以用 WPS 或 Excel 在 CELLAN 协作期间直接改写原文件，
//! 之后 CELLAN 的保存会因原文件已变化而被拒绝，只能另存为。房间主持人持有原文件的一个
//! 读取句柄，并只与其他读取者共享（`FILE_SHARE_READ`）：WPS 和 Excel 打开时得不到写入权，
//! 会以只读方式打开；其他程序也不能改写、删除或改名。读取不受影响，同事仍可用 CELLAN
//! 打开文件加入房间。
//!
//! CELLAN 自己替换原文件前用 [`pause`] 临时放开句柄，替换完成后立即占住新文件。
//! 占用由 Windows 和共享盘服务器执行：进程退出或崩溃时自动释放，不会留下死锁。

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// 一次检查得到的占用状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardState {
    /// 已占住路径上的当前文件。
    Held,
    /// CELLAN 正在替换原文件，暂时放开。
    Paused,
    /// 其他程序正以可写方式打开着文件。
    ///
    /// `office` 来自 WPS/Excel 的 `~$` 占用文件：`Some(名字)`，WPS 不写名字时为 `Some("")`；
    /// 没有占用文件时为 `None`（例如上一任主持人的句柄尚未释放）。
    Blocked { office: Option<String> },
    /// 文件不存在或暂时无法访问（断网、权限）。
    Unavailable,
}

#[derive(Default)]
struct Slot {
    holders: usize,
    paused: usize,
    file: Option<File>,
}

type Slots = HashMap<String, Arc<Mutex<Slot>>>;

fn slots() -> MutexGuard<'static, Slots> {
    static SLOTS: OnceLock<Mutex<Slots>> = OnceLock::new();
    SLOTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn lock(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    slot.lock().unwrap_or_else(|e| e.into_inner())
}

/// 同一路径的不同写法（大小写、分隔符）共用一个占用。
fn key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

fn find(path: &Path) -> Option<Arc<Mutex<Slot>>> {
    slots().get(&key(path)).cloned()
}

/// 没有持有者也没有替换进行中时，撤销登记。先取注册表锁再取槽位锁，与其他调用顺序一致。
fn forget_if_idle(key: &str) {
    let mut map = slots();
    let idle = map.get(key).is_some_and(|slot| {
        slot.try_lock()
            .is_ok_and(|s| s.holders == 0 && s.paused == 0)
    });
    if idle {
        map.remove(key);
    }
}

#[cfg(windows)]
fn open_guard(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x1;
    File::options().read(true).share_mode(FILE_SHARE_READ).open(path)
}

#[cfg(not(windows))]
fn open_guard(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

/// 卷序列号与文件编号：判断句柄是否仍指向路径上的当前文件。
#[cfg(windows)]
fn identity(file: &File) -> Option<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    // Same layout as the other declarations of this import in the crate.
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            handle: *mut core::ffi::c_void,
            info: *mut ByHandleFileInformation,
        ) -> i32;
    }
    let mut info = ByHandleFileInformation::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    Some((info.volume_serial_number, info.file_index_high, info.file_index_low))
}

/// 句柄仍有效，且（能取到文件编号时）与路径上的文件是同一个。
#[cfg(windows)]
fn still_current(file: &File, path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    let Some(held) = identity(file) else {
        return false;
    };
    if held == (0, 0, 0) {
        return true;
    }
    // 只读属性的打开不参与共享检查，不会被他人的占用拦下。
    match File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(0x1 | 0x2 | 0x4)
        .open(path)
    {
        Ok(probe) => identity(&probe).is_none_or(|now| now == held),
        Err(_) => false,
    }
}

#[cfg(not(windows))]
fn still_current(_: &File, _: &Path) -> bool {
    true
}

fn is_sharing_violation(error: &std::io::Error) -> bool {
    // 32 = ERROR_SHARING_VIOLATION，33 = ERROR_LOCK_VIOLATION
    matches!(error.raw_os_error(), Some(32 | 33))
}

/// 在槽位锁内确认或重新占用，返回当前状态。
fn settle(slot: &mut Slot, path: &Path) -> GuardState {
    if slot.paused > 0 {
        return GuardState::Paused;
    }
    if let Some(file) = slot.file.as_ref() {
        if still_current(file, path) {
            return GuardState::Held;
        }
        slot.file = None;
    }
    match open_guard(path) {
        Ok(file) => {
            slot.file = Some(file);
            GuardState::Held
        }
        Err(error) if is_sharing_violation(&error) => GuardState::Blocked {
            office: office_owner(path),
        },
        Err(_) => GuardState::Unavailable,
    }
}

/// 主持期间持有的占用。离开作用域时释放。
pub struct WriteGuard {
    path: PathBuf,
    key: String,
    slot: Arc<Mutex<Slot>>,
}

impl WriteGuard {
    /// 登记占用并立即尝试占住文件。可能访问网络盘，不要在界面线程调用。
    pub fn hold(path: &Path) -> Self {
        let key = key(path);
        // 在注册表锁内登记持有者，避免同时撤销登记的线程把刚取到的槽位移走。
        let slot = {
            let mut map = slots();
            let slot = map.entry(key.clone()).or_default().clone();
            lock(&slot).holders += 1;
            slot
        };
        let guard = Self {
            path: path.to_owned(),
            key,
            slot,
        };
        guard.refresh();
        guard
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 确认仍占着路径上的当前文件；句柄失效（断网重连、文件被换掉）或之前没占到时重新占用。
    pub fn refresh(&self) -> GuardState {
        settle(&mut lock(&self.slot), &self.path)
    }
}

impl Drop for WriteGuard {
    fn drop(&mut self) {
        {
            let mut slot = lock(&self.slot);
            slot.holders = slot.holders.saturating_sub(1);
            if slot.holders == 0 {
                slot.file = None;
            }
        }
        forget_if_idle(&self.key);
    }
}

/// 替换原文件期间暂停占用，离开作用域时立即重新占住路径上的（新）文件。
#[must_use = "占用在离开作用域时恢复"]
pub struct Paused {
    target: Option<(PathBuf, String, Arc<Mutex<Slot>>)>,
}

/// 暂停本进程对 `path` 的占用。没有占用时什么也不做。
pub fn pause(path: &Path) -> Paused {
    let Some(slot) = find(path) else {
        return Paused { target: None };
    };
    {
        let mut s = lock(&slot);
        s.paused += 1;
        s.file = None;
    }
    Paused {
        target: Some((path.to_owned(), key(path), slot)),
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        let Some((path, key, slot)) = self.target.take() else {
            return;
        };
        {
            let mut s = lock(&slot);
            s.paused = s.paused.saturating_sub(1);
            if s.paused == 0 && s.holders > 0 {
                // 占不到时留给下一次检查，保存本身不受影响。
                let _ = settle(&mut s, &path);
            }
        }
        forget_if_idle(&key);
    }
}

/// 本进程当前是否占着 `path`。
pub fn is_held(path: &Path) -> bool {
    find(path).is_some_and(|slot| lock(&slot).file.is_some())
}

/// 读取 WPS/Excel 写在同目录的 `~$` 占用文件，返回其中的用户名（WPS 不写名字，返回空串）。
pub fn office_owner(path: &Path) -> Option<String> {
    use std::io::Read;
    let dir = path.parent()?;
    let name = path.file_name()?.to_string_lossy();
    let mut candidates = vec![format!("~${name}")];
    // Word 等程序在文件名较长时用 `~$` 替换前两个字符。
    let shortened: String = name.chars().skip(2).collect();
    if !shortened.is_empty() {
        candidates.push(format!("~${shortened}"));
    }
    candidates.into_iter().find_map(|candidate| {
        let mut buf = Vec::with_capacity(512);
        File::open(dir.join(candidate))
            .ok()?
            .take(512)
            .read_to_end(&mut buf)
            .ok()?;
        Some(parse_owner(&buf))
    })
}

/// `~$` 文件布局：第 0 字节为 ANSI 名字长度，随后是名字并以空格补足到 55 字节；
/// 第 55–56 字节为 UTF-16 名字长度，随后是 UTF-16LE 名字。优先取 UTF-16，中文名不会乱码。
fn parse_owner(buf: &[u8]) -> String {
    if buf.len() >= 57 {
        let n = usize::from(u16::from_le_bytes([buf[55], buf[56]]));
        if n > 0 && n <= 54 && buf.len() >= 57 + 2 * n {
            let units: Vec<u16> = buf[57..57 + 2 * n]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let name = String::from_utf16_lossy(&units);
            if !name.trim().is_empty() {
                return name.trim().to_owned();
            }
        }
    }
    match buf.first() {
        Some(&n) if n > 0 && usize::from(n) < buf.len().min(55) => {
            let raw = &buf[1..=usize::from(n)];
            if raw.is_ascii() {
                String::from_utf8_lossy(raw).trim().to_owned()
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::{Cell, Value, Workbook};
    use std::os::windows::fs::OpenOptionsExt;

    fn workbook(value: f64) -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(value), formula: None });
        wb
    }

    fn writer(path: &Path) -> std::io::Result<File> {
        File::options()
            .read(true)
            .write(true)
            .share_mode(0x1 | 0x2 | 0x4)
            .open(path)
    }

    fn owner_file(name: &str) -> Vec<u8> {
        let mut out = vec![0x20u8; 165];
        out[0] = 0;
        let units: Vec<u16> = name.encode_utf16().collect();
        out[55..57].copy_from_slice(&(units.len() as u16).to_le_bytes());
        for (i, unit) in units.iter().enumerate() {
            out[57 + 2 * i..59 + 2 * i].copy_from_slice(&unit.to_le_bytes());
        }
        out
    }

    #[test]
    fn write_guard_refuses_other_writers_and_keeps_readers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("共享台账.xlsx");
        std::fs::write(&path, b"opened").unwrap();
        let guard = WriteGuard::hold(&path);
        assert_eq!(guard.refresh(), GuardState::Held);
        assert!(is_held(&path));
        let err = writer(&path).unwrap_err();
        assert!(is_sharing_violation(&err), "{err:?}");
        assert!(std::fs::rename(&path, dir.path().join("moved.xlsx")).is_err());
        assert!(std::fs::remove_file(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"opened", "readers must still open it");
        drop(guard);
        assert!(!is_held(&path));
        writer(&path).expect("releasing the guard must allow writers again");
    }

    #[test]
    fn write_guard_survives_own_saves_and_holds_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.xlsx");
        crate::xlsx::save_atomic(&path, &workbook(1.0)).unwrap();
        let mut wb = crate::xlsx::load(&path).unwrap();
        let guard = WriteGuard::hold(&path);
        for value in [2.0, 3.0] {
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(value), formula: None });
            crate::xlsx::save_atomic(&path, &wb).expect("the host must still save over its own guard");
            wb = crate::xlsx::load(&path).unwrap();
            assert_eq!(wb.sheets[0].value(0, 0), Value::Number(value));
            assert_eq!(guard.refresh(), GuardState::Held);
            assert!(writer(&path).is_err(), "the replaced file must be guarded again at once");
        }
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|name| name != "book.xlsx")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// 共享盘不允许改名覆盖时，保存走原地覆写：同样要先放开占用，写完再占住。
    #[test]
    fn write_guard_allows_in_place_fallback_on_rename_denied_shares() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.xlsx");
        crate::xlsx::save_atomic(&path, &workbook(1.0)).unwrap();
        let mut wb = crate::xlsx::load(&path).unwrap();
        let guard = WriteGuard::hold(&path);
        // 另一只允许读写、但不允许删除的句柄：改名覆盖会被拒绝，只能原地写。
        let deny_delete = File::options()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(&path)
            .unwrap();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        let saved = crate::xlsx::save_atomic(&path, &wb);
        drop(deny_delete);
        saved.expect("in-place fallback must work while the guard is held");
        assert_eq!(crate::xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(7.0));
        assert_eq!(guard.refresh(), GuardState::Held);
        assert!(writer(&path).is_err());
    }

    #[test]
    fn write_guard_reports_office_editor_and_takes_over_after_it_closes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("月报.xlsx");
        std::fs::write(&path, b"opened").unwrap();
        // WPS/Excel 编辑时持有写句柄并留下 `~$` 占用文件。
        let office = File::options().read(true).write(true).share_mode(0x1).open(&path).unwrap();
        let owner = dir.path().join("~$月报.xlsx");
        std::fs::write(&owner, owner_file("张三")).unwrap();
        let guard = WriteGuard::hold(&path);
        assert_eq!(
            guard.refresh(),
            GuardState::Blocked { office: Some("张三".into()) }
        );
        std::fs::write(&owner, {
            let mut wps = vec![0x20u8; 165];
            wps[0] = 0;
            wps[55] = 0;
            wps[56] = 0;
            wps
        })
        .unwrap();
        assert_eq!(guard.refresh(), GuardState::Blocked { office: Some(String::new()) });
        drop(office);
        std::fs::remove_file(&owner).unwrap();
        assert_eq!(guard.refresh(), GuardState::Held);
        assert!(writer(&path).is_err());
    }

    #[test]
    fn write_guard_pause_releases_and_resumes_on_the_current_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.xlsx");
        std::fs::write(&path, b"old").unwrap();
        let guard = WriteGuard::hold(&path);
        {
            let _paused = pause(&path);
            assert_eq!(guard.refresh(), GuardState::Paused, "a beat must not retake it mid-save");
            let staged = dir.path().join("staged");
            std::fs::write(&staged, b"new").unwrap();
            std::fs::rename(&staged, &path).expect("paused guard must not block replacement");
        }
        assert!(is_held(&path));
        assert!(writer(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        drop(guard);
        // 没有占用时暂停什么也不做。
        drop(pause(&path));
        assert!(!is_held(&path));
    }

    #[test]
    fn office_owner_parses_excel_and_wps_lock_files() {
        let mut excel = vec![0x20u8; 165];
        excel[0] = 13;
        excel[1..14].copy_from_slice(b"Administrator");
        excel[55] = 13;
        for (i, b) in b"Administrator".iter().enumerate() {
            excel[57 + 2 * i] = *b;
            excel[58 + 2 * i] = 0;
        }
        assert_eq!(parse_owner(&excel), "Administrator");
        assert_eq!(parse_owner(&owner_file("李四")), "李四");
        let mut wps = vec![0x20u8; 165];
        wps[0] = 0;
        wps[55] = 0;
        wps[56] = 0;
        assert_eq!(parse_owner(&wps), "");
        assert_eq!(parse_owner(&[]), "");
    }
}
