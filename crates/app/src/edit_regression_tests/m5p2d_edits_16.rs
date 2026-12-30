#![cfg(test)]
use super::*;

#[test]
fn m5p2d_16_full_style_table_never_reuses_the_last_unrelated_date() {
    use sheetcore::style::CellStyle;
    let env = crate::test_env::TestEnv::new("full-styles");
    let _lang = env.chinese_controls();
    let mut a = app();
    let existing = a.wb.styles.intern(CellStyle {
        italic: true,
        ..a.wb.styles.get(0).clone()
    });
    let mut near = None;
    for i in 0..65536u32 {
        let n = a.wb.styles.len();
        if n == 65534 {
            near = Some(a.wb.styles.clone());
        }
        if n == 65535 {
            break;
        }
        a.wb.styles.intern(CellStyle {
            fill: Some([i as u8, (i >> 8) as u8, 1]),
            format: if n == 65534 {
                "yyyy-mm-dd".into()
            } else {
                "".into()
            },
            ..Default::default()
        });
    }
    assert_eq!(a.wb.styles.len(), 65535);
    assert_eq!(a.wb.styles.get(65534).format, "yyyy-mm-dd");
    a.wb.sheet_mut(0).set(0, 0, number(45000.));
    for n in [1, 1024, 1025] {
        a.sel = (0, 0);
        a.sel_end = (n - 1, 0);
        let before = (a.undo.depth(), a.wb.dirty);
        a.apply_style(|s| s.bold = true);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(45000.));
        assert_eq!(a.wb.sheet(0).style_of(0, 0), 0, "n={n}");
        assert_eq!(a.wb.sheet(0).style_of(n - 1, 0), 0);
        assert_eq!((a.undo.depth(), a.wb.dirty), before);
        assert!(a.status.contains("上限"));
    }
    a.sel_end = (0, 0);
    a.apply_style(|s| s.italic = true);
    assert_eq!(a.wb.sheet(0).style_of(0, 0), existing);
    a.do_undo(false);
    assert_eq!(a.wb.sheet(0).style_of(0, 0), 0);
    // 第一格可复用，第二格缺少同时具备日期和斜体的样式，必须一起拒绝。
    a.wb.sheet_mut(0).set_style(1, 0, 65534);
    a.sel = (0, 0);
    a.sel_end = (1, 0);
    let depth = a.undo.depth();
    a.apply_style(|s| s.italic = true);
    assert_eq!(a.wb.sheet(0).style_of(0, 0), 0);
    assert_eq!(a.wb.sheet(0).style_of(1, 0), 65534);
    assert_eq!(a.undo.depth(), depth);

    a.sel = (6, 0);
    a.sel_end = (6, sheetcore::sync::MAX_COLS - 1);
    a.apply_style(|s| s.bold = true);
    assert_eq!(a.undo.depth(), depth);
    assert!(a.wb.sheet(0).row_styles.is_empty());
    assert!(a.status.contains("上限"));

    // One remaining slot is insufficient for two new styles. No partial IDs.
    a.wb.styles = near.unwrap();
    a.wb.sheet_mut(0).set_style(1, 0, existing);
    a.sel = (0, 0);
    a.sel_end = (1, 0);
    a.apply_style(|s| s.bold = true);
    assert_eq!(a.wb.styles.len(), 65534);
    assert_eq!(a.undo.depth(), depth);
    assert_eq!(a.wb.sheet(0).style_of(0, 0), 0);
    assert_eq!(a.wb.sheet(0).style_of(1, 0), existing);
    a.sel_end = (0, 0);
    a.apply_style(|s| s.bold = true);
    assert_eq!(a.wb.styles.len(), 65535);
    assert_eq!(a.wb.sheet(0).style_of(0, 0), 65534);
    assert!(a.wb.styles.get(65534).bold);

    use sheetcore::lookup_fill::{LookupColumn, LookupRequest, merged_style, plan_on_snapshot};
    use sheetcore::other_book::{OtherSheet, Snapshot};
    let mut source = Workbook::new_blank();
    let date = source.styles.intern_with_quote(
        CellStyle {
            format: "yyyy/m/d".into(),
            ..Default::default()
        },
        true,
    );
    for book in [&mut source, &mut a.wb] {
        for (r, c, t) in [(0, 0, "编号"), (0, 1, "到账日"), (1, 0, "A")] {
            book.sheet_mut(0).set(
                r,
                c,
                Cell {
                    formula: None,
                    value: Value::text(t),
                },
            );
        }
        book.sheet_mut(0).set(1, 1, number(45123.));
    }
    source.sheet_mut(0).set_style(1, 1, date);
    let layout =
        |book: &Workbook| sheetcore::sheet_split::detect_layout(book.sheet(0), (0, 0)).unwrap();
    let req = LookupRequest {
        target: layout(&a.wb),
        source: layout(&source),
        keys: vec![(0, 0)],
        columns: vec![LookupColumn {
            source: 1,
            target: None,
        }],
        duplicates: Default::default(),
        overwrite: false,
    };
    let snapshot = Snapshot {
        book: a.wb.clone(),
        recalc: false,
        other: Some(OtherSheet {
            book: std::sync::Arc::new(source.clone()),
            index: 0,
            name: "Other".into(),
        }),
    };
    assert!(
        plan_on_snapshot(snapshot, 0, a.wb.sheets.len(), &req, &|| false)
            .err()
            .unwrap()
            .to_string()
            .contains("上限")
    );
    let mut formats = a.wb.styles.clone();
    assert!(merged_style(&mut formats, 0, &source.styles, date).is_err());
    assert!(merged_style(&mut formats, 0, &source.styles, u16::MAX).is_err());
    assert_eq!(source.styles.get(date).format, "yyyy/m/d");
    assert!(source.styles.quote_of(date));
}
