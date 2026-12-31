use super::*;
use crate::i18n::pick as tr;
use crate::test_env::FixtureSheets;
use sheetcore::external::Kind;

mod fields;

const SALES: &str = "Q1 O'Brien";

#[cfg(test)]
fn window(env: &TestEnv) -> Window {
    let mut w = Window::new(env);
    let mut sales = Sheet::new(SALES);
    sales.set(0, 0, number(11.0));
    sales.set(1, 2, number(23.0));
    w.app.wb.sheets.push(sales);
    w.app.wb.fixture_sheet_mut(0).set(3, 4, number(99.0));
    let path = env.path("link.xlsx");
    xlsx::save_atomic(&path, &w.app.wb).unwrap();
    w.app.wb = xlsx::load(&path).unwrap();
    w.settle();
    w.click(w.cell(3, 4), PointerButton::Primary);
    assert_eq!(w.app.sel, (3, 4));
    w
}

fn pick(w: &mut Window) {
    w.click_label(tr("拾取", "Pick"));
    w.settle();
    assert!(w.app.dialogs.picking_dialog_range());
    assert!(!w.app.chrome.dialog_modal);
    w.click_label(SALES);
    w.settle();
    assert_eq!(w.app.sheet_idx, 1);
}

fn press(w: &mut Window, key: Key) {
    for pressed in [true, false] {
        w.frame(vec![Event::Key {
            key, physical_key: Some(key), modifiers: Modifiers::NONE, pressed, repeat: false,
        }]);
    }
    w.settle();
}

fn draft(w: &Window) -> &str {
    &w.app.dialogs.formula.link_dlg.as_ref().unwrap().1.text
}

fn untouched(w: &Window) {
    assert!(w.app.app.csv_job.is_none() && w.app.wb.sources.is_empty());
    assert_eq!(w.app.wb.sheet(0).value(3, 4), Value::Number(99.0));
    assert_eq!(w.app.undo.depth(), (0, 0));
    assert!(!w.app.wb.dirty);
}

#[test]
fn reverse_drag_enter_previews_then_ok_links_original_target_and_roundtrips() {
    let env = TestEnv::new("link-pick-drag");
    let mut w = window(&env);
    w.app.ribbon_action("LinkSheet", &w.ctx);
    pick(&mut w);
    let start = w.cell(1, 2);
    let end = w.cell(0, 0);
    w.pointer(start, PointerButton::Primary, Some(true));
    w.pointer(end, PointerButton::Primary, None);
    w.pointer(end, PointerButton::Primary, Some(false));
    assert_eq!(w.app.sel_rect(), (0, 0, 1, 2));
    press(&mut w, Key::Enter);
    assert_eq!((w.app.sheet_idx, w.app.sel), (0, (3, 4)));
    assert_eq!(draft(&w), "'Q1 O''Brien'!A1:C2");
    assert!(!w.app.dialogs.picking_dialog_range());
    untouched(&w);
    w.click_label(tr("确定", "OK"));
    w.app.finish_csv_probe();
    assert_eq!(w.app.wb.sources.len(), 1, "{}", w.app.status);
    assert_eq!(w.app.wb.sources[0].at, (3, 4));
    assert_eq!(w.app.wb.sheet(0).value(3, 4), Value::Number(11.0));
    assert_eq!(w.app.wb.sheet(0).value(4, 6), Value::Number(23.0));
    assert_eq!(w.app.undo.depth(), (1, 0));
    w.app.do_undo(false);
    assert!(w.app.wb.sources.is_empty());
    assert_eq!(w.app.wb.sheet(0).value(3, 4), Value::Number(99.0));
    w.app.do_undo(true);
    let disk = w.ctrl_s_and_reopen(&env.path("link.xlsx"));
    assert_eq!(disk.sources[0].kind, Kind::Internal { sheet: SALES.into(), rect: (0, 0, 1, 2) });
    assert_eq!(disk.sheet(0).value(4, 6), Value::Number(23.0));
}

#[test]
fn escape_preserves_typed_input_and_selection_without_editing_source() {
    let env = TestEnv::new("link-pick-escape");
    let mut w = window(&env);
    w.app.sel_end = (4, 5);
    w.app.doc.view.extra_sel.push((8, 2, 9, 3));
    w.app.doc.view.bump_extra_sel_rev();
    let before = w.app.sel_rects();
    w.app.ribbon_action("LinkSheet", &w.ctx);
    w.settle();
    w.frame(vec![Event::Text("'Q1 O''Brien'!$A$1".into())]);
    assert_eq!(draft(&w), "'Q1 O''Brien'!$A$1");
    pick(&mut w);
    w.click(w.cell(1, 2), PointerButton::Primary);
    w.click(w.cell(1, 2), PointerButton::Secondary);
    assert!(w.app.interaction.ctx_menu.is_none());
    let path = env.path("picture.png");
    image::RgbaImage::from_pixel(3, 3, image::Rgba([252, 0, 0, 255])).save(&path).unwrap();
    for modifiers in [Modifiers::NONE, Modifiers::SHIFT] {
        let drop = egui::DroppedFile { path: Some(path.clone()), ..Default::default() };
        w.frame_with_files(vec![Event::PointerMoved(w.cell(1, 2))], modifiers, vec![drop]);
        assert!(w.app.workspace.dropped_images.is_empty());
        untouched(&w);
    }
    press(&mut w, Key::Delete);
    assert_eq!(w.app.wb.sheet(1).value(1, 2), Value::Number(23.0));
    press(&mut w, Key::Escape);
    assert_eq!(w.app.sheet_idx, 0);
    assert_eq!(w.app.sel_rects(), before);
    assert_eq!(draft(&w), "'Q1 O''Brien'!$A$1");
    untouched(&w);
    w.click_label(tr("确定", "OK"));
    w.app.finish_csv_probe();
    assert_eq!(w.app.wb.sheet(0).value(3, 4), Value::Number(11.0));
}

#[test]
fn done_rejects_replaced_source_and_invalid_destination() {
    let env = TestEnv::new("link-pick-stale");
    let mut w = window(&env);
    w.app.ribbon_action("LinkSheet", &w.ctx);
    pick(&mut w);
    w.click(w.cell(1, 2), PointerButton::Primary);
    w.click_label(tr("完成拾取", "Done"));
    assert_eq!(draft(&w), "'Q1 O''Brien'!C2");
    w.app.wb.sheets[1] = Sheet::new(SALES);
    w.click_label(tr("确定", "OK"));
    untouched(&w);
    w.app.wb.fixture_sheet_mut(1).set(1, 2, number(42.0));
    pick(&mut w);
    w.click(w.cell(1, 2), PointerButton::Primary);
    w.app.wb.sheets[0].hidden = true;
    press(&mut w, Key::Delete);
    assert!(w.app.dialogs.formula.link_dlg.is_none());
    assert_eq!(w.app.wb.sheet(1).value(1, 2), Value::Number(42.0));
    untouched(&w);
}

#[test]
fn multiple_and_oversized_ranges_cannot_be_accepted_or_partially_linked() {
    let env = TestEnv::new("link-pick-extent");
    let mut w = window(&env);
    w.app.ribbon_action("LinkSheet", &w.ctx);
    pick(&mut w);
    w.app.doc.view.extra_sel.push((1, 2, 1, 2));
    w.app.doc.view.bump_extra_sel_rev();
    press(&mut w, Key::Enter);
    assert!(w.app.dialogs.picking_dialog_range());
    w.click(w.cell(0, 0), PointerButton::Primary);
    let limit = sheetcore::undo::MAX_DENSE_RECT_KEYS as u32;
    w.app.sel_end = (limit, 0);
    press(&mut w, Key::Enter);
    assert!(w.app.dialogs.picking_dialog_range());
    w.app.sel_end = (limit - 1, 0);
    press(&mut w, Key::Enter);
    assert_eq!(draft(&w), format!("'Q1 O''Brien'!A1:A{limit}"));
    w.click_label(tr("取消", "Cancel"));
    assert!(w.app.dialogs.formula.link_dlg.is_none());
    untouched(&w);
}

#[test]
fn sheet_list_escape_modified_tab_click_and_fast_drag_stay_inside_picker() {
    let env = TestEnv::new("link-pick-tabs");
    let mut w = window(&env);
    w.app.ribbon_action("LinkSheet", &w.ctx);
    w.click_label(tr("拾取", "Pick"));
    w.app.dialogs.cell_sheet.sheet_list_open = true;
    w.settle();
    press(&mut w, Key::Escape);
    assert!(!w.app.dialogs.cell_sheet.sheet_list_open);
    assert!(w.app.dialogs.picking_dialog_range());
    let pos = w.label_position(SALES);
    let modifiers = Modifiers::CTRL | Modifiers::COMMAND;
    for pressed in [true, false] {
        w.frame(vec![
            Event::PointerMoved(pos),
            Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers },
        ]);
    }
    w.settle();
    assert_eq!(w.app.sheet_idx, 1);
    assert!(w.app.interaction.selected_sheets.is_empty());
    w.pointer(w.cell(0, 0), PointerButton::Primary, Some(true));
    w.pointer(w.cell(1, 2), PointerButton::Primary, Some(false));
    assert_eq!(w.app.sel_rect(), (0, 0, 1, 2));
    let (start, end, after) = (w.cell(1, 2), w.cell(0, 0), w.cell(0, 1));
    let button = |pos, pressed| Event::PointerButton {
        pos, pressed, button: PointerButton::Primary, modifiers: Modifiers::NONE,
    };
    w.frame(vec![
        button(start, true), Event::PointerMoved(end), button(end, false), Event::PointerMoved(after),
    ]);
    assert_eq!(w.app.sel, (1, 2));
    assert_eq!(w.app.sel_rect(), (0, 0, 1, 2));
    w.pointer(end, PointerButton::Primary, Some(true));
    let enter = |pressed| Event::Key {
        key: Key::Enter, physical_key: Some(Key::Enter), pressed, repeat: false, modifiers: Modifiers::NONE,
    };
    w.frame(vec![Event::PointerMoved(start), button(start, false), Event::PointerMoved(after), enter(true)]);
    w.frame(vec![enter(false)]);
    w.settle();
    assert_eq!(draft(&w), "'Q1 O''Brien'!A1:C2");
    assert_eq!(w.app.sheet_idx, 0);
    untouched(&w);
}

#[test]
fn protection_and_document_change_never_retarget_a_pending_pick() {
    let env = TestEnv::new("link-pick-protection");
    let mut w = window(&env);
    w.app.ribbon_action("LinkSheet", &w.ctx);
    pick(&mut w);
    w.click(w.cell(1, 2), PointerButton::Primary);
    restrict_selection_to_a1(&mut w);
    press(&mut w, Key::Enter);
    assert!(w.app.dialogs.picking_dialog_range());
    w.click(w.cell(0, 0), PointerButton::Primary);
    press(&mut w, Key::Enter);
    assert_eq!(draft(&w), "'Q1 O''Brien'!A1");
    w.app.wb.fixture_sheet_mut(0).protection = Some(Default::default());
    w.click_label(tr("确定", "OK"));
    w.app.finish_csv_probe();
    untouched(&w);
    w.app.wb.fixture_sheet_mut(0).protection = None;
    w.app.ribbon_action("LinkSheet", &w.ctx);
    pick(&mut w);
    let old = w.app.doc_uid;
    w.app.new_document();
    w.settle();
    assert_ne!(old, w.app.doc_uid);
    assert!(w.app.dialogs.formula.link_dlg.is_none());
    assert!(w.app.wb.sources.is_empty() && w.app.app.csv_job.is_none());
    w.app.switch_tab(0);
    assert_eq!(old, w.app.doc_uid);
    assert_eq!((w.app.sheet_idx, w.app.sel), (0, (3, 4)));
    untouched(&w);
}

fn spark_location(w: &mut Window) {
    let x = w.label_position(tr("拾取", "Pick")).x;
    let y = w.label_position(tr("位置范围", "Location Range")).y;
    w.click(egui::pos2(x, y), PointerButton::Primary);
    w.settle();
    assert!(w.app.dialogs.picking_dialog_range());
    w.label_position(tr("拾取位置范围", "Select Location Range"));
}

#[test]
fn sparkline_picker_finishes_a_pending_cell_edit_before_opening() {
    let env = TestEnv::new("spark-pick-edit");
    let mut w = window(&env);
    w.app.begin_edit(Some("72".into()));
    w.app.ribbon_action("SparkWinLoss", &w.ctx);
    assert!(w.app.editing.is_none());
    assert_eq!(w.app.wb.sheet(0).value(3, 4), Value::Number(72.0));
    pick(&mut w);
    press(&mut w, Key::Escape);
    assert!(w.app.dialogs.cell_sheet.spark_dlg.is_some());
    w.click_label(tr("取消", "Cancel"));
    assert_eq!(w.app.undo.depth(), (1, 0));
    assert!(w.app.wb.sheet(0).sparklines.is_empty());
}

#[test]
fn sparkline_cross_sheet_data_and_local_locations_create_edit_undo_and_roundtrip() {
    let env = TestEnv::new("spark-pick-create");
    let mut w = window(&env);
    w.app.ribbon_action("SparkLine", &w.ctx);
    pick(&mut w);
    w.pointer(w.cell(1, 2), PointerButton::Primary, Some(true));
    w.pointer(w.cell(0, 0), PointerButton::Primary, Some(false));
    press(&mut w, Key::Enter);
    let d = w.app.dialogs.cell_sheet.spark_dlg.as_ref().unwrap();
    assert_eq!(d.source, "'Q1 O''Brien'!A1:C2");
    assert_eq!(d.location, "F4");
    spark_location(&mut w);
    w.pointer(w.cell(0, 3), PointerButton::Primary, Some(true));
    w.pointer(w.cell(1, 3), PointerButton::Primary, Some(false));
    w.click_label(tr("完成拾取", "Done"));
    assert_eq!(w.app.dialogs.cell_sheet.spark_dlg.as_ref().unwrap().location, "D1:D2");
    assert_eq!((w.app.sheet_idx, w.app.sel), (0, (3, 4)));
    untouched(&w);
    w.click_label(tr("确定", "OK"));
    let sparks = &w.app.wb.sheet(0).sparklines;
    assert_eq!(sparks.len(), 2);
    for (r, sp) in (0..2).zip(sparks) {
        assert_eq!((sp.r, sp.c, sp.rect), (r, 3, (r, 0, r, 2)));
        assert_eq!(sp.source_sheet.as_deref(), Some(SALES));
    }
    w.app.sel_end = (1, 3);
    w.app.ribbon_action("SparkEdit", &w.ctx);
    spark_location(&mut w);
    w.pointer(w.cell(0, 5), PointerButton::Primary, Some(true));
    w.pointer(w.cell(2, 5), PointerButton::Primary, Some(false));
    press(&mut w, Key::Enter);
    w.click_label(tr("确定", "OK"));
    assert!(w.app.dialogs.cell_sheet.spark_dlg.is_some());
    assert_eq!(w.app.undo.depth(), (1, 0));
    spark_location(&mut w);
    w.pointer(w.cell(0, 5), PointerButton::Primary, Some(true));
    w.pointer(w.cell(1, 5), PointerButton::Primary, Some(false));
    press(&mut w, Key::Enter);
    w.click_label(tr("确定", "OK"));
    assert_eq!(w.app.undo.depth(), (2, 0));
    w.app.do_undo(false);
    assert_eq!(w.app.wb.sheet(0).sparklines[0].c, 3);
    w.app.do_undo(true);
    let disk = w.ctrl_s_and_reopen(&env.path("link.xlsx"));
    assert_eq!(disk.sheet(0).sparklines.len(), 2);
    assert!(disk.sheet(0).sparklines.iter().all(|s| s.c == 5 && s.source_sheet.as_deref() == Some(SALES)));
}

#[test]
fn sparkline_moving_a_group_keeps_reverse_references_and_individual_styles() {
    let env = TestEnv::new("spark-pick-move");
    let mut w = window(&env);
    for r in 0..2 {
        w.app.wb.fixture_sheet_mut(0).sparklines.push(sheetcore::sparkline::Sparkline {
            r, c: 3, rect: (1 - r, 0, 1 - r, 2), high: r == 1, color: [10, 20, r as u8],
            ..Default::default()
        });
    }
    let before = w.app.wb.sheet(0).sparklines.clone();
    w.app.sel = (0, 3);
    w.app.sel_end = (1, 3);
    w.app.ribbon_action("SparkEdit", &w.ctx);
    spark_location(&mut w);
    w.pointer(w.cell(1, 5), PointerButton::Primary, Some(true));
    w.pointer(w.cell(0, 5), PointerButton::Primary, Some(false));
    press(&mut w, Key::Enter);
    w.click_label(tr("确定", "OK"));
    let mut expected = before.clone();
    for s in &mut expected {
        s.c = 5;
    }
    assert_eq!(w.app.wb.sheet(0).sparklines, expected);
    w.app.do_undo(false);
    assert_eq!(w.app.wb.sheet(0).sparklines, before);
}

#[test]
fn sparkline_location_rejects_other_sheet_and_oversize_and_stale_data_never_writes() {
    let env = TestEnv::new("spark-pick-cancel");
    let mut w = window(&env);
    w.app.ribbon_action("SparkColumn", &w.ctx);
    spark_location(&mut w);
    w.click_label(SALES);
    w.settle();
    assert_eq!(w.app.sheet_idx, 1);
    press(&mut w, Key::Enter);
    assert!(w.app.dialogs.picking_dialog_range());
    press(&mut w, Key::Escape);
    assert_eq!((w.app.sheet_idx, w.app.sel), (0, (3, 4)));
    assert_eq!(w.app.dialogs.cell_sheet.spark_dlg.as_ref().unwrap().location, "F4");
    w.frame(vec![Event::Text("5".into())]);
    let d = w.app.dialogs.cell_sheet.spark_dlg.as_ref().unwrap();
    assert!(d.source.is_empty() && d.location.contains('5'));
    spark_location(&mut w);
    w.click(w.cell(0, 0), PointerButton::Primary);
    w.app.sel_end = (4096, 0);
    press(&mut w, Key::Enter);
    assert!(w.app.dialogs.picking_dialog_range());
    w.click_label(tr("取消", "Cancel"));
    pick(&mut w);
    w.click(w.cell(0, 0), PointerButton::Primary);
    press(&mut w, Key::Enter);
    w.app.wb.sheets[1] = Sheet::new(SALES);
    w.click_label(tr("确定", "OK"));
    assert!(w.app.dialogs.cell_sheet.spark_dlg.is_some());
    assert!(w.app.wb.sheet(0).sparklines.is_empty());
    untouched(&w);
}
