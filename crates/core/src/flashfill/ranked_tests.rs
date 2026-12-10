use super::*;
use crate::style::CellStyle;

fn sample(src: &[&str], example: Value, format: &str) -> Workbook {
    let mut wb = Workbook::new_blank();
    let sid = wb.styles.intern(CellStyle {
        format: format.into(),
        ..Default::default()
    }) as u16;
    let sh = wb.sheet_mut(0);
    for (r, text) in src.iter().enumerate() {
        sh.set(
            r as u32,
            0,
            Cell {
                value: Value::Text((*text).into()),
                formula: None,
            },
        );
    }
    sh.set(
        0,
        1,
        Cell {
            value: example,
            formula: None,
        },
    );
    sh.set_style(0, 1, sid);
    wb
}

fn plan(wb: &Workbook) -> FlashFillPlan {
    plan_auto_flash_fill_in_workbook(wb, 0, (1, 1, 1, 1), (1, 1), None, None).unwrap()
}

#[test]
fn ranked_financial_numbers_keep_sign_precision_and_percent() {
    for (src, example, expected) in [
        (
            vec!["100元", "-12.50元", "9.8元", "1,234.56元"],
            100.0,
            vec![-12.5, 9.8, 1234.56],
        ),
        (
            vec!["金额-12.50元", "金额100元", "金额-￥999.00元"],
            -12.5,
            vec![100.0, -999.0],
        ),
        (vec!["金额100元", "金额-12.50元"], 100.0, vec![-12.5]),
        (vec!["余额100", "余额-12", "余额35"], 100.0, vec![-12., 35.]),
        (vec!["$100", "$-12", "-$35"], 100.0, vec![-12., -35.]),
    ] {
        let result = plan(&sample(&src, Value::Number(example), "General"));
        assert_eq!(result.writes.len(), expected.len());
        for (write, number) in result.writes.iter().zip(expected) {
            assert_eq!(write.cell.value, Value::Number(number), "{:?}", result.rule);
        }
    }
    let wb = sample(
        &["税率10%", "税率-12.5%", "税率6%", "无税率"],
        Value::Number(0.1),
        "0%",
    );
    let result = plan(&wb);
    assert_eq!(result.writes.len(), 2);
    assert_eq!(result.writes[0].cell.value, Value::Number(-0.125));
    assert_eq!(result.writes[0].auto_format.as_deref(), Some("0.0%"));
    assert_eq!(result.writes[1].cell.value, Value::Number(0.06));
}

#[test]
fn ranked_fields_respect_mixed_delimiters_and_numeric_boundaries() {
    for (src, example, expected) in [
        (
            vec![
                "张三 13812345678",
                "李四 13912345678（分机123）",
                "工号937 王五 15888888888",
            ],
            "13812345678",
            vec!["13912345678", "15888888888"],
        ),
        (vec!["张三-研发", "李四-华东-销售"], "研发", vec!["销售"]),
        (
            vec!["报表.xlsx", "成本.12月.xlsx"],
            "报表",
            vec!["成本.12月"],
        ),
        (
            vec![
                "张三（研发）",
                "李四(财务)",
                "周六【采购】",
                "赵一〔销售〕",
                "钱二［客服］",
                "孙三《行政》",
            ],
            "研发",
            vec!["财务", "采购", "销售", "客服", "行政"],
        ),
        (
            vec!["张三 研发", "李四   财务", "王五　人事"],
            "研发",
            vec!["财务", "人事"],
        ),
        (
            vec!["张三13812345678", "王小五-13900000000"],
            "张三",
            vec!["王小五"],
        ),
        (vec!["地点：北京", "地点: 上海"], "北京", vec!["上海"]),
    ] {
        let result = plan(&sample(&src, Value::Text(example.into()), "General"));
        let actual: Vec<_> = result.writes.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(actual, expected, "{src:?} {:?}", result.rule);
    }
}

#[test]
fn ranked_mask_never_returns_unmasked_short_values() {
    let wb = sample(
        &["13812345678", "1234567", "12", "13900001111"],
        Value::Text("138****5678".into()),
        "General",
    );
    let result = plan(&wb);
    assert_eq!(result.writes.len(), 1);
    assert_eq!(result.writes[0].text, "139****1111");
    assert_eq!(result.candidates.len(), 1);
}

#[test]
fn ranked_candidates_are_distinct_and_obey_all_examples() {
    let mut wb = sample(
        &["张三-研发", "李四-华东-销售", "段某-西部-财务"],
        Value::Text("研发".into()),
        "General",
    );
    let result = plan(&wb);
    assert!(result.candidates.len() >= 2);
    let second = plan_auto_flash_fill_with_options(
        &wb,
        0,
        (1, 1, 1, 1),
        (1, 1),
        None,
        None,
        FlashFillOptions {
            candidate_index: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_ne!(second.writes[0].text, result.writes[0].text);
    wb.sheet_mut(0).set(
        1,
        1,
        Cell {
            value: Value::Text("华东-销售".into()),
            formula: None,
        },
    );
    assert_eq!(plan(&wb).writes[0].text, "西部-财务");

    // 相邻的常量列恰好等于第一条示例。抽样后应优先使用会随数据变化的金额字段。
    let mut wb = sample(
        &["100元", "200元", "300元"],
        Value::Number(100.0),
        "General",
    );
    for r in 0..3 {
        wb.sheet_mut(0).set(
            r,
            1,
            Cell {
                value: Value::Number(100.0),
                formula: None,
            },
        );
    }
    wb.sheet_mut(0).set(
        0,
        2,
        Cell {
            value: Value::Number(100.0),
            formula: None,
        },
    );
    let result =
        plan_auto_flash_fill_in_workbook(&wb, 0, (1, 2, 1, 2), (1, 2), None, None).unwrap();
    assert_eq!(result.writes[0].cell.value, Value::Number(200.0));
    assert_eq!(result.writes[1].cell.value, Value::Number(300.0));
}

#[test]
fn ranked_labels_follow_reordering_and_skip_ambiguous_rows() {
    let wb = sample(
        &[
            "姓名：张三，部门：研发",
            "部门：采购，姓名：王五",
            "赵六｜部门=人事",
            "姓名:李四 部门 : 财务 地点:北京",
            "原部门：销售，姓名：王七",
            "部门:研发，部门:财务",
            "姓名：周八\n部门＝市场",
        ],
        Value::text("研发"),
        "General",
    );
    let p = plan(&wb);
    assert_eq!(
        p.writes
            .iter()
            .map(|w| (w.row, w.text.as_str()))
            .collect::<Vec<_>>(),
        [(1, "采购"), (2, "人事"), (3, "财务"), (6, "市场")]
    );
    assert_eq!(p.unmatched, 2);
    let wb = sample(
        &["申请人：张三，收款人：张三", "申请人：李四，收款人：王五"],
        Value::text("张三"),
        "General",
    );
    assert!(plan(&wb).needs_confirmation);
    let mut rows = vec!["姓名：张三，部门：研发"; 3000];
    rows[1567] = "部门：审计，姓名：陈六";
    let p = plan(&sample(&rows, Value::text("研发"), "General"));
    assert_eq!(p.writes[1566].text, "审计");
}

#[test]
fn ranked_context_amounts_and_mask_stay_inside_one_field() {
    let wb = sample(
        &[
            "数量：2，金额：100元",
            "金额=￥23.50，数量=3",
            "数量:1 金额: -1,234.56元",
            "数量：4，原金额：12",
            "金额：12元和16元",
            "金额：0元，数量：7",
        ],
        Value::Number(100.),
        "General",
    );
    let p = plan(&wb);
    assert_eq!(
        p.writes
            .iter()
            .map(|w| (w.row, w.cell.value.clone()))
            .collect::<Vec<_>>(),
        [
            (1, Value::Number(23.5)),
            (2, Value::Number(-1234.56)),
            (5, Value::Number(0.))
        ]
    );
    let wb = sample(
        &[
            "应收:100元，应付:100元",
            "应付:80元，应收:75元",
            "应收:30元，应付:20元",
        ],
        Value::Number(100.),
        "General",
    );
    assert!(plan(&wb).needs_confirmation);
    let wb = sample(
        &[
            "姓名:张三，手机:13812345678",
            "手机=13900001111；姓名=王五",
            "手机:1234567",
            "手机:123-4567",
            "手机:138 1234 5678（分机23）",
            "旧手机:13912345555",
            "手机:13800000000，手机:13622223333",
        ],
        Value::text("138****5678"),
        "General",
    );
    let p = plan(&wb);
    assert_eq!(p.writes.len(), 1, "{:?}", p.rule);
    assert_eq!(p.writes[0].text, "139****1111");
    assert_eq!(p.candidates.len(), 1);
    let wb = sample(
        &["手机：138****5678", "手机：13912345678"],
        Value::text("138****5678"),
        "General",
    );
    assert_eq!(plan(&wb).writes[0].text, "139****5678");
    let wb = sample(
        &["金额：100", "金额：-12.50元", "金额：10至20元"],
        Value::Number(100.),
        "General",
    );
    let p = plan(&wb);
    assert_eq!(p.writes.len(), 1);
    assert_eq!(p.writes[0].cell.value, Value::Number(-12.5));
}

#[test]
fn ranked_chinese_context_rejects_unclear_sentences() {
    for (rows, example, expected) in [
        (
            vec![
                "张三在研发部工作",
                "李四在财务部工作",
                "王五现任采购部主管",
                "陈六来自人事部",
                "刘一从采购部调入财务部",
                "李四今天请假",
            ],
            "研发部",
            vec!["财务部", "采购部", "人事部"],
        ),
        (
            vec![
                "张三今天报销差旅费",
                "王五申请采购办公用品",
                "上午由李四出面签约",
                "这张订单转交给陈六处理",
                "天气很好",
                "张三和李四申请报销",
                "差旅费报销",
                "李四提交申请",
                "张三提交后由李四审批",
                "李四申请，王五审批",
            ],
            "张三",
            vec!["王五", "李四", "陈六", "李四"],
        ),
        (
            vec![
                "本次采购由经办人：张三，提交申请。",
                "经办人：王五，已完成付款。",
                "项目验收完成，经办人：欧阳明月。",
            ],
            "张三",
            vec!["王五", "欧阳明月"],
        ),
    ] {
        let p = plan(&sample(&rows, Value::text(example), "General"));
        assert_eq!(
            p.writes.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(),
            expected,
            "{:?}",
            p.rule
        );
    }
}

#[test]
fn ranked_mixed_formats_require_matching_examples() {
    for (a, b, expected) in [
        ("研发", "财务", ["采购", "人事"]),
        ("张三", "李四", ["王五", "周六"]),
    ] {
        let mut wb = sample(
            &[
                "张三-研发",
                "李四（财务）",
                "王五—采购",
                "周六(人事)",
                "周七（销售",
                "吴八/客服",
                "孙九-销售-华东",
                "2026-10",
                "余额-15",
            ],
            Value::text(a),
            "General",
        );
        wb.sheet_mut(0).set(
            1,
            1,
            Cell {
                value: Value::text(b),
                formula: None,
            },
        );
        let p = plan_auto_flash_fill_in_workbook(&wb, 0, (2, 1, 2, 1), (2, 1), None, None).unwrap();
        assert_eq!(
            p.writes.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(),
            expected,
            "{:?}",
            p.rule
        );
        assert_eq!(p.unmatched, 5);
    }
}
