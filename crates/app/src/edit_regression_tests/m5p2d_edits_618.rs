#![cfg(test)]
use super::*;

#[test]
fn m5p2d_618_table_header_input_never_diverges_from_structured_references() {
    let env = crate::test_env::TestEnv::new("structured-title");
    for (i, (label, expected)) in [
        ("Cost", Some("Cost")),
        ("2026", Some("2026")),
        ("12%", Some("12%")),
        ("2026-06-13", Some("2026-06-13")),
        ("'2026", Some("2026")),
        ("=100+1", None),
        ("", None),
        ("  ", None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut a = app();
        let sh = a.wb.sheet_mut(0);
        sh.tables.push(sheetcore::table::Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 2, 1),
            columns: vec!["Amount".into(), "Tax".into()],
            column_ids: vec![1, 2],
            header_row: true,
            ..Default::default()
        });
        sh.set(0, 0, text("Amount"));
        sh.set(0, 1, text("Tax"));
        sh.set(1, 0, number(11.));
        sh.set(2, 0, number(22.));
        sh.set(4, 0, formula("=SUM(Sales[Amount])"));
        sheetcore::formula::recalc_all_force(&mut a.wb);
        let before = a.undo.depth();
        a.sel = (0, 0);
        a.sel_end = a.sel;
        // The direct-edit rename transaction also rewrites external formulas.
        // Generic clear/replace operations must not bypass it.
        a.sel_end = (1, 0);
        a.clear_values();
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("Amount"));
        assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(11.));
        assert_eq!(a.undo.depth(), before);
        a.sel_end = a.sel;
        assert!(
            a.execute_single_replace_tx(0, 0, 0, text("Net"), None)
                .is_err()
        );
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("Amount"));
        assert_eq!(a.undo.depth(), before);
        a.begin_edit(Some(label.into()));
        let ok = a.commit_edit(None);
        assert_eq!(ok, expected.is_some(), "{label} {}", a.status);
        let hdr = expected.unwrap_or("Amount");
        let check = |wb: &Workbook| {
            let s = wb.sheet(0);
            assert_eq!(s.value(0, 0), Value::Text(hdr.into()));
            assert_eq!(s.tables[0].columns[0], hdr);
            assert_eq!(s.formula_of(4, 0).unwrap(), format!("=SUM(Sales[{hdr}])"));
        };
        check(&a.wb);
        if !ok {
            assert_eq!(a.undo.depth(), before);
            assert!(a.editing.is_some());
            continue;
        }
        let p = env.path(&format!("head-{i}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        if i == 1 {
            env.retain_xlsx("edits-618-header", &p);
        }
        check(&sheetcore::xlsx::load(&p).unwrap());
        a.do_undo(false);
        assert_eq!(a.wb.sheet(0).tables[0].columns[0], "Amount");
        a.do_undo(true);
        check(&a.wb);
    }
}
