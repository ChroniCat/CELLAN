#![cfg(test)]
use super::*;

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
fn m5p2d_799_backup_preview_maps_absent_xf_to_the_first_file_style() {
    let temp = tempfile::tempdir().unwrap();
    for (axis, first) in [(true, 10), (false, 10), (true, 0), (false, 14)] {
        let p = temp.path().join(format!("vault{axis}{first}.xlsx"));
        specimen(&p, axis, first);
        let fast = preview_ooxml_file(&p, None, 6, 5).unwrap().unwrap();
        assert_eq!(fast[0].rows[0][0], fast[0].rows[0][1]);
        if first == 10 {
            assert_eq!(fast[0].rows[0][0], "25.00%");
        }
        assert_eq!(fast[0].rows[0][2], "0.25");
        assert_eq!(fast[0].rows[1][0], fast[0].rows[1][1]);
        if axis {
            let wb = crate::xlsx::load(&p).unwrap();
            for c in 0..3 {
                assert_eq!(fast[0].rows[0][c], wb.display_cell(0, 0, c as u32));
            }
        }
    }
}
