#![cfg(test)]

use super::*;

#[test]
fn m4x_1486_copy_and_values_paste_wait_for_adoption_then_write_new_value() {
    let env = TestEnv::new("m4x-value-copy");
    let ctx = egui::Context::default();
    let mut app = sales(&ctx, 18_000);
    change_price(&mut app, 17_999);
    assert!(app.tasks.recalc_pending());
    for action in ["CopyValuesText", "Cut"] {
        app.ribbon_action(action, &ctx);
        assert!(app.clipboard.clip.is_none(), "{action}");
        assert!(app.status.contains("计算") || app.status.contains("calculat"));
    }
    let src = app.sel;
    for end in [(1_048_575, 1), src] {
        app.sel_end = end;
        app.ribbon_action("Copy", &ctx);
        assert!(app.clipboard.clip_outline.inputs_only);
        assert!(app.clipboard.clipboard_owner.is_none() && app.clipboard.clip_stamp.is_none());
        assert!(app.status.contains("计算") || app.status.contains("calculat"));
        assert!(!app.clipboard_values_ready());
    }
    settle(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(17_999, 1), Value::Number(60.));
    app.sel = (2, 4);
    app.sel_end = app.sel;
    let before = (app.undo.depth(), app.doc_gen);
    for action in ["PasteValues", "PasteValuesVisible", "PasteValuesNumFmt", "PasteValuesSourceFmt"] {
        app.ribbon_action(action, &ctx);
        assert_eq!((app.undo.depth(), app.doc_gen), before, "{action}");
        assert!(app.status.contains("重新复制") || app.status.contains("Copy again"));
    }
    assert_eq!(app.wb.sheet(0).value(2, 4), Value::Empty);
    app.paste_as_picture(&ctx);
    assert_eq!((app.undo.depth(), app.doc_gen), before);
    assert!(app.wb.sheet(0).pictures.is_empty());
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheet(0).formula_of(2, 4), app.wb.sheet(0).formula_of(src.0, src.1));
    assert!(app.editor.last_paste.is_none(), "the badge must not offer the old cached value");
    settle(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(2, 4), Value::Number(60.));
    app.do_undo(false);
    settle(&mut app, &ctx);
    app.sel = src;
    app.sel_end = app.sel;
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clip.is_some());
    assert!(!app.clipboard.clip_outline.inputs_only);
    app.sel = (2, 4);
    app.sel_end = app.sel;
    let before = (app.undo.depth(), app.doc_gen);
    app.wb.calc_pending = true;
    for action in [
        "PasteValues",
        "PasteValuesVisible",
        "PasteValuesNumFmt",
        "PasteValuesSourceFmt",
    ] {
        app.status.clear();
        app.ribbon_action(action, &ctx);
        assert!(app.status.contains("F9"), "{action} {}", app.status);
        assert_eq!((app.undo.depth(), app.doc_gen), before);
    }
    app.clip_paste(true, None);
    for kind in [1, 6] {
        app.dialogs.cell_sheet.ps_kind = kind;
        app.paste_special_apply_text(&ctx, None);
    }
    assert_eq!((app.undo.depth(), app.doc_gen), before);
    assert_eq!(app.wb.sheet(0).value(2, 4), Value::Empty);
    app.wb.calc_pending = false;
    app.apply_wps_paste_variant_rich(crate::wps_menus::PasteMode::Values, None, None);
    assert_eq!(
        app.wb.sheet(0).value(2, 4),
        Value::Number(60.),
        "{}",
        app.status
    );
    let path = env.path("values.xlsx");
    xlsx::save_atomic(&path, &app.wb).unwrap();
    let wb = xlsx::load(&path).unwrap();
    assert!(wb.sheet(0).formula_of(2, 4).is_none());
    assert_eq!(wb.sheet(0).value(2, 4), Value::Number(60.));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(2, 4), Value::Empty);
}

#[test]
fn m4x_1486_external_arithmetic_waits_for_destination_and_manual_keeps_cache() {
    let _env = TestEnv::new("m4x-arithmetic");
    let ctx = egui::Context::default();
    let mut app = sales(&ctx, 18_000);
    change_price(&mut app, 17_999);
    let before = (app.undo.depth(), app.doc_gen);
    let seeds = app.tasks.dirty_recalc_seeds.clone();
    for action in [
        "PasteValues",
        "PasteValuesVisible",
        "PasteValuesNumFmt",
        "PasteValuesSourceFmt",
    ] {
        app.status.clear();
        app.ribbon_action(action, &ctx);
        assert!(
            app.status.contains("计算") || app.status.contains("calculat"),
            "{action}: {}",
            app.status
        );
        assert_eq!((app.undo.depth(), app.doc_gen), before);
        assert_eq!(app.tasks.dirty_recalc_seeds, seeds);
    }
    for op in 1..=4 {
        app.dialogs.cell_sheet.ps_op = op;
        app.paste_special_apply_text(&ctx, Some("2".into()));
        assert_eq!((app.undo.depth(), app.doc_gen), before);
        assert_eq!(app.tasks.dirty_recalc_seeds, seeds);
        assert!(app.wb.sheet(0).formula_of(17_999, 1).is_some());
    }
    settle(&mut app, &ctx);
    app.dialogs.cell_sheet.ps_op = 1;
    app.paste_special_apply_text(&ctx, Some("2".into()));
    assert_eq!(
        app.wb.sheet(0).value(17_999, 1),
        Value::Number(62.),
        "{}",
        app.status
    );
    app.do_undo(false);
    app.doc.calc.manual_calc = true;
    app.wb.calc_pending = true;
    app.copy_values_text_only(&ctx);
    assert!(app.clipboard.clip.is_some());
}

#[test]
fn m4x_1486_masking_blocks_mixed_formula_batch_and_allows_literals() {
    let _env = TestEnv::new("m4x-mask");
    let ctx = egui::Context::default();
    for (action, text) in [
        ("MaskPhone", "13812345678"),
        ("MaskCard", "6222123456781234"),
    ] {
        let mut app = sales(&ctx, 1);
        let sh = app.wb.sheet_mut(0);
        for r in 0..=1 {
            sh.set(
                r,
                0,
                Cell {
                    value: Value::Text(text.into()),
                    formula: (r == 1).then(|| "=A1".into()),
                },
            );
        }
        app.sel_end = (1, 0);
        app.wb.calc_pending = true;
        let before = (app.undo.depth(), app.doc_gen);
        app.ribbon_action(action, &ctx);
        assert_eq!((app.undo.depth(), app.doc_gen), before);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text(text.into()));
        assert!(app.wb.sheet(0).formula_of(1, 0).is_some());
        app.sel_end = app.sel;
        app.ribbon_action(action, &ctx);
        assert!(
            matches!(app.wb.sheet(0).value(0,0), Value::Text(s) if s.contains('*')),
            "{}",
            app.status
        );
    }
}
