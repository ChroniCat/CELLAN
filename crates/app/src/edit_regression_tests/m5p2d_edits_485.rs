#![cfg(test)]
use super::*;

#[test]
fn m5p2d_485_sparse_xmlss_keeps_row_style_over_gaps_and_empty_rows() {
    use crate::office_clipboard::{XmlssRawParse, parse_raw_xmlss_checked};
    let _env = crate::test_env::TestEnv::new("m5p2d-485");
    let xml = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Styles><Style ss:ID="sColD"><Interior ss:Pattern="Solid" ss:Color="#445566"/></Style><Style ss:ID="sRow"><Font ss:Italic="1"/></Style></Styles><Worksheet><Table ss:ExpandedColumnCount="4" ss:ExpandedRowCount="3"><Column ss:Index="4" ss:StyleID="sColD"/><Row ss:StyleID="sRow"><Cell ss:Index="2"><Data ss:Type="String">B1</Data></Cell></Row><Row ss:StyleID="sRow"/><Row><Cell ss:Index="4"><Data ss:Type="String">D3</Data></Cell></Row></Table></Worksheet></Workbook>"##;

    for xml in [
        xml.to_string(),
        xml.replace(
            r#"<Row ss:StyleID="sRow"/>"#,
            r#"<Row ss:StyleID="sRow" ss:Span="1"/>"#,
        ),
    ] {
        let dense = sheetcore::clipboard_xmlss::parse(&xml);
        let mut a = app();
        let XmlssRawParse::Sparse(sb) = parse_raw_xmlss_checked(xml.as_bytes(), false) else {
            panic!("expected sparse")
        };
        a.paste_sparse_xmlss(&sb);
        let borrowed = sheetcore::clipboard_xmlss::parse_sparse_borrowed(&xml, false).unwrap();
        for (r, row) in dense.rows.iter().enumerate() {
            for (c, cell) in row.iter().enumerate() {
                let (r, c) = (r as u32, c as u32);
                let st = a.wb.styles.get(a.wb.sheet(0).style_of(r, c));
                assert_eq!(st.italic, cell.style.italic, "r={r},c={c}");
                if cell.style.italic {
                    let entry = borrowed
                        .cells
                        .iter()
                        .find(|item| (item.row, item.col) == (r, c))
                        .unwrap();
                    assert!(borrowed.styles[entry.style_idx as usize].italic);
                }
            }
        }
        assert_eq!(a.wb.sheet(0).value(0, 1), Value::text("B1"));
        a.do_undo(false);
        assert_eq!(a.wb.sheet(0).value(0, 1), Value::Empty);
    }
}
