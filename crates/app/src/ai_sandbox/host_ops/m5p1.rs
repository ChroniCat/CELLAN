//! 对账、汇总与工作簿写入从宿主调用入口验证。对账类同时核预分析和正式核销两条路。
#![cfg(test)]
use super::*;
use crate::ai_sandbox::fs_guard::mount_specs_from_paths;
use crate::test_env::TestEnv;
use std::path::PathBuf;

fn text(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}

fn number(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

fn call(
    bridge: &mut WorkbookBridge,
    name: &str,
    args: Vec<JsonValue>,
    kwargs: &[(&str, JsonValue)],
) -> Result<JsonValue, String> {
    match bridge.handle_call(HostRequest {
        name: name.into(),
        args,
        kwargs: kwargs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
    }) {
        HostResponse::Ok { value } => Ok(value),
        HostResponse::RangeData(data) => Ok(data.into_json()),
        HostResponse::Err { message, .. } => Err(message),
    }
}

struct Rig {
    _env: TestEnv,
    root: PathBuf,
    out: PathBuf,
}

impl Rig {
    fn new(name: &str) -> Self {
        let env = TestEnv::new(name);
        let (root, out) = (env.path("input"), env.path("output"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        Self { _env: env, root, out }
    }

    fn bridge(&self, wb: &Workbook) -> WorkbookBridge {
        WorkbookBridge::from_workbook(
            wb,
            0,
            &mount_specs_from_paths(std::slice::from_ref(&self.root)),
            Some(crate::ai_sandbox::fs_guard::OutputDirSpec::new(self.out.clone())),
        )
        .unwrap()
    }

    fn csv(&self, name: &str, body: &str) -> JsonValue {
        std::fs::write(self.root.join(name), format!("\u{feff}{body}\n")).unwrap();
        json!({"path": format!("/input/{name}")})
    }

    /// 同一对来源先走预分析，再走正式核销并生成报表。
    fn both(&self, tag: &str, left: &str, right: &str, amount_col: Option<u32>) -> Verdict {
        let mut sides = [("left", left), ("right", right)].map(|(side, body)| {
            let mut v = self.csv(&format!("{tag}-{side}.csv"), body);
            if let Some(c) = amount_col {
                v["header_row"] = json!(1);
                v["key_col"] = json!("A");
                v["amount_col"] = json!(c);
            }
            v
        });
        let mut bridge = self.bridge(&Workbook::new_blank());
        let [l, r] = &mut sides;
        let preview =
            call(&mut bridge, "analyze_tables", vec![l.clone(), r.clone(), json!(true)], &[])
                .unwrap();
        let file = format!("{tag}.xlsx");
        let ledger = call(
            &mut bridge,
            "reconcile_ledgers",
            vec![l.clone(), r.clone(), json!("strict"), json!(file)],
            &[],
        );
        let path = self.out.join(&file);
        assert_eq!(path.exists(), ledger.is_ok(), "{tag}: 被拒绝时不能留下报表");
        let report = path.exists().then(|| sheetcore::xlsx::load(&path).unwrap());
        Verdict { preview, ledger, report }
    }
}

struct Verdict {
    preview: JsonValue,
    ledger: Result<JsonValue, String>,
    report: Option<Workbook>,
}

impl Verdict {
    #[track_caller]
    fn refused(&self, word: &str) {
        assert_eq!(self.preview["status"], "needs_review", "{}", self.preview);
        assert_eq!(self.preview["compared"], false);
        let reason = self.preview["reason"].as_str().unwrap();
        assert!(reason.contains(word), "{reason}");
        let error = self.ledger.as_ref().expect_err("正式核销必须拒绝未解决的冲突");
        assert!(error.contains(word), "{error}");
    }

    /// 报表「币种小计」首行的左、右、已核销金额。
    #[track_caller]
    fn settled(&self) -> [String; 3] {
        assert_eq!(self.preview["status"], "matched", "{}", self.preview);
        assert_eq!(self.ledger.as_ref().unwrap()["matched"], true);
        let wb = self.report.as_ref().unwrap();
        [1, 2, 4].map(|c| wb.display_cell(0, 3, c))
    }
}

#[test]
fn m5p1_875_the_open_sheet_and_the_same_saved_file_are_one_source() {
    let rig = Rig::new("m5p1-875-same-source");
    let path = rig.root.join("book.xlsx");
    let mut wb = Workbook::new_blank();
    for (r, c, cell) in [
        (0, 0, text("订单号")),
        (0, 1, text("金额")),
        (1, 0, text("R-01")),
        (1, 1, number(10.0)),
        (2, 0, text("R-02")),
        (2, 1, number(20.0)),
    ] {
        wb.sheet_mut(0).set(r, c, cell);
    }
    wb.sheets.push(Sheet::new("附表"));
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    std::fs::copy(&path, rig.root.join("copy.xlsx")).unwrap();
    let wb = sheetcore::xlsx::load(&path).unwrap();
    let name = wb.sheet(0).name.clone();

    let live = json!({"range":"A1:B3","sheet":name,"key_col":"A","amount_col":"B"});
    let default_sheet = json!({"range":"A1:B3","key_col":"A","amount_col":"B"});
    let file = json!({"path":"/input/book.xlsx","sheet":name,"key_col":"A","amount_col":"B"});
    let copy = json!({"path":"/input/copy.xlsx","sheet":name,"key_col":"A","amount_col":"B"});
    let run = |l: &JsonValue, r: &JsonValue| {
        let mut bridge = rig.bridge(&wb);
        let preview =
            call(&mut bridge, "analyze_tables", vec![l.clone(), r.clone(), json!(true)], &[])
                .unwrap();
        let review = bridge.business_receipt().unwrap()["needs_review"].clone();
        let ledger = call(&mut bridge, "reconcile_ledgers", vec![l.clone(), r.clone()], &[]);
        (preview, review, ledger)
    };
    for (case, l, r) in [
        ("本表对附件", &live, &file),
        ("附件对本表", &file, &live),
        ("未写表名的本表对附件", &default_sheet, &file),
        ("两边都是本表", &live, &live),
        ("两边都是附件", &file, &file),
    ] {
        let (preview, review, ledger) = run(l, r);
        assert_eq!(preview["status"], "needs_review", "{case}: {preview}");
        assert_eq!(preview["compared"], false, "{case}");
        assert!(preview["matched"].is_null(), "{case}");
        assert!(preview["reason"].as_str().unwrap().contains("同一数据区域"), "{case}");
        assert_eq!(review, 1, "{case}");
        assert!(ledger.is_err(), "{case}: {ledger:?}");
    }
    let (preview, review, ledger) = run(&live, &copy);
    assert_eq!(preview["matched"], true, "独立副本照常可比");
    assert_eq!(review, 0);
    assert_eq!(ledger.unwrap()["matched"], true);
}

#[test]
fn m5p1_875_separate_areas_of_one_file_are_still_compared() {
    let rig = Rig::new("m5p1-875-areas");
    let path = rig.root.join("book.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("回款"));
    for (si, r, amount) in [(0, 0, 10.0), (0, 10, 10.0), (1, 0, 10.0)] {
        let sheet = wb.sheet_mut(si);
        sheet.set(r, 0, text("订单号"));
        sheet.set(r, 1, text("金额"));
        sheet.set(r + 1, 0, text("R-01"));
        sheet.set(r + 1, 1, number(amount));
    }
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let wb = sheetcore::xlsx::load(&path).unwrap();
    let mut bridge = rig.bridge(&wb);
    let first = json!({"range":"A1:B2","key_col":"A","amount_col":"B"});
    let below = json!({"range":"A11:B12","key_col":"A","amount_col":"B"});
    let other = json!({"path":"/input/book.xlsx","sheet":"回款","key_col":"A","amount_col":"B"});
    for right in [below, other] {
        let v = call(
            &mut bridge, "analyze_tables", vec![first.clone(), right.clone(), json!(true)], &[],
        )
        .unwrap();
        assert_eq!(v["matched"], true, "{right}: {v}");
        assert!(call(&mut bridge, "reconcile_ledgers", vec![first.clone(), right], &[]).is_ok());
    }
}

#[test]
fn m5p1_948_spaces_inside_a_transaction_type_do_not_hide_the_direction() {
    let rig = Rig::new("m5p1-948-direction");
    let left = "订单号,应收金额\nR1,100";
    for (i, kind) in ["付款", "付 款", "付\u{3000}款", " 支  出 ", "转 出"].iter().enumerate() {
        rig.both(
            &format!("out{i}"),
            left,
            &format!("订单号,实收金额,交易类型\nR1,100,{kind}"),
            Some(2),
        )
        .refused("方向");
    }
    for (i, kind) in ["退 款", "冲\u{3000}销", "ＲＥＦＵＮＤ", "re fund"].iter().enumerate() {
        rig.both(
            &format!("back{i}"),
            left,
            &format!("订单号,实收金额,交易类型\nR1,100,{kind}"),
            Some(2),
        )
        .refused("退款");
    }
    // 方向一致时照常核平。
    let ok = rig.both("in", left, "订单号,实收金额,交易类型\nR1,100,收 款", Some(2));
    assert_eq!(ok.settled(), ["100.00", "100.00", "100.00"]);
    // 应付对应付款。
    let ok = rig.both("payable", "订单号,应付金额\nR1,100", "订单号,实付金额,交易类型\nR1,100,付 款", Some(2));
    assert_eq!(ok.settled(), ["100.00", "100.00", "100.00"]);
    // 「否」中间有空格也不算退款。
    let ok = rig.both("flag", left, "订单号,实收金额,是否退款\nR1,100,Ｎ o", Some(2));
    assert_eq!(ok.settled(), ["100.00", "100.00", "100.00"]);
}

#[test]
fn m5p1_950_an_english_refund_amount_needs_review_and_is_never_netted() {
    let rig = Rig::new("m5p1-950-refund");
    let left = "订单号,金额\nR1,100";
    for (i, name) in [
        "Refund Amount", "RefundAmount", "refund_amount", "Refund Amt", "Reversal Amount",
        "Total Refund", "Refunds", "退款金额", "退款合计",
    ]
    .iter()
    .enumerate()
    {
        rig.both(&format!("r{i}"), left, &format!("订单号,金额,{name}\nR1,100,27"), None)
            .refused("退款");
    }
    for (i, column) in [
        "Refund Amount\nR1,100,0", "RefundAmount\nR1,100,", "Refund Note\nR1,100,none",
        "Refund Reason\nR1,100,27", "Refund Date\nR1,100,2026-01-02",
    ]
    .iter()
    .enumerate()
    {
        let ok = rig.both(&format!("ok{i}"), left, &format!("订单号,金额,{column}"), None);
        assert_eq!(ok.settled(), ["100.00", "100.00", "100.00"], "{column}");
    }
}

#[test]
fn m5p1_953_a_unit_written_after_a_slash_is_not_compared_with_yuan() {
    let rig = Rig::new("m5p1-953-unit");
    let left = "订单号,金额(元)\nR1,100";
    for (i, name) in [
        "金额/分", "金额(分)", "金额[分]", "金额【分】", "金额（分）", "金额／分", "金额/ 分",
        "金额-分", "金额/角", "金额/万元", "金额(万)", "金额(单位:分)", "分/金额", "金额/USD",
        "金额[EUR]", "金额(美元)", "金额/人民币", "金额/cents",
    ]
    .iter()
    .enumerate()
    {
        rig.both(&format!("u{i}"), left, &format!("订单号,{name}\nR1,100"), Some(2))
            .refused("单位");
    }
    for (i, name) in ["金额/元", "金额(元)", "金额[元]", "本期/金额", "金额（单位：元）"]
        .iter()
        .enumerate()
    {
        let ok = rig.both(&format!("y{i}"), left, &format!("订单号,{name}\nR1,100"), Some(2));
        assert_eq!(ok.settled(), ["100.00", "100.00", "100.00"], "{name}");
    }
}

#[test]
fn m5p1_951_a_total_with_its_currency_is_not_settled_twice() {
    let rig = Rig::new("m5p1-951-total");
    for (i, total) in [
        "合计,100,CNY", "合计,100,人民币", "总计,100,cny", "Total,100,CNY", "GRAND TOTAL,100,",
    ]
    .iter()
    .enumerate()
    {
        let body = format!("订单号,金额,币种\nQ1,50,CNY\nQ2,50,CNY\n{total}");
        let v = rig.both(&format!("t{i}"), &body, &body, None);
        assert_eq!(v.preview["left"]["total_rows"], json!([4]), "{total}");
        assert_eq!(v.preview["left"]["detail_rows"], 2, "{total}");
        assert_eq!(v.settled(), ["100.00", "100.00", "100.00"], "{total}");

        let mut bridge = rig.bridge(&Workbook::new_blank());
        let sources = json!([
            {"path": format!("/input/t{i}-left.csv")},
            {"path": format!("/input/t{i}-right.csv")},
        ]);
        let file = format!("union{i}.xlsx");
        let union = call(&mut bridge, "combine_tables", vec![sources, json!(file)], &[]).unwrap();
        assert_eq!(union["rows"], 4, "{total}");
        let wb = sheetcore::xlsx::load(&rig.out.join(&file)).unwrap();
        let keys: Vec<_> = (1..=6).map(|r| wb.display_cell(0, r, 2)).collect();
        assert_eq!(keys, ["Q1", "Q2", "Q1", "Q2", "", ""], "{total}");
    }
    // 分币种列出的两行合计都不算明细。
    let body = "订单号,金额,币种\nQ1,50,CNY\nQ2,30,USD\n合计,50,CNY\n合计,30,USD";
    let v = rig.both("two", body, body, None);
    assert_eq!(v.preview["left"]["total_rows"], json!([4, 5]));
    assert_eq!(v.preview["status"], "matched");
}

#[test]
fn m5p1_951_a_real_record_numbered_total_stays_a_record() {
    let rig = Rig::new("m5p1-951-record");
    let left = "订单号,金额\nR1,50\nTOTAL,30\nR3,50";
    let right = "订单号,金额\nR1,50\nR3,50";
    let v = rig.both("id", left, right, None);
    assert_eq!(v.preview["status"], "differences", "{}", v.preview);
    assert_eq!(v.preview["left"]["detail_rows"], 3);
    let ledger = v.ledger.as_ref().unwrap();
    assert_eq!(ledger["matched"], false);
    assert_eq!(v.report.as_ref().unwrap().display_cell(0, 3, 1), "130.00");

    let mut bridge = rig.bridge(&Workbook::new_blank());
    let sources = json!([{"path":"/input/id-left.csv"},{"path":"/input/id-right.csv"}]);
    let union = call(&mut bridge, "combine_tables", vec![sources, json!("u.xlsx")], &[]).unwrap();
    assert_eq!(union["rows"], 5);
    let wb = sheetcore::xlsx::load(&rig.out.join("u.xlsx")).unwrap();
    assert_eq!((wb.display_cell(0, 2, 2), wb.display_cell(0, 2, 3)), ("TOTAL".into(), "30".into()));
}

#[test]
fn m5p1_951_an_unprovable_total_row_is_shown_and_blocks_settlement() {
    let rig = Rig::new("m5p1-951-unclear");
    for (tag, body) in [
        // 最后一行写着 Total，但和上面的明细对不上。
        ("last", "订单号,金额\nR1,50\nR3,50\nTotal,30"),
        // 币种写在备注列里，金额也对不上。
        ("note", "订单号,金额,备注\nR1,50,\nR3,50,\n合计,90,CNY"),
        // 币种是有效字段，也不能把跨币种的数值相加来证明单一币种的合计。
        ("mixed", "订单号,金额,币种\nR1,50,CNY\nR3,50,USD\nTotal,100,CNY"),
        ("group", "订单号,金额,币种\nR1,50,CNY\nR3,50,CNY\n合计,\"1,00\",CNY"),
        ("cent", "订单号,金额,币种\nR1,10000000000,CNY\nR3,10000000000,CNY\n合计,20000000000.01,CNY"),
        ("wrong", "订单号,金额,币种\nR1,50,CNY\nR3,50,CNY\n合计,90,CNY"),
    ] {
        let v = rig.both(tag, body, body, None);
        v.refused("第 4 行");
        assert_eq!(v.preview["left"]["unclear_rows"], json!([4]), "{tag}");
        let mut bridge = rig.bridge(&Workbook::new_blank());
        let one = json!({"path": format!("/input/{tag}-left.csv")});
        let alone = call(&mut bridge, "analyze_tables", vec![one.clone()], &[]).unwrap();
        assert_eq!(alone["status"], "needs_review", "{tag}");
        let two = json!({"path": format!("/input/{tag}-right.csv")});
        let error = call(&mut bridge, "combine_tables", vec![json!([one, two])], &[]).unwrap_err();
        assert!(error.contains("第 4 行"), "{error}");
    }
}

#[test]
fn m5p1_903_a_formula_written_before_the_rename_follows_the_new_name() {
    let _env = TestEnv::new("m5p1-903-rename");
    for (mode, rename_first, reuse) in
        [("旧名不再使用", false, false), ("旧名又建了新表", false, true), ("先改名后写", true, false)]
    {
        let mut app = crate::document_tests::app();
        app.wb.sheets[0].name = "Report".into();
        app.wb.sheets.push(Sheet::new("Old"));
        app.wb.sheet_mut(1).set(0, 0, number(10.0));
        let mut b = WorkbookBridge::from_app(&app, &[], None).unwrap();
        let write = |b: &mut WorkbookBridge, formula: &str| {
            call(
                b,
                "wb_set_cell",
                vec![json!(1), json!(1)],
                &[("sheet", json!("Report")), ("formula", json!(formula)), ("bold", json!(true))],
            )
            .unwrap();
            call(
                b,
                "wb_set_cells",
                vec![json!([{"sheet":"Report","cell":"B1","formula":format!("{formula}*2")}])],
                &[],
            )
            .unwrap();
        };
        if !rename_first {
            write(&mut b, "=Old!A1");
        }
        call(&mut b, "wb_manage_sheet", vec![json!("rename"), json!("Old"), json!("New")], &[])
            .unwrap();
        if rename_first {
            write(&mut b, "=New!A1");
        }
        if reuse {
            call(&mut b, "wb_manage_sheet", vec![json!("create"), json!("Old")], &[]).unwrap();
            call(
                &mut b,
                "wb_set_cell",
                vec![json!(1), json!(1), json!(55)],
                &[("sheet", json!("Old"))],
            )
            .unwrap();
        }
        b.into_patch().commit_to_app(&mut app).unwrap();
        sheetcore::formula::recalc_all_force(&mut app.wb);
        // 改名写成 'New'!A1，与 New!A1 是同一个引用。
        let shown = |app: &SheetApp, c| {
            (
                app.wb.sheets[0].formula_of(0, c).unwrap().trim_start_matches('=').replace('\'', ""),
                app.wb.sheets[0].value(0, c),
            )
        };
        assert_eq!(shown(&app, 0), ("New!A1".into(), Value::Number(10.0)), "{mode}");
        assert_eq!(shown(&app, 1), ("New!A1*2".into(), Value::Number(20.0)), "{mode}");
    }
}

/// 两张表名只差末尾一个空格，A1（附件为 B2）分别是 11 和 22。
fn twins(rig: &Rig) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "销售".into();
    wb.sheets.push(Sheet::new("销售 "));
    for (i, amount) in [11.0, 22.0].into_iter().enumerate() {
        let sheet = wb.sheet_mut(i);
        sheet.set(0, 0, text("订单号"));
        sheet.set(0, 1, text("金额"));
        sheet.set(1, 0, text("A"));
        sheet.set(1, 1, number(amount));
    }
    let path = rig.root.join("book.xlsx");
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(wb.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["销售", "销售 "]);
    wb
}

#[test]
fn m5p1_913_an_attachment_sheet_with_a_trailing_space_is_read_by_its_own_name() {
    let rig = Rig::new("m5p1-913-attachment");
    twins(&rig);
    let mut b = rig.bridge(&Workbook::new_blank());
    let names = call(&mut b, "read_table", vec![json!("/input/book.xlsx")], &[]).unwrap()["sheets"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(names, [json!("销售"), json!("销售 ")]);
    for (name, amount) in names.iter().zip([11.0, 22.0]) {
        let v = call(&mut b, "read_table", vec![json!("/input/book.xlsx"), name.clone()], &[])
            .unwrap();
        assert_eq!(v["sheet"], *name);
        assert_eq!(v["rows"][1][1].as_f64(), Some(amount), "{name}");

        let source = json!({"path":"/input/book.xlsx","sheet":name,"header_row":1});
        let v = call(&mut b, "analyze_tables", vec![source.clone()], &[]).unwrap();
        assert_eq!(v["left"]["sheet"], *name);
    }
    // 两张表金额不同，按名字对账必须报差额，不能拿同一张表和自己比。
    let source = |i: usize| json!({"path":"/input/book.xlsx","sheet":names[i],"header_row":1,"key_col":"A","amount_col":"B"});
    let v = call(&mut b, "analyze_tables", vec![source(0), source(1), json!(true)], &[]).unwrap();
    assert_eq!(v["status"], "differences", "{v}");
    let v = call(&mut b, "reconcile_ledgers", vec![source(0), source(1)], &[]).unwrap();
    assert_eq!(v["matched"], false);
}

#[test]
fn m5p1_913_a_loosely_typed_attachment_name_still_finds_the_only_candidate() {
    let rig = Rig::new("m5p1-913-loose");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sales".into();
    wb.sheet_mut(0).set(0, 0, number(7.0));
    wb.sheets.push(Sheet::new("Other"));
    sheetcore::xlsx::save_atomic(&rig.root.join("one.xlsx"), &wb).unwrap();
    twins(&rig);
    let mut b = rig.bridge(&Workbook::new_blank());
    for name in ["Sales", " sales ", "SALES"] {
        let v = call(&mut b, "read_table", vec![json!("/input/one.xlsx"), json!(name)], &[]).unwrap();
        assert_eq!(v["sheet"], "Sales");
    }
    // 去掉空格后两张表都像，不能替用户挑一张。
    let e = call(&mut b, "read_table", vec![json!("/input/book.xlsx"), json!(" 销售")], &[])
        .unwrap_err();
    assert!(e.contains("销售"), "{e}");
}

#[test]
fn m5p1_906_a_script_writes_to_the_sheet_named_with_a_trailing_space() {
    let rig = Rig::new("m5p1-906-script");
    let mut app = crate::document_tests::app();
    app.wb = twins(&rig);
    let mut b = WorkbookBridge::from_app(&app, &[], None).unwrap();
    let read = call(&mut b, "wb_read_range", vec![json!("销售 "), json!("B2:B2")], &[]).unwrap();
    assert_eq!(read["values"][0][0].as_f64(), Some(22.0));
    call(&mut b, "wb_set_cell", vec![json!(2), json!(2), json!(44)], &[("sheet", json!("销售 "))])
        .unwrap();
    call(&mut b, "wb_set_cells", vec![json!([{"sheet":"销售 ","cell":"C2","value":45}])], &[])
        .unwrap();
    b.into_patch().commit_to_app(&mut app).unwrap();
    let at = |app: &SheetApp, s: usize, c| app.wb.sheets[s].value(1, c);
    assert_eq!(at(&app, 0, 1), Value::Number(11.0));
    assert_eq!(at(&app, 0, 2), Value::Empty);
    assert_eq!(at(&app, 1, 1), Value::Number(44.0));
    assert_eq!(at(&app, 1, 2), Value::Number(45.0));
    while app.undo.depth().0 > 0 {
        assert!(app.apply_undo(false));
    }
    assert_eq!(at(&app, 0, 1), Value::Number(11.0));
    assert_eq!(at(&app, 1, 1), Value::Number(22.0));

    let mut b = WorkbookBridge::from_app(&app, &[], None).unwrap();
    call(&mut b, "wb_manage_sheet", vec![json!("rename"), json!("销售 "), json!("二月")], &[])
        .unwrap();
    b.into_patch().commit_to_app(&mut app).unwrap();
    assert_eq!(app.wb.sheets[0].name, "销售");
    assert_eq!(app.wb.sheets[1].name, "二月");
}
