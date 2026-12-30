//! 旧版 .xls 要保住迭代计算设置，名称编号用完时整份拒绝。
#![cfg(test)]
use crate::formula::recalc_all_force;
use crate::{Cell, Value, Workbook};
use std::path::Path;

fn formula(text: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(text.into()) }
}
fn number(wb: &Workbook, sheet: usize, r: u32, c: u32) -> f64 {
    match wb.sheet(sheet).value(r, c) {
        Value::Number(n) => n,
        other => panic!("({r},{c}) = {other:?}"),
    }
}
/// 每张工作表 BOF 之后的计算设置记录，按出现顺序。
fn calc_records(path: &Path) -> Vec<Vec<(u16, Vec<u8>)>> {
    let stream = crate::cfb::read_workbook_stream_file(path).unwrap();
    let (mut at, mut sheets) = (0usize, Vec::<Vec<(u16, Vec<u8>)>>::new());
    while at + 4 <= stream.len() {
        let word = |i: usize| u16::from_le_bytes([stream[i], stream[i + 1]]);
        let (tag, len) = (word(at), usize::from(word(at + 2)));
        let body = stream[at + 4..at + 4 + len].to_vec();
        match tag {
            0x0809 => sheets.push(Vec::new()),
            0x000c | 0x000d | 0x0010 | 0x0011 | 0x0200 => sheets.last_mut().unwrap().push((tag, body)),
            _ => {}
        }
        at += 4 + len;
    }
    sheets.split_off(1)
}

fn iterating(mut wb: Workbook) -> Workbook {
    wb.calc_iterate = true;
    wb.calc_max_iterations = 150;
    wb.calc_max_change = 0.0001;
    wb.sheet_mut(0).set(0, 0, formula("=B1+1"));
    wb.sheet_mut(0).set(0, 1, formula("=A1/2"));
    recalc_all_force(&mut wb);
    wb
}

#[test]
fn m5p1_206_iterative_models_keep_their_settings_and_converge_after_reopening() {
    let dir = tempfile::tempdir().unwrap();
    for ext in ["xls", "xlsx"] {
        for existing in [false, true] {
            let path = dir.path().join(format!("{existing}.{ext}"));
            let mut wb = Workbook::new_blank();
            wb.sheets.push(crate::Sheet::new("其他"));
            if existing {
                wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
                crate::xlsx::save_atomic(&path, &wb).unwrap();
                wb = crate::xlsx::load(&path).unwrap();
            }
            crate::xlsx::save_atomic(&path, &iterating(wb)).unwrap();
            if ext == "xls" {
                for (i, records) in calc_records(&path).into_iter().enumerate() {
                    let want = vec![
                        (0x000d, vec![1, 0]),
                        (0x000c, vec![150, 0]),
                        (0x0011, vec![1, 0]),
                        (0x0010, 0.0001_f64.to_le_bytes().to_vec()),
                    ];
                    let settings: Vec<_> = records.iter().take(4).cloned().collect();
                    assert_eq!(settings, want, "第 {} 张表", i + 1);
                    assert_eq!(records[4].0, 0x0200, "计算设置写在 DIMENSIONS 之前");
                }
            }
            let mut back = crate::xlsx::load(&path).unwrap();
            assert_eq!(
                (back.calc_iterate, back.calc_max_iterations, back.calc_max_change),
                (true, 150, 0.0001),
                "{ext} existing={existing}"
            );
            recalc_all_force(&mut back);
            assert!((number(&back, 0, 0, 0) - 2.0).abs() < 1e-3, "{ext} existing={existing}");
            assert!((number(&back, 0, 0, 1) - 1.0).abs() < 1e-3, "{ext} existing={existing}");

            // 关掉迭代再存，读回也是关。
            back.calc_iterate = false;
            back.sheet_mut(0).set(0, 0, Cell { value: Value::Number(3.0), formula: None });
            recalc_all_force(&mut back);
            crate::xlsx::save_atomic(&path, &back).unwrap();
            let off = crate::xlsx::load(&path).unwrap();
            assert!(!off.calc_iterate, "{ext}");
            assert_eq!(number(&off, 0, 0, 1), 1.5);
        }
    }
}

#[test]
fn m5p1_206_files_without_the_records_open_with_the_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.xls");
    crate::xlsx::save_atomic(&path, &iterating(Workbook::new_blank())).unwrap();
    let mut stream = crate::cfb::read_workbook_stream_file(&path).unwrap();
    // 把三种记录改成读取端不认识的编号，相当于其他程序没写。
    let mut at = 0;
    while at + 4 <= stream.len() {
        if matches!(stream[at], 0x0c | 0x10 | 0x11) && stream[at + 1] == 0 {
            stream[at..at + 2].copy_from_slice(&0x0fff_u16.to_le_bytes());
        }
        at += 4 + usize::from(u16::from_le_bytes([stream[at + 2], stream[at + 3]]));
    }
    let wb = crate::xls_read::load_from_stream(&path, &stream).unwrap();
    assert_eq!((wb.calc_iterate, wb.calc_max_iterations, wb.calc_max_change), (false, 100, 0.001));
}

/// `count` 个定义为自身序号的名称，A1、A2 引用首尾两个。
fn named(count: usize) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.names = (1..=count).map(|i| (format!("Rate_{i}"), None, i.to_string())).collect();
    wb.sheet_mut(0).set(0, 0, formula("=Rate_1"));
    wb.sheet_mut(0).set(1, 0, formula(&format!("=Rate_{count}")));
    recalc_all_force(&mut wb);
    wb
}

#[test]
fn m5p1_296_names_beyond_the_index_width_are_refused_before_the_file_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("names.xls");
    // 刚好用满，首尾的定义和引用都对。
    let full = named(65_535);
    crate::xlsx::save_atomic(&path, &full).unwrap();
    let back = crate::xlsx::load(&path).unwrap();
    assert_eq!(back.names.len(), 65_535);
    let define = |name: &str| back.names.iter().find(|n| n.0 == name).map(|n| n.2.clone()).unwrap();
    assert_eq!(define("Rate_1").trim_start_matches('='), "1");
    assert_eq!(define("Rate_65535").trim_start_matches('='), "65535");
    assert_eq!(back.sheet(0).formula_of(0, 0), Some("=Rate_1"));
    assert_eq!(back.sheet(0).formula_of(1, 0), Some("=Rate_65535"));

    let bytes = std::fs::read(&path).unwrap();
    let mut extra_name = full.clone();
    extra_name.names.push(("Rate_65536".into(), None, "65536".into()));
    let mut print_area = full;
    print_area.sheet_mut(0).page.print_area = Some((0, 0, 1, 0));
    for (label, wb) in [("名称", &extra_name), ("打印区域", &print_area)] {
        let why = format!("{:#}", crate::xlsx::save_atomic(&path, wb).expect_err(label));
        assert!(why.contains("65535") && why.contains(".xlsx"), "{label}: {why}");
        assert!(std::fs::read(&path).unwrap() == bytes, "{label} 被拒绝后原文件变了");
    }
}

#[test]
fn m5p1_296_a_function_name_does_not_wrap_onto_the_first_defined_name() {
    let mut names = crate::xls_formula::NameSpace::default();
    for i in 1..=65_535 {
        names.push_user(format!("Rate_{i}"), None);
    }
    assert_eq!(names.lookup("Rate_1"), Some(1));
    assert_eq!(names.lookup("Rate_65535"), Some(65_535));
    let sheets = ["Sheet1".to_owned()];
    let mut externs = crate::xls_formula::Externs::default();
    let mut compiler = crate::xls_formula::Compiler {
        sheets: &sheets,
        cur_sheet: 0,
        externs: &mut externs,
        names: &mut names,
        books: &[],
        extra: Vec::new(),
    };
    let node = crate::formula::parse("FILTER(A1:A3,B1:B3)").unwrap();
    let why = compiler.compile(&node).expect_err("没有空余编号时不能登记函数名").to_string();
    assert!(why.contains("65535"), "{why}");
    // 多登记一个用户名称也不能覆盖首项。
    names.push_user("Rate_65536".into(), None);
    assert_eq!(names.lookup("Rate_1"), Some(1));
    assert_eq!(names.lookup("Rate_65536"), None);
}
