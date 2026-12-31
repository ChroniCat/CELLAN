#![cfg(test)]

use crate::batch_convert::{
    CollisionPolicy, ConvertControl, ConvertFormat, ConvertInput, ConvertOptions, CsvDelimiter,
    CsvEncodingOption, CsvSheetScope, build_report_sheet, run_batch,
};
use crate::model::{Cell, Sheet, Value, Workbook};
use crate::wps_data::text_cell;
use crate::xlsx::save_atomic;
use std::path::PathBuf;

fn make_two_sheet_source() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "First".into();
    wb.sheets[0].set(0, 0, text_cell("Item"));
    wb.sheets[0].set(0, 1, text_cell("Amount"));
    wb.sheets[0].set(1, 0, text_cell("Alpha"));
    wb.sheets[0].set(
        1,
        1,
        Cell {
            value: Value::Number(10.0),
            formula: None,
        },
    );

    let mut second = Sheet::new("Second");
    second.set(0, 0, text_cell("Region"));
    second.set(0, 1, text_cell("Total"));
    second.set(1, 0, text_cell("North"));
    second.set(
        1,
        1,
        Cell {
            value: Value::Number(25.0),
            formula: None,
        },
    );
    wb.sheets.push(second);
    wb
}

#[test]
fn m5p3b_1347_tab_delimited_batch_convert_report_labels_tsv_not_csv() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("src.xlsx");
    save_atomic(&src_path, &make_two_sheet_source()).unwrap();
    let input = ConvertInput::from_path(src_path, PathBuf::new());

    // 1. Tab-delimited split across all visible sheets -> outputs .tsv files and reports .tsv.
    let out_tab_all = dir.path().join("out_tab_all");
    let opts_tab_all = ConvertOptions {
        format: ConvertFormat::Csv,
        output_dir: out_tab_all.clone(),
        csv_scope: CsvSheetScope::AllVisibleSheets,
        csv_encoding: CsvEncodingOption::Utf8,
        csv_delimiter: CsvDelimiter::Tab,
        ..Default::default()
    };
    let res_tab_all = run_batch(
        std::slice::from_ref(&input),
        &opts_tab_all,
        &ConvertControl::default(),
        &|_, _| None,
        None,
    )
    .unwrap();
    assert_eq!(res_tab_all.summary.succeeded, 1);
    assert_eq!(res_tab_all.summary.output_files, 2);
    let first_tsv = out_tab_all.join("src_First.tsv");
    let second_tsv = out_tab_all.join("src_Second.tsv");
    assert!(first_tsv.exists(), "expected {}", first_tsv.display());
    assert!(second_tsv.exists(), "expected {}", second_tsv.display());
    assert!(!out_tab_all.join("src_First.csv").exists());
    let first_text = std::fs::read_to_string(&first_tsv).unwrap();
    assert!(
        first_text.contains("Item\tAmount") && first_text.contains("Alpha\t10"),
        "expected tab-delimited TSV content, got: {first_text:?}"
    );
    let (report_tab_all, _) = build_report_sheet(&res_tab_all);
    let summary_row = res_tab_all.records.len() as u32 + 1;
    let summary_label = report_tab_all.value(summary_row, 1).display();
    assert!(
        summary_label.contains("目标格式：.tsv") && !summary_label.contains("目标格式：.csv"),
        "tab-delimited report summary must label target format .tsv, got: {summary_label}"
    );

    // 2. Tab-delimited single sheet -> outputs src.tsv and reports .tsv.
    let out_tab_one = dir.path().join("out_tab_one");
    let opts_tab_one = ConvertOptions {
        format: ConvertFormat::Csv,
        output_dir: out_tab_one.clone(),
        csv_scope: CsvSheetScope::FirstVisibleSheet,
        csv_encoding: CsvEncodingOption::Utf8,
        csv_delimiter: CsvDelimiter::Tab,
        ..Default::default()
    };
    let res_tab_one = run_batch(
        std::slice::from_ref(&input),
        &opts_tab_one,
        &ConvertControl::default(),
        &|_, _| None,
        None,
    )
    .unwrap();
    assert!(out_tab_one.join("src.tsv").exists());
    let (report_tab_one, _) = build_report_sheet(&res_tab_one);
    let one_label = report_tab_one
        .value(res_tab_one.records.len() as u32 + 1, 1)
        .display();
    assert!(
        one_label.contains("目标格式：.tsv") && !one_label.contains("目标格式：.csv"),
        "single-sheet TSV summary must label .tsv, got: {one_label}"
    );

    // 3. Even when all files are skipped (0 written outputs), TSV batch still labels .tsv.
    let opts_tab_skip = ConvertOptions {
        collision: CollisionPolicy::SkipExisting,
        ..opts_tab_one
    };
    let res_tab_skip = run_batch(
        std::slice::from_ref(&input),
        &opts_tab_skip,
        &ConvertControl::default(),
        &|_, _| None,
        None,
    )
    .unwrap();
    assert_eq!(res_tab_skip.summary.skipped, 1);
    assert_eq!(res_tab_skip.summary.output_files, 0);
    let (report_tab_skip, _) = build_report_sheet(&res_tab_skip);
    let skip_label = report_tab_skip
        .value(res_tab_skip.records.len() as u32 + 1, 1)
        .display();
    assert!(
        skip_label.contains("目标格式：.tsv") && !skip_label.contains("目标格式：.csv"),
        "skipped TSV batch summary must still label .tsv, got: {skip_label}"
    );

    // 4. Control: comma-delimited split outputs .csv files and reports .csv.
    let out_comma = dir.path().join("out_comma");
    let opts_comma = ConvertOptions {
        format: ConvertFormat::Csv,
        output_dir: out_comma.clone(),
        csv_scope: CsvSheetScope::AllVisibleSheets,
        csv_encoding: CsvEncodingOption::Utf8,
        csv_delimiter: CsvDelimiter::Comma,
        ..Default::default()
    };
    let res_comma = run_batch(
        std::slice::from_ref(&input),
        &opts_comma,
        &ConvertControl::default(),
        &|_, _| None,
        None,
    )
    .unwrap();
    let first_csv = out_comma.join("src_First.csv");
    assert!(first_csv.exists());
    assert!(out_comma.join("src_Second.csv").exists());
    assert!(std::fs::read_to_string(&first_csv)
        .unwrap()
        .contains("Item,Amount"));
    let (report_comma, _) = build_report_sheet(&res_comma);
    let comma_label = report_comma
        .value(res_comma.records.len() as u32 + 1, 1)
        .display();
    assert!(
        comma_label.contains("目标格式：.csv"),
        "comma-delimited report summary must label .csv, got: {comma_label}"
    );
}
