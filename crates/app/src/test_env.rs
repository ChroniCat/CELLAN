//! 测试环境守卫：一次测试一个专用目录（QA-03.1）。
//!
//! 测试不得读写真实用户目录（`%LOCALAPPDATA%\CELLAN`）或系统临时目录，也不得继承
//! 开发机上残留的 `SC_*` 探针变量。守卫在构造时：
//!
//! 1. 取 `ENV_LOCK`，让所有改进程环境变量的测试串行；
//! 2. 把 `TEMP`/`TMP` 指向 `<base>/<pid>-<n>-<tag>`，`LOCALAPPDATA` 指向其 `profile/`；
//! 3. 清空全部继承的 `SC_*`；
//! 4. Drop 时逐项恢复原值，并且只在目录确实位于本次运行的 base 之下时才删除它。
//!
//! 需要探针变量的测试必须用 [`TestEnv::sc`] 显式设置（allowlist），Drop 时一并清掉。

use std::cell::RefCell;
use std::ffi::OsString;
use std::rc::{Rc, Weak};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::MutexGuard;

static SEQ: AtomicU64 = AtomicU64::new(0);
static ENV_GEN: AtomicU64 = AtomicU64::new(0);

/// 进程测试环境变量代数计数器：每次 `TestEnv` / `EnvTxn` 修改环境变量时递增，
/// 供 `debug_flags` 在测试里以单次原子读同步缓存。
pub fn env_gen() -> u64 {
    ENV_GEN.load(Ordering::Acquire)
}

pub fn bump_env_gen() {
    ENV_GEN.fetch_add(1, Ordering::AcqRel);
}

/// Test setup must address the requested sheet exactly. Workbook::sheet_mut
/// clamps a missing index to the last sheet, which can silently seed a control
/// sheet instead of its intended peer in a multi-sheet regression.
pub(crate) trait FixtureSheets {
    #[track_caller]
    fn fixture_sheet_mut(&mut self, sheet: usize) -> &mut sheetcore::Sheet;
}

impl FixtureSheets for sheetcore::Workbook {
    fn fixture_sheet_mut(&mut self, sheet: usize) -> &mut sheetcore::Sheet {
        let count = self.sheets.len();
        self.sheets
            .get_mut(sheet)
            .unwrap_or_else(|| panic!("missing fixture sheet {sheet} in workbook with {count} sheets"))
    }
}

/// 一次测试的隔离环境。存活期间 TEMP/TMP/LOCALAPPDATA 都指向它自己的目录。
pub struct TestEnv(Rc<Profile>);

thread_local! {
    // 仅同一测试线程上的应用共享目录。弱引用不会把环境锁延长到线程退出。
    static CURRENT: RefCell<Weak<Profile>> = const { RefCell::new(Weak::new()) };
    // Only spawn_scoped can lend its profile to another thread. Other tests
    // still have to acquire ENV_LOCK, even if the process variables are set.
    static IN_PARENT_PROFILE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct Profile {
    root: PathBuf,
    base: PathBuf,
    saved: Vec<(&'static str, Option<OsString>)>,
    /// 由 [`EnvTxn`] 移交的「进入测试前的原值」：随守卫一起还原。
    extra: Vec<(String, Option<OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

/// 测试根目录：**不能**用 `std::env::temp_dir()`——并行测试里别人随时会把 TEMP
/// 换成自己的隔离目录，路径就会嵌套到别人的根下面，别人一 drop 就整个被删。
/// 跟随 Cargo 目标目录，避免另行指定构建盘时仍向源码盘写入。
pub fn run_root() -> PathBuf {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        // 用 parent() 逐级上退，不要写 "../../"：路径里留 ".." 会和
        // `std::env::temp_dir()` 的规范路径比不相等（路径带不带 .. 语义相同但字节不同）。
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace = manifest.parent().and_then(Path::parent).unwrap_or(manifest);
        let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from)
            .or_else(|| option_env!("CARGO_TARGET_DIR").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("target"));
        let p = workspace.join(target).join("test-tmp");
        std::fs::create_dir_all(&p).unwrap_or_else(|e| panic!("建测试根失败 {}: {e}", p.display()));
        p
    })
    .clone()
}

fn sc_names() -> Vec<OsString> {
    std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| k.as_encoded_bytes().get(..3).is_some_and(|s| s.eq_ignore_ascii_case(b"SC_")))
        .collect()
}

fn set_var(key: &str, value: &Path) {
    // SAFETY: 全程持有 ENV_LOCK，本进程内没有其它线程同时读写这些变量。
    unsafe { std::env::set_var(key, value) };
}

impl TestEnv {
    pub fn new(tag: &str) -> Self {
        assert!(!IN_PARENT_PROFILE.get(), "a child cannot replace its parent test profile");
        assert!(CURRENT.with(|slot| slot.borrow().strong_count() == 0),
                "drop the previous test applications and environment before creating {tag}");
        Self::building(crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner()), tag, Vec::new())
    }

    /// 在构造应用、读取偏好之前调用。没有显式守卫的旧测试也使用私有目录。
    /// 同一个用例可有多个窗口，清理时必须等最后一个应用析构完成。
    pub(crate) fn for_app() -> Option<Self> {
        if IN_PARENT_PROFILE.get() {
            // The scope borrows the owning guard through all worker exits.
            return None;
        }
        Some(CURRENT.with(|slot| slot.borrow().upgrade()).map(Self)
            .unwrap_or_else(|| Self::new("app")))
    }

    /// Set up all probe variables before spawning. Only the parent owns the
    /// lock, restores the process environment and removes the shared profile.
    pub(crate) fn spawn_scoped<'s, 'env: 's, T: Send + 's>(
        &'s self,
        scope: &'s std::thread::Scope<'s, 'env>,
        f: impl FnOnce() -> T + Send + 's,
    ) -> std::thread::ScopedJoinHandle<'s, T> {
        scope.spawn(move || {
            IN_PARENT_PROFILE.set(true);
            f()
        })
    }

    /// 用调用方已经持有的 `ENV_LOCK` 构造。测试要「先写哨兵值再构造守卫」时必须走这里：
    /// 先锁、再写、再把同一个 guard 交进来，中间没有放锁窗口，也就没有别的测试线程
    /// 插进来改 TEMP/TMP/LOCALAPPDATA 的竞态。
    fn building(
        lock: MutexGuard<'static, ()>,
        tag: &str,
        extra: Vec<(String, Option<OsString>)>,
    ) -> Self {
        let base = run_root();
        let root = new_directory(&base, "", tag);
        std::fs::create_dir(root.join("profile"))
            .unwrap_or_else(|e| panic!("建测试目录失败 {}: {e}", root.display()));

        for key in sc_names() {
            // SAFETY: 同上，ENV_LOCK 已持有。
            unsafe { std::env::remove_var(&key) };
        }
        let saved = ["TEMP", "TMP", "LOCALAPPDATA"]
            .iter()
            .map(|k| (*k, std::env::var_os(k)))
            .collect::<Vec<_>>();
        for (key, _) in saved.iter() {
            set_var(key, &root);
        }
        set_var("LOCALAPPDATA", &root.join("profile"));
        bump_env_gen();

        if std::env::var_os("SC_ENV_TRACE").is_some() {
            eprintln!("[env-new] {:?} root={} TEMP={:?}", std::thread::current().id(), root.display(), std::env::var_os("TEMP"));
        }
        let profile = Rc::new(Profile { root, base, saved, extra, _lock: lock });
        CURRENT.with(|slot| *slot.borrow_mut() = Rc::downgrade(&profile));
        Self(profile)
    }

    /// For tests that interact with controls by their visible Chinese labels.
    /// Restore the previous language and theme before releasing ENV_LOCK.
    pub(crate) fn chinese_controls(&self) -> impl Drop {
        struct Restore(crate::i18n::AppLang, crate::theme::AppTheme);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::i18n::set_current_lang(self.0);
                crate::theme::set_current_theme(self.1);
            }
        }
        let saved = Restore(crate::i18n::current_lang(), crate::theme::current_theme());
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        saved
    }

    /// 本次测试的根目录（TEMP/TMP 指向这里）
    pub fn root(&self) -> &Path {
        &self.0.root
    }

    /// 模拟 `%LOCALAPPDATA%` 的目录（recent.txt / ui.ini / views 都在这里）
    pub fn profile(&self) -> PathBuf {
        self.0.root.join("profile")
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.0.root.join(rel)
    }

    /// 仅显式请求留样时，将本次守卫内的合成工作簿复制到当前工作树的独立批次。
    pub(crate) fn retain_xlsx(&self, key: &str, file: &Path) {
        use std::fs;
        let Some(value) = std::env::var_os("CELLAN_TEST_XLSX_PACK") else { return };
        let token = value.to_str().expect("CELLAN_TEST_XLSX_PACK must be ASCII");
        assert!(
            token.len() == 12 && token.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "expected a 12-character lowercase hex pack token",
        );
        assert!(
            !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid retained workbook key",
        );

        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap().parent().unwrap().canonicalize().unwrap();
        let target = workspace.join("target");
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert!(exe.starts_with(&target), "use this workspace's test binary");
        let private = self.root().canonicalize().unwrap();
        assert_eq!(private.parent().unwrap(), target.join("test-tmp"));
        let source = file.canonicalize().unwrap();
        assert!(source.starts_with(&private) && source.is_file());
        assert_eq!(source.extension().and_then(|s| s.to_str()), Some("xlsx"));

        let pack = target.join("test-xlsx").join(format!("t{token}"));
        let id = pack.join("run.id");
        let folder = pack.join("candidate");
        assert_eq!(id.canonicalize().unwrap(), id);
        assert_eq!(folder.canonicalize().unwrap(), folder);
        assert_eq!(fs::read_to_string(id).unwrap(), token);
        assert!(
            matches!(fs::symlink_metadata(pack.join("seal.json")),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "sealed or unavailable capture directory",
        );
        let revision = option_env!("CELLAN_BUILD_COMMIT").expect("test build needs a commit");
        let mut input = fs::File::open(source).unwrap();
        let size = input.metadata().unwrap().len();
        assert_ne!(size, 0);
        let mut output = fs::OpenOptions::new().write(true).create_new(true)
            .open(folder.join(format!("{key}.xlsx"))).unwrap();
        assert_eq!(std::io::copy(&mut input, &mut output).unwrap(), size);
        assert_eq!(input.metadata().unwrap().len(), size);
        output.sync_all().unwrap();
        println!("\n[xlsx-pack] {token} {revision} {key} {size}");
    }

    /// 进入测试前的环境快照（测试要核对「Drop 后是否还原」，必须用这份，
    /// 不能在锁外自己读——锁外读到的可能是别的测试正在用的临时根）。
    pub fn entry_value(&self, key: &str) -> Option<OsString> {
        self.0.extra.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.clone())
    }

    /// 显式允许一个 `SC_*` 探针变量（只在本次测试期间有效，Drop 后不会残留）
    pub fn sc(&self, name: &str, value: &str) {
        assert!(name.starts_with("SC_"), "只允许 SC_* 探针：{name}");
        // SAFETY: 持有 ENV_LOCK。
        unsafe { std::env::set_var(name, value) };
        bump_env_gen();
    }
}

/// 只创建独立的夹具目录。调用方负责收尾，不改进程环境变量。
pub fn scratch(tag: &str) -> PathBuf {
    new_directory(&run_root(), "scratch-", tag)
}

fn new_directory(base: &Path, prefix: &str, tag: &str) -> PathBuf {
    let safe: String = tag
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    // A previous run may have terminated before cleanup. Even after PID reuse
    // never adopt or clean another run's directory.
    loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("{prefix}{}-{n}-{safe}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("建测试目录失败 {}: {e}", dir.display()),
        }
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        // 与保存回执分开的历史和审计写入仍属于本轮目录。
        let history_done = crate::document_tasks::drain_async_legacy_timeline(
            std::time::Duration::from_secs(30),
        );
        crate::audit_store::flush_background_watermarks();
        // 先还原「构造时看到的」（可能是测试自己写的哨兵），最后用 extra 覆盖成
        // 「进入测试前的原值」——顺序反了就会把进程留在哨兵路径上。
        for (key, value) in self.saved.iter() {
            match value {
                Some(v) => unsafe { std::env::set_var(key, v) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
        for (key, value) in self.extra.iter() {
            match value {
                Some(v) => unsafe { std::env::set_var(key, v) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
        for key in sc_names() {
            // SAFETY: 仍持有 ENV_LOCK（字段 drop 顺序：先执行本函数，再释放 _lock）。
            unsafe { std::env::remove_var(&key) };
        }
        bump_env_gen();
        // 只删自己建的目录：必须是 base 的子路径，且不等于 base 本身。
        if history_done && self.root.starts_with(&self.base) && self.root != self.base {
            let _ = std::fs::remove_dir_all(&self.root);
        }
        assert!(history_done || std::thread::panicking(), "history worker stalled");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_sheet_requires_the_requested_index_without_redirecting_writes() {
        let _env = TestEnv::new("strict-fixture-sheet");
        let mut book = sheetcore::Workbook::new_blank();
        book.fixture_sheet_mut(0).name = "Control".into();
        let missing = book.sheets.len();
        let previous = book.sheet(missing - 1).name.clone();
        let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            book.fixture_sheet_mut(missing).name = "Unexpected".into();
        }))
        .expect_err("a missing fixture must not select the last sheet");
        let message = error.downcast_ref::<String>().unwrap();
        assert!(message.contains(&format!("missing fixture sheet {missing}")));
        assert_eq!(book.sheet(missing - 1).name, previous);
        assert_eq!(book.sheet(0).name, "Control");
    }

    fn sentinel(tag: &str) -> (OsString, OsString, OsString) {
        let root = std::env::temp_dir().join(format!("sn-sentinel-{tag}"));
        let _ = std::fs::create_dir_all(&root);
        (
            root.clone().into_os_string(),
            root.clone().into_os_string(),
            root.join("profile").into_os_string(),
        )
    }

    /// 一次「改进程环境变量」的完整事务，全程 RAII：
    /// 先在锁内保存原值，再交给 [`TestEnv`] 随守卫一起还原——测试 panic 也不会把
    /// 进程环境留在哨兵值上。**保存原值必须在拿到锁之后**，否则可能存到别的测试的临时根。
    struct EnvTxn {
        guard: Option<MutexGuard<'static, ()>>,
        saved: Option<Vec<(String, Option<OsString>)>>,
    }

    impl EnvTxn {
        fn begin(keys: &[&'static str]) -> Self {
            let guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = keys.iter().map(|k| (k.to_string(), std::env::var_os(k))).collect();
            Self { guard: Some(guard), saved: Some(saved) }
        }

        fn set(&self, key: &'static str, value: &str) {
            // SAFETY: 本事务持有 ENV_LOCK
            unsafe { std::env::set_var(key, value) };
            bump_env_gen();
        }

        /// 写哨兵值并交出守卫；原值挂到 TestEnv 上，Drop 时按「先 extra 后三项」还原。
        fn env(mut self, tag: &str, sentinels: &[(&'static str, PathBuf)]) -> TestEnv {
            let guard = self.guard.take().expect("事务已交出");
            for (k, v) in sentinels {
                // SAFETY: 仍持有 ENV_LOCK
                unsafe { std::env::set_var(k, v) };
            }
            TestEnv::building(guard, tag, self.saved.take().unwrap_or_default())
        }
    }

    impl Drop for EnvTxn {
        fn drop(&mut self) {
            // 只有还没交给 TestEnv 的情况才需要在这里还原（panic 早退也走这里）。
            if let Some(saved) = self.saved.take() {
                for (k, v) in saved {
                    match v {
                        Some(v) => unsafe { std::env::set_var(&k, v) },
                        None => unsafe { std::env::remove_var(&k) },
                    }
                }
                bump_env_gen();
            }
        }
    }

    #[test]
    fn retain_xlsx_without_pack_ignores_even_a_missing_source() {
        const KEY: &str = "CELLAN_TEST_XLSX_PACK";
        let guard = EnvTxn::begin(&[KEY]);
        // SAFETY: EnvTxn holds ENV_LOCK and restores the saved value after the guard.
        unsafe { std::env::remove_var(KEY) };
        let env = guard.env("xlsx-disabled", &[]);
        let missing = env.path("never-created.xlsx");
        env.retain_xlsx("unused", &missing);
        assert!(!missing.exists());
    }

    #[test]
    fn retain_xlsx_rejects_paths_as_tokens_or_output_keys() {
        const KEY: &str = "CELLAN_TEST_XLSX_PACK";
        for (token, key, reason) in [
            ("../bad/token", "good", "expected a 12-character lowercase hex pack token"),
            ("0123456789ab", "bad/key", "invalid retained workbook key"),
        ] {
            let guard = EnvTxn::begin(&[KEY]);
            guard.set(KEY, token);
            let env = guard.env("xlsx-invalid", &[]);
            let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                env.retain_xlsx(key, &env.path("never-read.xlsx"));
            })).expect_err("a path must be rejected before any IO");
            let message = err.downcast_ref::<&str>().copied()
                .or_else(|| err.downcast_ref::<String>().map(String::as_str)).unwrap();
            assert!(message.contains(reason), "{message}");
        }
    }

    #[test]
    fn isolates_temp_and_restores_after_drop() {
        // 入口原值由事务在锁内取；这里不能在锁外先读（可能读到别的测试正在用的根）。
        let txn = EnvTxn::begin(&["TEMP", "TMP", "LOCALAPPDATA"]);
        let (temp, tmp, la) = sentinel("restore");
        let env = txn.env(
            "restore",
            &[
                ("TEMP", PathBuf::from(&temp)),
                ("TMP", PathBuf::from(&tmp)),
                ("LOCALAPPDATA", PathBuf::from(&la)),
            ],
        );
        let root = env.root().to_path_buf();
        assert_eq!(std::env::temp_dir(), root, "TEMP/TMP 必须指向本次运行目录");
        assert_eq!(
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            Some(env.profile()),
            "LOCALAPPDATA 必须在本次运行目录下"
        );
        std::fs::write(env.path("probe.txt"), b"x").unwrap();
        assert!(env.path("probe.txt").is_file());
        // 锁内取得的入口快照，作为 Drop 后的比对基准
        let want = (
            env.entry_value("TEMP"),
            env.entry_value("TMP"),
            env.entry_value("LOCALAPPDATA"),
        );
        drop(env);

        assert!(!root.exists(), "Drop 后必须删掉本次运行目录：{}", root.display());
        let after = {
            let _g = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            (
                std::env::var_os("TEMP"),
                std::env::var_os("TMP"),
                std::env::var_os("LOCALAPPDATA"),
            )
        };
        assert_eq!(after, want, "TEMP/TMP/LOCALAPPDATA 必须还原成进入测试前的值");
    }

    #[test]
    fn clears_inherited_probe_vars_and_does_not_restore_them() {
        let txn = EnvTxn::begin(&["SC_B1", "SC_DUMP"]);
        txn.set("SC_B1", "F:/Finance/work/should-never-run");
        txn.set("SC_DUMP", "C:/somewhere/else.txt");
        let env = txn.env("sc-clear", &[]);
        assert!(std::env::var_os("SC_B1").is_none(), "继承的 SC_B1 必须清掉");
        assert!(std::env::var_os("SC_DUMP").is_none(), "继承的 SC_DUMP 必须清掉");
        env.sc("SC_DUMP", "allowed.txt");
        assert_eq!(std::env::var("SC_DUMP").unwrap(), "allowed.txt");
        drop(env);

        let leftovers = {
            let _g = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            (std::env::var_os("SC_B1"), std::env::var_os("SC_DUMP"))
        };
        assert!(leftovers.0.is_none(), "SC_* 不得在测试后残留");
        assert!(leftovers.1.is_none(), "SC_* 不得在测试后残留");
    }

    #[test]
    fn drop_only_removes_the_guard_own_directory() {
        let env = TestEnv::new("base-check");
        let base = env.0.base.clone();
        let root = env.root().to_path_buf();
        std::fs::create_dir_all(&base).unwrap();
        let marker = base.join("shared-marker.txt");
        std::fs::write(&marker, b"keep").unwrap();
        drop(env);
        assert!(!root.exists(), "本次运行目录要删");
        assert!(marker.is_file(), "共享 base 与其它运行的文件不能被删");
        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn each_guard_gets_its_own_directory() {
        let a = TestEnv::new("unique-a");
        let a_root = a.root().to_path_buf();
        drop(a);
        let b = TestEnv::new("unique-b");
        assert_ne!(a_root, b.root());
        assert!(!a_root.exists());
    }

    #[cfg(windows)]
    #[test]
    fn sc_probe_case_variants_cleared_on_entry_and_drop() {
        let keys = ["TEMP", "TMP", "LOCALAPPDATA"];
        let mut observed = Vec::new();
        for key in ["SC_SAVE_AS", "Sc_Save_As", "sc_save_as"] {
            let txn = EnvTxn::begin(&keys);
            let before = keys.map(std::env::var_os);
            // Windows keeps the original name spelling if only its value changes.
            // SAFETY: EnvTxn holds ENV_LOCK until the guard takes ownership.
            unsafe { std::env::remove_var("SC_SAVE_AS") };
            txn.set(key, "never-run.xlsx");
            let inherited = std::env::var_os("SC_SAVE_AS");
            let env = txn.env("sc-case", &[]);
            let entry = std::env::var_os("SC_SAVE_AS");
            // Exercise Drop independently even when the entry filter succeeds.
            // SAFETY: TestEnv still holds ENV_LOCK.
            unsafe { std::env::remove_var(key) };
            unsafe { std::env::set_var(key, "drop-only.xlsx") };
            bump_env_gen();
            drop(env);
            let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let exit = std::env::var_os("SC_SAVE_AS");
            let after = keys.map(std::env::var_os);
            // Keep the old failing implementation from leaking this marker.
            // SAFETY: the lock was reacquired before reading or clearing the residual value.
            unsafe { std::env::remove_var("SC_SAVE_AS") };
            bump_env_gen();
            observed.push((key, inherited, entry, exit, before == after));
        }
        for (key, inherited, entry, exit, restored) in observed {
            assert_eq!(inherited, Some(OsString::from("never-run.xlsx")), "{key}");
            assert!(entry.is_none(), "inherited {key} on entry");
            assert!(exit.is_none(), "{key} leaked on drop");
            assert!(restored, "{key} changed TEMP/TMP/LOCALAPPDATA");
        }
    }

    #[test]
    fn scoped_apps_borrow_the_parent_profile_only_until_all_children_exit() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let env = TestEnv::new("scoped-profiles");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let root = env.root().to_path_buf();
        let wanted = env.profile().join("CELLAN");
        let child = || {
            assert!(IN_PARENT_PROFILE.get());
            assert_eq!(std::env::temp_dir(), root);
            let first = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
            let second = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
            assert_eq!(crate::debug_flags::app_dir(), wanted);
            assert_eq!(std::env::var("SC_HOST_ADDR").as_deref(), Ok("127.0.0.1"));
            assert!(catch_unwind(|| TestEnv::new("nested")).is_err());
            drop((first, second));
            assert!(root.is_dir());
        };
        std::thread::scope(|scope| {
            let unrelated = scope.spawn(|| {
                assert!(!IN_PARENT_PROFILE.get());
                assert!(matches!(crate::ENV_LOCK.try_lock(), Err(std::sync::TryLockError::WouldBlock)));
            });
            let children = [(); 3].map(|_| env.spawn_scoped(scope, child));
            for handle in children {
                handle.join().unwrap();
            }
            unrelated.join().unwrap();
        });
        assert!(catch_unwind(AssertUnwindSafe(|| std::thread::scope(|scope| {
            env.spawn_scoped(scope, || {
                child();
                panic!("unwind after the child windows exit");
            });
        }))).is_err());
        assert!(root.is_dir());
        assert_eq!(crate::debug_flags::app_dir(), wanted);
        assert_eq!(std::env::var("SC_HOST_ADDR").as_deref(), Ok("127.0.0.1"));
        drop(env);
        assert!(!root.exists());
        let next = TestEnv::new("after-scope");
        assert_ne!(next.root(), root);
        assert!(std::env::var_os("SC_HOST_ADDR").is_none());
    }

    #[test]
    fn applications_keep_their_shared_profile_through_last_drop() {
        let env = TestEnv::new("profile-first");
        let base = env.root().to_owned();
        let path = env.path("inner.xlsx");
        let previous = env.profile().join("CELLAN/workbook-positions.json");
        let mut first = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let second = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        assert_eq!(crate::debug_flags::app_dir(), env.profile().join("CELLAN"));
        first.workspace.has_open_workbook = true;
        first.workspace.show_start = false;
        first.wb.path = Some(path.clone());
        first.sel = (7, 8);
        sheetcore::xlsx::save(&path, &first.wb).unwrap();
        drop(env);
        drop(first);
        assert!(std::fs::read_to_string(&previous).unwrap().contains("inner.xlsx"));
        assert!(base.exists());
        drop(second);
        assert!(!base.exists());
        let clean = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let current = crate::debug_flags::app_dir();
        assert!(current.starts_with(run_root()) && !current.starts_with(base));
        assert!(!current.join("workbook-positions.json").exists());
        drop(clean);
        assert!(!current.exists());
    }
}
