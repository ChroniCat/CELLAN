//! Disk look-ups for paths the user picked or dropped. A share that does not answer can hold one
//! of them for minutes, so on the UI thread only paths on a local disk are looked up. The rest
//! goes to a worker, and the action continues when the worker is done.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};

use eframe::egui;

use super::{DocIoCore, DocIoHost};
use crate::bg_gate::CoordGate;
use crate::{canvas_objects, recent, single_instance};

/// Look-ups that are still running, and the last answer for a text file.
#[derive(Default)]
pub(crate) struct PathChecks {
    drops: Vec<(DropPlace, Receiver<Dropped>)>,
    text: Option<Receiver<TextFacts>>,
    known: Option<TextFacts>,
}

impl PathChecks {
    /// Whether a text file waits for its answer. Files in the queue behind it stay there.
    pub(super) fn text_waits(&self) -> bool {
        self.text.is_some()
    }

    pub(super) fn known(&self, path: &Path) -> Option<&TextFacts> {
        self.known.as_ref().filter(|facts| facts.path == path)
    }

    pub(super) fn forget_known(&mut self) {
        self.known = None;
    }
}

/// Where files were dropped, as of the moment they were dropped.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct AiDropTarget {
    pub(crate) session: (u64, u64, u64),
    pub(crate) epoch: u64,
    pub(crate) on_panel: bool,
}

#[derive(Clone, Copy)]
pub(super) struct DropPlace {
    pub(super) pos: Option<egui::Pos2>,
    pub(super) ai: AiDropTarget,
    pub(super) image_target: Option<ImageDropTarget>,
    pub(super) embed_in_cell: bool,
    /// Over the workbook shown for comparison, which takes no pictures.
    pub(super) read_only: bool,
    pub(super) doc_uid: u64,
    pub(super) sheet_idx: usize,
}

/// Keep the original sheet and fallback selection across both file lookup and modal delays.
#[derive(Clone, Copy)]
pub(crate) enum ImageDropTarget {
    NewWorkbook { doc_uid: u64 },
    Sheet {
        gate: CoordGate,
        anchor: (u32, u32),
        cells: Option<u64>,
        embedded_layout: Option<(u64, u64)>,
    },
}

impl DropPlace {
    pub(super) fn capture(
        host: &mut impl DocIoHost,
        pos: Option<egui::Pos2>,
        cell: Option<(u32, u32)>,
        embed_in_cell: bool,
    ) -> Self {
        // Sorting changes cell contents without necessarily changing the structural epoch.
        // A floating picture may wait for a draft already in progress to be corrected and saved.
        let ai = host.ai_drop_target(pos);
        let check_cells = embed_in_cell || !host.is_editing();
        let grid_shown = {
            let (c, a) = host.io_mut();
            c.workspace.has_open_workbook && !c.workspace.show_start && !*a.backstage
        };
        let read_only = grid_shown && pos.is_some_and(|pos| host.over_comparison_pane(pos));
        let (c, _) = host.io_mut();
        let (doc_uid, sheet_idx) = (*c.doc_uid, *c.sheet_idx);
        let image_target = if c.workspace.has_open_workbook {
            CoordGate::sheet(doc_uid, c.wb, sheet_idx).map(|gate| {
                let sheet = c.wb.sheet(sheet_idx);
                ImageDropTarget::Sheet {
                    gate,
                    anchor: cell.unwrap_or(*c.sel),
                    cells: check_cells.then(|| sheet.cell_revision()),
                    embedded_layout: embed_in_cell.then(|| cell_image_layout(sheet)),
                }
            })
        } else {
            Some(ImageDropTarget::NewWorkbook { doc_uid })
        };
        Self { pos, ai, image_target, embed_in_cell, read_only, doc_uid, sheet_idx }
    }
}

// Embedded pictures are written to merge anchors on consecutive visible rows.
fn cell_image_layout(sheet: &sheetcore::Sheet) -> (u64, u64) {
    (sheet.merges_revision(), sheet.rows.zero_size_revision())
}

impl ImageDropTarget {
    pub(super) fn is_current(self, c: &DocIoCore<'_>) -> bool {
        match self {
            Self::NewWorkbook { doc_uid } => {
                !c.workspace.has_open_workbook && *c.doc_uid == doc_uid
            }
            Self::Sheet { gate, cells, embedded_layout, .. } => {
                if !c.workspace.has_open_workbook
                    || gate.matches_sheet(*c.doc_uid, c.wb) != Some(*c.sheet_idx)
                {
                    return false;
                }
                let sheet = c.wb.sheet(*c.sheet_idx);
                cells.is_none_or(|rev| sheet.cell_revision() == rev)
                    && embedded_layout.is_none_or(|layout| cell_image_layout(sheet) == layout)
            }
        }
    }
}

pub(super) fn stale_image_message() -> String {
    crate::i18n::pick(
        "目标工作表或内容已改变，图片没有插入，请重新拖入",
        "The target sheet or its contents changed. Drop the pictures again.",
    )
    .into()
}

/// Dropped paths by kind. A file carries whether it exists.
#[derive(Default)]
pub(super) struct Dropped {
    pub(super) dirs: Vec<PathBuf>,
    pub(super) images: Vec<PathBuf>,
    pub(super) files: Vec<(PathBuf, bool)>,
}

impl Dropped {
    pub(super) fn sort(paths: Vec<PathBuf>) -> Self {
        let mut sorted = Self::default();
        for path in paths {
            if path.is_dir() {
                sorted.dirs.push(path);
            } else if canvas_objects::is_supported_image_path(&path) {
                sorted.images.push(path);
            } else {
                let exists = path.is_file();
                sorted.files.push((path, exists));
            }
        }
        sorted
    }
}

/// What has to be known before a delimited text file is imported.
pub(super) struct TextFacts {
    path: PathBuf,
    /// An open or loading document, or a file being written, that is the same file.
    pub(super) same_as: Option<PathBuf>,
    /// The file is a workbook with a text extension.
    pub(super) is_workbook: bool,
}

pub(super) fn sort_drop(host: &mut impl DocIoHost, paths: Vec<PathBuf>, place: DropPlace) {
    let (tx, rx) = std::sync::mpsc::channel();
    let (c, _) = host.io_mut();
    c.workspace.path_checks.drops.push((place, rx));
    *c.status = crate::i18n::pick("正在检查拖入的文件…", "Checking the dropped files…").into();
    crate::bg_gate::spawn_named("cellan-drop-check", move || {
        let _ = tx.send(Dropped::sort(paths));
    });
}

/// Looks up a text file on a worker, then queues it for opening. If another one is being looked
/// up, it only joins the queue.
pub(super) fn check_text(host: &mut impl DocIoHost, path: &Path, others: Vec<PathBuf>) {
    let (c, _) = host.io_mut();
    if c.workspace.path_checks.text_waits() {
        c.workspace.dropped_workbooks.push_back(path.to_owned());
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    c.workspace.path_checks.text = Some(rx);
    let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
    *c.status = if crate::i18n::is_en() {
        format!("Checking {name}…")
    } else {
        format!("正在检查 {name}…")
    };
    let path = path.to_owned();
    crate::bg_gate::spawn_named("cellan-text-check", move || {
        let probe = single_instance::PathComparison::new(&path);
        let same_as = others.into_iter().find(|other| probe.matches(other));
        let is_workbook = super::open::has_workbook_signature(&path);
        let _ = tx.send(TextFacts { path, same_as, is_workbook });
    });
}

/// Continues with the answers that have arrived.
pub(super) fn poll(host: &mut impl DocIoHost, ctx: &egui::Context) {
    let mut arrived = Vec::new();
    {
        let (c, _) = host.io_mut();
        let checks = &mut c.workspace.path_checks;
        checks.drops.retain(|(place, rx)| match rx.try_recv() {
            Ok(dropped) => {
                arrived.push((*place, dropped));
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
        });
        match checks.text.as_ref().map(Receiver::try_recv) {
            Some(Ok(facts)) => {
                checks.text = None;
                c.workspace.dropped_workbooks.push_front(facts.path.clone());
                checks.known = Some(facts);
            }
            Some(Err(TryRecvError::Disconnected)) => checks.text = None,
            _ => {}
        }
        if checks.text_waits() || !checks.drops.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }
    for (place, mut dropped) in arrived {
        let moved = {
            let (c, _) = host.io_mut();
            place.doc_uid != *c.doc_uid || place.sheet_idx != *c.sheet_idx
        };
        // Their cell belongs to the sheet they were dropped on.
        let refused = moved && !dropped.images.is_empty();
        if refused {
            dropped.images.clear();
        }
        super::open::take_drop(host, ctx, dropped, place);
        if refused {
            *host.io_mut().0.status = stale_image_message();
        }
    }
}

/// Whether the UI thread may look the path up itself.
pub(super) fn is_quick(path: &Path) -> bool {
    recent::is_on_local_disk(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SheetApp;
    use crate::doc_session::TabSlot;
    use crate::test_env::TestEnv;
    use std::time::{Duration, Instant};

    fn app() -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.workspace.show_start = false;
        app
    }

    fn lookups() -> usize {
        single_instance::PATH_LOOKUPS.with(|n| n.get())
    }

    fn frame(app: &mut SheetApp, dropped: Vec<PathBuf>) {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            dropped_files: dropped
                .into_iter()
                .map(|path| egui::DroppedFile { path: Some(path), ..Default::default() })
                .collect(),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.open_dropped_workbooks(ctx));
    }

    fn until(app: &mut SheetApp, done: impl Fn(&SheetApp) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(app) {
            assert!(Instant::now() < deadline, "{}", app.status);
            std::thread::sleep(Duration::from_millis(5));
            super::super::open::poll_open(app);
            super::super::open::poll_parked_open_tabs(app);
            frame(app, Vec::new());
        }
    }

    fn book(path: &Path, value: f64) {
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell { value: sheetcore::Value::Number(value), formula: None },
        );
        sheetcore::xlsx::save_atomic(path, &wb).unwrap();
    }

    fn picture(env: &TestEnv) -> PathBuf {
        let path = env.path("drop.png");
        image::RgbImage::from_pixel(3, 3, image::Rgb([252, 0, 0])).save(&path).unwrap();
        path
    }

    fn drop_sheet() -> Box<SheetApp> {
        let mut app = app();
        app.workspace.has_open_workbook = true;
        app.doc.collab.auto_share = false;
        for row in [2, 3] {
            app.wb.sheet_mut(0).set(row, 2, sheetcore::Cell {
                value: sheetcore::Value::Number(f64::from(row + 1)),
                formula: None,
            });
        }
        app
    }

    fn queue_image(app: &mut SheetApp, path: &Path, embed: bool) {
        let place = DropPlace::capture(app, None, None, embed);
        let dropped = Dropped::sort(vec![path.to_owned()]);
        super::super::open::take_drop(app, &egui::Context::default(), dropped, place);
        app.chrome.dialog_modal = true;
        frame(app, Vec::new());
        assert_eq!(app.workspace.dropped_images.len(), 1);
        app.chrome.dialog_modal = false;
    }

    #[test]
    fn delayed_directory_drop_never_authorizes_another_document_or_chat() {
        let env = TestEnv::new("drop-dir-session");
        let dir = env.path("input");
        std::fs::create_dir_all(&dir).unwrap();
        for transition in 0..5 {
            let mut app = drop_sheet();
            let place = DropPlace::capture(&mut *app, None, None, false);
            sort_drop(&mut *app, vec![dir.clone()], place);
            match transition {
                0 => app.open_in_new_tab(PathBuf::new()),
                1 => app.doc.instance_epoch += 1,
                2 => app.doc.collab.collab_session_epoch += 1,
                3 => app.ai.clear_conversation(),
                _ => {}
            }
            until(&mut app, |a| a.workspace.path_checks.drops.is_empty());
            assert_eq!(!app.ai.sandbox_mounts.is_empty(), transition == 4, "case {transition}");
            if transition == 4 {
                assert!(app.ai.open && app.ai.sandbox_mounts.contains(&dir));
            } else {
                assert!(!app.ai.open && app.ai.sandbox_mount_meta.is_empty());
            }
        }
    }

    #[test]
    fn delayed_drop_keeps_grid_workbooks_separate_from_ai_attachments() {
        let env = TestEnv::new("drop-ai-routing");
        let dir = env.path("directory");
        std::fs::create_dir_all(&dir).unwrap();
        let book_path = env.path("separate.xlsx");
        book(&book_path, 48.);
        let ctx = egui::Context::default();
        let panel = egui::Rect::from_min_max(egui::pos2(30., 10.), egui::pos2(180., 200.));
        for on_panel in [false, true] {
            let mut app = drop_sheet();
            app.ai.open = on_panel;
            app.ai.ai_panel_rect = Some(panel);
            let place = DropPlace::capture(&mut *app, Some(panel.center()), None, false);
            sort_drop(&mut *app, vec![dir.clone(), book_path.clone()], place);
            app.open_in_new_tab(PathBuf::new());
            app.ai.open = !on_panel;
            app.ai.ai_panel_rect = Some(panel);
            let deadline = Instant::now() + Duration::from_secs(15);
            while !app.workspace.path_checks.drops.is_empty() {
                poll(&mut *app, &ctx);
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(app.ai.sandbox_mounts.is_empty());
            assert_eq!(app.workspace.dropped_workbooks.pop_front(), (!on_panel).then(|| book_path.clone()));
            assert!(app.workspace.dropped_workbooks.is_empty());
            assert!(app.workspace.dropped_images.is_empty());
        }
    }

    #[test]
    fn async_image_drop_rejects_shifted_target_and_keeps_workbooks() {
        let env = TestEnv::new("drop-image-async-shift");
        let mut app = drop_sheet();
        let file = env.path("other.xlsx");
        book(&file, 12.0);
        let place = DropPlace::capture(&mut *app, None, Some((3, 2)), true);
        sort_drop(&mut *app, vec![picture(&env), file.clone()], place);
        app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        let before = (app.doc_gen, app.undo.depth());
        // Poll only classification, before the queue consumer gets a chance to reject the batch.
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !app.workspace.path_checks.drops.is_empty() {
            assert!(Instant::now() < deadline, "{}", app.status);
            std::thread::sleep(Duration::from_millis(5));
            poll(&mut *app, &ctx);
        }
        assert!(app.workspace.dropped_images.is_empty());
        assert_eq!(app.workspace.dropped_workbooks, [file]);
        assert!(app.status.contains("重新拖入"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(3, 2), sheetcore::Value::Number(3.0));
        assert_eq!(app.wb.sheet(0).value(4, 2), sheetcore::Value::Number(4.0));
        assert!(app.wb.cell_images.is_empty());
        assert_eq!((app.doc_gen, app.undo.depth()), before);
    }

    #[test]
    fn queued_image_drop_rechecks_structure_and_sort_before_writing() {
        let env = TestEnv::new("drop-image-queued-record");
        let path = picture(&env);
        let mut app = drop_sheet();
        app.sel = (3, 2);
        queue_image(&mut app, &path, true);
        app.sort_region_data_only((2, 2, 3, 2), 2, false);
        assert_eq!(app.wb.sheet(0).value(3, 2), sheetcore::Value::Number(3.0));
        let before = (app.doc_gen, app.undo.depth());
        frame(&mut app, Vec::new());
        assert!(app.workspace.dropped_images.is_empty());
        assert!(app.wb.cell_images.is_empty());
        assert_eq!(app.wb.sheet(0).value(3, 2), sheetcore::Value::Number(3.0));
        assert_eq!((app.doc_gen, app.undo.depth()), before);

        queue_image(&mut app, &path, false);
        app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        let before = (app.doc_gen, app.undo.depth());
        frame(&mut app, Vec::new());
        assert!(app.workspace.dropped_images.is_empty());
        assert!(app.wb.sheet(0).pictures.is_empty());
        assert_eq!((app.doc_gen, app.undo.depth()), before);

        app.sel = (4, 2);
        queue_image(&mut app, &path, true);
        app.wb.sheet_mut(0).merge_range(3, 2, 4, 2);
        frame(&mut app, Vec::new());
        assert!(app.workspace.dropped_images.is_empty());
        assert!(app.wb.cell_images.is_empty());
        assert_eq!(app.wb.sheet(0).value(3, 2), sheetcore::Value::Number(4.0));
    }

    #[test]
    fn queued_image_drop_does_not_commit_another_tabs_draft() {
        let env = TestEnv::new("drop-image-other-tab");
        let path = picture(&env);
        let mut app = drop_sheet();
        app.wb.sheets.push(sheetcore::Sheet::new("Other"));
        queue_image(&mut app, &path, false);
        assert!(app.switch_sheet_view(1));
        frame(&mut app, Vec::new());
        assert!(app.workspace.dropped_images.is_empty());
        assert!(app.wb.sheets.iter().all(|sheet| sheet.pictures.is_empty()));

        queue_image(&mut app, &path, true);
        let old_uid = app.doc_uid;
        app.open_in_new_tab(PathBuf::new());
        assert_ne!(app.doc_uid, old_uid);
        app.begin_edit(Some("still typing".into()));
        frame(&mut app, Vec::new());
        assert!(app.workspace.dropped_images.is_empty());
        assert_eq!(app.editing.as_ref().unwrap().buf, "still typing");
        assert!(app.wb.cell_images.is_empty());
        assert!(!app.wb.dirty && !app.undo.can_undo());

        // The image target is current, but the formula being edited belongs to another book.
        app.cancel_edit();
        let owner = app.doc_uid;
        app.begin_edit(Some("=1+".into()));
        app.switch_tab_for_ref(0);
        assert_eq!(app.doc_uid, old_uid);
        assert_eq!(app.editor.edit_doc_uid, Some(owner));
        let before = (app.doc_gen, app.undo.depth());
        queue_image(&mut app, &path, true);
        frame(&mut app, Vec::new());
        assert_eq!(app.doc_uid, old_uid);
        assert_eq!(app.editing.as_ref().unwrap().buf, "=1+");
        assert_eq!((app.doc_gen, app.undo.depth()), before);
        assert!(app.wb.cell_images.is_empty());
        app.cancel_edit();
        frame(&mut app, Vec::new());
        assert_eq!(app.doc_uid, owner);
        assert!(app.workspace.dropped_images.is_empty());
        assert!(app.wb.cell_images.is_empty());
        assert!(!app.wb.dirty && !app.undo.can_undo());
    }

    #[test]
    fn queued_image_drop_keeps_original_selection_and_start_page_behavior() {
        let env = TestEnv::new("drop-image-anchor");
        let path = picture(&env);
        let mut app = app();
        app.workspace.has_open_workbook = false;
        app.workspace.show_start = true;
        queue_image(&mut app, &path, false);
        frame(&mut app, Vec::new());
        assert!(app.workspace.has_open_workbook && !app.workspace.show_start);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        app.sel = (3, 2);
        queue_image(&mut app, &path, true);
        app.sel = (8, 7);
        frame(&mut app, Vec::new());
        assert!(app.wb.sheet(0).get(3, 2).unwrap().formula.is_some());
        assert!(app.wb.sheet(0).get(8, 7).is_none());
        app.do_undo(false);
        assert!(app.wb.sheet(0).get(3, 2).is_none());
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
    }

    #[test]
    fn files_dropped_from_a_share_are_looked_up_by_a_worker() {
        let env = TestEnv::new("drop-share");
        let share = env.path("share");
        std::fs::create_dir_all(share.join("folder.xlsx")).unwrap();
        book(&share.join("a.xlsx"), 4.0);
        let _remote = recent::treat_as_share(&share);
        let mut app = app();
        app.chrome.dialog_modal = true; // keeps the queue visible
        frame(&mut app, vec![share.join("gone.xlsx"), share.join("a.xlsx")]);
        assert_eq!(app.workspace.path_checks.drops.len(), 1);
        assert!(app.workspace.dropped_workbooks.is_empty());
        until(&mut app, |app| app.workspace.path_checks.drops.is_empty());
        assert_eq!(app.workspace.dropped_workbooks, [share.join("a.xlsx")]);

        // Pictures belong to the sheet they were dropped on.
        std::fs::write(share.join("p.png"), b"x").unwrap();
        frame(&mut app, vec![share.join("p.png")]);
        app.doc_uid = crate::next_doc_uid();
        until(&mut app, |app| app.workspace.path_checks.drops.is_empty());
        assert!(app.workspace.dropped_images.is_empty());
        assert!(app.status.contains("重新拖入"), "{}", app.status);
    }

    #[test]
    fn a_text_file_on_a_share_is_checked_by_a_worker_before_its_import() {
        let env = TestEnv::new("text-share");
        let share = env.path("share");
        std::fs::create_dir_all(&share).unwrap();
        let (csv, disguised) = (share.join("a.csv"), share.join("b.csv"));
        std::fs::write(&csv, "a,b\n1,2\n").unwrap();
        book(&share.join("b.xlsx"), 6.0);
        std::fs::rename(share.join("b.xlsx"), &disguised).unwrap();
        let _remote = recent::treat_as_share(&share);
        let mut app = app();
        single_instance::PATH_LOOKUPS.with(|n| n.set(0));
        super::super::open::open_multiple_paths(&mut *app, [csv.clone(), disguised.clone()]);
        assert!(app.workspace.path_checks.text_waits());
        assert!(app.dialogs.data.csv_dlg.is_none());
        assert_eq!(app.workspace.dropped_workbooks, [disguised.clone()]);
        until(&mut app, |app| app.dialogs.data.csv_dlg.is_some());
        assert_eq!(app.dialogs.data.csv_dlg.as_ref().unwrap().path, csv);
        assert!(!app.workspace.path_checks.text_waits(), "the next file waits for the import");

        // A workbook behind a text extension still opens as a workbook.
        app.dialogs.data.csv_dlg = None;
        until(&mut app, |app| app.wb.path.as_deref() == Some(&disguised));
        assert!(app.dialogs.data.csv_dlg.is_none());

        // The same file under another spelling returns to its tab.
        let tabs = app.workspace.tabs.len();
        let alias = share.join("..").join("share").join("b.csv");
        super::super::open::open_any(&mut *app, alias);
        until(&mut app, |app| !app.workspace.path_checks.text_waits());
        assert_eq!(app.workspace.tabs.len(), tabs);
        assert_eq!(lookups(), 0, "no path was resolved on this thread");
    }

    #[test]
    fn a_missing_file_does_not_cost_the_other_restored_tabs() {
        let env = TestEnv::new("restore-share");
        let share = env.path("share");
        std::fs::create_dir_all(&share).unwrap();
        let files = ["a.xlsx", "gone.xlsx", "c.xlsx"].map(|name| share.join(name));
        book(&files[0], 1.0);
        book(&files[2], 3.0);
        let session = crate::debug_flags::app_dir().join("restart-session.txt");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        let tabs: String = files.iter().map(|p| format!("\ntab={}", p.display())).collect();
        std::fs::write(&session, format!("active=2{tabs}")).unwrap();
        let _remote = recent::treat_as_share(&share);
        let mut app = app();
        app.workspace.has_open_workbook = false;
        assert!(super::super::tabs::restore_restart_session(&mut *app));
        assert_eq!(app.workspace.tabs.len(), 3);
        assert_eq!(app.workspace.active_tab, 2);
        until(&mut app, |app| {
            app.wb.path.is_some()
                && app.workspace.tabs.iter().all(|tab| match tab {
                    TabSlot::Active => app.tasks.open_rx.is_none(),
                    TabSlot::Parked(doc) => doc.core.tasks.open_rx.is_none(),
                })
        });
        assert_eq!(app.wb.path.as_deref(), Some(&*files[2]));
        let TabSlot::Parked(first) = &app.workspace.tabs[0] else { panic!() };
        assert_eq!(first.core.wb.path.as_deref(), Some(&*files[0]));
        let TabSlot::Parked(gone) = &app.workspace.tabs[1] else { panic!() };
        let notice = gone.state.load.notice.as_ref().expect("the tab says why it is empty");
        assert!(notice.detail.contains("gone.xlsx"), "{}", notice.detail);
    }

    #[test]
    fn the_saved_active_tab_counts_only_tabs_that_have_a_file() {
        let env = TestEnv::new("restore-active");
        let (a, b) = (env.path("a.xlsx"), env.path("b.xlsx"));
        book(&a, 1.0);
        book(&b, 2.0);
        let mut app = app();
        app.workspace.has_open_workbook = true;
        app.open_in_new_tab(a.clone());
        app.open_in_new_tab(b.clone());
        until(&mut app, |app| app.tasks.open_rx.is_none() && app.wb.path.is_some());
        until(&mut app, |app| {
            app.workspace.tabs.iter().filter(|tab| {
                matches!(tab, TabSlot::Parked(doc) if doc.core.wb.path.is_some())
            }).count() == 1
        });
        assert_eq!(app.workspace.tabs.len(), 3, "a blank tab comes first");
        assert!(super::super::tabs::save_restart_session(&*app));
        let mut next = self::app();
        next.workspace.has_open_workbook = false;
        assert!(super::super::tabs::restore_restart_session(&mut *next));
        assert_eq!(next.workspace.tabs.len(), 2);
        until(&mut next, |app| app.wb.path.is_some());
        assert_eq!(next.wb.path, Some(b));
    }

    #[test]
    fn closed_and_reloaded_files_on_a_share_are_opened_without_looking_first() {
        let env = TestEnv::new("reopen-share");
        let share = env.path("share");
        std::fs::create_dir_all(&share).unwrap();
        book(&share.join("a.xlsx"), 1.0);
        let _remote = recent::treat_as_share(&share);
        let mut app = app();
        app.workspace.has_open_workbook = true;
        app.workspace.recently_closed_tabs.push_back(share.join("gone.xlsx"));
        assert!(super::super::tabs::reopen_last_closed_tab(&mut *app));
        assert!(app.tasks.open_rx.is_some(), "the open worker finds out");
        until(&mut app, |app| app.tasks.open_rx.is_none());
        assert!(app.status.contains("打开失败"), "{}", app.status);

        // On a local disk a missing file is still skipped for the one closed before it.
        let local = env.path("b.xlsx");
        book(&local, 2.0);
        app.workspace.recently_closed_tabs.extend([local.clone(), env.path("gone.xlsx")]);
        assert!(super::super::tabs::reopen_last_closed_tab(&mut *app));
        until(&mut app, |app| app.wb.path.as_deref() == Some(&*local));

        app.open_in_new_tab(share.join("a.xlsx"));
        until(&mut app, |app| {
            app.wb.path.as_deref() == Some(&*share.join("a.xlsx")) && app.tasks.open_rx.is_none()
        });
        std::fs::remove_file(share.join("a.xlsx")).unwrap();
        let uid = app.doc_uid;
        let reloads = super::super::tabs::reload_tab_from_disk(&mut *app, uid);
        assert!(reloads, "{}", app.status);
        until(&mut app, |app| app.tasks.open_rx.is_none());
        assert_eq!(
            app.wb.sheet(0).value(0, 0),
            sheetcore::Value::Number(1.0),
            "a failed reload keeps what is open"
        );
        assert!(app.status.contains("打开失败"), "{}", app.status);
    }
}
