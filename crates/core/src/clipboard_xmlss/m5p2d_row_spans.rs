#![cfg(test)]

use super::*;

#[test]
fn m5p2d_485_uniform_partial_row_spans_stay_sparse_and_paste_only_inside_the_block() {
    let xml = r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
<Styles>
 <Style ss:ID="Default" ss:Name="Normal"/>
 <Style ss:ID="col"><Font ss:Bold="1"/></Style>
 <Style ss:ID="row"><Font ss:Italic="1"/></Style>
</Styles>
<Worksheet><Table ss:ExpandedColumnCount="2" ss:ExpandedRowCount="250003">
 <Column ss:Index="2" ss:StyleID="col"/>
 <Row ss:StyleID="row" ss:Span="1"/>
 <Row ss:StyleID="row">
  <Cell><Data ss:Type="Number">42</Data></Cell>
  <Cell ss:StyleID="Default"/>
 </Row>
 <Row ss:StyleID="row" ss:Span="249999"/>
</Table></Worksheet></Workbook>"#;

    let owned = parse_sparse(xml).expect("compact offset selection");
    let block = parse_sparse_borrowed(xml, false).expect("compact offset selection");
    assert_eq!((block.rows, block.cols), (250_003, 2));
    assert!(!block.full_columns && !owned.full_columns);
    assert_eq!(block.col_styles, owned.col_styles);
    assert_eq!(block.col_styles.len(), 2);
    assert_eq!(block.cells.len(), 2);
    assert_eq!(owned.cells.len(), 2);
    assert!(block.cells[1].has_explicit_style);
    assert_eq!(block.cells[1].style_idx, 0);

    let mut wb = crate::model::Workbook::new_blank();
    let (r, c) = (7, 3);
    assert_eq!(
        apply_borrowed_sparse_to_sheet(&block, &mut wb, 0, (r, c), false),
        Some((250_003, 2))
    );
    let last = r + block.rows - 1;
    let sheet = wb.sheet(0);
    assert_eq!(sheet.value(r + 2, c), crate::model::Value::Number(42.0));
    assert_eq!(sheet.style_of(r + 2, c + 1), 0);
    for col in c..=c + 1 {
        for row in [r, r + 1, r + 3, last] {
            let style = wb.styles.get(sheet.style_of(row, col));
            assert!(style.italic && !style.bold);
        }
        assert_eq!(sheet.style_of(r - 1, col), 0);
        assert_eq!(sheet.style_of(last + 1, col), 0);
    }
    assert_eq!(sheet.style_of(r, c - 1), 0);
    assert_eq!(sheet.style_of(last, c + 2), 0);

    // Do not turn uncovered rows or mixed styles into uniform defaults.
    assert!(parse_sparse(&xml.replace("250003", "250004")).is_none());
    let mixed = xml.replace(
        r#"ss:StyleID="row" ss:Span="249999""#,
        r#"ss:StyleID="col" ss:Span="249999""#,
    );
    assert!(parse_sparse(&mixed).is_none());

    let small = xml.replace("250003", "4").replace("249999", "0");
    let ordinary = parse_sparse(&small).unwrap();
    assert_eq!(ordinary.col_styles.len(), 1);
    assert_eq!(ordinary.cells.len(), 8);
}
