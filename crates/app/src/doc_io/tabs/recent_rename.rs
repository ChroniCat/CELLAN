//! 主页重命名。后台只核对占用和路径，取消或离开主页后不会有迟到的写入。
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, atomic::AtomicBool};

use super::{DocIoHost, TabSlot, open, recent, save};
use crate::{frame_pipeline::push_floating_toast, i18n::pick, ui_kit, ui_kit::ToastLevel};
use eframe::egui;

type Probe<T> = Arc<OnceLock<Result<T, String>>>;

fn probe<T: Send + Sync + 'static>(
    ctx: &egui::Context,
    busy: &'static AtomicBool,
    job: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<Probe<T>, &'static str> {
    let wake = ctx.clone();
    let result = Arc::new(OnceLock::new());
    let slot = Arc::downgrade(&result);
    recent::spawn_file_action(busy, move || {
        if slot.strong_count() == 0 {
            return;
        }
        let checked = job();
        if let Some(slot) = slot.upgrade() {
            let _ = slot.set(checked);
            wake.request_repaint();
        }
    })?;
    Ok(result)
}

#[derive(Clone, Default)]
struct Form {
    path: PathBuf,
    original: Probe<same_file::Handle>,
    owner: Option<u64>,
    draft: String,
    focus: bool,
    error: String,
    pass: u64,
    pending: Option<Probe<Checked>>,
}

struct Checked {
    target: PathBuf,
    protected: Vec<PathBuf>,
    source: same_file::Handle,
}

fn id() -> egui::Id {
    egui::Id::new("home_recent_rename")
}

pub(crate) fn is_open(ctx: &egui::Context) -> bool {
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| {
        if let Some(form) = d.get_temp::<Form>(id()) {
            if form.pass + 1 >= pass {
                return true;
            }
            d.remove::<Form>(id());
        }
        false
    })
}

/// 已打开的文档只能走标签重命名，绝不把已关闭或已另存的标签降级为裸磁盘操作。
fn owner(host: &impl DocIoHost, path: &Path) -> Option<u64> {
    let (c, _) = host.io_ref();
    c.workspace.tabs.iter().find_map(|t| {
        let (uid, book) = match t {
            TabSlot::Active => (c.doc_uid, c.wb),
            TabSlot::Parked(d) => (d.core.doc_uid, &d.core.wb),
        };
        book.path
            .as_deref()
            .filter(|p| recent::same(p, path))
            .map(|_| uid)
    })
}

fn protected_paths(host: &impl DocIoHost, owner: Option<u64>) -> Vec<PathBuf> {
    let index = owner.and_then(|uid| super::find_tab_by_uid(host, uid));
    let mut paths = save::other_document_paths(host, index.unwrap_or(usize::MAX));
    let (c, _) = host.io_ref();
    for tab in &c.workspace.tabs {
        let collab = match tab {
            TabSlot::Active => &c.doc.collab,
            TabSlot::Parked(d) => &d.state.collab,
        };
        if let Some((_, path)) = &collab.shared_client_source {
            paths.push(path.clone());
        }
    }
    paths
}

pub(crate) fn start(host: &impl DocIoHost, ctx: &egui::Context, path: PathBuf) {
    if !path.is_absolute() || !open::has_workbook_extension(&path) {
        push_floating_toast(ctx, unavailable(), ToastLevel::Warn, 3.0);
        return;
    }
    let owner = owner(host, &path);
    if let Some(uid) = owner
        && let Err(reason) = super::can_rename_tab(host, uid)
    {
        push_floating_toast(ctx, reason, ToastLevel::Warn, 3.0);
        return;
    }
    // 输入前就绑定原文件，防止用户输入期间移走原件并在同一路径放入另一份工作簿。
    static OPENING: AtomicBool = AtomicBool::new(false);
    let old = path.clone();
    let original = match probe(ctx, &OPENING, move || {
        identity(&old).map_err(|_| unavailable())
    }) {
        Ok(probe) => probe,
        Err(reason) => {
            push_floating_toast(ctx, reason, ToastLevel::Warn, 3.0);
            return;
        }
    };
    let form = Form {
        original,
        draft: path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        path,
        owner,
        focus: true,
        pass: ctx.cumulative_pass_nr(),
        ..Default::default()
    };
    ctx.data_mut(|d| d.insert_temp(id(), form));
    ctx.request_repaint();
}

fn unavailable() -> String {
    pick(
        "无法访问原文件，请检查文件位置和权限",
        "Check the file location and access permissions",
    )
    .into()
}

pub(super) fn changed() -> String {
    pick(
        "文件或打开状态已变化，请重新发起重命名",
        "The file or open tabs changed. Start the rename again.",
    )
    .into()
}

// 只查询文件标识，不读工作簿内容，也不为脱机云文件触发回拉。
pub(super) fn identity(path: &Path) -> std::io::Result<same_file::Handle> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    same_file::Handle::from_file(file)
}

fn check(
    old: &Path,
    target: PathBuf,
    protected: Vec<PathBuf>,
    closed: bool,
) -> Result<Checked, String> {
    let metadata = std::fs::symlink_metadata(old).map_err(|_| unavailable())?;
    if !metadata.is_file() {
        return Err(unavailable());
    }
    let source = identity(old).map_err(|_| unavailable())?;
    let alias = crate::single_instance::PathComparison::new(old);
    if protected.iter().any(|p| {
        recent::same(p, old)
            || recent::same(p, &target)
            || alias.matches(p)
            || identity(p).is_ok_and(|other| source == other)
    }) {
        return Err(pick(
            "文件正在其他标签页中使用，请稍后重试",
            "File in use by another tab",
        )
        .into());
    }
    if closed && crate::audit_store::has_path_watermark(Some(old)) {
        return Err(pick(
            "此文件有审计记录，请先打开工作簿再重命名",
            "Open this audited workbook before renaming it",
        )
        .into());
    }
    for path in [old, target.as_path()] {
        if crate::session_lock::has_fresh_election(path)
            || save::check_save_host(path, None).is_some()
        {
            return Err(pick(
                "文件正在协作中，请先结束共享再重命名",
                "Stop sharing the file before renaming it",
            )
            .into());
        }
    }
    Ok(Checked {
        target,
        protected,
        source,
    })
}

impl Form {
    fn submit(&mut self, host: &impl DocIoHost, ctx: &egui::Context) -> Result<bool, String> {
        if self.path.file_stem() == Some(self.draft.as_ref()) {
            return Ok(false);
        }
        let name = super::resolve_saved_file_name(&self.path, &self.draft)?;
        let target = self.path.with_file_name(name);
        if self.path == target {
            return Ok(false);
        }
        if owner(host, &self.path) != self.owner {
            return Err(changed());
        }
        let old = self.path.clone();
        let protected = protected_paths(host, self.owner);
        let closed = self.owner.is_none();
        static BUSY: AtomicBool = AtomicBool::new(false);
        self.pending = Some(probe(ctx, &BUSY, move || {
            check(&old, target, protected, closed)
        })?);
        Ok(true)
    }

    fn commit(
        &self,
        host: &mut impl DocIoHost,
        checked: &Checked,
    ) -> Result<Option<(PathBuf, PathBuf)>, String> {
        if self.original.get().and_then(|r| r.as_ref().ok()) != Some(&checked.source)
            || owner(host, &self.path) != self.owner
            || checked.protected != protected_paths(host, self.owner)
            || !recent::load().iter().any(|p| recent::same(p, &self.path))
            || identity(&self.path).map_err(|_| unavailable())? != checked.source
        {
            return Err(changed());
        }
        if let Some(uid) = self.owner {
            // check() already ran the collaboration checks in the background.
            super::rename_tab(host, uid, &self.draft, true)?;
            return Ok(None);
        }
        let target = &checked.target;
        super::rename_file_no_overwrite(&self.path, target, recent::same(&self.path, target))?;
        recent::rename(&self.path, target);
        let (c, a) = host.io_mut();
        *a.recent_cache = None;
        for path in &mut c.workspace.recently_closed_tabs {
            if recent::same(path, &self.path) {
                path.clone_from(target);
            }
        }
        host.tree_set_recent(recent::load());
        Ok(Some((self.path.clone(), target.clone())))
    }
}

/// 已打开的工作簿由原入口通知备份中心，仅返回未打开文件的路径变更。
pub(crate) fn show(host: &mut impl DocIoHost, ctx: &egui::Context) -> Option<(PathBuf, PathBuf)> {
    let mut form = ctx.data_mut(|d| d.remove_temp::<Form>(id()))?;
    let mut open = true;
    let mut cancel = false;
    let mut confirm = false;
    let busy = form.pending.is_some();
    let ready = matches!(form.original.get(), Some(Ok(_))) && !busy;
    ui_kit::window(ctx, pick("重命名文件", "Rename file"), 414.0)
        .id_salt(id())
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(recent::display_path(&form.path));
            let ext = form.path.extension().unwrap_or_default().to_string_lossy();
            let caption = pick("新文件名，保留扩展名", "New name, keeping");
            ui_kit::dialog_section_title(ui, &format!("{caption} .{ext}"));
            ui.add_enabled_ui(ready, |ui| {
                let edit = ui_kit::singleline_edit_with_id(
                    ui,
                    id().with(&form.path),
                    &mut form.draft,
                    |e| e.desired_width(f32::INFINITY),
                );
                if ready && form.focus {
                    ui_kit::focus_and_select_all_text_edit(ctx, &edit, &form.draft);
                    form.focus = false;
                }
                if edit.changed() {
                    form.error.clear();
                }
                confirm = ui_kit::text_edit_enter_submitted(ui, &edit);
            });
            if let Some(Err(error)) = form.original.get() {
                ui.colored_label(crate::theme::palette().err_fg, error);
            } else if !ready {
                ui.label(pick(
                    "正在检查文件是否被占用…",
                    "Checking file availability…",
                ));
            } else if !form.error.is_empty() {
                ui.colored_label(crate::theme::palette().err_fg, &form.error);
            }
            let (ok, dismissed) = ui_kit::footer_ok_cancel(
                ui,
                pick("重命名", "Rename"),
                ready,
                pick("取消", "Cancel"),
            );
            cancel = dismissed;
            confirm |= ok;
        });
    if !open || cancel {
        return None;
    }
    if let Some(result) = form.pending.as_ref().and_then(|slot| slot.get()) {
        match result
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|checked| form.commit(host, checked))
        {
            Ok(paths) => {
                push_floating_toast(
                    ctx,
                    pick("文件已重命名", "File renamed"),
                    ToastLevel::Success,
                    1.8,
                );
                return paths;
            }
            Err(e) => {
                form.pending = None;
                form.error = e;
                form.focus = true;
                ctx.request_repaint();
            }
        }
    } else if confirm && ready {
        match form.submit(host, ctx) {
            Ok(false) => return None,
            Ok(true) => {}
            Err(e) => {
                form.error = e;
                form.focus = true;
            }
        }
        ctx.request_repaint();
    }
    form.pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| d.insert_temp(id(), form));
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SheetApp, test_env::TestEnv};

    fn form(old: &Path, draft: &str) -> Form {
        Form {
            path: old.to_owned(),
            original: Arc::new(OnceLock::from(Ok(identity(old).unwrap()))),
            draft: draft.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn recent_rename_rejects_invalid_names_collisions_and_replaced_files() {
        let env = TestEnv::new("recent-rename-rejected");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let old = env.path("book.xls.xls");
        let target = env.path("业务.xls");
        std::fs::write(&old, b"original").unwrap();
        std::fs::write(&target, b"other").unwrap();
        recent::touch(&old);
        for name in ["", "NUL", "../other", "D:\\escape", "bad.", "a|b"] {
            assert!(form(&old, name).submit(&*app, &ctx).is_err(), "{name}");
        }
        assert!(!form(&old, "book.xls").submit(&*app, &ctx).unwrap());
        let input = form(&old, "业务");
        let prepare = || check(&old, target.clone(), vec![], true);
        let checked = prepare().unwrap();
        assert!(input.commit(&mut *app, &checked).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"other");
        assert_eq!(std::fs::read(&old).unwrap(), b"original");
        assert!(check(&old, target.clone(), vec![old.clone()], true).is_err());
        assert!(check(&old, target.clone(), vec![target.clone()], true).is_err());
        let directory = env.path("folder.xls");
        std::fs::create_dir(&directory).unwrap();
        assert!(check(&directory, target.clone(), vec![], true).is_err());
        std::fs::remove_file(&target).unwrap();
        std::fs::rename(&old, env.path("prior.xls")).unwrap();
        std::fs::write(&old, b"replaced").unwrap();
        // 用户输入期间发生替换，后台提交检查和最终落盘看到的都是替换后的文件。
        assert!(input.commit(&mut *app, &prepare().unwrap()).is_err());
        assert!(input.commit(&mut *app, &checked).is_err());
        assert_eq!(std::fs::read(&old).unwrap(), b"replaced");
        assert!(!target.exists());
        assert_eq!(recent::load(), vec![old]);
    }

    #[test]
    fn recent_rename_rechecks_owner_and_collab_and_preserves_dirty_parked_book() {
        let env = TestEnv::new("home-rename-owner");
        let ctx = egui::Context::default();
        let old = env.path("before.xlsx");
        let target = env.path("after.xlsx");
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.wb.path = Some(old.clone());
        sheetcore::xlsx::save_atomic(&old, &app.wb).unwrap();
        recent::toggle_pin(&old);
        let uid = app.doc_uid;
        let old_bytes = std::fs::read(&old).unwrap();
        app.wb.dirty = true;
        app.wb.sheets[0].set(
            1,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::Number(77.0),
                formula: None,
            },
        );
        app.open_in_new_tab(PathBuf::new());
        let active = app.doc_uid;
        assert_ne!(uid, active);
        let mut input = form(&old, "after");
        input.owner = owner(&*app, &old);
        assert_eq!(input.owner, Some(uid));
        let checked = check(
            &old,
            target.clone(),
            protected_paths(&*app, input.owner),
            false,
        )
        .unwrap();
        assert!(form(&old, "after").commit(&mut *app, &checked).is_err());
        let TabSlot::Parked(d) = &mut app.workspace.tabs[0] else {
            panic!()
        };
        d.state.collab.room_lost = true;
        assert!(input.commit(&mut *app, &checked).is_err());
        assert!(old.is_file() && !target.exists());
        let TabSlot::Parked(d) = &mut app.workspace.tabs[0] else {
            panic!()
        };
        d.state.collab.room_lost = false;
        assert_eq!(input.commit(&mut *app, &checked).unwrap(), None);
        assert_eq!(app.doc_uid, active);
        assert!(!old.exists());
        assert!(recent::is_pinned(&target));
        assert_eq!(std::fs::read(&target).unwrap(), old_bytes);
        let TabSlot::Parked(d) = &app.workspace.tabs[0] else {
            panic!()
        };
        assert_eq!(d.core.wb.path.as_ref(), Some(&target));
        assert!(d.core.wb.dirty);
        assert_eq!(
            d.core.wb.sheet(0).value(1, 1),
            sheetcore::Value::Number(77.0)
        );
    }
}
