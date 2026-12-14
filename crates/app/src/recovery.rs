//! 后台自动恢复草稿（AutoRecover）：定期把未保存的工作簿（含新建未命名工作簿）
//! 异步写入独立恢复区 `%LOCALAPPDATA%\CELLAN\recovery\`，绝不覆盖原文件。
//! 正常保存或显式放弃更改后清理对应草稿；下次启动时自动发现崩溃残留草稿并提示恢复。

use sheetcore::Workbook;
mod panel;
pub(crate) use panel::PendingRestore;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

/// Process-local index of `(recovery_dir, doc_uid)` pairs for which this process has
/// written, queued, or adopted a recovery draft. Lets `retire(None, uid)` skip 5
/// synchronous `std::fs::remove_file` syscalls on the UI thread on every clean save
/// when no recovery draft was ever written for `uid` (eliminating 5–13ms NTFS spikes
/// inside `poll_save` when healthy autosave keeps `recovery_worker == None`).
static ANY_WRITTEN_RECOVERY_DOC: AtomicBool = AtomicBool::new(false);
static WRITTEN_RECOVERY_DOCS: LazyLock<Mutex<HashSet<(PathBuf, u64)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

#[cfg(test)]
pub(crate) static RETIRE_DISK_REMOVALS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn note_written_recovery_doc(dir: PathBuf, pid: u32, doc_uid: u64) {
    if pid != std::process::id() {
        return;
    }
    WRITTEN_RECOVERY_DOCS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((dir, doc_uid));
    ANY_WRITTEN_RECOVERY_DOC.store(true, Ordering::Release);
}

fn take_written_recovery_doc(dir: &Path, doc_uid: u64) -> bool {
    if !ANY_WRITTEN_RECOVERY_DOC.load(Ordering::Acquire) {
        return false;
    }
    WRITTEN_RECOVERY_DOCS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(dir.to_path_buf(), doc_uid))
}

/// 恢复区里的一条可恢复工作簿元数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryEntry {
    pub token: String,
    pub title: String,
    pub original_path: Option<String>,
    pub saved_unix_secs: u64,
    pub pid: u32,
    pub doc_uid: u64,
    /// 快照文件扩展名（`xlsx` 或 `xlsm`，兼容旧版无此字段的 `.meta` 默认 `xlsx`）
    pub ext: String,
}

impl RecoveryEntry {
    pub fn snapshot_path(&self) -> PathBuf {
        let ext = if self.ext.is_empty() { "xlsx" } else { self.ext.as_str() };
        recovery_dir().join(format!("{}.{ext}", self.token))
    }

    pub fn meta_path(&self) -> PathBuf {
        recovery_dir().join(format!("{}.meta", self.token))
    }

    fn encode_meta(&self) -> String {
        let orig = self.original_path.as_deref().unwrap_or("").replace('\n', " ");
        let title = self.title.replace('\n', " ");
        let ext = if self.ext.is_empty() { "xlsx" } else { self.ext.as_str() };
        format!(
            "token={}\ntitle={}\noriginal_path={}\nsaved_unix_secs={}\npid={}\ndoc_uid={}\next={}\n",
            self.token, title, orig, self.saved_unix_secs, self.pid, self.doc_uid, ext
        )
    }

    fn decode_meta(text: &str) -> Option<Self> {
        let mut token = None;
        let mut title = String::new();
        let mut original_path = None;
        let mut saved_unix_secs = 0u64;
        let mut pid = 0u32;
        let mut doc_uid = 0u64;
        let mut ext = String::from("xlsx");
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match k.trim() {
                "token" => token = Some(v.to_string()),
                "title" => title = v.to_string(),
                "original_path" => {
                    if !v.is_empty() {
                        original_path = Some(v.to_string());
                    }
                }
                "saved_unix_secs" => saved_unix_secs = v.trim().parse().unwrap_or(0),
                "pid" => pid = v.trim().parse().unwrap_or(0),
                "doc_uid" => doc_uid = v.trim().parse().unwrap_or(0),
                "ext" => {
                    let e = v.trim();
                    if e == "xlsx" || e == "xlsm" {
                        ext = e.to_string();
                    }
                }
                _ => {}
            }
        }
        let token = token?;
        let legacy = format!("rec-{pid}-{doc_uid}");
        if token != legacy && token_generation(&token, pid, doc_uid).is_none() {
            return None;
        }
        Some(Self {
            token,
            title,
            original_path,
            saved_unix_secs,
            pid,
            doc_uid,
            ext,
        })
    }
}

pub fn recovery_dir() -> PathBuf {
    crate::debug_flags::app_dir().join("recovery")
}

pub fn make_token(pid: u32, doc_uid: u64) -> String {
    if pid != std::process::id() {
        return format!("rec-{pid}-{doc_uid}");
    }
    static GENERATION: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let generation = GENERATION.get_or_init(current_generation);
    format!("rec-{pid}-{doc_uid}-{generation:016x}")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn token_generation(token: &str, pid: u32, uid: u64) -> Option<u64> {
    let suffix = token.strip_prefix(&format!("rec-{pid}-{uid}-"))?;
    (suffix.len() == 16 && suffix.bytes().all(|v| v.is_ascii_hexdigit()))
        .then(|| u64::from_str_radix(suffix, 16).ok()).flatten()
}

#[cfg(windows)]
fn creation_time(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    let ok = unsafe { GetProcessTimes(handle, created, exited, kernel, user) };
    (ok != 0).then(|| u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
}

fn current_generation() -> u64 {
    #[cfg(windows)]
    if let Some(time) = creation_time(unsafe {
        windows_sys::Win32::System::Threading::GetCurrentProcess()
    }) {
        return time;
    }
    // Fallback cannot collide with a stale draft from an earlier process.
    getrandom::u64().unwrap_or_else(|_| {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64
    })
}

fn draft_owner_alive(entry: &RecoveryEntry) -> bool {
    let pid = entry.pid;
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return entry.token == make_token(pid, entry.doc_uid);
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0;
        let live = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE as u32;
        let created = creation_time(handle);
        CloseHandle(handle);
        if !live { return false }
        if let Some(created) = created {
            if let Some(generation) = token_generation(&entry.token, pid, entry.doc_uid) {
                return generation == created;
            }
            // Legacy drafts lacked the process creation FILETIME. A process
            // which started after the last snapshot cannot own that draft.
            const EPOCH: u64 = 116_444_736_000_000_000;
            return created.saturating_sub(EPOCH) / 10_000_000 <= entry.saved_unix_secs;
        }
        true
    }
    #[cfg(not(windows))]
    false
}

fn replace_file_atomic(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let dst_w: Vec<u16> = dest.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        return Err(std::io::Error::last_os_error());
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, dest)
    }
}

/// 同步写入一份恢复草稿（供单测调用；后台线程使用 `write_recovery_snapshot_owned`）。
#[cfg(test)]
pub fn write_recovery_snapshot(entry: &RecoveryEntry, wb: &Workbook) -> anyhow::Result<()> {
    let dir = recovery_dir();
    note_written_recovery_doc(dir.clone(), entry.pid, entry.doc_uid);
    sheetcore::backup::timeline::protect_directory(&dir)?;
    let mut entry = entry.clone();
    if entry.original_path.is_none()
        && let Ok(text) = std::fs::read_to_string(entry.meta_path())
        && let Some(previous) = RecoveryEntry::decode_meta(&text)
        && previous.token == entry.token
    {
        // A restored workbook deliberately has no writable path. Keep the
        // provenance and macro extension through every subsequent checkpoint.
        entry.original_path = previous.original_path;
        entry.title = previous.title;
        if previous.ext == "xlsm" { entry.ext = previous.ext; }
    }
    let snap = entry.snapshot_path();
    if wb.document_signature_source.is_some() {
        // A signed workbook exports an unsigned copy only to a new path. Publish
        // each completed draft over the previous recovery generation.
        let nonce = getrandom::u64().map_err(|e| anyhow::anyhow!("{e}"))?;
        let draft = dir.join(format!("{}.draft-{nonce:016x}.{}", entry.token, entry.ext));
        sheetcore::xlsx::save_atomic(&draft, wb)?;
        if let Err(error) = replace_file_atomic(&draft, &snap) {
            let _ = std::fs::remove_file(draft);
            return Err(error.into());
        }
    } else {
        sheetcore::xlsx::save_atomic(&snap, wb)?;
    }
    publish_metadata(&entry)
}

/// 后台自动恢复线程专用写盘入口：持有工作簿所有权并在 `save_autosave_snapshot_to_target`
/// 低核预算（单核压缩）下写出恢复草稿，避免定时恢复抢占 8–16 核影响前台交互。
fn write_recovery_snapshot_owned(entry: &RecoveryEntry, wb: Workbook) -> anyhow::Result<()> {
    let dir = recovery_dir();
    sheetcore::backup::timeline::protect_directory(&dir)?;
    let mut entry = entry.clone();
    if entry.original_path.is_none()
        && let Ok(text) = std::fs::read_to_string(entry.meta_path())
        && let Some(previous) = RecoveryEntry::decode_meta(&text)
        && previous.token == entry.token
    {
        entry.original_path = previous.original_path;
        entry.title = previous.title;
        if previous.ext == "xlsm" {
            entry.ext = previous.ext;
        }
    }
    let snap = entry.snapshot_path();
    if wb.document_signature_source.is_some() {
        let nonce = getrandom::u64().map_err(|e| anyhow::anyhow!("{e}"))?;
        let draft = dir.join(format!("{}.draft-{nonce:016x}.{}", entry.token, entry.ext));
        let target = sheetcore::xlsx::SaveTarget::for_workbook(&wb, &draft)?;
        let (_receipt, _wb) = sheetcore::xlsx::save_autosave_snapshot_to_target(&target, wb)?;
        if let Err(error) = replace_file_atomic(&draft, &snap) {
            let _ = std::fs::remove_file(draft);
            return Err(error.into());
        }
    } else {
        let target = sheetcore::xlsx::SaveTarget::for_workbook(&wb, &snap)?;
        let (_receipt, _wb) = sheetcore::xlsx::save_autosave_snapshot_to_target(&target, wb)?;
    }
    publish_metadata(&entry)
}

fn publish_metadata(entry: &RecoveryEntry) -> anyhow::Result<()> {
    use std::io::Write;
    let tmp = entry.meta_path().with_extension("meta.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(entry.encode_meta().as_bytes())?;
    file.sync_all()?;
    drop(file);
    replace_file_atomic(&tmp, &entry.meta_path())?;
    Ok(())
}

/// Publish an indexed draft owned by the new session before consuming the old
/// one. A second crash can occur at any point; at least one index stays valid.
#[cfg(test)]
pub fn adopt_draft(source: &RecoveryEntry, pid: u32, doc_uid: u64) -> anyhow::Result<()> {
    publish_successor(source, pid, doc_uid)?;
    remove_entry(source);
    Ok(())
}

fn publish_successor(source: &RecoveryEntry, pid: u32, doc_uid: u64) -> anyhow::Result<()> {
    let dir = recovery_dir();
    note_written_recovery_doc(dir.clone(), pid, doc_uid);
    sheetcore::backup::timeline::protect_directory(&dir)?;
    let adopted = RecoveryEntry {
        token: make_token(pid, doc_uid), pid, doc_uid, ..source.clone()
    };
    anyhow::ensure!(source.token != adopted.token, "恢复草稿标识冲突");
    let from = source.snapshot_path();
    let to = adopted.snapshot_path();
    // A private local volume normally supports hard links. Copy to an
    // exclusively-created file on volumes where hard links are unavailable.
    if let Err(error) = std::fs::hard_link(&from, &to) {
        if error.kind() == std::io::ErrorKind::AlreadyExists { return Err(error.into()) }
        let mut output = std::fs::OpenOptions::new().write(true).create_new(true).open(&to)?;
        let copied = std::fs::File::open(&from)
            .and_then(|mut input| std::io::copy(&mut input, &mut output))
            .and_then(|_| output.sync_all());
        drop(output);
        if let Err(error) = copied {
            let _ = std::fs::remove_file(&to);
            return Err(error.into());
        }
    }
    if let Err(error) = publish_metadata(&adopted) {
        let _ = std::fs::remove_file(&to);
        return Err(error);
    }
    Ok(())
}

/// 删除指定 token 的恢复草稿与元数据。
pub fn remove_recovery(token: &str) {
    let dir = recovery_dir();
    let _ = std::fs::remove_file(dir.join(format!("{token}.xlsx")));
    let _ = std::fs::remove_file(dir.join(format!("{token}.xlsm")));
    let _ = std::fs::remove_file(dir.join(format!("{token}.meta")));
    let _ = std::fs::remove_file(dir.join(format!("{token}.meta.json")));
    let _ = std::fs::remove_file(dir.join(format!("{token}.meta.tmp")));
}

pub fn remove_for_doc(doc_uid: u64) {
    remove_recovery(&make_token(std::process::id(), doc_uid));
    let _ = take_written_recovery_doc(&recovery_dir(), doc_uid);
}

pub fn retire(worker: Option<&RecoveryWorker>, uid: u64) {
    if !ANY_WRITTEN_RECOVERY_DOC.load(Ordering::Acquire) {
        return;
    }
    let dir = recovery_dir();
    if !take_written_recovery_doc(&dir, uid) {
        return;
    }
    let token = make_token(std::process::id(), uid);
    if let Some(worker) = worker
        && worker.enqueue_remove(token.clone())
    {
        return;
    }
    #[cfg(test)]
    RETIRE_DISK_REMOVALS.fetch_add(1, Ordering::Relaxed);
    remove_recovery(&token);
}

pub fn remove_entry(entry: &RecoveryEntry) {
    remove_recovery(&entry.token);
}

/// 扫描上次异常退出遗留的可恢复草稿（排除当前进程或其他仍在运行的 CELLAN 实例正在写的草稿）。
pub fn scan_orphaned_entries() -> Vec<RecoveryEntry> {
    let dir = recovery_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in rd.flatten() {
        let p = item.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.ends_with(".meta") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Some(entry) = RecoveryEntry::decode_meta(&text) else {
            continue;
        };
        if entry.meta_path() != p || draft_owner_alive(&entry) {
            continue;
        }
        if entry.snapshot_path().is_file() {
            out.push(entry);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
    out.sort_by(|a, b| b.saved_unix_secs.cmp(&a.saved_unix_secs));
    out
}

pub fn build_entry(
    doc_uid: u64,
    title: &str,
    original_path: Option<&Path>,
    has_vba: bool,
) -> RecoveryEntry {
    let pid = std::process::id();
    let is_xlsm = has_vba
        || original_path
            .and_then(|p| p.extension().and_then(|e| e.to_str()))
            .is_some_and(|e| e.eq_ignore_ascii_case("xlsm"));
    RecoveryEntry {
        token: make_token(pid, doc_uid),
        title: title.to_string(),
        original_path: original_path.map(|p| p.display().to_string()),
        saved_unix_secs: now_unix_secs(),
        pid,
        doc_uid,
        ext: if is_xlsm { "xlsm".into() } else { "xlsx".into() },
    }
}

enum WorkerCmd {
    Save(RecoveryEntry, Workbook, u64),
    Remove(String),
}

pub struct RecoveryResult {
    pub doc_uid: u64,
    pub doc_gen: u64,
    pub err: Option<String>,
}

/// 常驻轻量后台写盘线程：把恢复草稿序列化与压缩移出界面线程。
pub struct RecoveryWorker {
    tx: mpsc::Sender<WorkerCmd>,
    rx: mpsc::Receiver<RecoveryResult>,
}

impl RecoveryWorker {
    pub fn new(wake: Option<eframe::egui::Context>) -> Self {
        let (tx, rx_cmd) = mpsc::channel::<WorkerCmd>();
        let (tx_res, rx) = mpsc::channel::<RecoveryResult>();
        let _ = std::thread::Builder::new()
            .name("cellan-recovery".into())
            .spawn(move || {
                while let Ok(cmd) = rx_cmd.recv() {
                    match cmd {
                        WorkerCmd::Save(entry, wb, doc_gen) => {
                            let doc_uid = entry.doc_uid;
                            let _prio = crate::recalc_sched::ThreadPriorityGuard::automatic_backup();
                            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                write_recovery_snapshot_owned(&entry, wb)
                            }));
                            drop(_prio);
                            crate::recalc_sched::collect_current_thread_heap();
                            let err = match res {
                                Ok(Ok(())) => None,
                                Ok(Err(e)) => Some(format!("{e:#}")),
                                Err(_) => Some("自动恢复写入线程异常".into()),
                            };
                            let _ = tx_res.send(RecoveryResult {
                                doc_uid,
                                doc_gen,
                                err,
                            });
                            if let Some(ctx) = &wake { ctx.request_repaint(); }
                        }
                        WorkerCmd::Remove(token) => {
                            remove_recovery(&token);
                        }
                    }
                }
            });
        Self { tx, rx }
    }

    pub fn enqueue_save(&self, entry: RecoveryEntry, wb: Workbook, doc_gen: u64) -> bool {
        let pid = entry.pid;
        let uid = entry.doc_uid;
        let sent = self.tx.send(WorkerCmd::Save(entry, wb, doc_gen)).is_ok();
        if sent {
            note_written_recovery_doc(recovery_dir(), pid, uid);
        }
        sent
    }

    pub fn poll_results(&self) -> Vec<RecoveryResult> {
        let mut out = Vec::new();
        while let Ok(r) = self.rx.try_recv() {
            out.push(r);
        }
        out
    }

    pub fn enqueue_remove(&self, token: String) -> bool {
        self.tx.send(WorkerCmd::Remove(token)).is_ok()
    }
}

impl Default for RecoveryWorker {
    fn default() -> Self {
        Self::new(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::{Cell, Value};

    // The parent starts just this test in an isolated TestEnv, waits for a
    // durable checkpoint, and terminates the process without Rust destructors.
    #[test]
    fn crash_process_helper() {
        let Ok(mode) = std::env::var("CELLAN_TEST_DRAFT_PHASE") else { return };
        let ready = PathBuf::from(std::env::var_os("CELLAN_TEST_DRAFT_READY").unwrap());
        assert!(ready.starts_with(crate::test_env::run_root()));
        assert!(recovery_dir().starts_with(crate::test_env::run_root()));
        match mode.as_str() {
            "edit" => {
                let mut wb = Workbook::new_blank();
                wb.sheet_mut(0).set(0,0,Cell {value:Value::Number(127.0),formula:None});
                let entry = build_entry(311,"未命名测试",None,false);
                write_recovery_snapshot(&entry,&wb).unwrap();
            }
            "restore" => {
                let old = scan_orphaned_entries().pop().unwrap();
                let path = old.snapshot_path();
                let mut wb = sheetcore::xlsx::load(&path).unwrap();
                sheetcore::xlsx::detach_as_base_package(&mut wb,&path).unwrap();
                adopt_draft(&old,std::process::id(),312).unwrap();
            }
            _ => panic!("unknown test phase"),
        }
        std::fs::write(ready,b"ready").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(20));
    }

    #[test]
    fn recovery_scan_after_two_terminated_processes_keeps_the_unnamed_draft() {
        let env = TestEnv::new("second-crash-process");
        for phase in ["edit","restore"] {
            let ready = env.path(phase);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","recovery::tests::crash_process_helper","--nocapture"])
                .env("CELLAN_TEST_DRAFT_PHASE",phase)
                .env("CELLAN_TEST_DRAFT_READY",&ready)
                .spawn().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !ready.exists() && std::time::Instant::now() < deadline {
                if child.try_wait().unwrap().is_some() { break }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let _ = child.kill();
            let exit = child.wait().unwrap();
            assert!(ready.exists() && !exit.success(), "failed to terminate test phase {phase}");
        }
        sheetcore::xlsx::cleanup_stale_workbook_temp_dirs();
        let entries = scan_orphaned_entries();
        assert_eq!(entries.len(),1);
        assert!(entries[0].original_path.is_none());
        assert_eq!(sheetcore::xlsx::load(&entries[0].snapshot_path()).unwrap().sheet(0).value(0,0), Value::Number(127.0));
    }

    #[test]
    fn draft_survives_a_second_crash_before_save_as_or_next_tick() {
        let env = TestEnv::new("recovery-adoption");
        for (uid, named) in [(7,false),(8,true)] {
            let original = env.path("finance.xlsx");
            let mut wb = Workbook::new_blank();
            if named {
                sheetcore::xlsx::save_atomic(&original, &wb).unwrap();
                wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
                    password: "test-password".into(), spin: 1000,
                });
            }
            wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("draft".into()), formula: None });
            let entry = RecoveryEntry {
                token: make_token(0, uid), title: "草稿".into(),
                original_path: named.then(|| original.display().to_string()),
                saved_unix_secs: 1, pid: 0, doc_uid: uid, ext: "xlsx".into(),
            };
            write_recovery_snapshot(&entry,&wb).unwrap();
            let original_bytes = std::fs::read(entry.snapshot_path()).unwrap();
            // Use another dead process identity to model an immediate second kill.
            adopt_draft(&entry, 0, uid + 100).unwrap();
            let surviving = scan_orphaned_entries().pop().unwrap();
            assert_eq!(surviving.doc_uid, uid + 100);
            assert_eq!(surviving.original_path, entry.original_path);
            assert!(!entry.meta_path().exists());
            assert_eq!(std::fs::read(surviving.snapshot_path()).unwrap(), original_bytes);
            let path = surviving.snapshot_path();
            let loaded = if named {
                assert!(sheetcore::crypto::needs_password(&path));
                assert_eq!(sheetcore::xlsx::load(&original).unwrap().sheet(0).value(0,0),Value::Empty);
                sheetcore::xlsx::load_with_password(&path,"test-password").unwrap()
            } else { sheetcore::xlsx::load(&path).unwrap() };
            assert_eq!(loaded.sheet(0).value(0,0),Value::Text("draft".into()));
            let mut later = surviving.clone();
            later.original_path = None;
            later.title = "new unsaved tab".into();
            let mut edited = loaded;
            sheetcore::xlsx::detach_as_base_package(&mut edited, &path).unwrap();
            edited.sheet_mut(0).set(0, 0, Cell { value: Value::Number(77.0), formula: None });
            write_recovery_snapshot(&later, &edited).unwrap();
            let saved_again = scan_orphaned_entries().pop().unwrap();
            assert_eq!(saved_again.original_path, entry.original_path);
            assert_eq!(saved_again.title, entry.title);
            remove_entry(&surviving);
        }
    }

    #[test]
    fn reused_pid_and_document_number_cannot_hide_or_retire_older_drafts() {
        let _env = TestEnv::new("reused-recovery-pid");
        let current = build_entry(7, "current", None, false);
        let pid = current.pid;
        let wb = Workbook::new_blank();
        let mut old = current.clone();
        old.token = format!("rec-{pid}-7-0000000000000000");
        write_recovery_snapshot(&old, &wb).unwrap();
        let mut legacy = old.clone();
        legacy.token = format!("rec-{pid}-7");
        write_recovery_snapshot(&legacy, &wb).unwrap();
        write_recovery_snapshot(&current, &wb).unwrap();
        let found = scan_orphaned_entries();
        assert_eq!(found.len(), 2);
        assert!(found.contains(&legacy) && found.contains(&old));
        remove_for_doc(7);
        assert!(!current.snapshot_path().exists());
        assert!(old.snapshot_path().exists() && legacy.snapshot_path().exists());
    }

    #[test]
    fn recovery_snapshot_and_orphan_scan_isolated_in_test_env() {
        let _env = TestEnv::new("recovery-unit");
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("未命名草稿".into()),
                formula: None,
            },
        );
        // Simulate a dead process (pid = 0) so orphan scanner picks it up.
        let entry = RecoveryEntry {
            token: "rec-0-42".into(),
            title: "未命名.xlsx".into(),
            original_path: None,
            saved_unix_secs: 1_700_000_000,
            pid: 0,
            doc_uid: 42,
            ext: "xlsx".into(),
        };
        write_recovery_snapshot(&entry, &wb).unwrap();
        let found = scan_orphaned_entries();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].token, "rec-0-42");
        assert!(found[0].original_path.is_none());

        let loaded = sheetcore::xlsx::load(&found[0].snapshot_path()).unwrap();
        assert_eq!(loaded.sheet(0).value(0, 0), Value::Text("未命名草稿".into()));

        remove_recovery(&entry.token);
        assert!(scan_orphaned_entries().is_empty());
    }

    #[test]
    fn retire_skips_disk_syscalls_for_never_written_docs_and_cleans_written_or_adopted_drafts() {
        use std::time::{Duration, Instant};

        let _env = TestEnv::new("recovery-retire-skip-unwritten");
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );

        // 1. Retiring a doc_uid that never wrote or adopted a recovery draft must do ZERO
        //    synchronous disk removals even when `worker` is `None`.
        let before = RETIRE_DISK_REMOVALS.load(Ordering::Relaxed);
        retire(None, 50_001);
        assert_eq!(
            RETIRE_DISK_REMOVALS.load(Ordering::Relaxed),
            before,
            "never-written doc_uid must skip synchronous fs::remove_file syscalls in retire(None)"
        );

        // 2. Writing a draft for sibling doc_uid 50_002 still leaves 50_001 syscall-free,
        //    while retiring 50_002 cleans up its files and resets tracking for subsequent saves.
        let entry2 = build_entry(50_002, "draft2.xlsx", None, false);
        write_recovery_snapshot(&entry2, &wb).unwrap();
        assert!(entry2.snapshot_path().exists() && entry2.meta_path().exists());

        let before2 = RETIRE_DISK_REMOVALS.load(Ordering::Relaxed);
        retire(None, 50_001);
        assert_eq!(
            RETIRE_DISK_REMOVALS.load(Ordering::Relaxed),
            before2,
            "unrelated sibling draft must not cause synchronous removal syscalls for doc 50_001"
        );
        assert!(entry2.snapshot_path().exists());

        retire(None, 50_002);
        assert_eq!(RETIRE_DISK_REMOVALS.load(Ordering::Relaxed), before2 + 1);
        assert!(!entry2.snapshot_path().exists() && !entry2.meta_path().exists());

        // Subsequent clean autosave on 50_002 must again skip disk syscalls.
        retire(None, 50_002);
        assert_eq!(RETIRE_DISK_REMOVALS.load(Ordering::Relaxed), before2 + 1);

        // 3. Adopting an orphaned crash draft (`publish_successor` with current pid) into
        //    doc_uid 50_003 must track it so `retire(None, 50_003)` deletes it cleanly on save.
        let orphan = RecoveryEntry {
            token: "rec-0-50003".into(),
            title: "orphan.xlsx".into(),
            original_path: None,
            saved_unix_secs: 1_700_000_000,
            pid: 0,
            doc_uid: 50_003,
            ext: "xlsx".into(),
        };
        write_recovery_snapshot(&orphan, &wb).unwrap();
        adopt_draft(&orphan, std::process::id(), 50_003).unwrap();
        let adopted_entry = build_entry(50_003, "orphan.xlsx", None, false);
        assert!(adopted_entry.snapshot_path().exists() && adopted_entry.meta_path().exists());

        let before3 = RETIRE_DISK_REMOVALS.load(Ordering::Relaxed);
        retire(None, 50_003);
        assert_eq!(RETIRE_DISK_REMOVALS.load(Ordering::Relaxed), before3 + 1);
        assert!(!adopted_entry.snapshot_path().exists() && !adopted_entry.meta_path().exists());

        // 4. Draft written via `RecoveryWorker::enqueue_save` is removed both via `retire(Some)`
        //    and via `retire(None)` fallback if the worker was later dropped/restarted.
        let worker = RecoveryWorker::new(None);
        let entry4 = build_entry(50_004, "worker.xlsx", None, false);
        assert!(worker.enqueue_save(entry4.clone(), wb.clone(), 1));
        let dl = Instant::now() + Duration::from_secs(10);
        while worker.poll_results().is_empty() {
            assert!(Instant::now() < dl, "worker save timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(entry4.snapshot_path().exists());
        retire(Some(&worker), 50_004);
        let dl2 = Instant::now() + Duration::from_secs(10);
        while entry4.snapshot_path().exists() {
            assert!(Instant::now() < dl2, "async worker retire did not remove draft");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Write again via worker, then simulate worker drop -> `retire(None)` must still delete!
        assert!(worker.enqueue_save(entry4.clone(), wb, 2));
        let dl3 = Instant::now() + Duration::from_secs(10);
        while worker.poll_results().is_empty() {
            assert!(Instant::now() < dl3, "second worker save timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(worker);
        assert!(entry4.snapshot_path().exists());
        let before4 = RETIRE_DISK_REMOVALS.load(Ordering::Relaxed);
        retire(None, 50_004);
        assert_eq!(RETIRE_DISK_REMOVALS.load(Ordering::Relaxed), before4 + 1);
        assert!(!entry4.snapshot_path().exists() && !entry4.meta_path().exists());
    }
}
