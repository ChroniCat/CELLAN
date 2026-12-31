//! Commands issued during a cell edit must keep their own target and scope.
use crate::{SheetApp, test_env::TestEnv};
use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape};
use sheetcore::{Cell, Sheet, Value, Workbook, model::CellRef, notes::Note, xlsx};
use std::path::Path;
use std::time::{Duration, Instant};

fn number(value: f64) -> Cell {
    Cell { value: Value::Number(value), formula: None }
}

// Normal saves reject an all-hidden book. Patch only the synthetic one-sheet fixture
// after writing so the reader really sees this invalid third-party workbook.
pub(crate) fn hide_only_sheet(path: &Path) {
    sheetcore::patch::rewrite_zip_where(path, |name| name == "xl/workbook.xml", |_, body| {
        let s = String::from_utf8(body).unwrap();
        assert_eq!(s.matches("<sheet ").count(), 1);
        s.replace(" state=\"visible\"", "")
            .replace("<sheet ", "<sheet state=\"veryHidden\" ")
            .into_bytes()
    }).unwrap();
    let loaded = xlsx::load(path).unwrap();
    assert_eq!(loaded.sheets.len(), 1);
    assert!(loaded.sheet(0).is_hidden());
}

fn note(sheet: &mut Sheet, r: u32, c: u32, text: &str) {
    sheet.notes.insert(CellRef::new(r, c), Note {
        r, c, text: text.into(), author: "AuthorB".into(),
    });
    sheet.notes_dirty = true;
}

struct Window {
    app: Box<SheetApp>,
    ctx: egui::Context,
    time: f64,
    viewport: egui::Vec2,
}

impl Window {
    fn new(env: &TestEnv) -> Self {
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.doc.collab.auto_share = false;
        app.app.autosave = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.local_history = false;
        app.app.prefs.name_onboarded = true;
        Self { app, ctx, time: 0.0, viewport: egui::vec2(1900.0, 980.0) }
    }

    fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
        let modifiers = events.iter().find_map(|event| match event {
            Event::Key { modifiers, .. } | Event::PointerButton { modifiers, .. } => Some(*modifiers),
            _ => None,
        }).unwrap_or_default();
        self.frame_with_files(events, modifiers, vec![])
    }

    fn frame_with_files(&mut self, events: Vec<Event>, modifiers: Modifiers, dropped_files: Vec<egui::DroppedFile>) -> egui::FullOutput {
        self.time += 0.04;
        let input = egui::RawInput {
            events, modifiers, dropped_files, time: Some(self.time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.viewport)),
            ..Default::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        self.ctx.run(input, |ctx| eframe::App::update(&mut *self.app, ctx, &mut frame))
    }

    fn settle(&mut self) {
        for _ in 0..3 {
            let _ = self.frame(vec![]);
        }
    }

    fn cell(&self, row: u32, col: u32) -> Pos2 {
        let hit = self.app.interaction.last_grid_hit.as_ref().unwrap();
        assert_eq!((hit.doc_uid, hit.sheet_idx), (self.app.doc_uid, self.app.sheet_idx));
        let sheet = self.app.wb.sheet(self.app.sheet_idx);
        hit.rect.min + hit.header + egui::vec2(
            sheet.cols.pos(col) + sheet.cols.size(col) * 0.5,
            sheet.rows.pos(row) + sheet.rows.size(row) * 0.5,
        )
    }

    fn pointer(&mut self, pos: Pos2, button: PointerButton, pressed: Option<bool>) {
        let mut events = vec![Event::PointerMoved(pos)];
        if let Some(pressed) = pressed {
            events.push(Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE });
        }
        let _ = self.frame(events);
    }

    fn click(&mut self, pos: Pos2, button: PointerButton) {
        self.time += 0.6;
        for state in [None, Some(true), Some(false)] {
            self.pointer(pos, button, state);
        }
    }

    fn click_label(&mut self, label: &str) {
        let pos = self.label_position(label);
        self.click(pos, PointerButton::Primary);
    }

    fn label_position(&mut self, label: &str) -> Pos2 {
        fn rendered(shape: &Shape, label: &str) -> Option<Pos2> {
            match shape {
                Shape::Text(t) if t.galley.text() == label => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                }
                Shape::Vec(shapes) => shapes.iter().find_map(|s| rendered(s, label)),
                _ => None,
            }
        }
        self.settle();
        let out = self.frame(vec![]);
        out.platform_output.accesskit_update.as_ref().and_then(|tree| {
            tree.nodes.iter().find_map(|(_, node)| {
                if node.label() != Some(label) {
                    return None;
                }
                let b = node.bounds()?;
                Some(egui::pos2((b.x0 + b.x1) as f32 * 0.5, (b.y0 + b.y1) as f32 * 0.5))
            })
        }).or_else(|| out.shapes.iter().find_map(|s| rendered(&s.shape, label)))
            .unwrap_or_else(|| panic!("missing control: {label}"))
    }

    fn ctrl_s_and_reopen(&mut self, path: &Path) -> Workbook {
        assert_eq!(self.app.wb.path.as_deref(), Some(path));
        assert!(self.app.wb.dirty && self.app.editing.is_none());
        for pressed in [true, false] {
            let _ = self.frame(vec![Event::Key {
                key: Key::S, physical_key: Some(Key::S), pressed, repeat: false,
                modifiers: Modifiers { ctrl: true, command: true, ..Default::default() },
            }]);
        }
        let start = Instant::now();
        while self.app.has_pending_save() || self.app.tasks.busy || self.app.wb.dirty {
            assert!(start.elapsed() < Duration::from_secs(10), "{}", self.app.status);
            let _ = self.frame(vec![]);
            std::thread::sleep(Duration::from_millis(5));
        }
        xlsx::load(path).unwrap()
    }
}

#[test]
fn dialog_layout_tracks_viewport_across_languages() {
    use crate::i18n::{self, AppLang};
    let env = TestEnv::new("dialog-layout-viewport");
    let saved_lang = i18n::current_lang();
    for lang in [AppLang::ZhCn, AppLang::EnUs] {
        for (action, salt) in [
            ("OpenOptions", "cellan_options_dialog"),
            ("OpenBackupCenter", "cellan_backup_center_dialog"),
            ("BatchInsertCellImages", "batch_cell_image_tools"),
            ("ExportSelectionImage", "image_export_dialog"),
            ("A11yChecker", "a11y_checker"),
        ] {
            let mut w = Window::new(&env);
            crate::install_fonts(&w.ctx);
            w.app.app.prefs.lang = lang as u8;
            i18n::set_current_lang(lang);
            w.app.wb.sheet_mut(0).set(0, 0, number(42.0));
            w.frame(vec![]);
            w.app.ribbon_action(action, &w.ctx);
            let area = egui::Id::new(("dlgwin_id", salt)).with("area");
            for (width, height) in [(1366.0, 768.0), (680.0, 480.0), (506.0, 280.0), (1600.0, 1000.0)] {
                w.viewport = egui::vec2(width, height);
                w.settle();
                w.frame(vec![]);
                let screen = Rect::from_min_size(Pos2::ZERO, w.viewport);
                let r = w.ctx.memory(|m| m.area_rect(area))
                    .unwrap_or_else(|| panic!("{action} {lang:?} did not open"));
                assert!(screen.contains_rect(r), "{action} {lang:?} {screen:?} {r:?}");
                if action != "A11yChecker" {
                    assert!((r.center() - screen.center()).length() < 5.0,
                        "{action} {lang:?} {screen:?} {r:?}");
                }
            }
        }
    }
    i18n::set_current_lang(saved_lang);
}

fn validate(sheet: &mut Sheet, cell: (u32, u32), warning: bool) {
    use sheetcore::dv::{DataValidation, DvKind, DvOp, DvStyle};
    sheet.dv.push(DataValidation {
        kind: DvKind::Whole, op: DvOp::Between, f1: "1".into(), f2: "10".into(),
        show_error: true, error_style: if warning { DvStyle::Warning } else { DvStyle::Stop },
        ranges: vec![(cell.0, cell.1, cell.0, cell.1)], ..Default::default()
    });
}

fn restrict_selection_to_a1(ui: &mut Window) {
    let si = ui.app.sheet_idx;
    let book = &mut ui.app.wb;
    let mut style = book.styles.get(book.sheet(si).style_of(0, 0)).clone();
    style.locked = false;
    let id = book.styles.intern(style);
    let sheet = book.sheet_mut(si);
    sheet.set_style(0, 0, id);
    let mut protection = sheetcore::protection::SheetProtection::default();
    protection.perms.select_locked = false;
    protection.perms.select_unlocked = true;
    sheet.protection = Some(protection);
    assert!(!ui.app.sel_blocked_at(0, 0) && ui.app.sel_blocked_at(0, 1));
}

#[test]
fn fill_menu_respects_rejected_and_unconfirmed_edits() {
    let env = TestEnv::new("fill-command-validation");
    for (label, action, source, cell) in [
        ("向下填充", "FillDown", (0, 0), (1, 0)),
        ("向右填充", "FillRight", (0, 0), (0, 1)),
        ("向上填充", "FillUp", (1, 0), (0, 0)),
        ("向左填充", "FillLeft", (0, 1), (0, 0)),
    ] {
        for (input, warning) in [("99", false), ("99", true), ("7", false)] {
            let mut ui = Window::new(&env);
            let sheet = ui.app.wb.sheet_mut(0);
            sheet.set(source.0, source.1, number(8.0));
            sheet.set(cell.0, cell.1, number(3.0));
            validate(sheet, cell, warning);
            ui.app.sel = cell;
            // Up and Left require the source row or column in the selection.
            ui.app.sel_end = if cell == (0, 0) { source } else { cell };
            ui.settle();
            let before = (ui.app.undo.depth(), ui.app.wb.dirty);
            let _ = ui.frame(vec![Event::Text(input.into())]);
            assert_eq!(ui.app.editing.as_ref().unwrap().buf, input, "{label}");
            ui.click_label("填充");
            ui.click_label(label);
            assert_eq!(ui.app.wb.sheet(0).value(source.0, source.1), Value::Number(8.0));
            if input == "7" {
                assert_eq!(ui.app.wb.sheet(0).value(cell.0, cell.1), Value::Number(8.0), "{label}");
                assert!(ui.app.apply_undo(false));
                assert_eq!(ui.app.wb.sheet(0).value(cell.0, cell.1), Value::Number(7.0), "{label}");
                assert_eq!(ui.app.wb.sheet(0).dv.len(), 1);
                continue;
            }
            if warning {
                assert_eq!(ui.app.editor.dv_alert.as_ref().unwrap().buf, input);
                ui.app.ribbon_action(action, &ui.ctx); // Waiting with no active text editor.
                assert_eq!(ui.app.editor.dv_alert.as_ref().unwrap().buf, input);
            } else {
                assert_eq!(ui.app.editing.as_ref().unwrap().buf, input);
            }
            let sheet = ui.app.wb.sheet(0);
            assert_eq!(sheet.value(cell.0, cell.1), Value::Number(3.0), "{label}");
            assert_eq!(sheet.dv.len(), 1);
            assert_eq!((ui.app.undo.depth(), ui.app.wb.dirty), before, "{label}");
        }
    }
}

#[test]
fn pinned_comment_edits_the_clicked_anchor_after_input_and_reopens() {
    let env = TestEnv::new("comment-command-anchor");
    for edit in [false, true] {
        let mut ui = Window::new(&env);
        ui.app.app.auto_show_selected_comment = false;
        ui.app.app.show_all_comments = false;
        note(ui.app.wb.sheet_mut(0), 0, 0, "相同内容");
        note(ui.app.wb.sheet_mut(0), 0, 1, "相同内容");
        assert!(ui.app.toggle_pin_comment(0, 0, 1));
        ui.settle();
        if edit {
            ui.app.begin_edit(Some("72".into()));
        }
        ui.click_label("编辑批注 (Shift+F2)");
        let (r, c, text) = ui.app.dialogs.note.note_edit.as_mut().unwrap();
        assert_eq!((*r, *c), (0, 1));
        *text = "更新".into();
        ui.click_label("确定");
        assert!(ui.app.dialogs.note.note_edit.is_none());
        let path = env.path(&format!("note-{edit}.xlsx"));
        xlsx::save_atomic(&path, &ui.app.wb).unwrap();
        let book = xlsx::load(&path).unwrap();
        let a1 = CellRef::new(0, 0);
        let b1 = CellRef::new(0, 1);
        if edit {
            assert_eq!(book.sheet(0).value(0, 0), Value::Number(72.0));
        }
        assert_eq!(book.sheet(0).notes[&a1].text, "相同内容");
        assert_eq!(book.sheet(0).notes[&b1].text, "更新");
        assert!(ui.app.apply_undo(false));
        assert_eq!(ui.app.wb.sheet(0).notes[&b1].text, "相同内容");
    }
}

#[test]
fn comment_command_respects_validation_and_display_name_handoff() {
    use crate::small_dialogs::workspace_info::NameOnboardingChoice;
    let env = TestEnv::new("comment-command-guard");
    let mut ui = Window::new(&env);
    ui.app.app.auto_show_selected_comment = false;
    note(ui.app.wb.sheet_mut(0), 0, 1, "目标");
    assert!(ui.app.toggle_pin_comment(0, 0, 1));
    validate(ui.app.wb.sheet_mut(0), (0, 0), false);
    ui.settle();
    ui.app.begin_edit(Some("99".into()));
    ui.click_label("编辑批注 (Shift+F2)");
    assert!(ui.app.dialogs.note.note_edit.is_none());
    assert_eq!(ui.app.sel, (0, 0));
    assert_eq!(ui.app.editing.as_ref().unwrap().buf, "99");
    ui.app.cancel_edit();
    restrict_selection_to_a1(&mut ui);
    ui.click_label("编辑批注 (Shift+F2)");
    assert!(ui.app.dialogs.note.note_edit.is_none());
    assert_eq!(ui.app.sel, (0, 0));
    assert_eq!(ui.app.undo.depth(), (0, 0));
    ui.app.wb.sheet_mut(0).protection = None;
    for moved in [true, false] {
        ui.app.app.prefs.user_name.clear();
        ui.app.app.prefs.name_onboarded = false;
        ui.app.sel = (0, 1);
        ui.app.sel_end = ui.app.sel;
        ui.app.open_note_editor(Some(&ui.ctx));
        assert!(ui.app.dialogs.collab_chart_app.name_onboarding.is_some());
        if moved {
            ui.app.sel = (0, 0);
            ui.app.sel_end = ui.app.sel;
        }
        assert!(ui.app.resolve_name_onboarding(NameOnboardingChoice::UseDefault, Some(&ui.ctx)));
        assert_eq!(ui.app.dialogs.note.note_edit.is_some(), !moved);
    }
}

#[test]
fn right_click_after_reference_never_selects_or_clears_the_origin_sheet() {
    let env = TestEnv::new("context-command-sheet");
    for header in [false, true] {
        for picking in [false, true] {
            let mut ui = sheet_pair(&env, picking, false);
            let mut pos = ui.cell(1, 7);
            if header {
                let hit = ui.app.interaction.last_grid_hit.as_ref().unwrap();
                pos.y = hit.rect.min.y + hit.header.y * 0.5;
            }
            ui.click(pos, PointerButton::Secondary);
            ui.settle();
            assert_eq!(ui.app.interaction.ctx_menu.is_some(), !picking);
            if picking {
                assert_eq!(ui.app.sheet_idx, 0);
                assert_eq!(ui.app.sel, (0, 0));
                assert_eq!(ui.app.wb.sheet(0).formula_of(0, 0), Some("=1+Other!F1"));
            } else if !header {
                ui.click_label("清除内容");
            } else {
                assert_eq!(ui.app.sel_rect().1, 7);
                // An open column menu must expire if selection moves before the action.
                ui.app.sel = (0, 0);
                ui.app.sel_end = ui.app.sel;
                ui.settle();
                assert!(ui.app.interaction.ctx_menu.is_none());
            }
            let path = env.path(&format!("right-{header}-{picking}.xlsx"));
            xlsx::save_atomic(&path, &ui.app.wb).unwrap();
            let book = xlsx::load(&path).unwrap();
            assert_eq!(book.sheet(0).value(1, 7), Value::Number(100.0));
            let other = if !header && !picking { Value::Empty } else { Value::Number(101.0) };
            assert_eq!(book.sheet(1).value(1, 7), other);
        }
    }

    let mut ui = Window::new(&env);
    ui.app.wb.sheet_mut(0).set(0, 0, number(100.0));
    restrict_selection_to_a1(&mut ui);
    ui.settle();
    let cell = ui.cell(1, 7);
    let hit = ui.app.interaction.last_grid_hit.as_ref().unwrap();
    let row = egui::pos2(hit.rect.min.x + hit.header.x * 0.5, cell.y);
    let col = egui::pos2(cell.x, hit.rect.min.y + hit.header.y * 0.5);
    for pos in [cell, row, col] {
        ui.click(pos, PointerButton::Secondary);
        assert!(ui.app.interaction.ctx_menu.is_none());
        assert_eq!(ui.app.sel_rect(), (0, 0, 0, 0));
        assert_eq!(ui.app.undo.depth(), (0, 0));
    }
}

#[test]
fn pivot_overlay_right_click_keeps_its_sheet_and_selection_target() {
    let env = TestEnv::new("pivot-overlay-command-sheet");
    for filter in [false, true] {
        for (picking, restricted) in [(false, false), (true, false), (false, true)] {
            let mut ui = Window::new(&env);
            ui.app.seed_pivot_demo_workbook();
            // Keep the demo source separate so editing Origin cannot refresh the pivot.
            let p = &ui.app.wb.pivots[0];
            let other = p.target_sheet;
            let (control, r, c) = if filter {
                let b = &p.last_meta.filter_buttons[0];
                ("pivot_flt_btn", b.row, b.col)
            } else {
                let b = &p.last_meta.collapse_buttons[0];
                ("pivot_collapse", b.row, b.col)
            };
            let id = egui::Id::new((control, p.id, 0usize));
            assert_ne!((r, c), (0, 0));
            let origin = ui.app.wb.sheets.len();
            let mut sheet = Sheet::new("Origin");
            sheet.set(r, c, number(100.0));
            ui.app.wb.sheets.push(sheet);
            ui.app.wb.sheet_mut(other).name = "Other".into();
            ui.app.wb.sheet_mut(other).set(0, 5, number(11.0));
            assert!(ui.app.switch_sheet_view(other));
            ui.app.sel = (0, 0);
            ui.app.sel_end = ui.app.sel;
            if restricted {
                restrict_selection_to_a1(&mut ui);
                assert!(ui.app.sel_blocked_at(r, c));
            }
            ui.settle();
            let before = ui.app.undo.depth();
            if picking {
                assert!(ui.app.switch_sheet_view(origin));
                ui.app.begin_edit(Some("=1+".into()));
                assert!(ui.app.switch_sheet_for_ref(other));
                ui.settle();
                ui.click(ui.cell(0, 5), PointerButton::Primary);
                assert_eq!(ui.app.editing.as_ref().unwrap().buf, "=1+Other!F1");
            } else if !restricted {
                ui.app.begin_edit(Some("9".into()));
            }
            ui.settle();
            let pos = ui.ctx.read_response(id).expect(control).rect.center();
            assert!(ui.app.pivot_ui.overlay_hit_rects.iter().any(|hit| hit.contains(pos)));
            ui.pointer(pos, PointerButton::Secondary, None);
            ui.pointer(pos, PointerButton::Secondary, Some(true));
            assert!(ui.ctx.read_response(id).expect(control).is_pointer_button_down_on());
            ui.pointer(pos, PointerButton::Secondary, Some(false));
            ui.settle();
            assert_eq!(ui.app.wb.sheet(origin).value(r, c), Value::Number(100.0));
            assert!(ui.app.pivot_ui.grid_filter.is_none());
            assert_eq!(ui.app.sheet_idx, if picking { origin } else { other });
            assert_eq!(ui.app.interaction.ctx_menu.is_some(), !picking && !restricted, "{control}");
            if restricted {
                assert_eq!(ui.app.sel, (0, 0));
                assert_eq!(ui.app.undo.depth(), before);
            } else if picking {
                assert_eq!(ui.app.sel, (0, 0));
                assert_eq!(ui.app.undo.depth(), (before.0 + 1, 0));
                let path = env.path(&format!("{control}.xlsx"));
                xlsx::save_atomic(&path, &ui.app.wb).unwrap();
                let book = xlsx::load(&path).unwrap();
                assert_eq!(book.sheet(origin).formula_of(0, 0), Some("=1+Other!F1"));
                assert_eq!(book.sheet(origin).value(r, c), Value::Number(100.0));
            } else {
                assert_eq!(ui.app.wb.sheet(other).value(0, 0), Value::Number(9.0));
                assert_eq!(ui.app.sel, ui.app.merge_anchor_at(r, c));
                // Changing selection while the menu is open must invalidate its binding.
                ui.app.sel = (0, 0);
                ui.app.sel_end = ui.app.sel;
                ui.settle();
                assert!(ui.app.interaction.ctx_menu.is_none());
            }
        }
    }
}

fn sheet_pair(env: &TestEnv, picking: bool, grouped: bool) -> Window {
    let mut ui = Window::new(env);
    ui.app.wb.sheets[0].name = "Origin".into();
    ui.app.wb.sheets.push(Sheet::new("Other"));
    for i in 0..2 {
        let sheet = ui.app.wb.sheet_mut(i);
        sheet.set(0, 5, number(10.0 + i as f64));
        sheet.set(1, 7, number(100.0 + i as f64));
        if grouped {
            for r in 1..=4 {
                sheet.set(r, 9, number(100.0 * f64::from(r) + i as f64));
                if i == 1 && r < 4 {
                    sheet.row_levels.insert(r, 1);
                }
            }
            sheet.set(5, 9, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(109,J2:J5)".into()) });
        }
    }
    ui.settle();
    if picking {
        ui.app.begin_edit(Some("=1+".into()));
        assert!(ui.app.switch_sheet_for_ref(1));
        ui.settle();
        ui.click(ui.cell(0, 5), PointerButton::Primary);
        assert_eq!(ui.app.editing.as_ref().unwrap().buf, "=1+Other!F1");
    } else {
        assert!(ui.app.switch_sheet_view(1));
    }
    ui.settle();
    ui
}

#[test]
fn outline_click_after_reference_does_not_change_origin_visibility_or_subtotal() {
    let env = TestEnv::new("outline-command-sheet");
    for picking in [false, true] {
        let mut ui = sheet_pair(&env, picking, true);
        let x = ui.app.interaction.last_grid_hit.as_ref().unwrap().rect.min.x + 10.0;
        ui.click(egui::pos2(x, ui.cell(2, 0).y), PointerButton::Primary);
        ui.settle();
        assert_eq!(ui.app.sheet_idx, usize::from(!picking));
        assert_eq!(ui.app.undo.depth(), (1, 0));
        let path = env.path(&format!("outline-{picking}.xlsx"));
        xlsx::save_atomic(&path, &ui.app.wb).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        for r in 1..=3 {
            assert!(!book.sheet(0).hidden_rows_user.contains(&r));
            assert_eq!(book.sheet(1).hidden_rows_user.contains(&r), !picking);
        }
        sheetcore::formula::recalc_all_force(&mut book);
        assert_eq!(book.sheet(0).value(5, 9), Value::Number(1000.0));
        assert_eq!(book.sheet(1).value(5, 9), Value::Number(if picking { 1004.0 } else { 401.0 }));
    }
}

fn cross_book_command(env: &TestEnv, comments: bool, multi: bool) {
    let mut ui = Window::new(env);
    let main = env.path(&format!("main-{multi}.xlsx"));
    let source = env.path(&format!("source-{multi}.xlsx"));
    for (path, scale) in [(&main, 10.0), (&source, 100.0)] {
        let mut book = Workbook::new_blank();
        let sheet = book.sheet_mut(0);
        sheet.set(0, 0, number(scale));
        sheet.set(1, 0, number(scale * 2.0));
        if path == &source {
            sheet.set(1, 1, number(101.0));
            note(sheet, 1, 1, "OnlyB");
        }
        xlsx::save_atomic(path, &book).unwrap();
    }
    let original_source = std::fs::read(&source).unwrap();
    ui.app.wb = xlsx::load(&main).unwrap();
    let origin = ui.app.doc_uid;
    ui.app.open_in_new_tab(Default::default());
    ui.app.wb = xlsx::load(&source).unwrap();
    let source_uid = ui.app.doc_uid;
    ui.app.sel = if multi { (0, 0) } else { (2, 0) };
    ui.app.sel_end = if multi { (1, 0) } else { ui.app.sel };
    ui.app.switch_tab(0);
    ui.app.chrome.ribbon_tab = if comments { 6 } else { 4 };
    ui.settle();
    ui.app.sel = (7, 9);
    ui.app.sel_end = ui.app.sel;
    ui.app.begin_edit(Some("=SUM(".into()));
    ui.settle();
    ui.app.switch_tab_for_ref(1);
    ui.settle();
    assert_eq!(ui.app.doc_uid, source_uid);
    let from = ui.cell(0, 0);
    let to = ui.cell(1, 0);
    for (pos, pressed) in [(from, None), (from, Some(true)), (to, None), (to, None), (to, Some(false))] {
        ui.pointer(pos, PointerButton::Primary, pressed);
    }
    ui.settle();
    if !ui.app.editing.as_ref().unwrap().buf.ends_with(')') {
        let _ = ui.frame(vec![Event::Text(")".into())]);
    }
    ui.settle();
    assert!(ui.app.editing.as_ref().unwrap().buf.contains("$A$1:$A$2"));
    assert_eq!(ui.app.editor.edit_doc_uid, Some(origin));
    assert_eq!(ui.app.sel != ui.app.sel_end, multi);
    ui.click_label(if comments { "导出汇总表" } else { "自动求和" });
    ui.settle();
    assert_eq!(ui.app.doc_uid, origin);
    assert_eq!(ui.app.undo.depth(), (1, 0));
    assert_eq!(ui.app.wb.sheets.len(), 1);
    assert!(ui.app.wb.sheet(0).get(2, 0).is_none());
    let disk = ui.ctrl_s_and_reopen(&main);
    assert_eq!(disk.sheets.len(), 1);
    assert_eq!(disk.sheet(0).value(7, 9), Value::Number(300.0));
    assert!(disk.sheet(0).formula_of(7, 9).unwrap().contains("$A$1:$A$2"));
    assert!(disk.sheet(0).get(2, 0).is_none());
    ui.app.switch_tab(1);
    assert_eq!(ui.app.doc_uid, source_uid);
    assert_eq!(ui.app.undo.depth(), (0, 0));
    assert!(!ui.app.wb.dirty && ui.app.editing.is_none());
    assert_eq!(std::fs::read(&source).unwrap(), original_source);
}

#[test]
fn autosum_after_cross_book_pick_commits_only_the_original_formula() {
    let env = TestEnv::new("autosum-command-origin");
    for multi in [false, true] {
        cross_book_command(&env, false, multi);
    }
}

#[test]
fn comments_after_cross_book_pick_never_append_to_another_book() {
    let env = TestEnv::new("comments-command-origin");
    for multi in [false, true] {
        cross_book_command(&env, true, multi);
    }
}

#[test]
fn comments_summary_reads_committed_amount_and_links_to_the_same_sheet() {
    let env = TestEnv::new("comment-command-summary");
    for all in [false, true] {
        let mut ui = Window::new(&env);
        let sheet = ui.app.wb.sheet_mut(0);
        sheet.set(1, 1, number(101.0));
        note(sheet, 1, 1, "OnlyB");
        ui.app.sel = (1, 1);
        ui.app.sel_end = ui.app.sel;
        ui.app.begin_edit(Some("808".into()));
        assert_eq!(ui.app.export_comments_summary_sheet(all), Some(1));
        let path = env.path(&format!("summary-{all}.xlsx"));
        xlsx::save_atomic(&path, &ui.app.wb).unwrap();
        let disk = xlsx::load(&path).unwrap();
        assert_eq!(disk.sheet(0).value(1, 1), Value::Number(808.0));
        assert_eq!(disk.sheet(1).value(1, 3), Value::Text("808".into()));
        assert_eq!(disk.sheet(1).value(1, 8), Value::Text("OnlyB".into()));
        assert_eq!(disk.sheet(1).hyperlinks[&(1, 2)].location, "Sheet1!B2");
        assert!(ui.app.apply_undo(false));
        assert_eq!(ui.app.wb.sheets.len(), 1);
        assert_eq!(ui.app.wb.sheet(0).value(1, 1), Value::Number(808.0));
    }
}

#[test]
fn command_handoff_preserves_composition_and_unresolved_edits() {
    let env = TestEnv::new("command-origin-refusal");
    let mut ui = Window::new(&env);
    ui.app.wb.sheet_mut(0).set(0, 0, number(8.0));
    ui.app.sel = (1, 0);
    ui.app.sel_end = ui.app.sel;
    ui.app.begin_edit(Some("71".into()));
    ui.app.auto_func_wps("SUM");
    assert_eq!(ui.app.editing.as_ref().unwrap().buf, "71");
    ui.app.editing.as_mut().unwrap().ime_composing = true;
    ui.app.fill_cmd(true);
    assert_eq!(ui.app.editing.as_ref().unwrap().buf, "71");
    ui.app.editing.as_mut().unwrap().ime_composing = false;
    ui.app.editor.edit_doc_uid = Some(u64::MAX);
    ui.app.fill_cmd(true);
    assert_eq!(ui.app.editing.as_ref().unwrap().buf, "71");
    assert_eq!(ui.app.undo.depth(), (0, 0));
    assert!(ui.app.wb.sheet(0).get(1, 0).is_none());

    let mut pick = Window::new(&env);
    let origin = pick.app.doc_uid;
    pick.app.open_in_new_tab(Default::default());
    let source = pick.app.doc_uid;
    note(pick.app.wb.sheet_mut(0), 0, 1, "目标");
    pick.app.switch_tab(0);
    pick.app.begin_edit(Some("=SUM(".into()));
    pick.app.switch_tab_for_ref(1);
    pick.app.auto_func_wps("SUM");
    assert_eq!(pick.app.export_comments_summary_sheet(true), None);
    assert_eq!(pick.app.doc_uid, source);
    assert_eq!(pick.app.editor.edit_doc_uid, Some(origin));
    assert_eq!(pick.app.editing.as_ref().unwrap().buf, "=SUM(");
    assert_eq!(pick.app.undo.depth(), (0, 0));
    pick.app.cancel_edit();
    assert_eq!(pick.app.doc_uid, origin);
    assert_eq!(pick.app.undo.depth(), (0, 0));
    assert!(pick.app.wb.sheet(0).get(0, 0).is_none());
}

mod draft_regressions {
    use super::*;
    use crate::{DvAlertChoice, EditSpot, i18n::{self, AppLang}};

    struct Chinese(AppLang);
    impl Chinese {
        fn enter() -> Self {
            let previous = Self(i18n::current_lang());
            i18n::set_current_lang(AppLang::ZhCn);
            previous
        }
    }
    impl Drop for Chinese {
        fn drop(&mut self) {
            i18n::set_current_lang(self.0);
        }
    }

    fn window(env: &TestEnv) -> Window {
        let mut w = Window::new(env);
        i18n::set_current_lang(AppLang::ZhCn);
        w.app.app.prefs.lang = AppLang::ZhCn as u8;
        w.app.app.prefs.user_name = "测试甲".into();
        w.app.app.my_name = "测试甲".into();
        w
    }

    fn key(key: Key, ctrl: bool, pressed: bool) -> Event {
        Event::Key {
            key, physical_key: Some(key), pressed, repeat: false,
            modifiers: Modifiers { ctrl, command: ctrl, ..Default::default() },
        }
    }

    fn press(w: &mut Window, k: Key, ctrl: bool) {
        for down in [true, false] {
            let _ = w.frame(vec![key(k, ctrl, down)]);
        }
    }

    fn type_text(w: &mut Window, text: &str) {
        let _ = w.frame(vec![Event::Text(text.into())]);
        let _ = w.frame(vec![]);
    }

    fn assert_a1_only(w: &Window) {
        assert_eq!((w.app.sel, w.app.sel_end), ((0, 0), (0, 0)));
        assert!(w.app.doc.view.extra_sel.is_empty());
    }

    fn check_neighbours(wb: &Workbook, first: Value) {
        for r in 0..3 {
            for c in 0..3 {
                let wanted = match (r, c) {
                    (0, 0) => first.clone(),
                    (1, 1) => Value::Number(741.),
                    (2, 2) => Value::Number(616.),
                    _ => Value::Empty,
                };
                assert_eq!(wb.sheet(0).value(r, c), wanted, "row {r}, col {c}");
            }
        }
    }

    #[test]
    fn warning_split_click_ctrl_enter_never_expands_the_input_to_c3() {
        let env = TestEnv::new("draft-warning-endpoint");
        let _lang = Chinese::enter();
        for accept in [false, true] {
            let mut w = window(&env);
            let path = env.path(&format!("validation-{accept}.xlsx"));
            let sh = w.app.wb.sheet_mut(0);
            validate(sh, (0, 0), true);
            sh.set(1, 1, number(741.));
            sh.set(2, 2, number(616.));
            xlsx::save_atomic(&path, &w.app.wb).unwrap();
            w.app.wb = xlsx::load(&path).unwrap();
            w.settle();
            assert_a1_only(&w);
            type_text(&mut w, "88");
            assert_eq!(w.app.editing.as_ref().unwrap().buf, "88");
            // Window::click sends movement, press and release in three separate updates.
            w.click(w.cell(2, 2), PointerButton::Primary);
            assert_eq!(w.app.editor.dv_alert.as_ref().unwrap().buf, "88");
            assert_eq!(w.app.undo.depth(), (0, 0));
            check_neighbours(&w.app.wb, Value::Empty);
            w.click_label(if accept { "是" } else { "否" });
            w.settle();
            assert!(w.app.editor.dv_alert.is_none());
            assert_a1_only(&w);
            if accept {
                assert!(w.app.editing.is_none());
                check_neighbours(&w.app.wb, Value::Number(88.));
            } else {
                assert_eq!(w.app.editing.as_ref().unwrap().buf, "88");
                check_neighbours(&w.app.wb, Value::Empty);
                press(&mut w, Key::A, true);
            }
            type_text(&mut w, "7");
            assert_eq!(w.app.editing.as_ref().unwrap().buf, "7");
            press(&mut w, Key::Enter, true);
            w.settle();
            assert!(w.app.editor.dv_alert.is_none() && w.app.editing.is_none());
            assert_eq!(w.app.undo.depth(), (if accept { 2 } else { 1 }, 0));
            check_neighbours(&w.app.wb, Value::Number(7.));
            let disk = w.ctrl_s_and_reopen(&path);
            check_neighbours(&disk, Value::Number(7.));
        }
    }

    #[test]
    fn genuine_multiarea_fill_warning_preserves_only_the_selected_cells() {
        let env = TestEnv::new("draft-warning-real-fill");
        let _lang = Chinese::enter();
        let mut w = window(&env);
        let sh = w.app.wb.sheet_mut(0);
        sh.set(1, 1, number(741.));
        sh.set(2, 2, number(616.));
        validate(sh, (2, 2), true);
        w.app.sel = (0, 0);
        w.app.sel_end = (0, 1);
        w.app.doc.view.extra_sel = vec![(2, 2, 2, 2)];
        w.app.doc.view.bump_extra_sel_rev();
        w.app.begin_edit(Some("88".into()));
        assert!(!w.app.commit_edit_fill_selection());
        let alert = w.app.editor.dv_alert.as_ref().unwrap();
        assert!(alert.fill_selection);
        assert_eq!(alert.buf, "88");
        assert_eq!(w.app.undo.depth(), (0, 0));
        check_neighbours(&w.app.wb, Value::Empty);
        w.app.resolve_dv_alert(DvAlertChoice::Primary);
        assert!(!w.app.editor.dv_force_once);
        assert_eq!(w.app.undo.depth(), (1, 0));
        for r in 0..3 {
            for c in 0..3 {
                let expected = match (r, c) {
                    (0, 0) | (0, 1) | (2, 2) => Value::Number(88.),
                    (1, 1) => Value::Number(741.),
                    _ => Value::Empty,
                };
                assert_eq!(w.app.wb.sheet(0).value(r, c), expected, "row {r}, col {c}");
            }
        }
        assert!(w.app.apply_undo(false));
        check_neighbours(&w.app.wb, Value::Empty);
    }

    #[test]
    fn warning_no_restores_keyboard_ownership_without_another_grid_click() {
        let env = TestEnv::new("draft-warning-retry");
        let _lang = Chinese::enter();
        for warning in [false, true] {
            let mut w = window(&env);
            validate(w.app.wb.sheet_mut(0), (0, 0), warning);
            w.settle();
            type_text(&mut w, "88");
            press(&mut w, Key::Enter, false);
            assert_eq!(w.app.editor.dv_alert.is_some(), warning);
            if warning {
                w.click_label("否");
            }
            for _ in 0..5 {
                let _ = w.frame(vec![]);
            }
            assert_a1_only(&w);
            assert_eq!(w.app.undo.depth(), (0, 0));
            assert!(w.app.editor.dv_alert.is_none());
            assert_eq!(w.app.editing.as_ref().unwrap().buf, "88");
            press(&mut w, Key::A, true);
            type_text(&mut w, "7");
            assert_eq!(w.app.editing.as_ref().unwrap().buf, "7", "warning={warning}");
            press(&mut w, Key::Enter, false);
            w.settle();
            assert!(w.app.editor.dv_alert.is_none() && w.app.editing.is_none());
            assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(7.));
            assert_eq!(w.app.undo.depth(), (1, 0));
            assert!(w.app.apply_undo(false));
            assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Empty);
        }
    }

    #[test]
    fn shift_commands_stop_at_new_and_existing_validation_warnings() {
        let env = TestEnv::new("draft-shift-warning");
        let _lang = Chinese::enter();
        for cmd in ["DeleteCellsUp", "InsertCellsDown"] {
            for already_pending in [true, false] {
                let mut w = window(&env);
                let sh = w.app.wb.sheet_mut(0);
                validate(sh, (0, 0), true);
                sh.set(0, 0, number(2.));
                sh.set(1, 0, number(1.));
                let read = |w: &Window| [0, 1, 2].map(|r| w.app.wb.sheet(0).value(r, 0));
                let original = [Value::Number(2.), Value::Number(1.), Value::Empty];
                let dirty = w.app.wb.dirty;
                w.app.begin_edit(Some("88".into()));
                assert_eq!(w.app.editing.as_ref().unwrap().buf, "88");
                if already_pending {
                    assert!(!w.app.commit_edit(None));
                    assert!(w.app.editor.dv_alert.is_some());
                }
                w.app.ribbon_action(cmd, &w.ctx);
                assert_eq!(w.app.editor.dv_alert.as_ref().unwrap().buf, "88");
                assert_eq!(read(&w), original, "{cmd}, pending={already_pending}");
                assert_eq!((w.app.undo.depth(), w.app.wb.dirty), ((0, 0), dirty));
                if already_pending {
                    w.app.resolve_dv_alert(DvAlertChoice::Cancel);
                    assert_eq!(w.app.undo.depth(), (0, 0));
                    assert_eq!(read(&w), original);
                } else {
                    w.app.resolve_dv_alert(DvAlertChoice::Primary);
                    assert_eq!(read(&w), [Value::Number(88.), Value::Number(1.), Value::Empty]);
                    assert_eq!(w.app.undo.depth(), (1, 0));
                    assert!(w.app.apply_undo(false));
                    assert_eq!(read(&w), original);
                }
                // The same command is legitimate again once the warning is resolved.
                assert!(w.app.editor.dv_alert.is_none() && w.app.editing.is_none());
                w.app.sel = (0, 0);
                w.app.sel_end = w.app.sel;
                w.app.ribbon_action(cmd, &w.ctx);
                let expected = if cmd == "DeleteCellsUp" {
                    [Value::Number(1.), Value::Empty, Value::Empty]
                } else {
                    [Value::Empty, Value::Number(2.), Value::Number(1.)]
                };
                assert_eq!(read(&w), expected, "{}", w.app.status);
                assert_eq!(w.app.undo.depth(), (1, 0));
            }
        }
    }

    #[test]
    fn enter_keeps_addresses_while_tab_explicitly_takes_the_formula_hint() {
        let env = TestEnv::new("draft-address-hints");
        let _lang = Chinese::enter();
        for spot in [EditSpot::Grid, EditSpot::FormulaBar] {
            for (text, tab) in [
                ("=A2", false), ("=SUM(B2)", false), ("=LOG1", true),
                ("=LOG1", false), ("=BIN2", false), ("=LOG10", false), ("=A1:LOG1", false),
            ] {
                let mut w = window(&env);
                w.app.sel = (6, 5);
                w.app.sel_end = w.app.sel;
                w.settle();
                if spot == EditSpot::FormulaBar {
                    let pos = egui::pos2(600., w.app.interaction.last_pane.y - crate::ui_kit::FX_H * 0.5);
                    w.click(pos, PointerButton::Primary);
                    w.settle();
                }
                type_text(&mut w, text);
                let draft = w.app.editing.as_ref().unwrap();
                assert_eq!(draft.spot, spot);
                assert_eq!(draft.buf, text);
                assert_eq!(w.app.undo.depth(), (0, 0));
                press(&mut w, if tab { Key::Tab } else { Key::Enter }, false);
                w.settle();
                let sh = w.app.wb.sheet(0);
                if tab {
                    assert_eq!(w.app.editing.as_ref().unwrap().buf, "=LOG10()", "{spot:?}");
                    assert!(sh.get(6, 5).is_none());
                    assert_eq!(w.app.undo.depth(), (0, 0));
                } else {
                    assert!(w.app.editing.is_none(), "{spot:?} {text} {:?}", w.app.editing.as_ref().map(|e| &e.buf));
                    assert_eq!(sh.formula_of(6, 5), Some(text), "{spot:?}");
                    assert_eq!(w.app.undo.depth(), (1, 0));
                }
            }
        }
    }

    #[test]
    fn name_box_never_carries_a_source_command_back_to_the_formula_book() {
        let env = TestEnv::new("draft-names-origin");
        let _lang = Chinese::enter();
        let path = env.path("source.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).name = "Sheet1".into();
        wb.sheet_mut(0).set(0, 0, number(42.));
        wb.names.push(("OnlyThere".into(), Some(0), "Sheet1!$D$9".into()));
        xlsx::save_atomic(&path, &wb).unwrap();
        let original = std::fs::read(&path).unwrap();
        for via in ["dropdown", "enter", "dialog", "incomplete"] {
            let mut w = window(&env);
            w.app.wb.sheet_mut(0).name = "Sheet1".into();
            let owner = w.app.doc_uid;
            w.app.open_in_new_tab(Default::default());
            w.app.wb = xlsx::load(&path).unwrap();
            let source = w.app.doc_uid;
            w.app.switch_tab(0);
            w.app.sel = (2, 1);
            w.app.sel_end = w.app.sel;
            w.settle();
            w.app.begin_edit(Some("=1+".into()));
            w.settle();
            w.app.switch_tab_for_ref(1);
            w.settle();
            assert_eq!(w.app.doc_uid, source);
            if via != "incomplete" {
                w.click(w.cell(0, 0), PointerButton::Primary);
                w.settle();
                assert!(w.app.editing.as_ref().unwrap().buf.ends_with("$A$1"));
            }
            let pick = || crate::frame_pipeline::visible_name_box_entries(&w.app.wb, 0)
                .into_iter().find(|(_, p)| p.display_name() == "OnlyThere").unwrap().1;
            match via {
                "dropdown" | "incomplete" => w.app.goto_name_box_pick(pick()),
                "enter" => {
                    w.app.editor.name_buf = "OnlyThere".into();
                    w.app.goto_name();
                }
                _ => assert!(w.app.goto_ref_from_dialog("D9").is_err()),
            }
            if via == "incomplete" {
                assert_eq!(w.app.doc_uid, source);
                assert_eq!(w.app.editing.as_ref().unwrap().buf, "=1+");
                assert_eq!(w.app.editor.edit_doc_uid, Some(owner));
                w.app.cancel_edit();
            }
            assert_eq!(w.app.doc_uid, owner, "{via}");
            assert_eq!(w.app.sel, (2, 1), "{via}");
            assert!(w.app.wb.names.is_empty(), "{via}");
            if via != "incomplete" {
                assert_eq!(w.app.wb.sheet(0).value(2, 1), Value::Number(43.));
                assert_eq!(w.app.undo.depth(), (1, 0));
                w.app.do_undo(false);
            }
            assert!(w.app.wb.sheet(0).get(2, 1).is_none());
            w.app.switch_tab(1);
            assert_eq!(w.app.doc_uid, source);
            assert_eq!(w.app.undo.depth(), (0, 0));
            assert!(!w.app.wb.dirty);
            w.app.editor.name_buf = "OnlyThere".into();
            w.app.goto_name();
            assert_eq!(w.app.sel, (8, 3));
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[test]
    fn enter_checks_the_whole_address_when_the_caret_is_in_the_middle() {
        let env = TestEnv::new("draft-address-middle");
        let _lang = Chinese::enter();
        for spot in [EditSpot::Grid, EditSpot::FormulaBar] {
            for (text, how) in [
                ("=LOG1", "implicit"), ("=log$1", "implicit"), ("=LOG1", "tab"),
                ("=LOG1", "arrow"), ("=BIN2+5", "implicit"),
            ] {
                let mut w = window(&env);
                w.app.sel = (6, 5);
                w.app.sel_end = w.app.sel;
                w.settle();
                if spot == EditSpot::FormulaBar {
                    let pos = egui::pos2(600., w.app.interaction.last_pane.y - crate::ui_kit::FX_H * 0.5);
                    w.click(pos, PointerButton::Primary);
                    w.settle();
                }
                type_text(&mut w, text);
                let draft = w.app.editing.as_mut().unwrap();
                assert_eq!(draft.spot, spot);
                draft.caret_override = Some(4);
                draft.caret = 4;
                w.settle();
                assert_eq!(w.app.editing.as_ref().unwrap().caret, 4);
                if how == "arrow" {
                    press(&mut w, Key::ArrowDown, false);
                }
                press(&mut w, if how == "tab" { Key::Tab } else { Key::Enter }, false);
                w.settle();
                if how == "implicit" {
                    assert!(w.app.editing.is_none(), "{spot:?} {text} {:?}", w.app.editing.as_ref().map(|e| &e.buf));
                    assert_eq!(w.app.wb.sheet(0).formula_of(6, 5), Some(text));
                    assert_eq!(w.app.undo.depth(), (1, 0));
                } else {
                    let result = &w.app.editing.as_ref().unwrap().buf;
                    assert!(result.starts_with("=LOG") && result.ends_with("()"), "{result}");
                    assert!(w.app.wb.sheet(0).get(6, 5).is_none());
                    assert_eq!(w.app.undo.depth(), (0, 0));
                }
            }
        }
    }

    #[test]
    fn wizard_search_discards_only_the_replaced_calls_empty_slots() {
        let env = TestEnv::new("draft-wizard-reparse");
        let _lang = Chinese::enter();
        for (search, expected) in [("IF", "=IF(FALSE,1,)"), ("AVERAGE", "=AVERAGE()")] {
            let mut w = window(&env);
            let original = "=IF(FALSE,1,)";
            w.app.wb.sheet_mut(0).set(0, 0, Cell {
                value: Value::Number(0.0), formula: Some(original.into()),
            });
            w.settle();
            let dirty = w.app.wb.dirty;
            let depth = w.app.undo.depth();
            w.app.open_fn_wizard();
            for _ in 0..8 {
                let _ = w.frame(vec![]);
            }
            let current = w.app.dialogs.formula.fn_wizard.as_ref().unwrap();
            assert_eq!(current.name, "IF");
            assert_eq!(current.explicit_end, 3);
            let _ = w.frame(vec![Event::Text(search.into()), key(Key::Enter, false, true)]);
            let _ = w.frame(vec![key(Key::Enter, false, false)]);
            w.settle();
            assert!(w.app.dialogs.formula.fn_wizard.is_none());
            assert_eq!(w.app.editing.as_ref().unwrap().buf, expected);
            assert_eq!(w.app.wb.sheet(0).formula_of(0, 0), Some(original));
            assert_eq!((w.app.undo.depth(), w.app.wb.dirty), (depth, dirty));
        }
    }

    #[test]
    fn wizard_confirms_the_current_search_even_on_the_input_frame() {
        let env = TestEnv::new("draft-wizard-query");
        let _lang = Chinese::enter();
        for (query, how) in [
            ("AVERAGE", "later"), ("AVERAGE", "button"), ("AVERAGE", "now"),
            ("NOMATCHFOO", "later"), ("NOMATCHFOO", "button"), ("NOMATCHFOO", "now"),
        ] {
            let mut w = window(&env);
            w.settle();
            w.app.open_fn_wizard();
            for _ in 0..8 {
                let _ = w.frame(vec![]);
            }
            let wizard = w.app.dialogs.formula.fn_wizard.as_ref().unwrap();
            assert_eq!(wizard.name, "SUM");
            assert!(wizard.query.is_empty());
            let dirty = w.app.wb.dirty;
            if how == "now" {
                let _ = w.frame(vec![Event::Text(query.into()), key(Key::Enter, false, true)]);
                let _ = w.frame(vec![key(Key::Enter, false, false)]);
            } else {
                type_text(&mut w, query);
                assert_eq!(w.app.dialogs.formula.fn_wizard.as_ref().unwrap().query, query);
                if how == "button" {
                    w.click_label("确定");
                } else {
                    press(&mut w, Key::Enter, false);
                }
            }
            w.settle();
            if query == "AVERAGE" {
                assert!(w.app.dialogs.formula.fn_wizard.is_none(), "{how}");
                assert_eq!(w.app.editing.as_ref().unwrap().buf, "=AVERAGE()", "{how}");
            } else {
                assert!(w.app.editing.is_none(), "{how} {:?}", w.app.editing.as_ref().map(|e| &e.buf));
                assert_eq!(w.app.dialogs.formula.fn_wizard.as_ref().unwrap().query, query, "{how}");
                assert!(!w.app.status.contains("已插入函数"));
            }
            assert!(w.app.wb.sheet(0).get(0, 0).is_none());
            assert_eq!((w.app.undo.depth(), w.app.wb.dirty), ((0, 0), dirty));
        }
    }

    fn filtered_target(w: &mut Window, hidden: bool, col: u32) {
        use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
        let sh = w.app.wb.sheet_mut(0);
        let text = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        sh.set(0, 0, text("Name"));
        sh.set(0, 1, text("Amount"));
        for i in 1..=3 {
            sh.set(i, 0, text("A"));
            sh.set(i, 1, number(i as f64 * 10.));
        }
        let mut filter = Filter::new(0, 0, 3, 1);
        filter.criteria.insert(1, Criterion::new(CmpOp::Gt, "15"));
        sh.hidden_rows = filter.hidden_rows(sh).into();
        sh.filter = Some(filter);
        assert!(sh.hidden_rows.contains(&1) && !sh.hidden_rows.contains(&2));
        w.app.sel = (if hidden { 1 } else { 2 }, col);
        w.app.sel_end = w.app.sel;
    }

    fn assert_insert_outcome(w: &Window, pos: (u32, u32), expected: &str, hidden: bool) {
        assert_eq!((w.app.sel, w.app.sel_end), (pos, pos));
        assert_eq!(w.app.undo.depth(), (0, 0));
        let sh = w.app.wb.sheet(0);
        assert_eq!(sh.value(pos.0, 0), Value::Text("A".into()));
        assert_eq!(sh.value(pos.0, 1), Value::Number(pos.0 as f64 * 10.));
        assert!(sh.formula_of(pos.0, pos.1).is_none());
        if hidden {
            assert!(w.app.editing.is_none());
            assert!(w.app.status.contains("筛选隐藏行") && w.app.status.contains("无法编辑"),
                "{}", w.app.status);
            assert!(!w.app.status.contains("已插入"));
        } else {
            assert_eq!(w.app.editing.as_ref().unwrap().buf, expected);
            assert!(w.app.status.contains("已插入"), "{}", w.app.status);
        }
    }

    #[test]
    fn wizard_records_success_only_after_a_draft_exists_on_the_target() {
        let env = TestEnv::new("draft-wizard-visibility");
        let _lang = Chinese::enter();
        env.sc("SC_FNRECENT_RECORD", "1");
        for hidden in [true, false] {
            let mut w = window(&env);
            filtered_target(&mut w, hidden, 1);
            assert!(crate::fnrecent::load().is_empty());
            let pos = w.app.sel;
            let dirty = w.app.wb.dirty;
            w.app.open_fn_wizard();
            let mut wizard = w.app.dialogs.formula.fn_wizard.take().unwrap();
            assert_eq!(wizard.name, "SUM");
            wizard.args = vec!["A1:A2".into()];
            w.app.apply_fn_wizard(&wizard);
            crate::fnrecent::flush();
            let recent = crate::fnrecent::load();
            assert_insert_outcome(&w, pos, "=SUM(A1:A2)", hidden);
            assert_eq!(w.app.wb.dirty, dirty);
            if hidden {
                assert!(recent.is_empty(), "{recent:?}");
            } else {
                assert_eq!(recent, vec!["SUM".to_string()]);
            }
        }
    }

    #[test]
    fn symbol_click_preserves_the_reason_when_a_hidden_row_rejects_editing() {
        let env = TestEnv::new("draft-symbol-visibility");
        let _lang = Chinese::enter();
        for hidden in [false, true] {
            let mut w = window(&env);
            filtered_target(&mut w, hidden, 0);
            let pos = w.app.sel;
            let dirty = w.app.wb.dirty;
            w.app.ribbon_action("InsertSymbol", &w.ctx);
            assert!(w.app.dialogs.cell_sheet.symbol_dlg);
            // The modal alone must not scroll the synthetic filtered-out selection elsewhere.
            let mut frame = |events| {
                w.time += 0.04;
                w.ctx.run(egui::RawInput {
                    time: Some(w.time), events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1280., 720.))),
                    ..Default::default()
                }, |ctx| {
                    crate::ui_kit::reset_dialog_blocking(ctx);
                    w.app.symbol_window(ctx);
                })
            };
            fn symbol(shape: &Shape) -> Option<Pos2> {
                match shape {
                    Shape::Text(t) if t.galley.text() == "±" => Some(t.galley.rect.translate(t.pos.to_vec2()).center()),
                    Shape::Vec(v) => v.iter().find_map(symbol),
                    _ => None,
                }
            }
            for _ in 0..4 {
                let _ = frame(vec![]);
            }
            let btn = frame(vec![]).shapes.iter().find_map(|s| symbol(&s.shape)).unwrap();
            let _ = frame(vec![Event::PointerMoved(btn)]);
            for pressed in [true, false] {
                let _ = frame(vec![Event::PointerMoved(btn), Event::PointerButton {
                    pos: btn, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
                }]);
            }
            assert_insert_outcome(&w, pos, "A±", hidden);
            assert_eq!(w.app.wb.dirty, dirty);
        }
    }

    #[test]
    fn rejected_thread_reply_is_editable_and_retry_appends_exactly_once() {
        use sheetcore::notes::{ThreadEntry, ThreadedComment};
        let env = TestEnv::new("draft-reply-limit");
        let _lang = Chinese::enter();
        let mut w = window(&env);
        let cell = CellRef::new(0, 0);
        let entries = ["旧金额", "回复样本"].into_iter().map(|s| ThreadEntry {
            id: sheetcore::notes::new_ooxml_guid(),
            author: "测试甲".into(),
            timestamp: "2026-12-22T00:00:00Z".into(),
            text: s.into(),
        }).collect();
        let sh = w.app.wb.sheet_mut(0);
        note(sh, 0, 0, "旧金额");
        sh.threads.insert(cell, ThreadedComment { r: 0, c: 0, resolved: false, entries });
        w.app.open_note_editor(Some(&w.ctx));
        w.app.dialogs.note.note_edit.as_mut().unwrap().2 = "新金额".into();
        let too_long = "新".repeat(22_000);
        assert_eq!(too_long.len(), 66_000);
        w.app.dialogs.note.note_reply_buf = too_long.clone();
        let dirty = w.app.wb.dirty;
        w.click_label("回复");
        assert!(w.app.status.contains("64 KB"), "{}", w.app.status);
        assert_eq!(w.app.wb.sheet(0).threads[&cell].entries.len(), 2);
        assert_eq!((w.app.undo.depth(), w.app.wb.dirty), ((0, 0), dirty));
        assert_eq!(w.app.dialogs.note.note_edit.as_ref().unwrap().2, "新金额");
        assert!(w.app.dialogs.note.note_reply_buf == too_long,
            "rejected reply now has {} bytes", w.app.dialogs.note.note_reply_buf.len());
        let reply = crate::note_editor_dialog::note_editor_reply_id(0, 0, 0);
        let pos = w.ctx.read_response(reply).expect("reply input").rect.center();
        w.click(pos, PointerButton::Primary);
        assert!(w.ctx.memory(|m| m.has_focus(reply)));
        press(&mut w, Key::A, true);
        type_text(&mut w, "新新新新");
        assert_eq!(w.app.dialogs.note.note_reply_buf.len(), 12);
        w.click_label("回复");
        w.settle();
        assert!(w.app.dialogs.note.note_reply_buf.is_empty());
        let entries = &w.app.wb.sheet(0).threads[&cell].entries;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].text, "旧金额");
        assert_eq!(entries[1].text, "回复样本");
        assert_eq!(entries[2].text, "新新新新");
        assert_eq!(w.app.undo.depth(), (1, 0));
        assert!(w.app.apply_undo(false));
        assert_eq!(w.app.wb.sheet(0).threads[&cell].entries.len(), 2);
    }

    fn click_note_button(w: &mut Window, name: &str, expected_count: usize, index: usize) {
        use egui::accesskit::Role;
        w.settle();
        let out = w.frame(vec![]);
        let mut buttons: Vec<_> = out.platform_output.accesskit_update.as_ref().unwrap().nodes
            .iter().filter_map(|(_, node)| {
                if node.role() != Role::Button || node.label() != Some(name) {
                    return None;
                }
                let b = node.bounds()?;
                Some(egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
            }).collect();
        buttons.sort_by(|a, b| a.y.total_cmp(&b.y));
        assert_eq!(buttons.len(), expected_count, "{name}");
        w.click(buttons[index], PointerButton::Primary);
        w.settle();
    }

    #[test]
    fn comment_sidebar_preserves_same_draft_and_commits_before_changing_target() {
        let env = TestEnv::new("draft-comment-switch");
        let _lang = Chinese::enter();
        for route in ["next", "same", "different"] {
            let mut w = window(&env);
            let a1 = CellRef::new(0, 0);
            let b3 = CellRef::new(2, 1);
            let d5 = CellRef::new(4, 3);
            for (row, col, text) in [(0, 0, "A1"), (2, 1, "B3"), (4, 3, "D5")] {
                note(w.app.wb.sheet_mut(0), row, col, text);
            }
            w.app.sel = (2, 1);
            w.app.sel_end = w.app.sel;
            w.app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::Comments);
            w.app.open_note_editor(Some(&w.ctx));
            w.settle();
            type_text(&mut w, "-draft");
            let draft = Some((2, 1, "B3-draft".to_owned()));
            assert_eq!(w.app.dialogs.note.note_edit, draft);
            assert_eq!(w.app.wb.sheet(0).notes[&b3].text, "B3");
            assert_eq!(w.app.undo.depth(), (0, 0));
            if route == "same" {
                click_note_button(&mut w, "编辑", 3, 1);
                assert_eq!(w.app.dialogs.note.note_edit, draft);
                assert_eq!(w.app.undo.depth(), (0, 0));
                let path = env.path("still-draft.xlsx");
                xlsx::save_atomic(&path, &w.app.wb).unwrap();
                assert_eq!(xlsx::load(&path).unwrap().sheet(0).notes[&b3].text, "B3");
            }
            if route == "different" {
                click_note_button(&mut w, "编辑", 3, 2);
            } else {
                click_note_button(&mut w, "下一条", 1, 0);
            }
            assert_eq!(w.app.dialogs.note.note_edit, Some((4, 3, "D5".into())));
            assert_eq!(w.app.undo.depth(), (1, 0), "{route}");
            let path = env.path(&format!("note-{route}.xlsx"));
            xlsx::save_atomic(&path, &w.app.wb).unwrap();
            let disk = xlsx::load(&path).unwrap();
            for wb in [&w.app.wb, &disk] {
                let notes = &wb.sheet(0).notes;
                assert_eq!(notes[&a1].text, "A1");
                assert_eq!(notes[&b3].text, "B3-draft", "{route}");
                assert_eq!(notes[&d5].text, "D5");
            }
            assert!(w.app.apply_undo(false));
            assert_eq!(w.app.wb.sheet(0).notes[&b3].text, "B3");
        }
    }
}

mod navigation_regressions {
    use super::*;
    use crate::i18n::{self, AppLang};
    use sheetcore::model::SheetVisibility;

    struct Lang(AppLang);
    impl Lang {
        fn chinese() -> Self {
            let old = Self(i18n::current_lang());
            i18n::set_current_lang(AppLang::ZhCn);
            old
        }
    }
    impl Drop for Lang {
        fn drop(&mut self) { i18n::set_current_lang(self.0); }
    }

    fn window(env: &TestEnv) -> Window {
        let mut w = Window::new(env);
        i18n::set_current_lang(AppLang::ZhCn);
        w.app.app.prefs.lang = AppLang::ZhCn as u8;
        w.app.app.my_name = "测试甲".into();
        w.app.app.prefs.user_name = "测试甲".into();
        w
    }

    fn key(w: &mut Window, key: Key, ctrl: bool) {
        for pressed in [true, false] {
            let _ = w.frame(vec![Event::Key {
                key, physical_key: Some(key), pressed, repeat: false,
                modifiers: Modifiers { ctrl, command: ctrl, ..Default::default() },
            }]);
        }
    }

    fn labels(out: &egui::FullOutput) -> Vec<(String, Pos2)> {
        fn visit(s: &Shape, clip: Rect, dst: &mut Vec<(String, Pos2)>) {
            match s {
                Shape::Text(t) if t.visual_bounding_rect().intersects(clip) => {
                    dst.push((t.galley.text().to_owned(), t.galley.rect.translate(t.pos.to_vec2()).center()));
                }
                Shape::Vec(children) => {
                    for child in children { visit(child, clip, dst); }
                }
                _ => {}
            }
        }
        let mut result = vec![];
        for s in &out.shapes {
            visit(&s.shape, s.clip_rect, &mut result);
        }
        result
    }

    fn ctrl_click(w: &mut Window, pos: Pos2) {
        let modifiers = Modifiers { ctrl: true, command: true, ..Default::default() };
        w.time += 0.6;
        for state in [None, Some(true), Some(false)] {
            w.time += 0.04;
            let mut events = vec![Event::PointerMoved(pos)];
            if let Some(pressed) = state {
                events.push(Event::PointerButton {
                    pos, pressed, button: PointerButton::Primary, modifiers,
                });
            }
            let mut frame = eframe::Frame::_new_kittest();
            let a = &mut *w.app;
            let _ = w.ctx.run(egui::RawInput {
                events, modifiers, time: Some(w.time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1900., 980.))),
                ..Default::default()
            }, |c| eframe::App::update(a, c, &mut frame));
        }
    }

    fn mixed_objects(path: &Path) {
        let mut book = Workbook::new_blank();
        let sh = book.sheet_mut(0);
        sh.name = "Sheet1".into();
        sh.set(499, 3, number(616.));
        sh.set(0, 0, number(11.));
        sh.set(1, 0, number(22.));
        let mut chart = sheetcore::chart_write::chart_from_selection(
            sh, "Sheet1", (0, 0, 1, 0), "Chart", sheetcore::charts::ChartKind::Column,
        );
        chart.anchor = (2, 4, 12, 9);
        sh.charts.push(chart);
        sh.charts_dirty = true;
        let im = image::RgbImage::from_pixel(4, 4, image::Rgb([240u8, 70, 10]));
        let mut png = std::io::Cursor::new(Vec::<u8>::new());
        im.write_to(&mut png, image::ImageFormat::Png).unwrap();
        sh.pictures.push(sheetcore::pic::Picture {
            part: "xl/media/test.png".into(), name: "Pic".into(), rect: (14, 1, 17, 3),
            data: Some(std::sync::Arc::new(png.into_inner())), ..Default::default()
        });
        sh.pictures_dirty = true;
        sh.textboxes.push(sheetcore::textbox::TextBox {
            id: 6, name: "Rect".into(), text: "memo".into(),
            from: (5, 0, 15, 0), to: (8, 0, 18, 0), ..Default::default()
        });
        sh.textboxes_dirty = true;
        xlsx::save_atomic(path, &book).unwrap();
    }

    fn check_objects(book: &Workbook, d500: Value) {
        let sh = book.sheet(0);
        assert_eq!((sh.charts.len(), sh.pictures.len(), sh.textboxes.len()), (1, 1, 1));
        assert_eq!(sh.value(499, 3), d500);
        assert_eq!(sh.charts[0].title.to_string(), "Chart");
        assert_eq!(sh.textboxes[0].text, "memo");
        let bytes = book.read_picture_bytes(&sh.pictures[0]).unwrap();
        let rgb = image::load_from_memory(&bytes).unwrap().to_rgb8();
        assert_eq!(rgb.get_pixel(0, 0).0, [240, 70, 10]);
    }

    #[test]
    fn goto_d500_after_selecting_objects_redirects_delete_only_on_success() {
        let env = TestEnv::new("goto-objects-delete");
        let _lang = Lang::chinese();
        for escape in [true, false] {
            let path = env.path(&format!("objects-{escape}.xlsx"));
            mixed_objects(&path);
            let mut w = window(&env);
            w.app.wb = xlsx::load(&path).unwrap();
            w.settle();
            check_objects(&w.app.wb, Value::Number(616.));
            key(&mut w, Key::G, true);
            w.settle();
            assert!(w.app.dialogs.cell_sheet.goto_dlg.is_some());
            let pos = labels(&w.frame(vec![])).into_iter().rev()
                .find(|(s, p)| s == "对象" && p.y > 185.).expect("Go To > Objects").1;
            w.time += 0.7;
            w.pointer(pos, PointerButton::Primary, None);
            for _ in 0..2 {
                w.pointer(pos, PointerButton::Primary, Some(true));
                w.pointer(pos, PointerButton::Primary, Some(false));
            }
            w.settle();
            assert!(w.app.dialogs.cell_sheet.goto_dlg.is_none());
            let mixed = |w: &Window| {
                let (c, p, s) = w.app.canvas_focus().objects().expect("mixed selection");
                assert_eq!((c, p, s), (&[0usize][..], &[0usize][..], &[0usize][..]));
            };
            mixed(&w);
            if escape {
                key(&mut w, Key::Escape, false);
                assert!(w.app.canvas_focus().is_grid());
            } else {
                let rects = w.app.sel_rects();
                assert!(w.app.goto_ref_from_dialog("No_Such_Audit_Name").is_err());
                mixed(&w);
                assert_eq!(w.app.sel_rects(), rects);
            }
            key(&mut w, Key::G, true);
            w.settle();
            assert!(w.app.dialogs.cell_sheet.goto_dlg.is_some());
            key(&mut w, Key::A, true);
            let _ = w.frame(vec![Event::Text("D500".into())]);
            assert_eq!(w.app.dialogs.cell_sheet.goto_dlg.as_ref().unwrap().target_ref, "D500");
            key(&mut w, Key::Enter, false);
            w.settle();
            assert!(w.app.dialogs.cell_sheet.goto_dlg.is_none());
            assert_eq!(w.app.sel_rects(), vec![(499, 3, 499, 3)]);
            let out = w.frame(vec![]);
            assert!(labels(&out).iter().any(|(s, p)| s == "616" && p.y > w.app.interaction.last_pane.y));
            assert!(w.app.canvas_focus().is_grid());
            key(&mut w, Key::Delete, false);
            w.settle();
            assert_eq!(w.app.undo.depth(), (1, 0));
            check_objects(&w.app.wb, Value::Empty);
            let disk = w.ctrl_s_and_reopen(&path);
            check_objects(&disk, Value::Empty);
            assert!(w.app.apply_undo(false));
            check_objects(&w.app.wb, Value::Number(616.));
        }
    }

    fn cycle_window(env: &TestEnv, hidden: Option<SheetVisibility>, multi: bool) -> Window {
        let mut w = window(env);
        for (r, c, v) in [(1, 0, 121.), (499, 4, 4545.), (500, 4, 4555.)] {
            w.app.wb.sheet_mut(0).set(r, c, number(v));
        }
        let mut si = 0;
        if let Some(visibility) = hidden {
            let mut other = Sheet::new("Other");
            other.set_visibility(visibility);
            w.app.wb.sheets.push(other);
            si = 1;
        }
        w.app.wb.sheet_mut(si).set(2, 2, Cell { value: Value::Empty, formula: Some("=C3".into()) });
        w.app.recalc_all_and_deps_adaptive();
        w.app.refresh_diagnostics(&w.ctx);
        w.settle();
        w.settle();
        w.app.goto_ref_from_dialog(if multi { "A2,E500:E501" } else { "A2" }).unwrap();
        w.settle();
        assert_eq!(w.app.sel, (1, 0));
        if multi {
            assert_eq!(w.app.doc.view.extra_sel, vec![(499, 4, 500, 4)]);
        }
        w
    }

    fn click_cycle(w: &mut Window) {
        let out = w.frame(vec![]);
        let pos = labels(&out).into_iter().rev()
            .find(|(s, p)| s.contains("循环引用") && s.contains("C3") && p.y > 900.)
            .expect("cycle target in status bar").1;
        w.click(pos, PointerButton::Primary);
        w.settle();
    }

    #[test]
    fn cycle_jump_drops_old_areas_before_delete_and_reopen() {
        let env = TestEnv::new("cycle-replaces-areas");
        let _lang = Lang::chinese();
        for route in ["single", "goto", "multi"] {
            let mut w = cycle_window(&env, None, route != "single");
            if route == "goto" {
                w.app.goto_ref_from_dialog("C3").unwrap();
            } else {
                click_cycle(&mut w);
            }
            assert_eq!(w.app.sel_rects(), vec![(2, 2, 2, 2)]);
            assert_eq!(w.app.wb.sheet(0).formula_of(2, 2), Some("=C3"));
            key(&mut w, Key::Delete, false);
            assert_eq!(w.app.undo.depth(), (1, 0));
            let file = env.path(&format!("cycle-{route}.xlsx"));
            xlsx::save_atomic(&file, &w.app.wb).unwrap();
            let saved = xlsx::load(&file).unwrap();
            for wb in [&w.app.wb, &saved] {
                let sh = wb.sheet(0);
                assert_eq!(sh.formula_of(2, 2), None);
                assert_eq!(sh.value(2, 2), Value::Empty);
                assert_eq!(sh.value(1, 0), Value::Number(121.));
                assert_eq!(sh.value(499, 4), Value::Number(4545.));
                assert_eq!(sh.value(500, 4), Value::Number(4555.));
            }
            assert!(w.app.apply_undo(false));
            assert_eq!(w.app.wb.sheet(0).formula_of(2, 2), Some("=C3"));
        }
    }

    #[test]
    fn cycle_on_a_hidden_sheet_explains_refusal_and_preserves_the_current_selection() {
        let env = TestEnv::new("cycle-hidden-only");
        let _lang = Lang::chinese();
        for visibility in [SheetVisibility::Visible, SheetVisibility::Hidden, SheetVisibility::VeryHidden] {
            let mut w = cycle_window(&env, Some(visibility), true);
            let prior = w.app.sel_rects();
            let status = w.app.status.clone();
            click_cycle(&mut w);
            if visibility == SheetVisibility::Visible {
                assert_eq!(w.app.sheet_idx, 1);
                assert_eq!(w.app.sel_rects(), vec![(2, 2, 2, 2)]);
            } else {
                assert_eq!(w.app.sheet_idx, 0);
                assert_eq!(w.app.sel_rects(), prior);
                assert!(w.app.wb.sheet(1).is_hidden());
                assert!(w.app.status != status && w.app.status.contains("隐藏"),
                    "missing explanation: {}", w.app.status);
            }
            assert_eq!(w.app.wb.sheet(1).formula_of(2, 2), Some("=C3"));
            assert_eq!(w.app.undo.depth(), (0, 0));
        }
    }

    #[test]
    fn show_comment_replaces_the_ctrl_selected_cell_just_like_next_comment() {
        let env = TestEnv::new("show-comment-replaces-area");
        let _lang = Lang::chinese();
        for action in ["NextComment", "ShowComment"] {
            let mut w = window(&env);
            let sh = w.app.wb.sheet_mut(0);
            sh.set(1, 1, number(741.));
            sh.set(2, 2, number(616.));
            sh.set(3, 3, number(888.));
            note(sh, 3, 3, "amount");
            w.settle();
            w.click(w.cell(2, 2), PointerButton::Primary);
            let a1 = w.cell(0, 0);
            ctrl_click(&mut w, a1);
            assert_eq!(w.app.sel_rects(), vec![(2, 2, 2, 2), (0, 0, 0, 0)]);
            w.app.ribbon_action(action, &w.ctx);
            w.settle();
            assert_eq!(w.app.sel_rects(), vec![(3, 3, 3, 3)], "{action}");
            key(&mut w, Key::Delete, false);
            assert_eq!(w.app.undo.depth(), (1, 0));
            let file = env.path(&format!("jump-{action}.xlsx"));
            xlsx::save_atomic(&file, &w.app.wb).unwrap();
            let disk = xlsx::load(&file).unwrap();
            for wb in [&w.app.wb, &disk] {
                let sh = wb.sheet(0);
                assert_eq!(sh.value(1, 1), Value::Number(741.));
                assert_eq!(sh.value(2, 2), Value::Number(616.));
                assert_eq!(sh.value(3, 3), Value::Empty);
                assert_eq!(sh.notes[&CellRef::new(3, 3)].text, "amount");
            }
            assert!(w.app.apply_undo(false));
            assert_eq!(w.app.wb.sheet(0).value(3, 3), Value::Number(888.));
            assert_eq!(w.app.wb.sheet(0).value(2, 2), Value::Number(616.));
        }
    }

    #[test]
    fn deleting_the_active_edge_sheet_selects_a_visible_neighbour_and_undo_restores_it() {
        let env = TestEnv::new("delete-visible-neighbour");
        let _lang = Lang::chinese();
        for hidden in ["none", "hidden", "very", "very-flag"] {
            for index in [0usize, 2] {
                let mut w = window(&env);
                w.app.wb.sheet_mut(0).name = "A".into();
                w.app.wb.sheets.push(Sheet::new("B"));
                w.app.wb.sheets.push(Sheet::new("C"));
                for i in 0..3 {
                    w.app.wb.sheet_mut(i).set(0, 0, number(10. + i as f64));
                }
                let path = env.path(&format!("delete-{hidden}-{index}.xlsx"));
                let b = w.app.wb.sheet_mut(1);
                match hidden {
                    "hidden" => b.set_visibility(SheetVisibility::Hidden),
                    "very" => b.set_visibility(SheetVisibility::VeryHidden),
                    "very-flag" => b.very_hidden = true,
                    _ => {}
                }
                if hidden != "very-flag" {
                    xlsx::save_atomic(&path, &w.app.wb).unwrap();
                    w.app.wb = xlsx::load(&path).unwrap();
                }
                assert_eq!(w.app.wb.sheet(1).is_hidden(), hidden != "none");
                if index != 0 { assert!(w.app.switch_sheet_view(index)); }
                w.settle();
                assert_eq!(w.app.sheet_idx, index);
                let original = w.app.wb.sheet(index).identity;
                w.app.delete_sheet(index);
                assert!(w.app.confirm_delete_sheet(), "{}", w.app.status);
                let check = |w: &Window| {
                    assert_eq!(w.app.wb.sheets.len(), 2);
                    let sh = w.app.wb.sheet(w.app.sheet_idx);
                    let expected = if hidden == "none" { 1 } else { 2 - index };
                    assert!(!sh.is_hidden(), "{hidden} index {index}");
                    assert_eq!(sh.name(), ["A", "B", "C"][expected]);
                    assert_eq!(sh.value(0, 0), Value::Number(10. + expected as f64));
                    assert_eq!(w.app.wb.sheets.iter().find(|s| s.name() == "B").unwrap().is_hidden(),
                        hidden != "none");
                };
                check(&w);
                w.settle();
                check(&w);
                assert_eq!(w.app.undo.depth(), (1, 0));
                if hidden != "very-flag" {
                    let disk = w.ctrl_s_and_reopen(&path);
                    let active = disk.effective_active_sheet();
                    assert_eq!(disk.sheet(active).name(), w.app.wb.sheet(w.app.sheet_idx).name());
                    assert!(!disk.sheet(active).is_hidden());
                }
                assert!(w.app.apply_undo(false));
                w.settle();
                assert_eq!(w.app.wb.sheets.len(), 3);
                assert_eq!(w.app.sheet_idx, index);
                assert_eq!(w.app.wb.sheet(index).identity, original);
                assert_eq!(w.app.wb.sheet(index).value(0, 0), Value::Number(10. + index as f64));
                assert_eq!(w.app.wb.sheet(1).is_hidden(), hidden != "none");
            }
        }
    }

    #[test]
    fn deleting_middle_sheet_uses_nearest_visible_saved_view_and_undo_origin() {
        let env = TestEnv::new("nearest-visible-tab");
        for (hidden, expected) in [(vec![3], 1usize), (vec![1], 3), (vec![1, 3], 4)] {
            let mut w = window(&env);
            for name in ["Left", "Active", "Right", "Edge"] {
                w.app.wb.sheets.push(Sheet::new(name));
            }
            for i in hidden {
                w.app.wb.sheet_mut(i).set_visibility(SheetVisibility::VeryHidden);
            }
            let neighbour = w.app.wb.sheet(expected).identity;
            w.app.wb.sheet_mut(2).set(21, 3, number(17.));
            let active = w.app.wb.sheet(2).identity;
            assert!(w.app.switch_sheet_view(expected));
            w.app.sel = (7, 4);
            w.app.sel_end = (8, 5);
            w.app.doc.view.extra_sel.push((5, 1, 5, 1));
            assert!(w.app.switch_sheet_view(2));
            w.app.sel = (21, 3);
            w.app.sel_end = w.app.sel;
            w.app.delete_sheet(2);
            assert!(w.app.confirm_delete_sheet());
            assert_eq!(w.app.wb.sheet(w.app.sheet_idx).identity, neighbour);
            assert_eq!((w.app.sel, w.app.sel_end), ((7, 4), (8, 5)));
            assert_eq!(w.app.doc.view.extra_sel, [(5, 1, 5, 1)]);
            assert!(w.app.apply_undo(false));
            assert_eq!(w.app.wb.sheet(w.app.sheet_idx).identity, active);
            assert_eq!(w.app.sel, (21, 3));
            assert_eq!(w.app.undo.depth(), (0, 1));
        }
    }

    fn chart_window(env: &TestEnv, file: &Path, count: usize, hidden: SheetVisibility) -> Window {
        let mut w = window(env);
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).name = "Report".into();
        wb.sheets.push(Sheet::new("HiddenTab"));
        wb.sheet_mut(1).set_visibility(hidden);
        wb.sheets.push(Sheet::new("Destination"));
        for i in 0..3 {
            let sh = wb.sheet_mut(i);
            for (r, name, v) in [(0, "Month", Value::text("Amount")), (1, "Sales", Value::Number(70.)),
                                 (2, "Fees", Value::Number(50.))] {
                sh.set(r, 0, Cell { value: Value::text(name), formula: None });
                sh.set(r, 1, Cell { value: v, formula: None });
            }
            sh.set(7, 2, Cell { value: Value::Number(120.), formula: Some("=SUM(B2:B3)".into()) });
            for k in 0..if i == 0 { count } else { usize::from(count > 1) } {
                let title = if i == 0 { format!("Sales{k}") } else { format!("Prior{i}") };
                let mut ch = sheetcore::chart_write::chart_from_selection(
                    sh, sh.name(), (0, 0, 2, 1), &title, sheetcore::charts::ChartKind::Column,
                );
                let r = 2 + 500 * k as u32;
                ch.anchor = (r, 4, r + 13, 10);
                sh.charts.push(ch);
                sh.charts_dirty = true;
            }
        }
        xlsx::save_atomic(file, &wb).unwrap();
        w.app.wb = xlsx::load(file).unwrap();
        w.app.sel = (7, 2);
        w.app.sel_end = w.app.sel;
        w.settle();
        assert_eq!(w.app.wb.sheet(1).visibility(), hidden);
        assert_eq!(w.app.wb.sheet(0).charts.len(), count);
        assert_eq!(w.app.wb.sheet(0).charts[0].title, "Sales0");
        w
    }

    fn chart_point(w: &Window) -> Pos2 {
        let snap = w.app.interaction.last_grid_hit.as_ref().unwrap();
        let (cols, rows) = w.app.view_axes();
        let (x, y, _, _) = w.app.wb.sheet(0).charts[0].effective_rect_px(&cols, &rows);
        snap.body - snap.scroll + egui::vec2(x + 35., y + 35.)
    }

    fn chart_titles(wb: &Workbook) -> Vec<Vec<String>> {
        wb.sheets.iter().map(|s| s.charts.iter().map(|ch| ch.title.to_string()).collect()).collect()
    }

    fn chart_menu(w: &mut Window) -> Vec<(String, Pos2)> {
        w.click(chart_point(w), PointerButton::Secondary);
        w.settle();
        let pos = labels(&w.frame(vec![])).into_iter().rev()
            .find(|(s, p)| s == "移动到工作表" && p.y < 880.).expect("move menu").1;
        for _ in 0..8 { let _ = w.frame(vec![Event::PointerMoved(pos)]); }
        let items: Vec<_> = labels(&w.frame(vec![])).into_iter().filter(|(_, p)| p.y < 880.).collect();
        assert!(items.iter().any(|(s, _)| s == "Destination"));
        items
    }

    fn delete_selected_sales0(w: &mut Window, path: &Path, moved: bool, before: &[Vec<String>]) {
        assert_eq!(w.app.sheet_idx, if moved { 2 } else { 0 });
        let selected = w.app.interaction.selected_chart().expect("selected chart");
        assert_eq!(w.app.wb.sheet(w.app.sheet_idx).charts[selected].title, "Sales0");
        let mut expected = before.to_vec();
        assert_eq!(expected[0].remove(0), "Sales0");
        let mut after_move = if moved { expected.clone() } else { before.to_vec() };
        if moved { after_move[2].push("Sales0".into()); }
        assert_eq!(chart_titles(&w.app.wb), after_move);
        key(w, Key::Delete, false);
        w.settle();
        assert_eq!(w.app.undo.depth(), (if moved { 2 } else { 1 }, 0));
        assert_eq!(chart_titles(&w.app.wb), expected);
        let disk = w.ctrl_s_and_reopen(path);
        assert_eq!(chart_titles(&disk), expected);
        for i in 0..3 {
            assert_eq!(disk.sheet(i).formula_of(7, 2), Some("=SUM(B2:B3)"));
            assert_eq!(disk.sheet(i).value(7, 2), Value::Number(120.));
        }
        assert!(disk.sheet(1).is_hidden());
        assert!(w.app.apply_undo(false));
        assert_eq!(chart_titles(&w.app.wb), after_move);
        if moved { assert!(w.app.apply_undo(false)); }
        assert_eq!(chart_titles(&w.app.wb), before);
    }

    #[test]
    fn chart_move_menu_skips_hidden_positions_without_renumbering_the_destination() {
        let env = TestEnv::new("chart-menu-visible-target");
        let _lang = Lang::chinese();
        for hidden in [SheetVisibility::Hidden, SheetVisibility::VeryHidden] {
            for count in [1, 3] {
                let file = env.path(&format!("menu-{count}-{hidden:?}.xlsx"));
                let mut w = chart_window(&env, &file, count, hidden);
                let before = chart_titles(&w.app.wb);
                let mut menu = chart_menu(&mut w);
                if let Some((_, p)) = menu.iter().find(|(s, _)| s == "HiddenTab") {
                    // Keeping the row visible but disabled is also acceptable.
                    w.click(*p, PointerButton::Primary);
                    w.settle();
                    assert_eq!(w.app.sheet_idx, 0);
                    assert_eq!(w.app.undo.depth(), (0, 0));
                    assert_eq!(chart_titles(&w.app.wb), before);
                    assert!(!w.app.wb.dirty);
                    key(&mut w, Key::Escape, false);
                    w.settle();
                    menu = chart_menu(&mut w);
                }
                let pos = menu.into_iter().rev().find(|(s, _)| s == "Destination").unwrap().1;
                w.click(pos, PointerButton::Primary);
                w.settle();
                assert_eq!(w.app.undo.depth(), (1, 0));
                delete_selected_sales0(&mut w, &file, true, &before);
            }
        }
    }

    #[test]
    fn chart_move_rechecks_hidden_destination_even_if_dispatched_without_the_menu() {
        let env = TestEnv::new("chart-stale-target");
        let _lang = Lang::chinese();
        for hidden in [SheetVisibility::Hidden, SheetVisibility::VeryHidden] {
            for count in [1, 3] {
                let file = env.path(&format!("stale-{count}-{hidden:?}.xlsx"));
                let mut w = chart_window(&env, &file, count, hidden);
                let before = chart_titles(&w.app.wb);
                w.click(chart_point(&w), PointerButton::Primary);
                w.settle();
                assert_eq!(w.app.interaction.selected_chart(), Some(0));
                assert_eq!(w.app.sel, (7, 2));
                assert!(!w.app.move_chart_to_sheet(0, 1));
                w.settle();
                assert_eq!(w.app.sel, (7, 2));
                assert_eq!(w.app.undo.depth(), (0, 0));
                assert!(!w.app.wb.dirty);
                assert_eq!(chart_titles(&w.app.wb), before);
                delete_selected_sales0(&mut w, &file, false, &before);
            }
        }
    }

    fn compare_window(env: &TestEnv, paired: bool) -> Window {
        let mut w = window(env);
        if paired {
            w.app.doc.compare.compare = Some((Box::new(Workbook::new_blank()), 0, egui::Vec2::ZERO));
            assert!(!w.app.doc.compare.compare_window);
        }
        w
    }

    fn side(w: &Window) -> &Sheet {
        let (wb, i, _) = w.app.doc.compare.compare.as_ref().expect("comparison workbook");
        wb.sheet(*i)
    }

    fn side_mut(w: &mut Window) -> &mut Sheet {
        let (wb, i, _) = w.app.doc.compare.compare.as_mut().expect("comparison workbook");
        wb.sheet_mut(*i)
    }

    fn grid(w: &mut Window, events: Vec<Event>) -> egui::FullOutput {
        w.time += 0.04;
        let input = egui::RawInput {
            events, time: Some(w.time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1230., 810.))),
            ..Default::default()
        };
        let app = &mut *w.app;
        w.ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid(ui, ctx));
        })
    }

    #[test]
    fn compare_loading_resolves_a_visible_target_before_drawing_the_first_cell() {
        use crate::small_dialogs::workspace_info::{start_compare_load, poll_compare_load};
        let env = TestEnv::new("compare-visible-target");
        let _lang = Lang::chinese();
        for (visibility, active) in [
            (SheetVisibility::Visible, 0), (SheetVisibility::Visible, 1),
            (SheetVisibility::Hidden, 1), (SheetVisibility::VeryHidden, 1),
        ] {
            let path = env.path(&format!("compare-{visibility:?}-{active}.xlsx"));
            let mut wb = Workbook::new_blank();
            wb.sheet_mut(0).set_visibility(visibility);
            wb.sheet_mut(0).set(0, 0, number(1801.));
            wb.sheets.push(Sheet::new("Other"));
            wb.sheet_mut(1).set(0, 0, number(1802.));
            wb.active_sheet = Some(active);
            wb.active_sheet_dirty = true;
            xlsx::save_atomic(&path, &wb).unwrap();
            let saved = xlsx::load(&path).unwrap();
            assert_eq!(saved.sheet(0).visibility(), visibility);
            assert_eq!(saved.effective_active_sheet(), active);
            let mut w = compare_window(&env, false);
            let a = &mut *w.app;
            let original = a.doc_uid;
            a.wb.sheet_mut(0).set(0, 0, number(1700.));
            let ask = a.dialogs.security.file_passwords.asker(
                original, crate::file_password::Reader::Compare, None,
            );
            start_compare_load(&mut a.doc.compare, &mut a.status, path, ask, None);
            assert!(a.doc.compare.loading.is_some());
            let start = Instant::now();
            while a.doc.compare.loading.is_some() {
                assert!(start.elapsed() < Duration::from_secs(10), "{}", a.status);
                poll_compare_load(&mut a.doc.compare, &mut a.caches, &mut a.status);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!a.doc.compare.compare_window);
            assert_eq!(a.doc.compare.compare.as_ref().expect("comparison loaded").1, active);
            let _ = grid(&mut w, vec![]);
            let out = grid(&mut w, vec![]);
            let expected = if active == 0 { "1801" } else { "1802" };
            assert!(labels(&out).iter().any(|(s, p)| s == expected && p.x > 615.));
            assert!(!side(&w).is_hidden());
            assert_eq!(side(&w).value(0, 0), Value::Number(1801. + active as f64));
            assert_eq!((w.app.doc_uid, w.app.sheet_idx), (original, 0));
            assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(1700.));
            assert_eq!(w.app.undo.depth(), (0, 0));
        }
    }

    #[test]
    fn compare_viewport_uses_visible_sheet_indices_and_preserves_view_when_all_hidden() {
        use crate::small_dialogs::workspace_info::{poll_compare_load, show_compare_window, start_compare_load};
        use std::{cell::RefCell, rc::Rc};
        let env = TestEnv::new("compare-secondary-sheet-list");
        let _lang = Lang::chinese();
        let mut w = compare_window(&env, true);
        let owner = w.app.doc_uid;
        let cmp = w.app.doc.compare.compare.as_mut().unwrap();
        cmp.0.sheet_mut(0).name = "VisibleA".into();
        cmp.0.sheets.push(Sheet::new("HiddenB"));
        cmp.0.sheets.push(Sheet::new("VeryHiddenC"));
        cmp.0.sheets.push(Sheet::new("DestinationD"));
        cmp.0.sheet_mut(1).set_visibility(SheetVisibility::Hidden);
        cmp.0.sheet_mut(2).set_visibility(SheetVisibility::VeryHidden);
        cmp.0.sheet_mut(3).set(0, 0, number(1704.));
        w.app.doc.compare.compare_window = true;
        let ctx = w.ctx.clone();
        ctx.set_embed_viewports(false);
        let events = Rc::new(RefCell::new(Vec::new()));
        let paints = Rc::new(RefCell::new(Vec::new()));
        let queued = events.clone();
        let result = paints.clone();
        egui::Context::set_immediate_viewport_renderer(move |ctx, mut viewport| {
            let mut raw = egui::RawInput {
                viewport_id: viewport.ids.this,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(950., 690.))),
                events: queued.take(),
                ..Default::default()
            };
            raw.viewports.insert(viewport.ids.this, egui::ViewportInfo {
                parent: Some(viewport.ids.parent), focused: Some(true), ..Default::default()
            });
            let out = ctx.run(raw, |ctx| (viewport.viewport_ui_cb)(ctx));
            result.replace(labels(&out));
        });
        let step = |app: &mut SheetApp, input| {
            events.replace(input);
            let _ = ctx.run(Default::default(), |ctx| show_compare_window(app, ctx));
        };
        let click = |app: &mut SheetApp, label: &str| {
            for _ in 0..6 { step(app, vec![]); }
            let menu = paints.borrow();
            assert!(!menu.iter().any(|(s, _)| s == "HiddenB" || s == "VeryHiddenC"));
            let pos = menu.iter().find(|(s, _)| s == label)
                .unwrap_or_else(|| panic!("missing {label}: {menu:?}")).1;
            drop(menu);
            step(app, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                step(app, vec![Event::PointerButton {
                    pos, pressed, button: PointerButton::Primary, modifiers: Modifiers::NONE,
                }]);
            }
        };
        click(&mut w.app, "VisibleA");
        click(&mut w.app, "DestinationD");
        step(&mut w.app, vec![]);
        assert_eq!(side(&w).value(0, 0), Value::Number(1704.));
        assert!(paints.borrow().iter().any(|(s, _)| s == "1704"));
        let path = env.path("all-hidden.xlsx");
        xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        hide_only_sheet(&path);
        assert!(xlsx::load(&path).unwrap().sheets.iter().all(Sheet::is_hidden));
        let a = &mut *w.app;
        let asker = a.dialogs.security.file_passwords.asker(owner, crate::file_password::Reader::Compare, None);
        start_compare_load(&mut a.doc.compare, &mut a.status, path, asker, None);
        let deadline = Instant::now() + Duration::from_secs(10);
        while a.doc.compare.loading.is_some() {
            assert!(Instant::now() < deadline);
            poll_compare_load(&mut a.doc.compare, &mut a.caches, &mut a.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(a.status.contains("没有可见工作表"), "{}", a.status);
        assert_eq!(a.doc_uid, owner);
        assert_eq!(a.doc.compare.compare.as_ref().unwrap().1, 3);
        assert_eq!(side(&w).value(0, 0), Value::Number(1704.));
    }

    #[test]
    fn compare_frames_leave_a_primary_column_drag_live_until_release() {
        let env = TestEnv::new("compare-column-width");
        let _lang = Lang::chinese();
        for paired in [false, true] {
            let mut w = compare_window(&env, paired);
            for _ in 0..3 { let _ = grid(&mut w, vec![]); }
            let old = w.app.wb.sheet(0).cols.size(0);
            assert_eq!(old, 72.);
            let start = egui::pos2(crate::HEAD_W + old, crate::HEAD_H * 0.5);
            let end = start + egui::vec2(40., 0.);
            let button = |pos, pressed| Event::PointerButton {
                pos, pressed, button: PointerButton::Primary, modifiers: Modifiers::NONE,
            };
            let _ = grid(&mut w, vec![Event::PointerMoved(start)]);
            let _ = grid(&mut w, vec![button(start, true)]);
            let _ = grid(&mut w, vec![Event::PointerMoved(end)]);
            assert!(w.app.interaction.col_drag.is_some());
            let _ = grid(&mut w, vec![Event::PointerMoved(end), button(end, false)]);
            assert!(w.app.interaction.col_drag.is_none());
            assert_eq!(w.app.wb.sheet(0).cols.size(0), 112.);
            assert_eq!(w.app.undo.depth(), (1, 0));
            if paired { assert_eq!(side(&w).cols.size(0), old); }
            assert!(w.app.apply_undo(false));
            assert_eq!(w.app.wb.sheet(0).cols.size(0), old);
            if paired { assert_eq!(side(&w).cols.size(0), old); }
        }
    }

    #[test]
    fn compare_does_not_roll_back_a_bound_shape_drag_into_other_workbook_memory() {
        let env = TestEnv::new("compare-shape-drag");
        let _lang = Lang::chinese();
        let mut w = compare_window(&env, true);
        let shape = |text: &str| sheetcore::textbox::TextBox { text: text.into(), ..Default::default() };
        w.app.wb.sheet_mut(0).textboxes.push(shape("主图形"));
        side_mut(&mut w).textboxes.push(shape("对照图形"));
        let _ = grid(&mut w, vec![]);
        w.app.interaction.tb_drag = Some(crate::TbDrag {
            idx: 0, mode: 10, start: egui::pos2(100., 50.), rect: (50., 50., 150., 120.),
            before: w.app.wb.sheet(0).textboxes.clone(), multi_rects: vec![],
            orig_rot_deg: 0., orig_flip_h: false, orig_flip_v: false, ctrl_copy_idx: None,
            draw_kind: None, hud_text: String::new(), screen_space: true,
        });
        w.app.bind_layout_drag();
        let _ = w.ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE)
                .show(ctx, |ui| w.app.draw_compare_pane(ui, ctx));
        });
        assert_eq!(side(&w).textboxes[0].text, "对照图形");
        assert_eq!(w.app.wb.sheet(0).textboxes[0].text, "主图形");
        assert!(w.app.interaction.tb_drag.is_some());
        assert_eq!(w.app.undo.depth(), (0, 0));
    }

    #[test]
    fn compare_keeps_the_primary_dropdown_source_during_search_and_commit() {
        let env = TestEnv::new("compare-list");
        let _lang = Lang::chinese();
        for mode in ["single", "", "Jan", "Jan,Feb,Mar", "Apr,May"] {
            for search in [false, true] {
                let mut w = compare_window(&env, mode != "single");
                let list = |items: &str| sheetcore::dv::DataValidation {
                    ranges: vec![(1, 1, 1, 1)], kind: sheetcore::dv::DvKind::List,
                    f1: format!("\"{items}\""), ..Default::default()
                };
                w.app.sel = (1, 1);
                w.app.sel_end = w.app.sel;
                w.app.wb.sheet_mut(0).dv.push(list("Apr,May"));
                if !matches!(mode, "single" | "") {
                    side_mut(&mut w).dv.push(list(mode));
                }
                w.settle();
                for pressed in [true, false] {
                    let _ = w.frame(vec![Event::Key {
                        key: Key::ArrowDown, physical_key: None, pressed, repeat: false,
                        modifiers: Modifiers { alt: true, ..Default::default() },
                    }]);
                    assert_eq!(w.app.interaction.dv_open, Some((1, 1)), "{mode}");
                    assert_eq!(w.app.caches.dv_cache, vec!["Apr", "May"], "{mode}");
                }
                w.settle();
                if search {
                    let id = crate::grid::dv_search_id();
                    let p = w.ctx.read_response(id).expect("list search box").rect.center();
                    w.click(p, PointerButton::Primary);
                    assert!(w.ctx.memory(|m| m.has_focus(id)));
                    let _ = w.frame(vec![Event::Text("May".into())]);
                    assert_eq!(w.app.interaction.dv_query, "May");
                    assert_eq!(w.app.dv_item_count(), 1);
                } else {
                    key(&mut w, Key::ArrowDown, false);
                    assert_eq!(w.app.interaction.dv_hilite, 1);
                }
                assert_eq!(w.app.interaction.dv_open, Some((1, 1)));
                assert_eq!(w.app.caches.dv_cache, vec!["Apr", "May"]);
                key(&mut w, Key::Enter, false);
                assert_eq!(w.app.wb.sheet(0).value(1, 1), Value::text("May"));
                assert!(w.app.interaction.dv_open.is_none());
                assert_eq!(w.app.undo.depth(), (1, 0));
                if mode != "single" { assert_eq!(side(&w).value(1, 1), Value::Empty); }
                assert!(w.app.apply_undo(false));
                assert_eq!(w.app.wb.sheet(0).value(1, 1), Value::Empty);
            }
        }
    }

    // Resolve the actual painted value so a fix can stop recording secondary hit
    // geometry as the primary grid without breaking the pointer coordinates.
    fn c3_at(w: &Window, out: &egui::FullOutput, right: bool, width: f32, text: &str) -> Pos2 {
        let top = w.app.interaction.last_pane.y;
        let sh = w.app.wb.sheet(0);
        let y = top + crate::HEAD_H + sh.rows.pos(2) + sh.rows.size(2) * 0.5;
        let x = if right { width * 0.5 } else { 0. };
        let point = labels(out).into_iter().find(|(s, p)| {
            s == text && (p.y - y).abs() < sh.rows.size(2) * 0.5 &&
                p.x > x + sh.cols.pos(2) && p.x < x + sh.cols.pos(3) + 65.
        }).unwrap_or_else(|| panic!("missing {text} in C3, right={right}, y={y}")).1;
        point - egui::vec2(8., 0.)
    }

    #[test]
    fn compare_hover_uses_the_painted_sheet_for_notes_and_thread_summaries() {
        use sheetcore::notes::{ThreadedComment, ThreadEntry};
        let env = TestEnv::new("compare-note-source");
        let _lang = Lang::chinese();
        for threaded in [false, true] {
            for (paired, right) in [(false, false), (true, false), (true, true)] {
                let mut w = compare_window(&env, paired);
                let annotate = |sh: &mut Sheet, v: f64, body: &str| {
                    sh.set(2, 2, number(v));
                    if threaded {
                        sh.threads.insert(CellRef::new(2, 2), ThreadedComment {
                            r: 2, c: 2, resolved: false, entries: vec![ThreadEntry {
                                id: format!("thread-{v}"), author: "测试甲".into(),
                                timestamp: "2026-01-01T00:00:00Z".into(), text: body.into(),
                            }],
                        });
                    } else {
                        note(sh, 2, 2, body);
                    }
                };
                annotate(w.app.wb.sheet_mut(0), 501., "主表说明");
                if paired { annotate(side_mut(&mut w), 502., "副表说明"); }
                for _ in 0..3 { let _ = grid(&mut w, vec![]); }
                let out = grid(&mut w, vec![]);
                let point = c3_at(&w, &out, right, 1230., if right { "502" } else { "501" });
                for _ in 0..3 { let _ = grid(&mut w, vec![Event::PointerMoved(point)]); }
                let text = labels(&grid(&mut w, vec![Event::PointerMoved(point)]));
                let (wanted, other) = if right { ("副表说明", "主表说明") } else { ("主表说明", "副表说明") };
                assert!(text.iter().any(|(s, _)| s.contains(wanted)), "{wanted}, threaded={threaded}");
                assert!(!text.iter().any(|(s, _)| s.contains(other)));
                assert!(w.app.dialogs.note.note_edit.is_none());
                assert_eq!(w.app.undo.depth(), (0, 0));
            }
        }
    }

    #[test]
    fn compare_right_click_never_commits_a_draft_or_clears_primary_cells() {
        let env = TestEnv::new("compare-context-no-write");
        let _lang = Lang::chinese();
        for (paired, draft, formula) in [
            (false, false, false), (true, false, false),
            (true, false, true), (true, true, false), (true, true, true),
        ] {
            let mut w = compare_window(&env, paired);
            let original = formula.then_some("=2+3");
            w.app.wb.sheet_mut(0).set(1, 1, Cell {
                value: Value::Number(5.), formula: original.map(Into::into),
            });
            w.app.wb.sheet_mut(0).set(2, 2, number(7.));
            if paired { side_mut(&mut w).set(2, 2, number(9.)); }
            w.app.sel = (1, 1);
            w.app.sel_end = w.app.sel;
            w.settle();
            let out = w.frame(vec![]);
            let p = c3_at(&w, &out, paired, 1900., if paired { "9" } else { "7" });
            if draft {
                let _ = w.frame(vec![Event::Text("99".into())]);
                assert_eq!(w.app.editing.as_ref().unwrap().buf, "99");
            }
            w.click(p, PointerButton::Secondary);
            w.settle();
            let menu = w.app.interaction.ctx_menu.is_some();
            let clear = labels(&w.frame(vec![])).into_iter().rev()
                .find(|(s, p)| s == "清除内容" && p.y > w.app.interaction.last_pane.y);
            if !paired {
                assert!(menu && clear.is_some(), "primary grid control must be actionable");
                assert_eq!(w.app.sel, (2, 2));
            }
            if let Some((_, p)) = clear {
                w.click(p, PointerButton::Primary);
                w.settle();
            }
            let file = env.path(&format!("context-{paired}-{draft}-{formula}.xlsx"));
            xlsx::save_atomic(&file, &w.app.wb).unwrap();
            let saved = xlsx::load(&file).unwrap();
            for book in [&w.app.wb, &saved] {
                assert_eq!(book.sheet(0).value(1, 1), Value::Number(5.));
                assert_eq!(book.sheet(0).formula_of(1, 1), original);
                assert_eq!(book.sheet(0).value(2, 2), if paired { Value::Number(7.) } else { Value::Empty });
            }
            if paired {
                assert_eq!(w.app.sel, (1, 1));
                assert_eq!(side(&w).value(2, 2), Value::Number(9.));
                assert_eq!(w.app.undo.depth(), (0, 0));
                assert_eq!(w.app.editing.as_ref().map(|ed| ed.buf.as_str()), draft.then_some("99"));
                assert!(!menu, "a primary edit menu was created by the read-only pane");
            } else {
                assert_eq!(w.app.undo.depth(), (1, 0));
                assert!(w.app.apply_undo(false));
                assert_eq!(w.app.wb.sheet(0).value(2, 2), Value::Number(7.));
            }
        }
    }

    #[test]
    fn compare_keeps_paste_options_live_for_a_primary_transpose_and_both_undos() {
        let env = TestEnv::new("compare-paste-option");
        let _lang = Lang::chinese();
        for (paired, click) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut w = compare_window(&env, paired);
            w.app.sel = (1, 1);
            w.app.sel_end = w.app.sel;
            if paired { side_mut(&mut w).set(1, 1, number(987.)); }
            let _ = grid(&mut w, vec![]);
            w.app.apply_wps_paste_variant_rich(
                crate::wps_menus::PasteMode::Values, Some("123\t456".into()), None,
            );
            assert_eq!(w.app.undo.depth(), (1, 0));
            assert!(w.app.editor.last_paste.is_some());
            for _ in 0..3 {
                let _ = grid(&mut w, vec![]);
                assert!(w.app.editor.last_paste.is_some());
                assert_eq!(w.app.wb.sheet(0).value(1, 1), Value::Number(123.));
                assert_eq!(w.app.wb.sheet(0).value(1, 2), Value::Number(456.));
            }
            if click {
                for label in ["粘贴选项", "转置 (行列互换)"] {
                    for _ in 0..5 { let _ = grid(&mut w, vec![]); }
                    let pos = labels(&grid(&mut w, vec![])).into_iter().find(|(s, _)| s == label)
                        .unwrap_or_else(|| panic!("missing {label}, paired={paired}")).1;
                    let _ = grid(&mut w, vec![Event::PointerMoved(pos)]);
                    for pressed in [true, false] {
                        let _ = grid(&mut w, vec![Event::PointerButton {
                            pos, pressed, button: PointerButton::Primary, modifiers: Modifiers::NONE,
                        }]);
                    }
                }
            } else {
                w.app.reapply_last_paste(4);
            }
            let _ = grid(&mut w, vec![]);
            assert_eq!(w.app.undo.depth(), (2, 0));
            assert_eq!(w.app.wb.sheet(0).value(1, 1), Value::Number(123.));
            assert_eq!(w.app.wb.sheet(0).value(1, 2), Value::Empty);
            assert_eq!(w.app.wb.sheet(0).value(2, 1), Value::Number(456.));
            if paired { assert_eq!(side(&w).value(1, 1), Value::Number(987.)); }
            assert!(w.app.apply_undo(false));
            assert_eq!(w.app.wb.sheet(0).value(2, 1), Value::Empty);
            assert_eq!(w.app.wb.sheet(0).value(1, 2), Value::Number(456.));
            assert!(w.app.apply_undo(false));
            assert_eq!(w.app.wb.sheet(0).value(1, 1), Value::Empty);
            assert_eq!(w.app.wb.sheet(0).value(1, 2), Value::Empty);
            if paired { assert_eq!(side(&w).value(1, 1), Value::Number(987.)); }
        }
    }

    fn viewport_matches_primary(w: &Window) {
        let (sheet, first, last, _, _) = w.app.doc.calc.last_viewport.expect("primary viewport");
        let top = w.app.wb.sheet(0).rows.index_at(w.app.doc.view.scroll.y);
        assert_eq!(sheet, 0);
        assert!(last > first && top.abs_diff(first) <= 1,
            "primary start {top}, priority rows {first}..={last}");
    }

    fn scrolled_pair(env: &TestEnv) -> Window {
        let mut w = compare_window(env, true);
        w.app.wb.sheet_mut(0).set(499, 0, number(111.));
        side_mut(&mut w).set(499, 0, number(222.));
        w.app.doc.compare.compare_sync = false;
        w.app.doc.compare.compare.as_mut().unwrap().2.y = 2400.;
        for _ in 0..3 { let _ = grid(&mut w, vec![]); }
        assert_eq!(w.app.doc.view.scroll.y, 0.);
        assert_eq!(w.app.doc.compare.compare.as_ref().unwrap().2.y, 2400.);
        w
    }

    #[test]
    fn compare_off_does_not_reuse_a_primary_scroll_target_in_the_secondary_pane() {
        let env = TestEnv::new("compare-primary-animation");
        let _lang = Lang::chinese();
        let mut w = scrolled_pair(&env);
        // In cfg(test), wheel input takes the immediate path. Exercise the real
        // interpolation independently of the event that starts it in release.
        w.app.interaction.scroll_target = Some(egui::vec2(0., 450.));
        let mut prev = 0.;
        for _ in 0..3 {
            let _ = grid(&mut w, vec![]);
            let primary = w.app.doc.view.scroll.y;
            assert!(primary > prev && primary <= 450.);
            assert_eq!(w.app.doc.compare.compare.as_ref().unwrap().2.y, 2400.);
            viewport_matches_primary(&w);
            prev = primary;
        }
        w.app.doc.compare.compare_sync = true;
        let _ = grid(&mut w, vec![]);
        assert_eq!(w.app.doc.compare.compare.as_ref().unwrap().2.y, w.app.doc.view.scroll.y);
        viewport_matches_primary(&w);
    }

    #[test]
    fn compare_wheel_respects_the_hovered_pane_and_primary_recalc_viewport() {
        let env = TestEnv::new("compare-wheel");
        let _lang = Lang::chinese();
        let mut w = scrolled_pair(&env);
        for right in [false, true] {
            let p = egui::pos2(if right { 920. } else { 310. }, 300.);
            let _ = grid(&mut w, vec![Event::PointerMoved(p)]);
            let before = (w.app.doc.view.scroll.y, w.app.doc.compare.compare.as_ref().unwrap().2.y);
            let _ = grid(&mut w, vec![Event::PointerMoved(p), Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0., -50.),
                modifiers: Modifiers::NONE,
            }]);
            let after = (w.app.doc.view.scroll.y, w.app.doc.compare.compare.as_ref().unwrap().2.y);
            if right {
                assert_eq!(after.0, before.0);
                assert!(after.1 > before.1);
            } else {
                assert_eq!(after.1, before.1);
                assert!(after.0 > before.0);
            }
            viewport_matches_primary(&w);
        }
        w.app.doc.compare.compare_sync = true;
        let _ = grid(&mut w, vec![]);
        assert_eq!(w.app.doc.compare.compare.as_ref().unwrap().2.y, w.app.doc.view.scroll.y);
        viewport_matches_primary(&w);
    }

    fn two_tabs(env: &TestEnv, path: &Path, reused: bool, input: &str) -> (Window, [u64; 2]) {
        let mut closed = Workbook::new_blank();
        closed.sheet_mut(0).set(0, 0, number(21.));
        xlsx::save_atomic(path, &closed).unwrap();
        let mut w = window(env);
        let first = w.app.doc_uid;
        w.app.wb.sheet_mut(0).set(0, 0, number(2.));
        validate(w.app.wb.sheet_mut(0), (0, 0), false);
        w.app.open_in_new_tab(Default::default());
        let second = w.app.doc_uid;
        assert_ne!(first, second);
        if reused { w.app.wb = xlsx::load(path).unwrap(); }
        w.app.switch_tab(0);
        assert_eq!(w.app.doc_uid, first);
        w.app.workspace.recently_closed_tabs.push_back(path.to_owned());
        w.settle();
        let _ = w.frame(vec![Event::Text(input.into())]);
        assert_eq!(w.app.editing.as_ref().unwrap().buf, input);
        assert_eq!(w.app.undo.depth(), (0, 0));
        assert_eq!(tab_ids(&w), [first, second]);
        assert!(!w.app.app.backup_center.open);
        (w, [first, second])
    }

    fn tab_ids(w: &Window) -> Vec<u64> {
        (0..w.app.workspace.tabs.len()).map(|i| w.app.tab_uid(i).unwrap()).collect()
    }

    fn tab_menu(w: &mut Window, uid: u64) {
        let p = w.ctx.read_response(egui::Id::new(("wps_doctab", uid))).unwrap().rect.center();
        w.click(p, PointerButton::Secondary);
        w.settle();
        assert!(w.app.workspace.doc_tab_menu.is_some());
    }

    fn check_refused(w: &Window, order: [u64; 2], valid: &Path) {
        assert_eq!(tab_ids(w), order);
        assert_eq!((w.app.doc_uid, w.app.workspace.active_tab), (order[0], 0));
        assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(2.));
        assert_eq!(w.app.undo.depth(), (0, 0));
        let edit = w.app.editing.as_ref().expect("invalid draft retained");
        assert_eq!(edit.buf, "99");
        assert!(edit.dv_error.is_some());
        assert!(w.app.tasks.open_rx.is_none() && w.app.tasks.open_aux_rx.is_none());
        assert!(w.app.tasks.open_path.is_none() && w.app.workspace.dropped_workbooks.is_empty());
        assert!(w.app.workspace.pending_tab_switch.is_none());
        assert_eq!(w.app.workspace.recently_closed_tabs, vec![valid.to_owned()]);
        assert!(!w.app.app.backup_center.open);
    }

    fn check_committed_origin(w: &mut Window, first: u64) {
        w.app.switch_tab(0);
        assert_eq!(w.app.doc_uid, first);
        assert!(w.app.editing.is_none());
        assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(7.));
        assert_eq!(w.app.undo.depth(), (1, 0));
        assert!(w.app.apply_undo(false));
        assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(2.));
    }

    fn wait_for_open(w: &mut Window) {
        let started = Instant::now();
        while w.app.tasks.open_rx.is_some() || w.app.tasks.open_aux_rx.is_some() {
            assert!(started.elapsed() < Duration::from_secs(10), "{}", w.app.status);
            let _ = w.frame(vec![]);
            std::thread::sleep(Duration::from_millis(5));
        }
        w.settle();
    }

    #[test]
    fn tab_menu_moves_only_a_new_uid_and_consumes_only_a_successful_reopen() {
        let env = TestEnv::new("tab-menu-confirm-target");
        let _lang = Lang::chinese();
        for reopen in [false, true] {
            for input in ["7", "99"] {
                let file = env.path(&format!("closed-{reopen}-{input}.xlsx"));
                let (mut w, order) = two_tabs(&env, &file, false, input);
                let [first, second] = order;
                tab_menu(&mut w, first);
                w.click_label(if reopen { "重新打开关闭的标签页" } else { "新建空白标签页" });
                w.settle();
                assert!(w.app.workspace.doc_tab_menu.is_none());
                if input == "99" {
                    check_refused(&w, order, &file);
                    continue;
                }
                wait_for_open(&mut w);
                let new = w.app.doc_uid;
                assert!(!order.contains(&new));
                if reopen {
                    assert_eq!(tab_ids(&w), [first, second, new]);
                    assert_eq!(w.app.workspace.active_tab, 2);
                    assert!(w.app.workspace.recently_closed_tabs.is_empty());
                    assert_eq!(w.app.wb.path.as_deref(), Some(file.as_path()));
                    assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(21.));
                } else {
                    assert_eq!(tab_ids(&w), [first, new, second]);
                    assert_eq!(w.app.workspace.active_tab, 1);
                    assert_eq!(w.app.workspace.recently_closed_tabs, vec![file]);
                    assert!(w.app.wb.path.is_none());
                    assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Empty);
                }
                check_committed_origin(&mut w, first);
            }
        }
    }

    #[test]
    fn reopen_reports_the_actual_result_for_existing_and_fresh_targets() {
        let env = TestEnv::new("tab-reopen-dispatch");
        let _lang = Lang::chinese();
        for reused in [false, true] {
            for input in ["7", "99"] {
                let path = env.path(&format!("known-{reused}-{input}.xlsx"));
                let (mut w, order) = two_tabs(&env, &path, reused, input);
                if input == "7" {
                    w.app.workspace.recently_closed_tabs.push_back(env.path("missing.xlsx"));
                }
                assert_eq!(w.app.reopen_last_closed_tab(), input == "7");
                if input == "99" {
                    w.settle();
                    check_refused(&w, order, &path);
                    continue;
                }
                wait_for_open(&mut w);
                assert!(w.app.workspace.recently_closed_tabs.is_empty());
                if reused {
                    assert_eq!(tab_ids(&w), order);
                    assert_eq!(w.app.doc_uid, order[1]);
                } else {
                    assert_eq!(tab_ids(&w), [order[0], order[1], w.app.doc_uid]);
                    assert!(!order.contains(&w.app.doc_uid));
                }
                assert_eq!(w.app.wb.path.as_deref(), Some(path.as_path()));
                assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(21.));
                check_committed_origin(&mut w, order[0]);
            }
        }
    }

    #[test]
    fn backup_menu_requires_the_clicked_uid_to_be_active_after_validation() {
        let env = TestEnv::new("backup-menu-requires-activation");
        let _lang = Lang::chinese();
        for input in ["7", "99"] {
            let path = env.path(&format!("backup-{input}.xlsx"));
            let (mut w, order) = two_tabs(&env, &path, false, input);
            tab_menu(&mut w, order[1]);
            let parent = labels(&w.frame(vec![])).into_iter().rev()
                .find(|(s, _)| s == "共享与保护").expect("sharing submenu").1;
            for _ in 0..6 { let _ = w.frame(vec![Event::PointerMoved(parent)]); }
            assert_eq!(w.app.editing.as_ref().unwrap().buf, input);
            w.click_label("本地备份中心…");
            w.settle();
            assert!(w.app.workspace.doc_tab_menu.is_none());
            let start = Instant::now();
            while w.app.app.recovery_scan.is_pending() || w.app.app.backup_center.is_busy() {
                assert!(start.elapsed() < Duration::from_secs(10), "{}", w.app.status);
                let _ = w.frame(vec![]);
                std::thread::sleep(Duration::from_millis(5));
            }
            if input == "99" {
                check_refused(&w, order, &path);
            } else {
                assert_eq!(tab_ids(&w), order);
                assert_eq!((w.app.doc_uid, w.app.workspace.active_tab), (order[1], 1));
                assert!(w.app.app.backup_center.open);
                assert_eq!(w.app.app.backup_center.ui_state.active_tab,
                    crate::backup_center::types::BackupCenterTab::CurrentDoc);
                assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Empty);
                assert_eq!(w.app.workspace.recently_closed_tabs, vec![path]);
                w.app.app.backup_center.open = false;
                check_committed_origin(&mut w, order[0]);
            }
        }
    }

}

mod input_command_gestures {
    use super::*;
    use crate::i18n::{self, AppLang};
    use egui::{pos2, vec2, PointerButton::Primary};
    use sheetcore::textbox::{ShapeKind, TextBox};

    const CTRL: Modifiers = Modifiers {
        ctrl: true, command: true, mac_cmd: false, alt: false, shift: false,
    };

    struct UiSession(AppLang);
    impl UiSession {
        fn new() -> Self {
            let saved = Self(i18n::current_lang());
            i18n::set_current_lang(AppLang::ZhCn);
            crate::clipboard::clear_test_clipboard();
            crate::clipboard::set_test_clipboard("");
            saved
        }
    }
    impl Drop for UiSession {
        fn drop(&mut self) {
            crate::clipboard::clear_test_clipboard();
            i18n::set_current_lang(self.0);
        }
    }

    fn window(env: &TestEnv) -> Window {
        let mut w = Window::new(env);
        i18n::set_current_lang(AppLang::ZhCn);
        w.app.app.prefs.lang = AppLang::ZhCn as u8;
        crate::install_fonts(&w.ctx);
        w.app.app.my_name = "测试甲".into();
        w.app.app.prefs.user_name = "测试甲".into();
        w
    }

    fn key(key: Key, modifiers: Modifiers, pressed: bool) -> Event {
        Event::Key { key, physical_key: Some(key), pressed, repeat: false, modifiers }
    }

    fn press(w: &mut Window, k: Key, modifiers: Modifiers) {
        for down in [true, false] {
            let _ = w.frame(vec![key(k, modifiers, down)]);
        }
    }

    fn sized_frame(w: &mut Window, events: Vec<Event>, modifiers: Modifiers, size: egui::Vec2) {
        w.time += 0.04;
        let input = egui::RawInput {
            events, modifiers, time: Some(w.time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            ..Default::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        let _ = w.ctx.run(input, |ctx| eframe::App::update(&mut *w.app, ctx, &mut frame));
    }

    fn button(pos: Pos2, pressed: bool, modifiers: Modifiers) -> Event {
        Event::PointerButton { pos, button: Primary, pressed, modifiers }
    }

    fn load_fixture(w: &mut Window, path: &Path) {
        xlsx::save_atomic(path, &w.app.wb).unwrap();
        w.app.wb = xlsx::load(path).unwrap();
        w.settle();
        assert!(!w.app.wb.dirty);
        assert_eq!(w.app.undo.depth(), (0, 0));
    }

    fn add_picture(sh: &mut Sheet) {
        let mut data = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(16, 8, image::Rgba([80u8, 100, 90, 255]))
            .write_to(&mut data, image::ImageFormat::Png).unwrap();
        let bytes = data.into_inner();
        sh.pictures.push(sheetcore::pic::Picture {
            rect: (5, 2, 9, 5), part: sheetcore::pic_write::memory_part(&bytes, "png"),
            data: Some(std::sync::Arc::new(bytes)), ext: "png".into(), name: "图片一".into(),
            ..Default::default()
        });
        sh.pictures_dirty = true;
    }

    fn rectangle() -> TextBox {
        TextBox {
            id: 1, name: "Rect1".into(), kind: ShapeKind::Rect,
            fill: Some([95, 161, 193]), from: (2, 0, 4, 0), to: (6, 0, 12, 0),
            text: "原文".into(), ..Default::default()
        }
    }

    fn forty_two() -> Cell {
        Cell { value: Value::Number(42.), formula: Some("=6*7".into()) }
    }

    #[test]
    fn picture_keyboard_commands_never_mutate_the_previous_grid_selection() {
        let env = TestEnv::new("input-picture-target");
        let _session = UiSession::new();
        for mode in ["down", "right", "cut", "copy", "grid-down", "grid-right"] {
            crate::clipboard::clear_test_clipboard();
            crate::clipboard::set_test_clipboard("");
            let path = env.path(&format!("{mode}.xlsx"));
            let mut w = window(&env);
            let sh = w.app.wb.sheet_mut(0);
            sh.set(0, 1, number(8.));
            sh.set(1, 0, number(19.));
            sh.set(1, 1, forty_two());
            add_picture(sh);
            load_fixture(&mut w, &path);
            w.click(w.cell(1, 1), Primary);
            w.click(w.cell(6, 3), Primary);
            assert_eq!(w.app.interaction.selected_picture(), Some(0));
            assert_eq!(w.app.sel, (1, 1));
            if mode.starts_with("grid-") {
                w.click(w.cell(1, 1), Primary);
                assert_eq!(w.app.interaction.selected_picture(), None);
            }
            match mode {
                "down" | "grid-down" => press(&mut w, Key::D, CTRL),
                "right" | "grid-right" => press(&mut w, Key::R, CTRL),
                "cut" | "copy" => {
                    crate::clipboard::set_test_clipboard("before");
                    let _ = w.frame(vec![if mode == "cut" { Event::Cut } else { Event::Copy }]);
                    if mode == "cut" {
                        assert_eq!(crate::clipboard::read_text().as_deref(), Some("before"));
                        assert!(w.app.status.contains("不支持剪切"), "{}", w.app.status);
                    }
                    assert!(!w.app.clipboard.clip.as_ref().is_some_and(|clip| clip.cut));
                    assert_eq!(w.app.clipboard.pic_clip_obj.is_some(), mode == "copy");
                    w.click(w.cell(0, 3), Primary);
                    assert_eq!(w.app.sel, (0, 3));
                    let stamp = w.app.clipboard.clip_stamp.clone().unwrap_or_default();
                    crate::clipboard::set_test_clipboard(&stamp);
                    let _ = w.frame(vec![Event::Paste(stamp)]);
                }
                _ => unreachable!(),
            }
            w.settle();
            let changed = matches!(mode, "grid-down" | "grid-right" | "copy");
            assert_eq!(w.app.undo.depth(), (if changed { 1 } else { 0 }, 0), "{mode}");
            assert_eq!(w.app.wb.dirty, changed, "{mode}");
            let disk = if changed {
                w.ctrl_s_and_reopen(&path)
            } else {
                let dest = env.path(&format!("{mode}-out.xlsx"));
                xlsx::save_atomic(&dest, &w.app.wb).unwrap();
                xlsx::load(&dest).unwrap()
            };
            for book in [&w.app.wb, &disk] {
                let sh = book.sheet(0);
                let expected = match mode { "grid-down" => 8., "grid-right" => 19., _ => 42. };
                assert_eq!(sh.value(1, 1), Value::Number(expected), "{mode}");
                assert_eq!(sh.formula_of(1, 1), (!mode.starts_with("grid-")).then_some("=6*7"));
                assert_eq!(sh.value(0, 3), Value::Empty, "{mode}");
                assert_eq!(sh.formula_of(0, 3), None);
                assert_eq!(sh.pictures.len(), if mode == "copy" { 2 } else { 1 });
                if mode == "copy" {
                    assert!(sh.pictures.iter().any(|pic| (pic.rect.0, pic.rect.1) == (0, 3)));
                }
            }
        }
    }

    #[test]
    fn mixed_object_commands_reject_cell_fallback_and_keep_group_delete() {
        use crate::app_state::CanvasFocus;
        let env = TestEnv::new("mixed-object-input");
        let _session = UiSession::new();
        let mut w = window(&env);
        let sh = w.app.wb.sheet_mut(0);
        sh.set(0, 1, number(8.));
        sh.set(1, 0, number(19.));
        sh.set(1, 1, forty_two());
        add_picture(sh);
        sh.textboxes.push(rectangle());
        sh.textboxes_dirty = true;
        load_fixture(&mut w, &env.path("mixed-object-input.xlsx"));
        w.click(w.cell(1, 1), Primary);
        w.app.set_canvas_focus(CanvasFocus::from_objects(vec![], vec![0], vec![0]));
        crate::clipboard::set_test_clipboard("keep");
        for k in [Key::D, Key::R] {
            press(&mut w, k, CTRL);
            assert!(w.app.canvas_focus().objects().is_some());
        }
        for action in ["Cut", "Copy", "FillDown", "FillRight"] {
            w.app.ribbon_action(action, &w.ctx);
            assert!(w.app.canvas_focus().objects().is_some());
            assert_eq!(w.app.wb.sheet(0).formula_of(1, 1), Some("=6*7"));
            assert_eq!(w.app.undo.depth(), (0, 0));
            assert_eq!(crate::clipboard::read_text().as_deref(), Some("keep"));
        }
        press(&mut w, Key::Delete, Modifiers::NONE);
        assert!(w.app.wb.sheet(0).pictures.is_empty());
        assert!(w.app.wb.sheet(0).textboxes.is_empty());
        assert_eq!(w.app.undo.depth(), (1, 0));
        assert!(w.app.apply_undo(false));
        assert_eq!(w.app.wb.sheet(0).pictures.len(), 1);
        assert_eq!(w.app.wb.sheet(0).textboxes.len(), 1);
        assert_eq!(w.app.wb.sheet(0).value(1, 1), Value::Number(42.));
    }

    #[test]
    fn shape_ignores_same_frame_text_and_ime_before_enter_across_ctrl_save() {
        let env = TestEnv::new("shape-reject-typed-cell");
        let _session = UiSession::new();
        for ime in [false, true] {
            let path = env.path(&format!("typed-{ime}.xlsx"));
            let mut w = window(&env);
            let sh = w.app.wb.sheet_mut(0);
            sh.set(0, 0, forty_two());
            sh.textboxes.push(rectangle());
            sh.textboxes_dirty = true;
            load_fixture(&mut w, &path);
            w.click(w.cell(1, 1), Primary);
            let _ = w.frame(vec![Event::Text("71".into())]);
            press(&mut w, Key::Enter, Modifiers::NONE);
            assert_eq!(w.app.wb.sheet(0).value(1, 1), Value::Number(71.));
            w.click(w.cell(0, 0), Primary);
            w.click(w.cell(7, 4), Primary);
            assert_eq!(w.app.interaction.selected_shape(), Some(0));
            assert_eq!(w.app.sel, (0, 0));
            if ime {
                let _ = w.frame(vec![Event::Ime(egui::ImeEvent::Preedit("ni".into()))]);
                assert!(w.app.editing.is_none());
            }
            let typed = if ime {
                Event::Ime(egui::ImeEvent::Commit("你".into()))
            } else {
                Event::Text("q".into())
            };
            let _ = w.frame(vec![typed, key(Key::Enter, Modifiers::NONE, true)]);
            let _ = w.frame(vec![key(Key::Enter, Modifiers::NONE, false)]);
            w.settle();
            assert!(w.app.editing.is_none() && w.app.interaction.tb_inline_edit.is_none());
            assert_eq!(w.app.undo.depth(), (1, 0));
            let disk = w.ctrl_s_and_reopen(&path);
            assert_eq!(disk.sheet(0).value(0, 0), Value::Number(42.));
            assert_eq!(disk.sheet(0).formula_of(0, 0), Some("=6*7"));
            assert_eq!(disk.sheet(0).value(1, 1), Value::Number(71.));
            assert_eq!(disk.sheet(0).textboxes[0].text, "原文");
        }
    }

    #[test]
    fn shape_text_and_f2_have_no_fallback_to_the_active_formula() {
        let env = TestEnv::new("input-shape-target");
        let _session = UiSession::new();
        for mode in ["shape", "f2", "grid"] {
            let path = env.path(&format!("{mode}.xlsx"));
            let mut w = window(&env);
            let sh = w.app.wb.sheet_mut(0);
            sh.set(0, 0, forty_two());
            sh.textboxes.push(rectangle());
            sh.textboxes_dirty = true;
            load_fixture(&mut w, &path);
            w.click(w.cell(7, 4), Primary);
            w.settle();
            assert_eq!(w.app.interaction.selected_shape(), Some(0));
            assert_eq!(w.app.sel, (0, 0));
            match mode {
                "grid" => {
                    w.click(w.cell(0, 1), Primary);
                    assert_eq!(w.app.interaction.selected_shape(), None);
                }
                "f2" => {
                    press(&mut w, Key::F2, Modifiers::NONE);
                    w.settle();
                    assert!(w.app.interaction.tb_inline_edit.is_some());
                }
                _ => {}
            }
            let _ = w.frame(vec![key(Key::Q, Modifiers::NONE, true), Event::Text("q".into())]);
            let _ = w.frame(vec![key(Key::Q, Modifiers::NONE, false)]);
            assert_eq!(w.app.editing.is_some(), mode == "grid", "{mode}");
            if mode == "f2" {
                assert_eq!(w.app.interaction.tb_inline_edit.as_ref().unwrap().1, "原文q");
            }
            press(&mut w, Key::Enter, if mode == "f2" { CTRL } else { Modifiers::NONE });
            w.settle();
            let disk = if mode == "shape" {
                assert!(!w.app.wb.dirty);
                assert_eq!(w.app.undo.depth(), (0, 0));
                let out = env.path("shape-out.xlsx");
                xlsx::save_atomic(&out, &w.app.wb).unwrap();
                xlsx::load(&out).unwrap()
            } else {
                assert_eq!(w.app.undo.depth(), (1, 0));
                w.ctrl_s_and_reopen(&path)
            };
            for book in [&w.app.wb, &disk] {
                let sh = book.sheet(0);
                assert_eq!(sh.value(0, 0), Value::Number(42.));
                assert_eq!(sh.formula_of(0, 0), Some("=6*7"));
                assert_eq!(sh.value(0, 1), if mode == "grid" { Value::Text("q".into()) } else { Value::Empty });
                assert_eq!(sh.textboxes[0].text, if mode == "f2" { "原文q" } else { "原文" });
            }
        }
    }

    #[test]
    fn move_sheet_escape_dismisses_only_the_topmost_combo() {
        let env = TestEnv::new("input-move-popup");
        let _session = UiSession::new();
        let mut w = window(&env);
        w.settle();
        let before = w.app.wb.sheets.len();
        w.app.ctx_menu_run(crate::CtxAct::MoveSheet, 0, &w.ctx);
        let target = format!("当前工作簿 ({})", w.app.wb.title());
        w.click_label("建立副本");
        assert!(w.app.dialogs.cell_sheet.sheet_move_dlg.as_ref().unwrap().copy);
        w.click_label(&target);
        let _ = w.frame(vec![]);
        assert!(w.ctx.memory(|m| m.any_popup_open()));
        press(&mut w, Key::Escape, Modifiers::NONE);
        assert!(!w.ctx.memory(|m| m.any_popup_open()));
        assert!(w.app.dialogs.cell_sheet.sheet_move_dlg.as_ref().unwrap().copy);
        press(&mut w, Key::Escape, Modifiers::NONE);
        w.settle();
        assert!(w.app.dialogs.cell_sheet.sheet_move_dlg.is_none());
        assert_eq!(w.app.wb.sheets.len(), before);
        assert_eq!(w.app.undo.depth(), (0, 0));
        assert!(!w.app.wb.dirty);
    }

    #[test]
    fn escape_in_palette_or_options_does_not_cancel_pending_f9() {
        use std::sync::atomic::Ordering::Relaxed;
        let env = TestEnv::new("input-escape-f9");
        let _session = UiSession::new();
        for layer in ["palette", "options", "grid"] {
            let mut w = window(&env);
            let sh = w.app.wb.sheet_mut(0);
            for r in 0..24_000 {
                sh.set(r, 0, Cell {
                    value: Value::Number(0.),
                    formula: Some("=SUMPRODUCT($B$1:$B$100,$C$1:$C$100)+ROW()".into()),
                });
            }
            for r in 0..100 {
                sh.set(r, 1, number(0.5));
                sh.set(r, 2, number(2.));
            }
            w.settle();
            let _ = w.frame(vec![key(Key::F9, Modifiers::NONE, true)]);
            let flag = w.app.tasks.recalc_cancel.clone().expect("F9 must start a real task");
            // Only postpone adoption. The real calculation, cancellation and receipt handling run unchanged.
            let (tx, rx) = std::sync::mpsc::channel();
            let original = w.app.tasks.open_rx.replace(rx).unwrap();
            let ready = original.recv_timeout(Duration::from_secs(60)).unwrap();
            let crate::OpenMsg::RecalcedWb(book, ..) = &ready else { panic!("F9 did not complete") };
            assert_eq!(book.sheet(0).value(0, 0), Value::Number(101.));
            assert_eq!(book.sheet(0).value(23_999, 0), Value::Number(24_100.));
            let _ = w.frame(vec![key(Key::F9, Modifiers::NONE, false)]);
            if layer != "grid" {
                press(&mut w, Key::Q, CTRL);
                w.settle();
                assert!(w.app.chrome.palette_open);
                if layer == "options" {
                    let _ = w.frame(vec![Event::Text("迭代计算设置".into())]);
                    press(&mut w, Key::Enter, Modifiers::NONE);
                    w.settle();
                }
            }
            assert_eq!(w.app.chrome.palette_open, layer == "palette");
            assert_eq!(w.app.dialogs.collab_chart_app.options_dlg_open, layer == "options");
            assert!(w.app.tasks.busy && !flag.load(Relaxed));
            assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(0.));
            press(&mut w, Key::Escape, Modifiers::NONE);
            assert!(!w.app.chrome.palette_open);
            assert!(!w.app.dialogs.collab_chart_app.options_dlg_open);
            assert_eq!(flag.load(Relaxed), layer == "grid", "{layer}");
            if layer != "grid" {
                assert!(w.app.tasks.busy);
                assert!(tx.send(ready).is_ok());
            }
            drop(tx);
            w.settle();
            assert!(!w.app.tasks.busy && w.app.tasks.recalc_cancel.is_none());
            for (row, value) in [(0, 101.), (23_999, 24_100.)] {
                let expected = if layer == "grid" { 0. } else { value };
                assert_eq!(w.app.wb.sheet(0).value(row, 0), Value::Number(expected), "{layer}");
            }
            assert_eq!(w.app.undo.depth(), (0, 0));
        }
    }

    #[test]
    fn escape_while_composing_preserves_filter_and_flash_fill_drafts() {
        use egui::ImeEvent;
        use sheetcore::sort_filter::{CmpOp, Filter};
        let env = TestEnv::new("input-escape-compose");
        let _session = UiSession::new();
        for flash in [false, true] {
            for variant in ["none", "preedit", "esc-only", "commit", "clear", "fresh"] {
                let mut w = window(&env);
                w.settle();
                if flash {
                    w.app.sel = (1, 1);
                    w.app.sel_end = (5, 1);
                    w.app.ribbon_action("FlashFill", &w.ctx);
                } else {
                    let sh = w.app.wb.sheet_mut(0);
                    sh.set(0, 0, Cell { value: Value::Text("总量".into()), formula: None });
                    sh.set(1, 0, number(1.));
                    sh.set(2, 0, number(20.));
                    sh.filter = Some(Filter::new(0, 0, 2, 0));
                    let mut popup = crate::FilterPopup::open_for_range(
                        w.app.wb.sheet(0), &w.app.wb.styles, w.app.wb.date_system,
                        w.app.doc_gen, (0, 0, 2, 0), 0, pos2(50., 300.), None,
                    ).unwrap();
                    popup.focus_search = false;
                    popup.crit_dlg = Some((CmpOp::Eq, String::new(), String::new()));
                    w.app.dialogs.data.filter_popup = Some(popup);
                }
                let draft = |w: &Window| {
                    if flash {
                        w.app.dialogs.data.ff_dlg.as_ref().map(|d| d.range.clone())
                    } else {
                        w.app.dialogs.data.filter_popup.as_ref()
                            .and_then(|p| p.crit_dlg.as_ref()).map(|d| d.1.clone())
                    }
                };
                for _ in 0..8 { let _ = w.frame(vec![]); }
                assert!(w.ctx.memory(|m| m.focused().is_some()));
                let _ = w.frame(vec![Event::Text("2".into())]);
                let committed = if flash { "B2:B62" } else { "2" };
                assert_eq!(draft(&w).as_deref(), Some(committed));
                if variant != "none" {
                    let first = || vec![Event::Ime(ImeEvent::Enabled), Event::Ime(ImeEvent::Preedit("w".into()))];
                    if variant != "fresh" {
                        let _ = w.frame(first());
                        assert_eq!(draft(&w), Some(format!("{committed}w")));
                    }
                    let mut input = match variant {
                        "fresh" => first(),
                        "preedit" => vec![Event::Ime(ImeEvent::Preedit("wu".into()))],
                        "esc-only" => vec![],
                        "clear" => vec![Event::Ime(ImeEvent::Preedit(String::new())), Event::Ime(ImeEvent::Disabled)],
                        _ => vec![Event::Ime(ImeEvent::Commit("五".into()))],
                    };
                    input.push(key(Key::Escape, Modifiers::NONE, true));
                    let _ = w.frame(input);
                    assert!(draft(&w).is_some(), "{variant} flash={flash}");
                    let mut end = vec![key(Key::Escape, Modifiers::NONE, false)];
                    if matches!(variant, "preedit" | "esc-only" | "fresh") {
                        end.push(Event::Ime(ImeEvent::Preedit(String::new())));
                    }
                    end.push(Event::Ime(ImeEvent::Disabled));
                    let _ = w.frame(end);
                    w.settle();
                    let suffix = if variant == "commit" { "五" } else { "" };
                    assert_eq!(draft(&w), Some(format!("{committed}{suffix}")), "{variant} flash={flash}");
                }
                press(&mut w, Key::Escape, Modifiers::NONE);
                assert!(draft(&w).is_none());
                if !flash {
                    assert!(w.app.dialogs.data.filter_popup.is_some());
                    assert_eq!(w.app.wb.sheet(0).value(2, 0), Value::Number(20.));
                }
                assert!(!w.app.wb.dirty);
                assert_eq!(w.app.undo.depth(), (0, 0));
            }
        }
    }

    #[test]
    fn page_setup_enter_never_reaches_the_parent_print_command() {
        let env = TestEnv::new("input-page-setup");
        let _session = UiSession::new();
        for (width, child, k) in [
            (1640., false, Key::Enter), (1640., true, Key::Enter),
            (1640., true, Key::Escape), (1280., true, Key::Enter),
        ] {
            let mut w = window(&env);
            w.app.print_studio.preview_test_print_calls = Some(0);
            w.app.print_studio.printers_requested = true;
            w.app.wb.sheet_mut(0).set(0, 0, number(811.));
            w.app.dialogs.page_setup.print_preview = true;
            let draw = |w: &mut Window, events| sized_frame(w, events, Modifiers::NONE, vec2(width, 1050.));
            for _ in 0..9 { draw(&mut w, vec![]); }
            if child {
                let (btn, clip) = w.app.print_studio.last_page_setup_btn_rect.unwrap();
                let pos = btn.center();
                assert!(clip.contains(pos), "{width}");
                draw(&mut w, vec![Event::PointerMoved(pos)]);
                for pressed in [true, false] {
                    draw(&mut w, vec![Event::PointerMoved(pos), button(pos, pressed, Modifiers::NONE)]);
                }
            }
            for _ in 0..10 { draw(&mut w, vec![]); }
            assert!(w.app.dialogs.page_setup.print_preview);
            assert_eq!(w.app.dialogs.page_setup.page_setup_open, child);
            assert!(!w.ctx.memory(|m| m.focused().is_some()));
            assert_eq!(w.app.print_studio.preview_test_print_calls, Some(0));
            draw(&mut w, vec![key(k, Modifiers::NONE, true)]);
            assert_eq!(w.app.print_studio.preview_test_print_calls, Some(usize::from(!child)));
            draw(&mut w, vec![key(k, Modifiers::NONE, false)]);
            for _ in 0..3 { draw(&mut w, vec![]); }
            assert!(!w.app.dialogs.page_setup.page_setup_open);
            assert!(w.app.dialogs.page_setup.print_preview);
            assert_eq!(w.app.print_studio.preview_test_print_calls, Some(usize::from(!child)));
            assert!(!w.app.app.outputs.is_printing());
        }
    }

    #[test]
    fn new_workbook_shortcut_obeys_options_and_palette_in_home_and_grid() {
        let env = TestEnv::new("input-home-new");
        let _session = UiSession::new();
        for layer in ["startup-options", "grid-options", "grid-palette"] {
            let mut w = window(&env);
            let cold = layer == "startup-options";
            let palette = layer == "grid-palette";
            w.app.workspace.show_start = cold;
            w.app.workspace.has_open_workbook = !cold;
            if !cold {
                w.app.wb.sheet_mut(0).set(0, 0, number(527.));
            }
            w.settle();
            if palette {
                press(&mut w, Key::Q, CTRL);
            } else {
                w.app.dialogs.collab_chart_app.options_dlg_open = true;
            }
            w.settle();
            let uid = w.app.doc_uid;
            let tabs = w.app.workspace.tabs.len();
            assert_eq!(w.app.chrome.palette_open, palette);
            assert_eq!(w.app.dialogs.collab_chart_app.options_dlg_open, !palette);
            press(&mut w, Key::N, CTRL);
            w.settle();
            assert_eq!(w.app.doc_uid, uid, "{layer}");
            assert_eq!(w.app.workspace.tabs.len(), tabs);
            assert_eq!(w.app.workspace.show_start, cold);
            assert_eq!(w.app.workspace.has_open_workbook, !cold);
            assert_eq!(w.app.chrome.palette_open, palette);
            assert_eq!(w.app.dialogs.collab_chart_app.options_dlg_open, !palette);
            assert_eq!(w.app.undo.depth(), (0, 0));
            if !cold { assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(527.)); }
            press(&mut w, Key::Escape, Modifiers::NONE);
            w.settle();
            assert!(!w.app.chrome.palette_open && !w.app.dialogs.collab_chart_app.options_dlg_open);
            press(&mut w, Key::N, CTRL);
            w.settle();
            assert_ne!(w.app.doc_uid, uid, "{layer}");
            assert!(w.app.workspace.has_open_workbook && !w.app.workspace.show_start);
            assert_eq!(w.app.workspace.tabs.len(), if cold { 1 } else { tabs + 1 });
            assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Empty);
        }
    }

    #[test]
    fn command_search_may_not_clear_a_workbook_behind_home() {
        let env = TestEnv::new("input-home-clear");
        let _session = UiSession::new();
        for (layer, shortcut) in [
            ("home", CTRL), ("home-alt", Modifiers::ALT), ("grid", CTRL), ("cold", CTRL),
        ] {
            let path = env.path(&format!("{layer}.xlsx"));
            let mut w = window(&env);
            if layer == "cold" {
                w.app.workspace.show_start = true;
                w.app.workspace.has_open_workbook = false;
                w.settle();
            } else {
                w.app.wb.sheet_mut(0).set(0, 0, number(527.));
                load_fixture(&mut w, &path);
                if layer.starts_with("home") {
                    w.app.app.backstage = true;
                    w.app.app.backstage_page = 0;
                    w.click_label("主页");
                    w.settle();
                    assert!(w.app.workspace.show_start && w.app.workspace.has_open_workbook);
                    assert!(!w.app.app.backstage);
                }
            }
            let uid = w.app.doc_uid;
            if w.app.workspace.show_start {
                let entries = crate::palette::entries(&w.app);
                assert!(entries.iter().any(|entry| entry.action == "ClearValues"));
                assert!(!w.app.run_palette_ribbon_action("ClearValues", &entries, &w.ctx));
                assert!(w.app.palette_action_allowed("NewTab"));
            }
            press(&mut w, Key::Q, shortcut);
            w.settle();
            if w.app.chrome.palette_open {
                let _ = w.frame(vec![Event::Text("清除内容".into())]);
                assert_eq!(w.app.chrome.palette_q, "清除内容");
                press(&mut w, Key::Enter, Modifiers::NONE);
                w.settle();
            } else {
                assert_ne!(layer, "grid", "grid command search must remain available");
            }
            assert_eq!(w.app.doc_uid, uid);
            if layer == "grid" {
                assert_eq!(w.app.undo.depth(), (1, 0));
                assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Empty);
                let disk = w.ctrl_s_and_reopen(&path);
                assert_eq!(disk.sheet(0).value(0, 0), Value::Empty);
                press(&mut w, Key::Z, CTRL);
                assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(527.));
            } else {
                assert!(w.app.workspace.show_start);
                assert_eq!(w.app.workspace.has_open_workbook, layer != "cold");
                assert_eq!(w.app.undo.depth(), (0, 0));
                assert!(!w.app.wb.dirty);
                if layer != "cold" {
                    assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(527.));
                    let out = env.path(&format!("{layer}-out.xlsx"));
                    xlsx::save_atomic(&out, &w.app.wb).unwrap();
                    assert_eq!(xlsx::load(&out).unwrap().sheet(0).value(0, 0), Value::Number(527.));
                }
            }
        }
    }

    #[test]
    fn ctrl_wheel_zooms_only_when_the_grid_can_receive_input() {
        let env = TestEnv::new("input-grid-zoom");
        let _session = UiSession::new();
        for layer in ["grid", "home", "options", "backstage"] {
            let mut w = window(&env);
            w.app.workspace.show_start = layer == "home";
            w.app.app.backstage = layer == "backstage";
            w.app.dialogs.collab_chart_app.options_dlg_open = layer == "options";
            let size = vec2(1280., 760.);
            for _ in 0..5 { sized_frame(&mut w, vec![], Modifiers::NONE, size); }
            assert_eq!(w.app.workspace.show_start, layer == "home");
            assert_eq!(w.app.app.backstage, layer == "backstage");
            assert_eq!(w.app.dialogs.collab_chart_app.options_dlg_open, layer == "options");
            assert_eq!(w.app.doc.view.zoom, 1.);
            sized_frame(&mut w, vec![
                Event::PointerMoved(pos2(630., 450.)),
                Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: vec2(0., 100.), modifiers: CTRL },
            ], CTRL, size);
            let expected = if layer == "grid" { 1.15 } else { 1. };
            assert!((w.app.doc.view.zoom - expected).abs() < 0.0001, "{layer}");
            sized_frame(&mut w, vec![], Modifiers::NONE, size);
            assert!((w.app.doc.view.zoom - expected).abs() < 0.0001, "{layer} after release");
            assert_eq!(w.app.undo.depth(), (0, 0));
            assert!(!w.app.wb.dirty);
        }
    }

    #[test]
    fn same_editor_status_survives_parking_until_changed_or_released() {
        use crate::{HostHeartbeatShared, host_lease::LeaseClock, report_office_editor, session_lock};
        use sheetcore::write_guard::GuardState;
        use std::sync::{Arc, Condvar, Mutex};
        let env = TestEnv::new("input-park-editor-status");
        let _session = UiSession::new();
        let mut w = window(&env);
        let uid = w.app.doc_uid;
        let shared = Arc::new((Mutex::new(HostHeartbeatShared {
            stopped: false, wake_now: false, user_name: String::new(), wake_ctx: None,
            conflict_winner: None, fw_blocked_update: None, office_editor_update: None,
            lock_publish_error_update: None, lease_lost: None,
            lease: LeaseClock::new(Duration::from_secs(session_lock::STALE_SECS), Duration::ZERO),
            renewed_at: Instant::now(), on_network_share: true,
        }), Condvar::new()));
        // Feed only display updates. No heartbeat thread, file lock or external application.
        let mut last = None;
        let mut report = |w: &mut Window, name: Option<&str>| {
            let state = name.map_or(GuardState::Held, |name| GuardState::Blocked { office: Some(name.into()) });
            report_office_editor(&shared, &mut last, state);
            if let Some(editor) = shared.0.lock().unwrap().office_editor_update.take() {
                w.app.doc.collab.office_editor = editor;
            }
        };
        report(&mut w, Some("甲"));
        assert_eq!(w.app.doc.collab.office_editor.as_deref(), Some("甲"));
        w.app.new_document();
        assert_ne!(w.app.doc_uid, uid);
        assert!(w.app.doc.collab.office_editor.is_none());
        w.app.switch_tab(0);
        assert_eq!(w.app.doc_uid, uid);
        report(&mut w, Some("甲"));
        assert_eq!(w.app.doc.collab.office_editor.as_deref(), Some("甲"));
        report(&mut w, Some("乙"));
        assert_eq!(w.app.doc.collab.office_editor.as_deref(), Some("乙"));
        report(&mut w, None);
        assert!(w.app.doc.collab.office_editor.is_none());
        w.app.switch_tab(1);
        w.app.switch_tab(0);
        assert_eq!(w.app.doc_uid, uid);
        assert!(w.app.doc.collab.office_editor.is_none());
        report(&mut w, Some("乙"));
        assert_eq!(w.app.doc.collab.office_editor.as_deref(), Some("乙"));
        // Dismissing the banner is distinct from parking its document.
        w.app.doc.collab.office_editor = None;
        w.app.switch_tab(1);
        w.app.switch_tab(0);
        report(&mut w, Some("乙"));
        assert!(w.app.doc.collab.office_editor.is_none());
        report(&mut w, Some("丙"));
        assert_eq!(w.app.doc.collab.office_editor.as_deref(), Some("丙"));
    }

    fn seed_conflict(w: &mut Window, text: &str) {
        use crate::cell_shift::{CancelledDraftValue, CancelledOfflineDraft};
        w.app.push_cancelled_offline_draft(CancelledOfflineDraft {
            room_id: "demo".into(),
            coord_epoch: crate::net::CoordEpoch { struct_rev: 1, shift_seq: 2 },
            sheet: 0, sheet_name: "Sheet1".into(), row: 8, col: 1,
            value: CancelledDraftValue::Value { raw: sheetcore::sync::ValueWire::Text(text.into()), formula: None },
            style_changed: false, merge_rect: None, merge_on: None, reason: "工作表坐标已改变".into(),
        });
    }

    #[test]
    fn parked_conflicts_pause_tab_batch_and_window_exit_until_copied_or_cleared() {
        let env = TestEnv::new("close-conflicts-parked");
        let _session = UiSession::new();
        for route in ["background", "batch", "window", "resume"] {
            let mut w = window(&env);
            w.app.new_document();
            let owner = w.app.doc_uid;
            seed_conflict(&mut w, "77");
            w.app.new_document();
            assert_eq!(w.app.workspace.tabs.len(), 3);
            assert!(w.app.export_cancelled_offline_drafts_tsv().is_empty());
            w.settle();
            match route {
                "background" => w.app.request_close_tab(1),
                "batch" => w.app.request_close_tabs_batch(crate::doc_io::tabs::BatchCloseKind::All),
                "window" => {
                    w.time += 0.04;
                    let mut input = egui::RawInput {
                        time: Some(w.time),
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1900., 980.))),
                        ..Default::default()
                    };
                    let root = egui::ViewportId::ROOT;
                    input.viewports.get_mut(&root).unwrap().events.push(egui::ViewportEvent::Close);
                    let mut frame = eframe::Frame::_new_kittest();
                    let out = w.ctx.run(input, |ctx| eframe::App::update(&mut *w.app, ctx, &mut frame));
                    let commands = &out.viewport_output[&root].commands;
                    assert!(commands.contains(&egui::ViewportCommand::CancelClose));
                    assert!(!commands.contains(&egui::ViewportCommand::Close));
                }
                _ => {
                    w.app.workspace.save_all_before_exit = true;
                    let _ = w.frame(vec![]);
                }
            }
            w.settle();
            assert_eq!(w.app.doc_uid, owner, "{route}");
            assert_eq!(w.app.workspace.tab_close_confirm, Some(owner));
            assert_eq!(w.app.workspace.tabs.len(), 3);
            assert!(w.app.workspace.batch_close_queue.is_empty());
            assert!(!w.app.workspace.save_all_before_exit);
            assert_eq!(w.app.wb.sheet(0).value(8, 1), Value::Empty);
            assert_eq!(w.app.undo.depth(), (0, 0));

            w.click_label("返回工作簿");
            w.settle();
            assert_eq!(w.app.workspace.tab_close_confirm, None);
            assert!(w.app.export_cancelled_offline_drafts_tsv().contains("77"));
            press(&mut w, Key::W, CTRL);
            assert_eq!(w.app.workspace.tab_close_confirm, Some(owner));
            if matches!(route, "background" | "window") {
                crate::clipboard::set_test_clipboard("keep");
                crate::cell_shift::FAIL_NEXT_DRAFT_COPY.with(|f| f.set(true));
                w.click_label("复制并返回");
                w.settle();
                assert_eq!(w.app.workspace.tab_close_confirm, Some(owner));
                assert_eq!(crate::clipboard::read_text().as_deref(), Some("keep"));
                w.click_label("复制并返回");
                w.settle();
                let tsv = crate::clipboard::read_text().unwrap();
                assert!(tsv.contains("77"));
                assert_eq!(w.app.export_cancelled_offline_drafts_tsv(), tsv);
            } else {
                w.click_label("清空草稿…");
                seed_conflict(&mut w, "88");
                w.click_label("清空草稿…");
                assert!(w.app.export_cancelled_offline_drafts_tsv().contains("88"));
                w.click_label("确认清空");
                w.settle();
                assert!(w.app.export_cancelled_offline_drafts_tsv().is_empty());
            }
            assert_eq!(w.app.workspace.tab_close_confirm, None);
            assert_eq!(w.app.workspace.tabs.len(), 3);
            press(&mut w, Key::W, CTRL);
            w.settle();
            assert_eq!(w.app.workspace.tabs.len(), 2);
            assert_ne!(w.app.doc_uid, owner);
            assert!(w.app.export_cancelled_offline_drafts_tsv().is_empty());
        }
    }

    #[test]
    fn updates_to_copied_conflicts_require_a_new_copy_before_save_choice() {
        let env = TestEnv::new("close-conflicts-dirty");
        let _session = UiSession::new();
        let mut w = window(&env);
        w.settle();
        let owner = w.app.doc_uid;
        let _ = w.frame(vec![Event::Text("11".into())]);
        press(&mut w, Key::Enter, Modifiers::NONE);
        assert!(w.app.wb.dirty);
        seed_conflict(&mut w, "alpha");
        assert!(w.app.copy_cancelled_offline_drafts_to_clipboard());
        press(&mut w, Key::W, CTRL);
        w.settle();
        assert_eq!(w.app.workspace.tab_close_confirm, Some(owner));
        seed_conflict(&mut w, "beta");
        w.click_label("复制并返回");
        w.settle();
        let tsv = crate::clipboard::read_text().unwrap();
        assert!(tsv.contains("beta") && !tsv.contains("alpha"));
        assert_eq!(w.app.workspace.tab_close_confirm, None);
        assert_eq!(w.app.wb.sheet(0).value(0, 0), Value::Number(11.));
        assert_eq!(w.app.undo.depth(), (1, 0));
        press(&mut w, Key::W, CTRL);
        w.click_label("取消");
        w.settle();
        assert_eq!(w.app.doc_uid, owner);
        assert!(w.app.wb.dirty);
        assert_eq!(w.app.workspace.tab_close_confirm, None);
    }

    #[test]
    fn fill_release_replaces_shrink_preview_with_the_last_valid_extent() {
        let env = TestEnv::new("input-fill-tail");
        let _session = UiSession::new();
        for mode in ["joined", "split", "shrink", "hover-after-up"] {
            let path = env.path(&format!("{mode}.xlsx"));
            let mut w = window(&env);
            for r in 0..6 { w.app.wb.sheet_mut(0).set(r, 0, number(f64::from(r + 1))); }
            load_fixture(&mut w, &path);
            w.app.sel = (0, 0);
            w.app.sel_end = (5, 0);
            w.settle();
            let h = w.app.interaction.last_grid_hit.as_ref().unwrap();
            let sh = w.app.wb.sheet(0);
            let handle = h.rect.min + h.header + vec2(sh.cols.pos(1) - 1., sh.rows.pos(6) - 1.);
            let shrink = pos2(handle.x - 3., w.cell(2, 0).y);
            let end = if mode == "shrink" { shrink } else { pos2(handle.x - 3., w.cell(8, 0).y) };
            w.pointer(handle, Primary, None);
            w.pointer(handle, Primary, Some(true));
            w.pointer(shrink, Primary, None);
            assert_eq!(w.app.interaction.fill_drag, Some((0, 2, 0)));
            assert_eq!(w.app.undo.depth(), (0, 0));
            if mode == "split" { w.pointer(end, Primary, None); }
            if mode == "hover-after-up" {
                let _ = w.frame(vec![Event::PointerMoved(end), button(end, false, Modifiers::NONE),
                    Event::PointerMoved(shrink)]);
            } else {
                w.pointer(end, Primary, Some(false));
            }
            w.settle();
            assert!(w.app.interaction.fill_drag.is_none());
            assert_eq!(w.app.undo.depth(), (1, 0));
            let disk = w.ctrl_s_and_reopen(&path);
            for book in [&w.app.wb, &disk] {
                for r in 0..9 {
                    let expected = if mode == "shrink" && r >= 3 { Value::Empty }
                        else { Value::Number(f64::from(r + 1)) };
                    assert_eq!(book.sheet(0).value(r, 0), expected, "{mode} A{}", r + 1);
                }
            }
            press(&mut w, Key::Z, CTRL);
            assert_eq!(w.app.undo.depth(), (0, 1));
            assert_eq!(w.app.wb.sheet(0).value(5, 0), Value::Number(6.));
            assert_eq!(w.app.wb.sheet(0).value(8, 0), Value::Empty);
        }
    }

    #[test]
    fn shift_drag_preview_and_insert_use_the_same_axis_projection() {
        let env = TestEnv::new("input-shift-axis");
        let _session = UiSession::new();
        for (to, shift, expected, label) in [
            ((5, 3), true, (5, 0), "A6"), ((2, 5), true, (0, 5), "F1"),
            ((3, 3), true, (3, 0), "A4"), ((5, 0), true, (5, 0), "A6"),
            ((5, 3), false, (5, 3), "D6"),
        ] {
            let mut w = window(&env);
            w.app.wb.sheet_mut(0).set(0, 0, number(313.));
            let path = env.path(&format!("move-{}-{}-{shift}.xlsx", to.0, to.1));
            load_fixture(&mut w, &path);
            let size = vec2(1900., 980.);
            let grab = w.cell(0, 0) + vec2(0., w.app.wb.sheet(0).rows.size(0) * 0.5 - 0.5);
            let end = w.cell(to.0, to.1);
            let mods = Modifiers { shift, ..Default::default() };
            w.pointer(grab, Primary, None);
            w.pointer(grab, Primary, Some(true));
            for _ in 0..2 { sized_frame(&mut w, vec![Event::PointerMoved(end)], mods, size); }
            assert!(w.app.interaction.cell_move.is_some());
            let preview = w.app.status.clone();
            assert_eq!(w.app.undo.depth(), (0, 0));
            let frame_end = if to == (3, 3) { Modifiers::NONE } else { mods };
            sized_frame(&mut w, vec![Event::PointerMoved(end), button(end, false, mods)], frame_end, size);
            assert!(w.app.interaction.cell_move.is_none());
            assert_eq!(w.app.sel, expected);
            assert_eq!(w.app.undo.depth(), (1, 0));
            let disk = w.ctrl_s_and_reopen(&path);
            for book in [&w.app.wb, &disk] {
                let at: Vec<_> = book.sheet(0).iter()
                    .filter(|(_, cell)| cell.value == Value::Number(313.))
                    .map(|(k, _)| (k.row, k.col)).collect();
                assert_eq!(at, vec![expected]);
            }
            assert!(preview.contains(label), "{to:?} shift={shift} expected {label}, got {preview}");
            assert_eq!(preview.contains("插入"), shift, "{preview}");
            if shift && expected != to {
                assert!(!preview.contains(&sheetcore::cell_name(to.0, to.1)), "{preview}");
            }
        }
    }

    fn wait_for_book(w: &mut Window) {
        crate::audit_history_tests::wait(&mut w.app, "open or recalc", |a| {
            a.tasks.open_rx.is_some() || a.tasks.open_aux_rx.is_some() || a.tasks.busy
        }, |a| a.poll_open());
        w.settle();
    }

    fn open_window_book(env: &TestEnv, path: &Path) -> Window {
        let mut w = window(env);
        w.app.open_path(path.to_path_buf());
        wait_for_book(&mut w);
        assert_eq!(w.app.wb.path.as_deref(), Some(path));
        assert!(w.app.net.is_none() && !w.app.wb.dirty);
        w
    }

    fn verify_formula_roundtrip(
        env: &TestEnv, mut w: Window, path: &Path, expected: &[(u32, u32, &str, f64)],
    ) {
        let verify = |book: &Workbook| {
            let sh = book.sheet(0);
            for &(r, c, formula, value) in expected {
                assert_eq!(sh.formula_of(r, c), Some(formula));
                assert_eq!(sh.value(r, c), Value::Number(value));
            }
        };
        w.settle();
        assert!(w.app.editing.is_none());
        assert_eq!(w.app.undo.depth(), (1, 0));
        verify(&w.app.wb);
        let mut disk = w.ctrl_s_and_reopen(path);
        verify(&disk);
        let xml = String::from_utf8(
            sheetcore::fixups::read_part_file(path, "xl/worksheets/sheet1.xml").unwrap(),
        ).unwrap();
        for &(r, c, formula, value) in expected {
            let addr = sheetcore::cell_name(r, c);
            let (_, tail) = xml.split_once(&format!(" r=\"{addr}\"")).unwrap();
            let (_, inside) = tail.split_once('>').unwrap();
            let (cell, _) = inside.split_once("</c>").unwrap();
            assert!(cell.contains(&format!("<f>{}</f>", &formula[1..])), "{addr} {cell}");
            let v = cell.split_once("<v>").unwrap().1.split_once("</v>").unwrap().0;
            assert_eq!(v.parse::<f64>().unwrap(), value, "{addr}");
        }
        sheetcore::formula::recalc_all_force(&mut disk);
        verify(&disk);
        press(&mut w, Key::Z, CTRL);
        assert_eq!(w.app.undo.depth(), (0, 1));
        assert!(w.app.wb.sheet(0).formula_of(expected[0].0, expected[0].1).is_none());
        press(&mut w, Key::Y, CTRL);
        w.settle();
        verify(&w.app.wb);
        drop(w);
        let mut reopened = open_window_book(env, path);
        verify(&reopened.app.wb);
        let _ = reopened.frame(vec![key(Key::F9, Modifiers::NONE, true)]);
        assert!(reopened.app.tasks.busy || reopened.app.tasks.open_rx.is_some());
        let _ = reopened.frame(vec![key(Key::F9, Modifiers::NONE, false)]);
        wait_for_book(&mut reopened);
        verify(&reopened.app.wb);
    }

    #[test]
    fn formula_pick_uses_final_grid_or_header_point_even_in_one_frame() {
        let env = TestEnv::new("input-formula-tail");
        let _session = UiSession::new();
        for (label, formula, total) in [
            ("grid", "=SUM(B1:D1)", 100.), ("tap", "=SUM(B1)", 10.),
            ("grid-fast", "=SUM(B1:D1)", 100.), ("column-fast", "=SUM(B:D)", 100.),
            ("columns", "=SUM(B:D)", 100.), ("column-tap", "=SUM(B:B)", 10.),
        ] {
            for joined in [false, true] {
                let path = env.path(&format!("{label}-{joined}.xlsx"));
                let mut wb = Workbook::new_blank();
                let sh = wb.sheet_mut(0);
                for (c, n) in [(1, 10.), (2, 20.), (3, 70.)] { sh.set(0, c, number(n)); }
                sh.set(5, 0, number(999.));
                sh.set(5, 4, Cell { value: Value::Number(1998.), formula: Some("=A6*2".into()) });
                sheetcore::formula::recalc_all_force(&mut wb);
                xlsx::save_atomic(&path, &wb).unwrap();
                let mut w = open_window_book(&env, &path);
                w.click(w.cell(5, 0), Primary);
                w.settle();
                assert_eq!(w.app.sel, (5, 0));
                for ch in "=SUM(".chars() { let _ = w.frame(vec![Event::Text(ch.to_string())]); }
                w.settle();
                assert_eq!(w.app.editing.as_ref().unwrap().buf, "=SUM()");
                let header = label.starts_with("column");
                let point = |col| {
                    let mut p = w.cell(0, col);
                    let h = w.app.interaction.last_grid_hit.as_ref().unwrap();
                    if header { p.y = h.rect.min.y + h.header.y * 0.5; }
                    p
                };
                let (b, c, d) = (point(1), point(2), point(3));
                w.pointer(b, Primary, None);
                let start = button(b, true, Modifiers::NONE);
                if label.ends_with("tap") {
                    let up = button(b, false, Modifiers::NONE);
                    if joined {
                        let _ = w.frame(vec![start, up]);
                    } else {
                        let _ = w.frame(vec![start]);
                        let _ = w.frame(vec![up]);
                    }
                } else if label.ends_with("fast") {
                    let mut events = vec![start, Event::PointerMoved(d), button(d, false, Modifiers::NONE)];
                    if joined { events.push(Event::PointerMoved(c)); }
                    let _ = w.frame(events);
                } else {
                    let _ = w.frame(vec![start]);
                    w.pointer(c, Primary, None);
                    let mid = if header { "=SUM(B:C)" } else { "=SUM(B1:C1)" };
                    assert_eq!(w.app.editing.as_ref().unwrap().buf, mid);
                    if joined {
                        w.pointer(d, Primary, Some(false));
                    } else {
                        w.pointer(d, Primary, None);
                        let _ = w.frame(vec![button(d, false, Modifiers::NONE)]);
                    }
                }
                w.settle();
                assert_eq!(w.app.editing.as_ref().unwrap().buf, formula, "{label} joined={joined}");
                assert_eq!(w.app.undo.depth(), (0, 0));
                press(&mut w, Key::Enter, Modifiers::NONE);
                verify_formula_roundtrip(&env, w, &path, &[(5, 0, formula, total), (5, 4, "=A6*2", total * 2.)]);
            }
        }
    }

    #[test]
    fn dragging_across_f4_keeps_relative_flags_and_the_formula_suffix() {
        let env = TestEnv::new("input-f4-drag");
        let _session = UiSession::new();
        for (toggles, moved, result) in [
            (0, "=$D5+1", "=$E5+1"), (1, "=D5+1", "=E5+1"), (2, "=$D$5+1", "=$E$5+1"),
        ] {
            let path = env.path(&format!("f4-{toggles}.xlsx"));
            let mut wb = Workbook::new_blank();
            for r in [4, 50] { wb.sheet_mut(0).set(r, 4, number(f64::from(r + 1))); }
            xlsx::save_atomic(&path, &wb).unwrap();
            let mut w = open_window_book(&env, &path);
            w.click(w.cell(6, 5), Primary);
            assert_eq!(w.app.sel, (6, 5));
            let fx = pos2(600., w.app.interaction.last_pane.y - crate::ui_kit::FX_H * 0.5);
            w.click(fx, Primary);
            let _ = w.frame(vec![Event::Text("=$C4+1".into())]);
            w.settle();
            assert_eq!(w.app.editing.as_ref().unwrap().buf, "=$C4+1");
            let edge = |r, c| w.cell(r, c) - vec2(0., w.app.wb.sheet(0).rows.size(r) * 0.5);
            let (from, d, e) = (edge(3, 2), edge(4, 3), edge(4, 4));
            w.pointer(from, Primary, None);
            w.pointer(from, Primary, Some(true));
            w.pointer(d, Primary, None);
            assert_eq!(w.app.editing.as_ref().unwrap().buf, "=$D5+1");
            assert!(w.app.editing.as_ref().unwrap().reference_resize.is_some());
            for _ in 0..toggles { press(&mut w, Key::F4, Modifiers::NONE); }
            w.settle();
            assert_eq!(w.app.editing.as_ref().unwrap().buf, moved);
            w.pointer(e, Primary, None);
            w.pointer(e, Primary, Some(false));
            assert_eq!(w.app.editing.as_ref().unwrap().buf, result);
            assert!(w.app.editing.as_ref().unwrap().reference_resize.is_none());
            press(&mut w, Key::Enter, Modifiers::NONE);
            verify_formula_roundtrip(&env, w, &path, &[(6, 5, result, 6.)]);
        }
    }

    #[test]
    fn escape_cancels_axis_and_canvas_preview_through_pointer_release() {
        let env = TestEnv::new("input-cancel-drag");
        let _session = UiSession::new();
        for target in ["row", "column", "chart", "picture", "shape"] {
            for cancel in [false, true] {
                let mut w = window(&env);
                let sh = w.app.wb.sheet_mut(0);
                match target {
                    "chart" => sh.charts.push(sheetcore::charts::Chart {
                        kind: sheetcore::charts::ChartKind::Column, title: "图表".into(),
                        anchor: (4, 2, 12, 6), ..Default::default()
                    }),
                    "picture" => add_picture(sh),
                    "shape" => sh.textboxes.push(rectangle()),
                    _ => {}
                }
                w.settle();
                let h = w.app.interaction.last_grid_hit.as_ref().unwrap();
                let s = w.app.wb.sheet(0);
                let (height, width) = (s.rows.size(1), s.cols.size(1));
                let row = |r| h.rect.min + vec2(h.header.x * 0.5, h.header.y + s.rows.pos(r));
                let col = |c| h.rect.min + vec2(h.header.x + s.cols.pos(c), h.header.y * 0.5);
                let canvas = |r, c| h.rect.min + h.header + vec2(s.cols.pos(c) + 12., s.rows.pos(r) + 9.);
                let (start, end) = match target {
                    "row" => (row(2), row(1)),
                    "column" => (col(2), col(1)),
                    _ => (canvas(7, 4), canvas(9, 5)),
                };
                let active = |w: &Window| {
                    let i = &w.app.interaction;
                    match target {
                        "row" => i.row_drag.is_some(),
                        "column" => i.col_drag.is_some(),
                        "chart" => i.chart_drag.is_some(),
                        "picture" => i.pic_drag.is_some(),
                        _ => i.tb_drag.is_some(),
                    }
                };
                let unchanged = |w: &Window| {
                    let s = w.app.wb.sheet(0);
                    assert!(!s.hidden_cols.contains(&1));
                    assert!(!s.hidden_rows_user.contains(&1));
                    assert_eq!((s.rows.size(1), s.cols.size(1)), (height, width));
                    match target {
                        "chart" => assert_eq!(s.charts[0].anchor, (4, 2, 12, 6)),
                        "picture" => assert_eq!(s.pictures[0].rect, (5, 2, 9, 5)),
                        "shape" => {
                            assert_eq!(s.textboxes[0].from, rectangle().from);
                            assert_eq!(s.textboxes[0].to, rectangle().to);
                        }
                        _ => {}
                    }
                    assert_eq!(w.app.undo.depth(), (0, 0), "{target}");
                    assert!(!w.app.wb.dirty, "{target}");
                };
                unchanged(&w);
                w.pointer(start, Primary, None);
                w.pointer(start, Primary, Some(true));
                w.pointer(end, Primary, None);
                assert!(active(&w), "{target}");
                if cancel {
                    let _ = w.frame(vec![key(Key::Escape, Modifiers::NONE, true)]);
                    assert!(!active(&w), "{target}");
                    unchanged(&w);
                    let _ = w.frame(vec![key(Key::Escape, Modifiers::NONE, false)]);
                    w.pointer(end + vec2(1., 1.), Primary, None);
                    assert!(!active(&w));
                    unchanged(&w);
                }
                w.pointer(end, Primary, Some(false));
                w.settle();
                assert!(!active(&w));
                if cancel {
                    unchanged(&w);
                } else {
                    let s = w.app.wb.sheet(0);
                    match target {
                        "row" => assert!(s.hidden_rows_user.contains(&1)),
                        "column" => assert!(s.hidden_cols.contains(&1)),
                        "chart" => assert_eq!(s.charts[0].anchor, (6, 3, 14, 7)),
                        "picture" => assert_eq!(s.pictures[0].rect, (7, 3, 11, 6)),
                        _ => assert_ne!(s.textboxes[0].from, rectangle().from),
                    }
                    assert_eq!(w.app.undo.depth(), (1, 0), "{target}");
                    assert!(w.app.wb.dirty);
                }
            }
        }
    }

    #[test]
    fn shape_release_consumes_final_pointer_position_and_creates_one_history_entry() {
        let env = TestEnv::new("input-shape-tail");
        let _session = UiSession::new();
        let mut persisted = None;
        for joined in [false, true] {
            let mut w = window(&env);
            let path = env.path(&format!("tail-{joined}.xlsx"));
            w.app.wb.sheet_mut(0).textboxes.push(rectangle());
            w.app.wb.sheet_mut(0).textboxes_dirty = true;
            load_fixture(&mut w, &path);
            let x = |w: &Window| {
                let sh = w.app.wb.sheet(0);
                sh.textboxes[0].rect_px(&sh.cols, &sh.rows).0
            };
            assert_eq!(x(&w), 144.);
            let start = w.cell(7, 4);
            let last = start + vec2(90., 0.);
            w.pointer(start, Primary, None);
            w.pointer(start, Primary, Some(true));
            w.pointer(start + vec2(20., 0.), Primary, None);
            assert!(w.app.interaction.tb_drag.is_some());
            // screen_space keeps the +20px preview in egui. The sheet itself is not moved until release.
            assert_eq!(x(&w), 144.);
            assert_eq!(w.app.undo.depth(), (0, 0));
            if !joined {
                w.pointer(last, Primary, None);
                w.pointer(last, Primary, Some(false));
            } else {
                let _ = w.frame(vec![Event::PointerMoved(last), button(last, false, Modifiers::NONE),
                    Event::PointerMoved(start)]);
            }
            w.settle();
            assert!(w.app.interaction.tb_drag.is_none());
            assert_eq!(x(&w), 234., "joined={joined}");
            assert_eq!(w.app.undo.depth(), (1, 0));
            assert!(w.app.wb.dirty);
            // Template drawing retention has its own contract. Both frame orders
            // must give the serializer the same geometry and persist identically.
            let disk = w.ctrl_s_and_reopen(&path);
            let sh = disk.sheet(0);
            let saved = sh.textboxes[0].rect_px(&sh.cols, &sh.rows).0;
            eprintln!("shape release joined={joined}, model={}, reopened={saved}", x(&w));
            assert_eq!(x(&w), 234.);
            assert_eq!(*persisted.get_or_insert(saved), saved);
            press(&mut w, Key::Z, CTRL);
            assert_eq!(x(&w), 144.);
            assert_eq!(w.app.undo.depth(), (0, 1));
            press(&mut w, Key::Y, CTRL);
            assert_eq!(x(&w), 234.);
            assert_eq!(w.app.undo.depth(), (1, 0));
        }
    }
}

#[cfg(test)]
mod m4x_commands;

#[cfg(test)]
mod m5p2d_shape_drag;

#[cfg(test)]
mod m5p2d_trace_popup;

#[cfg(test)]
mod sheet_link_picker;
