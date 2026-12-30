//! 清理后的表名必须能直接写进工作簿。
#![cfg(test)]
use super::sanitize_sheet_name;

#[test]
fn m5p1_841_cleaned_names_never_start_or_end_with_a_quote() {
    let long = |tail: &str| format!("{}{tail}", "a".repeat(30));
    for (raw, want) in [
        ("[1]明细", "_1_明细".to_owned()),
        ("'明细'", "明细".to_owned()),
        ("a'b", "a'b".to_owned()),
        // 截到 31 个字符后才露出的引号，以及引号和空格交错。
        (&long("'xyz"), "a".repeat(30)),
        (&format!("{}' 'xyz", "a".repeat(28)), "a".repeat(28)),
        ("' '明细' '", "明细".to_owned()),
    ] {
        let (name, _) = sanitize_sheet_name(raw).unwrap();
        assert_eq!(name, want, "{raw}");
        let mut wb = crate::Workbook::new_blank();
        assert!(crate::sheet_ops::insert_sheet(&mut wb, 1, crate::Sheet::new(name)), "{raw}");
    }
    for raw in ["", "  ", "'", "' '"] {
        assert!(sanitize_sheet_name(raw).is_none(), "{raw:?}");
    }
    // 上限按 UTF-16 计，一个表情占两个单元。
    let (name, cut) = sanitize_sheet_name(&"🌿".repeat(20)).unwrap();
    assert_eq!((name.encode_utf16().count(), cut), (30, true));
}
