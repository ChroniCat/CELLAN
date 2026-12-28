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
    #[cfg(windows)]
    last_identity: Option<(u32, u32, u32)>,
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

/// 同一路径的不同写法（大小写、分隔符、`\\?\`/`\\?\UNC\`、`.`/`..`、NFC/NFD）共用一个占用。
fn key(path: &Path) -> String {
    let abs = if path.is_absolute() {
        std::borrow::Cow::Borrowed(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        std::borrow::Cow::Owned(cwd.join(path))
    } else {
        std::borrow::Cow::Borrowed(path)
    };
    let raw = crate::path_norm::normalize_nfc(&abs.to_string_lossy()).replace('/', "\\");
    let stripped = if raw.len() >= 8 && raw.as_bytes()[..8].eq_ignore_ascii_case(br"\\?\UNC\") {
        format!(r"\\{}", &raw[8..])
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw
    };
    let mut out = PathBuf::new();
    for comp in Path::new(&stripped).components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match out.components().next_back() {
                Some(std::path::Component::Normal(_)) => {
                    out.pop();
                }
                Some(std::path::Component::RootDir | std::path::Component::Prefix(_)) => {}
                _ => out.push(comp.as_os_str()),
            },
            other => out.push(other.as_os_str()),
        }
    }
    let normalized = out.to_string_lossy().replace('/', "\\");
    #[cfg(windows)]
    {
        normalized.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        normalized
    }
}

#[cfg(windows)]
fn path_identity(path: &Path) -> Option<(u32, u32, u32)> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    let probe = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(0x1 | 0x2 | 0x4)
        .open(path)
        .ok()?;
    identity(&probe).filter(|&id| id != (0, 0, 0))
}

fn find_with_key(path: &Path) -> Option<(String, Arc<Mutex<Slot>>)> {
    let k = key(path);
    let candidates: Vec<(String, Arc<Mutex<Slot>>)> = {
        let map = slots();
        if let Some(slot) = map.get(&k) {
            return Some((k, slot.clone()));
        }
        #[cfg(windows)]
        {
            if map.is_empty() {
                return None;
            }
            map.iter().map(|(mk, s)| (mk.clone(), s.clone())).collect()
        }
        #[cfg(not(windows))]
        {
            return None;
        }
    };
    #[cfg(windows)]
    {
        let target_id = path_identity(path)?;
        for (slot_key, slot) in candidates {
            let s = lock(&slot);
            let slot_id = s
                .file
                .as_ref()
                .and_then(identity)
                .filter(|&id| id != (0, 0, 0))
                .or(s.last_identity);
            if slot_id == Some(target_id) {
                drop(s);
                return Some((slot_key, slot));
            }
        }
        None
    }
}

fn find(path: &Path) -> Option<Arc<Mutex<Slot>>> {
    find_with_key(path).map(|(_, slot)| slot)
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
            #[cfg(windows)]
            {
                slot.last_identity = identity(&file).filter(|&id| id != (0, 0, 0));
            }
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
        let initial_key = key(path);
        // 先检查是否已有通过别名（8.3 短路径、符号链接、映射盘）登记的同一物理文件槽位。
        #[cfg(windows)]
        let probed_id = {
            let need_probe = {
                let map = slots();
                !map.is_empty() && !map.contains_key(&initial_key)
            };
            if need_probe {
                path_identity(path)
            } else {
                None
            }
        };
        // 在注册表锁内登记持有者，避免同时撤销登记的线程把刚取到的槽位移走。
        let (key, slot) = {
            let mut map = slots();
            if let Some(existing) = map.get(&initial_key).cloned() {
                lock(&existing).holders += 1;
                (initial_key, existing)
            } else {
                #[cfg(windows)]
                let matched = probed_id.and_then(|target_id| {
                    map.iter().find_map(|(mk, s)| {
                        let guard = lock(s);
                        let sid = guard
                            .file
                            .as_ref()
                            .and_then(identity)
                            .filter(|&id| id != (0, 0, 0))
                            .or(guard.last_identity);
                        (sid == Some(target_id)).then(|| (mk.clone(), s.clone()))
                    })
                });
                #[cfg(not(windows))]
                let matched: Option<(String, Arc<Mutex<Slot>>)> = None;
                if let Some((mk, existing)) = matched {
                    lock(&existing).holders += 1;
                    (mk, existing)
                } else {
                    let slot = map.entry(initial_key.clone()).or_default().clone();
                    lock(&slot).holders += 1;
                    (initial_key, slot)
                }
            }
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
    let Some((slot_key, slot)) = find_with_key(path) else {
        return Paused { target: None };
    };
    {
        let mut s = lock(&slot);
        s.paused += 1;
        s.file = None;
    }
    Paused {
        target: Some((path.to_owned(), slot_key, slot)),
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

/// 读取 Excel / WPS / LibreOffice 写在同目录的占用文件，返回其中的用户名
/// （WPS 等不写名字时返回空串 `Some("")`；未发现占用文件时返回 `None`）。
pub fn office_owner(path: &Path) -> Option<String> {
    use std::io::Read;
    enum LockKind {
        Office,
        Wps,
        LibreOffice,
    }
    let dir = path.parent()?;
    let name = path.file_name()?.to_string_lossy();
    let mut candidates = vec![(format!("~${name}"), LockKind::Office)];
    // Word 等程序在文件名较长时用 `~$` 替换前两个字符。
    let shortened: String = name.chars().skip(2).collect();
    if !shortened.is_empty() {
        candidates.push((format!("~${shortened}"), LockKind::Office));
    }
    // WPS 表格占用文件 `.~<name>`
    candidates.push((format!(".~{name}"), LockKind::Wps));
    // LibreOffice / OpenOffice 占用文件 `.~lock.<name>#`
    candidates.push((format!(".~lock.{name}#"), LockKind::LibreOffice));

    let mut fallback_empty = false;
    for (candidate, kind) in candidates {
        let mut buf = Vec::with_capacity(512);
        let Ok(file) = File::open(dir.join(candidate)) else {
            continue;
        };
        if file.take(512).read_to_end(&mut buf).is_err() {
            continue;
        }
        let owner = match kind {
            LockKind::Office => parse_owner(&buf),
            LockKind::Wps => parse_wps_owner(&buf),
            LockKind::LibreOffice => parse_libreoffice_owner(&buf),
        };
        if !owner.is_empty() {
            return Some(owner);
        }
        fallback_empty = true;
    }
    fallback_empty.then(String::new)
}

fn decode_ansi_owner(raw: &[u8]) -> String {
    let raw = match raw.iter().position(|&b| b == 0) {
        Some(pos) => &raw[..pos],
        None => raw,
    };
    if raw.is_empty() {
        return String::new();
    }
    if let Ok(utf8) = std::str::from_utf8(raw) {
        return utf8.trim().to_owned();
    }
    let (decoded, _, had_errors) = encoding_rs::GB18030.decode(raw);
    let trimmed = decoded.trim();
    if !had_errors || trimmed.chars().any(|c| c != '\u{FFFD}') {
        trimmed.to_owned()
    } else {
        String::new()
    }
}

/// `~$` 文件布局：第 0 字节为 ANSI 名字长度，随后是名字并以空格补足到 55 字节；
/// 第 55–56 字节为 UTF-16 名字长度，随后是 UTF-16LE 名字。优先取 UTF-16，中文名不会乱码；
/// 仅有 ANSI 字段时依次按 UTF-8 / GB18030 解码，兼容旧版中文 Windows Office 与 WPS。
fn parse_owner(buf: &[u8]) -> String {
    if buf.len() >= 57 {
        let n = usize::from(u16::from_le_bytes([buf[55], buf[56]]));
        if n > 0 && n <= 54 && buf.len() >= 57 + 2 * n {
            let units: Vec<u16> = buf[57..57 + 2 * n]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let name = String::from_utf16_lossy(&units);
            let trimmed = name.trim_matches(|c: char| c.is_whitespace() || c == '\0');
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    match buf.first() {
        Some(&n) if n > 0 && usize::from(n) < buf.len().min(55) => {
            decode_ansi_owner(&buf[1..=usize::from(n)])
        }
        _ => String::new(),
    }
}

/// 解析 WPS `.~<name>` 占用文件：优先复用 Office 二进制布局，
/// 若为纯文本格式则解码单行用户名，遇到空文件或未知二进制头则安全返回空串。
fn parse_wps_owner(buf: &[u8]) -> String {
    let parsed = parse_owner(buf);
    if !parsed.is_empty() {
        return parsed;
    }
    if buf.is_empty() || (buf.len() >= 55 && buf[0] == 0) {
        return String::new();
    }
    // 排除明显包含非文本控制字节的二进制锁文件
    let trimmed_bytes = match buf.iter().position(|&b| b == 0) {
        Some(0) => return String::new(),
        Some(pos) => &buf[..pos],
        None => buf,
    };
    if trimmed_bytes
        .iter()
        .any(|&b| b < 0x20 && !matches!(b, b'\r' | b'\n' | b'\t'))
    {
        return String::new();
    }
    let text = decode_ansi_owner(trimmed_bytes);
    let line = text
        .trim_start_matches('\u{FEFF}')
        .lines()
        .next()
        .unwrap_or("")
        .trim();
    if line.is_empty() || line.chars().count() > 128 || line.chars().any(char::is_control) {
        return String::new();
    }
    line.to_owned()
}

/// 解析 LibreOffice `.~lock.<name>#` 占用文件：
/// 标准格式为 `DisplayName,SystemUser,HostName,DateTime,FileURL;`（逗号可由 `\,` 转义）。
/// 优先返回 DisplayName，未填写时回退至 SystemUser。
fn parse_libreoffice_owner(buf: &[u8]) -> String {
    if buf.is_empty() {
        return String::new();
    }
    let text = decode_ansi_owner(buf);
    let line = text
        .trim_start_matches('\u{FEFF}')
        .lines()
        .next()
        .unwrap_or("")
        .trim();
    if line.is_empty() {
        return String::new();
    }
    let mut fields: Vec<String> = Vec::with_capacity(5);
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(&next) = chars.peek()
            && matches!(next, ',' | '\\' | ';')
        {
            cur.push(next);
            chars.next();
            continue;
        }
        if ch == ',' {
            fields.push(std::mem::take(&mut cur));
            if fields.len() >= 2 {
                break;
            }
            continue;
        }
        if ch == ';' && fields.is_empty() {
            break;
        }
        cur.push(ch);
    }
    fields.push(cur);
    for idx in 0..2 {
        if let Some(val) = fields.get(idx).map(|s| s.trim())
            && !val.is_empty()
        {
            return val.to_owned();
        }
    }
    String::new()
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

    /// 保留已登记的历史测试名。拒绝改名时必须保留原件与写入保护，解锁后才能替换。
    #[test]
    fn write_guard_allows_in_place_fallback_on_rename_denied_shares() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.xlsx");
        crate::xlsx::save_atomic(&path, &workbook(1.0)).unwrap();
        let mut wb = crate::xlsx::load(&path).unwrap();
        let guard = WriteGuard::hold(&path);
        // 另一只允许读写、但不允许删除的句柄。
        let deny_delete = File::options()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(&path)
            .unwrap();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        let saved = crate::xlsx::save_atomic(&path, &wb);
        let error = saved.expect_err("写保护存在时也不能降级到直接覆盖");
        assert!(error.to_string().contains("另存"), "{error:#}");
        assert_eq!(crate::xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(1.0));
        assert_eq!(guard.refresh(), GuardState::Held);
        assert!(writer(&path).is_err());
        drop(deny_delete);
        crate::xlsx::save_atomic(&path, &wb).unwrap();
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

    #[test]
    fn write_guard_key_normalizes_verbatim_unc_dotdot_nfc_and_prevents_self_block() {
        assert_eq!(
            key(Path::new(r"D:\Finance\book.xlsx")),
            key(Path::new(r"\\?\D:\Finance\book.xlsx"))
        );
        assert_eq!(
            key(Path::new(r"D:\Finance\book.xlsx")),
            key(Path::new(r"d:/finance/sub/.././book.xlsx"))
        );
        assert_eq!(
            key(Path::new(r"\\filesrv\share\dir\book.xlsx")),
            key(Path::new(r"\\?\UNC\FILESRV\share\dir\sub\..\book.xlsx"))
        );
        assert_eq!(
            key(Path::new("D:\\dir\\Café.xlsx")),
            key(Path::new("D:\\dir\\Cafe\u{0301}.xlsx"))
        );

        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        let path = dir.path().join("台账.xlsx");
        crate::xlsx::save_atomic(&path, &workbook(1.0)).unwrap();

        // Hold with verbatim `\\?\` canonical path, save with regular path and dotdot path -> no self-block.
        let canonical = std::fs::canonicalize(&path).unwrap();
        let dotdot = sub.join("..").join("台账.xlsx");
        let guard = WriteGuard::hold(&canonical);
        assert!(is_held(&path));
        assert!(is_held(&dotdot));

        let mut wb = crate::xlsx::load(&path).unwrap();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(9.0), formula: None });
        crate::xlsx::save_atomic(&path, &wb).expect("normal path save must pause verbatim-held guard");
        assert_eq!(guard.refresh(), GuardState::Held);

        wb = crate::xlsx::load(&dotdot).unwrap();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(12.0), formula: None });
        crate::xlsx::save_atomic(&dotdot, &wb).expect("dotdot path save must pause verbatim-held guard");
        assert_eq!(guard.refresh(), GuardState::Held);
        assert_eq!(crate::xlsx::load(&path).unwrap().sheets[0].value(0, 0), Value::Number(12.0));

        // File-identity fallback via NTFS hard link (distinct path strings, same file index).
        let alias = dir.path().join("alias_hardlink.xlsx");
        std::fs::hard_link(&path, &alias).unwrap();
        assert!(is_held(&alias), "hardlink alias must match held guard by file identity");
        {
            let _paused = pause(&alias);
            assert_eq!(guard.refresh(), GuardState::Paused);
            writer(&alias).expect("pausing via file-identity alias must release write lock");
        }
        assert_eq!(guard.refresh(), GuardState::Held);
        drop(guard);
        assert!(!is_held(&path));
    }

    #[test]
    fn office_owner_decodes_cjk_ansi_and_probes_wps_and_libreoffice_locks() {
        // 1. ANSI-only `~$` lock file with GB18030 CJK username (UTF-16 length = 0).
        let (gb_bytes, _, _) = encoding_rs::GB18030.encode("财务部_张三");
        let mut gb_buf = vec![0x20u8; 165];
        gb_buf[0] = gb_bytes.len() as u8;
        gb_buf[1..1 + gb_bytes.len()].copy_from_slice(&gb_bytes);
        gb_buf[55] = 0;
        gb_buf[56] = 0;
        assert_eq!(parse_owner(&gb_buf), "财务部_张三");

        // 2. ANSI-only `~$` lock file with UTF-8 CJK username.
        let utf8_bytes = "王五".as_bytes();
        let mut utf8_buf = vec![0x20u8; 55];
        utf8_buf[0] = utf8_bytes.len() as u8;
        utf8_buf[1..1 + utf8_bytes.len()].copy_from_slice(utf8_bytes);
        assert_eq!(parse_owner(&utf8_buf), "王五");

        // 3. WPS `.~<name>` lock file probe (empty, binary Office GB18030, plain text, opaque binary).
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("预算表.xlsx");
        std::fs::write(&doc, b"xlsx").unwrap();
        let wps_lock = dir.path().join(".~预算表.xlsx");
        std::fs::write(&wps_lock, b"").unwrap();
        assert_eq!(office_owner(&doc), Some(String::new()));

        std::fs::write(&wps_lock, &gb_buf).unwrap();
        assert_eq!(office_owner(&doc), Some("财务部_张三".into()));

        std::fs::write(&wps_lock, "陈七\r\n".as_bytes()).unwrap();
        assert_eq!(office_owner(&doc), Some("陈七".into()));

        std::fs::write(&wps_lock, [0x01u8, 0x00, 0xFF, 0xFE, 0x02]).unwrap();
        assert_eq!(office_owner(&doc), Some(String::new()));
        std::fs::remove_file(&wps_lock).unwrap();

        // 4. LibreOffice `.~lock.<name>#` lock file probe (DisplayName, blank fallback to SystemUser, escaped comma).
        let lo_lock = dir.path().join(".~lock.预算表.xlsx#");
        std::fs::write(
            &lo_lock,
            "李四,lisi,FINANCE-PC,21.12.2026 10:30,file:///C:/Users/lisi/AppData/Roaming/LibreOffice/4;",
        )
        .unwrap();
        assert_eq!(office_owner(&doc), Some("李四".into()));

        std::fs::write(
            &lo_lock,
            ",lisi,FINANCE-PC,21.12.2026 10:30,file:///C:/Users/lisi/AppData/Roaming/LibreOffice/4;",
        )
        .unwrap();
        assert_eq!(office_owner(&doc), Some("lisi".into()));

        std::fs::write(
            &lo_lock,
            "Zhang\\, San,zhangsan,FINANCE-PC,21.12.2026 10:30,file:///C:/Users/zhangsan;",
        )
        .unwrap();
        assert_eq!(office_owner(&doc), Some("Zhang, San".into()));

        // End-to-end Blocked state reports LibreOffice owner.
        let writer_handle = File::options()
            .read(true)
            .write(true)
            .share_mode(0x1)
            .open(&doc)
            .unwrap();
        let guard = WriteGuard::hold(&doc);
        assert_eq!(
            guard.refresh(),
            GuardState::Blocked {
                office: Some("Zhang, San".into()),
            }
        );
        drop(writer_handle);
        std::fs::remove_file(&lo_lock).unwrap();
        assert_eq!(guard.refresh(), GuardState::Held);
    }
}
