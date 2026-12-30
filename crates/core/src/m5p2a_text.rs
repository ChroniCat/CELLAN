#![cfg(test)]
use crate::{
    Cell, Value, Workbook,
    csv::{self, Encoding},
    external,
    formula::recalc_all_force,
    xlsx,
};
use std::path::Path;

fn imported(text: &str, d: char, q: char, cols: &[u32]) -> Workbook {
    let mut w = Workbook::new_blank();
    let imp = external::import_csv_str_parallel_with_key_limit(
        w.sheet_mut(0),
        text,
        d,
        q,
        false,
        cols,
        (0, 0),
        (0, 0),
        None,
        Some(Default::default()),
        &|| true,
    )
    .unwrap();
    imp.formats
        .apply(&mut w.sheets[0], &mut w.styles, true)
        .unwrap();
    w
}

#[test]
fn m5p2a_42_csv_preserves_raw_text_and_marks_apostrophe_codes() {
    for q in ['"', '＂'] {
        let row = format!("x,{q}  A-001  {q},{q}   {q},{q}'00123{q}, 12 ,=A1\n");
        for explicit in [false, true] {
            let w = imported(&row, ',', q, if explicit { &[1, 2, 3] } else { &[] });
            let sh = w.sheet(0);
            assert_eq!(sh.value(0, 1), Value::text("  A-001  "));
            assert_eq!(sh.value(0, 2), Value::text("   "));
            assert_eq!(
                sh.value(0, 3),
                Value::text(if explicit { "'00123" } else { "00123" })
            );
            assert_eq!(w.styles.quote_of(sh.style_of(0, 3)), !explicit);
            assert_eq!(sh.value(0, 4), Value::Number(12.0));
            assert_eq!(sh.value(0, 5), Value::text("=A1"));
        }
        let w = imported(&row.repeat(12000), ',', q, &[]);
        assert_eq!(w.sheet(0).value(11999, 1), Value::text("  A-001  "));
        assert!(w.styles.quote_of(w.sheet(0).style_of(11999, 3)));
    }
}

fn as_xls(path: &Path, bytes: &[u8]) -> Workbook {
    std::fs::write(path, bytes).unwrap();
    let mut w = xlsx::load(path).unwrap();
    recalc_all_force(&mut w);
    w
}
fn as_xlsx(w: &Workbook) -> Workbook {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("copy.xlsx");
    xlsx::save_atomic(&path, w).unwrap();
    let mut reopened = xlsx::load(&path).unwrap();
    recalc_all_force(&mut reopened);
    reopened
}

#[test]
fn m5p2a_288_consistent_european_amounts_are_two_fields() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("amount.xls");
    let body = "16,55;32,11\r\n28,24;57,65\r\n41,17;91,43\r\n";
    for header in ["", "Cost;Gross\r\n"] {
        let w = as_xls(&p, format!("{header}{body}").as_bytes());
        for book in [&w, &as_xlsx(&w)] {
            let s = book.sheet(0);
            let row = u32::from(!header.is_empty());
            assert_eq!(
                (s.value(row, 0), s.value(row, 1), s.value(row, 2)),
                (Value::Number(16.55), Value::Number(32.11), Value::Empty)
            );
        }
    }
    let invoice = as_xls(&p, b"00123;16,55;32,11\r\n00124;28,24;57,65\r\n");
    assert_eq!(invoice.sheet(0).value(0, 0), Value::text("00123"));
    assert_eq!(invoice.sheet(0).value(1, 1), Value::Number(28.24));
    assert_eq!(invoice.sheet(0).value(1, 2), Value::Number(57.65));
    let w = as_xls(&p, b"16,55,32\r\n28,24,57\r\n41,17,91\r\n");
    assert_eq!(w.sheet(0).value(0, 2), Value::Number(32.0));
}

#[test]
fn m5p2a_289_cr_lf_and_crlf_bound_the_same_logical_records() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("text.xls");
    for newline in ["\r", "\r\n", "\n"] {
        for tail in ["", newline] {
            let text = format!("1\t2{newline}3\t4{tail}");
            let w = as_xls(&p, text.as_bytes());
            assert_eq!(
                (w.sheet(0).value(0, 1), w.sheet(0).value(1, 0)),
                (Value::Number(2.), Value::Number(3.))
            );
            let expected = vec![vec!["1", "2"], vec!["3", "4"]];
            assert_eq!(csv::records_strict(&text, '\t').unwrap(), expected);
            assert_eq!(
                csv::bounded_records(&text, '\t', 8, 8, 64, || true).unwrap(),
                expected
            );
            assert_eq!(
                csv::read_preview_head(&p, None, '"', 8).unwrap().0,
                expected
            );
            for q in ['"', '＂'] {
                let summary =
                    csv::scan_summary_bounded(&text, '\t', q, Encoding::Utf8, 8, (10, 10), || true)
                        .unwrap();
                assert_eq!(summary.preview_rows, expected);
                let w = imported(&text, '\t', q, &[]);
                assert_eq!(w.sheet(0).value(1, 1), Value::Number(4.0));
                let text = format!("x\t{q}2{newline}3{q}{newline}b\t4");
                assert_eq!(
                    imported(&text, '\t', q, &[]).sheet(0).value(0, 1),
                    Value::text(format!("2{newline}3"))
                );
            }
        }
    }
    let w = imported(&"1\t2\r3\t4\r".repeat(18000), '\t', '"', &[]);
    assert_eq!(w.sheet(0).value(35999, 1), Value::Number(4.0));
}

#[test]
fn m5p2a_315_all_types_escape_custom_export_delimiters() {
    let mut w = Workbook::new_blank();
    for (i, value) in [
        Value::Number(12.5),
        Value::Number(-7.),
        Value::Bool(true),
        Value::text("12.5"),
    ]
    .into_iter()
    .enumerate()
    {
        w.sheet_mut(0).set(
            0,
            i as u32,
            Cell {
                value,
                formula: None,
            },
        );
    }
    for enc in [
        Encoding::Utf8,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::Gb18030,
    ] {
        for sep in ['.', '-', 'E', ',', '；'] {
            let bytes =
                csv::export_sheet_csv_bytes(w.sheet(0), &w.styles, w.date_system, sep, enc, false)
                    .unwrap();
            let (text, _, _) = csv::decode(&bytes, Some(enc));
            assert_eq!(
                csv::parse_strict(&text, sep).unwrap(),
                [["12.5", "-7", "TRUE", "12.5"]],
                "{enc:?} / {sep}"
            );
        }
    }
}

#[test]
fn m5p2a_320_preview_uses_the_requested_quote_for_sniff_and_parse() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("data.csv");
    for q in ['\'', '＂', '"'] {
        let field = format!("{q}A,B{q}{q}C,\nD{q}");
        for row in [format!("Name;{field}"), format!("{field};Name")] {
            let text = format!("{row}\n{row}");
            std::fs::write(&p, &text).unwrap();
            let (rows, cols, sep, _) = csv::read_preview_head(&p, None, q, 8).unwrap();
            assert_eq!((cols, sep), (2, ';'), "{row:?}");
            assert_eq!(rows, csv::parse_strict_q(&text, ';', q).unwrap());
            assert_eq!(rows.len(), 2);
            assert_eq!(
                imported(&text, sep, q, &[]).sheet(0).value(1, 0),
                Value::text(rows[1][0].clone())
            );
        }
    }
}

#[test]
fn m5p2a_872_vision_fallback_preserves_multiline_prices() {
    for text in ["首行\n次行", "首行,次行", "首行\"\"次行"] {
        let input = format!("品名,说明,报价\n零件,\"{text}\",120");
        let table = crate::vision_table::parse_vision_table(&input).unwrap();
        assert_eq!(table.rows.len(), 2);
        assert_eq!(table.rows[1], ["零件", &text.replace("\"\"", "\""), "120"]);
    }
}

fn html(rows: &str) -> String {
    format!("<html><head><meta charset='utf-8'></head><body><table>{rows}</table></body></html>")
}
fn xmlss(rows: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet" xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet ss:Name="Qty"><Table>{rows}</Table></Worksheet></Workbook>"#
    )
}
fn amend(w: &mut Workbook) {
    w.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(107.),
            formula: None,
        },
    );
    recalc_all_force(w);
}

#[test]
fn m5p2a_271_html_name_errors_do_not_erase_dependent_formulas() {
    let d = tempfile::tempdir().unwrap();
    for error in ["#NAME?", "#DIV/0!"] {
        let input = html(&format!(
            r#"<tr><td x:err="{error}">{error}</td><td>=A1</td><td>=A1*2</td><td x:fmla="=RC[-3]"></td><td>=hello world</td></tr>"#
        ));
        let mut w = as_xls(&d.path().join("error.xls"), input.as_bytes());
        amend(&mut w);
        for b in [&w, &as_xlsx(&w)] {
            assert_eq!(b.sheet(0).value(0, 1), Value::Number(107.));
            assert_eq!(b.sheet(0).value(0, 2), Value::Number(214.));
            assert_eq!(b.sheet(0).value(0, 3), Value::Number(107.));
            assert_eq!(b.sheet(0).value(0, 4), Value::text("=hello world"));
        }
    }
}

#[test]
fn m5p2a_287_utf8_bom_overrides_obsolete_html_charset() {
    let d = tempfile::tempdir().unwrap();
    for (text, bom) in [("Café", true), ("Café茶", true), ("发票", false)] {
        let h = html(&format!("<tr><td>{text}</td><td>元</td></tr>")).replace("utf-8", "gb2312");
        let raw = if bom {
            format!("\u{feff}{}", h.replace('元', "£")).into_bytes()
        } else {
            encoding_rs::GBK.encode(&h).0.into_owned()
        };
        let w = as_xls(&d.path().join("legacy.xls"), &raw);
        for b in [&w, &as_xlsx(&w)] {
            assert_eq!(b.sheet(0).value(0, 0), Value::text(text));
            assert_eq!(
                b.sheet(0).value(0, 1),
                Value::text(if bom { "£" } else { "元" })
            );
        }
    }
}

#[test]
fn m5p2a_293_xmlss_rejects_backward_row_indices_and_spans() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("index.xls");
    let row = |i: &str, n: i32| {
        format!(r#"<Row {i}><Cell><Data ss:Type="Number">{n}</Data></Cell></Row>"#)
    };
    let first = row("", 100);
    for (attr, index) in [("", 1), ("ss:Index=\"3\"", 2)] {
        let w = as_xls(&p, xmlss(&format!("{first}{}", row(attr, 200))).as_bytes());
        assert_eq!(w.sheet(0).value(index, 0), Value::Number(200.));
    }
    for body in [
        format!("{first}{}", row("ss:Index=\"1\"", 200)),
        format!("{first}<Row ss:Index=\"1\"/>{}", row("", 30)),
        format!("{first}<Row ss:Span=\"1\"/>{}", row("ss:Index=\"3\"", 200)),
    ] {
        let src = xmlss(&body);
        std::fs::write(&p, &src).unwrap();
        assert!(xlsx::load(&p).is_err(), "行号冲突仍被接受 {body}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), src);
    }
    let w = as_xls(
        &p,
        xmlss(&format!("{first}<Row ss:Span=\"1\"/>{}", row("", 30))).as_bytes(),
    );
    assert_eq!(w.sheet(0).value(3, 0), Value::Number(30.));
}

#[test]
fn m5p2a_300_relative_whole_column_in_legacy_table_formulas() {
    let d = tempfile::tempdir().unwrap();
    for formula in ["=SUM(C[-1]:C[-1])", "=SUM(RC[-1]:R[1]C[-1])", "=SUM(A:A)"] {
        for src in [
            xmlss(&format!(
                r#"<Row><Cell><Data ss:Type="Number">13</Data></Cell><Cell ss:Formula="{formula}"></Cell></Row><Row><Cell><Data ss:Type="Number">29</Data></Cell></Row>"#
            )),
            html(&format!(
                r#"<tr><td>13</td><td x:fmla="{formula}"></td></tr><tr><td>29</td></tr>"#
            )),
        ] {
            let mut w = as_xls(&d.path().join("relative.xls"), src.as_bytes());
            assert_eq!(w.sheet(0).value(0, 1), Value::Number(42.), "{src}");
            amend(&mut w);
            assert_eq!(as_xlsx(&w).sheet(0).value(0, 1), Value::Number(136.));
        }
    }
}
