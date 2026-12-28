//! Commands issued during a cell edit must keep their own target and scope.
use crate::{SheetApp, test_env::TestEnv};
use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape};
use sheetcore::{Cell, Sheet, Value, Workbook, model::CellRef, notes::Note, xlsx};
use std::path::Path;
use std::time::{Duration, Instant};

fn number(value: f64) -> Cell {
    Cell { value: Value::Number(value), formula: None }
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
        Self { app, ctx, time: 0.0 }
    }

    fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
        self.time += 0.04;
        let modifiers = events.iter().find_map(|event| match event {
            Event::Key { modifiers, .. } => Some(*modifiers),
            _ => None,
        }).unwrap_or_default();
        let input = egui::RawInput {
            events, modifiers, time: Some(self.time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1900.0, 980.0))),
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
        let pos = out.platform_output.accesskit_update.as_ref().and_then(|tree| {
            tree.nodes.iter().find_map(|(_, node)| {
                if node.label() != Some(label) {
                    return None;
                }
                let b = node.bounds()?;
                Some(egui::pos2((b.x0 + b.x1) as f32 * 0.5, (b.y0 + b.y1) as f32 * 0.5))
            })
        }).or_else(|| out.shapes.iter().find_map(|s| rendered(&s.shape, label)))
            .unwrap_or_else(|| panic!("missing control: {label}"));
        self.click(pos, PointerButton::Primary);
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
