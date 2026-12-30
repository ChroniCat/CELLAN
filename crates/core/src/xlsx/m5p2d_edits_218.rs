#![cfg(test)]

fn specimen(path: &std::path::Path, axis: bool, first: u16) {
    let mut wb = crate::Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        crate::Cell {
            value: crate::Value::Number(0.25),
            formula: None,
        },
    );
    crate::xlsx::save_atomic(path, &wb).unwrap();
    crate::patch::rewrite_zip(path,|name,body|{
        if name=="xl/worksheets/sheet1.xml" {
            let cols=if axis {r#"<cols><col min="1" max="3" width="12" style="1"/></cols>"#}else{""};
            return format!(r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">{cols}<sheetData><row r="1"><c r="A1"><v>0.25</v></c><c r="B1" s="0"><v>0.25</v></c><c r="C1" s="1"><v>0.25</v></c></row><row r="2"><c r="A2"><v>45292</v></c><c r="B2" s="0"><v>45292</v></c></row></sheetData></worksheet>"#).into_bytes();
        }
        if name=="xl/styles.xml" {
            let src=String::from_utf8(body).unwrap();
            let p=src.find("<cellXfs").unwrap();
            let q=src.find("</cellXfs>").unwrap();
            return format!(r#"{}<cellXfs count="2"><xf numFmtId="{first}" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/><xf numFmtId="2" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>{}"#,&src[..p],&src[q..]).into_bytes();
        }
        body
    }).unwrap();
}

#[test]
fn m5p2d_218_implicit_value_uses_custom_xf_zero() {
    let tmp = tempfile::tempdir().unwrap();
    for (first, axis) in [
        (10, false),
        (14, false),
        (0, false),
        (10, true),
        (14, true),
        (0, true),
    ] {
        let p = tmp.path().join(format!("xf{first}-{axis}.xlsx"));
        specimen(&p, axis, first);
        let mut wb = crate::xlsx::load(&p).unwrap();
        for round in 0..2 {
            assert_eq!(
                wb.display_cell(0, 0, 0),
                wb.display_cell(0, 0, 1),
                "first={first} round={round}"
            );
            assert_eq!(wb.display_cell(0, 1, 0), wb.display_cell(0, 1, 1));
            if first == 10 {
                assert_eq!(wb.display_cell(0, 0, 0), "25.00%");
            }
            if first == 14 {
                assert_ne!(wb.display_cell(0, 1, 0), "45292");
            }
            assert_eq!(wb.sheet(0).value(0, 0), crate::Value::Number(0.25));
            assert!(wb.sheet(0).explicit_style_of(3, 0).is_none());
            if round == 0 {
                wb.sheet_mut(0).set(
                    9,
                    9,
                    crate::Cell {
                        value: crate::Value::Number(19.),
                        formula: None,
                    },
                );
                crate::xlsx::save_atomic(&p, &wb).unwrap();
                wb = crate::xlsx::load(&p).unwrap();
            }
        }
    }
}

#[test]
fn m5p2d_218_implicit_value_respects_hidden_unlocked_general_xf_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("protection.xlsx");
    specimen(&p, false, 0);
    crate::patch::rewrite_zip(&p, |name, body| {
        if name != "xl/styles.xml" {
            return body;
        }
        String::from_utf8(body)
            .unwrap()
            .replacen(
                r#"xfId="0" applyNumberFormat="1"/>"#,
                r#"xfId="0" applyNumberFormat="1" applyProtection="1"><protection locked="0" hidden="1"/></xf>"#,
                1,
            )
            .into_bytes()
    })
    .unwrap();
    let wb = crate::xlsx::load(&p).unwrap();
    for c in 0..2 {
        let st = wb.styles.get(wb.sheet(0).style_of(0, c));
        assert!(st.hidden && !st.locked);
    }
    assert!(wb.sheet(0).explicit_style_of(3, 0).is_none());
}
