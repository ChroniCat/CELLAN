//! 最近打开的文件 + 启动页数据。
//!
//! 存 `%LOCALAPPDATA%\CELLAN\recent.txt`，一行一个路径（以 `*` 开头表示已固定），新的在上面。
//! 网络盘暂时断开时**不**自动删除条目，保留给用户；支持固定/取消固定与手动移除。

use std::path::{Path, PathBuf};

pub const MAX: usize = 24;

/// One bounded worker per UI session. Even a stalled mapped drive or reparse
/// point can only occupy this worker, never a paint call or an unbounded thread.
pub struct MetadataWorker {
    wake: eframe::egui::Context,
    channels: Option<(std::sync::mpsc::SyncSender<PathBuf>, std::sync::mpsc::Receiver<(PathBuf, String, String)>)>,
    pending: std::collections::HashSet<PathBuf>,
}

impl MetadataWorker {
    pub fn new(wake: &eframe::egui::Context) -> Self {
        Self { wake: wake.clone(), channels: None, pending: Default::default() }
    }

    pub fn request(&mut self, path: &Path) {
        if self.pending.contains(path) { return }
        let (work, _) = self.channels.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<PathBuf>(MAX);
            let (result, results) = std::sync::mpsc::channel();
            let wake = self.wake.clone();
            std::thread::spawn(move || {
                for path in rx {
                    let (size, time) = describe_path(&path);
                    if result.send((path, size, time)).is_err() { break }
                    wake.request_repaint();
                }
            });
            (tx, results)
        });
        if work.try_send(path.to_owned()).is_ok() { self.pending.insert(path.to_owned()); }
    }

    pub fn poll(&mut self, rows: Option<&mut Vec<crate::HomeRecentEntry>>) {
        let Some((_, rx)) = &self.channels else { return };
        let mut rows = rows;
        for (path, size, time) in rx.try_iter() {
            self.pending.remove(&path);
            if let Some(row) = rows.as_deref_mut().and_then(|list| list.iter_mut().find(|row| row.path == path)) {
                row.size_txt = size;
                row.mtime_txt = time;
            }
        }
    }
}

fn describe_path(path: &Path) -> (String, String) {
    if is_network_path(path) { return ("共享盘".into(), String::new()) }
    let Ok(md) = std::fs::metadata(path) else { return ("—".into(), String::new()) };
    let size = if md.len() >= 1_048_576 {
        format!("{:.1} MB", md.len() as f64 / 1_048_576.0)
    } else {
        format!("{:.1} KB", (md.len() as f64 / 1024.0).max(0.1))
    };
    let time = md.modified().ok().and_then(|t| t.elapsed().ok()).map(|d| match d.as_secs() {
        s @ 0..3600 => format!("{} 分钟前", (s / 60).max(1)),
        s @ 3600..86400 => format!("{} 小时前", s / 3600),
        s => format!("{} 天前", s / 86400),
    }).unwrap_or_default();
    (size, time)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentEntry {
    pub path: PathBuf,
    pub pinned: bool,
}

static RECENT_IO_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static RECENT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn store() -> PathBuf {
    crate::debug_flags::app_dir().join("recent.txt")
}

fn load_entries_unlocked() -> Vec<RecentEntry> {
    let Ok(text) = std::fs::read_to_string(store()) else {
        return Vec::new();
    };
    parse_entries(&text)
}

/// 快速加载最近打开条目（含固定状态；固定项排在最前，不触盘校验避免断网 SMB 阻塞）。
pub fn load_entries() -> Vec<RecentEntry> {
    let _guard = RECENT_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_entries_unlocked()
}

/// 兼容旧调用点：返回路径列表（固定项在前，未固定项按最近顺序在后）。
pub fn load() -> Vec<PathBuf> {
    load_entries().into_iter().map(|e| e.path).collect()
}

fn parse_entries(text: &str) -> Vec<RecentEntry> {
    let mut pinned = Vec::new();
    let mut normal = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (is_pin, rest) = if let Some(r) = trimmed.strip_prefix('*') {
            (true, r.trim())
        } else {
            (false, trimmed)
        };
        if rest.is_empty() {
            continue;
        }
        let entry = RecentEntry {
            path: PathBuf::from(rest),
            pinned: is_pin,
        };
        if is_pin {
            pinned.push(entry);
        } else {
            normal.push(entry);
        }
    }
    let normal_cap = MAX.saturating_sub(pinned.len());
    normal.truncate(normal_cap);
    pinned.extend(normal);
    pinned
}

/// 不再在启动后台静默删除离线/网盘文件条目，避免临时断网导致历史记录永久丢失。
/// 保留签名兼容现有启动代码；手动清理请调用 `prune_missing_manual`。
pub fn prune_missing_async(
    _wake: Option<eframe::egui::Context>,
) -> Option<std::sync::mpsc::Receiver<Vec<PathBuf>>> {
    None
}

/// 两阶段无锁探测清理本地已不存在的未固定条目：
/// - 阶段 1：短持 `RECENT_IO_LOCK` 读取快照后立刻释放锁；
/// - 阶段 2：**不持有任何锁**逐条执行 `probe_keep` 探测（避免 SMB / 离线盘探测阻塞并发读写）；
/// - 阶段 3：重新短持 `RECENT_IO_LOCK` 读取最新列表，仅移除仍未固定且命中 `missing` 的条目，
///   保留探测期间并发发生的 `touch` / `toggle_pin` / `forget` 改动。
fn prune_missing_manual_with(mut probe_keep: impl FnMut(&Path) -> bool) -> usize {
    let snapshot = {
        let _guard = RECENT_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        load_entries_unlocked()
    };
    let mut missing: Vec<PathBuf> = Vec::new();
    for e in snapshot {
        if e.pinned {
            continue;
        }
        if !probe_keep(&e.path) {
            missing.push(e.path);
        }
    }
    if missing.is_empty() {
        return 0;
    }
    let _guard = RECENT_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_entries_unlocked();
    let before = list.len();
    list.retain(|e| e.pinned || !missing.iter().any(|m| same(&e.path, m)));
    let removed = before.saturating_sub(list.len());
    if removed > 0 {
        save_entries(&list);
    }
    removed
}

/// 用户主动触发清理本地已不存在的未固定条目（跳过网络路径以防断网误删；探测阶段不持有全局 I/O 锁）。
pub fn prune_missing_manual() -> usize {
    prune_missing_manual_with(|p| is_network_path(p) || p.is_file())
}

/// 在后台线程异步执行手动清理失效本地条目，绝不在 UI 线程触盘或触发 SMB 探测；
/// 完成后返回 `(removed_count, latest_paths)` 并唤醒 UI 重绘。
pub fn prune_missing_manual_async(
    wake: Option<eframe::egui::Context>,
) -> std::sync::mpsc::Receiver<(usize, Vec<PathBuf>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let removed = prune_missing_manual();
        let latest = load();
        let _ = tx.send((removed, latest));
        if let Some(ctx) = wake {
            ctx.request_repaint();
        }
    });
    rx
}

/// 把一个文件提到最前（打开/保存时调用；若已固定则保持固定并提到固定区最前）。
pub fn touch(path: &Path) {
    let _guard = RECENT_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_entries_unlocked();
    let was_pinned = list.iter().any(|e| e.pinned && same(&e.path, path));
    list.retain(|e| !same(&e.path, path));
    if was_pinned {
        list.insert(
            0,
            RecentEntry {
                path: path.to_path_buf(),
                pinned: true,
            },
        );
    } else {
        let first_unpinned = list.iter().position(|e| !e.pinned).unwrap_or(list.len());
        list.insert(
            first_unpinned,
            RecentEntry {
                path: path.to_path_buf(),
                pinned: false,
            },
        );
    }
    trim_preserving_pinned(&mut list);
    save_entries(&list);
}

/// 切换某条目的固定状态，返回切换后的固定状态。
pub fn toggle_pin(path: &Path) -> bool {
    let _guard = RECENT_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_entries_unlocked();
    let now_pinned;
    if let Some(pos) = list.iter().position(|e| same(&e.path, path)) {
        let mut entry = list.remove(pos);
        entry.pinned = !entry.pinned;
        now_pinned = entry.pinned;
        if entry.pinned {
            list.insert(0, entry);
        } else {
            let first_unpinned = list.iter().position(|e| !e.pinned).unwrap_or(list.len());
            list.insert(first_unpinned, entry);
        }
    } else {
        now_pinned = true;
        list.insert(
            0,
            RecentEntry {
                path: path.to_path_buf(),
                pinned: true,
            },
        );
    }
    trim_preserving_pinned(&mut list);
    save_entries(&list);
    now_pinned
}

pub fn is_pinned(path: &Path) -> bool {
    load_entries()
        .iter()
        .any(|e| e.pinned && same(&e.path, path))
}

pub fn forget(path: &Path) {
    let _guard = RECENT_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_entries_unlocked();
    let before = list.len();
    list.retain(|e| !same(&e.path, path));
    if list.len() != before {
        save_entries(&list);
    }
}

/// 文件同目录重命名后同步更新最近打开列表（保留原固定状态与排序位置，若不在列表中则登记新路径）。
pub fn rename(old_path: &Path, new_path: &Path) {
    let _guard = RECENT_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_entries_unlocked();
    let mut updated = false;
    let mut pinned = false;
    if let Some(pos) = list.iter().position(|e| same(&e.path, old_path)) {
        pinned = list[pos].pinned;
        list[pos].path = new_path.to_path_buf();
        updated = true;
    }
    if updated {
        let mut seen = false;
        list.retain(|e| {
            if same(&e.path, new_path) {
                if seen {
                    return false;
                }
                seen = true;
            }
            true
        });
        if pinned {
            if let Some(entry) = list.iter_mut().find(|e| same(&e.path, new_path)) {
                entry.pinned = true;
            }
        }
    } else {
        let was_pinned = list.iter().any(|e| e.pinned && same(&e.path, new_path));
        list.retain(|e| !same(&e.path, new_path));
        if was_pinned {
            list.insert(
                0,
                RecentEntry {
                    path: new_path.to_path_buf(),
                    pinned: true,
                },
            );
        } else {
            let first_unpinned = list.iter().position(|e| !e.pinned).unwrap_or(list.len());
            list.insert(
                first_unpinned,
                RecentEntry {
                    path: new_path.to_path_buf(),
                    pinned: false,
                },
            );
        }
    }
    trim_preserving_pinned(&mut list);
    save_entries(&list);
}

fn trim_preserving_pinned(list: &mut Vec<RecentEntry>) {
    let pinned_cnt = list.iter().filter(|e| e.pinned).count();
    let cap = MAX.max(pinned_cnt);
    list.truncate(cap);
}

/// 判断路径是否为网络路径（UNC 或 Windows 映射网络驱动器）。
///
/// **仅允许在后台工作线程调用**（`MetadataWorker` / `prune_missing_manual_async`），
/// 严禁在 UI 线程调用！对已知本地驱动器（`DRIVE_FIXED` 等）直接返回 `false`，绝不盲调 `WNetGetConnectionW`。
fn is_network_path(p: &Path) -> bool {
    let s_cow = p.to_string_lossy();
    let mut s = s_cow.as_ref();
    // 识别 Windows 扩展长度前缀：`\\?\UNC\...` 是网络路径；`\\?\C:\...` 剥除前缀后按盘符判定
    if let Some(rest) = s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix("//?/")) {
        if rest
            .as_bytes()
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"UNC\\") || p.eq_ignore_ascii_case(b"UNC/"))
        {
            return true;
        }
        s = rest;
    } else if s.starts_with(r"\\") || s.starts_with("//") {
        return true;
    }
    #[cfg(windows)]
    {
        // 识别 Windows 映射网络驱动器（例如 Z:\report.xlsx），含暂时断线/不可达的持久化映射盘，
        // 避免手动清理最近文件时把网络盘条目误删。
        let bytes = s.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let letter = bytes[0].to_ascii_uppercase() as u16;
            let root_w = [letter, b':' as u16, b'\\' as u16, 0u16];
            let local_w = [letter, b':' as u16, 0u16];
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
            }
            const DRIVE_UNKNOWN: u32 = 0;
            const DRIVE_NO_ROOT_DIR: u32 = 1;
            const DRIVE_REMOTE: u32 = 4;
            let dtype = unsafe { GetDriveTypeW(root_w.as_ptr()) };
            if dtype == DRIVE_REMOTE {
                return true;
            }
            // 对本地盘（DRIVE_FIXED / DRIVE_REMOVABLE / DRIVE_CDROM / DRIVE_RAMDISK）直接返回 false，
            // 仅在驱动器未挂载/断线（DRIVE_NO_ROOT_DIR / DRIVE_UNKNOWN）时向 MPR 查询持久映射表。
            if dtype != DRIVE_NO_ROOT_DIR && dtype != DRIVE_UNKNOWN {
                return false;
            }
            #[link(name = "mpr")]
            unsafe extern "system" {
                fn WNetGetConnectionW(
                    lp_local_name: *const u16,
                    lp_remote_name: *mut u16,
                    lpn_length: *mut u32,
                ) -> u32;
            }
            const NO_ERROR: u32 = 0;
            const ERROR_MORE_DATA: u32 = 234;
            const ERROR_CONNECTION_UNAVAIL: u32 = 1201;
            let mut buf = [0u16; 260];
            let mut len = buf.len() as u32;
            let rc = unsafe { WNetGetConnectionW(local_w.as_ptr(), buf.as_mut_ptr(), &mut len) };
            if matches!(rc, NO_ERROR | ERROR_MORE_DATA | ERROR_CONNECTION_UNAVAIL) {
                return true;
            }
        }
    }
    false
}

/// 纯内存路径规范化（零系统调用、零 `canonicalize`、零 `WNetGetConnectionW`）：
/// - 统一斜杠方向；
/// - 剥除 Windows 扩展长度前缀 `\\?\` 与 `\\?\UNC\`；
/// - 折叠多余分隔符并词法消解 `.` / `..` 段；
/// - Windows 下统一小写归一化。
fn normalize_path_for_compare(p: &Path) -> String {
    #[cfg(windows)]
    {
        let mut raw = p.to_string_lossy().replace('/', "\\");
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            if rest
                .as_bytes()
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"UNC\\"))
            {
                raw = format!(r"\\{}", &rest[4..]);
            } else {
                raw = rest.to_string();
            }
        }
        let is_unc = raw.starts_with(r"\\");
        let is_rooted = !is_unc && raw.starts_with('\\');
        let body = if is_unc {
            &raw[2..]
        } else if is_rooted {
            &raw[1..]
        } else {
            raw.as_str()
        };
        let mut parts: Vec<&str> = Vec::new();
        for seg in body.split('\\') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                let has_drive = !is_unc
                    && !is_rooted
                    && parts.first().is_some_and(|s| {
                        s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':'
                    });
                let min_root = if is_unc {
                    2
                } else if has_drive {
                    1
                } else {
                    0
                };
                if parts.len() > min_root && parts.last() != Some(&"..") {
                    parts.pop();
                } else if !is_unc && !is_rooted && !has_drive {
                    parts.push(seg);
                }
            } else {
                parts.push(seg);
            }
        }
        let mut out = String::with_capacity(raw.len());
        if is_unc {
            out.push_str(r"\\");
        } else if is_rooted {
            out.push('\\');
        }
        out.push_str(&parts.join("\\"));
        if !is_unc
            && !is_rooted
            && out.len() == 2
            && out.as_bytes()[0].is_ascii_alphabetic()
            && out.as_bytes()[1] == b':'
        {
            out.push('\\');
        }
        out.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        let raw = p.to_string_lossy();
        let abs = raw.starts_with('/');
        let mut parts: Vec<&str> = Vec::new();
        for seg in raw.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                if !parts.is_empty() && parts.last() != Some(&"..") {
                    parts.pop();
                } else if !abs {
                    parts.push(seg);
                }
            } else {
                parts.push(seg);
            }
        }
        if abs {
            format!("/{}", parts.join("/"))
        } else {
            parts.join("/")
        }
    }
}

/// 纯内存路径等价判定：绝不调用 `canonicalize` 或任何网络/文件 I/O，确保 UI 线程零阻塞。
pub(crate) fn same(a: &Path, b: &Path) -> bool {
    a == b || normalize_path_for_compare(a) == normalize_path_for_compare(b)
}

fn save_entries(list: &[RecentEntry]) {
    let mut body = String::new();
    for e in list {
        if e.pinned {
            body.push('*');
        }
        body.push_str(&e.path.display().to_string());
        body.push('\n');
    }
    let path = store();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let seq = RECENT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    if std::fs::write(&tmp, &body).is_ok() {
        if std::fs::rename(&tmp, &path).is_err() {
            let replaced = {
                #[cfg(windows)]
                {
                    use std::os::windows::ffi::OsStrExt;
                    use windows_sys::Win32::Storage::FileSystem::{
                        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
                    };
                    let src_w: Vec<u16> =
                        tmp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                    let dst_w: Vec<u16> =
                        path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                    unsafe {
                        MoveFileExW(
                            src_w.as_ptr(),
                            dst_w.as_ptr(),
                            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                        ) != 0
                    }
                }
                #[cfg(not(windows))]
                {
                    false
                }
            };
            if !replaced {
                let _ = std::fs::write(&path, &body);
                let _ = std::fs::remove_file(&tmp);
            }
        }
    } else {
        let _ = std::fs::write(&path, &body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn home_displays_offline_drive_before_its_metadata_worker_replies() {
        let _env = TestEnv::new("home-mapped-drive");
        let path = PathBuf::from(r"Z:\finance\closed.xlsx");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        std::fs::write(store(), format!("{}\n", path.display())).unwrap();
        let (requests, pending) = std::sync::mpsc::sync_channel(1);
        let (answer, results) = std::sync::mpsc::channel();
        app.app.recent_metadata.channels = Some((requests,results));
        let rows = app.ensure_recent_cache();
        assert_eq!(rows[0].path, path);
        assert_eq!(rows[0].size_txt, "—");
        assert_eq!(pending.try_recv().unwrap(), path);
        answer.send((path, "共享盘".into(), String::new())).unwrap();
        app.app.recent_metadata.poll(app.app.recent_cache.as_mut());
        assert_eq!(app.ensure_recent_cache()[0].size_txt, "共享盘");
    }

    /// QA-03.1：LOCALAPPDATA 由守卫指向本次运行专用目录，测试结束自动恢复原值。
    #[test]
    fn touch_moves_to_front_and_dedupes() {
        let env = TestEnv::new("recent");
        let d = env.path("files");
        std::fs::create_dir_all(&d).unwrap();
        let a = d.join("a.xlsx");
        let b = d.join("b.xlsx");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();

        touch(&a);
        touch(&b);
        touch(&a);
        let list = load();
        assert_eq!(list.len(), 2, "同一文件不该重复出现");
        assert!(list[0].ends_with("a.xlsx"), "最近打开的排最前");
    }

    #[test]
    fn recent_store_lives_under_isolated_profile() {
        let env = TestEnv::new("recent-store");
        let d = env.path("files");
        std::fs::create_dir_all(&d).unwrap();
        let a = d.join("a.xlsx");
        std::fs::write(&a, b"x").unwrap();
        touch(&a);
        let store = env.profile().join("CELLAN").join("recent.txt");
        assert!(
            store.is_file(),
            "recent.txt 必须落在本次运行目录：{}",
            store.display()
        );
        let text = std::fs::read_to_string(&store).unwrap();
        assert!(text.contains("a.xlsx"));
    }

    #[test]
    fn offline_network_entries_survive_and_pin_works() {
        let _env = TestEnv::new("recent-pin-network");
        let net_path = PathBuf::from(r"\\offline-nas\finance\report.xlsx");
        let local_a = PathBuf::from(r"C:\nonexistent\local_a.xlsx");
        touch(&local_a);
        touch(&net_path);
        assert!(prune_missing_async(None).is_none());
        assert_eq!(load().len(), 2);

        assert!(toggle_pin(&local_a));
        assert!(is_pinned(&local_a));
        let entries = load_entries();
        assert!(entries[0].pinned && entries[0].path == local_a);
        assert!(!entries[1].pinned && entries[1].path == net_path);

        // Manual prune keeps pinned & UNC network paths.
        assert_eq!(prune_missing_manual(), 0);
        assert_eq!(load().len(), 2);

        // Manual forget removes explicitly.
        forget(&net_path);
        assert_eq!(load().len(), 1);
    }

    #[test]
    fn same_path_pure_memory_normalization_handles_case_slashes_and_verbatim_prefixes() {
        #[cfg(windows)]
        {
            assert!(same(
                Path::new(r"C:\Finance\Q1\Report.xlsx"),
                Path::new(r"c:/finance/q1/report.xlsx"),
            ));
            assert!(same(
                Path::new(r"\\?\C:\Finance\Q1\Report.xlsx"),
                Path::new(r"C:\Finance\Q1\Report.xlsx"),
            ));
            assert!(same(
                Path::new(r"\\?\UNC\nas-srv\Share\Budget.xlsx"),
                Path::new(r"\\NAS-SRV\share\budget.xlsx"),
            ));
            assert!(same(
                Path::new(r"//nas-srv/share/Budget.xlsx"),
                Path::new(r"\\?\UNC\nas-srv\share\.\Budget.xlsx"),
            ));
            assert!(same(
                Path::new(r"C:\Finance\sub\..\Report.xlsx"),
                Path::new(r"C:\Finance\Report.xlsx"),
            ));
            assert!(same(
                Path::new(r"C:\..\Report.xlsx"),
                Path::new(r"c:/Report.xlsx"),
            ));
            // Multi-byte UTF-8 immediately after \\?\ must not panic on byte slice boundaries
            assert!(same(
                Path::new(r"\\?\中文.xlsx"),
                Path::new(r"中文.xlsx"),
            ));
            assert!(!is_network_path(Path::new(r"\\?\中文.xlsx")));
            // Rooted drive-relative path \a\b.xlsx must not collide with relative a\b.xlsx
            assert!(!same(
                Path::new(r"\a\b.xlsx"),
                Path::new(r"a\b.xlsx"),
            ));
            assert!(same(
                Path::new(r"\..\a\b.xlsx"),
                Path::new(r"/a/b.xlsx"),
            ));
            assert!(same(
                Path::new(r"Z:\offline_share\closed.xlsx"),
                Path::new(r"z:/offline_share/closed.xlsx"),
            ));
            assert!(!same(
                Path::new(r"\\offline-nas\finance\a.xlsx"),
                Path::new(r"\\offline-nas\finance\b.xlsx"),
            ));

            // Verbatim prefix classification: \\?\UNC\... is network, \\?\C:\... is local
            assert!(is_network_path(Path::new(r"\\?\UNC\offline-nas\finance\a.xlsx")));
            assert!(is_network_path(Path::new(r"\\offline-nas\finance\a.xlsx")));
            assert!(!is_network_path(Path::new(r"\\?\C:\nonexistent\local.xlsx")));
            assert!(!is_network_path(Path::new(r"C:\nonexistent\local.xlsx")));
        }

        // toggle_pin & forget match across verbatim/slash/case variants without touching SMB/disk
        let _env = TestEnv::new("recent-same-variants");
        let p_unc = PathBuf::from(r"\\offline-nas\finance\Report.xlsx");
        let p_unc_verbatim = PathBuf::from(r"\\?\UNC\OFFLINE-NAS\Finance\report.xlsx");
        touch(&p_unc);
        assert!(toggle_pin(&p_unc_verbatim));
        assert!(is_pinned(&p_unc));
        assert_eq!(load().len(), 1);
        forget(&p_unc_verbatim);
        assert!(load().is_empty());
    }

    #[test]
    fn prune_missing_manual_does_not_hold_io_lock_during_probe_and_async_updates_app() {
        let env = TestEnv::new("recent-prune-nonblocking");
        let existing = env.path("keep.xlsx");
        std::fs::write(&existing, b"ok").unwrap();
        let gone_a = env.path("gone_a.xlsx");
        let gone_b = env.path("gone_b.xlsx");
        let net_p = PathBuf::from(r"\\offline-nas\share\remote.xlsx");

        touch(&existing);
        touch(&gone_a);
        touch(&gone_b);
        touch(&net_p);

        // 1. Hold probe blocked in background; UI-thread load/toggle_pin/touch must NOT block on RECENT_IO_LOCK
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let gone_b_for_probe = gone_b.clone();
        let existing_for_probe = existing.clone();
        let handle = std::thread::spawn(move || {
            let mut signaled = false;
            prune_missing_manual_with(|p| {
                if !signaled {
                    signaled = true;
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
                }
                same(p, &existing_for_probe) || is_network_path(p) || same(p, &gone_b_for_probe) && false
            })
        });

        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("probe started");

        // While probe is stalled, load_entries / toggle_pin / touch must return immediately!
        let t0 = std::time::Instant::now();
        let entries_mid = load_entries();
        assert_eq!(entries_mid.len(), 4);
        assert!(toggle_pin(&gone_b), "pinning concurrently during slow probe must not deadlock");
        let newly_opened = env.path("opened_mid_prune.xlsx");
        touch(&newly_opened);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "UI recent ops must not stall while prune probes filesystem"
        );

        let _ = release_tx.send(());
        let removed = handle.join().expect("prune worker joined");
        assert_eq!(removed, 1, "only unpinned missing gone_a should be removed");
        let after = load();
        assert!(!after.iter().any(|p| same(p, &gone_a)));
        assert!(after.iter().any(|p| same(p, &gone_b)), "concurrently pinned entry must survive");
        assert!(after.iter().any(|p| same(p, &newly_opened)), "concurrently touched entry must survive");
        assert!(after.iter().any(|p| same(p, &net_p)), "network path must survive");

        // 2. Async prune via SheetApp updates tree & status without blocking UI
        let gone_c = env.path("gone_c.xlsx");
        touch(&gone_c);
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.start_prune_missing_recent(&ctx);
        assert!(app.app.recent_manual_prune_rx.is_some());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.app.recent_manual_prune_rx.is_some() {
            app.poll_recent_manual_prune();
            assert!(std::time::Instant::now() < deadline, "async recent prune timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.status.contains("已清理"), "status={}", app.status);
        assert!(!load().iter().any(|p| same(p, &gone_c)));
        assert!(load().iter().any(|p| same(p, &net_p)));
    }
}
