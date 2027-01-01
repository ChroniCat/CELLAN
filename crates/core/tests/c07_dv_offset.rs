//! C07：OFFSET 列表来源的真实文件往返。
//! Excel 16.0 语义（COM 实测）：
//! - 省略 height/width 时继承 reference 的行列数；
//! - 跨表 reference 不改变 COUNTA($B:$B) 这类未限定参数所在的表；
//! - 负数 height 向反方向展开。

use sheetcore::dv::{self, list_items_wb, range_anchor, DataValidation, DvKind};
use std::path::{Path, PathBuf};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c07/offset.xlsx")
}

fn dv(f1: &str) -> DataValidation {
    DataValidation { kind: DvKind::List, f1: f1.trim_start_matches('=').into(), ..Default::default() }
}

fn assert_persisted_offset_rules(
    wb: &sheetcore::model::Workbook,
    three: &[String],
    two: &[String],
    up: &[String],
    stage: &str,
) {
    let rules = &wb.sheets[0].dv;
    assert_eq!(rules.len(), 3, "{stage}: expected 3 DV rules, got {rules:?}");

    let expected_cases: &[((u32, u32), &[(u32, u32, u32, u32)], (u32, u32), &str, &[String])] = &[
        ((0, 2), &[(0, 2, 1, 2)], (0, 2), "OFFSET($A$1:$A$3,0,0)", three),
        ((1, 2), &[(0, 2, 1, 2)], (0, 2), "OFFSET($A$1:$A$3,0,0)", three),
        (
            (0, 3),
            &[(0, 3, 0, 3)],
            (0, 3),
            "OFFSET(数据!$A$1,0,0,COUNTA($B:$B),1)",
            two,
        ),
        ((0, 4), &[(0, 4, 0, 4)], (0, 4), "OFFSET($A$3,0,0,-2,1)", up),
    ];

    for &((r, c), exp_ranges, exp_anchor, exp_f1, exp_items) in expected_cases {
        let rule = dv::find(rules, r, c)
            .unwrap_or_else(|| panic!("{stage}: missing persisted DV rule at ({r},{c})"));
        assert_eq!(rule.kind, DvKind::List, "{stage}: ({r},{c}) kind mismatch");
        assert_eq!(
            rule.ranges.as_slice(),
            exp_ranges,
            "{stage}: ({r},{c}) ranges mismatch"
        );
        assert_eq!(
            range_anchor(rule, r, c),
            exp_anchor,
            "{stage}: ({r},{c}) range_anchor mismatch"
        );
        assert_eq!(
            rule.f1.trim_start_matches('='),
            exp_f1,
            "{stage}: ({r},{c}) formula1 mismatch"
        );
        assert!(rule.f2.is_empty(), "{stage}: ({r},{c}) unexpected formula2: {}", rule.f2);
        let items = list_items_wb(wb, 0, rule, r, c)
            .unwrap_or_else(|| panic!("{stage}: failed to evaluate persisted DV at ({r},{c})"));
        assert_eq!(
            items.as_slice(),
            exp_items,
            "{stage}: ({r},{c}) evaluated list mismatch"
        );
    }

    assert!(
        dv::find(rules, 0, 5).is_none(),
        "{stage}: F1 must not have a DV rule"
    );
}

#[test]
fn offset_lists_keep_excel_semantics_after_a_roundtrip() {
    let wb = sheetcore::xlsx::load(&fixture()).expect("加载 OFFSET 夹具");
    assert_eq!(wb.sheets.len(), 2);

    let three = vec!["甲".to_string(), "乙".to_string(), "丙".to_string()];
    let two = vec!["100".to_string(), "200".to_string()];
    let up = vec!["乙".to_string(), "丙".to_string()];

    // Standalone evaluator assertions (retained)
    let got = list_items_wb(&wb, 0, &dv("OFFSET($A$1:$A$3,0,0)"), 0, 2).expect("解析 C1");
    assert_eq!(got, three, "省略 height 必须继承 A1:A3 的 3 行");
    let got = list_items_wb(&wb, 0, &dv("OFFSET(数据!$A$1,0,0,COUNTA($B:$B),1)"), 0, 3)
        .expect("解析 D1");
    assert_eq!(got, two, "COUNTA 在主表（公式所在表）求值，高度 2 而不是数据表的 5");
    let got = list_items_wb(&wb, 0, &dv("OFFSET($A$3,0,0,-2,1)"), 0, 4).expect("解析 E1");
    assert_eq!(got, up, "height=-2 从 A3 向上");

    // Verify actual loaded DV rules via dv::find BEFORE save
    assert_persisted_offset_rules(&wb, &three, &two, &up, "before_save");

    // 保存后再读：必须通过 dv::find 读取真实重开后的 DV 规则，验证公式、范围/锚点与候选列表
    let workspace = tempfile::tempdir().unwrap();
    let tmp = workspace.path().join("sc_c07_offset_rt.xlsx");
    let _ = std::fs::remove_file(&tmp);
    sheetcore::xlsx::save(&tmp, &wb).expect("保存");
    let mut again = sheetcore::xlsx::load(&tmp).expect("重开");
    assert_persisted_offset_rules(&again, &three, &two, &up, "after_save_reopen");
    assert_eq!(again.sheets[0].dv, wb.sheets[0].dv, "roundtripped DV rules must match original");

    // Also force DV XML rewrite (`dv_dirty = true`) and verify serializer roundtrip via dv::find
    again.sheets[0].dv_dirty = true;
    let tmp_rewritten = workspace.path().join("sc_c07_offset_rt_rewritten.xlsx");
    sheetcore::xlsx::save(&tmp_rewritten, &again).expect("重写 DV 保存");
    let rewritten = sheetcore::xlsx::load(&tmp_rewritten).expect("重开重写后的文件");
    assert_persisted_offset_rules(&rewritten, &three, &two, &up, "after_dv_rewrite_reopen");
    let mut got_sorted = rewritten.sheets[0].dv.clone();
    got_sorted.sort_by_key(|d| d.ranges.clone());
    let mut orig_sorted = wb.sheets[0].dv.clone();
    orig_sorted.sort_by_key(|d| d.ranges.clone());
    assert_eq!(got_sorted, orig_sorted, "rewritten DV rules must match original");

    // Standalone evaluator assertions on reopened workbook (retained)
    assert_eq!(
        list_items_wb(&again, 0, &dv("OFFSET($A$1:$A$3,0,0)"), 0, 2).unwrap(),
        three
    );
    assert_eq!(
        list_items_wb(&again, 0, &dv("OFFSET(数据!$A$1,0,0,COUNTA($B:$B),1)"), 0, 3).unwrap(),
        two
    );
    assert_eq!(
        list_items_wb(&again, 0, &dv("OFFSET($A$3,0,0,-2,1)"), 0, 4).unwrap(),
        up
    );
}

#[test]
fn offset_source_as_a_whole_column_reference_stays_a_column() {
    let wb = sheetcore::xlsx::load(&fixture()).expect("加载 OFFSET 夹具");
    // A:A 是整列：省略 height 时继承 1048576 行（稀疏取值只回非空）
    let got = list_items_wb(&wb, 0, &dv("OFFSET($A:$A,0,0)"), 0, 2).expect("解析整列");
    assert_eq!(got.first().map(|s| s.as_str()), Some("甲"));
    assert!(got.len() <= 4, "只应取到列里的非空值：{got:?}");
}
