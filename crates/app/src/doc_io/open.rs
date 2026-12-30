//! 文档打开、拖放队列、加载诊断与后台打开/挂起标签轮询（M2-4b）。

use std::path::{Path, PathBuf};

use eframe::egui::{self, Vec2};
use sheetcore::Workbook;

use crate::audit_ui;
use crate::debug_flags;
use crate::doc_session::{TabSlot, default_auto_share};
use crate::document_tasks::{self, CalculatedSnapshot, DocumentTasks, JoinStep, MemberJoin};
use crate::open_formulas;
use crate::recent;
use crate::session_lock;
use crate::single_instance;
use crate::ui_prefs;
use crate::win_chrome;
use crate::{
    NoticeAction, NoticeBanner, NoticeLevel, OpenMsg, PendingImageDrop,
    drop_large_deps_and_collect, drop_large_workbook_and_collect, next_doc_uid, plain_path,
    replace_deps, since_start,
};

use super::path_checks::{self, DropPlace, Dropped, ImageDropTarget};
use super::{DocIoHost, tabs, xlinks};

pub(crate) fn open(host: &mut impl DocIoHost) {
    open_dialog(host);
}

/// Ctrl+N / 开始页“新建”：冷启动没有已打开工作簿时直接进空白文档，否则在新标签里开一份空白（不丢失已开文档）。
pub(crate) fn new_document(host: &mut impl DocIoHost) {
    let has_open = host.io_mut().0.workspace.has_open_workbook;
    if !has_open {
        let old_uid = host.io_ref().0.doc_uid;
        host.detach_session_for_navigation();
        {
            let (c, _) = host.io_mut();
            c.workspace.show_start = false;
            c.workspace.has_open_workbook = true;
            c.workspace.tabs = vec![TabSlot::Active];
            c.workspace.active_tab = 0;
        }
        tabs::install_blank_doc_state(host, Workbook::new_blank());
        host.reset_editor_state();
        host.forget_closed_doc_caches(old_uid);
        let uid = {
            let (c, _) = host.io_mut();
            c.workspace.wb_epoch = c.workspace.wb_epoch.wrapping_add(1);
            *c.doc_uid = next_doc_uid();
            *c.doc_uid
        };
        host.ai_sync_sandbox_mounts(uid);
    } else {
        host.io_mut().0.workspace.show_start = false;
        tabs::open_in_new_tab(host, PathBuf::new());
    }
}

/// OS 文件拖放期间读取实时鼠标逻辑坐标（Windows 原生 OLE 拖放不派发 `CursorMoved`，
/// 优先用 `GetCursorPos + ScreenToClient`，测试或非 Windows 回退到 egui 指针坐标）。
pub(crate) fn drop_pointer_pos(ctx: &egui::Context) -> Option<egui::Pos2> {
    win_chrome::live_cursor_client_pos(ctx.pixels_per_point()).or_else(|| {
        ctx.input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()))
    })
}

/// OS 文件拖放期间读取实时 Shift 修饰键状态（按住 Shift 拖入图片直接嵌入单元格）。
pub(crate) fn drop_shift_held(ctx: &egui::Context) -> bool {
    win_chrome::shift_key_down() || ctx.input(|i| i.modifiers.shift)
}

/// Discard stale images before a drop can commit an unrelated document's active draft.
fn discard_stale_images(host: &mut impl DocIoHost) {
    let (c, _) = host.io_mut();
    while c.workspace.dropped_images.front().is_some_and(|batch| !batch.target.is_current(&c)) {
        c.workspace.dropped_images.pop_front();
        *c.status = path_checks::stale_image_message();
        if c.workspace.dropped_images.is_empty() && c.workspace.dropped_workbooks.is_empty() {
            c.workspace.drop_waits_for_edit = false;
        }
    }
}

pub(crate) fn open_dropped_workbooks(host: &mut impl DocIoHost, ctx: &egui::Context) {
    if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
        // Windows OLE DragOver 不派发 CursorMoved，悬停期间低频重绘以实时跟踪目标单元格与 Shift 状态
        ctx.request_repaint_after(std::time::Duration::from_millis(33));
    }
    let dropped = ctx.input_mut(|input| std::mem::take(&mut input.raw.dropped_files));
    if !dropped.is_empty() {
        let pos = drop_pointer_pos(ctx);
        let grid_active = {
            let (c, a) = host.io_mut();
            c.workspace.has_open_workbook && !c.workspace.show_start && !*a.backstage
        };
        let cell = if grid_active { pos.and_then(|p| host.grid_cell_at_pos(p)) } else { None };
        let place = DropPlace::capture(host, pos, cell, drop_shift_held(ctx));
        let paths: Vec<_> = dropped.into_iter().filter_map(|file| file.path).collect();
        if paths.iter().all(|path| path_checks::is_quick(path)) {
            take_drop(host, ctx, Dropped::sort(paths), place);
        } else {
            path_checks::sort_drop(host, paths, place);
        }
    }
    path_checks::poll(host, ctx);
    discard_stale_images(host);
    let modal_blocked = host.is_modal_blocking_open()
        || host.has_sort_warn_dlg()
        || host.io_mut().0.tasks.open_path.is_some();
    let queues_empty = {
        let (c, _) = host.io_mut();
        c.workspace.dropped_images.is_empty() && c.workspace.dropped_workbooks.is_empty()
    };
    if modal_blocked || queues_empty {
        return;
    }
    // Let the user finish an invalid cell entry before switching documents or inserting dropped images.
    if host.io_mut().0.workspace.drop_waits_for_edit && host.is_editing() {
        return;
    }
    if host.is_editing() {
        // 取引用时显示的是另一张表。提交编辑会切回原表，拖图不应代替用户提交公式。
        if !host.is_on_edit_origin() && !host.io_ref().0.workspace.dropped_images.is_empty() {
            host.io_mut().0.workspace.drop_waits_for_edit = true;
            return;
        }
        if !host.finish_pending_edit() {
            host.io_mut().0.workspace.drop_waits_for_edit = true;
            return;
        }
        discard_stale_images(host);
    }
    host.io_mut().0.workspace.drop_waits_for_edit = false;
    let next_img = host.io_mut().0.workspace.dropped_images.pop_front();
    if let Some(batch) = next_img {
        let anchor = match batch.target {
            ImageDropTarget::Sheet { anchor, .. } => anchor,
            ImageDropTarget::NewWorkbook { .. } => {
                new_document(host);
                *host.io_mut().0.sel
            }
        };
        let (c, a) = host.io_mut();
        c.workspace.show_start = false;
        *a.backstage = false;
        if batch.embed_in_cell {
            host.insert_cell_image_files_at(&batch.paths, anchor);
        } else {
            host.insert_picture_files_at(&batch.paths, anchor);
        }
        ctx.request_repaint();
    }
    let next_wb = {
        let workspace = &mut *host.io_mut().0.workspace;
        if workspace.path_checks.text_waits() { None } else { workspace.dropped_workbooks.pop_front() }
    };
    if let Some(path) = next_wb {
        *host.io_mut().1.backstage = false;
        open_any(host, path);
        host.io_mut().0.workspace.path_checks.forget_known();
        ctx.request_repaint();
    }
}

/// Hands dropped files to the AI panel, the grid or the queue of workbooks to open.
pub(super) fn take_drop(
    host: &mut impl DocIoHost,
    ctx: &egui::Context,
    dropped: Dropped,
    place: DropPlace,
) {
    let Dropped { dirs: dropped_dirs, images: dropped_images, files: dropped_files } = dropped;
    let same_target = place.ai == host.ai_drop_target(place.pos);
    let stale_message = || crate::i18n::pick(
        "工作簿、AI 会话或授权已改变，未附带拖入的内容，请重新拖入",
        "The workbook, AI session or permissions changed. Drop the items again.",
    );
    // An attachment intended for the panel must never turn into an open or an image edit.
    if place.ai.on_panel {
        if !same_target {
            *host.io_mut().0.status = stale_message().into();
            return;
        }
        let files: Vec<_> = dropped_files.iter().map(|(path, _)| path.clone()).collect();
        host.try_drop_on_ai_panel(place.pos, &dropped_dirs, &dropped_images, &files);
        ctx.request_repaint();
    } else {
        if !dropped_dirs.is_empty() {
            let only_dirs = dropped_files.is_empty() && dropped_images.is_empty();
            if !same_target {
                *host.io_mut().0.status = stale_message().into();
            } else if host.try_drop_dirs_to_ai(ctx, dropped_dirs.clone(), only_dirs) {
                ctx.request_repaint();
            } else {
                let (c, _) = host.io_mut();
                for dir in dropped_dirs {
                    *c.status = format!("无法作为工作簿打开 {}", dir.display());
                }
            }
        }
        let (c, _) = host.io_mut();
        if !dropped_images.is_empty() {
            if place.read_only {
                *c.status = crate::i18n::pick(
                    "比较窗格只读，图片没有插入，请拖到左侧表格",
                    "The comparison pane is read-only. Drop the pictures on the left sheet.",
                )
                .into();
            } else if let Some(target) = place.image_target.filter(|target| target.is_current(&c)) {
                c.workspace.dropped_images.push_back(PendingImageDrop {
                    paths: dropped_images,
                    target,
                    embed_in_cell: place.embed_in_cell,
                });
            } else {
                *c.status = path_checks::stale_image_message();
            }
        }
        for (path, exists) in dropped_files {
            let supported = path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| {
                    [
                        "xlsx", "xlsm", "xltx", "xltm", "xls", "xlsb", "et", "ett", "ods",
                        "csv", "tsv",
                    ]
                    .iter()
                    .any(|kind| ext.eq_ignore_ascii_case(kind))
                });
            if supported && exists {
                c.workspace.dropped_workbooks.push_back(path);
            } else {
                *c.status = format!("无法作为工作簿打开 {}", path.display());
            }
        }
    }
}

const WORKBOOK_EXTENSIONS: &[&str] = &[
    "xlsx", "xlsm", "xltx", "xltm", "xls", "xlsb", "et", "ett", "ods", "csv", "tsv",
];

pub(super) fn has_workbook_extension(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()).is_some_and(|ext| {
        WORKBOOK_EXTENSIONS.iter().any(|kind| ext.eq_ignore_ascii_case(kind))
    })
}

/// 只替换最近列表的引用。不要用旧目录初始化对话框，原共享盘可能已经断开。
pub(crate) fn relink_recent(old: &Path) -> std::io::Result<bool> {
    let title = crate::i18n::pick("重新定位文件", "Locate moved file");
    let file = old.file_name().unwrap_or_default().to_string_lossy();
    let Some(new) = crate::native_dialog::FileDialog::new()
        .set_title(format!("{title} · {file}"))
        .set_file_name(file.as_ref())
        .add_filter(crate::i18n::pick("电子表格", "Spreadsheets"), WORKBOOK_EXTENSIONS)
        .pick_file()
    else {
        return Ok(false);
    };
    if !has_workbook_extension(&new) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    recent::relink(old, &new)
}

/// Ctrl+O / 开始页“打开” / 文件菜单“打开”：支持多选工作簿并全部以多标签页在当前窗口打开。
/// 无界面验收可用 SC_OPEN_PATH=路径 或 SC_OPEN_PATHS=路径1;路径2 替换系统对话框。
pub(crate) fn open_dialog(host: &mut impl DocIoHost) {
    let picked: Vec<PathBuf> = match std::env::var("SC_OPEN_PATHS") {
        Ok(ps) if !ps.trim().is_empty() => std::env::split_paths(&ps)
            .filter(|p| !p.as_os_str().is_empty())
            .collect(),
        _ => match std::env::var("SC_OPEN_PATH") {
            Ok(p) if !p.trim().is_empty() => vec![PathBuf::from(p)],
            _ => crate::native_dialog::FileDialog::new()
                .add_filter("电子表格", WORKBOOK_EXTENSIONS)
                .pick_files()
                .unwrap_or_default(),
        },
    };
    if !picked.is_empty() {
        open_multiple_paths(host, picked);
    }
}

/// 依次在当前窗口以多标签页打开多个工作簿（已打开文件自动去重切回；
/// 若遇到密码/CSV 导入等模态弹窗或未通过校验的编辑草稿，则将剩余路径入队待其完成后继续打开）。
pub(crate) fn open_multiple_paths(
    host: &mut impl DocIoHost,
    paths: impl IntoIterator<Item = PathBuf>,
) {
    let mut iter = paths.into_iter().filter(|p| !p.as_os_str().is_empty());
    if host.is_modal_blocking_open() {
        let (c, _) = host.io_mut();
        for p in iter {
            c.workspace.dropped_workbooks.push_back(p);
        }
        return;
    }
    if host.is_editing() && !host.finish_pending_edit() {
        let (c, _) = host.io_mut();
        c.workspace.drop_waits_for_edit = true;
        for p in iter {
            c.workspace.dropped_workbooks.push_back(p);
        }
        return;
    }
    host.io_mut().0.workspace.drop_waits_for_edit = false;
    while let Some(path) = iter.next() {
        {
            let (c, a) = host.io_mut();
            *a.backstage = false;
            c.workspace.show_start = false;
        }
        host.clear_print_preview();
        open_any(host, path);
        if host.is_modal_blocking_open() {
            let (c, _) = host.io_mut();
            for rest in iter {
                c.workspace.dropped_workbooks.push_back(rest);
            }
            break;
        }
    }
}

fn delimited_extension(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csv") || e.eq_ignore_ascii_case("tsv"))
}

pub(super) fn has_workbook_signature(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let mut head = [0; 8];
    if file.read_exact(&mut head[..4]).is_err() {
        return false;
    }
    matches!(&head[..4], b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08")
        || (head[..4] == [0xD0, 0xCF, 0x11, 0xE0]
            && file.read_exact(&mut head[4..]).is_ok()
            && head[4..] == [0xA1, 0xB1, 0x1A, 0xE1])
}

/// Documents and running writes that a text file could be another name for.
fn text_owners(host: &impl DocIoHost) -> Vec<PathBuf> {
    let (c, _) = host.io_ref();
    if !c.workspace.has_open_workbook {
        return Vec::new();
    }
    c.workspace
        .tabs
        .iter()
        .flat_map(|tab| {
            let (_, wb, tasks, _) = tab_parts(&c, tab);
            wb.path
                .iter()
                .chain(&tasks.open_path)
                .chain(tasks.saving.iter().map(|save| &save.target))
                .chain(tasks.csv_export.iter().map(|job| &job.target))
        })
        .cloned()
        .collect()
}

/// Whether opening a text file continues later, because it or a document it may be another name
/// for is not on a local disk.
fn text_needs_check(host: &mut impl DocIoHost, path: &Path) -> bool {
    if !delimited_extension(path) || host.io_ref().0.workspace.path_checks.known(path).is_some() {
        return false;
    }
    let owners = text_owners(host);
    if path_checks::is_quick(path) && owners.iter().all(|owner| path_checks::is_quick(owner)) {
        return false;
    }
    path_checks::check_text(host, path, owners);
    true
}

/// Exact paths focus immediately. For workbooks the loader resolves aliases
/// before reading any data. Text import needs a decision before its modal UI.
pub(crate) fn focus_existing_tab_by_path(host: &mut impl DocIoHost, path: &Path) -> bool {
    !matches!(try_focus_path(host, path), FocusPath::Unmatched)
}

/// Older callers only need to know whether to stop opening another copy.
/// Reopen additionally needs to retain the history item after a refusal.
pub(super) enum FocusPath {
    Unmatched,
    Activated,
    Queued,
    Rejected,
}

pub(super) fn try_focus_path(host: &mut impl DocIoHost, path: &Path) -> FocusPath {
    if text_needs_check(host, path) {
        return FocusPath::Queued;
    }
    let (active_hit, parked_idx, writing_text) = {
        let (c, _) = host.io_ref();
        if !c.workspace.has_open_workbook || path.as_os_str().is_empty() {
            return FocusPath::Unmatched;
        }
        let known = c.workspace.path_checks.known(path);
        let text_probe = delimited_extension(path).then(|| single_instance::PathComparison::new(path));
        let matches = |p: &PathBuf| {
            p == path
                || known.is_some_and(|facts| facts.same_as.as_ref() == Some(p))
                || known.is_none() && text_probe.as_ref().is_some_and(|probe| probe.matches(p))
        };
        let active_hit = c.wb.path.iter().chain(c.tasks.open_path.iter()).any(matches);
        let parked_idx = if active_hit {
            None
        } else {
            c.workspace.tabs.iter().position(|tab| match tab {
                TabSlot::Parked(doc) => doc.core.wb.path.iter()
                    .chain(doc.core.tasks.open_path.iter()).any(matches),
                TabSlot::Active => false,
            })
        };
        let writing_text = !active_hit && parked_idx.is_none() && text_probe.is_some()
            && c.workspace.tabs.iter().any(|tab| {
                let (_, _, tasks, _) = tab_parts(&c, tab);
                tasks.saving.iter().map(|save| &save.target)
                    .chain(tasks.csv_export.iter().map(|job| &job.target)).any(matches)
            });
        (active_hit, parked_idx, writing_text)
    };
    if writing_text {
        *host.io_mut().0.status = "此文件正在保存或导出，完成后再打开".into();
        return FocusPath::Rejected;
    }
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string());
    let Some(idx) = parked_idx.or_else(|| active_hit.then_some(host.io_ref().0.workspace.active_tab)) else {
        return FocusPath::Unmatched;
    };
    let Some(uid) = tabs::tab_uid(host, idx) else { return FocusPath::Rejected };
    if !host.finish_pending_edit() {
        return FocusPath::Rejected;
    }
    if host.io_ref().0.doc_uid != uid {
        let Some(new_idx) = tabs::find_tab_by_uid(host, uid) else { return FocusPath::Rejected };
        tabs::switch_tab(host, new_idx);
        if host.io_ref().0.doc_uid != uid {
            return FocusPath::Rejected;
        }
    }
    let (c, a) = host.io_mut();
    c.workspace.show_start = false;
    *a.backstage = false;
    *c.status = if active_hit {
        format!("已返回打开中的 {fname}")
    } else {
        format!("已切换到打开中的 {fname}")
    };
    FocusPath::Activated
}

/// 打开文件：若文件已在某标签打开则直接切过去；若尚未打开工作簿或当前是「没动过且未在加载中的空白标签」则复用，否则开新标签（WPS 行为）
pub(crate) fn open_any(host: &mut impl DocIoHost, path: PathBuf) {
    if focus_existing_tab_by_path(host, &path) {
        return;
    }
    let modal_or_editing = host.is_editing() || host.is_modal_blocking_open();
    let untouched_blank = {
        let (c, a) = host.io_mut();
        !c.workspace.has_open_workbook
            || (c.workspace.tabs.len() == 1
                && c.wb.path.is_none()
                && c.wb.draft_title.is_none()
                && c.tasks.open_path.is_none()
                && c.tasks.open_rx.is_none()
                && c.tasks.saving.is_none()
                && !modal_or_editing
                && !a.has_csv_job
                && c.net.is_none()
                && !c.wb.dirty
                && c.wb.sheets.len() == 1
                && c.wb.sheet(0).used_bounds().is_none())
    };
    if untouched_blank {
        {
            let (c, _) = host.io_mut();
            if c.workspace.tabs.is_empty() {
                c.workspace.tabs = vec![TabSlot::Active];
                c.workspace.active_tab = 0;
            }
        }
        open_path(host, path);
    } else {
        tabs::open_in_new_tab_after_check(host, path);
    }
}

fn tab_parts<'a>(
    c: &super::DocIoCoreRef<'a>,
    tab: &'a TabSlot,
) -> (u64, &'a Workbook, &'a DocumentTasks, bool) {
    match tab {
        TabSlot::Active => (c.doc_uid, c.wb, c.tasks, c.net.is_some()),
        TabSlot::Parked(doc) => (doc.core.doc_uid, &doc.core.wb, &doc.core.tasks, doc.core.net.is_some()),
    }
}

/// Prefer installed documents and pending writes. Loading slots only wait on
/// earlier slots (uids are monotonic), including when an owner vanishes and
/// several aliases are rechecked together after tab reordering.
/// A member reload reuses an old uid but starts a new request. It must yield
/// to every existing loader and keep its own workbook on a collision.
fn open_candidates(host: &impl DocIoHost, uid: u64, member_reload: bool) -> Vec<PathBuf> {
    let (c, _) = host.io_ref();
    let mut paths = Vec::new();
    let mut loading = Vec::new();
    for tab in &c.workspace.tabs {
        let (other, wb, tasks, _) = tab_parts(&c, tab);
        if other == uid { continue; }
        paths.extend(wb.path.iter().cloned());
        paths.extend(tasks.saving.iter().map(|save| save.target.clone()));
        paths.extend(tasks.csv_export.iter().map(|job| job.target.clone()));
        if (member_reload || other < uid) && let Some(p) = &tasks.open_path && wb.path.as_ref() != Some(p) {
            loading.push((other, p.clone()));
        }
    }
    loading.sort_by_key(|(other, _)| *other);
    paths.extend(loading.into_iter().map(|(_, p)| p));
    paths.dedup();
    paths
}

pub(super) fn open_path_in_new_slot(host: &mut impl DocIoHost, path: PathBuf) {
    let paths = open_candidates(host, host.io_ref().0.doc_uid, false);
    open_path_with_candidates(host, path, paths, false);
}

pub(crate) fn open_path(host: &mut impl DocIoHost, path: PathBuf) {
    open_path_with_candidates(host, path, Vec::new(), false);
}

/// Parked jobs are held by their own document. The active pivot UI belongs
/// to a different workbook when a background collaboration slot is polled.
pub(super) fn pivot_action_pending(host: &impl DocIoHost) -> bool {
    let c = host.io_ref().0;
    c.doc.calc.pending_pivot_action() || (!c.workspace.polling_parked_collab && host.pivot_bg_running())
}

/// Background work may observe a draft, but must never finish it on the user's behalf.
pub(crate) fn join_draft_pending(host: &impl DocIoHost) -> bool {
    let c = host.io_ref().0;
    c.tasks.has_unfinished_edit() || c.doc.collab.pending_edit.is_some()
        || pivot_action_pending(host) || host.workbook_draft_window(Some(c.doc_uid)).is_some()
        || (!c.workspace.polling_parked_collab && (
            host.is_editing() || host.wiz_pick_active() || host.has_pending_join_input() || host.is_note_editing()
                || host.has_pending_update_writes() || host.tab_has_queued_edits(c.workspace.active_tab)
        ))
}

/// A reference pick only visits this tab. The unfinished edit belongs to the
/// origin workbook, so it should neither consume nor invalidate this request.
pub(crate) fn member_join_waits_for_reference(host: &impl DocIoHost) -> bool {
    host.wiz_pick_active()
        || (host.is_editing() && host.edit_doc_uid().is_some_and(|uid| uid != host.io_ref().0.doc_uid))
}

/// A user-confirmed discard permits the current dirty version only.
pub(crate) fn reload_path_and_join_host(
    host: &mut impl DocIoHost,
    path: PathBuf,
    join_addr: String,
) {
    let (c, _) = host.io_mut();
    let mut join = MemberJoin::new(
        *c.doc_uid, *c.doc_gen, c.doc, path, None, join_addr, JoinStep::Loading,
    );
    join.submitted_password = host.take_member_password(&join.addr);
    begin_member_reload(host, join);
}

/// A completed parked save may request one switch. If the foreground is busy
/// the request stays on its own tab until that tab is activated normally.
pub(super) fn resume_saved_member_join(host: &mut impl DocIoHost, parked: Option<u64>) {
    if host.io_ref().0.tasks.member_join.is_none() {
        let Some(uid) = parked else { return };
        if host.io_ref().0.workspace.show_start || host.is_modal_blocking_open()
            || join_draft_pending(host) || host.foreground_action_pending()
        {
            return;
        }
        let Some(slot) = tabs::find_tab_by_uid(host, uid) else { return };
        if host.tab_has_queued_edits(slot) || host.workbook_draft_window(Some(uid)).is_some() {
            return;
        }
        tabs::switch_tab(host, slot);
        if host.io_ref().0.doc_uid != uid {
            return;
        }
    }
    if member_join_waits_for_reference(host) { return; }
    let join = host.io_mut().0.tasks.member_join.take_if(|j| j.step == JoinStep::AwaitingReload);
    if let Some(join) = join {
        begin_member_reload(host, join);
    }
}

fn begin_member_reload(host: &mut impl DocIoHost, mut join: Box<MemberJoin>) {
    let pending = join_draft_pending(host) || super::save::closing_document(host, host.io_ref().0.doc_uid);
    let (c, _) = host.io_mut();
    if pending || !join.matches(*c.doc_uid, *c.doc_gen, c.doc, c.wb)
        || c.tasks.saving.is_some() || c.tasks.csv_export.is_some() || c.tasks.open_rx.is_some()
        || c.net.is_some() || c.workspace.show_start || !c.workspace.has_open_workbook
    {
        *c.status = if join.copy.is_some() {
            "本地副本已保存，已保留当前编辑。请确认后重新加入协作。"
        } else {
            "当前文档状态已变化，已保留本地内容。请确认后重新加入协作。"
        }.into();
        return;
    }
    let uid = *c.doc_uid;
    let paths = open_candidates(host, uid, true);
    open_path_with_candidates(host, join.original.clone(), paths, true);
    let (c, _) = host.io_mut();
    if *c.doc_uid == uid && c.tasks.open_rx.is_some() && c.tasks.open_path.as_ref() == Some(&join.original) {
        join.step = JoinStep::Loading;
        c.doc.load.clear_notice_tag("member_reload_failed");
        if join.copy.is_some() {
            *c.status = crate::i18n::pick(
                "已另存本地副本，正在重新加载原文件并加入协作…",
                "Local copy saved; reloading original workbook and joining collaboration…",
            ).into();
        }
        c.tasks.member_join = Some(join);
    }
}

fn open_path_with_candidates(host: &mut impl DocIoHost, path: PathBuf, paths: Vec<PathBuf>, member_reload: bool) {
    if text_needs_check(host, &path) {
        return;
    }
    {
        let (c, _) = host.io_mut();
        if c.workspace.has_open_workbook {
            let loading = c.tasks.open_rx.is_some() || c.tasks.open_path.is_some();
            if let Some(pos) = crate::open_positions::capture_from_doc(
                c.wb,
                *c.sheet_idx,
                *c.sel,
                c.doc.view.scroll,
                &c.doc.view.sheet_views,
                loading,
            ) {
                crate::open_positions::save_position(pos);
            }
        }
    }
    host.detach_session_for_navigation();
    {
        let (c, a) = host.io_mut();
        c.doc.collab.room_password.clear();
        c.doc.collab.auto_share = default_auto_share();
        c.doc.collab.collab_ui_cache = None;
        c.doc.collab.collab_ui_probe_rx = None;
        c.doc.collab.collab_ui_probe_path = None;
        c.workspace.has_open_workbook = true;
        c.workspace.show_start = false;
        *a.recent_cache = None;
    }
    // 加密探测（尤其 4–14 MB `.xls` 的 CFB FAT/DIFAT 解析）统一在后台打开线程完成，
    // 若需要密码再通过 `OpenMsg::NeedsPassword` 唤起密码框，绝不在 UI 线程同步读盘卡顿。
    if member_reload {
        // Keep local history through cancellation, failure and stale delivery.
        // Only an accepted Loaded may reset the editor and undo stack.
        let slot = host.io_ref().0.workspace.active_tab;
        start_open_worker(host, slot, path, paths);
    } else if paths.is_empty() || delimited_extension(&path) {
        // Text paths have already had their alias check before the import modal.
        open_path_plain(host, path);
    } else {
        host.reset_editor_state();
        let slot = host.io_ref().0.workspace.active_tab;
        start_open_worker(host, slot, path, paths);
    }
}

pub(crate) fn open_path_plain(host: &mut impl DocIoHost, path: PathBuf) {
    // Keep the saving document alive, including its result/error channel.
    if host.io_ref().0.tasks.saving.is_some() || host.io_ref().0.tasks.csv_export.is_some() {
        tabs::open_in_new_tab(host, path);
        return;
    }
    let known = host.io_ref().0.workspace.path_checks.known(&path).map(|facts| facts.is_workbook);
    let is_delimited_text =
        delimited_extension(&path) && !known.unwrap_or_else(|| has_workbook_signature(&path));
    if is_delimited_text {
        let old_uid = host.io_ref().0.doc_uid;
        host.reset_editor_state();
        host.forget_closed_doc_caches(old_uid);
        let uid = {
            let (c, a) = host.io_mut();
            *c.tasks = Box::default();
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
            let blank = sheetcore::sheet_manage::blank_workbook(stem);
            let old_wb = std::mem::replace(c.wb, blank);
            drop_large_workbook_and_collect(old_wb);
            c.doc.audit.audit_state = audit_ui::DocAuditState::new_for_blank(c.wb);
            c.doc.calc.manual_calc = false;
            c.workspace.wb_epoch = c.workspace.wb_epoch.wrapping_add(1);
            *c.doc_uid = next_doc_uid();
            recent::touch(&path);
            *a.recent_cache = None;
            *c.doc_uid
        };
        host.ai_sync_sandbox_mounts(uid);
        host.open_csv_dialog(&path);
        *host.io_mut().0.status = if crate::i18n::is_en() {
            format!("Choose import options: {}", path.display())
        } else {
            format!("请选择导入选项：{}", path.display())
        };
        return;
    }
    host.reset_editor_state();
    let slot = host.io_ref().0.workspace.active_tab;
    start_open_worker(host, slot, path, Vec::new());
}

fn start_open_worker(host: &mut impl DocIoHost, slot: usize, path: PathBuf, paths: Vec<PathBuf>) {
    let mut revision_barrier = host.revision_barrier();
    let (tx, rx) = std::sync::mpsc::channel();
    let (hash_tx, hash_rx) = std::sync::mpsc::channel();
    let ctrl = std::sync::Arc::new(sheetcore::xlsx::LoadControl::new());
    let ctrl_bg = ctrl.clone();
    let (job, open_cancel, wait_hash_for_share, cached_pubkey, aux_tx, xlink_flag_bg) = {
        let (c, a) = host.io_mut();
        let parked = slot != c.workspace.active_tab;
        let (tasks, wait_hash_for_share) = if !parked {
            *c.status = format!("正在打开 {}…", path.display());
            (c.tasks, c.doc.collab.auto_share)
        } else {
            let TabSlot::Parked(doc) = &mut c.workspace.tabs[slot] else { return };
            (&mut doc.core.tasks, doc.state.collab.auto_share)
        };
        *tasks = Box::default();
        let use_async_aux = !debug_flags::is_set("SC_REV_REVERT");
        let cached_pubkey = a.audit_keypair.as_ref().map(|k| k.pubkey_hex.clone());
        let aux_tx = if use_async_aux {
            let (atx, arx) = std::sync::mpsc::channel();
            tasks.open_aux_rx = Some(arx);
            Some(atx)
        } else {
            tasks.open_aux_rx = None;
            None
        };
        let xlink_flag = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        let xlink_flag_bg = xlink_flag.clone();
        tasks.open_rx = Some(rx);
        tasks.open_aux_pending = use_async_aux;
        tasks.open_untrusted_xlinks = Some(xlink_flag);
        tasks.base_hash_rx = Some(hash_rx);
        tasks.busy = true;
        tasks.open_label = Some(path.display().to_string());
        tasks.open_started = Some(std::time::Instant::now());
        tasks.open_path = Some(path.clone());
        tasks.open_ctrl = Some(document_tasks::OpenControl::new(ctrl));
        if parked { tasks.schedule.park(c.workspace.wb_epoch); }
        (tasks.schedule.open(), tasks.schedule.open_cancel.clone(), wait_hash_for_share, cached_pubkey, aux_tx, xlink_flag_bg)
    };
    open_formulas::spawn_calculation(job, tx.clone(), move || {
        if ctrl_bg.is_cancelled() {
            let _ = tx.send(OpenMsg::Failed("已取消打开".into()));
            return;
        }
        // 所有可预见的损坏文件 / IO / ZIP / XML 错误均通过 `load_diag` 的 `Result::Err`
        // 传播为 `OpenMsg::Failed`；在 `panic = "unwind"` 下额外用 `catch_unwind` 收敛非预期 panic。
        #[cfg(panic = "unwind")]
        let tx2 = tx.clone();
        let run_open = move || {
            let probe = single_instance::PathComparison::new(&path);
            if let Some(existing) = paths.into_iter().find(|candidate| probe.matches(candidate)) {
                let _ = tx.send(OpenMsg::DuplicatePath(existing));
                return;
            }
            // Legacy mode reloads the log on Loaded, without an auxiliary worker.
            if aux_tx.is_none() {
                std::mem::take(&mut revision_barrier).wait();
            }
            let prof = std::env::var("SC_LOAD_PROF").is_ok();
            let t0 = std::time::Instant::now();
            if sheetcore::crypto::needs_password(&path) {
                if let Ok(pw) = std::env::var("SC_PASSWORD") {
                    match sheetcore::xlsx::load_with_password_diag_with_control(
                        &path,
                        &pw,
                        Some(ctrl_bg),
                    ) {
                        Ok((wb, diag)) => {
                            let base_hash = if diag.is_complete() && !wb.load_incomplete {
                                wb.shared_disk_digest_for_current_path()
                                    .map(hex::encode)
                                    .unwrap_or_else(|| session_lock::file_base_hash(&path))
                            } else if sheetcore::xlsx::is_biff8_seamless_open(&wb, &diag) {
                                wb.biff8_source.map(hex::encode).unwrap_or_default()
                            } else {
                                String::new()
                            };
                            let aux = aux_tx.map(|aux_tx| {
                                let wb_path = wb.path.clone().or_else(|| Some(path.clone()));
                                let views_key = wb_path
                                    .as_ref()
                                    .map(|p| p.to_string_lossy().to_string())
                                    .unwrap_or_default();
                                open_formulas::OpenAuxConfig {
                                    aux_tx,
                                    revision_barrier,
                                    worker: None,
                                    path: wb_path,
                                    my_pubkey: cached_pubkey.clone(),
                                    protected: wb.password_protected(),
                                    views_key,
                                    legacy_rev: false,
                                }
                            });
                            open_formulas::finish_open_with_aux_xlinks(
                                &tx,
                                wb,
                                diag,
                                base_hash,
                                aux,
                                Some(xlink_flag_bg),
                                &open_cancel,
                            );
                        }
                        Err(e) => {
                            let _ = tx.send(OpenMsg::Failed(format!("打开失败: {e:#}")));
                        }
                    }
                    return;
                }
                let _ = tx.send(OpenMsg::NeedsPassword(path));
                return;
            }
            match sheetcore::xlsx::load_diag_with_control(&path, Some(ctrl_bg)) {
                Ok((wb, diag)) => {
                    if prof {
                        eprintln!("[open] load {:.2}s", t0.elapsed().as_secs_f64());
                    }
                    let seamless_biff8 = sheetcore::xlsx::is_biff8_seamless_open(&wb, &diag);
                    let (base_hash, aux_worker) = if seamless_biff8
                        && let Some(digest) = wb.biff8_source
                    {
                        (hex::encode(digest), None)
                    } else if let Some(digest) = wb
                        .xlsb_source
                        .filter(|_| sheetcore::xlsx::can_save_compat_diagnostics(&wb, &diag))
                    {
                        (hex::encode(digest), None)
                    } else if diag.is_complete() && !wb.load_incomplete {
                        match wb.shared_disk_digest_state_for_current_path() {
                            Some(sheetcore::model::SharedDiskDigestState::Ready(digest)) => {
                                (hex::encode(digest), None)
                            }
                            Some(sheetcore::model::SharedDiskDigestState::Pending(waiter)) => {
                                let hash_job = open_formulas::OpenIoWorker::start(move || {
                                    waiter.wait().map(hex::encode).unwrap_or_default()
                                });
                                hash_job.resolve(
                                    true,
                                    wait_hash_for_share,
                                    &path,
                                    hash_tx,
                                    &open_cancel,
                                )
                            }
                            None => {
                                let hash_path = path.clone();
                                let hash_job = open_formulas::OpenIoWorker::start(move || {
                                    session_lock::file_base_hash(&hash_path)
                                });
                                hash_job.resolve(
                                    true,
                                    wait_hash_for_share,
                                    &path,
                                    hash_tx,
                                    &open_cancel,
                                )
                            }
                        }
                    } else {
                        (String::new(), None)
                    };
                    let aux = aux_tx.map(|aux_tx| {
                        let wb_path = wb.path.clone().or_else(|| Some(path.clone()));
                        let views_key = wb_path
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_default();
                        open_formulas::OpenAuxConfig {
                            aux_tx,
                            revision_barrier,
                            worker: aux_worker,
                            path: wb_path,
                            my_pubkey: cached_pubkey.clone(),
                            protected: wb.password_protected(),
                            views_key,
                            legacy_rev: false,
                        }
                    });
                    open_formulas::finish_open_with_aux_xlinks(
                        &tx,
                        wb,
                        diag,
                        base_hash,
                        aux,
                        Some(xlink_flag_bg),
                        &open_cancel,
                    );
                }
                Err(e) => {
                    let _ = tx.send(OpenMsg::Failed(format!("打开失败: {e:#}")));
                }
            }
        };
        #[cfg(panic = "unwind")]
        if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run_open)) {
            let msg = p
                .downcast_ref::<&str>()
                .map(|x| x.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "未知 panic".to_string());
            let _ = tx2.send(OpenMsg::Failed(format!(
                "打开失败：加载线程异常退出（panic）：{msg}"
            )));
        }
        #[cfg(not(panic = "unwind"))]
        run_open();
    });
}

pub(crate) fn open_path_with_password_inner(
    host: &mut impl DocIoHost,
    path: PathBuf,
    pw: String,
    reprompt_on_err: bool,
) {
    let mut revision_barrier = host.revision_barrier();
    host.reset_editor_state();
    let (tx, rx) = std::sync::mpsc::channel();
    let ctrl = std::sync::Arc::new(sheetcore::xlsx::LoadControl::new());
    let ctrl_bg = ctrl.clone();
    let (job, open_cancel, cached_pubkey, aux_tx, xlink_flag_bg) = {
        let (c, a) = host.io_mut();
        let preserved_pending_join = c.tasks.pending_join.take();
        *c.tasks = Box::default();
        c.tasks.pending_join = preserved_pending_join;
        let use_async_aux = !debug_flags::is_set("SC_REV_REVERT");
        let cached_pubkey = a.audit_keypair.as_ref().map(|k| k.pubkey_hex.clone());
        let aux_tx = if use_async_aux {
            let (atx, arx) = std::sync::mpsc::channel();
            c.tasks.open_aux_rx = Some(arx);
            Some(atx)
        } else {
            c.tasks.open_aux_rx = None;
            None
        };
        let xlink_flag = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        let xlink_flag_bg = xlink_flag.clone();
        c.tasks.open_rx = Some(rx);
        c.tasks.open_aux_pending = use_async_aux;
        c.tasks.open_untrusted_xlinks = Some(xlink_flag);
        c.tasks.busy = true;
        c.tasks.open_label = Some(path.display().to_string());
        c.tasks.open_started = Some(std::time::Instant::now());
        c.tasks.open_path = Some(path.clone());
        c.tasks.open_ctrl = Some(document_tasks::OpenControl::new(ctrl));
        *c.status = format!("正在解密 {}…", path.display());
        (c.tasks.schedule.open(), c.tasks.schedule.open_cancel.clone(), cached_pubkey, aux_tx, xlink_flag_bg)
    };
    open_formulas::spawn_calculation(job, tx.clone(), move || {
        if ctrl_bg.is_cancelled() {
            let _ = tx.send(OpenMsg::Failed("已取消打开".into()));
            return;
        }
        #[cfg(panic = "unwind")]
        let tx2 = tx.clone();
        let run_open = move || {
            if aux_tx.is_none() {
                std::mem::take(&mut revision_barrier).wait();
            }
            match sheetcore::xlsx::load_with_password_diag_with_control(&path, &pw, Some(ctrl_bg)) {
                Ok((wb, diag)) => {
                    let base_hash = if diag.is_complete() && !wb.load_incomplete {
                        wb.shared_disk_digest_for_current_path()
                            .map(hex::encode)
                            .unwrap_or_else(|| session_lock::file_base_hash(&path))
                    } else if sheetcore::xlsx::is_biff8_seamless_open(&wb, &diag) {
                        wb.biff8_source.map(hex::encode).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let aux = aux_tx.map(|aux_tx| {
                        let wb_path = wb.path.clone().or_else(|| Some(path.clone()));
                        let views_key = wb_path
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_default();
                        open_formulas::OpenAuxConfig {
                            aux_tx,
                            revision_barrier,
                            worker: None,
                            path: wb_path,
                            my_pubkey: cached_pubkey.clone(),
                            protected: wb.password_protected(),
                            views_key,
                            legacy_rev: false,
                        }
                    });
                    open_formulas::finish_open_with_aux_xlinks(
                        &tx,
                        wb,
                        diag,
                        base_hash,
                        aux,
                        Some(xlink_flag_bg),
                        &open_cancel,
                    );
                }
                Err(e) => {
                    // 只有密码不对才值得再输一次。文件损坏、受权限保护时照实说明。
                    let wrong = sheetcore::crypto::OpenDenied::of(&e)
                        == Some(sheetcore::crypto::OpenDenied::WrongPassword);
                    if reprompt_on_err && wrong {
                        let _ = tx.send(OpenMsg::PasswordFailed(path, format!("{e:#}")));
                    } else {
                        let _ = tx.send(OpenMsg::Failed(format!("打开失败: {e:#}")));
                    }
                }
            }
        };
        #[cfg(panic = "unwind")]
        if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run_open)) {
            let msg = p
                .downcast_ref::<&str>()
                .map(|x| x.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "未知 panic".to_string());
            let _ = tx2.send(OpenMsg::Failed(format!(
                "打开失败：解密线程异常退出（panic）：{msg}"
            )));
        }
        #[cfg(not(panic = "unwind"))]
        run_open();
    });
}

pub(crate) fn is_biff8_compat_inplace_open(wb: &Workbook, diag: &sheetcore::xlsx::LoadDiag) -> bool {
    wb.biff8_source.is_some()
        && wb.document_signature_source.is_none()
        && wb.source_encryption.is_none()
        && wb.encryption.is_none()
        && sheetcore::xlsx::can_save_compat_diagnostics(wb, diag)
}

/// 纯 Rust BIFF8 无缝打开判定：原件完整可读且支持纯 Rust 增量原位写回时，
/// 按 `.xlsx` 同等体验无感打开（不弹诊断窗、不挂顶部琥珀色兼容横幅、不在状态栏显示兼容告警）。
pub(crate) fn is_biff8_seamless_open(wb: &Workbook, diag: &sheetcore::xlsx::LoadDiag) -> bool {
    sheetcore::xlsx::is_biff8_seamless_open(wb, diag)
}

pub(crate) fn is_compat_inplace_load(wb: &Workbook, diag: &sheetcore::xlsx::LoadDiag) -> bool {
    if wb.biff8_source.is_some() {
        is_biff8_compat_inplace_open(wb, diag)
    } else {
        sheetcore::xlsx::can_save_compat_diagnostics(wb, diag)
    }
}

pub(crate) fn should_open_load_diag(wb: &Workbook, diag: &sheetcore::xlsx::LoadDiag) -> bool {
    if is_biff8_seamless_open(wb, diag) {
        return false;
    }
    if diag.has_fatal() {
        return !sheetcore::xlsx::is_preserved_biff_reference_warning(wb, diag)
            && !is_biff8_compat_inplace_open(wb, diag);
    }
    diag.problems.iter().any(|p| p.what == "兼容提示")
}

pub(crate) fn build_load_incomplete_notice(
    wb: &Workbook,
    diag: &sheetcore::xlsx::LoadDiag,
    doc_uid: u64,
) -> Option<NoticeBanner> {
    build_load_incomplete_notice_with_policy(
        wb,
        diag,
        doc_uid,
        is_biff8_seamless_open(wb, diag),
    )
}

pub(crate) fn build_load_incomplete_notice_with_policy(
    wb: &Workbook,
    diag: &sheetcore::xlsx::LoadDiag,
    doc_uid: u64,
    biff8_seamless: bool,
) -> Option<NoticeBanner> {
    if !diag.has_fatal()
        || sheetcore::xlsx::is_preserved_biff_reference_warning(wb, diag)
        || biff8_seamless
    {
        return None;
    }
    let compat_inplace = is_compat_inplace_load(wb, diag);
    let (level, title, detail) = if compat_inplace {
        let fatal = diag.problems.iter().filter(|p| p.fatal).count();
        (
            NoticeLevel::Warn,
            "原格式受限兼容打开（复杂编辑需另存为）".into(),
            format!(
                "已保留原文件并支持受限原位保存（含常量、任意长度文本及未保护表整行增删），其他复杂编辑请使用「另存为」导出 XLSX 副本（{} 处诊断，其中 {fatal} 处原生写入受限）。",
                diag.problems.len()
            ),
        )
    } else {
        let summary = diag.summary();
        (
            NoticeLevel::Error,
            "打开不完整，已禁止覆盖保存".into(),
            format!("{summary}。请查看详情或使用「另存为」保存抢救副本。"),
        )
    };
    Some(NoticeBanner {
        level,
        title,
        detail,
        actions: vec![
            ("查看详情".into(), NoticeAction::OpenLoadDiag),
            ("另存为".into(), NoticeAction::SaveAs),
        ],
        tag: Some("load_incomplete"),
        target_doc_uid: Some(doc_uid),
    })
}

/// Only the empty loading slot that received this message may be discarded.
/// Resolve the owner again by path because Loaded changes its document uid.
fn finish_duplicate_open(host: &mut impl DocIoHost, uid: u64) {
    let Some(idx) = tabs::find_tab_by_uid(host, uid) else { return };
    let (active, owner_slot, request) = {
        let (c, _) = host.io_ref();
        let (_, wb, tasks, shared) = tab_parts(&c, &c.workspace.tabs[idx]);
        let Some(owner) = &tasks.pending_duplicate_owner else { return };
        if tasks.open_rx.is_none() || tasks.open_path.is_none() || !tasks.busy
            || tasks.open_ctrl.as_ref().is_none_or(|ctrl| ctrl.is_cancelled())
            || shared || wb.path.is_some() || wb.dirty
            || tasks.saving.is_some() || tasks.csv_export.is_some()
            || wb.sheets.len() != 1 || !wb.sheets[0].is_empty()
        {
            // The user cancelled or repurposed the slot. Only release the
            // duplicate open, never discard an edit or another document task.
            let (c, _) = host.io_mut();
            let tasks = match &mut c.workspace.tabs[idx] {
                TabSlot::Active => c.tasks,
                TabSlot::Parked(doc) => &mut doc.core.tasks,
            };
            tasks.pending_duplicate_owner = None;
            if tasks.open_label.is_some() {
                tasks.open_rx = None;
                tasks.open_aux_rx = None;
                tasks.open_aux_pending = false;
                tasks.base_hash_rx = None;
                tasks.open_untrusted_xlinks = None;
                tasks.open_ctrl = None;
                tasks.open_label = None;
                tasks.open_path = None;
                tasks.open_started = None;
                tasks.busy = false;
            }
            return;
        }
        if host.is_modal_blocking_open() || host.edit_doc_uid() == Some(uid)
            || host.workbook_draft_window(Some(uid)).is_some() || host.tab_has_queued_edits(idx)
        {
            return;
        }
        let mut owner_slot = None;
        for (i, tab) in c.workspace.tabs.iter().enumerate() {
            if i == idx { continue; }
            let (other, wb, tasks, _) = tab_parts(&c, tab);
            if wb.path.as_ref() == Some(owner) || (other < uid && tasks.open_path.as_ref() == Some(owner)) {
                owner_slot = Some(i);
                break;
            }
            if tasks.saving.as_ref().is_some_and(|save| &save.target == owner)
                || tasks.csv_export.as_ref().is_some_and(|job| &job.target == owner)
            {
                return; // never load the pre-save contents of a pending destination
            }
        }
        (idx == c.workspace.active_tab, owner_slot, tasks.open_path.clone())
    };
    let Some(owner_slot) = owner_slot else {
        // A closed or renamed owner no longer represents this request. Reuse
        // the original slot, even when parked, without navigating the live tab.
        let paths = open_candidates(host, uid, false);
        if let Some(request) = request {
            start_open_worker(host, idx, request, paths);
        }
        return;
    };
    if active {
        if host.is_editing() { return; }
        tabs::switch_tab(host, owner_slot);
        if host.io_ref().0.doc_uid == uid { return; }
    }
    if let Some(idx) = tabs::find_tab_by_uid(host, uid) {
        tabs::force_close_tab(host, idx);
    }
}

// Keep the path reserved on its original tab until the user confirms or cancels.
// A parked tab must not display a password prompt over an unrelated workbook.
fn wait_for_open_password(tasks: &mut DocumentTasks, path: &Path, error: String) {
    tasks.pending_open_password = (tasks.open_path.as_deref() == Some(path)).then_some(error);
    tasks.busy = false;
    tasks.open_label = None;
    tasks.open_started = None;
    tasks.open_ctrl = None;
    tasks.open_aux_rx = None;
    tasks.open_aux_pending = false;
    tasks.open_untrusted_xlinks = None;
    tasks.base_hash_rx = None;
}

/// Called on the first delivery (or a disconnected worker). A member reload
/// must install a matching Loaded before any following calculation is usable.
/// Its slot still owns a real document, never a duplicate/password placeholder.
fn reject_member_reload(
    tasks: &mut DocumentTasks, uid: u64, generation: u64,
    doc: &mut crate::doc_session::DocState, current: &Workbook,
    messages: &mut Vec<OpenMsg>, blocked: bool,
) -> Option<String> {
    use crate::i18n::pick;
    let join = tasks.member_join.as_ref().filter(|j| j.step == JoinStep::Loading)?;
    let reason = match messages.first() {
        Some(OpenMsg::Loaded(loaded, ..)) if !blocked && join.matches(uid, generation, doc, current)
            && loaded.path.as_ref() == Some(&join.original)
            && tasks.open_path.as_ref() == Some(&join.original)
            && tasks.open_ctrl.as_ref().is_some_and(|ctrl| !ctrl.is_cancelled())
            && tasks.saving.is_none() && tasks.csv_export.is_none() && !tasks.has_unfinished_edit()
            => return None,
        _ if tasks.open_ctrl.as_ref().is_some_and(|ctrl| ctrl.is_cancelled()) =>
            pick("已取消重新加载。", "Reload cancelled."),
        Some(OpenMsg::DuplicatePath(_)) => pick(
            "另一标签已打开、正在打开或正在保存原文件。",
            "Another tab has the original open or is opening or saving it.",
        ),
        Some(OpenMsg::NeedsPassword(_) | OpenMsg::PasswordFailed(..)) => pick(
            "原文件需要打开密码，无法自动重新加载。",
            "The original requires an open password and cannot be reloaded automatically.",
        ),
        Some(OpenMsg::Loaded(..)) => pick(
            "重新加载期间文档或编辑状态已变化。", "The document or edit state changed during reload.",
        ),
        Some(OpenMsg::Failed(error)) => error.as_str(),
        _ => pick("重新加载意外中断。", "Reload interrupted."),
    };
    let next = if join.copy.is_some() {
        pick("已保留本地副本及当前编辑。请手动打开原文件并加入协作。",
            "Your local copy and edits were kept. Open the original manually to join.")
    } else {
        pick("已保留本地内容。请先另存副本，再手动打开原文件并加入协作。",
            "Your local edits were kept. Save a copy first, then open the original manually to join.")
    };
    let detail = format!("{reason} {next}");
    doc.load.push_notice(NoticeBanner {
        level: NoticeLevel::Warn,
        title: pick("未加入协作", "Could not join collaboration").into(),
        detail: detail.clone(),
        actions: Vec::new(),
        tag: Some("member_reload_failed"),
        target_doc_uid: Some(uid),
    });
    // Retire both the already drained batch and any later auxiliary results.
    if !messages.is_empty() {
        crate::recalc_sched::dispose_large_value(std::mem::take(messages));
    }
    tasks.discard_open_results();
    tasks.busy = false;
    tasks.base_hash_rx = None;
    tasks.open_aux_pending = false;
    tasks.open_untrusted_xlinks = None;
    tasks.pending_open_password = None;
    Some(detail)
}

/// 处理后台打开/重算的结果
pub(crate) fn poll_open<H: DocIoHost>(host: &mut H) {
    let mut msgs: Vec<OpenMsg> = Vec::new();
    let mut disconnected = false;
    {
        let (c, _) = host.io_mut();
        if c.doc.collab.joined_doc || c.doc.collab.in_snapshot {
            c.tasks.checking_open_formulas = false;
        }
        if let Some(rx) = &c.tasks.open_rx {
            loop {
                match rx.try_recv() {
                    Ok(m) => msgs.push(m),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
    }
    let had_msgs = !msgs.is_empty();
    let mut finished = false;
    if (had_msgs || disconnected) && host.io_ref().0.tasks.joining_at(JoinStep::Loading) {
        let pending = join_draft_pending(host)
            || super::save::closing_document(host, host.io_ref().0.doc_uid);
        let (c, _) = host.io_mut();
        if let Some(detail) = reject_member_reload(
            c.tasks, *c.doc_uid, *c.doc_gen, c.doc, c.wb, &mut msgs, pending || c.net.is_some(),
        ) {
            *c.status = detail;
            finished = true;
        }
    }
    for msg in msgs {
        match msg {
            OpenMsg::DuplicatePath(owner) => {
                host.io_mut().0.tasks.pending_duplicate_owner = Some(owner);
            }
            OpenMsg::Loaded(wb, checking_formulas, diag, base_hash) => {
                if host.io_ref().0.tasks.joining_at(JoinStep::Loading) {
                    host.reset_editor_state();
                }
                if std::env::var("SC_LOAD_PROF").is_ok() {
                    eprintln!("[open] editable {:.3}s", since_start());
                }
                // 文件缓存内容已到达前台：立即解除全屏「正在打开」点击遮罩，使双机瞬间可点选可编辑！
                let (old_uid, new_uid, reveal_probe, wb_path, aux_pending) = {
                    let (c, a) = host.io_mut();
                    let old_uid = *c.doc_uid;
                    c.tasks.busy = false;
                    c.tasks.open_label = None;
                    c.tasks.clear_open_ctrl();
                    c.tasks.pictures.forget();
                    c.doc.calc.deps_pending = false;
                    c.doc.calc.deps_built = false;
                    c.doc.calc.bg_deps_rx = None;
                    if let Some(cancel) = c.doc.calc.bg_recalc_cancel.take() {
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    c.doc.calc.bg_recalc_rx = None;
                    if !base_hash.is_empty() {
                        c.tasks.base_hash_rx = None;
                    }
                    c.doc.collab.wb_base_hash = base_hash;
                    // The workbook now matches the disk, so earlier refusals no longer apply.
                    c.doc.collab.host_resume = None;
                    c.doc.collab.join_backoff = None;
                    c.doc.collab.foreign_host_block = None;
                    c.doc.collab.last_host_saved_hhmm = None;
                    c.tasks.autosave_paused_for_foreign_host = None;
                    c.doc.load.show_load_diag = should_open_load_diag(&wb, &diag);
                    c.doc.load.load_diag = if diag.is_complete() { None } else { Some(*diag) };
                    let old_wb = std::mem::replace(c.wb, *wb);
                    drop_large_workbook_and_collect(old_wb);
                    // Steps recorded before belong to the sheets that were just replaced.
                    c.undo.clear();
                    c.tasks.open_recalc_revs =
                        c.wb.sheets.iter().map(|s| s.cell_revision()).collect();
                    c.tasks.open_tracked_revs = c.tasks.open_recalc_revs.clone();
                    c.tasks.open_baseline_fp =
                        Some(document_tasks::OpenBaselineFingerprint::capture(c.wb));
                    c.doc.calc.manual_calc = c.wb.calc_manual;
                    // A save or an AI read must treat first-paint caches as pending until
                    // the open worker certifies them or publishes its calculation.
                    c.tasks.checking_open_formulas = checking_formulas;
                    c.tasks.refresh_pivots_on_open =
                        if c.wb.document_signature_source.is_some() {
                            Vec::new()
                        } else {
                            c.wb
                                .pivots
                                .iter()
                                .filter(|p| p.options.refresh_on_load)
                                .map(|p| p.id)
                                .collect()
                        };
                    c.workspace.wb_epoch += 1;
                    *c.doc_uid = next_doc_uid();
                    replace_deps(
                        &mut c.doc.calc.deps,
                        sheetcore::formula::deps::Deps::empty().into(),
                    );
                    c.doc.calc.pending_dep_updates.clear();
                    c.doc.calc.open_edited_keys.clear();
                    c.doc.calc.open_edited_keys_overflow = false;
                    let local_pos = c.wb.path.as_deref().and_then(crate::open_positions::lookup);
                    let resolved = crate::open_positions::resolve_open_view(
                        c.wb,
                        a.prefs.grid_density,
                        local_pos.as_ref(),
                    );
                    *c.sheet_idx = resolved.sheet_idx;
                    c.doc.view.sheet_views = resolved.sheet_views;
                    c.doc.view.zoom = resolved.zoom;
                    c.doc.view.show_gridlines = resolved.show_gridlines;
                    c.doc.view.show_headings = resolved.show_headings;
                    // 调试：SC_SEL=r,c 时保留启动时的选区，便于无界面验证
                    let reveal_probe = if std::env::var("SC_SEL").is_err()
                        && std::env::var("SC_SEL_STEP").is_err()
                    {
                        *c.sel = resolved.sel;
                        *c.sel_end = resolved.sel;
                        c.doc.view.scroll = resolved.scroll;
                        Some(resolved.reveal_sel)
                    } else {
                        c.doc.view.scroll = Vec2::ZERO;
                        Some(std::env::var("SC_SCROLL_Y").is_err())
                    };
                    *c.doc_gen = 0;
                    if let Some(join) = c.tasks.member_join.as_mut().filter(|j| j.step == JoinStep::Loading) {
                        c.doc.bump_instance_epoch();
                        join.loaded(*c.doc_uid, *c.doc_gen, c.doc);
                    }
                    c.doc.audit.rev.clear();
                    c.doc.analysis.views.clear();
                    c.doc.analysis.views_edited = false;
                    c.doc.analysis.view_active = None;
                    (
                        old_uid,
                        *c.doc_uid,
                        reveal_probe,
                        c.wb.path.clone(),
                        c.tasks.open_aux_pending,
                    )
                };
                host.invalidate_caches_on_doc_switch();
                host.forget_closed_doc_caches(old_uid);
                host.clear_notice_tag("load_incomplete");
                host.ai_sync_sandbox_mounts(new_uid);
                if let Some(reveal) = reveal_probe {
                    host.set_reveal_probe_selection(reveal);
                }
                host.cancel_edit();
                host.clear_audit_archive_msg();
                if let Some(p) = wb_path.clone() {
                    if !aux_pending {
                        recent::touch(&p);
                        *host.io_mut().1.recent_cache = None;
                        host.tree_set_recent(recent::load());
                    }
                    // 命令行可能给的是相对路径，文件树要用绝对路径才能挂到盘符下面
                    let abs = plain_path(&p);
                    host.tree_locate_current(abs);
                }
                if aux_pending {
                    let (c, _) = host.io_mut();
                    let p = c.wb.path.clone();
                    let fast_state = if open_formulas::is_non_ooxml_audit_unsupported(p.as_deref())
                        && c.wb.audit.log.is_none()
                        && !c.wb.audit.has_anomaly()
                    {
                        audit_ui::DocAuditState {
                            auto_enable_disabled: true,
                            ..audit_ui::DocAuditState::default()
                        }
                    } else {
                        audit_ui::init_audit_state_fast(c.wb, p.as_deref())
                    };
                    if let Some(old_base) = c.doc.audit.audit_state.baseline.take() {
                        audit_ui::drop_audit_baseline_arc(old_base);
                    }
                    c.doc.audit.audit_state = fast_state;
                } else {
                    host.reload_revisions_after_open();
                    host.on_workbook_loaded_audit();
                    // 工作表视图（存在本机，按文件路径分）
                    let key = host.views_key();
                    let c = host.io_mut().0;
                    c.doc.analysis.views = ui_prefs::bind_views(c.wb, ui_prefs::load_views(&key));
                }
                let (n, sharing_notice, incomplete_notice, elapsed_ms) = {
                    let (c, a) = host.io_mut();
                    let n: usize = c.wb.sheets.iter().map(|s| s.len()).sum();
                    *c.status = if c.doc.calc.manual_calc {
                        format!("已打开（{n} 个非空单元格，手动计算：按 F9 重算）")
                    } else if checking_formulas {
                        format!("已打开（{n} 个非空单元格），正在更新公式…")
                    } else {
                        format!("已打开（{n} 个非空单元格）")
                    };
                    let sharing_notice = c.wb.file_sharing.as_ref().and_then(|sharing| {
                        (sharing.requires_password() || sharing.read_only_recommended).then(|| {
                            NoticeBanner {
                                level: NoticeLevel::Warn,
                                title: if sharing.requires_password() {
                                    "原文件设置了修改密码"
                                } else {
                                    "作者建议以只读方式打开"
                                }
                                .into(),
                                detail: if sharing.requires_password() {
                                    "保存到原路径时请输入修改密码，也可另存为副本。"
                                } else {
                                    "可将改动另存为副本，保留原文件。"
                                }
                                .into(),
                                actions: vec![("另存为".into(), NoticeAction::SaveAs)],
                                tag: Some("file_sharing"),
                                target_doc_uid: Some(*c.doc_uid),
                            }
                        })
                    });
                    // 不完整或非无缝受限兼容打开时必须压过普通提示：挂上持久分级横幅，用户可随时点击「查看详情」
                    let incomplete_notice = c
                        .doc
                        .load
                        .load_diag
                        .as_ref()
                        .and_then(|d| build_load_incomplete_notice(c.wb, d, *c.doc_uid));
                    (
                        n,
                        sharing_notice,
                        incomplete_notice,
                        a.t0.elapsed().as_millis(),
                    )
                };
                if let Some(b) = sharing_notice {
                    host.set_notice(b);
                }
                if let Some(banner) = incomplete_notice {
                    host.set_notice(banner);
                }
                eprintln!("[open] 已显示缓存值 {n} 格，距启动 {elapsed_ms}ms");
                if debug_flags::has_any_sc() {
                    host.run_post_load_probes();
                }
                let post_collab = {
                    let (c, a) = host.io_mut();
                    if c.tasks.pending_host {
                        c.tasks.pending_host = false;
                        c.doc.collab.awaiting_initial_discovery = false;
                        0u8
                    } else if c.tasks.joining_at(JoinStep::Loaded) {
                        c.doc.collab.awaiting_initial_discovery = false;
                        2u8 // claimed below, just like a parked load
                    } else if let Some(addr) = c.tasks.pending_join.take() {
                        c.doc.collab.awaiting_initial_discovery = false;
                        drop((c, a));
                        host.set_join_addr(addr);
                        1u8
                    } else if c
                        .wb
                        .path
                        .as_deref()
                        .is_some_and(session_lock::is_unc_path)
                    {
                        let has_async_wake = c.doc.collab.host_start_wake_ctx.is_some()
                            || a.shared_instance_state
                                .as_ref()
                                .and_then(|st| st.lock().ok().and_then(|g| g.wake_ctx.clone()))
                                .is_some();
                        c.doc.collab.awaiting_initial_discovery =
                            c.net.is_none() && c.doc.collab.auto_share && !c.wb.dirty;
                        if has_async_wake {
                            // 已有 UI 唤醒上下文时直接走异步 `cellan-host-preflight` 线程，零 UI 阻塞且无需干等 SessionMonitor ~1.9s 轮询
                            3u8
                        } else {
                            // 无异步唤醒上下文时推迟至首帧渲染后的 SessionMonitor 异步发现，避免 SMB 元数据读取阻塞开表首帧
                            c.doc.collab.auto_tick = None;
                            2u8
                        }
                    } else {
                        c.doc.collab.awaiting_initial_discovery = c.wb.path.is_some()
                            && c.net.is_none()
                            && c.doc.collab.auto_share
                            && !c.wb.dirty;
                        3u8
                    }
                };
                match post_collab {
                    0 => host.start_host(),
                    1 => host.join_shared_in_place(),
                    3 => host.try_auto_join(),
                    _ => {}
                }
            }
            OpenMsg::RecalcCancelled => {
                let (c, _) = host.io_mut();
                c.doc.calc.deps_pending = false;
                c.tasks.busy = false;
                c.tasks.recalc_cancel = None;
                c.tasks.recalc_done = None;
                c.tasks.recalc_total = None;
                *c.status = "已取消重算（未写回，保持原值）".into();
                finished = true;
                continue;
            }
            OpenMsg::RecalcedWb(wb, deps, epoch, doc_gen, full) => {
                let adopted = {
                    let (c, _) = host.io_mut();
                    c.doc.calc.deps_pending = false;
                    c.tasks.recalc_cancel = None;
                    c.tasks.recalc_done = None;
                    c.tasks.recalc_total = None;
                    c.tasks.busy = false;
                    let revs = std::mem::take(&mut c.tasks.open_recalc_revs);
                    // 归属判定：若单元格内容未变（即使期间改了字体/填充/列宽等纯格式导致 doc_gen 递增），
                    // 依然安全采纳 F9 重算结果并保留期间的新格式。
                    if epoch == c.workspace.wb_epoch {
                        if doc_gen == *c.doc_gen {
                            H::apply_recalculated_workbook(c.wb, *wb);
                            true
                        } else if !revs.is_empty() {
                            let snap = CalculatedSnapshot {
                                revisions: revs,
                                workbook: wb,
                            };
                            snap.apply(c.wb)
                        } else {
                            crate::recalc_sched::drop_large_boxed_workbook_and_collect(wb);
                            false
                        }
                    } else {
                        crate::recalc_sched::drop_large_boxed_workbook_and_collect(wb);
                        false
                    }
                };
                if adopted {
                    host.cancel_silent_recalc();
                    host.invalidate_cf_stats();
                    let (c, _) = host.io_mut();
                    c.wb.mark_recalc_synced();
                    if full {
                        c.tasks.needs_full = false;
                        c.tasks.dirty_recalc_seeds.clear();
                    }
                    c.doc.calc.manual_calc = c.wb.calc_manual;
                    c.workspace.wb_epoch += 1;
                    if let Some(pending) = c.doc.collab.pending_host_start.as_mut()
                        && pending.doc_uid == *c.doc_uid
                        && pending.path == c.wb.path
                    {
                        pending.wb_epoch = c.workspace.wb_epoch;
                    }
                    c.doc.calc.recalc_epoch_bumps = c.doc.calc.recalc_epoch_bumps.wrapping_add(1);
                    c.doc.calc.note_recalc_gen_bump();
                    c.doc.collab.history_last_epoch = c.workspace.wb_epoch;
                    replace_deps(&mut c.doc.calc.deps, deps.into());
                    c.doc.calc.pending_dep_updates.clear();
                    c.doc.calc.deps_built = true;
                    crate::collab_session::bump_doc_gen_preserving_shared(
                        *c.doc_uid,
                        c.doc_gen,
                        c.wb,
                        &mut c.doc.collab,
                    );
                    *c.status = if c.doc.calc.manual_calc {
                        "重算完成（仍为手动计算模式）".into()
                    } else {
                        "重算全部完成".into()
                    };
                    crate::recalc_sched::collect_current_thread_heap_light();
                    eprintln!("[open] 手动重算完成");
                } else {
                    drop_large_deps_and_collect(deps.into());
                    *host.io_mut().0.status = "重算结果已过期（期间有单元格值编辑），已丢弃".into();
                }
                finished = true;
                continue;
            }
            OpenMsg::DepsReady(mut deps, links) => {
                let (deps_to_install, need_silent_bg, xlink_hint) = {
                    let (c, _) = host.io_mut();
                    c.doc.calc.deps_pending = false;
                    c.tasks.busy = false;
                    let open_edits = std::mem::take(&mut c.doc.calc.open_edited_keys);
                    let open_overflow = std::mem::take(&mut c.doc.calc.open_edited_keys_overflow);
                    let baseline_fp = c.tasks.open_baseline_fp.take();
                    let tracked_revs = std::mem::take(&mut c.tasks.open_tracked_revs);
                    let invariants_ok = baseline_fp.as_ref().is_some_and(|fp| fp.matches(c.wb));
                    let tracked_revs_ok = tracked_revs.len() == c.wb.sheets.len()
                        && c.wb
                            .sheets
                            .iter()
                            .zip(&tracked_revs)
                            .all(|(sh, &rev)| sh.cell_revision() == rev);
                    let mut deps_to_install = None;
                    let mut need_silent_bg = false;
                    if !c.doc.collab.joined_doc && !c.doc.collab.in_snapshot {
                        if *c.doc_gen == 0 {
                            c.wb.links = links;
                            deps_to_install = Some(deps.into());
                            c.doc.calc.deps_built = true;
                            c.wb.mark_recalc_synced();
                            if !c.doc.calc.manual_calc
                                && c.wb.sheets.iter().any(|sh| sh.has_formulas())
                            {
                                *c.status = if c.wb.calc_pending
                                    && c.doc.load.load_diag.as_ref().is_some_and(|d| {
                                        sheetcore::xlsx::is_preserved_biff_reference_warning(
                                            c.wb, d,
                                        )
                                    }) {
                                    "已显示上次保存的结果，外部公式输入不全，尚未重算".into()
                                } else {
                                    "已打开，已复用公式缓存".into()
                                };
                            }
                        } else {
                            let same_sheet_count =
                                c.tasks.open_recalc_revs.len() == c.wb.sheets.len();
                            let no_cell_changes = invariants_ok
                                && same_sheet_count
                                && c.wb
                                    .sheets
                                    .iter()
                                    .zip(&c.tasks.open_recalc_revs)
                                    .all(|(sh, &rev)| sh.cell_revision() == rev);
                            if no_cell_changes {
                                // Only styles/layout changed during open — reuse deps & caches!
                                c.wb.links = links;
                                deps_to_install = Some(deps.into());
                                c.doc.calc.deps_built = true;
                                c.wb.mark_recalc_synced();
                            } else if invariants_ok
                                && tracked_revs_ok
                                && !open_overflow
                                && same_sheet_count
                                && !open_edits.is_empty()
                                && !deps.requires_full_recalc()
                            {
                                // Incrementally update loaded deps for the few user edits made during open
                                // instead of discarding the entire graph and restarting full recalc.
                                crate::recalc_sched::catch_up_graph(
                                    &mut deps,
                                    c.wb,
                                    open_edits.iter().copied(),
                                );
                                c.wb.links = links;
                                deps_to_install = Some(deps.into());
                                c.doc.calc.deps_built = true;
                                if !c.doc.calc.manual_calc {
                                    c.tasks.needs_full = false;
                                    c.tasks.dirty_recalc_seeds.extend(open_edits);
                                }
                            } else {
                                drop_large_deps_and_collect(deps.into());
                                if !c.doc.calc.manual_calc {
                                    // The graph describes the file as loaded, before structural/bulk/untracked edits.
                                    need_silent_bg = true;
                                }
                            }
                        }
                    } else {
                        drop_large_deps_and_collect(deps.into());
                    }
                    let xlink_hint = c
                        .tasks
                        .open_untrusted_xlinks
                        .take()
                        .map(|f| f.load(std::sync::atomic::Ordering::Acquire))
                        .unwrap_or(0);
                    (deps_to_install, need_silent_bg, xlink_hint)
                };
                if let Some(d) = deps_to_install {
                    host.set_deps(d);
                }
                if need_silent_bg {
                    host.request_silent_bg_recalc();
                }
                xlinks::maybe_show_untrusted_xlink_banner_with_hint(host, xlink_hint);
                finished = true;
                continue;
            }
            OpenMsg::Recalced(wb, deps) => {
                enum RecalcedOutcome {
                    Skip,
                    DiscardNeedSilentBg,
                    Applied {
                        partial_deps: Option<std::sync::Arc<sheetcore::formula::deps::Deps>>,
                        xlink_hint: u8,
                        need_sc_filter: bool,
                    },
                }
                let outcome = {
                    let (c, a) = host.io_mut();
                    let revs = std::mem::take(&mut c.tasks.open_recalc_revs);
                    let open_edits = std::mem::take(&mut c.doc.calc.open_edited_keys);
                    let open_overflow = std::mem::take(&mut c.doc.calc.open_edited_keys_overflow);
                    let baseline_fp = c.tasks.open_baseline_fp.take();
                    let tracked_revs = std::mem::take(&mut c.tasks.open_tracked_revs);
                    let invariants_ok = baseline_fp.as_ref().is_some_and(|fp| fp.matches(c.wb));
                    let tracked_revs_ok = tracked_revs.len() == c.wb.sheets.len()
                        && c.wb
                            .sheets
                            .iter()
                            .zip(&tracked_revs)
                            .all(|(sh, &rev)| sh.cell_revision() == rev);
                    c.doc.calc.deps_pending = false;
                    if c.doc.collab.in_snapshot || c.doc.collab.joined_doc {
                        // The room snapshot owns the values, graph and pending edits.
                        drop_large_workbook_and_collect(*wb);
                        drop_large_deps_and_collect(deps.into());
                        c.tasks.busy = false;
                        RecalcedOutcome::Skip
                    } else {
                        let mut deps_slot = Some(deps);
                        c.workspace.wb_epoch += 1;
                        if let Some(pending) = c.doc.collab.pending_host_start.as_mut()
                            && pending.doc_uid == *c.doc_uid
                            && pending.path == c.wb.path
                        {
                            pending.wb_epoch = c.workspace.wb_epoch;
                        }
                        c.doc.calc.recalc_epoch_bumps =
                            c.doc.calc.recalc_epoch_bumps.wrapping_add(1);
                        let xlinks_auto_updated: Vec<String> = wb
                            .links
                            .iter()
                            .filter(|l| l.refreshed)
                            .map(sheetcore::xlinks::label)
                            .collect();
                        let mut adopted_partial_edits = false;
                        let mut partial_deps = None;
                        let mut discarded = false;
                        if *c.doc_gen != 0 {
                            let can_patch_open_edits =
                                invariants_ok && tracked_revs_ok && !open_overflow;
                            let apply_outcome = if invariants_ok && !revs.is_empty() {
                                CalculatedSnapshot {
                                    revisions: revs,
                                    workbook: wb,
                                }
                                .apply_with_deps_and_edits(
                                    c.wb,
                                    can_patch_open_edits
                                        .then(|| deps_slot.as_deref())
                                        .flatten(),
                                    &open_edits,
                                )
                            } else {
                                drop_large_workbook_and_collect(*wb);
                                document_tasks::ApplyOutcome::NeedsFullRecalc
                            };
                            match apply_outcome {
                                document_tasks::ApplyOutcome::FullySynced => {}
                                document_tasks::ApplyOutcome::PartialUntaintedAdopted
                                    if can_patch_open_edits && !open_edits.is_empty() =>
                                {
                                    if let Some(mut d) = deps_slot.take() {
                                        crate::recalc_sched::catch_up_graph(
                                            &mut d,
                                            c.wb,
                                            open_edits.iter().copied(),
                                        );
                                        partial_deps = Some(d.into());
                                    }
                                    c.doc.calc.deps_built = true;
                                    c.tasks.needs_full = false;
                                    c.tasks.dirty_recalc_seeds.extend(open_edits);
                                    c.tasks.dirty_recalc_seeds.extend(document_tasks::take_partial_spill_reseeds());
                                    c.wb.calc_pending = !c.tasks.dirty_recalc_seeds.is_empty();
                                    c.tasks.busy = false;
                                    adopted_partial_edits = true;
                                }
                                _ => {
                                    if let Some(d) = deps_slot.take() {
                                        drop_large_deps_and_collect(d.into());
                                    }
                                    c.tasks.busy = false;
                                    c.doc.calc.deps_built = false;
                                    *c.status = if c.doc.calc.manual_calc {
                                        "已打开（手动计算：按 F9 重算）"
                                    } else {
                                        "已打开，正在更新公式…"
                                    }
                                    .into();
                                    eprintln!("[open] 丢弃后台结果（期间有值编辑），等空闲补算");
                                    discarded = true;
                                }
                            }
                        } else {
                            H::apply_recalculated_workbook(c.wb, *wb);
                            if let Some(log) = c.wb.audit.log.clone() {
                                log.bind_workbook_sheets(c.wb);
                            }
                            if !c.wb.dirty && c.doc.audit.audit_state.baseline.is_some() {
                                audit_ui::replace_audit_baseline(
                                    &mut c.doc.audit.audit_state.baseline,
                                    Some(std::sync::Arc::new(c.wb.clone())),
                                );
                            }
                        }
                        if discarded {
                            RecalcedOutcome::DiscardNeedSilentBg
                        } else {
                            if !adopted_partial_edits {
                                c.wb.mark_recalc_synced();
                                if let Some(d) = deps_slot.take() {
                                    replace_deps(&mut c.doc.calc.deps, d.into());
                                }
                                c.doc.calc.pending_dep_updates.clear();
                                c.doc.calc.deps_built = true;
                                c.tasks.needs_full = false;
                            }
                            *a.xlink_last_check = None;
                            let xlink_hint = c
                                .tasks
                                .open_untrusted_xlinks
                                .take()
                                .map(|f| f.load(std::sync::atomic::Ordering::Acquire))
                                .unwrap_or(0);
                            c.doc.calc.manual_calc = c.wb.calc_manual;
                            c.tasks.busy = false;
                            let n: usize = c.wb.sheets.iter().map(|s| s.len()).sum();
                            *c.status = if let Some(diag) = c.doc.load.load_diag.as_ref().filter(|d| {
                                d.has_fatal()
                                    && !sheetcore::xlsx::is_preserved_biff_reference_warning(
                                        c.wb, d,
                                    )
                                    && !is_biff8_seamless_open(c.wb, d)
                                    && !is_biff8_compat_inplace_open(c.wb, d)
                            }) {
                                diag.summary()
                            } else if !xlinks_auto_updated.is_empty() {
                                format!(
                                    "已打开并自动同步外部链接：{}（共 {} 个非空单元格）",
                                    xlinks_auto_updated.join("、"),
                                    n
                                )
                            } else if c.doc.calc.manual_calc {
                                format!("已打开（{n} 个非空单元格，手动计算：按 F9 重算）")
                            } else {
                                format!("已打开并重算完成（{n} 个非空单元格）")
                            };
                            eprintln!("[open] 后台重算完成 {n} 格");
                            let need_sc_filter = std::env::var("SC_FILTER").is_ok()
                                && c.wb.sheet(*c.sheet_idx).filters().next().is_none();
                            RecalcedOutcome::Applied {
                                partial_deps,
                                xlink_hint,
                                need_sc_filter,
                            }
                        }
                    }
                };
                match outcome {
                    RecalcedOutcome::Skip => {
                        finished = true;
                        continue;
                    }
                    RecalcedOutcome::DiscardNeedSilentBg => {
                        host.invalidate_cf_stats();
                        host.request_silent_bg_recalc();
                        finished = true;
                        continue;
                    }
                    RecalcedOutcome::Applied {
                        partial_deps,
                        xlink_hint,
                        need_sc_filter,
                    } => {
                        host.invalidate_cf_stats();
                        if let Some(d) = partial_deps {
                            host.set_deps(d);
                        }
                        xlinks::maybe_show_untrusted_xlink_banner_with_hint(host, xlink_hint);
                        finished = true;
                        if need_sc_filter {
                            host.start_filter();
                        }
                    }
                }
            }
            OpenMsg::NeedsPassword(path) => {
                let (c, _) = host.io_mut();
                c.doc.calc.deps_pending = false;
                wait_for_open_password(c.tasks, &path, String::new());
                *c.status = "此文件受密码保护，请输入打开密码".into();
                finished = true;
            }
            OpenMsg::PasswordFailed(path, err) => {
                let rebuild_deps = {
                    let (c, _) = host.io_mut();
                    c.doc.calc.deps_pending = false;
                    *c.status = err.clone();
                    wait_for_open_password(c.tasks, &path, err);
                    if !c.doc.calc.deps_built {
                        c.doc.calc.deps_built = true;
                        Some(sheetcore::formula::deps::Deps::build(c.wb).into())
                    } else {
                        None
                    }
                };
                if let Some(d) = rebuild_deps {
                    host.set_deps(d);
                }
                finished = true;
            }
            OpenMsg::Failed(e) => {
                let (need_silent_bg, rebuild_deps) = {
                    let (c, _) = host.io_mut();
                    let need_silent_bg = c.tasks.checking_open_formulas
                        && !c.doc.collab.joined_doc
                        && !c.doc.collab.in_snapshot;
                    c.doc.calc.deps_pending = false;
                    *c.status = if e.contains(sheetcore::xlsx::LOAD_CANCELLED_ERR) {
                        "已取消打开".into()
                    } else {
                        e
                    };
                    c.tasks.busy = false;
                    // A failed replacement leaves the previous workbook visible; only rebuild deps if missing.
                    let rebuild_deps = if !c.doc.calc.deps_built {
                        c.doc.calc.deps_built = true;
                        Some(sheetcore::formula::deps::Deps::build(c.wb).into())
                    } else {
                        None
                    };
                    (need_silent_bg, rebuild_deps)
                };
                if need_silent_bg {
                    host.request_silent_bg_recalc();
                }
                if let Some(d) = rebuild_deps {
                    host.set_deps(d);
                }
                finished = true;
            }
        }
    }

    // Drain parallel post-open auxiliary data (audit verification, revision log, recent list,
    // saved views) once `OpenMsg::Loaded` has installed the new workbook (`open_label.is_none()`).
    let (recent_paths_update, audit_banner) = {
        let (c, a) = host.io_mut();
        let mut recent_paths_update = None;
        let mut audit_banner = None;
        if c.doc.collab.joined_doc || c.doc.collab.in_snapshot {
            c.tasks.open_aux_rx = None;
            c.tasks.open_aux_pending = false;
        } else if c.tasks.open_label.is_none()
            && let Some(rx) = &c.tasks.open_aux_rx
        {
            match rx.try_recv() {
                Ok(aux) => {
                    c.tasks.open_aux_rx = None;
                    c.tasks.open_aux_pending = false;
                    if let Some(paths) = aux.recent_paths {
                        *a.recent_cache = None;
                        recent_paths_update = Some(paths);
                    }
                    let live_new_len = c.doc.audit.rev.len();
                    if !aux.revisions.is_empty() {
                        let live_new = std::mem::take(&mut c.doc.audit.rev);
                        let mut merged = aux.revisions;
                        merged.extend(live_new);
                        if merged.len() > 500 {
                            let overflow = merged.len() - 500;
                            merged.drain(0..overflow);
                        }
                        c.doc.audit.rev = merged;
                    }
                    if !c.doc.analysis.views_edited && c.doc.analysis.views.is_empty() && !aux.views.is_empty() {
                        c.doc.analysis.views = ui_prefs::bind_views(c.wb, aux.views);
                    }
                    let path = c.wb.path.clone();
                    let skip_audit_apply = aux.audit_verification.is_none()
                        && open_formulas::is_non_ooxml_audit_unsupported(path.as_deref())
                        && c.wb.audit.log.is_none()
                        && !c.wb.audit.has_anomaly();
                    if skip_audit_apply {
                        c.doc.audit.audit_state.auto_enable_disabled = true;
                        c.doc.audit.audit_state.verification = None;
                    } else if let Some(b) = audit_ui::apply_loaded_audit_verification(
                        &mut c.doc.audit.audit_state,
                        c.wb,
                        path.as_deref(),
                        aux.audit_verification,
                        *c.doc_uid,
                    ) {
                        audit_banner = Some(b);
                    }
                    c.doc.audit.audit_state.rev_count_at_last_save =
                        c.doc.audit.rev.len().saturating_sub(live_new_len);
                    let _ = aux.device_pubkey;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    c.tasks.open_aux_rx = None;
                    c.tasks.open_aux_pending = false;
                }
            }
        }
        (recent_paths_update, audit_banner)
    };
    if let Some(paths) = recent_paths_update {
        host.tree_set_recent(paths);
    }
    if let Some(b) = audit_banner {
        host.set_notice(b);
    }

    let duplicate = {
        let (c, _) = host.io_ref();
        c.tasks.pending_duplicate_owner.is_some().then_some(c.doc_uid)
    };
    if duplicate.is_none() && (finished || disconnected) {
        let need_silent_bg = {
            let (c, _) = host.io_mut();
            let mut need_silent_bg = false;
            if disconnected && !finished {
                if c.tasks.checking_open_formulas
                    && !c.doc.collab.joined_doc
                    && !c.doc.collab.in_snapshot
                {
                    need_silent_bg = true;
                }
                c.tasks.busy = false;
                c.tasks.recalc_cancel = None;
                c.tasks.recalc_done = None;
                c.tasks.recalc_total = None;
                if !had_msgs {
                    *c.status = "后台打开/重算任务意外中止".into();
                }
            }
            if c.tasks.open_label.is_some() {
                // No Loaded message installed the workbook associated with this hash.
                c.tasks.base_hash_rx = None;
            }
            c.tasks.open_rx = None;
            c.tasks.member_join.take_if(|j| j.step == JoinStep::Loading);
            c.tasks.open_aux_rx = None;
            c.tasks.open_aux_pending = false;
            c.tasks.open_baseline_fp = None;
            c.tasks.open_tracked_revs.clear();
            c.tasks.checking_open_formulas = false;
            c.tasks.open_label = None;
            c.tasks.open_started = None;
            if c.tasks.pending_open_password.is_none() {
                c.tasks.open_path = None;
            }
            c.tasks.clear_open_ctrl();
            c.tasks.open_recalc_revs.clear();
            need_silent_bg
        };
        if need_silent_bg {
            host.request_silent_bg_recalc();
        }
    }
    poll_parked_open_tabs(host);
    if let Some(uid) = duplicate {
        finish_duplicate_open(host, uid);
    }
    super::dialogs::sync_open_password_prompt(host);
    // A parked tab also comes here on its first regular foreground poll.
    // The app changes Loaded to Probing (or cancels) before any async handoff.
    if host.io_ref().0.tasks.joining_at(JoinStep::Loaded) && !member_join_waits_for_reference(host) {
        host.join_shared_in_place();
    }
}

/// 轮询后台挂起标签的打开/重算进度，避免切去别的标签页时加载停滞
pub(crate) fn poll_parked_open_tabs<H: DocIoHost>(host: &mut H) {
    let mut blocked_reloads = Vec::new();
    let mut parked_needs_sync_audit_pk = false;
    for (slot, tab) in host.io_ref().0.workspace.tabs.iter().enumerate() {
        let TabSlot::Parked(doc) = tab else { continue };
        let uid = doc.core.doc_uid;
        let tasks = &doc.core.tasks;
        parked_needs_sync_audit_pk |= tasks.open_rx.is_some() && !tasks.open_aux_pending;
        if tasks.joining_at(JoinStep::Loading) && (host.edit_doc_uid() == Some(uid)
            || host.workbook_draft_window(Some(uid)).is_some() || host.tab_has_queued_edits(slot)
            || super::save::closing_document(host, uid))
        {
            blocked_reloads.push(slot);
        }
    }
    let parked_audit_pk = if parked_needs_sync_audit_pk {
        host.ensure_audit_keypair().ok().map(|k| k.pubkey_hex)
    } else {
        None
    };
    let mut recent_updates: Vec<Vec<PathBuf>> = Vec::new();
    let mut duplicates = Vec::new();
    let mut parked_auto_join: Vec<u64> = Vec::new();
    let mut loaded_parked_uids: Vec<u64> = Vec::new();
    {
        let (c, a) = host.io_mut();
        for (slot, tab) in c.workspace.tabs.iter_mut().enumerate() {
            let TabSlot::Parked(doc) = tab else { continue };
            if doc.core.tasks.pending_duplicate_owner.is_some() {
                duplicates.push(doc.core.doc_uid);
                continue;
            }
            let mut parked_msgs = Vec::new();
            let mut parked_disconnected = false;
            if let Some(rx) = &doc.core.tasks.open_rx {
                loop {
                    match rx.try_recv() {
                        Ok(m) => parked_msgs.push(m),
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            parked_disconnected = true;
                            break;
                        }
                    }
                }
            }
            if parked_msgs.is_empty()
                && !parked_disconnected
                && doc.core.tasks.open_aux_rx.is_none()
            {
                continue;
            }
            let mut parked_done = (!parked_msgs.is_empty() || parked_disconnected)
                && doc.core.tasks.joining_at(JoinStep::Loading)
                && reject_member_reload(
                    &mut doc.core.tasks, doc.core.doc_uid, doc.core.doc_gen, &mut doc.state,
                    &doc.core.wb, &mut parked_msgs, doc.core.net.is_some()
                        || blocked_reloads.binary_search(&slot).is_ok(),
                ).is_some();
            for msg in parked_msgs {
                match msg {
                    OpenMsg::DuplicatePath(owner) => {
                        doc.core.tasks.pending_duplicate_owner = Some(owner);
                        duplicates.push(doc.core.doc_uid);
                        parked_disconnected = false;
                    }
                    OpenMsg::Loaded(wb, checking_formulas, diag, base_hash) => {
                        if doc.core.tasks.joining_at(JoinStep::Loading) {
                            // This slot keeps its uid and edit counter. Invalidate
                            // old callbacks with the new instance, never by reusing
                            // an edit generation from an earlier incarnation.
                            doc.state.bump_instance_epoch();
                            doc.state.audit.rev.clear();
                            doc.state.calc.pending_dep_updates.clear();
                            crate::recalc_sched::cancel_document_recalc(&mut doc.state.calc);
                            if let Some(join) = doc.core.tasks.member_join.as_mut() {
                                join.loaded(doc.core.doc_uid, doc.core.doc_gen, &doc.state);
                            }
                        }
                        doc.core.tasks.busy = false;
                        doc.core.tasks.open_label = None;
                        doc.core.tasks.clear_open_ctrl();
                        doc.core.tasks.pictures.forget();
                        if !base_hash.is_empty() {
                            doc.core.tasks.base_hash_rx = None;
                        }
                        doc.state.collab.wb_base_hash = base_hash;
                        doc.state.collab.host_resume = None;
                        doc.state.collab.join_backoff = None;
                        doc.state.collab.foreign_host_block = None;
                        doc.state.collab.last_host_saved_hhmm = None;
                        doc.core.tasks.autosave_paused_for_foreign_host = None;
                        doc.state.load.show_load_diag = should_open_load_diag(&wb, &diag);
                        doc.state.load.clear_notice_tag("load_incomplete");
                        doc.state.load.load_diag =
                            if diag.is_complete() { None } else { Some(*diag) };
                        // A normal parked reload also replaces every sheet identity.
                        // Allow its auxiliary data to bind to the newly installed book.
                        doc.state.analysis.views.clear();
                        doc.state.analysis.views_edited = false;
                        doc.state.analysis.view_active = None;
                        let old_wb = std::mem::replace(&mut doc.core.wb, *wb);
                        drop_large_workbook_and_collect(old_wb);
                        doc.core.undo.clear();
                        loaded_parked_uids.push(doc.core.doc_uid);
                        let local_pos = doc
                            .core
                            .wb
                            .path
                            .as_deref()
                            .and_then(crate::open_positions::lookup);
                        let resolved = crate::open_positions::resolve_open_view(
                            &doc.core.wb,
                            a.prefs.grid_density,
                            local_pos.as_ref(),
                        );
                        doc.core.sheet_idx = resolved.sheet_idx;
                        doc.core.sel = resolved.sel;
                        doc.core.sel_end = resolved.sel;
                        doc.state.view.scroll = resolved.scroll;
                        doc.state.view.zoom = resolved.zoom;
                        doc.state.view.show_gridlines = resolved.show_gridlines;
                        doc.state.view.show_headings = resolved.show_headings;
                        doc.state.view.sheet_views = resolved.sheet_views;
                        doc.state.calc.deps_built = false;
                        doc.core.tasks.checking_open_formulas = checking_formulas;
                        doc.core.tasks.refresh_pivots_on_open =
                            if doc.core.wb.document_signature_source.is_some() {
                                Vec::new()
                            } else {
                                doc.core
                                    .wb
                                    .pivots
                                    .iter()
                                    .filter(|p| p.options.refresh_on_load)
                                    .map(|p| p.id)
                                    .collect()
                            };
                        doc.core.tasks.open_recalc_revs = doc
                            .core
                            .wb
                            .sheets
                            .iter()
                            .map(|s| s.cell_revision())
                            .collect();
                        doc.core.tasks.open_tracked_revs =
                            doc.core.tasks.open_recalc_revs.clone();
                        doc.core.tasks.open_baseline_fp =
                            Some(document_tasks::OpenBaselineFingerprint::capture(&doc.core.wb));
                        doc.title = doc
                            .core
                            .wb
                            .path
                            .as_ref()
                            .and_then(|p| p.file_name())
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "未命名".into());
                        let p_path = doc.core.wb.path.clone();
                        if doc.core.tasks.open_aux_pending {
                            if let Some(old_base) = doc.state.audit.audit_state.baseline.take() {
                                audit_ui::drop_audit_baseline_arc(old_base);
                            }
                            doc.state.audit.audit_state = if open_formulas::is_non_ooxml_audit_unsupported(
                                p_path.as_deref(),
                            ) && doc.core.wb.audit.log.is_none()
                                && !doc.core.wb.audit.has_anomaly()
                            {
                                audit_ui::DocAuditState {
                                    auto_enable_disabled: true,
                                    ..audit_ui::DocAuditState::default()
                                }
                            } else {
                                audit_ui::init_audit_state_fast(&mut doc.core.wb, p_path.as_deref())
                            };
                        } else {
                            if let Some(p) = p_path.as_deref() {
                                recent::touch(p);
                            }
                            let (audit_st, audit_banner) = audit_ui::init_audit_state_for_loaded(
                                &mut doc.core.wb,
                                p_path.as_deref(),
                                parked_audit_pk.as_deref(),
                                doc.core.doc_uid,
                            );
                            if let Some(old_base) = doc.state.audit.audit_state.baseline.take() {
                                audit_ui::drop_audit_baseline_arc(old_base);
                            }
                            doc.state.audit.audit_state = audit_st;
                            doc.state.audit.audit_state.rev_count_at_last_save =
                                doc.state.audit.rev.len();
                            if let Some(b) = audit_banner {
                                doc.state.load.push_notice(b);
                            }
                        }
                        if let Some(sharing) = &doc.core.wb.file_sharing {
                            if sharing.requires_password() || sharing.read_only_recommended {
                                doc.state.load.push_notice(NoticeBanner {
                                    level: NoticeLevel::Warn,
                                    title: if sharing.requires_password() {
                                        "原文件设置了修改密码"
                                    } else {
                                        "作者建议以只读方式打开"
                                    }
                                    .into(),
                                    detail: if sharing.requires_password() {
                                        "保存到原路径时请输入修改密码，也可另存为副本。"
                                    } else {
                                        "可将改动另存为副本，保留原文件。"
                                    }
                                    .into(),
                                    actions: vec![("另存为".into(), NoticeAction::SaveAs)],
                                    tag: Some("file_sharing"),
                                    target_doc_uid: Some(doc.core.doc_uid),
                                });
                            }
                        }
                        if let Some(banner) = doc.state.load.load_diag.as_ref().and_then(|d| {
                            build_load_incomplete_notice(&doc.core.wb, d, doc.core.doc_uid)
                        }) {
                            doc.state.load.push_notice(banner);
                        }
                        if doc.core.wb.path.is_some()
                            && doc.core.net.is_none()
                            && doc.state.collab.auto_share
                            && !doc.core.wb.dirty
                            && !doc.core.tasks.pending_host
                            && doc.core.tasks.pending_join.is_none()
                            && doc.core.tasks.member_join.is_none()
                        {
                            doc.state.collab.awaiting_initial_discovery = true;
                            parked_auto_join.push(doc.core.doc_uid);
                        } else {
                            doc.state.collab.awaiting_initial_discovery = false;
                        }
                    }
                    OpenMsg::DepsReady(deps, links) => {
                        doc.core.tasks.open_baseline_fp = None;
                        doc.core.tasks.open_tracked_revs.clear();
                        if !doc.state.collab.joined_doc && !doc.state.collab.in_snapshot {
                            if doc.core.doc_gen == 0 {
                                doc.core.wb.links = links;
                                doc.state.calc.deps = deps.into();
                                doc.state.calc.deps_built = true;
                                doc.core.wb.mark_recalc_synced();
                            } else if !doc.core.wb.calc_manual {
                                doc.core.tasks.needs_full = true;
                            }
                        }
                        doc.core.tasks.busy = false;
                        parked_done = true;
                    }
                    OpenMsg::Recalced(wb, deps) => {
                        let revs = std::mem::take(&mut doc.core.tasks.open_recalc_revs);
                        let baseline_fp = doc.core.tasks.open_baseline_fp.take();
                        doc.core.tasks.open_tracked_revs.clear();
                        let invariants_ok = baseline_fp
                            .as_ref()
                            .is_some_and(|fp| fp.matches(&doc.core.wb));
                        if doc.state.collab.joined_doc || doc.state.collab.in_snapshot {
                            drop_large_workbook_and_collect(*wb);
                            drop_large_deps_and_collect(deps.into());
                            parked_done = true;
                            continue;
                        }
                        let applied = if doc.core.doc_gen == 0 {
                            H::apply_recalculated_workbook(&mut doc.core.wb, *wb);
                            if let Some(log) = doc.core.wb.audit.log.clone() {
                                log.bind_workbook_sheets(&mut doc.core.wb);
                            }
                            if doc.state.audit.audit_state.baseline.is_some() {
                                audit_ui::replace_audit_baseline(
                                    &mut doc.state.audit.audit_state.baseline,
                                    Some(std::sync::Arc::new(doc.core.wb.clone())),
                                );
                            } else if doc.core.wb.audit.log.is_some()
                                || doc.core.wb.audit.has_anomaly()
                                || !doc.state.audit.audit_state.auto_enable_disabled
                            {
                                let p_path = doc.core.wb.path.clone();
                                let (audit_st, audit_banner) = audit_ui::init_audit_state_for_loaded(
                                    &mut doc.core.wb,
                                    p_path.as_deref(),
                                    parked_audit_pk.as_deref(),
                                    doc.core.doc_uid,
                                );
                                doc.state.audit.audit_state = audit_st;
                                doc.state.audit.audit_state.rev_count_at_last_save =
                                    doc.state.audit.rev.len();
                                if let Some(b) = audit_banner {
                                    doc.state.load.push_notice(b);
                                }
                            }
                            true
                        } else if invariants_ok && !revs.is_empty() {
                            (CalculatedSnapshot {
                                revisions: revs,
                                workbook: wb,
                            })
                            .apply(&mut doc.core.wb)
                        } else {
                            drop_large_workbook_and_collect(*wb);
                            false
                        };
                        if applied {
                            doc.core.wb.mark_recalc_synced();
                            doc.state.calc.deps = deps.into();
                            doc.state.calc.deps_built = true;
                            doc.core.tasks.needs_full = false;
                        } else {
                            doc.state.calc.deps_built = false;
                            doc.core.tasks.needs_full = true;
                        }
                        doc.core.tasks.busy = false;
                        parked_done = true;
                    }
                    OpenMsg::RecalcedWb(wb, deps, _, _, full) => {
                        let revs = std::mem::take(&mut doc.core.tasks.open_recalc_revs);
                        if !revs.is_empty()
                            && (CalculatedSnapshot {
                                revisions: revs,
                                workbook: wb,
                            })
                            .apply(&mut doc.core.wb)
                        {
                            doc.core.wb.mark_recalc_synced();
                            if full {
                                doc.core.tasks.needs_full = false;
                                doc.core.tasks.dirty_recalc_seeds.clear();
                            }
                            doc.state.calc.deps = deps.into();
                            doc.state.calc.deps_built = true;
                            crate::collab_session::bump_doc_gen_preserving_shared(
                                doc.core.doc_uid,
                                &mut doc.core.doc_gen,
                                &doc.core.wb,
                                &mut doc.state.collab,
                            );
                        }
                        doc.core.tasks.busy = false;
                        parked_done = true;
                    }
                    OpenMsg::NeedsPassword(path) => {
                        wait_for_open_password(&mut doc.core.tasks, &path, String::new());
                        parked_done = true;
                    }
                    OpenMsg::PasswordFailed(path, err) => {
                        wait_for_open_password(&mut doc.core.tasks, &path, err);
                        parked_done = true;
                    }
                    message @ (OpenMsg::RecalcCancelled | OpenMsg::Failed(_)) => {
                        if doc.core.tasks.checking_open_formulas
                            && !doc.state.collab.joined_doc
                            && !doc.state.collab.in_snapshot
                        {
                            doc.core.tasks.needs_full = true;
                        }
                        // The status line belongs to the tab in front.
                        if let OpenMsg::Failed(error) = message
                            && doc.core.wb.path.is_none()
                            && !error.contains(sheetcore::xlsx::LOAD_CANCELLED_ERR)
                        {
                            let name = doc.core.tasks.open_label.clone().unwrap_or_default();
                            doc.state.load.notice = Some(NoticeBanner {
                                level: NoticeLevel::Error,
                                title: crate::i18n::pick("文件没有打开", "The file did not open").into(),
                                detail: format!("{name}\n{error}"),
                                actions: Vec::new(),
                                tag: Some("open_failed"),
                                target_doc_uid: Some(doc.core.doc_uid),
                            });
                        }
                        doc.core.tasks.busy = false;
                        parked_done = true;
                    }
                }
            }
            if doc.state.collab.joined_doc || doc.state.collab.in_snapshot {
                doc.core.tasks.open_aux_rx = None;
                doc.core.tasks.open_aux_pending = false;
            } else if doc.core.tasks.open_label.is_none()
                && let Some(rx) = &doc.core.tasks.open_aux_rx
            {
                match rx.try_recv() {
                    Ok(aux) => {
                        doc.core.tasks.open_aux_rx = None;
                        doc.core.tasks.open_aux_pending = false;
                        if let Some(paths) = aux.recent_paths {
                            *a.recent_cache = None;
                            recent_updates.push(paths);
                        }
                        let live_new_len = doc.state.audit.rev.len();
                        if !doc.state.analysis.views_edited && doc.state.analysis.views.is_empty() && !aux.views.is_empty() {
                            doc.state.analysis.views = ui_prefs::bind_views(&doc.core.wb, aux.views);
                        }
                        if !aux.revisions.is_empty() {
                            let live_new = std::mem::take(&mut doc.state.audit.rev);
                            let mut merged = aux.revisions;
                            merged.extend(live_new);
                            if merged.len() > 500 {
                                let overflow = merged.len() - 500;
                                merged.drain(0..overflow);
                            }
                            doc.state.audit.rev = merged;
                        }
                        let p_path = doc.core.wb.path.clone();
                        let skip_audit_apply = aux.audit_verification.is_none()
                            && open_formulas::is_non_ooxml_audit_unsupported(p_path.as_deref())
                            && doc.core.wb.audit.log.is_none()
                            && !doc.core.wb.audit.has_anomaly();
                        let banner = if skip_audit_apply {
                            doc.state.audit.audit_state.auto_enable_disabled = true;
                            doc.state.audit.audit_state.verification = None;
                            None
                        } else {
                            audit_ui::apply_loaded_audit_verification(
                                &mut doc.state.audit.audit_state,
                                &doc.core.wb,
                                p_path.as_deref(),
                                aux.audit_verification,
                                doc.core.doc_uid,
                            )
                        };
                        doc.state.audit.audit_state.rev_count_at_last_save =
                            doc.state.audit.rev.len().saturating_sub(live_new_len);
                        if let Some(b) = banner {
                            doc.state.load.push_notice(b);
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        doc.core.tasks.open_aux_rx = None;
                        doc.core.tasks.open_aux_pending = false;
                    }
                }
            }
            if parked_done || parked_disconnected {
                if !parked_done
                    && doc.core.tasks.checking_open_formulas
                    && !doc.state.collab.joined_doc
                    && !doc.state.collab.in_snapshot
                {
                    doc.core.tasks.needs_full = true;
                }
                doc.core.tasks.busy = false;
                if doc.core.tasks.open_label.is_some() {
                    doc.core.tasks.base_hash_rx = None;
                }
                doc.core.tasks.open_rx = None;
                doc.core.tasks.member_join.take_if(|j| j.step == JoinStep::Loading);
                doc.core.tasks.open_aux_rx = None;
                doc.core.tasks.open_aux_pending = false;
                doc.core.tasks.checking_open_formulas = false;
                doc.core.tasks.recalc_cancel = None;
                doc.core.tasks.recalc_done = None;
                doc.core.tasks.recalc_total = None;
                doc.core.tasks.open_label = None;
                doc.core.tasks.open_started = None;
                if doc.core.tasks.pending_open_password.is_none() {
                    doc.core.tasks.open_path = None;
                }
                doc.core.tasks.clear_open_ctrl();
                doc.core.tasks.open_recalc_revs.clear();
            }
        }
    }
    for uid in loaded_parked_uids {
        host.forget_closed_doc_caches(uid);
    }
    for uid in duplicates {
        finish_duplicate_open(host, uid);
    }
    for uid in parked_auto_join {
        host.try_auto_join_parked(uid);
    }
    for paths in recent_updates {
        host.tree_set_recent(paths);
    }
}
