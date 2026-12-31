//! 条件格式：从真实 xlsx 读、算叠加、改完存回
use sheetcore::cf::{compute_stats, overlay_at, CfKind, CfSheet, CfStats};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/qa02_cf_dv")
        .join(name)
}

/// 保存输出写到 test executable 旁边，不再写固定输出目录
fn out_path(tag: &str) -> PathBuf {
    std::env::current_exe()
        .expect("test exe")
        .parent()
        .expect("test dir")
        .join(format!("{}_{}.xlsx", tag, std::process::id()))
}

fn load() -> Option<sheetcore::model::Workbook> {
    let p = fixture("cf.xlsx");
    assert!(p.exists(), "required test fixture is missing: {}", p.display());
    Some(sheetcore::xlsx::load(&p).expect("读入"))
}

#[test]
fn parses_rules_from_file() {
    let Some(wb) = load() else { return };
    let cf = &wb.sheets[0].cf;
    assert!(!cf.blocks.is_empty(), "应解析出条件格式块");
    assert!(!cf.dxfs.is_empty(), "应解析出 dxf 格式表");
    let has_cellis = cf
        .blocks
        .iter()
        .any(|b| b.rules.iter().any(|r| matches!(r.kind, CfKind::CellIs { .. })));
    let has_scale = cf
        .blocks
        .iter()
        .any(|b| b.rules.iter().any(|r| matches!(r.kind, CfKind::Scale { .. })));
    let has_bar = cf
        .blocks
        .iter()
        .any(|b| b.rules.iter().any(|r| matches!(r.kind, CfKind::Bar { .. })));
    let has_expr = cf
        .blocks
        .iter()
        .any(|b| b.rules.iter().any(|r| matches!(r.kind, CfKind::Expr { .. })));
    assert!(has_cellis, "应有大等于规则");
    assert!(has_scale, "应有色阶");
    assert!(has_bar, "应有数据条");
    assert!(has_expr, "应有公式规则");
}

fn verify_low_high_cf_overlays(
    o50: &sheetcore::cf::Overlay,
    o180: &sheetcore::cf::Overlay,
    o320: &sheetcore::cf::Overlay,
) -> Result<(), String> {
    if o50.fill.is_some() {
        return Err(format!("50 不该命中任何背景填充（包括大于 100 红底）: {:?}", o50.fill));
    }
    if o50.color.is_some() {
        return Err(format!("50 不该命中深红字体: {:?}", o50.color));
    }
    if o180.fill != Some([255, 199, 206]) {
        return Err(format!("180 应命中红底: {:?}", o180.fill));
    }
    if o180.color != Some([156, 0, 6]) {
        return Err(format!("180 应命中深红字: {:?}", o180.color));
    }
    let Some((bar50, bar50_color)) = o50.bar else {
        return Err("50 应有数据条".into());
    };
    let Some((bar180, _)) = o180.bar else {
        return Err("180 应有数据条".into());
    };
    let Some((bar320, bar320_color)) = o320.bar else {
        return Err("320 应有数据条".into());
    };
    if bar50.abs() >= 0.01 {
        return Err(format!("50 是区间最小值，数据条比例应接近 0，实际={bar50}"));
    }
    if (bar180 - (130.0_f32 / 270.0_f32)).abs() >= 0.01 {
        return Err(format!("180 数据条比例异常: {bar180}"));
    }
    if (bar320 - 1.0).abs() >= 0.01 {
        return Err(format!("320 是区间最大值，数据条比例应接近 1，实际={bar320}"));
    }
    if !(bar50 < bar180 && bar180 < bar320) {
        return Err(format!(
            "数据条比例应严格递增 (50={bar50}, 180={bar180}, 320={bar320})"
        ));
    }
    if bar50_color != bar320_color {
        return Err(format!(
            "同一数据条规则颜色应一致: {bar50_color:?} vs {bar320_color:?}"
        ));
    }
    Ok(())
}

#[test]
fn overlay_matches_values() {
    let Some(wb) = load() else { return };
    let sheet = wb.sheet(0);
    let cf = &sheet.cf;
    let mut st = CfStats::default();
    compute_stats(cf, sheet, &mut st);

    // B2=50 不该命中「大于100」红底；B3=180 / B4=320 该命中（红底）
    let o50 = overlay_at(cf, &st, sheet, 1, 1, |_, _, _| false);
    let o180 = overlay_at(cf, &st, sheet, 2, 1, |_, _, _| false);
    let o320 = overlay_at(cf, &st, sheet, 3, 1, |_, _, _| false);
    assert!(o50.fill.is_none(), "50 不该被红底命中: {:?}", o50.fill);
    assert_ne!(o50.fill, Some([255, 199, 206]), "50 绝不能命中高值红底");
    assert!(o50.color.is_none(), "50 不该命中深红字体: {:?}", o50.color);
    assert_eq!(o180.fill, Some([255, 199, 206]), "180 应命中红底: {:?}", o180.fill);
    assert_eq!(o180.color, Some([156, 0, 6]), "180 应命中深红字");
    assert_eq!(o320.fill, Some([255, 199, 206]), "320 应命中红底: {:?}", o320.fill);
    // 数据条：50 是区间最小值，比例应接近 0 且严格小于 180 / 320；320 是最大值，比例 1
    let (bar50_ratio, _) = o50.bar.expect("50 应有数据条");
    let (bar180_ratio, _) = o180.bar.expect("180 应有数据条");
    let (bar320_ratio, _) = o320.bar.expect("320 应有数据条");
    assert!(bar50_ratio.abs() < 0.01, "50 数据条比例应接近 0: {bar50_ratio}");
    assert!(bar50_ratio < bar180_ratio && bar180_ratio < bar320_ratio);
    assert!((bar320_ratio - 1.0).abs() < 0.01);
    verify_low_high_cf_overlays(&o50, &o180, &o320).unwrap();
}

#[test]
fn m5p3d2_10_cf_low_value_negative_control_rejects_erroneous_red_fill_and_bad_bar_ratio() {
    let Some(wb) = load() else { return };
    let sheet = wb.sheet(0);
    let cf = &sheet.cf;
    let mut st = CfStats::default();
    compute_stats(cf, sheet, &mut st);

    let o50 = overlay_at(cf, &st, sheet, 1, 1, |_, _, _| false);
    let o180 = overlay_at(cf, &st, sheet, 2, 1, |_, _, _| false);
    let o320 = overlay_at(cf, &st, sheet, 3, 1, |_, _, _| false);
    verify_low_high_cf_overlays(&o50, &o180, &o320).unwrap();

    // Negative control 1: erroneous red fill alongside a valid databar must fail!
    let mut bad_fill = o50.clone();
    bad_fill.fill = Some([255, 199, 206]);
    assert!(
        verify_low_high_cf_overlays(&bad_fill, &o180, &o320).is_err(),
        "erroneous red fill on low value 50 must be rejected even when databar is present"
    );

    // Negative control 2: mutating the CellIs threshold from >100 to >40 triggers real red fill on B2=50 and must fail!
    let mut wb_bad_rule = wb.clone();
    let mut mutated = false;
    for block in &mut wb_bad_rule.sheets[0].cf.blocks {
        for rule in &mut block.rules {
            if let CfKind::CellIs { a, .. } = &mut rule.kind {
                *a = "40".into();
                mutated = true;
            }
        }
    }
    assert!(mutated, "fixture must contain CellIs rule");
    let bad_sheet = wb_bad_rule.sheet(0);
    let mut bad_st = CfStats::default();
    compute_stats(&bad_sheet.cf, bad_sheet, &mut bad_st);
    let bad_o50 = overlay_at(&bad_sheet.cf, &bad_st, bad_sheet, 1, 1, |_, _, _| false);
    assert_eq!(bad_o50.fill, Some([255, 199, 206]));
    assert!(
        verify_low_high_cf_overlays(&bad_o50, &o180, &o320).is_err(),
        "rule wrongly matching B2=50 with red fill must fail overlay check"
    );

    // Negative control 3: inflated low databar ratio (>= high ratio) must fail!
    let mut bad_bar = o50.clone();
    bad_bar.bar = Some((0.95, o50.bar.unwrap().1));
    assert!(
        verify_low_high_cf_overlays(&bad_bar, &o180, &o320).is_err(),
        "bogus high databar ratio on low value 50 must be rejected"
    );
}

#[test]
fn expression_rule_uses_block_anchor() {
    let Some(wb) = load() else { return };
    let sheet = wb.sheet(0);
    let cf = &sheet.cf;
    let mut st = CfStats::default();
    compute_stats(cf, sheet, &mut st);
    // D 列公式规则：包含"急"→ 黄底。D3=紧急、D4=很急 命中，D2/D5=正常 不命中
    let mut eval = |f: &str, dr: u32, dc: u32| {
        let shifted = sheetcore::cf::shift_formula(f.trim_start_matches('='), dr, dc);
        match sheetcore::formula::parse(&shifted) {
            Ok(n) => {
                let mut calc = sheetcore::formula::Calc::new(&wb);
                matches!(calc.eval_node(&n, 0), sheetcore::formula::FValue::Bool(true))
            }
            Err(_) => false,
        }
    };
    let o2 = overlay_at(cf, &st, sheet, 1, 3, &mut eval);
    let o3 = overlay_at(cf, &st, sheet, 2, 3, &mut eval);
    let o4 = overlay_at(cf, &st, sheet, 3, 3, &mut eval);
    let o5 = overlay_at(cf, &st, sheet, 4, 3, &mut eval);
    assert!(o2.fill.is_none(), "D2 正常不该命中");
    assert_eq!(o3.fill, Some([255, 235, 156]), "D3 紧急应命中");
    assert_eq!(o4.fill, Some([255, 235, 156]), "D4 很急应命中");
    assert!(o5.fill.is_none(), "D5 正常不该命中");
}

#[test]
fn write_new_rules_and_save() {
    let Some(mut wb) = load() else { return };
    let out = out_path("qa02_cf_edit");
    let _ = std::fs::remove_file(&out);

    // 追加一条：A 列包含"乙" → 加粗
    {
        let dxf_idx = wb.sheets[0].cf.dxfs.len();
        wb.sheets[0]
            .cf
            .dxfs
            .push(sheetcore::cf::Dxf { bold: true, color: None, fill: Some([198, 239, 206]), italic: false, font: None, num_fmt: None, border: None });
        let sheet = &mut wb.sheets[0];
        sheet.cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(1, 0, 4, 0)],
            rules: vec![sheetcore::cf::CfRule {
                kind: CfKind::Text { contains: "乙".into(), dxf: dxf_idx },
                stop: false,
             priority: 1, }],
            pivot: false,
        });
        sheet.cf_dirty = true;
    }
    sheetcore::xlsx::save(&out, &wb).expect("保存");

    // 读回来：新规则还在
    let back = sheetcore::xlsx::load(&out).expect("重新读入");
    let cf: &CfSheet = &back.sheets[0].cf;
    let found = cf.blocks.iter().any(|b| {
        b.rules.iter().any(|r| match &r.kind {
            CfKind::Text { contains, .. } => contains == "乙",
            _ => false,
        })
    });
    assert!(found, "新加的文本规则应保存成功: {:?}", cf.blocks.len());
    // 原有的规则也不能丢
    assert!(cf
        .blocks
        .iter()
        .any(|b| b.rules.iter().any(|r| matches!(r.kind, CfKind::CellIs { .. }))));
}

#[test]
fn icon_sets_resolve_levels() {
    let p = fixture("icons.xlsx");
    assert!(p.exists(), "required test fixture is missing: {}", p.display());
    let wb = sheetcore::xlsx::load(&p).expect("读入");
    let sheet = wb.sheet(0);
    let cf = &sheet.cf;
    let mut st = CfStats::default();
    compute_stats(cf, sheet, &mut st);
    // A 列是红绿灯，B 列是箭头
    let a10 = overlay_at(cf, &st, sheet, 1, 0, |_, _, _| false).icon.expect("A2 应有图标");
    assert_eq!(a10.style, sheetcore::cf::IconStyle::TrafficLights);
    assert_eq!(a10.idx, 0);
    let a55 = overlay_at(cf, &st, sheet, 2, 0, |_, _, _| false).icon.unwrap();
    assert_eq!(a55.idx, 1);
    let a90 = overlay_at(cf, &st, sheet, 3, 0, |_, _, _| false).icon.unwrap();
    assert_eq!(a90.idx, 2);
    let b10 = overlay_at(cf, &st, sheet, 1, 1, |_, _, _| false).icon.unwrap();
    assert_eq!(b10.style, sheetcore::cf::IconStyle::Arrows);
    assert_eq!(b10.idx, 0);
    let b90 = overlay_at(cf, &st, sheet, 3, 1, |_, _, _| false).icon.unwrap();
    assert_eq!(b90.idx, 2);
}

#[test]
fn icon_set_names_parse() {
    use sheetcore::cf::{IconMark, IconStyle};
    assert_eq!(IconMark::from_set("3TrafficLights1"), Some((IconStyle::TrafficLights, 3)));
    assert_eq!(IconMark::from_set("5Arrows"), Some((IconStyle::Arrows, 5)));
    assert_eq!(IconMark::from_set("4Rating"), Some((IconStyle::Rating, 4)));
    assert_eq!(IconMark::from_set("3Flags"), Some((IconStyle::Flags, 3)));
    assert_eq!(IconMark::from_set("5Quarters"), Some((IconStyle::Quarters, 5)));
    assert_eq!(IconMark::from_set("3Symbols"), Some((IconStyle::Symbols, 3)));
}
