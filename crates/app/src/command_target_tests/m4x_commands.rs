#![cfg(test)]

use super::*;

fn exercise(ui: &mut Window, action: &str) {
    match action {
        "tsv" => ui.app.clip_paste(false, Some("8".into())),
        "special" => ui.app.paste_special_apply_text(&ui.ctx, Some("8".into())),
        "visible" => ui.app.paste_values_visible_ext(Some("8".into()), None),
        "cell-color" => ui.app.filter_by_cell_fill_color(),
        "drag-break" => ui.app.move_page_break(true, 3, 6),
        "strip" => ui.app.clear_data_keep_formulas(),
        _ => ui.app.ribbon_action(action, &ui.ctx),
    }
}

#[test]
fn m4x_504_grid_commands_stop_before_rejected_or_unconfirmed_input() {
    let env = TestEnv::new("m4x-draft");
    for warning in [false, true] {
        for action in [
            "Paste",
            "PasteValues",
            "PasteValuesVisible",
            "PasteFormulas",
            "PasteFormulasNumFmt",
            "PasteTranspose",
            "PasteLink",
            "PasteSpecial",
            "PasteFormats",
            "tsv",
            "visible",
            "special",
            "ClearContent",
            "ClearFormat",
            "ClearValues",
            "ClearCfAndDv",
            "DvClearValidation",
            "CfClearSel",
            "ClearComments",
            "ClearHyperlinks",
            "strip",
            "SortAscending",
            "SortDescending",
            "MultiSort",
            "SortFilter",
            "Filter",
            "FilterByCell",
            "cell-color",
            "FilterReapply",
            "FilterClear",
            "fmt:0.0",
            "PercentStyle",
            "IncreaseDecimal",
            "NumberFormat:General",
            "BordersAll",
            "BorderOuter",
            "BorderDraw",
            "PrintAreaSet",
            "PrintAreaClear",
            "PageSetup",
            "PageMargins",
            "TogglePrintGridlines",
            "TogglePrintHeadings",
            "PageBreakInsert",
            "drag-break",
            "MaskPhone",
            "FormatNumberDialog",
            "MoreBorders",
            "FilterAdvanced",
        ] {
            let mut ui = Window::new(&env);
            let sh = ui.app.wb.sheet_mut(0);
            for (r, n) in [3., 8., 2.].into_iter().enumerate() {
                sh.set(r as u32, 0, number(n));
            }
            validate(sh, (0, 0), warning);
            sh.page.row_breaks = vec![3];
            sh.page.print_area = Some((1, 1, 3, 3));
            ui.app.sel_end = (2, 0);
            ui.settle();
            let before = (ui.app.undo.depth(), ui.app.wb.dirty, ui.app.doc_gen);
            let _ = ui.frame(vec![Event::Text("99".into())]);
            assert_eq!(ui.app.editing.as_ref().unwrap().buf, "99");
            exercise(&mut ui, action);
            if warning {
                assert_eq!(
                    ui.app.editor.dv_alert.as_ref().map(|e| e.buf.as_str()),
                    Some("99"),
                    "{action}"
                );
                exercise(&mut ui, action);
                assert_eq!(
                    ui.app.editor.dv_alert.as_ref().unwrap().buf,
                    "99",
                    "{action}"
                );
            } else {
                assert_eq!(ui.app.editing.as_ref().unwrap().buf, "99", "{action}");
            }
            assert_eq!(
                (ui.app.undo.depth(), ui.app.wb.dirty, ui.app.doc_gen),
                before,
                "{action}"
            );
            let sh = ui.app.wb.sheet(0);
            assert_eq!(sh.value(0, 0), Value::Number(3.), "{action}");
            assert_eq!(sh.dv.len(), 1, "{action}");
            assert_eq!(sh.page.row_breaks, [3], "{action}");
            assert_eq!(sh.page.print_area, Some((1, 1, 3, 3)), "{action}");
            assert_eq!(sh.style_of(0, 0), 0, "{action}");
            assert!(!ui.app.dialogs.page_setup.page_setup_open, "{action}");
            assert!(!ui.app.dialogs.cell_sheet.paste_special, "{action}");
            assert!(ui.app.dialogs.data.sort_warn_dlg.is_none(), "{action}");
        }
    }
}

#[test]
fn m4x_504_accepted_input_precedes_the_command_and_has_its_own_undo() {
    let env = TestEnv::new("m4x-draft-ok");
    for action in [
        "tsv",
        "ClearValues",
        "PercentStyle",
        "BordersAll",
        "PrintAreaSet",
        "drag-break",
    ] {
        let mut ui = Window::new(&env);
        let sh = ui.app.wb.sheet_mut(0);
        sh.set(0, 0, number(3.));
        sh.page.row_breaks = vec![3];
        validate(sh, (0, 0), false);
        ui.settle();
        let _ = ui.frame(vec![Event::Text("7".into())]);
        exercise(&mut ui, action);
        assert!(ui.app.editing.is_none(), "{action}");
        assert!(ui.app.apply_undo(false), "{action}");
        assert_eq!(
            ui.app.wb.sheet(0).value(0, 0),
            Value::Number(7.),
            "{action}"
        );
        assert!(ui.app.apply_undo(false));
        assert_eq!(ui.app.wb.sheet(0).value(0, 0), Value::Number(3.));
    }
}

#[test]
fn m4x_504_guest_cannot_publish_a_command_while_validation_waits() {
    let env = TestEnv::new("m4x-guest-draft");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = crate::data_reorder::sort_apps_with_baseline(&env, |book| {
        validate(book.sheet_mut(0), (0, 0), true);
    });
    guest.sel = (0, 0);
    guest.sel_end = guest.sel;
    guest.begin_edit(Some("99".into()));
    let before = (
        guest.doc.collab.peer.as_ref().unwrap().clock,
        guest.undo.depth(),
        guest.doc_gen,
    );
    guest.ribbon_action("ClearValues", &ctx);
    assert_eq!(guest.editor.dv_alert.as_ref().unwrap().buf, "99");
    for cmd in [
        "ClearCfAndDv",
        "SortAscending",
        "BordersAll",
        "PrintAreaSet",
        "tsv",
    ] {
        if cmd == "tsv" {
            guest.clip_paste(false, Some("7".into()));
        } else {
            guest.ribbon_action(cmd, &ctx);
        }
        assert_eq!(
            before,
            (
                guest.doc.collab.peer.as_ref().unwrap().clock,
                guest.undo.depth(),
                guest.doc_gen
            )
        );
    }
    guest.poll_net();
    host.poll_net();
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(2.));
    assert!(host.wb.sheet(0).page.print_area.is_none());
    assert_eq!(guest.editor.dv_alert.as_ref().unwrap().buf, "99");
}
