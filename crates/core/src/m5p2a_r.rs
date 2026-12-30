#![cfg(test)]

use crate::{
    Cell, Sheet, Value, Workbook,
    sheet_split::{SplitControl, detect_layout},
    wps_data::text_cell,
};
#[test]
fn m5p2a_1370_rolling_metric_is_a_record() {
    for (formula, value) in [("=AVERAGE(C2:C3)", 15.), ("=AVERAGE(A2:A3)", 1.5)] {
        check_merge(formula, value);
    }
}
fn check_merge(formula: &str, value: f64) {
    use crate::merge_tables::*;
    let mut w = Workbook::new_blank();
    let sh = &mut w.sheets[0];
    for (col, v) in ["滚动量", "编号", "金额"].into_iter().enumerate() {
        sh.set(0, col as u32, text_cell(v));
    }
    for r in 1..=4 {
        for (c, n) in [(0, r), (1, 100 + r), (2, 10 * r)] {
            sh.set(
                r,
                c,
                Cell {
                    value: Value::Number(f64::from(n)),
                    formula: None,
                },
            );
        }
    }
    sh.set(
        3,
        0,
        Cell {
            value: Value::Number(value),
            formula: Some(formula.into()),
        },
    );
    sh.set(5, 0, text_cell("合计"));
    sh.set(
        5,
        2,
        Cell {
            value: Value::Number(100.),
            formula: Some("=SUM(C2:C5)".into()),
        },
    );
    let data = [MergeSource {
        book_label: "x.xlsx".into(),
        book_stem: "x".into(),
        book: &w,
        sheet_index: 0,
        is_current_book: false,
    }];
    for mode in [MergeMode::ByHeaderName, MergeMode::ByColumnPosition] {
        let opts = MergeOptions {
            mode,
            header_mode: HeaderMode::ManualRow(1),
            include_source_cols: false,
            sheet_name_prefix: false,
            include_grand_total: false,
            target: MergeTarget::NewWorkbook,
            ..Default::default()
        };
        let p = preview_sources(&data, w.date_system, &opts, &SplitControl::default()).unwrap();
        assert_eq!(p.skipped_totals, 1);
        let r = execute_sources(&data, w.date_system, &opts, &SplitControl::default()).unwrap();
        assert_eq!(r.total_rows, 4);
        assert_eq!(r.sheets[0].value(3, 1), Value::Number(103.));
    }
}
#[test]
fn m5p2a_1282_reconciliation_reports_keep_parent_titles() {
    use crate::reconcile::*;
    for (changed, title) in [(1, "预算 / 金额"), (3, "实际 / 金额")] {
        let mut w = Workbook::new_blank();
        w.sheets.push(Sheet::new("Right"));
        for (i, sh) in w.sheets.iter_mut().enumerate() {
            for (c, s) in [(0, "编号"), (1, "预算"), (3, "实际")] {
                sh.set(0, c, text_cell(s));
            }
            for c in [1, 3] {
                sh.set(1, c, text_cell("金额"));
                sh.set(1, c + 1, text_cell("备注"));
                sh.set(
                    2,
                    c,
                    Cell {
                        value: Value::Number(if i == 1 && c == changed { 50. } else { 10. }),
                        formula: None,
                    },
                );
            }
            sh.set(2, 0, text_cell("E1"));
            for (a, b, c, d) in [(0, 0, 1, 0), (0, 1, 0, 2), (0, 3, 0, 4)] {
                sh.merges.merge_range(a, b, c, d);
            }
        }
        let r = ReconcileRequest {
            layouts: [0, 1].map(|i| {
                detect_layout(&w.sheets[i], (0, 0))
                    .unwrap()
                    .with_header(Some(1))
            }),
            keys: vec![(0, 0)],
            columns: vec![(1, 1), (3, 3)],
            tolerance: 0.,
        };
        let p = plan_reconcile(&w, [0, 1], &r, &|| false).unwrap();
        assert_eq!(p.reports[0].value(1, 1), Value::text(title));
        assert_eq!(p.reports[0].value(1, 4), Value::Number(-40.));
    }
}
#[test]
fn m5p2a_869_manual_hidden_rows_excluded_and_stale() {
    use crate::translate_cells::*;
    let mut w = Workbook::new_blank();
    let sh = &mut w.sheets[0];
    for (r, v) in ["应收账款", "待复核备注", "应付账款"]
        .into_iter()
        .enumerate()
    {
        sh.set(r as u32, 0, text_cell(v));
    }
    let stamp = SheetTranslateStamp::capture(sh);
    sh.hidden_rows_user.insert(1);
    sh.rows.set(1, 0.);
    let plan = collect_translation_plan(
        sh,
        &w.styles,
        &[],
        &TranslateOptions {
            scope: TranslateScope::ActiveSheet,
            ..Default::default()
        },
        &|| false,
    )
    .unwrap();
    assert_eq!(plan.cell_count(), 2);
    assert!(!build_batch_user_prompt(&plan.unique_texts, &plan.batches[0]).contains("待复核备注"));
    assert!(check_not_stale(stamp, sh).is_err());
}
#[test]
fn m5p2a_1358_original_export_matches_vector_format() {
    use crate::image_batch::*;
    for ext in ["svg", "emf", "wmf", "webp", "tiff", "png"] {
        let mut w = Workbook::new_blank();
        w.sheets[0].pictures.push(crate::pic::Picture {
            rect: (1, 0, 3, 2),
            ext: ext.into(),
            data: Some(std::sync::Arc::new(vec![0])),
            ..Default::default()
        });
        let p = plan_image_export(&w, 0, &[], &Default::default(), &ExportOptions::default());
        assert_eq!(p.items[0].final_ext, ext);
        assert!(p.items[0].file_name.ends_with(&format!(".{ext}")));
        assert_eq!(normalize_export_ext(ext, ExportFormat::Png), "png");
    }
}
