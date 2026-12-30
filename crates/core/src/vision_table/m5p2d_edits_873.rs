#![cfg(test)]
use super::*;

#[test]
fn m5p2d_873_ambiguous_recognized_merges_preserve_all_text_and_valid_spans() {
    let table = parse_vision_table(
        r#"{
      "headers":1,"rows":[["工号","姓名","金额"],["甲","","3"],["乙","财务","4"]],
      "merges":[{"r1":0,"c1":0,"r2":0,"c2":1},{"r1":1,"c1":0,"r2":1,"c2":1}]
    }"#,
    )
    .unwrap();
    assert_eq!(table.merges.len(), 2);
    for keep_merges in [true, false] {
        let opts = VisionBuildOptions {
            keep_merges,
            ..Default::default()
        };
        let wb = build_workbook(&table, &opts).unwrap();
        let sh = wb.sheet(0);
        assert_eq!(sh.value(0, 0), Value::text("工号"));
        assert_eq!(sh.value(0, 1), Value::text("姓名"));
        assert_eq!(sh.merge_at(0, 0), None);
        assert_eq!(sh.merge_at(1, 0).is_some(), keep_merges);
        let plan = build_paste_writes(&table, 0, &Sheet::new("目标"), (3, 2), &opts).unwrap();
        assert_eq!(plan.merges_added, usize::from(keep_merges));
        let second = plan
            .intent
            .writes
            .iter()
            .find(|w| (w.row, w.col) == (3, 3))
            .unwrap();
        assert_eq!(second.cell.as_ref().unwrap().value, Value::text("姓名"));
    }

    let mut ambiguous = parse_vision_table(
        r#"{
        "rows":[["A","B","C"],["","甲","乙"]],
        "merges":[{"r1":1,"c1":0,"r2":1,"c2":2}]
    }"#,
    )
    .unwrap();
    ambiguous.resolve_recognized_merges();
    assert_eq!(ambiguous.dropped_merges, 1);
    assert!(ambiguous.merges.is_empty());
    assert_eq!(&ambiguous.rows[1], &["", "甲", "乙"]);
}
