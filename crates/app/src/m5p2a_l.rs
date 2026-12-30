#![cfg(test)]

use super::*;
use sheetcore::{
    Cell, Value,
    dv::{self, DataValidation, DvKind},
};
fn number(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}
fn app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a
}
fn labels(out: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
    fn take(shape: &egui::Shape, v: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Text(t) => v.push((
                t.galley.text().into(),
                t.galley.rect.translate(t.pos.to_vec2()).center(),
            )),
            egui::Shape::Vec(x) => {
                for j in x {
                    take(j, v)
                }
            }
            _ => {}
        }
    }
    let mut got = vec![];
    for s in &out.shapes {
        take(&s.shape, &mut got);
    }
    got
}
fn frame(
    a: &mut SheetApp,
    ctx: &egui::Context,
    cf: bool,
    events: Vec<egui::Event>,
) -> egui::FullOutput {
    ctx.run(
        egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280., 940.),
            )),
            ..Default::default()
        },
        |ctx| {
            if cf {
                a.draw_cf_rule_dlg(ctx)
            } else {
                a.dv_dialog(ctx)
            }
        },
    )
}
fn choose(a: &mut SheetApp, ctx: &egui::Context, cf: bool, label: &str) {
    for _ in 0..3 {
        let _ = frame(a, ctx, cf, vec![]);
    }
    let items = labels(&frame(a, ctx, cf, vec![]));
    let pos = items
        .iter()
        .find(|t| t.0 == label)
        .unwrap_or_else(|| panic!("missing {label} {items:?}"))
        .1;
    let _ = frame(a, ctx, cf, vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        let _ = frame(
            a,
            ctx,
            cf,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pressed,
                    pos,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
}
#[test]
fn m5p2a_l_971_color_scale_labels_match_reopened_low_and_high_colors() {
    let env = crate::test_env::TestEnv::new("qccf-scale");
    for label in ["绿-黄-红（高值绿）", "红-黄-绿（低值绿）"] {
        let ctx = egui::Context::default();
        let mut a = app(&ctx);
        for r in 0..3 {
            a.wb.sheets[0].set(r, 0, number((r * 50) as f64));
        }
        a.sel = (0, 0);
        a.sel_end = (2, 0);
        a.open_cf_rule_dlg(crate::wps_menus::CfRuleOp::ColorScale);
        choose(&mut a, &ctx, true, label);
        choose(&mut a, &ctx, true, "确定");
        let path = env.path("scale.xlsx");
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        let disk = sheetcore::xlsx::load(&path).unwrap();

        let sh = disk.sheet(0);
        let mut stats = sheetcore::cf::CfStats::default();
        sheetcore::cf::refresh_stats(sh, &mut stats);
        let colors = [0, 1, 2].map(|r| {
            sheetcore::cf::overlay_at(&sh.cf, &stats, sh, r, 0, |_, _, _| false)
                .fill
                .unwrap()
        });
        let (red, green) = ([248, 105, 107], [99, 190, 123]);
        let (low, high) = if label.contains("高值绿") {
            (red, green)
        } else {
            (green, red)
        };
        assert_eq!((colors[0], colors[2]), (low, high), "{label}");
        assert_eq!(colors[1], [255, 235, 132]);
    }
}
#[test]
fn m5p2a_l_1018_input_message_can_be_created_edited_and_undone() {
    let _env = crate::test_env::TestEnv::new("qccf-prompt");
    for original in [false, true] {
        let ctx = egui::Context::default();
        let mut a = app(&ctx);
        if original {
            a.wb.sheets[0].dv.push(DataValidation {
                ranges: vec![(0, 0, 0, 0)],
                kind: DvKind::Any,
                prompt_title: "原提示".into(),
                prompt_msg: "输入".into(),
                ..Default::default()
            });
        }
        a.sel = (0, 0);
        a.sel_end = a.sel;
        a.open_dv_dialog();
        let draft = a.dialogs.data.dv_edit.as_mut().unwrap();
        draft.prompt_title = "新提示".into();
        draft.prompt_msg = "请输入".into();
        draft.show_prompt = true;
        choose(&mut a, &ctx, false, "确定");

        assert!(a.dialogs.data.dv_edit.is_none());
        let d = dv::find(&a.wb.sheet(0).dv, 0, 0).expect("missing input message");
        assert!(d.show_prompt && d.prompt_title == "新提示" && d.prompt_msg == "请输入");
        assert_eq!(a.undo.depth().0, 1);
        a.do_undo(false);
        assert_eq!(
            a.wb.sheet(0).dv.first().map(|d| d.prompt_title.as_str()),
            original.then_some("原提示")
        );
        a.do_undo(true);
        let p = _env.path(&format!("{original}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        assert_eq!(
            sheetcore::xlsx::load(&p).unwrap().sheet(0).dv[0].prompt_msg,
            "请输入"
        );
    }
}
#[test]
fn m5p2a_l_416_circle_the_same_rule_as_cell_entry_after_reopening() {
    let env = crate::test_env::TestEnv::new("ocr-cir04-rules");
    let ctx = egui::Context::default();
    for (idx, (mode, typed, fmt)) in [
        ("two", "甲", "General"),
        ("reverse", "丙", "General"),
        ("single", "甲", "General"),
        ("split", "甲", "General"),
        ("pct", "13%", "0%"),
        ("date", "2025-01-01", "yyyy-mm-dd"),
        ("raw", "13", "General"),
    ]
    .iter()
    .copied()
    .enumerate()
    {
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        let mut st = a.wb.styles.get(0).clone();
        st.format = fmt.into();
        let sid = a.wb.styles.intern(st);
        let s = a.wb.sheet_mut(0);
        s.set_style(0, 0, sid);
        let rule = |range, options: &str| dv::DataValidation {
            ranges: vec![range],
            kind: dv::DvKind::List,
            f1: format!("\"{options}\""),
            show_error: true,
            ..Default::default()
        };
        let first = if matches!(mode, "pct" | "date" | "raw") {
            format!("{typed},abc")
        } else {
            "甲,乙".into()
        };
        s.dv.push(rule((0, 0, 0, 0), &first));
        if matches!(mode, "two" | "reverse" | "split") {
            s.dv.push(rule(((mode == "split") as u32, 0, 1, 0), "丙,丁"));
        }
        if mode == "reverse" {
            s.dv.reverse();
        }
        s.dv_dirty = true;
        let p = env.path(&format!("test{idx}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        a.wb = sheetcore::xlsx::load(&p).unwrap();
        a.sel = (0, 0);
        a.sel_end = a.sel;
        a.begin_edit(Some(typed.into()));
        let ok = a.commit_edit(None);
        a.compute_invalid();

        assert!(ok, "{mode}");
        assert!(
            a.caches.invalid_cells.is_empty(),
            "{mode}: {:?}",
            a.caches.invalid_cells
        );
        if matches!(mode, "two" | "reverse") {
            a.wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::text("Wrong"),
                    formula: None,
                },
            );
            a.compute_invalid();
            assert!(!a.caches.invalid_cells.is_empty());
        }
    }
}
#[test]
fn m5p2a_l_978_reject_duplicates_compares_the_literal_value() {
    let _env = crate::test_env::TestEnv::new("qctools-dup");
    let ctx = egui::Context::default();
    for values in [
        ["A10", "A20", "A*", "A*"],
        [">5", ">5", "Z", "Z"],
        ["A10", "A20", ">5", ">5"],
        ["A10", "A20", "A30", "A30"],
        ["A10", "A20", "A?", "A?"],
        ["1", "2", "=3", "=3"],
        ["A10", "A20", "A~", "A~"],
        ["A10", "A20", "A~*", "A~*"],
        ["10", "20", "30", "30"],
    ] {
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.sel = (0, 0);
        a.sel_end = (4, 0);
        a.ribbon_action("RejectDuplicates", &ctx);
        let full = a.wb.sheet(0).dv[0].clone();
        let xml = sheetcore::patch::dv_xml(std::slice::from_ref(&full));
        assert!(!xml.contains("<formula2>") && xml.contains("SUBSTITUTE"));
        for metadata in ["bad", "COUNTIF($B:$B,B1)&lt;=1"] {
            let edited = xml.replace("COUNTIF($A$1:$A$5,A1)&lt;=1", metadata);
            assert_ne!(edited, xml);
            let parsed = sheetcore::dv::parse_validations(&edited);
            assert_eq!(parsed[0].f1, full.f2.trim_start_matches('='));
            assert!(parsed[0].f2.is_empty());
        }
        let mut authored = full.clone();
        authored.f2.clear();
        let xml = sheetcore::patch::dv_xml(&[authored]);
        assert!(!xml.contains("SUBSTITUTE"));
        let shifted = sheetcore::dv::reanchored_validations(&full, &full, [((0, 0), (1, 0, 4, 0))]);
        assert!(sheetcore::patch::dv_xml(&shifted).contains("ISTEXT(A2)"));
        for (i, s) in values.into_iter().enumerate() {
            a.sel = (i as u32, 0);
            a.sel_end = a.sel;
            a.begin_edit(Some(s.into()));
            let ok = a.commit_edit(Some((1, 0)));

            let duplicate = values[..i].contains(&s);
            assert_eq!(ok, !duplicate, "values={values:?}, index={i}");
            if !ok {
                a.cancel_edit();
            }
            if i == 2 {
                let path = _env.path("literal.xlsx");
                sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
                if let Some(dir) = std::env::var_os("CELLAN_P2A_L_SAMPLES") {
                    let file = match s {
                        "A*" => Some("978-star.xlsx"),
                        ">5" => Some("978-operator.xlsx"),
                        _ => None,
                    };
                    if let Some(file) = file {
                        std::fs::copy(&path, std::path::Path::new(&dir).join(file)).unwrap();
                    }
                }
                a.wb = sheetcore::xlsx::load(&path).unwrap();
                assert_eq!(a.wb.sheet(0).dv[0].f1, full.f1.trim_start_matches('='));
            }
        }
    }
    let mut a = app(&ctx);
    a.sel = (0, 0);
    a.sel_end = (4, 0);
    a.ribbon_action("RejectDuplicates", &ctx);
    let original = a.wb.sheet(0).dv[0].clone();
    let path = _env.path("literal.xls");
    sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
    let disk = sheetcore::xlsx::load(&path).unwrap();
    let rule = &disk.sheet(0).dv[0];
    assert!(
        rule.f2.is_empty() && rule.f1.contains("SUBSTITUTE"),
        "{rule:?}"
    );
    a.open_dv_dialog();
    let draft = a.dialogs.data.dv_edit.as_ref().unwrap();
    assert!(draft.f1.contains("SUBSTITUTE") && draft.f2.is_empty());
    choose(&mut a, &ctx, false, "确定");
    assert_eq!(a.wb.sheet(0).dv[0], original);
    a.open_dv_dialog();
    a.dialogs.data.dv_edit.as_mut().unwrap().f1 = "=A1>0".into();
    choose(&mut a, &ctx, false, "确定");
    let edited = &a.wb.sheet(0).dv[0];
    assert!(edited.f2.is_empty() && edited.f1 == "=A1>0");
    for ext in ["xls", "xlsx"] {
        let path = _env.path(&format!("edited.{ext}"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        let disk = sheetcore::xlsx::load(&path).unwrap();
        let d = &disk.sheet(0).dv[0];
        assert!(
            d.f2.is_empty() && !d.f1.contains("SUBSTITUTE"),
            "{ext} {d:?}"
        );
        assert!(d.f1.contains("A1") && d.f1.contains(">0"), "{ext} {d:?}");
    }
}
#[test]
fn m5p2a_l_1352_forecast_preserves_month_boundaries_and_weekly_steps() {
    let _e = crate::test_env::TestEnv::new("qhforecast");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut p = crate::ui_prefs::UiPrefs::default();
        p.user_name = "synthetic".into();
        let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
        app.workspace.detached_canvas = false;
        app
    };

    use sheetcore::formula::functions::{date_to_serial_in, serial_to_date_in};
    let num = |x| Cell {
        value: Value::Number(x),
        formula: None,
    };
    for (key, dates) in [
        (
            "2025-begin",
            vec![(2025, 1, 1), (2025, 2, 1), (2025, 3, 1), (2025, 4, 1)],
        ),
        (
            "2025-end",
            vec![(2025, 1, 31), (2025, 2, 28), (2025, 3, 31)],
        ),
        (
            "2024-begin",
            vec![(2024, 1, 1), (2024, 2, 1), (2024, 3, 1), (2024, 4, 1)],
        ),
        ("weekly", vec![(2025, 1, 1), (2025, 1, 8), (2025, 1, 15)]),
    ] {
        let mut a = mk();
        let sys = a.wb.date_system;
        let mut st = sheetcore::style::CellStyle::default();
        st.format = "yyyy-mm-dd".into();
        let sid = a.wb.styles.intern(st);
        let sh = &mut a.wb.sheets[0];
        let n = dates.len() as u32;
        for (r, (y, m, d)) in dates.into_iter().enumerate() {
            let r = r as u32;
            sh.set(r, 0, num(date_to_serial_in(sys, y, m, d).unwrap()));
            sh.set_style(r, 0, sid);
            sh.set(r, 1, num(12. + r as f64));
        }
        a.forecast_run_opts(&format!("A1:B{n}"), 1, 0, 95).unwrap();
        let Value::Number(x) = a.wb.sheets[1].value(n + 1, 0) else {
            panic!("timeline")
        };

        let expected = match key {
            "2024-begin" => (2024, 5, 1),
            "2025-begin" => (2025, 5, 1),
            "2025-end" => (2025, 4, 30),
            _ => (2025, 1, 22),
        };
        assert_eq!(serial_to_date_in(sys, x), Some(expected), "{key}");
    }
}
#[test]
fn m5p2a_l_506_weekday_fill_is_consistent_for_whole_weeks() {
    use crate::fill_seq::{FillMode, next_date_serial};
    use sheetcore::{formula::functions::date_to_serial_in, model::DateSystem};
    let _env = crate::test_env::TestEnv::new("fill-weekends");
    for sys in [DateSystem::D1900, DateSystem::D1904] {
        for day in 5..=10 {
            let serial = date_to_serial_in(sys, 2026, 3, day).unwrap() + 0.25;
            for n in [0i64, 1, 4, 5, 6, 10, -1, -4, -5, -6, -10] {
                let got = next_date_serial(serial, FillMode::Weekdays, n.signum(), n.abs(), sys);
                let mut expected = serial;
                for _ in 0..n.abs() {
                    expected = next_date_serial(expected, FillMode::Weekdays, n.signum(), 1, sys);
                }
                assert_eq!(got, expected, "{sys:?} day={day}, n={n}");
                assert_eq!(got.fract(), 0.25);
            }
        }
    }
}
#[test]
fn m5p2a_l_1007_names_in_conversion_preview_and_edits_are_preserved() {
    let _env = crate::test_env::TestEnv::new("zh-names");
    let variant = sheetcore::zhconv::Variant::Generic;
    for (forward, seed, expected) in [
        (true, "皇后 王后 以后 头发", "皇后 王后 以後 頭髮"),
        (false, "乾隆 乾燥", "乾隆 干燥"),
    ] {
        let ctx = egui::Context::default();
        let mut a = app(&ctx);
        a.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::text(seed),
                formula: None,
            },
        );
        if forward {
            a.dialogs.review.zh_preview_variant = variant;
            a.zh_preview_scan();
            assert!(format!("{:?}", a.dialogs.review.zh_preview).contains(expected));
        }
        a.zh_convert(forward, variant);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::text(expected));
        assert_eq!(a.undo.depth().0, 1);
        a.do_undo(false);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::text(seed));
    }
}
fn preserve_filter(modes: &[&str]) {
    use sheetcore::sort_filter::{CmpOp, ColorFilter, Criterion, DynamicFilter, Filter, TopFilter};
    let text = |s: &str| Cell {
        value: Value::text(s),
        formula: None,
    };
    let number = |v| Cell {
        value: Value::Number(v),
        formula: None,
    };
    let formula = |s: &str| Cell {
        value: Value::Empty,
        formula: Some(s.into()),
    };
    let _env = crate::test_env::TestEnv::new("ocr-fmenu");
    for mode in modes.iter().copied() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            )
        };
        let a11y_pos = |out: &egui::FullOutput,
                        want: &str,
                        exclude: Option<egui::Rect>|
         -> Option<egui::Pos2> {
            let upd = out.platform_output.accesskit_update.as_ref()?;
            upd.nodes
                .iter()
                .rev()
                .filter(|(_, n)| n.label() == Some(want))
                .filter_map(|(_, n)| n.bounds())
                .map(|b| egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
                .find(|p| exclude.is_none_or(|r| !r.contains(*p)))
        };
        let click = |app: &mut SheetApp, pos: egui::Pos2| {
            let _ = run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            let _ = run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        };

        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        let sid = a.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([229, 0, 0]),
            ..Default::default()
        });
        let d = a.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd hh:mm".into(),
            ..Default::default()
        });
        let p = a.wb.styles.intern(sheetcore::style::CellStyle {
            format: "0.0%".into(),
            ..Default::default()
        });
        let sh = a.wb.sheet_mut(0);
        sh.set(0, 0, text("Amount"));
        for (r, v) in (1..=3).zip(match mode {
            "date" => [45000.125, 45000.25, 45001.125],
            "pct" => [0.125, 0.25, 0.35],
            _ => [10., 50., 90.],
        }) {
            sh.set(r, 0, number(v));
            if mode == "date" {
                sh.set_style(r, 0, d);
            }
            if mode == "pct" {
                sh.set_style(r, 0, p);
            }
        }
        if mode == "color" {
            sh.set_style(1, 0, sid);
        }
        if mode != "date" {
            sh.set(0, 2, formula("=SUBTOTAL(9,A2:A4)"));
        }
        let mut f = Filter::new(0, 0, 3, 0);
        match mode {
            "above" => {
                f.dynamic_filters.insert(0, DynamicFilter::AboveAverage);
            }
            "top" => {
                f.top_filters.insert(
                    0,
                    TopFilter {
                        top: true,
                        count: 1,
                        percent: false,
                    },
                );
            }
            "crit" => {
                f.criteria.insert(0, Criterion::new(CmpOp::Gt, "20"));
            }
            "color" => {
                f.color_filters
                    .insert(0, ColorFilter::Fill(Some([229, 0, 0])));
            }
            "plain" | "date" | "pct" => {
                f.allows.insert(
                    0,
                    [if mode == "pct" {
                        "0.125".to_string()
                    } else {
                        a.wb.display_cell(0, 1, 0).to_string()
                    }]
                    .into_iter()
                    .collect(),
                );
            }
            _ => {}
        }
        a.wb.sheet_mut(0).filter = Some(f.clone());
        a.recalc_filter_hidden();
        a.recalc_all_and_deps_adaptive();
        a.wb.dirty = false;
        let before = a.wb.sheet(0).value(0, 2);
        let depth = a.undo.depth();
        let pop = crate::FilterPopup::open_for_range_in_workbook(
            &a.wb,
            0,
            a.doc_gen,
            (0, 0, 3, 0),
            0,
            egui::pos2(60., 60.),
            Some(ctx.clone()),
        )
        .unwrap();
        a.dialogs.data.filter_popup = Some(pop);
        for _ in 0..4 {
            let _ = run(&mut a, vec![]);
        }
        let out = run(&mut a, vec![]);
        let pos = a11y_pos(&out, "确定", None).unwrap();
        click(&mut a, pos);
        assert!(a.dialogs.data.filter_popup.is_none());
        assert_eq!(a.wb.sheet(0).value(0, 2), before, "{mode}");
        assert_eq!(a.wb.sheet(0).filter.as_ref(), Some(&f), "{mode}");
        assert!(!a.wb.dirty);
        assert_eq!(a.undo.depth(), depth);
        let p = _env.path(&format!("{mode}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        let disk = sheetcore::xlsx::load(&p).unwrap();
        for r in 1..4 {
            assert_eq!(
                a.wb.sheet(0).hidden_rows.contains(&r),
                disk.sheet(0).hidden_rows.contains(&r),
                "{mode} row={r}"
            );
        }
    }
}
#[test]
fn m5p2a_l_508_confirming_an_unchanged_numeric_filter_preserves_subtotal() {
    preserve_filter(&["above", "top", "crit", "color", "plain", "all"]);
}
#[test]
fn m5p2a_l_509_confirming_a_date_filter_preserves_the_time_of_day() {
    preserve_filter(&["date"]);
}
#[test]
fn m5p2a_l_524_selecting_one_date_excludes_non_date_values() {
    use eframe::egui;
    use sheetcore::{Cell, Value};
    let env = crate::test_env::TestEnv::new("qctwo-dates");
    fn position(shapes: &[egui::Shape], needle: &str) -> Option<egui::Pos2> {
        shapes.iter().find_map(|s| match s {
            egui::Shape::Text(t) if t.galley.job.text == needle => {
                Some(t.visual_bounding_rect().center())
            }
            egui::Shape::Vec(v) => position(v, needle),
            _ => None,
        })
    }
    let find = |out: &egui::FullOutput, s: &str| {
        out.shapes
            .iter()
            .find_map(|v| position(std::slice::from_ref(&v.shape), s))
            .unwrap()
    };
    for (second_date, search) in [(false, false), (true, false), (false, true)] {
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let date = |day| Cell {
            value: Value::Number(
                sheetcore::formula::functions::date_to_serial_in(
                    sheetcore::model::DateSystem::D1900,
                    2025,
                    5,
                    day,
                )
                .unwrap(),
            ),
            formula: None,
        };
        let sh = app.wb.sheet_mut(0);
        sh.set(
            0,
            0,
            Cell {
                value: Value::Text("日期".into()),
                formula: None,
            },
        );
        sh.set(1, 0, date(20));
        sh.set_style(1, 0, sid);
        sh.set(
            2,
            0,
            Cell {
                value: Value::Text("待定".into()),
                formula: None,
            },
        );
        if second_date {
            sh.set(3, 0, date(21));
            sh.set_style(3, 0, sid);
        }
        sh.filter = Some(sheetcore::sort_filter::Filter::new(
            0,
            0,
            if second_date { 3 } else { 2 },
            0,
        ));
        app.dialogs.data.filter_expanded_years.insert(2025);
        app.dialogs.data.filter_expanded_months.insert((2025, 5));
        let run = |a: &mut crate::SheetApp, events| {
            ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1024., 720.),
                    )),
                    ..Default::default()
                },
                |ctx| a.filter_dialog(ctx),
            )
        };
        app.dialogs.data.filter_popup = crate::FilterPopup::open_with_styles(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            0,
            egui::pos2(40., 40.),
            Some(ctx.clone()),
        );
        for _ in 0..4 {
            let _ = run(
                &mut app,
                vec![egui::Event::PointerMoved(egui::pos2(5., 5.))],
            );
        }
        let pop = run(
            &mut app,
            vec![egui::Event::PointerMoved(egui::pos2(5., 5.))],
        );
        assert!(app.dialogs.data.filter_popup.as_ref().unwrap().date_mode);
        if search {
            let _ = run(&mut app, vec![egui::Event::Text("2025".into())]);
            let _ = run(
                &mut app,
                vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        } else {
            let hover = run(
                &mut app,
                vec![egui::Event::PointerMoved(find(&pop, "20日"))],
            );
            let pos = find(&hover, "仅筛选此项");
            let _ = run(&mut app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = run(
                    &mut app,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pressed,
                            pos,
                            button: egui::PointerButton::Primary,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        }
        let sh = app.wb.sheet(0);
        let path = env.path(&format!("date-{second_date}-{search}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let disk = sheetcore::xlsx::load(&path).unwrap();

        assert!(app.dialogs.data.filter_popup.is_none());
        assert!(!sh.hidden_rows.contains(&1));
        assert!(
            sh.hidden_rows.contains(&2),
            "second date={second_date},search={search},{}",
            app.status
        );
        assert!(disk.sheet(0).hidden_rows.contains(&2));
        if second_date {
            assert!(disk.sheet(0).hidden_rows.contains(&3));
        }
        app.do_undo(false);
        assert!(!app.wb.sheet(0).hidden_rows.contains(&2));
    }
}

#[test]
fn m5p2a_l_463_single_and_all_replacements_persist_and_undo_as_one_edit() {
    let env = crate::test_env::TestEnv::new("case-insensitive-undo");
    let ctx = egui::Context::default();
    for (original, needle, replaced) in [("İ", "i", "X"), ("ΟΣ", "ος", "X"), ("1İ2İ", "i", "1X2X")]
    {
        for all in [false, true] {
            let mut a = app(&ctx);
            for row in 0..2 {
                a.wb.sheet_mut(0).set(
                    row,
                    0,
                    Cell {
                        value: Value::text(original),
                        formula: None,
                    },
                );
            }
            a.sel = (0, 0);
            a.sel_end = a.sel;
            a.find = FindState {
                open: true,
                tab: 1,
                find: needle.into(),
                replace: "X".into(),
                ..Default::default()
            };
            if all {
                a.replace_all()
            } else {
                a.replace_current()
            }
            assert_eq!(a.undo.depth(), (1, 0), "{original} all={all}");
            let path = env.path("case-insensitive.xlsx");
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            let disk = sheetcore::xlsx::load(&path).unwrap();
            for book in [&a.wb, &disk] {
                assert_eq!(book.sheet(0).value(0, 0), Value::text(replaced));
                assert_eq!(
                    book.sheet(0).value(1, 0),
                    Value::text(if all { replaced } else { original })
                );
            }
            a.do_undo(false);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::text(original));
            assert_eq!(a.wb.sheet(0).value(1, 0), Value::text(original));
            a.do_undo(true);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::text(replaced));
            assert_eq!(
                a.wb.sheet(0).value(1, 0),
                Value::text(if all { replaced } else { original })
            );
        }
    }
}
