use super::*;
use crate::style::CellStyle;

fn text(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}
fn num(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}
fn put(sh: &mut Sheet, row: u32, values: &[&str]) {
    for (c, v) in values.iter().enumerate() {
        if v.is_empty() {
            continue;
        }
        let cell = v.parse::<f64>().map_or_else(|_| text(v), num);
        sh.set(row, c as u32, cell);
    }
}
fn request(layout: SplitLayout, by: SplitBy) -> SplitRequest {
    SplitRequest {
        layout,
        by,
        blanks: BlankKeys::Separate,
        skip_totals: true,
        visible_only: false,
        keep_titles: true,
        keep_formulas: false,
        keep_footer: true,
    }
}
fn by(cols: &[u32]) -> SplitBy {
    SplitBy::Columns(cols.iter().map(|&col| SplitKey { col, part: DatePart::Value }).collect())
}
fn plan(wb: &Workbook, req: &SplitRequest) -> SplitPlan {
    plan_split(&wb.sheets[0], &wb.styles, wb.date_system, req, &SplitControl::default()).unwrap()
}
fn build(wb: &Workbook, plan: &SplitPlan) -> Vec<Sheet> {
    let all: Vec<usize> = (0..plan.groups.len()).collect();
    let parts = name_parts(plan, &all, "", &wb.sheets[0].name, &mut HashSet::new());
    build_sheets(&wb.sheets[0], plan, &parts, &SplitControl::default()).unwrap()
}
fn labels(plan: &SplitPlan) -> Vec<(&str, usize)> {
    plan.groups.iter().map(|g| (g.label.as_str(), g.rows())).collect()
}
fn titles(wb: &Workbook, layout: &SplitLayout) -> Vec<String> {
    columns(&wb.sheets[0], &wb.styles, wb.date_system, layout)
        .into_iter()
        .map(|c| c.title)
        .collect()
}
fn shown(sh: &Sheet, r: u32, c: u32) -> String {
    sh.value(r, c).display()
}

#[test]
fn header_is_found_below_blank_rows_titles_and_info_rows() {
    // 用户反馈的场景：前两行空白，第三行才是列头。
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    put(sh, 2, &["日期", "部门", "金额"]);
    put(sh, 3, &["1 月", "市场", "10"]);
    put(sh, 4, &["2 月", "技术", "20"]);
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    assert_eq!(layout.header, Some(2));
    assert_eq!(titles(&wb, &layout), ["日期", "部门", "金额"]);

    // 带着格式和空格的「假空行」、大标题、信息行都不算列头。
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.set(0, 0, text(" "));
    put(sh, 1, &["2026 年报销明细"]);
    put(sh, 2, &["单位：甲公司", "", "日期：12 月", "", "币种：元"]);
    put(sh, 4, &["序号", "部门", "姓名", "事由", "金额"]);
    for r in 5..20 {
        put(sh, r, &["1", "市场", "张三", "差旅", "10"]);
    }
    sh.merges.merge_range(1, 0, 1, 4);
    let layout = detect_layout(&wb.sheets[0], (6, 1)).unwrap();
    assert_eq!(layout.header, Some(4));
    assert_eq!(title_rows(&wb.sheets[0], &layout), 3);

    // 列头缺几个标题时仍认这一行，不会滑到第一条数据。
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    put(sh, 1, &["部门", "", "金额", "", "备注"]);
    for r in 2..8 {
        put(sh, r, &["市场", "甲", "1", "2", "无"]);
    }
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    assert_eq!(layout.header, Some(1));
    assert_eq!(titles(&wb, &layout), ["部门", "", "金额", "", "备注"]);
}

#[test]
fn grouped_headers_name_columns_with_their_parent_and_follow_every_part() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    put(sh, 1, &["姓名", "部门", "考勤", "", "工资"]);
    put(sh, 2, &["", "", "出勤", "缺勤", ""]);
    sh.merges.merge_range(1, 0, 2, 0);
    sh.merges.merge_range(1, 1, 2, 1);
    sh.merges.merge_range(1, 2, 1, 3);
    sh.merges.merge_range(1, 4, 2, 4);
    put(sh, 3, &["张三", "市场", "20", "1", "100"]);
    put(sh, 4, &["李四", "技术", "21", "0", "200"]);
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    assert_eq!(layout.header, Some(2));
    assert_eq!(titles(&wb, &layout), ["姓名", "部门", "考勤 / 出勤", "考勤 / 缺勤", "工资"]);
    assert_eq!(title_rows(&wb.sheets[0], &layout), 0);
    let plan = plan(&wb, &request(layout, by(&[1])));
    let parts = build(&wb, &plan);
    assert_eq!(parts.len(), 2);
    for part in &parts {
        assert_eq!((shown(part, 0, 0).as_str(), shown(part, 1, 2).as_str()), ("姓名", "出勤"));
        assert_eq!(part.merges.at(0, 2), Some((0, 2, 0, 3)));
        assert_eq!(part.merges.at(1, 0), Some((0, 0, 1, 0)));
    }
    assert_eq!(shown(&parts[1], 2, 0), "李四");
}

#[test]
fn table_and_filter_headers_win_over_guessing() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    put(sh, 0, &["说明", "这里", "也有", "四列"]);
    put(sh, 3, &["部门", "金额"]);
    put(sh, 4, &["市场", "1"]);
    put(sh, 5, &["技术", "2"]);
    put(sh, 6, &["汇总", "3"]);
    let filter = crate::sort_filter::Filter { range: (3, 0, 5, 1), ..Default::default() };
    sh.filter = Some(filter);
    assert_eq!(detect_layout(&wb.sheets[0], (0, 0)).unwrap().header, Some(3));
    let sh = &mut wb.sheets[0];
    sh.filter = None;
    sh.tables.push(crate::table::Table {
        name: "表1".into(),
        range: (3, 0, 6, 1),
        columns: vec!["部门".into(), "金额".into()],
        header_row: true,
        totals_row: true,
        ..Default::default()
    });
    let layout = detect_layout(&wb.sheets[0], (4, 1)).unwrap();
    assert_eq!((layout.header, layout.cols, layout.rows), (Some(3), (0, 1), (0, 5)));
}

#[test]
fn groups_keep_first_seen_order_and_show_totals_blanks_and_hidden_rows() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    put(sh, 0, &["部门", "姓名", "金额"]);
    put(sh, 1, &["市场", "张三", "1"]);
    put(sh, 2, &["", "李四", "2"]);
    put(sh, 3, &["技术", "王五", "3"]);
    put(sh, 4, &["市场 ", "赵六", "4"]);
    put(sh, 6, &["合 计", "", "10"]);
    put(sh, 7, &["市场小计", "", "5"]);
    sh.hidden_rows.insert(3);
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let mut req = request(layout, by(&[0]));
    let p = plan(&wb, &req);
    assert_eq!(labels(&p), [("市场", 2), ("空白", 1), ("技术", 1)]);
    assert_eq!((p.data_rows, p.skipped_totals), (4, 2));
    req.blanks = BlankKeys::FillDown;
    assert_eq!(labels(&plan(&wb, &req)), [("市场", 3), ("技术", 1)]);
    req.blanks = BlankKeys::Skip;
    let p = plan(&wb, &req);
    assert_eq!((labels(&p), p.skipped_blank), (vec![("市场", 2), ("技术", 1)], 1));
    req.visible_only = true;
    let p = plan(&wb, &req);
    assert_eq!((labels(&p), p.skipped_hidden), (vec![("市场", 2)], 1));
    req.skip_totals = false;
    req.visible_only = false;
    assert!(labels(&plan(&wb, &req)).contains(&("市场小计", 1)));
    // 名字碰巧带「合计」但整行是普通记录，不能丢。
    put(&mut wb.sheets[0], 8, &["合计", "备注文字", "1"]);
    req.skip_totals = true;
    req.layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    assert!(labels(&plan(&wb, &req)).contains(&("合计", 1)));
}

#[test]
fn several_columns_rows_per_part_and_date_parts() {
    let mut wb = Workbook::new_blank();
    let date = wb.styles.intern(CellStyle { format: "yyyy/m/d".into(), ..Default::default() });
    let serial = |m, d| wb_serial(2026, m, d);
    let sh = &mut wb.sheets[0];
    put(sh, 0, &["日期", "部门", "岗位"]);
    for (r, (d, dept, job)) in [
        (serial(11, 3), "市场", "销售"),
        (serial(2, 9), "市场", "策划"),
        (serial(11, 8), "技术", "销售"),
        (serial(2, 9), "市场", "销售"),
    ]
    .into_iter()
    .enumerate()
    {
        let r = r as u32 + 1;
        sh.set(r, 0, num(d));
        sh.set_style(r, 0, date);
        sh.set(r, 1, text(dept));
        sh.set(r, 2, text(job));
    }
    sh.set(5, 0, text("2026-07-01"));
    sh.set(5, 1, text("技术"));
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let cols = columns(&wb.sheets[0], &wb.styles, wb.date_system, &layout);
    assert_eq!(cols.iter().map(|c| c.date).collect::<Vec<_>>(), [true, false, false]);

    let p = plan(&wb, &request(layout, by(&[1, 2])));
    assert_eq!(
        labels(&p),
        [("市场-销售", 2), ("市场-策划", 1), ("技术-销售", 1), ("技术-空白", 1)]
    );
    // 月份按时间排，不按出现顺序；日期文字也能识别。
    let part = |part| SplitBy::Columns(vec![SplitKey { col: 0, part }]);
    let p = plan(&wb, &request(layout, part(DatePart::Month)));
    assert_eq!(labels(&p), [("2026年02月", 2), ("2026年07月", 1), ("2026年11月", 2)]);
    let p = plan(&wb, &request(layout, part(DatePart::Quarter)));
    assert_eq!(labels(&p)[0].0, "2026年1季度");
    let p = plan(&wb, &request(layout, by(&[0])));
    assert_eq!(labels(&p)[0], ("2026/11/3", 1));
    assert_eq!(render_name("", &p.groups[0].label, "表", 0, 3), "2026-11-3");

    let p = plan(&wb, &request(layout, SplitBy::Rows(2)));
    assert_eq!(labels(&p), [("1", 2), ("2", 2), ("3", 1)]);
    let parts = build(&wb, &p);
    assert_eq!((shown(&parts[2], 0, 1), shown(&parts[2], 1, 1)), ("部门".into(), "技术".into()));
}

fn wb_serial(y: i32, m: u32, d: u32) -> f64 {
    crate::formula::date_to_serial_in(DateSystem::D1900, y, m, d).unwrap()
}

#[test]
fn merged_key_cells_group_every_row_and_each_part_keeps_its_own_merge() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    put(sh, 0, &["部门", "地区", "金额"]);
    for r in 1..=6 {
        sh.set(r, 2, num(f64::from(r)));
    }
    sh.set(1, 0, text("市场"));
    sh.set(4, 0, text("技术"));
    sh.merges.merge_ranges([(1, 0, 3, 0), (4, 0, 6, 0), (1, 1, 6, 1)]);
    sh.set(1, 1, text("华东"));
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let p = plan(&wb, &request(layout, by(&[0])));
    assert_eq!(labels(&p), [("市场", 3), ("技术", 3)]);
    let parts = build(&wb, &p);
    let tech = &parts[1];
    assert_eq!(tech.merges.at(1, 0), Some((1, 0, 3, 0)));
    assert_eq!(tech.merges.at(3, 1), Some((1, 1, 3, 1)));
    // 「华东」的左上角在市场那一段，技术表的合并块也要看得到。
    assert_eq!(shown(tech, 1, 1), "华东");
    assert_eq!(shown(tech, 3, 2), "6");
}

#[test]
fn parts_keep_layout_styles_notes_links_print_and_conditional_formats() {
    let mut wb = Workbook::new_blank();
    let bold = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
    let fill = wb.styles.intern(CellStyle { fill: Some([1, 2, 3]), ..Default::default() });
    let sh = &mut wb.sheets[0];
    put(sh, 2, &["报销明细"]);
    put(sh, 3, &["部门", "金额", "备注"]);
    put(sh, 4, &["市场", "1", "甲"]);
    put(sh, 5, &["技术", "2", "乙"]);
    put(sh, 6, &["市场", "3", "丙"]);
    for c in 0..3 {
        sh.set_style(3, c, bold);
    }
    sh.set_style(6, 3, fill);
    // 标题合并得比数据宽，右侧还有一列只画了底色的填写栏。
    sh.merges.merge_ranges([(2, 0, 2, 3)]);
    sh.cols.set(1, 222.0);
    sh.rows.set(3, 44.0);
    sh.rows.set(6, 55.0);
    sh.row_styles.set(5, fill);
    sh.col_styles.set(2, bold);
    sh.hidden_cols.insert(5);
    sh.freeze = Some((4, 1));
    sh.filter = Some(crate::sort_filter::Filter { range: (3, 0, 6, 2), ..Default::default() });
    sh.page.landscape = true;
    sh.page.title_rows = Some((3, 3));
    sh.page.row_breaks = vec![5];
    sh.page.print_area = Some((2, 0, 6, 2));
    sh.notes.insert(
        CellRef::new(6, 1),
        crate::notes::Note { r: 6, c: 1, text: "核对".into(), author: "我".into() },
    );
    sh.hyperlinks.insert(
        (5, 2),
        crate::hyperlinks::Hyperlink { target: "https://example.com".into(), ..Default::default() },
    );
    let rule = |kind| crate::cf::CfRule { kind, stop: false, priority: 1 };
    sh.cf.dxfs.push(Default::default());
    sh.cf.blocks.push(CfBlock {
        ranges: vec![(4, 1, 6, 1)],
        rules: vec![
            rule(CfKind::Expr { formula: "$B5>2".into(), dxf: 0 }),
            rule(CfKind::Expr { formula: "B5>$B$9".into(), dxf: 0 }),
            rule(CfKind::Expr { formula: "\"乙\"=$C5".into(), dxf: 0 }),
            rule(CfKind::Expr { formula: "\"乙\"=$C6".into(), dxf: 0 }),
        ],
        pivot: false,
    });
    sh.dv.push(crate::dv::DataValidation {
        ranges: vec![(4, 0, 6, 0)],
        f1: "\"市场,技术\"".into(),
        ..Default::default()
    });
    assert_eq!(left_behind(&wb.sheets[0]), ["引用其他行的条件格式"]);
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    assert_eq!(layout.header, Some(3));
    let p = plan(&wb, &request(layout, by(&[0])));
    let parts = build(&wb, &p);
    let (market, tech) = (&parts[0], &parts[1]);
    assert_eq!((market.name.as_str(), tech.name.as_str()), ("市场", "技术"));
    // 顶部空行去掉，标题、列头照搬。
    assert_eq!((shown(market, 0, 0), shown(market, 1, 1)), ("报销明细".into(), "金额".into()));
    assert_eq!((shown(market, 2, 2), shown(market, 3, 2)), ("甲".into(), "丙".into()));
    assert_eq!(market.style_of(1, 0), bold);
    assert_eq!((market.style_of(3, 3), market.style_of(2, 3)), (fill, 0));
    assert_eq!((market.cols.size(1), market.rows.size(1), market.rows.size(3)), (222.0, 44.0, 55.0));
    assert_eq!((tech.style_of(2, 8), tech.style_of(0, 2)), (fill, bold));
    assert_eq!(market.merges.at(0, 0), Some((0, 0, 0, 3)));
    assert!(market.hidden_cols.contains(&5));
    assert_eq!(market.freeze, Some((2, 1)));
    assert_eq!(market.filter.as_ref().unwrap().range, (1, 0, 3, 2));
    assert!(market.page.landscape && market.page.row_breaks.is_empty());
    assert_eq!((market.page.title_rows, market.page.print_area), (Some((1, 1)), Some((0, 0, 3, 2))));
    assert_eq!(market.notes[&CellRef::new(3, 1)].text, "核对");
    assert_eq!(market.notes[&CellRef::new(3, 1)].r, 3);
    assert!(tech.notes.is_empty() && market.hyperlinks.is_empty());
    assert!(tech.hyperlinks.contains_key(&(2, 2)));
    // 引用固定单元格或其他行的规则会指错位置，只带走「只看本行」的两条。
    assert_eq!(tech.cf.blocks.len(), 1);
    assert_eq!(tech.cf.blocks[0].ranges, [(2, 1, 2, 1)]);
    let formulas: Vec<_> = tech.cf.blocks[0]
        .rules
        .iter()
        .map(|r| match &r.kind {
            CfKind::Expr { formula, .. } => formula.as_str(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(formulas, ["$B3>2", "\"乙\"=$C3"]);
    assert_eq!(market.dv[0].ranges, [(2, 0, 3, 0)]);
    assert_eq!(market.dv[0].f1, "\"市场,技术\"");

    let mut plain = request(layout, by(&[0]));
    plain.keep_titles = false;
    let p = plan(&wb, &plain);
    assert_eq!(shown(&build(&wb, &p)[0], 0, 0), "部门");
}

#[test]
fn every_part_ends_with_the_footer_and_totals_count_only_its_group() {
    let mut wb = Workbook::new_blank();
    let bold = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
    let sh = &mut wb.sheets[0];
    put(sh, 0, &["报销明细"]);
    put(sh, 1, &["部门", "姓名", "金额", "数量", "小计", "首行", "汇率"]);
    for (r, dept, amount) in [(2, "市场", 10), (3, "技术", 20), (4, "市场", 30), (5, "技术", 40), (6, "市场", 50)] {
        put(sh, r, &["", "员工"]);
        sh.set(r, 0, text(dept));
        sh.set(r, 2, num(f64::from(amount)));
        sh.set(r, 3, num(f64::from(amount / 10)));
    }
    let f = |value: f64, formula: &str| Cell { value: Value::Number(value), formula: Some(formula.into()) };
    sh.set(7, 0, text("合计"));
    sh.set(7, 2, f(150.0, "=SUM(C3:C7)"));
    sh.set(7, 3, num(15.0));
    sh.set(7, 4, f(150.0, "=SUBTOTAL(9,$C$3:$C$7)"));
    sh.set(7, 5, f(10.0, "=C3"));
    sh.set(7, 6, f(7.0, "=汇率!A1"));
    sh.merges.merge_ranges([(7, 0, 7, 1)]);
    for c in 0..7 {
        sh.set_style(7, c, bold);
    }
    sh.set(9, 0, text("制表人：小王"));
    sh.set(9, 2, text("审核：老李"));
    let layout = detect_layout(&wb.sheets[0], (2, 0)).unwrap();
    assert_eq!(detect_footer(&wb.sheets[0], &layout), Some((7, 9)));

    let mut req = request(layout, by(&[0]));
    let p = plan(&wb, &req);
    assert_eq!(labels(&p), [("市场", 3), ("技术", 2)], "合计、落款不成组");
    assert!(p.carries_footer());
    assert_eq!((p.footer_rows, p.skipped_totals), (2, 0));
    let parts = build(&wb, &p);
    let (market, tech) = (&parts[0], &parts[1]);
    let formula = |sh: &Sheet, r, c| sh.get(r, c).and_then(|c| c.formula.as_deref().map(str::to_owned));
    // 市场：标题、表头、3 行数据，合计在第 6 行，落款隔一行。
    assert_eq!((shown(market, 5, 0), market.merges.at(5, 0)), ("合计".into(), Some((5, 0, 5, 1))));
    assert_eq!((formula(market, 5, 2).as_deref(), shown(market, 5, 2)), (Some("=SUM(C3:C5)"), "90".into()));
    assert_eq!((formula(market, 5, 3).as_deref(), shown(market, 5, 3)), (Some("=SUM(D3:D5)"), "9".into()));
    assert_eq!(
        (formula(market, 5, 4).as_deref(), shown(market, 5, 4)),
        (Some("=SUBTOTAL(9,$C$3:$C$5)"), "90".into())
    );
    assert_eq!((formula(market, 5, 5).as_deref(), shown(market, 5, 5)), (Some("=C3"), "10".into()));
    assert_eq!((formula(market, 5, 6), shown(market, 5, 6)), (None, "7".into()), "外表常量保留结果");
    assert_eq!((shown(market, 7, 0), shown(market, 7, 2)), ("制表人：小王".into(), "审核：老李".into()));
    assert_eq!(market.style_of(5, 3), bold);
    // 技术：只有 2 行，合计跟着上移；引用的首行不在本组，留空而不是填错数。
    assert_eq!((formula(tech, 4, 2).as_deref(), shown(tech, 4, 2)), (Some("=SUM(C3:C4)"), "60".into()));
    assert_eq!(shown(tech, 4, 3), "6");
    assert!(tech.get(4, 5).is_none());
    assert_eq!(tech.style_of(4, 5), bold);
    assert_eq!(shown(tech, 6, 0), "制表人：小王");

    // 按行数拆，最后一份只有 1 行也带合计。
    req.by = SplitBy::Rows(2);
    let chunks = build(&wb, &plan(&wb, &req));
    assert_eq!(chunks.len(), 3);
    assert_eq!((formula(&chunks[2], 3, 2).as_deref(), shown(&chunks[2], 3, 2)), (Some("=SUM(C3:C3)"), "50".into()));

    // 导出的文件打开就是本组合计。
    let dir = tempfile::tempdir().unwrap();
    let p = plan(&wb, &request(layout, by(&[0])));
    let all: Vec<usize> = (0..p.groups.len()).collect();
    let parts = name_parts(&p, &all, "", "表", &mut HashSet::new());
    let stems = name_files(&p, &all, "", "表");
    export_files(&wb, &wb.sheets[0], &p, &parts, &stems, dir.path(), &SplitControl::default()).unwrap();
    let book = crate::xlsx::load(&dir.path().join("技术.xlsx")).unwrap();
    assert_eq!(shown(&book.sheets[0], 4, 2), "60");
    assert_eq!(formula(&book.sheets[0], 4, 2).as_deref(), Some("=SUM(C3:C4)"));

    // 不带表尾时，表尾既不成组也不出现在结果里。
    req.by = by(&[0]);
    req.keep_footer = false;
    let p = plan(&wb, &req);
    assert_eq!((labels(&p), p.footer_rows, p.carries_footer()), (vec![("市场", 3), ("技术", 2)], 2, false));
    let bare = build(&wb, &p);
    assert_eq!(bare[0].used_bounds().map(|b| b.2), Some(4));
}

#[test]
fn footer_needs_a_grand_total_and_stops_at_subtotals_and_records() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    put(sh, 0, &["部门", "金额"]);
    put(sh, 1, &["市场", "1"]);
    put(sh, 2, &["技术", "2"]);
    put(sh, 3, &["技术小计", "2"]);
    put(sh, 4, &["合计", "3"]);
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    // 只有最后的合计算表尾，小计仍按原规则跳过。
    assert_eq!(detect_footer(&wb.sheets[0], &layout), Some((4, 4)));
    let p = plan(&wb, &request(layout, by(&[0])));
    assert_eq!((labels(&p), p.skipped_totals, p.footer_rows), (vec![("市场", 1), ("技术", 1)], 1, 1));
    // 末尾是小计、普通记录或只有落款时，不认作表尾。
    put(&mut wb.sheets[0], 5, &["市场小计", "1"]);
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    assert_eq!(detect_footer(&wb.sheets[0], &layout), None);
    let mut wb = Workbook::new_blank();
    put(&mut wb.sheets[0], 0, &["部门", "金额"]);
    put(&mut wb.sheets[0], 1, &["市场", "1"]);
    put(&mut wb.sheets[0], 2, &["制表人：小王"]);
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    assert_eq!(detect_footer(&wb.sheets[0], &layout), None);

    // 没写「合计」、只有求和公式的末行也是表尾；按行求和、含本行的累计不是。
    let formula = |f: &str| Cell { value: Value::Number(0.0), formula: Some(f.into()) };
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    put(sh, 0, &["部门", "金额", "税", "累计"]);
    put(sh, 1, &["市场", "1", "2"]);
    put(sh, 2, &["技术", "2", "3"]);
    sh.set(1, 3, formula("=SUM($B$2:B2)"));
    sh.set(2, 3, formula("=SUM($B$2:B3)"));
    sh.set(3, 1, formula("=SUM(B2:B3)"));
    sh.set(3, 2, formula("=SUBTOTAL(9,C2:C3)"));
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    assert_eq!(detect_footer(&wb.sheets[0], &layout), Some((3, 3)));
    let parts = build(&wb, &plan(&wb, &request(layout, by(&[0]))));
    assert_eq!(parts.len(), 2, "求和行不单独成组");
    assert_eq!(parts[1].get(2, 1).unwrap().formula.as_deref(), Some("=SUM(B2:B2)"));
    assert_eq!(shown(&parts[1], 2, 1), "2");
    let sh = &mut wb.sheets[0];
    sh.set(3, 1, formula("=SUM(B3:C3)"));
    sh.set(3, 2, Cell::default());
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    assert_eq!(detect_footer(&wb.sheets[0], &layout), None);
}

#[test]
fn formulas_become_values_unless_they_only_read_their_own_row() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    put(sh, 0, &["部门", "数量", "单价"]);
    sh.set(0, 3, text("金额"));
    sh.set(0, 4, text("占比"));
    for (r, dept) in [(1u32, "市场"), (2, "技术"), (3, "市场")] {
        sh.set(r, 0, text(dept));
        sh.set(r, 1, num(f64::from(r)));
        sh.set(r, 2, num(10.0));
        let x = r + 1;
        let f = |f: String| Cell { value: Value::Empty, formula: Some(f.into()) };
        sh.set(r, 3, f(format!("=B{x}*C{x}")));
        sh.set(r, 4, f(format!("=D{x}/SUM($D$2:$D$4)")));
    }
    crate::formula::recalc_all(&mut wb);
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let mut req = request(layout, by(&[0]));
    let values = build(&wb, &plan(&wb, &req));
    assert!(values[0].formula_cells().next().is_none());
    assert_eq!((shown(&values[0], 2, 3), shown(&values[0], 2, 4)), ("30".into(), "0.5".into()));
    req.keep_formulas = true;
    let live = build(&wb, &plan(&wb, &req));
    assert_eq!(live[0].get(2, 3).unwrap().formula.as_deref(), Some("=B3*C3"));
    assert_eq!(live[0].get(2, 4).unwrap().formula, None);
    assert_eq!((shown(&live[0], 2, 3), shown(&live[0], 2, 4)), ("30".into(), "0.5".into()));
}

#[test]
fn bulk_append_is_one_undo_step_and_rejects_name_conflicts_atomically() {
    use crate::tx::{SheetTabIntent, TxError, TxIntent, WorkbookTx};
    let mut wb = Workbook::new_blank();
    put(&mut wb.sheets[0], 0, &["部门"]);
    for r in 1..=600 {
        put(&mut wb.sheets[0], r, &[&format!("部门{r}")]);
    }
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let sheets = build(&wb, &plan(&wb, &request(layout, by(&[0]))));
    let mut clash = sheets.clone();
    clash[599].name = "Sheet1".into();
    let intent = |sheets| TxIntent::from_sheet_tab(SheetTabIntent::AppendMany { sheets });
    let failed = WorkbookTx::execute(&mut wb, intent(clash), (0, 0, 0));
    assert!(matches!(failed, Err(TxError::InvalidSheetName)));
    assert_eq!(wb.sheets.len(), 1);
    assert!(matches!(
        WorkbookTx::execute(&mut wb, intent(Vec::new()), (0, 0, 0)),
        Err(TxError::NoOp)
    ));

    let commit = WorkbookTx::execute(&mut wb, intent(sheets), (0, 3, 0)).unwrap();
    assert_eq!((wb.sheets.len(), commit.effects.new_focus), (601, Some((1, 0, 0))));
    let mut undo = crate::undo::UndoStack::new();
    undo.push_tx(commit);
    assert_eq!(undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap().focus, (0, 3, 0));
    assert_eq!(wb.sheets.len(), 1);
    assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!((wb.sheets.len(), shown(&wb.sheets[600], 1, 0)), (601, "部门600".into()));
    // 别的表引用了拆分结果的名称时，撤销要拒绝而不是留下悬空引用。
    wb.names.push(("局部".into(), Some(5), "1".into()));
    assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
    assert_eq!(wb.sheets.len(), 601);
}

#[test]
fn files_are_independent_and_reopen_with_only_their_own_rows_styles_and_photos() {
    let dir = tempfile::tempdir().unwrap();
    let mut wb = Workbook::new_blank();
    let bold = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
    for n in 0..40u8 {
        wb.styles.intern(CellStyle { fill: Some([n, 9, 9]), ..Default::default() });
    }
    let photo = |bytes: &[u8]| crate::cell_images::CellImage {
        data: std::sync::Arc::new(bytes.to_vec()),
        ext: "png".into(),
        alt: String::new(),
        width: 1,
        height: 1,
    };
    wb.cell_images.insert("ID_A".into(), photo(b"\x89PNG\r\n\x1a\nA"));
    wb.cell_images.insert("ID_B".into(), photo(b"\x89PNG\r\n\x1a\nB"));
    let sh = &mut wb.sheets[0];
    put(sh, 1, &["部门", "照片"]);
    sh.set_style(1, 0, bold);
    for (r, dept, id) in [(2, "A/B", "ID_A"), (3, "con", "ID_B")] {
        sh.set(r, 0, text(dept));
        let formula = Some(format!("_xlfn.DISPIMG(\"{id}\",1)").into());
        sh.set(r, 1, Cell { value: Value::Text("图".into()), formula });
    }
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let p = plan(&wb, &request(layout, by(&[0])));
    let stems = name_files(&p, &[0, 1], "", "表");
    assert_eq!(stems, ["A_B", "_con"]);
    let parts = name_parts(&p, &[0, 1], "", "表", &mut HashSet::new());
    let ctl = SplitControl::default();
    export_files(&wb, &wb.sheets[0], &p, &parts, &stems, dir.path(), &ctl).unwrap();
    assert_eq!(ctl.progress(), (2, 2));
    let back = crate::xlsx::load(&dir.path().join("_con.xlsx")).unwrap();
    assert_eq!((back.sheets.len(), shown(&back.sheets[0], 1, 0)), (1, "con".into()));
    assert!(back.styles.get(back.sheets[0].style_of(0, 0)).bold);
    assert_eq!(back.cell_images.keys().collect::<Vec<_>>(), ["ID_B"]);
    let detached = detached_workbook(&wb, build(&wb, &p));
    assert!(detached.styles.len() <= 3, "unused styles must not follow every file");
}

#[test]
fn detached_workbook_and_export_files_preserve_open_password_and_host_flag() {
    let dir = tempfile::tempdir().unwrap();
    let mut wb = Workbook::new_blank();
    put(&mut wb.sheets[0], 0, &["部门", "金额"]);
    put(&mut wb.sheets[0], 1, &["市场", "100"]);
    put(&mut wb.sheets[0], 2, &["研发", "200"]);

    // 1. 设了打开密码的工作簿：detached_workbook 与 export_files 均保留加密
    wb.encryption = Some(crate::crypto::EncryptionSettings::new("split-secret"));
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let p = plan(&wb, &request(layout, by(&[0])));
    let detached_enc = detached_workbook(&wb, build(&wb, &p));
    assert_eq!(
        detached_enc.encryption.as_ref().map(|e| e.password.as_str()),
        Some("split-secret")
    );
    assert!(!detached_enc.host_has_open_password);

    let stems = name_files(&p, &[0, 1], "", "表");
    let parts = name_parts(&p, &[0, 1], "", "表", &mut HashSet::new());
    export_files(&wb, &wb.sheets[0], &p, &parts, &stems, dir.path(), &SplitControl::default())
        .unwrap();
    let out_file = dir.path().join(format!("{}.xlsx", stems[0]));
    assert!(
        crate::crypto::needs_password(&out_file),
        "加密工作簿拆分导出的独立 .xlsx 必须保持加密，不得明文落盘"
    );
    assert!(crate::xlsx::load_with_password(&out_file, "wrong").is_err());
    let loaded = crate::xlsx::load_with_password(&out_file, "split-secret").unwrap();
    assert_eq!(shown(&loaded.sheets[0], 1, 0), "市场");

    // 2. 协作受邀者（host_has_open_password == true，无本地明文密码）：必须传播给新建工作簿
    wb.encryption = None;
    wb.host_has_open_password = true;
    let detached_guest = detached_workbook(&wb, build(&wb, &p));
    assert!(detached_guest.encryption.is_none());
    assert!(
        detached_guest.host_has_open_password,
        "detached_workbook 必须传播 host_has_open_password 以便保存时触发设密提醒"
    );

    // 3. Office 默认密码 VelvetSweatshop 视作未设密码，不传播
    wb.host_has_open_password = false;
    wb.encryption = Some(crate::crypto::EncryptionSettings::new("VelvetSweatshop"));
    let detached_default = detached_workbook(&wb, build(&wb, &p));
    assert!(detached_default.encryption.is_none());
    assert!(!detached_default.host_has_open_password);
}

#[test]
fn cancelled_and_oversized_splits_stop_with_a_clear_reason() {
    let mut wb = Workbook::new_blank();
    put(&mut wb.sheets[0], 0, &["流水号", "金额"]);
    for r in 1..=(MAX_GROUPS as u32 + 1) {
        wb.sheets[0].set(r, 0, num(f64::from(r)));
        wb.sheets[0].set(r, 1, num(1.0));
    }
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let run = |by, ctl: &SplitControl| {
        plan_split(&wb.sheets[0], &wb.styles, wb.date_system, &request(layout, by), ctl)
            .map(|p| p.groups.len())
            .map_err(|e| e.to_string())
    };
    assert!(run(by(&[0]), &SplitControl::default()).unwrap_err().contains("分组更少"));
    assert_eq!(run(by(&[1]), &SplitControl::default()), Ok(1));
    let ctl = SplitControl::default();
    ctl.cancel();
    assert!(run(by(&[1]), &ctl).unwrap_err().contains("取消"));
    assert!(run(SplitBy::Rows(0), &SplitControl::default()).is_err());
    assert!(run(by(&[7]), &SplitControl::default()).is_err());
}

#[test]
fn styles_are_rebased_only_when_the_live_table_diverged() {
    let mut wb = Workbook::new_blank();
    let red = wb.styles.intern(CellStyle { fill: Some([255, 0, 0]), ..Default::default() });
    put(&mut wb.sheets[0], 0, &["部门"]);
    put(&mut wb.sheets[0], 1, &["市场"]);
    wb.sheets[0].set_style(1, 0, red);
    let snapshot = wb.styles.clone();
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let mut sheets = build(&wb, &plan(&wb, &request(layout, by(&[0]))));
    wb.styles.intern(CellStyle { bold: true, ..Default::default() });
    sheets = settle_sheets(sheets, &snapshot, &wb.sheets, &mut wb.styles);
    assert_eq!(sheets[0].style_of(1, 0), red);
    let name = sheets[0].name.clone();
    let mut other = StyleTable::new();
    other.intern(CellStyle { italic: true, ..Default::default() });
    // 同时出现同名表时自动改名，不覆盖也不失败。
    let rival = [Sheet::new(&name)];
    sheets = settle_sheets(sheets, &snapshot, &rival, &mut other);
    assert_eq!(other.get(sheets[0].style_of(1, 0)).fill, Some([255, 0, 0]));
    assert_ne!(sheets[0].name, name);
}

/// 大表拆分各阶段耗时。手动运行：
/// `cargo test --release -p sheetcore --lib sheet_split::tests::split_throughput -- --ignored --nocapture`
#[test]
#[ignore = "standalone timing"]
fn split_throughput() {
    use std::time::Instant;
    let rows: u32 = std::env::var("SPLIT_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(200_000);
    let groups: u32 = std::env::var("SPLIT_GROUPS").ok().and_then(|s| s.parse().ok()).unwrap_or(200);
    let mut wb = Workbook::new_blank();
    let styles: Vec<u16> = (0..6u8)
        .map(|n| wb.styles.intern(CellStyle { fill: Some([n, 0, 0]), ..Default::default() }))
        .collect();
    let sh = &mut wb.sheets[0];
    let heads: Vec<String> = (0..12).map(|c| format!("列{c}")).collect();
    put(sh, 0, &heads.iter().map(String::as_str).collect::<Vec<_>>());
    for r in 1..=rows {
        for c in 0..12u32 {
            let cell = match c {
                1 => text(&format!("部门{}", r.wrapping_mul(2_654_435_761) % groups)),
                0 | 5 => text(&format!("文本{}", r % 5_000)),
                _ => num(f64::from(r * (c + 1) % 9_973)),
            };
            sh.set(r, c, cell);
            sh.set_style(r, c, styles[(c % 6) as usize]);
        }
    }
    // 末尾一行合计，每份都要带上并按本组重算。
    sh.set(rows + 1, 0, text("合计"));
    for c in [2u32, 3, 4] {
        let col = crate::model::col_label(c);
        let formula = format!("=SUM({col}2:{col}{})", rows + 1);
        sh.set(rows + 1, c, Cell { value: Value::Number(0.0), formula: Some(formula.into()) });
    }
    let t = Instant::now();
    let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
    let cols = columns(&wb.sheets[0], &wb.styles, wb.date_system, &layout);
    println!("header+columns ({}): {:?}", cols.len(), t.elapsed());
    let t = Instant::now();
    let p = plan(&wb, &request(layout, by(&[1])));
    println!("plan {} groups: {:?}", p.groups.len(), t.elapsed());
    let mut bare = request(layout, by(&[1]));
    bare.keep_footer = false;
    let bare = plan(&wb, &bare);
    let t = Instant::now();
    drop(build(&wb, &bare));
    println!("build without footer: {:?}", t.elapsed());
    let t = Instant::now();
    let sheets = build(&wb, &p);
    println!("build: {:?}", t.elapsed());
    let t = Instant::now();
    let intent = crate::tx::SheetTabIntent::AppendMany { sheets };
    let mut target = wb.clone();
    crate::tx::WorkbookTx::execute(&mut target, intent.into(), (0, 0, 0)).unwrap();
    println!("commit on the UI thread: {:?}", t.elapsed());
    let all: Vec<usize> = (0..p.groups.len()).collect();
    let parts = name_parts(&p, &all, "", "表", &mut HashSet::new());
    let dir = tempfile::tempdir().unwrap();
    let t = Instant::now();
    let ctl = SplitControl::default();
    export_files(&wb, &wb.sheets[0], &p, &parts, &name_files(&p, &all, "", "表"), dir.path(), &ctl)
        .unwrap();
    println!("export {} files: {:?}", parts.len(), t.elapsed());
}

#[test]
fn split_footer_uses_source_epoch_before_first_cache() {
    use crate::{Cell, Value, Workbook, formula, model::DateSystem, xlsx};
    use std::io::Read;
    for ds in [DateSystem::D1900, DateSystem::D1904] {
        for boundary in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut w = Workbook::new_blank();
            w.date_system = ds;
            let data: &[(&str, f64)] = if boundary {
                &[("A", 366.), ("B", 367.)]
            } else {
                &[("A", 2800.), ("B", 2801.), ("A", 2802.)]
            };
            let text = |s: &str| Cell {
                value: Value::text(s),
                formula: None,
            };
            let s = w.sheet_mut(0);
            s.set(0, 0, text("部门"));
            s.set(0, 1, text("日期"));
            for (i, &(group, n)) in data.iter().enumerate() {
                s.set(i as u32 + 1, 0, text(group));
                s.set(
                    i as u32 + 1,
                    1,
                    Cell {
                        value: Value::Number(n),
                        formula: None,
                    },
                );
            }
            let last = data.len() as u32 + 1;
            s.set(last, 0, text("合计"));
            s.set(
                last,
                1,
                Cell {
                    formula: Some(format!("=YEAR(MAX(B2:B{last}))").into()),
                    value: Value::Empty,
                },
            );
            formula::recalc_all_force(&mut w);
            let start = dir.path().join("start.xlsx");
            xlsx::save_atomic(&start, &w).unwrap();
            let (w, src) = prepare_source(xlsx::load(&start).unwrap(), 0, true);
            let req = SplitRequest {
                layout: detect_layout(&src, (0, 0)).unwrap(),
                by: SplitBy::Columns(vec![SplitKey {
                    col: 0,
                    part: DatePart::Value,
                }]),
                blanks: BlankKeys::Separate,
                skip_totals: true,
                visible_only: false,
                keep_titles: true,
                keep_formulas: false,
                keep_footer: true,
            };
            let ctl = SplitControl::default();
            let plan = plan_split(&src, &w.styles, w.date_system, &req, &ctl).unwrap();
            assert_eq!(plan.groups.len(), 2);
            assert_eq!(plan.footer_rows, 1);
            let parts = name_parts(&plan, &[0, 1], "{组名}", &src.name, &mut Default::default());
            let stems = ["a".to_owned(), "b".to_owned()];
            export_files(&w, &src, &plan, &parts, &stems, dir.path(), &ctl).unwrap();
            for (i, stem) in stems.iter().enumerate() {
                let first = match plan.groups[i].label.as_str() {
                    "A" => true,
                    "B" => false,
                    other => panic!("unexpected group: {other}"),
                };
                let expected = match (boundary, ds) {
                    (true, DateSystem::D1900) => {
                        if first {
                            1900.
                        } else {
                            1901.
                        }
                    }
                    (true, DateSystem::D1904) => 1905.,
                    (false, DateSystem::D1900) => 1907.,
                    (false, DateSystem::D1904) => 1911.,
                };
                let path = dir.path().join(format!("{stem}.xlsx"));
                let row = plan.group_rows(i).len() as u32 + 1;
                let address = format!("B{}", row + 1);
                let mut xml = String::new();
                let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
                z.by_name("xl/worksheets/sheet1.xml")
                    .unwrap()
                    .read_to_string(&mut xml)
                    .unwrap();
                let doc = roxmltree::Document::parse(&xml).unwrap();
                let c = doc
                    .descendants()
                    .find(|n| n.has_tag_name("c") && n.attribute("r") == Some(address.as_str()))
                    .unwrap();
                assert!(c.children().any(|n| n.has_tag_name("f")));
                let raw = c
                    .children()
                    .find(|n| n.has_tag_name("v"))
                    .unwrap()
                    .text()
                    .unwrap();
                assert_eq!(raw.parse::<f64>().unwrap(), expected, "{ds:?} {address}");
                let mut read = xlsx::load(&path).unwrap();
                assert_eq!(read.date_system, ds);
                assert_eq!(read.sheet(0).value(row, 1), Value::Number(expected));
                formula::recalc_all_force(&mut read);
                assert_eq!(read.sheet(0).value(row, 1), Value::Number(expected));
            }
        }
    }
}
