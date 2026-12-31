#![cfg(test)]

use crate::{
    Cell, Value, Workbook,
    sort_filter::{Filter, TopFilter},
    xlsx,
};

#[test]
fn m5p3a_1212_core_top_percent_over_100_normalizes_consistently_across_xlsx_and_xls() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Workbook with 101% top filter must normalize to 100% consistently across XLSX and XLS.
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("收入".into()), formula: None });
        for i in 1..=5u32 {
            sh.set(i, 0, Cell { value: Value::Number(f64::from(i)), formula: None });
        }
        let mut f = Filter::new(0, 0, 5, 0);
        f.top_filters.insert(
            0,
            TopFilter {
                top: true,
                percent: true,
                count: 101,
            },
        );
        sh.filter = Some(f);
    }

    let xlsx_path = dir.path().join("top101.xlsx");
    let xls_path = dir.path().join("top101.xls");
    xlsx::save_atomic(&xlsx_path, &wb).unwrap();
    xlsx::save_atomic(&xls_path, &wb).unwrap();

    let from_xlsx = xlsx::load(&xlsx_path).unwrap();
    let from_xls = xlsx::load(&xls_path).unwrap();
    let expected_100 = Some(&TopFilter {
        top: true,
        percent: true,
        count: 100,
    });
    assert_eq!(
        from_xlsx
            .sheet(0)
            .filter
            .as_ref()
            .and_then(|f| f.top_filters.get(&0)),
        expected_100,
        "XLSX roundtrip must clamp percent TopFilter > 100 to 100%"
    );
    assert_eq!(
        from_xls
            .sheet(0)
            .filter
            .as_ref()
            .and_then(|f| f.top_filters.get(&0)),
        expected_100,
        "XLS roundtrip must clamp percent TopFilter > 100 to 100%"
    );
    assert!(
        crate::xls_autofilter::can_write_sheet(from_xlsx.sheet(0)),
        "normalized 100% TopFilter loaded from XLSX must remain BIFF8-compatible"
    );

    // 2. Hand-crafted XLSX containing <top10 percent="1" val="101"/> also normalizes to 100%.
    let external_path = dir.path().join("external_top101.xlsx");
    xlsx::save_atomic(&external_path, &Workbook::new_blank()).unwrap();
    let sheet_xml = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Val</t></is></c></row><row r="2"><c r="A2"><v>10</v></c></row><row r="3"><c r="A3"><v>20</v></c></row></sheetData><autoFilter ref="A1:A3"><filterColumn colId="0"><top10 top="1" percent="1" val="101"/></filterColumn></autoFilter></worksheet>"#;
    crate::fixups::write_parts(
        &external_path,
        &[(
            "xl/worksheets/sheet1.xml".into(),
            sheet_xml.as_bytes().to_vec(),
        )],
    )
    .unwrap();
    let loaded_ext = xlsx::load(&external_path).unwrap();
    assert_eq!(
        loaded_ext
            .sheet(0)
            .filter
            .as_ref()
            .and_then(|f| f.top_filters.get(&0)),
        expected_100,
        "loading external XLSX with top10 percent=1 val=101 must clamp to 100%"
    );

    // 3. Boundary controls: 100% and 500 items roundtrip intact in both XLSX and XLS.
    for (tag, tf) in [
        (
            "pct100",
            TopFilter {
                top: true,
                percent: true,
                count: 100,
            },
        ),
        (
            "items500",
            TopFilter {
                top: true,
                percent: false,
                count: 500,
            },
        ),
    ] {
        let mut ctrl = Workbook::new_blank();
        {
            let sh = ctrl.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("收入".into()), formula: None });
            for i in 1..=5u32 {
                sh.set(i, 0, Cell { value: Value::Number(f64::from(i)), formula: None });
            }
            let mut f = Filter::new(0, 0, 5, 0);
            f.top_filters.insert(0, tf);
            sh.filter = Some(f);
        }
        assert!(
            crate::xls_autofilter::can_write_sheet(ctrl.sheet(0)),
            "{tag}: valid boundary must be BIFF8-compatible"
        );
        for ext in ["xlsx", "xls"] {
            let p = dir.path().join(format!("{tag}.{ext}"));
            xlsx::save_atomic(&p, &ctrl).unwrap();
            let got = xlsx::load(&p).unwrap();
            assert_eq!(
                got.sheet(0)
                    .filter
                    .as_ref()
                    .and_then(|f| f.top_filters.get(&0)),
                Some(&tf),
                "{tag}: {ext} boundary control mismatch"
            );
        }
    }
}
