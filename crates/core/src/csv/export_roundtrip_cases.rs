//! 导出的文本文件要能被 CELLAN 自己原样读回：行位置、列结构和文本都不变，也不靠用户改分隔符。
use super::*;
use crate::model::{Cell, Value, Workbook};

type Rows = &'static [&'static [&'static str]];

const CASES: &[(&str, Rows)] = &[
    ("单列中间空行", &[&["张三"], &[""], &["李四"], &["王五"]]),
    ("单列开头空行", &[&[""], &[""], &["张三"]]),
    ("单列纯空白", &[&["张三"], &["  "], &["\u{3000}"], &["李四"]]),
    ("单列只有一格含分号", &[&["备注"], &["甲;乙"], &["丙"], &["丁"]]),
    ("单列含逗号和制表符", &[&["备注"], &["甲,乙"], &["丙\t丁"]]),
    ("两列分号更密", &[&["甲;乙;丙", "已领"], &["丁;戊;己", "待领"]]),
    ("两列逗号更密", &[&["甲,乙,丙", "已领"], &["丁,戊,己", "待领"]]),
    ("两列制表符更密", &[&["甲\t乙\t丙", "已领"], &["丁\t戊\t己", "待领"]]),
    ("两列中间空行", &[&["张三", "已领"], &["", ""], &["李四", "待领"]]),
    ("多行引号文本", &[&["第一行\n第二行;\"引号\",尾", "已领"], &["单行", "待领"]]),
];

fn book(rows: Rows) -> Workbook {
    let mut wb = Workbook::new_blank();
    for (r, row) in rows.iter().enumerate() {
        for (c, text) in row.iter().enumerate().filter(|(_, text)| !text.is_empty()) {
            wb.sheets[0].set(r as u32, c as u32, Cell { value: Value::text(*text), formula: None });
        }
    }
    wb
}

fn export(wb: &Workbook, delim: char, encoding: Encoding, bom: bool) -> Vec<u8> {
    export_sheet_csv_bytes(&wb.sheets[0], &wb.styles, wb.date_system, delim, encoding, bom).unwrap()
}

/// `header` 为真时首行按表头读取，空的表头格是空文本，不是空单元格。
fn assert_same(sheet: &crate::Sheet, rows: Rows, header: bool, context: &str) {
    let last = (rows.len() as u32 - 1, rows[0].len() as u32 - 1);
    let used = sheet.used_bounds().map(|(_, _, r, c)| (r, c));
    assert_eq!(used, Some(last), "{context}");
    for (r, row) in rows.iter().enumerate() {
        for (c, text) in row.iter().enumerate() {
            let empty = text.is_empty() && !(header && r == 0);
            let expected = if empty { Value::Empty } else { Value::text(*text) };
            assert_eq!(sheet.value(r as u32, c as u32), expected, "{context} ({r}, {c})");
        }
    }
}

#[test]
fn exported_text_files_reimport_with_the_same_rows_columns_and_text() {
    let dir = tempfile::tempdir().unwrap();
    for &(name, rows) in CASES {
        let wb = book(rows);
        for (encoding, bom) in [
            (Encoding::Utf8, false),
            (Encoding::Utf8, true),
            (Encoding::Utf16Le, false),
            (Encoding::Utf16Be, false),
            (Encoding::Gb18030, false),
        ] {
            for delim in [',', ';', '\t', '|'] {
                let context = format!("{name} {encoding:?} bom={bom} delim={delim:?}");
                let bytes = export(&wb, delim, encoding, bom);

                // 导入向导：识别分隔符，扫描摘要，再写入工作表。
                let (text, _, bad) = decode_cow(&bytes, Some(encoding));
                assert!(!bad, "{context}");
                let columns = rows[0].len();
                // 自动识别不认竖线，多列文件由用户在向导里选。单列文件里没有分隔符，照样自动识别。
                let manual = delim == '|' && columns > 1;
                let sniffed = if manual { delim } else { sniff(&text) };
                if columns > 1 {
                    assert_eq!(sniffed, delim, "{context}");
                }
                let summary = scan_summary_while(&text, sniffed, '"', encoding, 8, || true).unwrap();
                assert_eq!((summary.row_count, summary.cols), (rows.len(), columns), "{context}");
                assert_eq!(summary.preview_rows, rows, "{context}");
                let mut target = Workbook::new_blank();
                let dates = target.date_system;
                crate::external::import_csv_str_parallel_with_key_limit(
                    &mut target.sheets[0], &text, sniffed, '"', false, &[], (0, 0), (0, 0), None, Some(dates),
                    &|| true,
                )
                .unwrap();
                assert_same(&target.sheets[0], rows, false, &context);

                // 两表核对、批量转换和合并表格直接读文件，识别错了也没有预览可改。
                for ext in ["csv", "tsv"].into_iter().filter(|ext| !manual && (*ext == "csv" || delim == '\t')) {
                    let path = dir.path().join(format!("export.{ext}"));
                    std::fs::write(&path, &bytes).unwrap();
                    let loaded = crate::other_book::load(&path, &|| false, &|_, _| None).unwrap();
                    assert_same(loaded.sheet(0), rows, true, &format!("{context} .{ext}"));
                }
            }
        }
    }
}

#[test]
fn exports_quote_only_lone_blank_records_and_fields_holding_a_candidate_delimiter() {
    let text = |rows, delim| String::from_utf8(export(&book(rows), delim, Encoding::Utf8, false)).unwrap();
    assert_eq!(text(&[&["甲"], &[""], &[" "], &["乙"]], ','), "甲\n\"\"\n\" \"\n乙\n");
    // 多列的空行已由分隔符占位，普通字段保持不加引号。
    assert_eq!(text(&[&["甲", "a b"], &["", ""], &["", " "]], ','), "甲,a b\n,\n, \n");
    assert_eq!(text(&[&["a;b", "c\td"], &["e,f", "g|h"]], ','), "\"a;b\",\"c\td\"\n\"e,f\",g|h\n");
    // 竖线不参与自动识别，只给确实需要的字段加引号，金额保持原样。
    assert_eq!(
        text(&[&["张三", "1,234.50"], &["a;b", "c\td"], &["g|h", "\"i\""], &["", "j\nk"]], '|'),
        "张三|1,234.50\na;b|c\td\n\"g|h\"|\"\"\"i\"\"\"\n|\"j\nk\"\n"
    );
    // 单列文件与选了哪种分隔符无关，读取时都靠自动识别。
    assert_eq!(text(&[&["甲;乙"], &[""], &["1,234.50"]], '|'), "\"甲;乙\"\n\"\"\n\"1,234.50\"\n");

    // 只有格式的单元格和完全没有内容的行一样，都要占住一行。
    let mut wb = Workbook::new_blank();
    let number = |n| Cell { value: Value::Number(n), formula: None };
    wb.sheets[0].set(3, 0, number(7.0));
    assert_eq!(export(&wb, ',', Encoding::Utf8, false), b"\"\"\n\"\"\n\"\"\n7\n");
    wb.sheets[0].set(1, 0, Cell { value: Value::text(""), formula: None });
    assert_eq!(export(&wb, ',', Encoding::Utf8, false), b"\"\"\n\"\"\n\"\"\n7\n");
}
