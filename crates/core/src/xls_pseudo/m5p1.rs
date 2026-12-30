//! 网页归档按完整地址找每张表的页面，清理后的表名可以写进工作簿。
#![cfg(test)]
use super::*;

const HEAD: &str =
    "MIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=\"b\"\r\n\r\n";

fn part(location: &str, html: &str) -> String {
    format!("--b\r\nContent-Location: {location}\r\nContent-Type: text/html; charset=\"utf-8\"\r\n\r\n{html}\r\n\r\n")
}
fn table(amount: u32) -> String {
    format!("<html><body><table><tr><td>{amount}</td></tr></table></body></html>")
}
fn frame(entries: &[(&str, &str)]) -> String {
    let list: String = entries
        .iter()
        .map(|(name, href)| {
            format!("<x:ExcelWorksheet><x:Name>{name}</x:Name><x:WorksheetSource HRef=\"{href}\"/></x:ExcelWorksheet>")
        })
        .collect();
    format!("<html><!--<xml>{list}</xml>--></html>")
}
fn open(parts: &[String]) -> (Workbook, LoadDiag) {
    let text = format!("{HEAD}{}--b--\r\n", parts.concat());
    try_parse_pseudo_xls_bytes(text.as_bytes(), None).unwrap().expect("按网页归档打开")
}
fn amounts(wb: &Workbook) -> Vec<(String, String)> {
    wb.sheets.iter().map(|s| (s.name.clone(), s.value(0, 0).display())).collect()
}

#[test]
fn m5p1_277_pages_with_the_same_file_name_keep_their_own_amounts() {
    let root = "file:///C:/x/book.htm";
    let absolute = ["file:///C:/x/Income/rows.htm", "file:///C:/x/Expenses/rows.htm"];
    let want = [("收入".to_owned(), "827".to_owned()), ("支出".to_owned(), "315".to_owned())];
    for hrefs in [
        ["Income/rows.htm", "Expenses/rows.htm"],
        ["Income\\rows.htm", ".\\Expenses\\rows.htm"],
        ["./Income/rows.htm", "Income/../expenses/ROWS.htm"],
        ["%49ncome/rows.htm", "Expenses/rows.htm#top"],
        absolute,
    ] {
        // 部件里的地址有三种写法，前后次序也可能调换。
        for locations in [
            absolute,
            ["Income/rows.htm", "Expenses/rows.htm"],
            ["file:///D:/moved/Income/rows.htm", "file:///D:/moved/Expenses/rows.htm"],
        ] {
            for swap in [false, true] {
                let mut pages =
                    vec![part(locations[0], &table(827)), part(locations[1], &table(315))];
                if swap {
                    pages.reverse();
                }
                let list = frame(&[("收入", hrefs[0]), ("支出", hrefs[1])]);
                pages.insert(0, part(root, &list));
                let (wb, diag) = open(&pages);
                assert_eq!(amounts(&wb), want, "{hrefs:?} {locations:?} swap={swap}");
                assert_eq!(diag.problems.len(), 1, "{:?}", diag.problems);

                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("out.xlsx");
                crate::xlsx::save(&path, &wb).unwrap();
                assert_eq!(amounts(&crate::xlsx::load(&path).unwrap()), want);
            }
        }
    }
}

#[test]
fn m5p1_277_an_ambiguous_or_missing_page_leaves_its_sheet_empty_and_is_reported() {
    let list = frame(&[("收入", "rows.htm"), ("其他", "none.htm"), ("成本", "Cost/only.htm")]);
    let (wb, diag) = open(&[
        part("file:///C:/x/book.htm", &list),
        part("file:///C:/x/Income/rows.htm", &table(827)),
        part("file:///C:/x/Expenses/rows.htm", &table(315)),
        // 文件名唯一时，目录对不上也能认出来。
        part("file:///C:/x/book.files/only.htm", &table(42)),
    ]);
    let want = [("收入", ""), ("其他", ""), ("成本", "42")].map(|(a, b)| (a.to_owned(), b.to_owned()));
    assert_eq!(amounts(&wb), want);
    let told: String = diag.problems.iter().map(|p| format!("{}{}", p.what, p.detail)).collect();
    assert!(told.contains("收入") && told.contains("其他") && !told.contains("成本"), "{told}");
}

#[test]
fn m5p1_841_imported_sheet_names_never_end_with_a_quote() {
    let raw = format!("{}'xyz", "a".repeat(30));
    assert_eq!(sanitize_sheet_name(&raw, &[], 0), "a".repeat(30));
    let taken = [Sheet::new(format!("{}'b", "a".repeat(26)))];
    let next = sanitize_sheet_name(&taken[0].name, &taken, 1);
    assert!(!next.contains("' ("), "{next}");
    assert_eq!(sanitize_sheet_name("a'b", &[], 0), "a'b");
}
