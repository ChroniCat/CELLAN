//! 空白译文算未译，整批编号错位时一条都不采用。
#![cfg(test)]
use super::*;

fn plan_for(texts: &[&str]) -> (Workbook, TranslateCollectPlan) {
    let mut wb = Workbook::new_blank();
    for (r, t) in texts.iter().enumerate() {
        wb.sheets[0].set(r as u32, 0, text_cell(*t));
    }
    let rect = [(0, 0, texts.len() as u32 - 1, 0)];
    let plan = collect_translation_plan(
        &wb.sheets[0],
        &wb.styles,
        &rect,
        &TranslateOptions::default(),
        &|| false,
    )
    .unwrap();
    (wb, plan)
}

const BLANKS: [&str; 5] = ["", "  ", "\u{3000}\t", "\u{200b}\u{feff}", "\r\n"];

#[test]
fn m5p1_868_blank_replies_are_missing_and_never_replace_the_source() {
    for blank in BLANKS {
        // 多项里只有一项空白，它算缺项，其余照常采用。
        for raw in [
            serde_json::json!({"0": "Receivable", "1": blank}).to_string(),
            serde_json::json!(["Receivable", blank]).to_string(),
        ] {
            let got = parse_batch_response(&raw, 2).unwrap();
            assert_eq!(got.translations, [Some("Receivable".to_owned()), None], "{blank:?}");
            assert_eq!(got.missing_indices, [1], "{blank:?}");
        }
        // 整批空白时报错，让整批重试。
        let raw = serde_json::json!({"0": blank}).to_string();
        let why = parse_batch_response(&raw, 1).unwrap_err().to_string();
        assert!(why.contains("空白"), "{why}");

        // 直接拿到空白译文的三种写法也都不写，两处重复原文各计一格未译。
        let (wb, plan) = plan_for(&["应收账款", "应收账款"]);
        let list = [Some(blank.to_owned())];
        let direct = build_in_place_writes(&plan, &list).unwrap();
        assert_eq!((direct.writes.len(), direct.untranslated_cells), (0, 2), "{blank:?}");
        let side = build_adjacent_column_plan(&wb.sheets[0], &wb.styles, &plan, &list, "English").unwrap();
        assert_eq!((side.writes.len(), side.new_columns.len(), side.untranslated_cells), (0, 0, 2));
        let (wb, plan) = plan_for(&["应付账款", "应收账款"]);
        let list = [Some("Payable".to_owned()), Some(blank.to_owned())];
        for style in [NewSheetStyle::TranslatedCopy, NewSheetStyle::BilingualTable] {
            let out = build_translated_sheet(&wb, 0, &plan, &list, style, "English").unwrap();
            assert_eq!((out.translated_cells, out.untranslated_cells), (1, 1), "{style:?}");
            if style == NewSheetStyle::TranslatedCopy {
                assert_eq!(out.sheet.value(0, 0), Value::text("Payable"));
                assert_eq!(out.sheet.value(1, 0), Value::text("应收账款"));
            } else {
                assert_eq!(out.sheet.value(2, 1), Value::text("应收账款"));
                assert_eq!(out.sheet.value(2, 2), Value::Empty);
            }
        }
    }
}

#[test]
fn m5p1_870_a_batch_numbered_from_one_is_refused_as_a_whole() {
    for raw in [
        r#"{"1":"Receivable","2":"Payable"}"#,
        r#"{"translations":{"1":"Receivable","2":"Payable"}}"#,
        r#"{"1":"Receivable"}"#,
        r#"{"1":"Receivable","2":"Payable","99":"x"}"#,
    ] {
        let why = parse_batch_response(raw, 2).expect_err(raw).to_string();
        assert!(why.contains("编号"), "{why}");
    }
    // 中间缺一项的一基回包，末号超出本批范围。
    assert!(parse_batch_response(r#"{"2":"乙","3":"丙"}"#, 3).is_err());

    let good = parse_batch_response(r#"{"0":"Receivable","1":"Payable"}"#, 2).unwrap();
    assert_eq!(good.translations, [Some("Receivable".to_owned()), Some("Payable".to_owned())]);
    // 单独一个多余编号不算错位。
    let extra = parse_batch_response(r#"{"0":"Receivable","1":"Payable","99":"x"}"#, 2).unwrap();
    assert_eq!((extra.missing_indices.len(), extra.extra_keys), (0, 1));
    let gap = parse_batch_response(r#"{"0":"甲","2":"丙","99":"x"}"#, 3).unwrap();
    assert_eq!(gap.missing_indices, [1]);
}
