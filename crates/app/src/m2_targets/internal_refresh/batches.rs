use super::*;

// 两条原来不相交的链接分别从 D1 向下及 A4 向右。两次来源结构操作后，
// 只有 D4 同时属于两条新增带。共用的初始快照才是判断其是否已有输入的依据。
#[cfg(test)]
fn intersecting(
    env: &TestEnv,
    vertical_first: bool,
    occupied: bool,
) -> (egui::Context, Box<SheetApp>) {
    let (ctx, mut a) = pair(env);
    for i in 0..3 {
        a.wb.fixture_sheet_mut(1).set(i, 0, number(11. * f64::from(i + 1)));
        a.wb.fixture_sheet_mut(1).set(5, i + 2, number(41. + f64::from(i)));
    }
    if occupied {
        a.wb.fixture_sheet_mut(0).set(3, 3, number(999.));
    }
    let links = [((0, 3), "Report!A1:A3"), ((3, 0), "Report!C6:E6")];
    let first = usize::from(!vertical_first);
    for i in [first, first ^ 1] {
        let (at, spec) = links[i];
        add_link(&mut a, &ctx, at, spec);
    }
    shift(&mut a, false, true, 1);
    shift(&mut a, true, true, 3);
    let down = &a.wb.sources[first];
    let right = &a.wb.sources[first ^ 1];
    assert_eq!(down.at, (0, 3));
    assert_eq!(right.at, (3, 0));
    assert_eq!((down.rows, down.cols), (3, 1));
    assert_eq!((right.rows, right.cols), (1, 3));
    assert_eq!(
        down.kind,
        Kind::Internal {
            sheet: "Report".into(),
            rect: (0, 0, 3, 0)
        }
    );
    assert_eq!(
        right.kind,
        Kind::Internal {
            sheet: "Report".into(),
            rect: (6, 2, 6, 5)
        }
    );
    assert_eq!(a.wb.sheet(0).formula_of(1, 3), Some("=Report!A3"));
    assert_eq!(a.wb.sheet(0).formula_of(3, 1), Some("=Report!E7"));
    assert_eq!(
        a.wb.sheet(0).value(3, 3),
        if occupied {
            Value::Number(999.)
        } else {
            Value::Empty
        }
    );
    (ctx, a)
}

#[cfg(test)]
fn cross(w: &Workbook) -> [(Value, Option<String>); 7] {
    let mut w = w.clone();
    recalc_all_force(&mut w);
    [(0, 3), (1, 3), (2, 3), (3, 0), (3, 1), (3, 2), (3, 3)].map(|(r, c)| {
        (
            w.sheet(0).value(r, c),
            w.sheet(0).formula_of(r, c).map(str::to_owned),
        )
    })
}

#[test]
fn intersecting_growth_uses_original_empty_cell_and_last_successful_source_in_order() {
    let env = fixture("m2-link-order");
    let _lang = env.chinese_controls();
    for vertical_first in [true, false] {
        let (ctx, mut a) = intersecting(&env, vertical_first, false);
        let prior = cross(&a.wb);
        let old = a.wb.sources.clone();
        let depth = a.undo.depth().0;
        a.ribbon_action("RefreshImport", &ctx);
        a.finish_csv_probe();
        assert!(a.status.contains("已刷新 2"), "{}", a.status);
        assert_eq!(a.undo.depth(), (depth + 1, 0));
        let mut want = [
            (11., "A1"),
            (0., "A2"),
            (22., "A3"),
            (41., "C7"),
            (0., "D7"),
            (42., "E7"),
            (33., "A4"),
        ];
        if vertical_first {
            want[6] = (43., "F7");
        }
        let want = want.map(|(v, pos)| (Value::Number(v), Some(format!("=Report!{pos}"))));
        assert_eq!(cross(&a.wb), want);
        let fresh = a.wb.sources.clone();
        for src in &fresh {
            assert_eq!(
                (src.rows, src.cols),
                if src.at == (0, 3) { (4, 1) } else { (1, 4) }
            );
        }
        a.do_undo(false);
        assert_eq!(a.undo.depth(), (depth, 1));
        assert_eq!(a.wb.sources, old);
        assert_eq!(cross(&a.wb), prior);
        a.do_undo(true);
        assert_eq!(a.wb.sources, fresh);
        assert_eq!(cross(&a.wb), want);
        let w = reopen(&env, &format!("ordered-{vertical_first}.xlsx"), &a.wb);
        assert_eq!(cross(&w), want);
        assert_eq!(w.sources, fresh);
    }
}

#[test]
fn neither_growing_link_owns_999_but_an_independent_csv_may_still_refresh() {
    let env = fixture("m2-link-mixed-conflict");
    let _lang = env.chinese_controls();
    for first in [true, false] {
        let (ctx, mut a) = intersecting(&env, first, true);
        let path = env.path(&format!("independent-{first}.csv"));
        std::fs::write(&path, "77").unwrap();
        a.sel = (0, 6);
        a.sel_end = a.sel;
        a.import_csv_choice(&path, ',', false, None, '"', &[]);
        a.finish_csv_probe();
        assert_eq!(a.wb.sources.len(), 3);
        assert_eq!(a.wb.sheet(0).value(0, 6), Value::Number(77.));
        let old = a.wb.sources.clone();
        let prior = cross(&a.wb);
        assert_eq!(prior[6], (Value::Number(999.), None));
        let depth = a.undo.depth().0;
        std::fs::write(&path, "88").unwrap();
        a.ribbon_action("RefreshImport", &ctx);
        a.finish_csv_probe();
        assert!(
            a.status.contains("成功 1，失败 2") && a.status.contains("D4"),
            "{}",
            a.status
        );
        assert_eq!(a.undo.depth(), (depth + 1, 0));
        assert_eq!(a.wb.sheet(0).value(0, 6), Value::Number(88.));
        assert_eq!(a.wb.sources, old);
        assert_eq!(cross(&a.wb), prior);
        a.do_undo(false);
        assert_eq!(a.wb.sheet(0).value(0, 6), Value::Number(77.));
        assert_eq!(a.wb.sources, old);
        assert_eq!(cross(&a.wb), prior);
        a.do_undo(true);
        let w = reopen(&env, &format!("kept-{first}.xlsx"), &a.wb);
        assert_eq!(w.sheet(0).value(0, 6), Value::Number(88.));
        assert_eq!(cross(&w), prior);
        assert_eq!(
            (w.sources[0].rows, w.sources[0].cols),
            (old[0].rows, old[0].cols)
        );
        assert_eq!(
            (w.sources[1].rows, w.sources[1].cols),
            (old[1].rows, old[1].cols)
        );
    }
}

#[test]
fn empty_looking_input_and_merged_blank_are_not_free_growth_space() {
    let env = fixture("m2-link-not-free");
    let _lang = env.chinese_controls();
    for merged in [false, true] {
        let (ctx, mut a) = shifted(&env, false, true, 1, false);
        if merged {
            a.wb.fixture_sheet_mut(0).merges.push((3, 0, 3, 1));
        } else {
            a.sel = (3, 0);
            a.sel_end = a.sel;
            a.begin_edit(Some("=\"\"".into()));
            assert!(a.commit_edit(None), "{}", a.status);
            assert_eq!(a.wb.sheet(0).formula_of(3, 0), Some("=\"\""));
        }
        assert_eq!(a.wb.display_cell(0, 3, 0), "");
        reject(&ctx, &mut a, false);
        if merged {
            assert!(a.wb.sheet(0).merges.iter().any(|x| *x == (3, 0, 3, 1)));
        } else {
            assert_eq!(a.wb.sheet(0).formula_of(3, 0), Some("=\"\""));
        }
    }
}

#[test]
fn manually_replacing_the_tail_before_source_deletion_cannot_create_retirement_rights() {
    let env = fixture("m2-link-before-delete");
    let _lang = env.chinese_controls();
    for h in [false, true] {
        let (ctx, mut a) = pair(&env);
        for offset in 0..3 {
            set_at(&mut a.wb, 1, h, offset, f64::from(11 * (offset + 1)));
        }
        link(
            &mut a,
            &ctx,
            if h { "Report!A1:C1" } else { "Report!A1:A3" },
        );
        a.sel = coord(h, 2);
        a.sel_end = a.sel;
        a.begin_edit(Some("999".into()));
        assert!(a.commit_edit(None));
        shift(&mut a, h, false, 1);
        binding(&a.wb, h, 3, 2);
        assert_eq!(line(&a.wb, h)[2], (Value::Number(999.), None));
        reject(&ctx, &mut a, h);
        let w = reopen(&env, &format!("literal-{h}.xlsx"), &a.wb);
        binding(&w, h, 3, 2);
        assert_eq!(line(&w, h)[2], (Value::Number(999.), None));
    }
}

#[test]
fn mixed_resize_with_cow_sibling_rechecks_the_retired_strip_but_not_the_unused_corner() {
    let env = fixture("m2-link-cow");
    let _lang = env.chinese_controls();
    for retired in [true, false] {
        let (ctx, mut a) = pair(&env);
        for r in 0..2 {
            for c in 0..3 {
                a.wb.fixture_sheet_mut(1)
                    .set(r, c, number(f64::from(11 + 10 * r + c)));
            }
        }
        link(&mut a, &ctx, "Report!A1:C2");
        shift(&mut a, false, true, 1);
        shift(&mut a, true, false, 2);
        let path = env.path(&format!("sibling-{retired}.csv"));
        std::fs::write(&path, "17").unwrap();
        a.sel = (0, 5);
        a.sel_end = a.sel;
        a.import_csv_choice(&path, ',', false, None, '"', &[]);
        a.finish_csv_probe();
        assert_eq!(a.wb.sources.len(), 2);
        let before = a.wb.sources.clone();
        assert_eq!((before[0].rows, before[0].cols), (2, 3));
        assert_eq!(before[1].at, (0, 5));
        let count = sheetcore::undo::COW_BATCH_THRESHOLD + 1;
        let last = (count - 1) as u32;
        std::fs::write(&path, "18\n".repeat(count)).unwrap();
        a.ribbon_action("RefreshImport", &ctx);
        assert!(a.app.csv_job.is_some());
        // 接收结果前模拟一格已提交的改动，C2 属于退出带，C3 仅位于最大包围框内。
        let r = if retired { 1 } else { 2 };
        a.wb.fixture_sheet_mut(0).set(r, 2, number(707.));
        let stamp = (a.doc_gen, a.wb.dirty, a.undo.depth());
        a.finish_csv_probe();
        assert_eq!(a.wb.sheet(0).value(r, 2), Value::Number(707.));
        if retired {
            assert!(a.status.contains("已改变"), "{}", a.status);
            assert_eq!(a.wb.sources, before);
            assert_eq!(a.wb.sheet(0).value(0, 5), Value::Number(17.));
            assert_eq!(a.wb.sheet(0).value(last, 5), Value::Empty);
            assert_eq!(a.wb.sheet(0).value(2, 0), Value::Empty);
            assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), stamp);
        } else {
            assert!(a.status.contains("已刷新 2"), "{}", a.status);
            assert_eq!(a.undo.depth(), (stamp.2.0 + 1, 0));
            assert_eq!((a.wb.sources[0].rows, a.wb.sources[0].cols), (3, 2));
            assert_eq!(a.wb.sources[1].rows as usize, count);
            assert_eq!(a.wb.sheet(0).value(last, 5), Value::Number(18.));
            assert_eq!(a.wb.sheet(0).value(1, 2), Value::Empty);
            assert_eq!(a.wb.sheet(0).formula_of(1, 2), None);
            assert_eq!(a.wb.sheet(0).formula_of(2, 0), Some("=Report!A3"));
            a.do_undo(false);
            assert_eq!(a.wb.sources, before);
            assert_eq!(a.wb.sheet(0).value(2, 2), Value::Number(707.));
            assert_eq!(a.wb.sheet(0).value(0, 5), Value::Number(17.));
            assert_eq!(a.wb.sheet(0).value(last, 5), Value::Empty);
            assert_eq!(a.wb.sheet(0).formula_of(1, 2), Some("=Report!#REF!"));
        }
    }
}

#[test]
fn ragged_csv_rechecks_a_trailing_explicit_empty_but_keeps_unwritten_cells_at_both_key_limits() {
    let env = fixture("m2-csv-keys");
    let _lang = env.chinese_controls();
    let threshold = sheetcore::undo::COW_BATCH_THRESHOLD;
    for total in [threshold, threshold + 1] {
        for supplied in [false, true] {
            let (_, mut a) = pair(&env);
            let path = env.path(&format!("ragged-{total}-{supplied}.csv"));
            let mut input = String::from("1,2\n3");
            if supplied {
                input.push_str(",\"\"");
            }
            input.push('\n');
            let tail = total - 3 - usize::from(supplied);
            input.push_str(&"42\n".repeat(tail));
            std::fs::write(&path, input).unwrap();
            let depth = a.undo.depth();
            a.import_csv_choice(&path, ',', false, None, '"', &[]);
            assert!(a.app.csv_job.is_some());
            a.wb.fixture_sheet_mut(0).set(1, 1, number(707.));
            a.finish_csv_probe();
            assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(707.));
            if supplied {
                assert!(a.status.contains("已改变"), "{}", a.status);
                assert_eq!(a.undo.depth(), depth);
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Empty);
                assert!(a.wb.sources.is_empty());
            } else {
                assert_eq!(a.undo.depth(), (depth.0 + 1, 0), "{}", a.status);
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(1.));
                assert_eq!(a.wb.sheet(0).value(tail as u32 + 1, 0), Value::Number(42.));
                assert_eq!(a.wb.sources.len(), 1);
                a.do_undo(false);
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Empty);
                assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(707.));
            }
        }
    }
}
