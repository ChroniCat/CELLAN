use crate::test_env::FixtureSheets as _;
use super::{app, formula as fx, number, text};
use crate::test_env::TestEnv;
use eframe::egui;
use sheetcore::formula::ErrKind;
use sheetcore::{Cell, Value, Workbook, formula, xlsx};

#[cfg(test)]
fn paste(
    source: Cell,
    dest: Option<Cell>,
    other: Option<Cell>,
    op: u8,
    multi: bool,
) -> Box<crate::SheetApp> {
    let ctx = egui::Context::default();
    let mut a = app();
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    let s = a.wb.fixture_sheet_mut(0);
    s.set(0, 0, source);
    if let Some(cell) = dest {
        s.set(3, 0, cell);
    }
    if let Some(cell) = other {
        s.set(7, 0, cell);
    }
    for r in [3, 7] {
        s.set(r, 1, fx(&format!("=INT(A{})", r + 1)));
        s.set(r, 2, fx(&format!("=IF(ISERROR(A{}),0,315)", r + 1)));
    }
    formula::recalc_all_force(&mut a.wb);
    a.sel = (0, 0);
    a.sel_end = a.sel;
    a.clip_copy(false, &ctx);
    a.sel = (3, 0);
    a.sel_end = a.sel;
    if multi {
        a.doc.view.extra_sel = vec![(7, 0, 7, 0)];
        a.doc.view.bump_extra_sel_rev();
    }
    a.dialogs.cell_sheet.ps_kind = 1; // Values
    a.dialogs.cell_sheet.ps_op = op;
    let stamp = a.clipboard.clip_stamp.clone();
    a.paste_special_apply_text(&ctx, stamp);
    a
}

#[test]
fn paste_arithmetic_keeps_expression_and_constant_operands_equivalent() {
    let env = TestEnv::new("m2-math-operand");
    env.sc("SC_AUTO_SHARE", "0");
    for (i, (source, target, op, result)) in [
        ("=1/3", 3., 3, 1.0_f64),
        ("=1/6", 1., 4, 6.),
        ("=100000000000000+0.25", -100_000_000_000_000., 1, 0.25),
        ("=999999999999999+2", -999_999_999_999_999., 1, 2.),
        ("=1/4", 4., 3, 1.),
        ("=-3", 1., 2, 4.),
        ("=1E-13", 1., 3, 1e-13),
        ("=-1E-13", 1., 3, -1e-13),
    ]
    .into_iter()
    .enumerate()
    {
        for multi in [false, true] {
            let original = format!("={target}");
            let mut a = paste(
                fx(source),
                Some(fx(&original)),
                Some(number(target)),
                op,
                multi,
            );
            let check = |w: &Workbook| {
                let s = w.sheet(0);
                assert!(s.formula_of(3, 0).is_some());
                assert_eq!(s.value(3, 0), Value::Number(result), "{source} {multi}");
                assert_eq!(s.value(3, 1), Value::Number(result.floor()));
                assert_eq!(
                    s.value(7, 0),
                    Value::Number(if multi { result } else { target })
                );
                assert!(s.formula_of(7, 0).is_none());
            };
            check(&a.wb);
            if i == 0 && multi {
                let (saved, opened) = publish_and_reopen(&mut a, &env, "one-third");
                check(&saved);
                check(&opened);
            }
            let path = env.path(&format!("op-{i}-{multi}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            let mut copy = xlsx::load(&path).unwrap();
            check(&copy);
            formula::recalc_all_force(&mut copy);
            check(&copy);
            a.do_undo(false);
            assert_eq!(a.wb.sheet(0).formula_of(3, 0), Some(original.as_str()));
            assert_eq!(a.wb.sheet(0).value(7, 0), Value::Number(target));
            a.do_undo(true);
            check(&a.wb);
        }
    }
}

#[test]
fn arithmetic_formula_constants_survive_fifteen_digit_readers() {
    let env = TestEnv::new("paste-operand-precision");
    env.sc("SC_AUTO_SHARE", "0");
    // The reference to A2 must stay live. A1 contributes only its copied value.
    let mut results = Workbook::new_blank();
    let third = 1.0_f64 / 3.0;
    let cases = [
        (third, 3, 3.0),
        (1.0 / 6.0, 4, 1.0),
        (2.0 / 3.0, 3, 3.0),
        (-1.0 / 3.0, 3, 3.0),
        (100_000_000_000_000.25, 1, -100_000_000_000_000.0),
        (1_000_000_000_000_001.0, 2, 999_999_999_999_999.0),
        (1.0_f64.next_down(), 3, 1.0),
        (1.0_f64.next_up(), 3, 1.0),
        (-std::f64::consts::PI, 3, 1.0),
        (1.234567891234567e-150, 3, 1.0),
        (1.234567891234567e200, 3, 1.0),
        (third.next_down(), 3, 1.0),
        (third.next_up(), 3, 1.0),
        (0.333333333333333, 3, 1.0),
        (-1.0 / 6.0, 4, 1.0),
        (9_007_199_254_740_991.0, 3, 1.0),
        (f64::MIN_POSITIVE.next_up(), 3, 1.0),
    ];
    for (row, (x, op, left)) in cases.into_iter().enumerate() {
        let mut a = paste(number(x), Some(fx("=A2")), Some(number(left)), op, true);
        a.wb.fixture_sheet_mut(0).set(1, 0, number(left));
        a.wb.fixture_sheet_mut(0).set(0, 0, number(72.));
        formula::recalc_all_force(&mut a.wb);
        let sh = a.wb.sheet(0);
        let f = sh.formula_of(3, 0).unwrap();
        assert!(f.starts_with("=(A2)"), "{x}: {f}");
        let rhs = &f["=(A2)*".len()..];
        if x == third {
            assert_eq!(rhs, "(1/3)");
        } else if x == 0.333333333333333 {
            assert_eq!(rhs, "0.333333333333333");
        }
        for token in rhs.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
            assert!(
                token.trim_start_matches(['0', '.']).bytes().filter(u8::is_ascii_digit).count() <= 15,
                "reader would shorten {token} in {f}"
            );
        }
        let expected = match op {
            1 => left + x,
            2 => left - x,
            3 => left * x,
            _ => left / x,
        };
        for r in [3, 7] {
            assert_eq!(sh.value(r, 0), Value::Number(expected), "{f}");
            assert_eq!(sh.value(r, 1), Value::Number(expected.floor()), "{f}");
        }
        let row = row as u32;
        let s = results.fixture_sheet_mut(0);
        s.set(row, 0, number(left));
        s.set(row, 1, fx(&f.replace("A2", &format!("A{}", row + 1))));
        s.set(row, 2, number(expected));
    }
    formula::recalc_all_force(&mut results);
    let path = env.path("expressions.xlsx");
    xlsx::save_atomic(&path, &results).unwrap();
    env.retain_xlsx("996-constants", &path);
    let mut opened = xlsx::load(&path).unwrap();
    formula::recalc_all_force(&mut opened);
    let s = opened.sheet(0);
    for row in 0..cases.len() as u32 {
        assert_eq!(s.value(row, 1), s.value(row, 2), "{row}");
    }
}

#[test]
fn overlong_arithmetic_formula_rejects_the_entire_paste_before_history() {
    let env = TestEnv::new("paste-operand-length");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for (multi, ch) in [(false, "金"), (true, "x")] {
        for length in [8192, 8193] {
            let mut a = app();
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            // Every string is short. The total length includes the leading '='
            // and eight additional characters introduced by =(body)*(1/3).
            let mut original = format!("=1{}", format!("+LEN(\"{}\")", ch.repeat(200)).repeat(39));
            let rest = length - original.encode_utf16().count() - 8 - 8;
            original.push_str(&format!("+LEN(\"{}\")", ch.repeat(rest)));
            let row = if multi { 7 } else { 4 };
            let s = a.wb.fixture_sheet_mut(0);
            s.set(0, 0, number(1. / 3.));
            s.set(1, 0, number(1. / 3.));
            s.set(3, 0, number(9.));
            s.set(row, 0, fx(&original));
            formula::recalc_all_force(&mut a.wb);
            a.sel = (0, 0);
            a.sel_end = if multi { a.sel } else { (1, 0) };
            a.clip_copy(false, &ctx);
            a.sel = (3, 0);
            a.sel_end = a.sel;
            if multi {
                a.doc.view.extra_sel = vec![(row, 0, row, 0)];
                a.doc.view.bump_extra_sel_rev();
            }
            a.dialogs.cell_sheet.ps_kind = 1;
            a.dialogs.cell_sheet.ps_op = 3;
            let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
            let stamp = a.clipboard.clip_stamp.clone();
            a.paste_special_apply_text(&ctx, stamp);
            if length == 8192 {
                assert_eq!(a.wb.sheet(0).value(3, 0), Value::Number(3.), "{}", a.status);
                let f = a.wb.sheet(0).formula_of(row, 0).unwrap();
                assert_eq!(f.encode_utf16().count(), length);
                assert_eq!(a.undo.depth().0, before.1.0 + 1);
                a.do_undo(false);
            } else {
                assert!(a.status.contains("8192"), "{}", a.status);
                assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before);
            }
            assert_eq!(a.wb.sheet(0).value(3, 0), Value::Number(9.));
            assert_eq!(a.wb.sheet(0).formula_of(row, 0), Some(original.as_str()));
        }
    }
}

#[test]
fn arithmetic_overflow_is_a_typed_error_before_saving_and_in_the_dependent_cache() {
    let env = TestEnv::new("m2-overflow");
    env.sc("SC_AUTO_SHARE", "0");
    for (i, (target, operand, op, wanted)) in [
        (1e200, 1e200, 3, Value::Error(ErrKind::Num)),
        (1e308, 1e-13, 4, Value::Error(ErrKind::Num)),
        (10., 0., 4, Value::Error(ErrKind::Div0)),
        (100., 2., 4, Value::Number(50.)),
    ]
    .into_iter()
    .enumerate()
    {
        for multi in [false, true] {
            let mut a = paste(
                number(operand),
                Some(number(target)),
                Some(number(target)),
                op,
                multi,
            );
            let check = |w: &Workbook| {
                for r in [3, 7] {
                    let v = if r == 3 || multi {
                        wanted.clone()
                    } else {
                        Value::Number(target)
                    };
                    let downstream = if matches!(&v, Value::Error(_)) {
                        0.
                    } else {
                        315.
                    };
                    assert_eq!(w.sheet(0).value(r, 0), v);
                    assert_eq!(w.sheet(0).value(r, 2), Value::Number(downstream));
                }
            };
            check(&a.wb);
            if i == 1 && !multi {
                let (saved, opened) = publish_and_reopen(&mut a, &env, "division-overflow");
                check(&saved);
                check(&opened);
            }
            let path = env.path(&format!("overflow-{i}-{multi}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            if i == 2 && !multi {
                env.retain_xlsx("603-zero", &path);
            }
            let mut copy = xlsx::load(&path).unwrap();
            check(&copy);
            formula::recalc_all_force(&mut copy);
            check(&copy);
            a.do_undo(false);
            assert_eq!(a.wb.sheet(0).value(3, 0), Value::Number(target));
        }
    }
}

#[test]
fn text_add_is_a_true_noop_on_a_missing_or_numeric_destination() {
    let env = TestEnv::new("m2-numeric-noop");
    env.sc("SC_AUTO_SHARE", "0");
    for src in [text("xx"), fx(r#"="foo""#)] {
        for dst in [None, Some(number(4.))] {
            for multi in [false, true] {
                let a = paste(src.clone(), dst.clone(), dst.clone(), 1, multi);
                for r in [3, 7] {
                    assert_eq!(
                        a.wb.sheet(0).get(r, 0).as_deref(),
                        dst.as_ref(),
                        "absent must stay absent"
                    );
                }
                assert_eq!(a.undo.depth(), (0, 0));
                assert!(!a.wb.dirty, "{}", a.status);
            }
        }
    }
}

#[cfg(test)]
fn ids(high: &str, low: &str) -> Workbook {
    let mut w = Workbook::new_blank();
    let s = w.fixture_sheet_mut(0);
    s.set(0, 0, text("ID"));
    s.set(0, 3, text("ID"));
    s.set(1, 0, fx(high));
    s.set(2, 0, fx(low));
    s.set(1, 3, fx("=A2"));
    formula::recalc_all_force(&mut w);
    w
}

fn matches(w: &Workbook, condition: bool, unique: bool) -> Vec<u32> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    sheetcore::sort_filter::find_advanced_filter_matches(
        w.sheet(0),
        (0, 0, 2, 0),
        condition.then_some((0, 3, 1, 3)),
        unique,
        &stop,
    )
    .unwrap()
    .unwrap()
    .rows
}

#[test]
fn advanced_filter_compares_the_numeric_operand_before_display_formatting() {
    let _env = TestEnv::new("m2-criterion");
    for (high, low) in [
        ("=10^15+1", "=10^15"),
        ("=10^15+10", "=10^15"),
        ("=1001", "=1000"),
    ] {
        let mut w = ids(high, low);
        assert_ne!(w.sheet(0).value(1, 0), w.sheet(0).value(2, 0));
        assert_eq!(w.sheet(0).value(1, 0), w.sheet(0).value(1, 3));
        assert_eq!(matches(&w, true, false), [1]);
        let criterion = w.sheet(0).value(1, 0);
        w.fixture_sheet_mut(0).set(
            1,
            3,
            Cell {
                value: criterion,
                formula: None,
            },
        );
        assert_eq!(matches(&w, true, false), [1]);
        if high == "=10^15+1" {
            w.fixture_sheet_mut(0).set(1, 3, text("=1000000000000001"));
            assert_eq!(matches(&w, true, false), [1]);
        }
    }
}

#[test]
fn uniqueness_does_not_collapse_two_exact_numbers_into_one_display_string() {
    let _env = TestEnv::new("m2-unique");
    let mut w = ids("=10^15+1", "=10^15");
    assert_eq!(matches(&w, false, false), [1, 2]);
    assert_eq!(matches(&w, false, true), [1, 2]);
    w.fixture_sheet_mut(0).set(1, 0, text("1000000000000001"));
    w.fixture_sheet_mut(0).set(2, 0, text("1000000000000000"));
    assert_eq!(matches(&w, false, true), [1, 2]);
    w.fixture_sheet_mut(0).set(1, 0, number(100.));
    w.fixture_sheet_mut(0).set(2, 0, number(100.));
    assert_eq!(matches(&w, false, true), [1]);
    w.fixture_sheet_mut(0).set(2, 0, text("100"));
    assert_eq!(
        matches(&w, false, true),
        [1],
        "preserve the existing mixed-type rule"
    );
    for (a, b) in [(0., -0.), (0.5, 0.5), (1e-25, 1e-25), (1e25, 1e25)] {
        w.fixture_sheet_mut(0).set(1, 0, number(a));
        w.fixture_sheet_mut(0).set(2, 0, number(b));
        assert_eq!(matches(&w, false, true), [1]);
    }
    for n in [0.01_f64, 1e-25, -1e25, f64::MIN_POSITIVE] {
        w.fixture_sheet_mut(0).set(1, 0, number(n));
        w.fixture_sheet_mut(0)
            .set(2, 0, number(f64::from_bits(n.to_bits() + 1)));
        assert_eq!(matches(&w, false, true), [1, 2], "{n}");
    }
    let sid = w.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    for (r, t) in [(1, 45_001.25), (2, 45_001.75)] {
        w.fixture_sheet_mut(0).set(r, 0, number(t));
        w.fixture_sheet_mut(0).set_style(r, 0, sid);
    }
    assert_eq!(w.display_cell(0, 1, 0), w.display_cell(0, 2, 0));
    assert_eq!(matches(&w, false, true), [1, 2]);
}

#[cfg(test)]
#[test]
fn rmb_conversion_rounds_the_same_cent_as_round_and_is_undoable() {
    let env = TestEnv::new("m2-fen");
    env.sc("SC_AUTO_SHARE", "0");
    let cases = [
        (1.005, 1.01, "壹元零壹分"),
        (-1.005, -1.01, "负壹元零壹分"),
        (10.075, 10.08, "壹拾元零捌分"),
        (1.00499, 1., "壹元整"),
        (19.995, 20., "贰拾元整"),
        (-0., 0., "零元整"),
    ];
    let mut a = app();
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    for (r, (n, _, _)) in cases.iter().copied().enumerate() {
        a.wb.fixture_sheet_mut(0).set(r as u32, 0, number(n));
        a.wb.fixture_sheet_mut(0)
            .set(r as u32, 1, fx(&format!("=ROUND(A{},2)", r + 1)));
    }
    formula::recalc_all_force(&mut a.wb);
    for (r, (n, expected, _)) in cases.iter().copied().enumerate() {
        assert_eq!(a.wb.sheet(0).value(r as u32, 1), Value::Number(expected));
        assert_eq!(
            sheetcore::style::format_value(&Value::Number(n), "0.00"),
            format!("{expected:.2}")
        );
    }
    a.sel = (0, 0);
    a.sel_end = (cases.len() as u32 - 1, 0);
    a.ribbon_action("RmbText", &egui::Context::default());
    let (disk, opened) = publish_and_reopen(&mut a, &env, "uppercase");
    for (r, (n, _, upper)) in cases.iter().copied().enumerate() {
        assert_eq!(sheetcore::dbnum::format_rmb_upper(n), upper);
        for w in [&a.wb, &disk, &opened] {
            assert_eq!(w.sheet(0).value(r as u32, 0), Value::text(upper));
        }
    }
    a.do_undo(false);
    for (r, (n, _, _)) in cases.iter().copied().enumerate() {
        assert_eq!(a.wb.sheet(0).value(r as u32, 0), Value::Number(n));
    }
}

#[test]
fn expense_claim_keeps_fractional_yuan_on_first_open_and_after_recalculation() {
    let env = TestEnv::new("m2-expense-fen");
    for (i, (amount, expected)) in [
        (None, "叁仟零捌拾肆元柒角玖分"),
        (Some(0.01), "壹分"),
        (Some(0.10), "壹角整"),
        (Some(1.00), "壹元整"),
        (Some(1.99), "壹元玖角玖分"),
        (Some(0.), "零元整"),
        (Some(-0.004), "零元整"),
        (Some(1.005), "壹元零壹分"),
        (Some(19.995), "贰拾元整"),
        (Some(-12.34), "负壹拾贰元叁角肆分"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut w = crate::templates::build(4);
        if let Some(x) = amount {
            for r in 2..=5 {
                for c in 4..=5 {
                    let s = w.fixture_sheet_mut(0);
                    let style = s.style_of(r, c);
                    s.set(r, c, number(if (r, c) == (2, 4) { x } else { 0. }));
                    s.set_style(r, c, style);
                }
            }
            formula::recalc_all_force(&mut w);
        }
        let path = env.path(&format!("expense-{i}.xlsx"));
        xlsx::save_atomic(&path, &w).unwrap();
        if i == 0 {
            env.retain_xlsx("770-default", &path);
        }
        let mut disk = xlsx::load(&path).unwrap();
        let check = |book: &Workbook| {
            let Value::Number(n) = book.sheet(0).value(6, 7) else {
                panic!("H7 missing")
            };
            assert!((n - amount.unwrap_or(3084.79)).abs() < 1e-9);
            assert_eq!(
                book.display_cell(0, 6, 1),
                format!("人民币大写：{expected}")
            );
        };
        check(&w);
        check(&disk);
        formula::recalc_all_force(&mut disk);
        check(&disk);
    }
}

#[test]
fn single_record_pivot_rounds_exactly_like_ordinary_formulas() {
    use sheetcore::{
        pivot::Agg,
        pivot_engine::{PivotTableModel, compute_table_with_styles, write_table_styled},
        pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
    };
    let env = TestEnv::new("m2-pivot-round");
    let funcs = ["ROUND", "ROUNDUP", "ROUNDDOWN", "TRUNC"];
    for (i, (v, positive)) in [
        (1.005, [1.01, 1.01, 1., 1.]),
        (0.07, [0.07; 4]),
        (0.29, [0.29; 4]),
        (0.021, [0.02, 0.03, 0.02, 0.02]),
    ]
    .into_iter()
    .enumerate()
    {
        for sign in [-1., 1.] {
            let mut w = Workbook::new_blank();
            w.fixture_sheet_mut(0).name = "Data".into();
            w.sheets.push(sheetcore::Sheet::new("Report"));
            let s = w.fixture_sheet_mut(0);
            s.set(0, 0, text("Region"));
            s.set(0, 1, text("Sales"));
            s.set(1, 0, text("East"));
            s.set(1, 1, number(v * sign));
            let spec = PivotSpec2 {
                source: (0, 0, 1, 1),
                rows: vec![AxisField::plain(0)],
                cols: vec![],
                values: vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                filters: vec![],
                layout: PivotLayout::default(),
            };
            let mut model = PivotTableModel::new(
                "SalesReport".into(),
                s.name.clone(),
                Some(s.identity),
                1,
                (0, 0),
                spec,
            );
            model.modified = true;
            model.options.auto_refresh = false;
            model.options.auto_expand_source = false;
            for (j, f) in funcs.iter().enumerate() {
                model
                    .options
                    .calc_fields
                    .push((format!("calc{j}"), format!("{f}(Sales,2)")));
            }
            model.ensure_ext_synced();
            let calc = |wb: &Workbook, p: &PivotTableModel| {
                let cp = compute_table_with_styles(wb.sheet(0), &wb.styles, p);
                cp.check_capacity().unwrap();
                let row = &cp.grid.rows[0];
                for (j, f) in funcs.iter().enumerate() {
                    let expected = positive[j] * sign;
                    let ordinary = formula::eval_formula(wb, 0, &format!("={f}(B2,2)"));
                    assert!(matches!(ordinary, formula::FValue::Number(n) if n == expected));
                    assert_eq!(row[2 + j], Value::Number(expected), "{f}({v}*{sign},2)");
                }
                cp
            };
            let mut cp = calc(&w, &model);
            model.rect =
                write_table_styled(&mut w.sheets[1], &mut w.styles, model.anchor, &cp, &model);
            cp.meta.rect = model.rect;
            model.last_meta = cp.meta;
            model.last_source_rev = w.sheet(0).cell_revision();
            w.pivots.push(model);
            let file = env.path(&format!("round-{i}-{sign}.xlsx"));
            xlsx::save_atomic(&file, &w).unwrap();
            env.retain_xlsx(
                &format!("1414-{i}-{}", if sign > 0. { "pos" } else { "neg" }),
                &file,
            );
            let saved = xlsx::load(&file).unwrap();
            assert_eq!(saved.pivots.len(), 1);
            let _ = calc(&saved, &saved.pivots[0]);
        }
    }
}

// Representative #996, #603, #151 and #770 paths go through the app's Save As
// worker and a new SheetApp. Use an independent disk copy for the latter so
// the original app (and its undo chain) can stay alive in the same TestEnv.
#[cfg(test)]
fn publish_and_reopen(a: &mut crate::SheetApp, env: &TestEnv, label: &str) -> (Workbook, Workbook) {
    use crate::open_formula_tests::recalc_receipts::{
        finish_calculation, finish_save, offline_open,
    };
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let path = env.path(&format!("{label}-app.xlsx"));
    let copy = env.path(&format!("{label}-read.xlsx"));
    assert!(!path.exists() && !copy.exists());
    env.sc("SC_SAVE_AS", path.to_str().unwrap());
    finish_calculation(a, &ctx);
    assert!(a.command_exec("FileSaveAs", &ctx));
    assert!(a.has_pending_save(), "{}", a.status);
    finish_save(a, &ctx, &path);
    let capture_key = match label {
        "one-third" => "996-expression",
        "division-overflow" => "603-overflow",
        "uppercase" => "151-command",
        "expense-single-cent" => "770-cent",
        _ => panic!("unknown Save As label"),
    };
    env.retain_xlsx(capture_key, &path);
    let saved = xlsx::load(&path).unwrap();
    std::fs::copy(&path, &copy).unwrap();
    let (reopened, _) = offline_open(&copy);
    (saved, reopened.wb.clone())
}

#[test]
fn expense_template_command_updates_cents_after_paste_undo_and_new_app_open() {
    use crate::open_formula_tests::recalc_receipts::finish_calculation;
    let env = TestEnv::new("m2-expense-by-command");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = app();
    let ctx = egui::Context::default();
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    assert_eq!(crate::templates::ALL[4].name, "费用报销单");
    a.create_from_template(4);
    assert!(a.workspace.has_open_workbook && !a.workspace.show_start);
    assert!(a.wb.path.is_none());
    let check = |wb: &Workbook, amount: f64, expected: &str| {
        let Value::Number(total) = wb.sheet(0).value(6, 7) else {
            panic!("missing H7")
        };
        assert!((total - amount).abs() < 1e-9, "H7={total}");
        assert!(wb.sheet(0).formula_of(6, 1).is_some(), "B7 must stay live");
        assert_eq!(wb.display_cell(0, 6, 1), format!("人民币大写：{expected}"));
    };
    let default = "叁仟零捌拾肆元柒角玖分";
    check(&a.wb, 3084.79, default);
    let depth = a.undo.depth().0;
    a.sel = (2, 4);
    a.sel_end = a.sel;
    // E3:F6. Keep the template's own G and H formulas and total row.
    a.clip_paste(false, Some("0.01\t0\n0\t0\n0\t0\n0\t0".into()));
    finish_calculation(&mut a, &ctx);
    assert_eq!(a.undo.depth().0, depth + 1);
    check(&a.wb, 0.01, "壹分");
    a.do_undo(false);
    finish_calculation(&mut a, &ctx);
    assert_eq!(a.undo.depth().0, depth);
    check(&a.wb, 3084.79, default);
    a.do_undo(true);
    finish_calculation(&mut a, &ctx);
    check(&a.wb, 0.01, "壹分");
    let (saved, opened) = publish_and_reopen(&mut a, &env, "expense-single-cent");
    check(&saved, 0.01, "壹分");
    check(&opened, 0.01, "壹分");
}

#[cfg(test)]
#[test]
fn rmb_conversion_refuses_unsupported_amounts_before_any_cell_is_changed() {
    let env = TestEnv::new("m2-rmb-limits");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = app();
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a.wb.fixture_sheet_mut(0).set(0, 0, number(1.005));
    a.wb.fixture_sheet_mut(0).set(1, 0, number(1e30));
    a.sel = (0, 0);
    a.sel_end = (1, 0);
    let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
    a.ribbon_action("RmbText", &egui::Context::default());
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(1.005));
    assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(1e30));
    assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before);
    assert!(
        a.status.contains("范围") || a.status.contains("range"),
        "{}",
        a.status
    );
    assert_eq!(sheetcore::dbnum::format_rmb_upper(2e17), "贰拾京元整");
    assert_eq!(sheetcore::dbnum::format_rmb_upper(1e18), "壹佰京元整");
    for i in 0..10_000 {
        let midpoint = (2 * i + 1) as f64 / 200.;
        assert_eq!(
            sheetcore::dbnum::format_rmb_upper(midpoint),
            sheetcore::dbnum::format_rmb_upper((i + 1) as f64 / 100.),
            "{midpoint}"
        );
    }
}
