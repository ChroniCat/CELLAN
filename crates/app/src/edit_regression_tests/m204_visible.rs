#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use crate::test_env::FixtureSheets as _;
// Child of edit_regression_tests.rs. F20 and the F18 repeat-action controls.
use super::*;
use crate::test_env::TestEnv;

fn sheet(ctx: &egui::Context) -> Box<SheetApp> {
    crate::clear_test_clipboard();
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.prefs.name_onboarded = true;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    a
}

// #366. Deliberately load a real sheetFormatPr instead of merely injecting hidden flags.
#[test]
fn visible_paste_reads_default_zero_and_explicit_row_height_from_xlsx() {
    use sheetcore::{fixups, xlsx};
    let env = TestEnv::new("m204-zero");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["default-zero", "manual", "all"] {
        for last in [0, 2] {
            let ctx = egui::Context::default();
            let mut a = sheet(&ctx);
            let p = env.path(&format!("{mode}-{last}.xlsx"));
            xlsx::save_atomic(&p, &a.wb).unwrap();
            let zero = u8::from(mode == "default-zero");
            let hidden = if mode == "manual" {
                r#" hidden="1""#
            } else {
                ""
            };
            let xml = format!(
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
              <dimension ref="A1:A3"/><sheetFormatPr defaultRowHeight="15" zeroHeight="{zero}"/>
              <sheetData>
                <row r="1" ht="15" customHeight="1"><c r="A1"><v>11</v></c></row>
                <row r="2"{hidden}><c r="A2"><v>99</v></c></row>
                <row r="3" ht="15" customHeight="1"><c r="A3"><v>33</v></c></row>
              </sheetData></worksheet>"#
            );
            fixups::write_parts(&p, &[("xl/worksheets/sheet1.xml".into(), xml.into_bytes())])
                .unwrap();
            a.wb = xlsx::load(&p).unwrap();
            a.sel = (0, 0);
            a.sel_end = (last, 0);
            let (_, rows) = a.view_axes();
            assert_eq!(rows.size(1) > 0., mode == "all");
            assert!(rows.size(0) > 0. && rows.size(2) > 0.);
            // Ordinary three-row selection with a two-row payload can have a different
            // mismatch policy. Test the positive contiguous control from a single anchor.
            if last != 0 && mode == "all" {
                continue;
            }
            a.paste_values_visible_ext(Some("1\n2\n".into()), None);
            let values = |w: &Workbook| [0, 1, 2].map(|r| w.sheet(0).value(r, 0));
            let expected = if mode == "all" {
                [1., 2., 33.]
            } else {
                [1., 99., 2.]
            };
            assert_eq!(values(&a.wb), expected.map(Value::Number), "{}", a.status);
            assert_eq!(a.undo.depth(), (1, 0));
            let out = env.path(&format!("{mode}-{last}-saved.xlsx"));
            xlsx::save_atomic(&out, &a.wb).unwrap();
            env.retain_xlsx(
                &format!("04-{}", out.file_stem().unwrap().to_str().unwrap()),
                &out,
            );
            assert_eq!(
                values(&xlsx::load(&out).unwrap()),
                expected.map(Value::Number)
            );
            a.do_undo(false);
            assert_eq!(values(&a.wb), [11., 99., 33.].map(Value::Number));
        }
    }
}

// #597. Explicitly empty projections cannot silently become a new single anchor.
#[test]
fn fully_filtered_paste_never_escapes_the_selected_range() {
    let env = TestEnv::new("m204-empty");
    env.sc("SC_AUTO_SHARE", "0");
    for reverse in [false, true] {
        for all_filtered in [false, true] {
            let ctx = egui::Context::default();
            let mut a = sheet(&ctx);
            let s = a.wb.fixture_sheet_mut(0);
            s.hidden_rows.insert(1);
            if all_filtered {
                s.hidden_rows.insert(2);
            }
            s.set(1, 0, number(18.));
            s.set(2, 0, number(19.));
            s.set(3, 0, number(777.));
            s.set(0, 2, number(22.));
            a.sel = (0, 2);
            a.sel_end = a.sel;
            a.clip_copy(false, &ctx);
            a.sel = (if reverse { 2 } else { 1 }, 0);
            a.sel_end = (if reverse { 1 } else { 2 }, 0);
            let state = (a.doc_gen, a.wb.dirty, a.undo.depth());
            a.clip_paste(false, None);
            let s = a.wb.sheet(0);
            assert_eq!(s.value(3, 0), Value::Number(777.), "{}", a.status);
            assert_eq!(s.value(1, 0), Value::Number(18.));
            assert_eq!(
                s.value(2, 0),
                Value::Number(if all_filtered { 19. } else { 22. })
            );
            crate::edit_regression_tests::m204_probe_file(
                &env,
                &a.wb,
                &format!("filtered-{reverse}-{all_filtered}"),
            );
            if all_filtered {
                assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), state);
            } else {
                assert_eq!(a.undo.depth(), (1, 0));
                a.do_undo(false);
                assert_eq!(a.wb.sheet(0).value(2, 0), Value::Number(19.));
            }
        }
    }
}

// #587. Isolate from fast smoke tests. The bound is on dense indices, not the number
// of business records. Check the launch/finish path without requiring a particular strategy.
#[test]
fn filtered_tsv_keeps_logical_offsets_across_dense_index_boundary() {
    let env = TestEnv::new("m204-tsv");
    env.sc("SC_AUTO_SHARE", "0");
    for count in [500_000u32, 500_001] {
        let mut a = sheet(&egui::Context::default());
        a.sel = (0, 0);
        a.sel_end = a.sel;
        let s = a.wb.fixture_sheet_mut(0);
        s.hidden_rows.insert(1);
        s.set(1, 0, number(99.));
        s.set(count - 1, 0, number(7.));
        s.set(count, 0, number(8.));
        let tsv = format!("11\n22\n{}55", "\n".repeat(count as usize - 3));
        crate::set_test_clipboard(&tsv);
        a.clip_paste(false, Some(tsv));
        let start = std::time::Instant::now();
        while a.clipboard.bg_paste.is_some() {
            assert!(
                start.elapsed().as_secs() < 60,
                "paste completion, {}",
                a.status
            );
            a.poll_background_paste();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        let sample = |w: &Workbook| [0, 1, 2, count - 1, count].map(|r| w.sheet(0).value(r, 0));
        assert_eq!(
            sample(&a.wb),
            [
                Value::Number(11.),
                Value::Number(99.),
                Value::Number(22.),
                Value::Empty,
                Value::Number(55.)
            ],
            "{}",
            a.status
        );
        assert_eq!(a.undo.depth(), (1, 0));
        let out = env.path(&format!("paste-{count}.xlsx"));
        sheetcore::xlsx::save_atomic(&out, &a.wb).unwrap();
        env.retain_xlsx(
            &format!("04-{}", out.file_stem().unwrap().to_str().unwrap()),
            &out,
        );
        assert_eq!(sample(&sheetcore::xlsx::load(&out).unwrap()), sample(&a.wb));
        a.do_undo(false);
        assert_eq!(
            sample(&a.wb),
            [
                Value::Empty,
                Value::Number(99.),
                Value::Empty,
                Value::Number(7.),
                Value::Number(8.)
            ]
        );
    }
}

// #60. Preserve the small-path convention: physical offset from the original target.
#[test]
fn painter_keeps_one_origin_when_a_visible_strip_crosses_the_cow_boundary() {
    use sheetcore::style::CellStyle;
    let env = TestEnv::new("m204-painter");
    env.sc("SC_AUTO_SHARE", "0");
    for height in [16_385, 16_386] {
        let mut a = sheet(&egui::Context::default());
        let red = a.wb.styles.intern(CellStyle {
            fill: Some([255, 0, 0]),
            ..Default::default()
        });
        let blue = a.wb.styles.intern(CellStyle {
            fill: Some([0, 0, 255]),
            ..Default::default()
        });
        a.wb.fixture_sheet_mut(0).hidden_rows.insert(2);
        a.sel = (0, 0);
        a.sel_end = (height - 1, 0);
        a.clipboard.format_painter = Some(FormatPainter {
            rect: (0, 1, 1, 1),
            styles: vec![vec![red], vec![blue]],
            merges: vec![],
            cf_blocks: vec![],
            cf_dxfs: vec![],
            continuous: false,
            wb_epoch: a.workspace.wb_epoch,
            sheet: 0,
        });
        a.apply_format_painter();
        let ids = |w: &Workbook| [0, 1, 2, 3, 4, 5].map(|r| w.sheet(0).style_of(r, 0));
        assert_eq!(ids(&a.wb), [red, blue, 0, blue, red, blue], "{}", a.status);
        assert_eq!(a.wb.sheet(0).style_of(height, 0), 0);
        assert_eq!(a.undo.depth(), (1, 0));
        a.do_undo(false);
        assert_eq!(ids(&a.wb), [0; 6]);
        a.do_undo(true);
        assert_eq!(ids(&a.wb), [red, blue, 0, blue, red, blue]);
    }
}

#[test]
fn filtered_delete_keeps_the_previous_repeat_action() {
    check_repeat_after_filter(&["baseline", "DeleteRow"]);
}

#[test]
fn filtered_currency_keeps_the_previous_repeat_action() {
    check_repeat_after_filter(&["CurrencyCur:CNY"]);
}

fn check_repeat_after_filter(commands: &[&str]) {
    let env = TestEnv::new("m204-repeat");
    let _lang = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    for &cmd in commands {
        let ctx = egui::Context::default();
        let mut a = sheet(&ctx);
        let s = a.wb.fixture_sheet_mut(0);
        s.set(0, 0, text("Amount"));
        for (r, v) in [111., 222., 333., 444., 555.].into_iter().enumerate() {
            s.set(1 + r as u32, 0, number(v));
        }
        let mut f = sheetcore::sort_filter::Filter::new(0, 0, 5, 0);
        f.allows.insert(
            0,
            ["333".into(), "444".into(), "555".into()]
                .into_iter()
                .collect(),
        );
        s.filter = Some(f);
        a.recalc_filter_hidden_on(0);
        for _ in 0..4 {
            ui_frame(&mut a, &ctx, vec![]);
        }
        a.ribbon_action("Bold", &ctx);
        assert_eq!(a.undo.depth(), (1, 0));
        a.editor.name_buf = "A2:A3".into();
        a.goto_name();
        ui_frame(&mut a, &ctx, vec![]);
        assert_eq!(a.sel_rect(), (1, 0, 2, 0));
        assert!([1, 2].iter().all(|r| a.wb.sheet(0).hidden_rows.contains(r)));
        let before = (a.doc_gen, a.undo.depth());
        if cmd != "baseline" {
            a.ribbon_action(cmd, &ctx);
        }
        let was_reported_as_applied = a.status.contains("已应用货币格式")
            || a.status.to_ascii_lowercase().contains("applied currency");
        assert_eq!((a.doc_gen, a.undo.depth()), before);
        a.editor.name_buf = "A5".into();
        a.goto_name();
        ui_frame(&mut a, &ctx, vec![]);
        assert_eq!(a.sel, (4, 0));
        ui_frame(&mut a, &ctx, vec![key_event(egui::Key::F4, false)]);
        let dest = env.path(&format!("f4-{}.xlsx", cmd.replace(':', "-")));
        sheetcore::xlsx::save_atomic(&dest, &a.wb).unwrap();
        env.retain_xlsx(
            &format!("04-{}", dest.file_stem().unwrap().to_str().unwrap()),
            &dest,
        );
        let disk = sheetcore::xlsx::load(&dest).unwrap();
        for w in [&a.wb, &disk] {
            assert_eq!(w.sheet(0).value(4, 0), Value::Number(444.));
            assert!(
                w.styles.get(w.sheet(0).style_of(4, 0)).bold,
                "{cmd} {}",
                a.status
            );
        }
        assert_eq!(a.undo.depth(), (2, 0));
        if cmd == "CurrencyCur:CNY" {
            assert!(!was_reported_as_applied);
        }
    }
}
