//! Whole-window checks of the shared input, suspended parent and return frame.
use super::*;
use crate::ui_kit::PickField;

fn begin(w: &mut Window, index: usize, expected: PickField) {
    fn collect(shape: &Shape, points: &mut Vec<Pos2>) {
        match shape {
            Shape::Text(t) if t.galley.text() == tr("拾取", "Pick") => {
                points.push(t.galley.rect.translate(t.pos.to_vec2()).center());
            }
            Shape::Vec(list) => {
                for s in list {
                    collect(s, points);
                }
            }
            _ => {}
        }
    }
    w.settle();
    let mut points = Vec::new();
    for s in w.frame(vec![]).shapes {
        collect(&s.shape, &mut points);
    }
    let pos = *points
        .get(index)
        .unwrap_or_else(|| panic!("{expected:?} at {index}, found {points:?}"));
    w.click(pos, PointerButton::Primary);
    w.settle();
    assert_eq!(
        w.app.dialogs.field_pick.as_ref().map(|p| p.field),
        Some(expected),
        "{points:?}"
    );
    assert!(!w.app.chrome.dialog_modal, "{expected:?}");
}

fn drag(w: &mut Window, a: (u32, u32), b: (u32, u32)) {
    w.pointer(w.cell(a.0, a.1), PointerButton::Primary, Some(true));
    w.pointer(w.cell(b.0, b.1), PointerButton::Primary, Some(false));
}

fn check_return(w: &Window) {
    assert!(!w.app.dialogs.picking_dialog_range());
    assert_eq!((w.app.sheet_idx, w.app.sel), (0, (3, 4)));
    untouched(w);
}

#[test]
fn picking_ignores_auto_repeat_and_invalidates_a_renamed_source_before_return() {
    let env = TestEnv::new("pick-stale");
    let mut w = window(&env);
    w.app.ribbon_action("Hyperlink", &w.ctx);
    w.app.dialogs.cell_sheet.hyper_dlg.as_mut().unwrap().fields.0 = "draft".into();
    for key in [Key::Escape, Key::Enter] {
        let event = |pressed: bool, repeat: bool| Event::Key {
            key,
            physical_key: Some(key),
            modifiers: Modifiers::NONE,
            pressed,
            repeat,
        };
        begin(&mut w, 0, PickField::Hyperlink);
        w.click_label(SALES);
        w.settle();
        w.click(w.cell(1, 2), PointerButton::Primary);
        w.frame(vec![event(true, false)]);
        if key == Key::Enter {
            w.app.wb.fixture_sheet_mut(1).name = "New name".into();
        }
        w.settle();
        w.frame(vec![event(true, true)]);
        w.frame(vec![event(false, false)]);
        w.settle();
        check_return(&w);
        assert_eq!(
            w.app.dialogs.cell_sheet.hyper_dlg.as_ref().unwrap().fields.0,
            "draft"
        );
    }
    press(&mut w, Key::Escape);
    assert!(w.app.dialogs.cell_sheet.hyper_dlg.is_none());
}

#[test]
fn compact_chart_wizard_accepts_a_reverse_drag_with_the_done_button() {
    let env = TestEnv::new("pick-wizard-small-window");
    let mut w = window(&env);
    w.viewport = egui::vec2(1092.0, 614.0);
    for r in 0..5 {
        for c in 0..3 {
            w.app.wb.fixture_sheet_mut(0).set(r, c, number(f64::from(10 * r + c + 1)));
        }
    }
    w.app.sel = (0, 0);
    w.app.sel_end = (4, 2);
    w.settle();
    w.app.ribbon_action("ChartWizard", &w.ctx);
    begin(&mut w, 0, PickField::ChartWizard);
    drag(&mut w, (3, 1), (0, 0));
    assert_eq!(w.app.sel_rect(), (0, 0, 3, 1));
    w.click_label(tr("完成拾取", "Done"));
    w.settle();
    assert!(!w.app.dialogs.picking_dialog_range());
    let wizard = w.app.chart_studio.wizard.as_ref().unwrap();
    assert_eq!(wizard.source_text, "A1:B4");
    assert_eq!(wizard.source_rect, (0, 0, 3, 1));
    assert_eq!(w.app.sel_rect(), (0, 0, 4, 2));
    assert!(w.app.wb.sheet(0).charts.is_empty());
    untouched(&w);
}

#[test]
fn switching_workbooks_restores_the_view_and_drops_the_chart_wizard() {
    let env = TestEnv::new("pick-wizard-switch");
    let mut w = window(&env);
    // The wizard requires a data region. Keep E4 as the active cell.
    w.app.wb.fixture_sheet_mut(0).set(4, 4, number(101.0));
    w.app.sel_end = (4, 4);
    assert_eq!(w.app.sel_rect(), (3, 4, 4, 4));
    w.app.ribbon_action("ChartWizard", &w.ctx);
    assert!(w.app.chart_studio.wizard.is_some(), "{}", w.app.status);
    begin(&mut w, 0, PickField::ChartWizard);
    w.click_label(SALES);
    w.settle();
    w.click(w.cell(1, 2), PointerButton::Primary);
    assert_eq!(w.app.sheet_idx, 1);
    w.app.new_document();
    w.settle();
    assert!(w.app.chart_studio.wizard.is_none() && !w.app.dialogs.picking_dialog_range());
    w.app.switch_tab(0);
    check_return(&w);
    assert_eq!(w.app.sel_rect(), (3, 4, 4, 4));
}

#[test]
fn validation_list_cross_sheet_pick_preserves_target_and_commits_once() {
    let env = TestEnv::new("pick-dv-source");
    let mut w = window(&env);
    w.app.ribbon_action("DataValidation", &w.ctx);
    w.app.dialogs.data.dv_edit.as_mut().unwrap().kind = sheetcore::dv::DvKind::List;
    begin(&mut w, 0, PickField::ValidationList);
    w.click_label(SALES);
    w.settle();
    drag(&mut w, (1, 0), (0, 0));
    press(&mut w, Key::Enter);
    check_return(&w);
    let d = w.app.dialogs.data.dv_edit.as_ref().unwrap();
    assert_eq!(d.f1, "'Q1 O''Brien'!$A$1:$A$2");
    w.click_label(tr("确定", "OK"));
    w.settle();
    assert!(w.app.dialogs.data.dv_edit.is_none(), "{}", w.app.status);
    assert_eq!(w.app.undo.depth(), (1, 0));
    let disk = w.ctrl_s_and_reopen(&env.path("link.xlsx"));
    let rule = sheetcore::dv::find(&disk.sheet(0).dv, 3, 4).unwrap();
    assert_eq!(
        sheetcore::dv::list_items_wb(&disk, 0, rule, 3, 4).unwrap()[0],
        "11"
    );
    assert!(disk.sheet(1).dv.is_empty());
    w.app.do_undo(false);
    assert!(w.app.wb.sheet(0).dv.is_empty());
}

#[test]
fn hyperlink_and_name_pick_preserve_quoted_sheet_names_and_cancelled_text() {
    let env = TestEnv::new("pick-names");
    let mut w = window(&env);
    w.app.ribbon_action("Hyperlink", &w.ctx);
    w.app.dialogs.cell_sheet.hyper_dlg.as_mut().unwrap().fields.0 = "https://example.org".into();
    begin(&mut w, 0, PickField::Hyperlink);
    press(&mut w, Key::Escape);
    assert_eq!(
        w.app.dialogs.cell_sheet.hyper_dlg.as_ref().unwrap().fields.0,
        "https://example.org"
    );
    begin(&mut w, 0, PickField::Hyperlink);
    w.click_label(SALES);
    w.settle();
    w.click(w.cell(1, 2), PointerButton::Primary);
    w.click_label(tr("完成拾取", "Done"));
    w.settle();
    check_return(&w);
    assert_eq!(
        w.app.dialogs.cell_sheet.hyper_dlg.as_ref().unwrap().fields.0,
        "#'Q1 O''Brien'!C2"
    );
    w.click_label(tr("取消", "Cancel"));
    w.app.ribbon_action("NameManager", &w.ctx);
    begin(&mut w, 0, PickField::NameRefers);
    w.click_label(SALES);
    w.settle();
    drag(&mut w, (1, 2), (0, 0));
    press(&mut w, Key::Enter);
    check_return(&w);
    assert_eq!(w.app.dialogs.formula.name_refers, "'Q1 O''Brien'!$A$1:$C$2");
}

#[test]
fn cascade_pick_updates_sheet_and_each_address_but_not_other_fields() {
    let env = TestEnv::new("pick-cascade");
    let mut w = window(&env);
    w.app.ribbon_action("CascadeDropdownWizard", &w.ctx);
    let d = w.app.dialogs.data.cascade_dv_wizard.as_mut().unwrap();
    d.level_count = 3;
    d.layout = sheetcore::cascade_dv::CascadeDataLayout::GroupedColumns;
    d.helper_mode = crate::cascade_dv_ui::HelperStorageMode::ExistingArea;
    begin(&mut w, 0, PickField::CascadeSource);
    w.click_label(SALES);
    w.settle();
    drag(&mut w, (1, 2), (0, 0));
    press(&mut w, Key::Enter);
    check_return(&w);
    begin(&mut w, 0, PickField::CascadeSource);
    assert_eq!(w.app.sheet_idx, 1);
    press(&mut w, Key::Escape);
    for (i, field) in [
        PickField::CascadeGroup,
        PickField::CascadeFirst,
        PickField::CascadeSecond,
        PickField::CascadeThird,
        PickField::CascadeHelper,
    ]
    .into_iter()
    .enumerate()
    {
        begin(&mut w, i + 1, field);
        if field == PickField::CascadeFirst {
            drag(&mut w, (1, 0), (2, 1));
            press(&mut w, Key::Enter);
            assert!(w.app.dialogs.picking_dialog_range());
        }
        let c = i as u32 + 6;
        if field == PickField::CascadeHelper {
            w.click(w.cell(2, c), PointerButton::Primary);
        } else {
            drag(&mut w, (1, c), (6, c));
        }
        press(&mut w, Key::Enter);
        check_return(&w);
    }
    let d = w.app.dialogs.data.cascade_dv_wizard.as_ref().unwrap();
    assert_eq!((d.source_sheet, d.source_range_text.as_str()), (1, "A1:C2"));
    assert_eq!(
        (d.source_l23_sheet, d.source_l23_range_text.as_str()),
        (0, "G2:G7")
    );
    assert_eq!(
        (
            d.target_l1_text.as_str(),
            d.target_l2_text.as_str(),
            d.target_l3_text.as_str()
        ),
        ("H2:H7", "I2:I7", "J2:J7")
    );
    assert_eq!(d.helper_area_start, "K3");
}

#[test]
fn local_pick_rejects_wrong_sheet_and_multiple_cells_and_expires_on_doc_switch() {
    let env = TestEnv::new("pick-goal");
    let mut w = window(&env);
    w.app.ribbon_action("GoalSeek", &w.ctx);
    begin(&mut w, 1, PickField::GoalInput);
    w.click_label(SALES);
    w.settle();
    press(&mut w, Key::Enter);
    assert!(w.app.dialogs.picking_dialog_range());
    press(&mut w, Key::Escape);
    check_return(&w);
    begin(&mut w, 1, PickField::GoalInput);
    drag(&mut w, (1, 0), (2, 2));
    press(&mut w, Key::Enter);
    assert!(w.app.dialogs.picking_dialog_range());
    w.click(w.cell(1, 0), PointerButton::Primary);
    press(&mut w, Key::Enter);
    check_return(&w);
    assert_eq!(w.app.dialogs.what_if.goal_input, "A2");
    assert_eq!(w.app.dialogs.what_if.goal_target, "E4");
    begin(&mut w, 0, PickField::GoalTarget);
    w.click(w.cell(0, 0), PointerButton::Primary);
    w.app.new_document();
    w.settle();
    assert!(!w.app.dialogs.what_if.goal_dlg && !w.app.dialogs.picking_dialog_range());
    w.app.switch_tab(0);
    check_return(&w);
}

#[test]
fn ctrl_picks_and_column_labels_match_their_consumers() {
    let env = TestEnv::new("pick-multiple");
    let mut w = window(&env);
    w.app.ribbon_action("ScenarioManager", &w.ctx);
    begin(&mut w, 1, PickField::ScenarioResults);
    drag(&mut w, (1, 0), (0, 0));
    let pos = w.cell(2, 3);
    for pressed in [true, false] {
        w.frame(vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::CTRL | Modifiers::COMMAND,
            },
        ]);
    }
    press(&mut w, Key::Enter);
    check_return(&w);
    assert_eq!(w.app.dialogs.what_if.scen_result, "A1:A2 D3");
    w.app.dialogs.what_if.scen_dlg = false;
    w.app.ribbon_action("Subtotal", &w.ctx);
    begin(&mut w, 2, PickField::SubtotalColumns);
    drag(&mut w, (2, 4), (4, 1));
    press(&mut w, Key::Enter);
    check_return(&w);
    assert_eq!(w.app.dialogs.data.st_dlg.as_ref().unwrap().value_cols, "B,C,D,E");
    assert_eq!(
        PickField::SolverVariables
            .format_areas(&[(0, 0, 1, 0), (1, 2, 1, 2)])
            .unwrap(),
        "A1:A2,C2"
    );
    for (field, limit) in [
        (PickField::ScenarioResults, 32),
        (PickField::SolverVariables, 1024),
    ] {
        assert!(field.format_areas(&[(0, 0, limit - 1, 0), (3, 0, 8, 0)]).is_ok());
        assert!(field.format_areas(&[(0, 0, limit, 0)]).is_err());
        assert!(field.format_areas(&[(0, 0, 1_048_575, 16_383)]).is_err());
    }
}

#[test]
fn manage_uses_the_coordinate_not_the_source_sheet_name() {
    let env = TestEnv::new("pick-manage");
    let mut w = window(&env);
    w.app.ribbon_action("ManageWorksheets", &w.ctx);
    w.click_label(tr("单元格内容", "From Cell"));
    begin(&mut w, 0, PickField::RenameCell);
    w.click_label(SALES);
    w.settle();
    w.click(w.cell(1, 2), PointerButton::Primary);
    press(&mut w, Key::Enter);
    check_return(&w);
    w.label_position("C2");
    assert!(w.app.dialogs.data.wps_data_dialog.is_some());
}
