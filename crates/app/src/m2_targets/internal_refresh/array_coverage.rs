use super::*;
use sheetcore::model::CellRef;

#[test]
fn array_coverage_unions_only_successful_sources_and_counts_existing_tail_retirement() {
    let env = fixture("m2-refresh-array-coverage");
    let _lang = env.chinese_controls();
    for case in ["two", "blank", "retire", "repeat", "broken"] {
        let (ctx, mut a) = pair(&env);
        let files = [env.path("left.csv"), env.path("right.csv")];
        let sources = if case == "retire" { 1usize } else { 2 };
        for (i, path) in files.iter().enumerate().take(sources) {
            let cell = (0, if case == "repeat" { 0 } else { i as u32 });
            std::fs::write(path, if case == "retire" { "1,2" } else { "1" }).unwrap();
            a.sel = cell;
            a.sel_end = cell;
            a.import_csv_choice(path, ',', false, None, '"', &[]);
            a.finish_csv_probe();
            assert_eq!(a.wb.sources.len(), i + 1, "{}", a.status);
            assert_eq!(a.wb.sources[i].at, cell);
            assert_eq!(
                (a.wb.sources[i].rows, a.wb.sources[i].cols),
                if case == "retire" { (1, 2) } else { (1, 1) }
            );
        }
        // 既有来源之上建立一个不可拆分的传统数组。这里直接布置模型，刷新用应用入口。
        let s = a.wb.sheet_mut(0);
        s.set(0, 1, Cell::default());
        s.set(0, 3, number(11.));
        s.set(0, 4, number(12.));
        s.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=$D$1:$E$1*2".into()),
            },
        );
        s.arrays.push((CellRef::new(0, 0), (0, 0, 0, 1)));
        recalc_all_force(&mut a.wb);
        let check_before = |w: &Workbook| {
            let s = w.sheet(0);
            assert_eq!(s.arrays, [(CellRef::new(0, 0), (0, 0, 0, 1))]);
            assert_eq!(s.formula_of(0, 0), Some("=$D$1:$E$1*2"));
            assert_eq!(
                (s.value(0, 0), s.value(0, 1)),
                (Value::Number(22.), Value::Number(24.))
            );
        };
        check_before(&a.wb);
        let bindings = a.wb.sources.clone();
        let mark = (a.wb.dirty, a.doc_gen, a.undo.depth(), a.undo.top_undo_id());
        let version = a.wb.sheet(0).cell_version().clone();
        std::fs::write(&files[0], "3").unwrap();
        let second = match case {
            "broken" => "\"unclosed",
            "blank" => "\"\"",
            _ => "4",
        };
        if sources == 2 {
            std::fs::write(&files[1], second).unwrap();
        }
        a.ribbon_action("RefreshImport", &ctx);
        assert!(a.app.csv_job.is_some());
        a.finish_csv_probe();
        if matches!(case, "broken" | "repeat") {
            // 来源失败不能替第一份 A1 补齐 B1；两个成功来源都到 A1 同样不算完整。
            assert!(a.status.contains("数组"), "{case}: {}", a.status);
            assert_eq!(
                (a.wb.dirty, a.doc_gen, a.undo.depth(), a.undo.top_undo_id()),
                mark
            );
            assert_eq!(a.wb.sheet(0).cell_version(), &version);
            assert_eq!(a.wb.sources, bindings);
            check_before(&a.wb);
            continue;
        }
        let check_after = |w: &Workbook| {
            let s = w.sheet(0);
            assert!(s.arrays.is_empty());
            assert!(s.formula_of(0, 0).is_none());
            assert_eq!(s.value(0, 0), Value::Number(3.));
            assert_eq!(
                s.value(0, 1),
                if case == "two" {
                    Value::Number(4.)
                } else {
                    Value::Empty
                }
            );
            assert_eq!(w.sources.len(), sources);
            assert!(w.sources.iter().all(|src| (src.rows, src.cols) == (1, 1)));
        };
        assert_eq!(a.undo.depth(), (mark.2.0 + 1, 0), "{case}: {}", a.status);
        recalc_all_force(&mut a.wb);
        check_after(&a.wb);
        a.do_undo(false);
        recalc_all_force(&mut a.wb);
        check_before(&a.wb);
        assert_eq!(a.wb.sources, bindings);
        a.do_undo(true);
        recalc_all_force(&mut a.wb);
        check_after(&a.wb);
        check_after(&reopen(&env, &format!("union-{case}.xlsx"), &a.wb));
    }
}
