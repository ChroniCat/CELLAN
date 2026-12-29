//! 安全、保护与审计链复审回归：确认修复没有误伤正常操作。
use crate::SheetApp;
use crate::test_env::TestEnv;
use crate::wps_menus::PasteMode;
use eframe::egui;
use sheetcore::audit::{AuditAuthor, AuditLog, AuditSeverity};
use sheetcore::protection::{ProtPerms, SheetProtection};
use sheetcore::style::CellStyle;
use sheetcore::{Cell, Value, Workbook};
use std::sync::Arc;

fn app() -> Box<SheetApp> {
    crate::clear_test_clipboard();
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app
}

fn num(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

fn formula(f: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(f.into()) }
}

fn style(app: &mut SheetApp, locked: bool, hidden: bool, fill: Option<[u8; 3]>) -> u16 {
    app.wb.styles.intern(CellStyle { locked, hidden, fill, ..Default::default() })
}

fn protect(app: &mut SheetApp, sheet: usize, perms: ProtPerms) {
    app.wb.sheet_mut(sheet).protection = Some(SheetProtection { perms, ..Default::default() });
}

fn select(app: &mut SheetApp, a: (u32, u32), b: (u32, u32)) {
    app.sel = a;
    app.sel_end = b;
}

fn bits(app: &SheetApp, sheet: usize, r: u32, c: u32) -> (bool, bool) {
    let st = app.wb.styles.get(app.wb.sheet(sheet).style_of(r, c));
    (st.locked, st.hidden)
}

fn type_text(app: &mut SheetApp, text: &str) -> bool {
    app.begin_edit(None);
    app.editing.as_mut().expect("editor opens").buf = text.into();
    app.commit_edit(None)
}

fn author(name: &str) -> (AuditAuthor, sheetcore::audit::AuditKeyPair) {
    let kp = sheetcore::audit::generate_keypair().unwrap();
    let author = AuditAuthor {
        display_name: name.into(),
        os_user: name.into(),
        machine: "PC".into(),
        pubkey_hex: kp.pubkey_hex.clone(),
    };
    (author, kp)
}

#[test]
fn h9_hidden_formulas_cannot_be_filled_dragged_or_cut_into_view() {
    let _env = TestEnv::new("sec-rr-hidden-fill");
    let ctx = egui::Context::default();
    let mut app = app();
    let hidden = style(&mut app, false, true, None);
    let shown = style(&mut app, false, false, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(1, 1, formula("=1+2"));
        for (r, c) in [(1, 1), (2, 1)] {
            sh.set_style(r, c, hidden);
        }
        for (r, c) in [(0, 1), (1, 0), (1, 2), (3, 1)] {
            sh.set_style(r, c, shown);
        }
    }
    let mut perms = ProtPerms::select_only();
    perms.format_cells = true;
    protect(&mut app, 0, perms);
    sheetcore::formula::recalc_all(&mut app.wb);

    // 隐藏到隐藏：正常填充。
    select(&mut app, (1, 1), (2, 1));
    crate::fill_ops::fill_cmd(&mut *app, true);
    assert_eq!(app.wb.sheet(0).formula_of(2, 1), Some("=1+2"), "{}", app.status);

    // 隐藏到可见：拒绝，目标保持为空。
    let refused = |app: &SheetApp, r, c, what: &str| {
        assert!(app.wb.sheet(0).get(r, c).is_none_or(|v| v.is_blank()), "{what}");
        assert!(app.status.contains("公式已隐藏"), "{what}: {}", app.status);
    };
    select(&mut app, (2, 1), (3, 1));
    app.status.clear();
    crate::fill_ops::fill_cmd(&mut *app, true);
    refused(&app, 3, 1, "fill down");
    select(&mut app, (1, 1), (1, 2));
    app.status.clear();
    crate::fill_ops::fill_cmd(&mut *app, false);
    refused(&app, 1, 2, "fill right");
    select(&mut app, (0, 1), (1, 1));
    app.status.clear();
    app.fill_up();
    refused(&app, 0, 1, "fill up");
    select(&mut app, (1, 0), (1, 1));
    app.status.clear();
    app.fill_left();
    refused(&app, 1, 0, "fill left");
    select(&mut app, (1, 1), (1, 1));
    app.status.clear();
    crate::fill_ops::copy_selection_by(&mut *app, 0, 1);
    refused(&app, 1, 2, "drag copy");
    app.status.clear();
    crate::fill_ops::move_selection_by(&mut *app, 0, 1);
    refused(&app, 1, 2, "drag move");
    select(&mut app, (1, 1), (1, 1));
    app.status.clear();
    crate::fill_ops::fill_to(&mut *app, 2, false);
    refused(&app, 1, 2, "fill handle");

    // 剪切会丢掉隐藏公式，因此拒绝；源单元格不变。
    app.status.clear();
    app.clip_copy(true, &ctx);
    assert!(app.status.contains("不能剪切"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some("=1+2"));

    // 撤销保护后一切照旧。
    app.wb.sheet_mut(0).protection = None;
    select(&mut app, (1, 1), (1, 2));
    crate::fill_ops::fill_cmd(&mut *app, false);
    assert_eq!(app.wb.sheet(0).formula_of(1, 2), Some("=1+2"), "{}", app.status);
}

#[test]
fn c3_quick_symbol_does_not_replace_a_hidden_formula() {
    let _env = TestEnv::new("sec-rr-quick-symbol");
    let mut app = app();
    let hidden = style(&mut app, false, true, None);
    app.wb.sheet_mut(0).set(0, 0, formula("=1+2"));
    app.wb.sheet_mut(0).set_style(0, 0, hidden);
    protect(&mut app, 0, ProtPerms::select_only());
    select(&mut app, (0, 0), (0, 0));
    app.insert_quick_symbol('€');
    assert!(app.editing.is_none());
    assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some("=1+2"));
    assert!(app.status.contains("公式已隐藏"), "{}", app.status);
}

#[test]
fn c4_fill_up_left_paste_variants_and_grouped_typing_keep_protection_bits() {
    let _env = TestEnv::new("sec-rr-keep-bits");
    let ctx = egui::Context::default();
    let mut app = app();
    let red = style(&mut app, true, false, Some([200, 10, 10]));
    let red_open = style(&mut app, false, false, Some([200, 10, 10]));
    let open = style(&mut app, false, true, None);
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(3, 3, num(7.0));
        sh.set_style(3, 3, red_open);
        sh.set(10, 3, num(8.0));
        sh.set_style(10, 3, red);
        for (r, c) in [(2, 3), (3, 2), (5, 0), (5, 1), (5, 2)] {
            sh.set_style(r, c, open);
        }
    }
    let mut perms = ProtPerms::select_only();
    perms.format_cells = true;
    protect(&mut app, 0, perms);

    select(&mut app, (2, 3), (3, 3));
    app.fill_up();
    assert_eq!(app.wb.sheet(0).value(2, 3), Value::Number(7.0), "{}", app.status);
    assert_eq!(bits(&app, 0, 2, 3), (false, true), "fill up");
    select(&mut app, (3, 2), (3, 3));
    app.fill_left();
    assert_eq!(app.wb.sheet(0).value(3, 2), Value::Number(7.0), "{}", app.status);
    assert_eq!(bits(&app, 0, 3, 2), (false, true), "fill left");

    select(&mut app, (10, 3), (10, 3));
    app.clip_copy(false, &ctx);
    let modes = [PasteMode::ValuesSourceFmt, PasteMode::NoBorders, PasteMode::ColWidths];
    for (c, mode) in modes.into_iter().enumerate() {
        select(&mut app, (5, c as u32), (5, c as u32));
        app.apply_wps_paste_variant_rich(mode, None, None);
        assert_eq!(bits(&app, 0, 5, c as u32), (false, true), "paste variant {c}");
    }

    // 两张表成组录入 15%：各自保留原来的锁定属性。
    app.wb.sheet_mut(0).set_style(8, 0, open);
    let open_vis = style(&mut app, false, false, None);
    app.wb.sheet_mut(1).set_style(8, 0, open_vis);
    protect(&mut app, 1, perms_with_format());
    app.interaction.selected_sheets.extend([0, 1]);
    select(&mut app, (8, 0), (8, 0));
    assert!(type_text(&mut app, "15%"), "{}", app.status);
    assert_eq!(app.wb.sheet(1).value(8, 0), Value::Number(0.15));
    assert_eq!(bits(&app, 0, 8, 0), (false, true));
    assert_eq!(bits(&app, 1, 8, 0), (false, false), "other sheet keeps its own bits");
}

fn perms_with_format() -> ProtPerms {
    ProtPerms { format_cells: true, ..ProtPerms::select_only() }
}

#[test]
fn h6_unlocked_cells_stay_editable_and_undoable_without_format_permission() {
    let _env = TestEnv::new("sec-rr-no-format-perm");
    let mut app = app();
    let open = style(&mut app, false, false, None);
    let open_hidden = style(&mut app, false, true, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, num(0.15));
        sh.set_style(0, 0, open);
        // 两格只有“隐藏公式”属性不同，其余格式相同。
        sh.set(2, 0, num(3.0));
        sh.set_style(2, 0, open_hidden);
        sh.set_style(3, 0, open);
    }
    protect(&mut app, 0, ProtPerms::select_only());

    // 值不变、只带出百分比格式的录入可以撤销和重做。
    select(&mut app, (0, 0), (0, 0));
    assert!(type_text(&mut app, "15%"), "{}", app.status);
    assert_ne!(app.wb.sheet(0).style_of(0, 0), open, "typing sets the number format");
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).style_of(0, 0), open);
    assert!(app.apply_undo(true), "{}", app.status);

    // 只有保护属性不同，不算改格式。
    select(&mut app, (2, 0), (3, 0));
    crate::fill_ops::fill_cmd(&mut *app, true);
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(3.0), "{}", app.status);
    assert_eq!(bits(&app, 0, 3, 0), (false, false));
}

#[test]
fn c7_c10_revert_and_proofing_ignore_the_lock_of_the_current_cell() {
    let _env = TestEnv::new("sec-rr-revert-elsewhere");
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    let text = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
    app.wb.sheet_mut(1).set(0, 0, text("after"));
    let mut entry = sheetcore::revision::Entry::new("tester", 0, "edit", "Sheet2");
    entry.cells.push(sheetcore::revision::Change {
        r: 0,
        c: 0,
        before: sheetcore::revision::Snap::from_cell(&text("before")),
        after: sheetcore::revision::Snap::from_cell(&text("after")),
        before_style: None,
        after_style: None,
    });
    entry.bind_local(app.doc_uid, &app.wb, [(1,0,0)].into_iter(), 1);
    app.doc.audit.rev = vec![entry];
    // 当前选中的是受保护的 Sheet1 上的锁定单元格，撤回的却是没有保护的 Sheet2。
    protect(&mut app, 0, ProtPerms::select_only());
    select(&mut app, (0, 0), (0, 0));
    crate::small_dialogs::review_security::revert_revision(&mut *app, 0);
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("before".into()), "{}", app.status);

    app.sheet_idx = 0;
    let open = style(&mut app, false, false, None);
    app.wb.sheet_mut(0).set(4, 0, text("  tidy  "));
    app.wb.sheet_mut(0).set_style(4, 0, open);
    select(&mut app, (0, 0), (0, 0));
    crate::small_dialogs::review_security::open_proof(&mut *app);
    crate::small_dialogs::review_security::proof_apply_fix(&mut *app, false);
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("tidy".into()), "{}", app.status);
}

#[test]
fn h12_change_source_only_checks_cells_that_use_the_link() {
    let env = TestEnv::new("sec-rr-link-source");
    let mut app = app();
    app.wb.path = Some(env.path("host.xlsx"));
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    for index in 1..=2 {
        let name = format!("source{index}.xlsx");
        app.wb.links.push(sheetcore::xlinks::ExternalBook {
            index,
            part: format!("xl/externalLinks/externalLink{index}.xml"),
            target: name.clone(),
            abs: Some(env.path(&name).to_string_lossy().into_owned()),
            sheets: vec!["Data".into()],
            cache: Default::default(),
            defined_names: Default::default(),
            refreshed: false,
        });
    }
    app.wb.sheet_mut(1).set(0, 0, formula("=[2]Data!A1"));
    protect(&mut app, 0, ProtPerms::select_only());
    protect(&mut app, 1, ProtPerms::select_only());
    select(&mut app, (0, 0), (0, 0));
    assert!(app.can_change_external_link_source(0), "{}", app.status);
    assert!(!app.can_change_external_link_source(1), "locked cells use link 2");
}

#[test]
fn h15_confirmed_replacement_and_rename_do_not_raise_a_permanent_alarm() {
    use crate::audit_store::{
        flush_background_watermarks, move_watermark_in_background, record_verified_watermark,
        trust_current_file, verify_workbook_full,
    };
    let env = TestEnv::new("sec-rr-watermark");
    let (who, kp) = author("审核");
    let audited = |n: f64, strict: bool| {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, num(n));
        let log =
            AuditLog::enable_with_policy(&wb, who.clone(), &kp, 1_700_000_000_000, strict).unwrap();
        wb.audit.log = Some(Arc::new(log));
        wb
    };
    let (a, b) = (audited(1.0, true), audited(2.0, false));
    let path = env.path("budget.xlsx");
    record_verified_watermark(Some(&path), a.audit.log.as_ref().unwrap());
    let replaced = verify_workbook_full(Some(&path), &b, None).unwrap();
    assert_eq!(replaced.severity, AuditSeverity::Tampered);
    assert!(replaced.path_replacement_can_be_trusted());

    trust_current_file(&path, b.audit.log.as_deref());
    let trusted = verify_workbook_full(Some(&path), &b, None).unwrap();
    assert_eq!(trusted.severity, AuditSeverity::Verified, "{:?}", trusted.issues);
    // 信任之后，再换回别的文件仍会提醒。
    assert_ne!(verify_workbook_full(Some(&path), &a, None).unwrap().severity, AuditSeverity::Verified);

    // 改名后，记录跟着文件走，原文件名可以给别的文件用。
    let moved = env.path("budget-old.xlsx");
    move_watermark_in_background(path.clone(), moved.clone(), b.audit.log.clone());
    flush_background_watermarks();
    assert_eq!(verify_workbook_full(Some(&moved), &b, None).unwrap().severity, AuditSeverity::Verified);
    let c = audited(3.0, false);
    assert_eq!(verify_workbook_full(Some(&path), &c, None).unwrap().severity, AuditSeverity::Verified);
}

#[test]
fn h16_takeover_realigns_to_the_last_saved_version() {
    let env = TestEnv::new("sec-rr-takeover");
    let mut app = app();
    let path = env.path("shared.xlsx");
    app.wb.sheet_mut(0).set(0, 0, num(1.0));
    app.wb.path = Some(path.clone());
    app.enable_audit_for_current_workbook();
    let (host, kp) = author("主持人");

    // 主持人保存了 A1=2；本机当时还有自己的 A2=9 没保存。
    let mut saved = app.wb.clone();
    saved.sheet_mut(0).set(0, 0, num(2.0));
    let mut log = (**app.wb.audit.log.as_ref().unwrap()).clone();
    let diff = sheetcore::audit::compute_net_diff(&app.wb, &saved, &host, &Default::default(), &[]);
    log.append_commit(&saved, host.clone(), &kp, "保存", &diff, &[], None, 1_900_000_000_000).unwrap();
    saved.audit.log = Some(Arc::new(log));
    sheetcore::xlsx::save_atomic(&path, &saved).unwrap();
    app.wb.audit.log = saved.audit.log.clone();
    app.wb.sheet_mut(0).set(0, 0, num(2.0));
    app.wb.sheet_mut(0).set(1, 0, num(9.0));
    app.doc.audit.audit_state.unmatched_sync_seq = Some(0);

    app.realign_audit_after_takeover();
    let base = app.doc.audit.audit_state.baseline.clone().expect("baseline");
    assert_eq!(base.sheet(0).value(0, 0), Value::Number(2.0), "saved edits must not be recorded again");
    assert!(base.sheet(0).get(1, 0).is_none_or(|c| c.is_blank()), "unsaved edits stay pending");
    assert!(app.doc.audit.audit_state.unmatched_sync_seq.is_none());
}

#[test]
fn h17_h18_room_edits_and_structural_undo_keep_the_real_author() {
    let _env = TestEnv::new("sec-rr-authors");
    let mut app = app();
    app.app.my_name = "Host".into();
    app.enable_audit_for_current_workbook();
    let sid = app.wb.sheets[0].identity;
    let (guest, _) = author("访客");
    app.doc.audit.audit_state.peer_identities.insert(2, guest.clone());
    app.wb.sheet_mut(0).set(1, 0, num(5.0));
    let shift = sheetcore::structural::CellShift::new(
        (1, 0, 1, 0),
        sheetcore::cells::Shift::Vertical,
        true,
    );
    let patch =
        Arc::new(sheetcore::cell_shift_patch::CellShiftPatch::prepare(&app.wb, 0, shift).unwrap());
    assert!(app.commit_room_cell_shift(2, 101, sheetcore::sync::CellShiftPhase::Forward, patch, 1));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(5.0));
    let who = |app: &SheetApp, r, c| {
        app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, r, c)).cloned()
    };
    assert_eq!(who(&app, 2, 0).as_ref(), Some(&guest), "moved cell belongs to the guest");

    // 我插入一行再撤销，访客的修改仍归访客。
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(who(&app, 3, 0).as_ref(), Some(&guest));
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(who(&app, 2, 0).as_ref(), Some(&guest), "undo must not take over the cell");
}

#[test]
fn m3_select_all_reports_when_only_part_of_the_cells_could_be_selected() {
    let _env = TestEnv::new("sec-rr-partial-selection");
    let mut app = app();
    let open = style(&mut app, false, false, None);
    for r in 0..3 {
        app.wb.sheet_mut(0).set_style(r * 2, 0, open);
    }
    protect(&mut app, 0, ProtPerms { select_locked: false, ..ProtPerms::select_only() });
    let select_all = |app: &mut SheetApp| {
        select(app, (0, 0), (0, 0));
        app.doc.view.extra_sel.clear();
        crate::structural_ops::select_region_or_all(app);
        app.status == crate::structural_ops::PARTIAL_SELECTION_MSG
    };
    assert!(!select_all(&mut app), "{}", app.status);
    assert_eq!(app.doc.view.extra_sel.len(), 2, "all three cells are selected");

    for r in 0..5_000 {
        app.wb.sheet_mut(0).set_style(r * 2, 0, open);
    }
    assert!(select_all(&mut app), "{}", app.status);
}

#[test]
fn m3_dedup_does_not_expand_the_selection_onto_locked_cells() {
    let _env = TestEnv::new("sec-rr-selection");
    let mut app = app();
    for r in 0..4 {
        app.wb.sheet_mut(0).set(r, 0, num(f64::from(r)));
    }
    let open = style(&mut app, false, false, None);
    app.wb.sheet_mut(0).set_style(1, 0, open);
    let perms = ProtPerms { select_locked: false, sort: true, ..ProtPerms::select_only() };
    protect(&mut app, 0, perms);
    select(&mut app, (1, 0), (1, 0));
    app.open_dedup_dialog();
    assert_eq!((app.sel, app.sel_end), ((1, 0), (1, 0)), "must not expand onto locked cells");
}
