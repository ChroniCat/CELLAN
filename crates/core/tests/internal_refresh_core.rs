//! 对照直接调用 external::refresh。只对返回尺寸和工作表内容作断言，调用者负责接受尺寸。
use sheetcore::{
    Cell, Sheet, Value, Workbook,
    external::{self, Kind, Source},
    structural::{Structural, apply_structural_wb},
};

fn n(value: f64) -> Cell {
    Cell {
        value: Value::Number(value),
        formula: None,
    }
}

fn setup(source_first: bool) -> (Workbook, usize, usize) {
    let mut w = Workbook::new_blank();
    w.sheets.truncate(1);
    w.sheets.push(Sheet::new("Other"));
    let (source, target) = if source_first { (0, 1) } else { (1, 0) };
    w.sheet_mut(source).name = "Report".into();
    w.sheet_mut(target).name = "Data".into();
    for (i, value) in [11., 22., 33., 44.].into_iter().enumerate() {
        w.sheet_mut(source).set(i as u32, 0, n(value));
    }
    let mut s = Source {
        name: "_sc_src_1".into(),
        kind: Kind::Internal {
            sheet: "Report".into(),
            rect: (0, 0, 2, 0),
        },
        at: (4, 3),
        target_sheet: Some("Data".into()),
        rows: 0,
        cols: 0,
        csv_opts: None,
    };
    (s.rows, s.cols) = external::refresh(&mut w, target, &s).expect("initial link");
    assert_eq!((s.rows, s.cols), (3, 1));
    w.sources.push(s);
    assert_eq!(w.sheet(target).formula_of(6, 3), Some("=Report!A3"));
    w.sheet_mut(target).set(7, 3, n(999.));
    w.sheet_mut(target).set(7, 4, n(111.));
    (w, source, target)
}

fn output(w: &Workbook, target: usize) -> [(Value, Option<String>); 4] {
    let s = w.sheet(target);
    std::array::from_fn(|offset| {
        let r = 4 + offset as u32;
        (s.value(r, 3), s.formula_of(r, 3).map(str::to_owned))
    })
}

#[test]
fn direct_internal_growth_rejects_before_mutating_intersection_for_either_sheet_order() {
    for first in [false, true] {
        let (mut w, source, dest) = setup(first);
        apply_structural_wb(&mut w, source, &Structural::InsertRows { at: 1, n: 1 });
        let s = w.sources[0].clone();
        assert_eq!(
            s.kind,
            Kind::Internal {
                sheet: "Report".into(),
                rect: (0, 0, 3, 0)
            }
        );
        assert_eq!((s.rows, s.cols), (3, 1));
        let before = output(&w, dest);
        assert_eq!(before[1].1.as_deref(), Some("=Report!A3"));
        assert_eq!(before[3], (Value::Number(999.), None));
        assert!(external::refresh(&mut w, dest, &s).is_err());
        assert_eq!(output(&w, dest), before);
        assert_eq!(w.sources[0], s);
        w.sheet_mut(dest).set(
            7,
            3,
            Cell {
                value: Value::Empty,
                formula: None,
            },
        );
        assert_eq!(external::refresh(&mut w, dest, &s).unwrap(), (4, 1));
        assert_eq!(w.sheet(dest).formula_of(5, 3), Some("=Report!A2"));
        assert_eq!(w.sheet(dest).formula_of(7, 3), Some("=Report!A4"));
        assert_eq!(w.sheet(dest).value(7, 3), Value::Number(33.));
        assert_eq!(w.sheet(dest).value(7, 4), Value::Number(111.));
    }
}

#[test]
fn direct_internal_shrink_clears_formulas_at_offset_and_protects_retyped_literal() {
    for at in [1, 2] {
        let (mut w, source, dest) = setup(false);
        apply_structural_wb(&mut w, source, &Structural::DeleteRows { at, n: 1 });
        let s = w.sources[0].clone();
        assert_eq!(
            s.kind,
            Kind::Internal {
                sheet: "Report".into(),
                rect: (0, 0, 1, 0)
            }
        );
        assert_eq!((s.rows, s.cols), (3, 1));
        let mut edited = w.clone();
        edited.sheet_mut(dest).set(6, 3, n(33.));
        let before = output(&edited, dest);
        assert!(external::refresh(&mut edited, dest, &s).is_err());
        assert_eq!(output(&edited, dest), before);
        assert_eq!(external::refresh(&mut w, dest, &s).unwrap(), (2, 1));
        let after = output(&w, dest);
        assert_eq!(after[0], (Value::Number(11.), Some("=Report!A1".into())));
        let second = if at == 1 { 33. } else { 22. };
        assert_eq!(after[1], (Value::Number(second), Some("=Report!A2".into())));
        assert_eq!(after[2], (Value::Empty, None));
        assert_eq!(after[3], (Value::Number(999.), None));
        assert_eq!(w.sheet(dest).value(7, 4), Value::Number(111.));
    }
}

#[test]
fn old_binding_size_alone_does_not_prove_ownership_of_a_tail_or_an_extension() {
    for (new_rows, conflict) in [(2u32, 6u32), (4, 7)] {
        // 两种旧档都没有本次工作簿结构调整的凭据。旧版也可能没记目标表名。
        for target_suffix in ["", "|Data"] {
            let mut w = Workbook::new_blank();
            w.sheets.truncate(1);
            w.sheet_mut(0).name = "Data".into();
            w.sheets.push(Sheet::new("Report"));
            for row in 0..4 {
                w.sheet_mut(1).set(row, 0, n(11. * f64::from(row + 1)));
            }
            let raw = format!("SHEET|Report|0,0,{},0|4|3|3|1{target_suffix}", new_rows - 1);
            let old = Source::from_name_text("_sc_src_1", &raw).unwrap();
            assert_eq!((old.at, old.rows, old.cols), ((4, 3), 3, 1));
            assert_eq!(old.target_sheet.is_none(), target_suffix.is_empty());
            w.sources.push(old.clone());
            w.sheet_mut(0).set(
                4,
                3,
                Cell {
                    value: Value::Number(22.),
                    formula: Some("=Report!A2".into()),
                },
            );
            w.sheet_mut(0).set(conflict, 3, n(999.));
            let snapshot = output(&w, 0);
            let error = external::refresh(&mut w, 0, &old).expect_err("size is not ownership");
            assert!(
                error.to_string().contains(&format!("D{}", conflict + 1)),
                "{error}"
            );
            assert_eq!(w.sheet(0).value(conflict, 3), Value::Number(999.));
            assert_eq!(output(&w, 0), snapshot);
            assert_eq!(w.sources, [old]);
        }
    }
}

#[test]
fn same_sheet_disjoint_source_preserves_a_moved_occupied_extension() {
    let mut w = Workbook::new_blank();
    w.sheets.truncate(1);
    w.sheet_mut(0).name = "Data".into();
    for (i, v) in [11., 22., 33.].into_iter().enumerate() {
        w.sheet_mut(0).set(i as u32, 0, n(v));
    }
    let mut link = Source {
        name: "_sc_src_1".into(),
        kind: Kind::Internal {
            sheet: "Data".into(),
            rect: (0, 0, 2, 0),
        },
        at: (4, 3),
        target_sheet: Some("Data".into()),
        rows: 0,
        cols: 0,
        csv_opts: None,
    };
    (link.rows, link.cols) = external::refresh(&mut w, 0, &link).unwrap();
    w.sources.push(link);
    w.sheet_mut(0).set(7, 3, n(999.));
    apply_structural_wb(&mut w, 0, &Structural::InsertRows { at: 1, n: 1 });
    let link = w.sources[0].clone();
    assert_eq!(
        link.kind,
        Kind::Internal {
            sheet: "Data".into(),
            rect: (0, 0, 3, 0)
        }
    );
    assert_eq!((link.at, link.rows, link.cols), ((5, 3), 3, 1));
    assert_eq!(w.sheet(0).value(8, 3), Value::Number(999.));
    let old = output(&w, 0);
    let err = external::refresh(&mut w, 0, &link).expect_err("occupied D9");
    assert!(err.to_string().contains("D9"), "{err}");
    assert_eq!(w.sheet(0).value(8, 3), Value::Number(999.));
    assert_eq!(output(&w, 0), old);
    w.sheet_mut(0).set(8, 3, Cell::default());
    assert_eq!(external::refresh(&mut w, 0, &link).unwrap(), (4, 1));
    assert_eq!(w.sheet(0).formula_of(8, 3), Some("=Data!A4"));
    assert_eq!(w.sheet(0).value(8, 3), Value::Number(33.));
    assert_eq!(w.sheet(0).value(2, 0), Value::Number(22.));
}

// 05 交接对照。给同一业务输入分别走保留 keys 与省略 keys 的公开入口。
// 显式空和清旧在最终内容相同的格上必须记作实际写入，缺列未碰的格必须保留。
#[test]
fn csv_short_rows_explicit_empty_and_retired_cells_match_with_or_without_materialized_keys() {
    for (sep, q) in [(',', '"'), ('，', '＂')] {
        for old in [(0, 0), (2, 3)] {
            for end in [String::new(), sep.to_string(), format!("{sep}{q}{q}")] {
                let text = format!("1{sep}2\n3{end}\n{q}{q}");
                let provided = !end.is_empty();
                let touched = provided || old.0 != 0;
                let mut expected = vec![(4, 3), (4, 4), (5, 3), (6, 3)];
                if touched {
                    expected.push((5, 4));
                }
                if old.0 != 0 {
                    expected.extend([(4, 5), (5, 5)]);
                }
                expected.sort_unstable();
                for key_limit in [None, Some(0)] {
                    let mut sh = Sheet::new("Data");
                    for r in 4..=6 {
                        for c in 3..=5 {
                            // D7 起初已为空。末行带引号空字段仍应在写集中。
                            if (r, c) != (6, 3) {
                                sh.set(r, c, n(999.));
                            }
                        }
                    }
                    let out = external::import_csv_str_parallel_bounded(
                        &mut sh,
                        &text,
                        sep,
                        q,
                        false,
                        &[],
                        old,
                        (4, 3),
                        (7, 6),
                        key_limit,
                        None,
                        &|| true,
                    )
                    .unwrap();
                    assert_eq!((out.rows, out.cols), (3, 2));
                    assert_eq!(out.total_cells, expected.len());
                    let mut input = Vec::new();
                    let mut clear = Vec::new();
                    for (kind, (r1, c1, r2, c2)) in out.footprint.writes() {
                        assert!(r1 <= r2 && c1 <= c2);
                        let points = (r1..=r2).flat_map(|r| (c1..=c2).map(move |c| (r, c)));
                        match kind {
                            external::ImportWrite::Input => input.extend(points),
                            external::ImportWrite::Clear => clear.extend(points),
                        }
                    }
                    let mut want = vec![(4, 3), (4, 4), (5, 3)];
                    if provided {
                        want.push((5, 4));
                    }
                    want.push((6, 3));
                    assert_eq!(input, want);
                    let retired = expected
                        .iter()
                        .copied()
                        .filter(|k| !want.contains(k))
                        .collect::<Vec<_>>();
                    assert_eq!(clear, retired);
                    if key_limit.is_none() {
                        let mut keys = out.keys.expect("explicit keys");
                        keys.sort_unstable();
                        assert_eq!(keys, expected);
                    } else {
                        assert!(out.keys.is_none());
                    }
                    for (r, c, v) in [(4, 3, 1.), (4, 4, 2.), (5, 3, 3.)] {
                        assert_eq!(sh.value(r, c), Value::Number(v));
                    }
                    assert_eq!(
                        sh.value(5, 4),
                        if touched {
                            Value::Empty
                        } else {
                            Value::Number(999.)
                        }
                    );
                    for r in [4, 5] {
                        assert_eq!(
                            sh.value(r, 5),
                            if old.0 != 0 {
                                Value::Empty
                            } else {
                                Value::Number(999.)
                            }
                        );
                    }
                    assert_eq!(sh.value(6, 3), Value::Empty);
                    assert_eq!(sh.value(6, 4), Value::Number(999.));
                    assert_eq!(sh.value(6, 5), Value::Number(999.));
                }
            }
        }
    }
}

#[test]
fn csv_equal_width_chunks_coalesce_even_when_explicit_keys_stop_at_the_boundary() {
    use external::ImportWrite::{Clear, Input};
    let n = sheetcore::undo::COW_BATCH_THRESHOLD / 2;
    let row = format!("{},3\n", "ab".repeat(36));
    let mut text = row.repeat(n);
    assert!(text.len() > 512 * 1024);
    for tail in [false, true] {
        if tail {
            text.push_str("\"\"");
        }
        let mut sh = Sheet::new("Input");
        let result = external::import_csv_str_parallel_with_key_limit(
            &mut sh,
            &text,
            ',',
            '"',
            false,
            &[],
            (0, 0),
            (2, 1),
            Some(n * 2),
            None,
            &|| true,
        )
        .unwrap();
        let mut expected = vec![(Input, (2, 1, n as u32 + 1, 2))];
        if tail {
            expected.push((Input, (n as u32 + 2, 1, n as u32 + 2, 1)));
        }
        assert_eq!(result.keys.is_none(), tail);
        assert_eq!(result.total_cells, n * 2 + usize::from(tail));
        assert_eq!(result.footprint.writes().collect::<Vec<_>>(), expected);
    }
    // The key limit also counts a clear that is implied by a shorter last row.
    let mut sh = Sheet::new("Input");
    let result = external::import_csv_str_parallel_with_key_limit(
        &mut sh,
        &text,
        ',',
        '"',
        false,
        &[],
        (n as u32 + 1, 2),
        (2, 1),
        Some(n * 2 + 1),
        None,
        &|| true,
    )
    .unwrap();
    assert_eq!(
        result.footprint.writes().last(),
        Some((Clear, (n as u32 + 2, 2, n as u32 + 2, 2)))
    );
    assert!(result.keys.is_none());
    assert_eq!(result.total_cells, n * 2 + 2);
}

#[test]
fn a_broken_reference_alone_never_proves_ownership_after_delete_or_reopen() {
    for before in ["=Report!#REF!", "=Report!A2"] {
        let (mut w, source, dest) = setup(false);
        w.sheet_mut(dest).set(
            6,
            3,
            Cell {
                formula: Some(before.into()),
                value: Value::Empty,
            },
        );
        apply_structural_wb(&mut w, source, &Structural::DeleteRows { at: 1, n: 2 });
        assert_eq!(w.sheet(dest).formula_of(6, 3), Some("=Report!#REF!"));
        let link = w.sources[0].clone();
        let original = output(&w, dest);
        assert!(external::refresh(&mut w, dest, &link).is_err());
        assert_eq!(output(&w, dest), original);
    }
    let (mut w, source, dest) = setup(false);
    apply_structural_wb(&mut w, source, &Structural::DeleteRows { at: 2, n: 1 });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pending.xlsx");
    sheetcore::xlsx::save_atomic(&path, &w).unwrap();
    let mut loaded = sheetcore::xlsx::load(&path).unwrap();
    let binding = loaded.sources[0].clone();
    assert_eq!(binding, w.sources[0], "same binding, distinct proof lifetimes");
    let original = output(&loaded, dest);
    let error = external::refresh(&mut loaded, dest, &binding).unwrap_err();
    assert!(error.to_string().contains("D7"), "{error}");
    assert_eq!(output(&loaded, dest), original);
    assert_eq!(external::refresh(&mut w, dest, &binding).unwrap(), (2, 1));
}

#[test]
fn a_visually_empty_cell_in_another_output_is_not_an_unclaimed_extension() {
    let (mut w, source, dest) = setup(false);
    w.sheet_mut(dest).set(7, 3, Cell::default());
    let mut other = w.sources[0].clone();
    other.name = "other".into();
    other.at = (7, 3);
    other.kind = Kind::Csv {
        path: "unused.csv".into(),
        delim: ',',
        header: false,
    };
    other.rows = 1;
    w.sources.push(other);
    apply_structural_wb(&mut w, source, &Structural::InsertRows { at: 1, n: 1 });
    let link = w.sources[0].clone();
    let original = output(&w, dest);
    assert!(
        external::refresh(&mut w, dest, &link)
            .unwrap_err()
            .to_string()
            .contains("D8")
    );
    assert_eq!(output(&w, dest), original);
    w.sources[1].target_sheet = Some("Elsewhere".into());
    assert_eq!(external::refresh(&mut w, dest, &link).unwrap(), (4, 1));
}
