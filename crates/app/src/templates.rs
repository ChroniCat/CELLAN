//! 后台「新建」页面的内置工作簿模板：空白工作簿 + 6 套通用办公模板（带真实公式、格式与列宽）。

use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::style::{Border, CellStyle};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplateCategory {
    Blank,
    Finance,
    Operations,
}

pub struct Template {
    /// 写入本机预设配置的固定键，不使用会翻译的名称或展示序号。空白工作簿不可删除。
    pub(crate) preset_id: Option<&'static str>,
    pub name: &'static str,
    pub build: fn() -> Workbook,
}

/// 首页模板库优先展示的财务与核算模板索引（月度收支预算表、费用报销单、销售业绩统计表、库存进销存台账）。
pub const FINANCIAL_SHOWCASE_INDICES: [usize; 4] = [3, 4, 2, 5];
/// 其余空白与日常办公模板索引（空白工作簿、项目进度计划表、员工考勤统计表）。
pub const GENERAL_TEMPLATE_INDICES: [usize; 3] = [0, 1, 6];

impl Template {
    pub fn display_name(&self) -> &'static str {
        if !crate::i18n::is_en() {
            return self.name;
        }
        match self.name {
            "空白工作簿" => "Blank Workbook",
            "项目进度计划表" => "Project Schedule",
            "销售业绩统计表" => "Sales Summary",
            "月度收支预算表" => "Monthly Budget",
            "费用报销单" => "Expense Report",
            "库存进销存台账" => "Inventory Ledger",
            "员工考勤统计表" => "Attendance Tracker",
            other => other,
        }
    }

    pub fn category(&self) -> TemplateCategory {
        match self.name {
            "空白工作簿" => TemplateCategory::Blank,
            "月度收支预算表" | "费用报销单" | "销售业绩统计表" | "库存进销存台账" => {
                TemplateCategory::Finance
            }
            _ => TemplateCategory::Operations,
        }
    }

    pub fn category_badge(&self) -> &'static str {
        match self.category() {
            TemplateCategory::Blank => crate::i18n::pick("空白", "Blank"),
            TemplateCategory::Finance => crate::i18n::pick("财务", "Finance"),
            TemplateCategory::Operations => crate::i18n::pick("办公", "Office"),
        }
    }

    pub fn subtitle(&self) -> &'static str {
        match self.name {
            "空白工作簿" => crate::i18n::pick("新建干净的工作表", "Start with a clean workbook"),
            "项目进度计划表" => crate::i18n::pick("自动工期 · 进度状态汇总", "Auto duration & status rollup"),
            "销售业绩统计表" => crate::i18n::pick("达成率 · 环比增长分析", "Target rate & MoM growth"),
            "月度收支预算表" => crate::i18n::pick("预算对比 · 差额与超支提醒", "Budget vs. actual & variance"),
            "费用报销单" => crate::i18n::pick("税额拆分 · 人民币大写汇总", "Tax split & RMB uppercase total"),
            "库存进销存台账" => crate::i18n::pick("自动结存 · 库存金额预警", "Stock balance & valuation alerts"),
            "员工考勤统计表" => crate::i18n::pick("出勤率 · 全勤自动统计", "Attendance rate & rollup"),
            _ => "",
        }
    }
}

pub const ALL: [Template; 7] = [
    Template { preset_id: None, name: "空白工作簿", build: blank },
    Template { preset_id: Some("project-schedule"), name: "项目进度计划表", build: project_schedule },
    Template { preset_id: Some("sales-summary"), name: "销售业绩统计表", build: sales_summary },
    Template { preset_id: Some("monthly-budget"), name: "月度收支预算表", build: monthly_budget },
    Template { preset_id: Some("expense-claim"), name: "费用报销单", build: expense_claim },
    Template { preset_id: Some("inventory-ledger"), name: "库存进销存台账", build: inventory_ledger },
    Template { preset_id: Some("attendance-sheet"), name: "员工考勤统计表", build: attendance_sheet },
];

pub fn build(idx: usize) -> Workbook {
    (ALL.get(idx).map(|t| t.build).unwrap_or(blank))()
}

fn blank() -> Workbook {
    Workbook::new_blank()
}

// ---------------------------------------------------------------- 模板构建辅助

struct Styles {
    title: u16,
    header: u16,
    text: u16,
    text_center: u16,
    date: u16,
    money: u16,
    pct: u16,
    int_num: u16,
    total_label: u16,
    total_date: u16,
    total_int: u16,
    total_pct: u16,
    total_money: u16,
}

fn thin_all() -> [Border; 4] {
    let b = Border { style: 1, color: [0xCB, 0xD5, 0xE1] };
    [b, b, b, b]
}

fn make_styles(wb: &mut Workbook) -> Styles {
    let base = CellStyle::default();
    let title = wb.styles.intern(CellStyle {
        bold: true,
        size: 14.0,
        color: [0x0F, 0x17, 0x2A],
        fill: Some([0xEF, 0xF6, 0xFF]),
        halign: 2,
        valign: 2,
        ..base.clone()
    });
    let header = wb.styles.intern(CellStyle {
        bold: true,
        size: 11.0,
        color: [0xFF, 0xFF, 0xFF],
        fill: Some([0x1E, 0x3A, 0x5F]),
        halign: 2,
        valign: 2,
        wrap: true,
        border: thin_all(),
        ..base.clone()
    });
    let text = wb.styles.intern(CellStyle {
        halign: 1,
        valign: 2,
        border: thin_all(),
        ..base.clone()
    });
    let text_center = wb.styles.intern(CellStyle {
        halign: 2,
        valign: 2,
        border: thin_all(),
        ..base.clone()
    });
    let date = wb.styles.intern(CellStyle {
        halign: 2,
        valign: 2,
        format: "yyyy-mm-dd".into(),
        border: thin_all(),
        ..base.clone()
    });
    let money = wb.styles.intern(CellStyle {
        halign: 3,
        valign: 2,
        format: "#,##0.00".into(),
        border: thin_all(),
        ..base.clone()
    });
    let pct = wb.styles.intern(CellStyle {
        halign: 3,
        valign: 2,
        format: "0.0%".into(),
        border: thin_all(),
        ..base.clone()
    });
    let int_num = wb.styles.intern(CellStyle {
        halign: 3,
        valign: 2,
        format: "#,##0".into(),
        border: thin_all(),
        ..base.clone()
    });
    let total_label = wb.styles.intern(CellStyle {
        bold: true,
        halign: 2,
        valign: 2,
        fill: Some([0xF1, 0xF5, 0xF9]),
        border: thin_all(),
        ..base.clone()
    });
    let total_date = wb.styles.intern(CellStyle {
        bold: true,
        halign: 2,
        valign: 2,
        fill: Some([0xF1, 0xF5, 0xF9]),
        format: "yyyy-mm-dd".into(),
        border: thin_all(),
        ..base.clone()
    });
    let total_int = wb.styles.intern(CellStyle {
        bold: true,
        halign: 3,
        valign: 2,
        fill: Some([0xF1, 0xF5, 0xF9]),
        format: "#,##0".into(),
        border: thin_all(),
        ..base.clone()
    });
    let total_pct = wb.styles.intern(CellStyle {
        bold: true,
        halign: 3,
        valign: 2,
        fill: Some([0xF1, 0xF5, 0xF9]),
        format: "0.0%".into(),
        border: thin_all(),
        ..base.clone()
    });
    let total_money = wb.styles.intern(CellStyle {
        bold: true,
        halign: 3,
        valign: 2,
        fill: Some([0xF1, 0xF5, 0xF9]),
        format: "¥#,##0.00".into(),
        border: thin_all(),
        ..base.clone()
    });
    Styles {
        title,
        header,
        text,
        text_center,
        date,
        money,
        pct,
        int_num,
        total_label,
        total_date,
        total_int,
        total_pct,
        total_money,
    }
}

fn set_txt(wb: &mut Workbook, r: u32, c: u32, s: &str, sid: u16) {
    let sh = &mut wb.sheets[0];
    sh.set(r, c, Cell { value: Value::Text(s.into()), formula: None });
    sh.set_style(r, c, sid);
}

fn set_num(wb: &mut Workbook, r: u32, c: u32, n: f64, sid: u16) {
    let sh = &mut wb.sheets[0];
    sh.set(r, c, Cell { value: Value::Number(n), formula: None });
    sh.set_style(r, c, sid);
}

fn set_fx(wb: &mut Workbook, r: u32, c: u32, f: &str, sid: u16) {
    let sh = &mut wb.sheets[0];
    sh.set(r, c, Cell { value: Value::Empty, formula: Some(f.into()) });
    sh.set_style(r, c, sid);
}

fn finish_template(wb: &mut Workbook, widths: &[f32]) {
    {
        let sh = &mut wb.sheets[0];
        sh.rows.set(0, 30.0);
        sh.rows.set(1, 24.0);
        for (c, &w) in widths.iter().enumerate() {
            sh.cols.set(c as u32, w);
        }
    }
    sheetcore::formula::recalc_all(wb);
    wb.dirty = false;
}

/// 1. 项目进度计划表（计划起止日期 + 自动工期/状态判断 + 总体进度汇总）
fn project_schedule() -> Workbook {
    let mut book = Workbook::new_blank();
    book.sheets[0].name = "项目进度计划".into();
    let st = make_styles(&mut book);
    book.sheets[0].merges.push((0, 0, 0, 7));
    set_txt(&mut book, 0, 0, "项目进度计划表", st.title);
    for (c, h) in [
        "序号", "任务名称", "负责人", "开始日期",
        "计划天数", "预计结束", "完成进度", "状态",
    ]
    .iter()
    .enumerate()
    {
        set_txt(&mut book, 1, c as u32, h, st.header);
    }
    let rows: [(u32, &str, &str, (u32, u32, u32), f64, f64); 5] = [
        (1, "需求调研与方案评审", "林涛", (2026, 11, 2), 5.0, 1.0),
        (2, "核心模块设计与开发", "陈晨", (2026, 11, 9), 10.0, 1.0),
        (3, "联调测试与问题修复", "周雪", (2026, 11, 19), 8.0, 0.65),
        (4, "用户验收与操作培训", "赵明", (2026, 11, 27), 5.0, 0.2),
        (5, "正式上线与复盘归档", "林涛", (2026, 12, 2), 3.0, 0.0),
    ];
    for (i, &(idx, task, owner, (y, m, d), days, prog)) in rows.iter().enumerate() {
        let r = 2 + i as u32;
        let rn = r + 1;
        set_num(&mut book, r, 0, idx as f64, st.text_center);
        set_txt(&mut book, r, 1, task, st.text);
        set_txt(&mut book, r, 2, owner, st.text_center);
        set_fx(&mut book, r, 3, &format!("=DATE({y},{m},{d})"), st.date);
        set_num(&mut book, r, 4, days, st.int_num);
        set_fx(&mut book, r, 5, &format!("=D{rn}+E{rn}"), st.date);
        set_num(&mut book, r, 6, prog, st.pct);
        set_fx(
            &mut book,
            r,
            7,
            &format!("=IF(G{rn}>=1,\"已完成\",IF(G{rn}>0,\"进行中\",\"未开始\"))"),
            st.text_center,
        );
    }
    let tot = 7u32;
    set_txt(&mut book, tot, 0, "汇总", st.total_label);
    set_fx(&mut book, tot, 1, "=\"共 \"&COUNTA(B3:B7)&\" 项任务\"", st.total_label);
    set_txt(&mut book, tot, 2, "", st.total_label);
    set_fx(&mut book, tot, 3, "=MIN(D3:D7)", st.total_date);
    set_fx(&mut book, tot, 4, "=SUM(E3:E7)", st.total_int);
    set_fx(&mut book, tot, 5, "=MAX(F3:F7)", st.total_date);
    set_fx(&mut book, tot, 6, "=AVERAGE(G3:G7)", st.total_pct);
    set_fx(&mut book, tot, 7, "=\"已完成 \"&COUNTIF(H3:H7,\"已完成\")&\" 项\"", st.total_label);
    finish_template(&mut book, &[52.0, 180.0, 78.0, 104.0, 78.0, 104.0, 84.0, 96.0]);
    book
}

/// 2. 销售业绩统计表（目标完成率 + 环比增长 + 达标状态自动判定）
fn sales_summary() -> Workbook {
    let mut book = Workbook::new_blank();
    book.sheets[0].name = "销售业绩统计".into();
    let st = make_styles(&mut book);
    book.sheets[0].merges.push((0, 0, 0, 7));
    set_txt(&mut book, 0, 0, "销售业绩统计表（单位：元）", st.title);
    for (c, h) in [
        "区域", "负责人", "目标业绩", "实际完成",
        "达成率", "上期业绩", "环比增长", "达标状态",
    ]
    .iter()
    .enumerate()
    {
        set_txt(&mut book, 1, c as u32, h, st.header);
    }
    let rows = [
        ("华东区", "王芳", 420_000.0, 468_000.0, 410_000.0),
        ("华北区", "李强", 350_000.0, 362_500.0, 335_000.0),
        ("华南区", "陈浩", 380_000.0, 348_000.0, 360_000.0),
        ("西南区", "刘洋", 240_000.0, 265_000.0, 228_000.0),
    ];
    for (i, &(region, owner, target, actual, prev)) in rows.iter().enumerate() {
        let r = 2 + i as u32;
        let rn = r + 1;
        set_txt(&mut book, r, 0, region, st.text_center);
        set_txt(&mut book, r, 1, owner, st.text_center);
        set_num(&mut book, r, 2, target, st.money);
        set_num(&mut book, r, 3, actual, st.money);
        set_fx(&mut book, r, 4, &format!("=IF(C{rn}=0,0,D{rn}/C{rn})"), st.pct);
        set_num(&mut book, r, 5, prev, st.money);
        set_fx(&mut book, r, 6, &format!("=IF(F{rn}=0,0,(D{rn}-F{rn})/F{rn})"), st.pct);
        set_fx(&mut book, r, 7, &format!("=IF(E{rn}>=1,\"已达标\",\"待冲刺\")"), st.text_center);
    }
    let tot = 6u32;
    set_txt(&mut book, tot, 0, "合计", st.total_label);
    set_txt(&mut book, tot, 1, "", st.total_label);
    set_fx(&mut book, tot, 2, "=SUM(C3:C6)", st.total_money);
    set_fx(&mut book, tot, 3, "=SUM(D3:D6)", st.total_money);
    set_fx(&mut book, tot, 4, "=IF(C7=0,0,D7/C7)", st.total_pct);
    set_fx(&mut book, tot, 5, "=SUM(F3:F6)", st.total_money);
    set_fx(&mut book, tot, 6, "=IF(F7=0,0,(D7-F7)/F7)", st.total_pct);
    set_fx(&mut book, tot, 7, "=IF(E7>=1,\"整体达标\",\"继续推进\")", st.total_label);
    finish_template(&mut book, &[82.0, 78.0, 112.0, 112.0, 82.0, 112.0, 86.0, 88.0]);
    book
}

/// 3. 月度收支预算表（预算与实际对比、差额、执行率及超支提醒）
fn monthly_budget() -> Workbook {
    let mut book = Workbook::new_blank();
    book.sheets[0].name = "月度收支预算".into();
    let st = make_styles(&mut book);
    book.sheets[0].merges.push((0, 0, 0, 6));
    set_txt(&mut book, 0, 0, "月度收支预算表（单位：元）", st.title);
    for (c, h) in ["分类", "项目名称", "预算金额", "实际金额", "预算差额", "执行率", "状态"].iter().enumerate() {
        set_txt(&mut book, 1, c as u32, h, st.header);
    }
    let rows = [
        ("办公采购", "办公设备与日常耗材", 18_000.0, 15_420.0),
        ("市场推广", "线上渠道与活动投放", 65_000.0, 68_500.0),
        ("差旅交通", "客户拜访与出差补贴", 24_000.0, 19_800.0),
        ("团队建设", "部门培训与团建活动", 12_000.0, 10_600.0),
        ("云与软件", "云主机与办公软件订阅", 28_000.0, 27_200.0),
    ];
    for (i, &(cat, item, budget, actual)) in rows.iter().enumerate() {
        let r = 2 + i as u32;
        let rn = r + 1;
        set_txt(&mut book, r, 0, cat, st.text_center);
        set_txt(&mut book, r, 1, item, st.text);
        set_num(&mut book, r, 2, budget, st.money);
        set_num(&mut book, r, 3, actual, st.money);
        set_fx(&mut book, r, 4, &format!("=C{rn}-D{rn}"), st.money);
        set_fx(&mut book, r, 5, &format!("=IF(C{rn}=0,0,D{rn}/C{rn})"), st.pct);
        set_fx(&mut book, r, 6, &format!("=IF(D{rn}>C{rn},\"超预算\",\"正常\")"), st.text_center);
    }
    let tot = 7u32;
    set_txt(&mut book, tot, 0, "合计", st.total_label);
    set_txt(&mut book, tot, 1, "", st.total_label);
    set_fx(&mut book, tot, 2, "=SUM(C3:C7)", st.total_money);
    set_fx(&mut book, tot, 3, "=SUM(D3:D7)", st.total_money);
    set_fx(&mut book, tot, 4, "=C8-D8", st.total_money);
    set_fx(&mut book, tot, 5, "=IF(C8=0,0,D8/C8)", st.total_pct);
    set_fx(&mut book, tot, 6, "=IF(D8>C8,\"整体超支\",\"预算可控\")", st.total_label);
    finish_template(&mut book, &[88.0, 172.0, 112.0, 112.0, 108.0, 82.0, 88.0]);
    book
}

/// 4. 费用报销单（明细含税价 + 税额计算 + 大写金额 NUMBERSTRING）
fn expense_claim() -> Workbook {
    let mut book = Workbook::new_blank();
    book.sheets[0].name = "费用报销单".into();
    let st = make_styles(&mut book);
    book.sheets[0].merges.push((0, 0, 0, 7));
    set_txt(&mut book, 0, 0, "费用报销单", st.title);
    for (c, h) in ["序号", "费用日期", "费用类别", "事由摘要", "不含税金额", "税率", "税额", "价税合计"].iter().enumerate() {
        set_txt(&mut book, 1, c as u32, h, st.header);
    }
    let rows = [
        (1, "2026-11-10", "差旅费", "上海客户拜访高铁往返", 1106.0, 0.09),
        (2, "2026-11-11", "住宿费", "出差酒店住宿 2 晚", 849.06, 0.06),
        (3, "2026-11-12", "业务招待费", "客户商务工作餐", 620.0, 0.06),
        (4, "2026-11-15", "办公费", "会议打印与办公耗材", 285.0, 0.13),
    ];
    for (i, &(idx, dt, cat, desc, amt, rate)) in rows.iter().enumerate() {
        let r = 2 + i as u32;
        let rn = r + 1;
        set_num(&mut book, r, 0, idx as f64, st.text_center);
        set_txt(&mut book, r, 1, dt, st.text_center);
        set_txt(&mut book, r, 2, cat, st.text_center);
        set_txt(&mut book, r, 3, desc, st.text);
        set_num(&mut book, r, 4, amt, st.money);
        set_num(&mut book, r, 5, rate, st.pct);
        set_fx(&mut book, r, 6, &format!("=ROUND(E{rn}*F{rn},2)"), st.money);
        set_fx(&mut book, r, 7, &format!("=E{rn}+G{rn}"), st.money);
    }
    set_txt(&mut book, 6, 0, "合计", st.total_label);
    book.sheets[0].merges.push((6, 1, 6, 3));
    // Split one rounded total into yuan, jiao and fen. Keep B7 live with
    // ordinary worksheet functions understood by both spreadsheet hosts.
    let cents = "ROUND(ABS(H7)*100,0)";
    let yuan = format!("INT({cents}/100)");
    let jiao = format!("MOD(INT({cents}/10),10)");
    let fen = format!("MOD({cents},10)");
    let upper = format!(
        r#"="人民币大写："&IF(ROUND(H7,2)<0,"负","")&IF({yuan}>0,NUMBERSTRING({yuan},2)&"元",IF({cents}=0,"零元",""))&IF({jiao}>0,NUMBERSTRING({jiao},2)&"角",IF(AND({yuan}>0,{fen}>0),"零",""))&IF({fen}=0,"整",NUMBERSTRING({fen},2)&"分")"#
    );
    set_fx(&mut book, 6, 1, &upper, st.total_label);
    set_fx(&mut book, 6, 4, "=SUM(E3:E6)", st.total_money);
    set_txt(&mut book, 6, 5, "", st.total_label);
    set_fx(&mut book, 6, 6, "=SUM(G3:G6)", st.total_money);
    set_fx(&mut book, 6, 7, "=SUM(H3:H6)", st.total_money);
    finish_template(&mut book, &[52.0, 96.0, 92.0, 185.0, 108.0, 68.0, 96.0, 112.0]);
    book
}

/// 5. 库存进销存台账（期初/入库/出库自动结存、库存金额与低库存预警）
fn inventory_ledger() -> Workbook {
    let mut book = Workbook::new_blank();
    book.sheets[0].name = "库存进销存".into();
    let st = make_styles(&mut book);
    book.sheets[0].merges.push((0, 0, 0, 9));
    set_txt(&mut book, 0, 0, "库存进销存台账", st.title);
    for (c, h) in [
        "货品编码", "货品名称", "规格型号", "期初库存", "本期入库",
        "本期出库", "结存数量", "单价", "库存金额", "库存状态",
    ]
    .iter()
    .enumerate()
    {
        set_txt(&mut book, 1, c as u32, h, st.header);
    }
    let rows = [
        ("SKU-001", "无线键鼠套装", "标准静音版", 48.0, 30.0, 26.0, 169.0),
        ("SKU-002", "27 寸护眼显示器", "4K IPS", 22.0, 10.0, 18.0, 1499.0),
        ("SKU-003", "会议白板笔套装", "12 支装", 65.0, 40.0, 32.0, 28.5),
        ("SKU-004", "便携多口扩展坞", "Type-C 8 合 1", 30.0, 15.0, 29.0, 199.0),
    ];
    for (i, &(sku, name, spec, open, inc, out, price)) in rows.iter().enumerate() {
        let r = 2 + i as u32;
        let rn = r + 1;
        set_txt(&mut book, r, 0, sku, st.text_center);
        set_txt(&mut book, r, 1, name, st.text);
        set_txt(&mut book, r, 2, spec, st.text_center);
        set_num(&mut book, r, 3, open, st.int_num);
        set_num(&mut book, r, 4, inc, st.int_num);
        set_num(&mut book, r, 5, out, st.int_num);
        set_fx(&mut book, r, 6, &format!("=D{rn}+E{rn}-F{rn}"), st.int_num);
        set_num(&mut book, r, 7, price, st.money);
        set_fx(&mut book, r, 8, &format!("=ROUND(G{rn}*H{rn},2)"), st.money);
        set_fx(&mut book, r, 9, &format!("=IF(G{rn}<20,\"需补货\",\"充足\")"), st.text_center);
    }
    let tot = 6u32;
    set_txt(&mut book, tot, 0, "合计", st.total_label);
    set_txt(&mut book, tot, 1, "", st.total_label);
    set_txt(&mut book, tot, 2, "", st.total_label);
    for (c, col) in [(3, "D"), (4, "E"), (5, "F"), (6, "G")] {
        set_fx(&mut book, tot, c, &format!("=SUM({col}3:{col}6)"), st.total_int);
    }
    set_txt(&mut book, tot, 7, "", st.total_label);
    set_fx(&mut book, tot, 8, "=SUM(I3:I6)", st.total_money);
    set_fx(&mut book, tot, 9, "=COUNTIF(J3:J6,\"需补货\")&\" 项需补货\"", st.total_label);
    finish_template(&mut book, &[84.0, 146.0, 108.0, 78.0, 78.0, 78.0, 78.0, 88.0, 112.0, 88.0]);
    book
}

/// 6. 员工考勤统计表（出勤天数、出勤率与全勤状态自动统计）
fn attendance_sheet() -> Workbook {
    let mut book = Workbook::new_blank();
    book.sheets[0].name = "员工考勤统计".into();
    let st = make_styles(&mut book);
    book.sheets[0].merges.push((0, 0, 0, 8));
    set_txt(&mut book, 0, 0, "月度员工考勤统计表", st.title);
    for (c, h) in [
        "工号", "姓名", "部门", "应出勤(天)", "实出勤(天)",
        "请假(天)", "加班(小时)", "出勤率", "考勤状态",
    ]
    .iter()
    .enumerate()
    {
        set_txt(&mut book, 1, c as u32, h, st.header);
    }
    let rows = [
        ("E001", "张敏", "产品部", 22.0, 0.0, 6.0),
        ("E002", "李强", "研发部", 22.0, 1.0, 12.0),
        ("E003", "王芳", "市场部", 22.0, 0.0, 4.0),
        ("E004", "陈浩", "运营部", 22.0, 2.0, 3.0),
    ];
    for (i, &(id, name, dept, sched, leave, ot)) in rows.iter().enumerate() {
        let r = 2 + i as u32;
        let rn = r + 1;
        // 没填员工或没有应出勤天数的行不算出勤，也不能算全勤。
        let unused = format!("OR($A{rn}&$B{rn}=\"\",D{rn}=\"\",D{rn}<=0)");
        set_txt(&mut book, r, 0, id, st.text_center);
        set_txt(&mut book, r, 1, name, st.text_center);
        set_txt(&mut book, r, 2, dept, st.text_center);
        set_num(&mut book, r, 3, sched, st.int_num);
        set_fx(&mut book, r, 4, &format!("=IF({unused},\"\",MAX(0,D{rn}-F{rn}))"), st.int_num);
        set_num(&mut book, r, 5, leave, st.int_num);
        set_num(&mut book, r, 6, ot, st.int_num);
        set_fx(&mut book, r, 7, &format!("=IF({unused},\"\",E{rn}/D{rn})"), st.pct);
        set_fx(
            &mut book,
            r,
            8,
            &format!("=IF({unused},\"\",IF(F{rn}=0,\"全勤\",\"有请假\"))"),
            st.text_center,
        );
    }
    let tot = 6u32;
    set_txt(&mut book, tot, 0, "汇总", st.total_label);
    set_txt(&mut book, tot, 1, "", st.total_label);
    set_txt(&mut book, tot, 2, "", st.total_label);
    for (c, col) in [(3, "D"), (4, "E"), (5, "F"), (6, "G")] {
        set_fx(&mut book, tot, c, &format!("=SUM({col}3:{col}6)"), st.total_int);
    }
    set_fx(&mut book, tot, 7, "=IF(COUNT(H3:H6)=0,\"\",AVERAGE(H3:H6))", st.total_pct);
    set_fx(&mut book, tot, 8, "=\"全勤 \"&COUNTIF(I3:I6,\"全勤\")&\" 人\"", st.total_label);
    finish_template(&mut book, &[68.0, 74.0, 82.0, 88.0, 88.0, 78.0, 88.0, 82.0, 88.0]);
    book
}

// ---------------------------------------------------------------- 缩略图数据

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Preview {
    pub cells: Vec<Vec<PreviewCell>>,
    pub total_row: Vec<PreviewCell>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PreviewCell {
    pub text: String,
    pub fill: Option<[u8; 3]>,
    pub bold: bool,
    pub halign: u8,
    pub is_numeric: bool,
}

fn preview_columns_for(idx: usize) -> ([u32; 4], u32) {
    // Pick the 4 most informative columns (label + key financial/metric figures) plus the real summary row.
    match idx {
        1 => ([1, 2, 6, 7], 7), // 项目进度计划表：任务名称、负责人、完成进度、状态
        2 => ([0, 2, 3, 4], 6), // 销售业绩统计表：区域、目标业绩、实际完成、达成率
        3 => ([0, 2, 3, 5], 7), // 月度收支预算表：分类、预算金额、实际金额、执行率
        4 => ([2, 4, 6, 7], 6), // 费用报销单：费用类别、不含税金额、税额、价税合计
        5 => ([1, 6, 8, 9], 6), // 库存进销存台账：货品名称、结存数量、库存金额、库存状态
        6 => ([1, 3, 4, 7], 6), // 员工考勤统计表：姓名、应出勤、实出勤、出勤率
        _ => ([0, 1, 2, 3], 0),
    }
}

fn sample_preview_cell(wb: &Workbook, r: u32, c: u32) -> PreviewCell {
    preview_cell(wb, 0, r, c)
}

pub(crate) fn preview_cell(wb: &Workbook, sheet: usize, r: u32, c: u32) -> PreviewCell {
    let sh = &wb.sheets[sheet];
    let text = sheetcore::style::format_cell_display(sh, &wb.styles, wb.date_system, r, c);
    let st = wb.styles.get(sh.style_of(r, c));
    let is_numeric = matches!(sh.value(r, c), Value::Number(_))
        || crate::system_fonts::is_tabular_numeric_display(&text);
    PreviewCell {
        text,
        fill: st.fill,
        bold: st.bold,
        halign: st.halign,
        is_numeric,
    }
}

pub fn previews() -> &'static [Preview] {
    static CACHE: OnceLock<Vec<Preview>> = OnceLock::new();
    CACHE.get_or_init(|| {
        (0..ALL.len())
            .map(|i| {
                let wb = build(i);
                if i == 0 {
                    let empty_row = || {
                        (0..4)
                            .map(|_| PreviewCell {
                                text: String::new(),
                                fill: None,
                                bold: false,
                                halign: 0,
                                is_numeric: false,
                            })
                            .collect::<Vec<_>>()
                    };
                    return Preview {
                        cells: vec![empty_row(), empty_row(), empty_row()],
                        total_row: Vec::new(),
                    };
                }
                let (cols, total_r) = preview_columns_for(i);
                // Row 1 = table header, Rows 2..4 = first two real data rows, plus real summary row.
                let mut rows = Vec::with_capacity(3);
                for r in [1u32, 2, 3] {
                    rows.push(cols.iter().map(|&c| sample_preview_cell(&wb, r, c)).collect());
                }
                let mut total_row: Vec<PreviewCell> = cols
                    .iter()
                    .map(|&c| sample_preview_cell(&wb, total_r, c))
                    .collect();
                // Ensure the first column of the total row shows the summary label (e.g. 合计 / 汇总)
                // when col 0 was omitted from the 4-column preview slice.
                if let Some(first) = total_row.first_mut() {
                    if first.text.trim().is_empty() {
                        first.text = sample_preview_cell(&wb, total_r, 0).text;
                    }
                }
                Preview {
                    cells: rows,
                    total_row,
                }
            })
            .collect()
    })
}

#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::Value;

    #[test]
    fn every_template_builds_and_recalcs() {
        assert_eq!(ALL.len(), 7, "应包含空白工作簿 + 6 套通用办公模板");
        assert!(build(0).sheets[0].is_empty(), "索引 0 必须保持为空白工作簿");
        for (i, t) in ALL.iter().enumerate() {
            let wb = build(i);
            assert!(!wb.sheets.is_empty(), "{} 没有工作表", t.name);
            assert!(!wb.sheets[0].name.is_empty());
            let mut formula_count = 0usize;
            for (si, sheet) in wb.sheets.iter().enumerate() {
                for (cr, cell) in sheet.iter() {
                    if cell.formula.is_some() {
                        formula_count += 1;
                    }
                    assert!(
                        !matches!(cell.value, Value::Error(_)),
                        "{} 表{} ({},{}) 出现公式错误 {:?}",
                        t.name,
                        si,
                        cr.row,
                        cr.col,
                        cell.value
                    );
                }
            }
            if i > 0 {
                assert!(formula_count >= 4, "内置模板 {} 必须内置真实可重算公式", t.name);
            }
        }
        let fallback = build(99);
        assert_eq!(fallback.sheets.len(), 1);
        assert!(fallback.sheets[0].is_empty());
    }

    #[test]
    fn financial_showcase_indices_and_previews_expose_formatted_numeric_totals() {
        let mut covered: Vec<usize> = FINANCIAL_SHOWCASE_INDICES
            .iter()
            .chain(GENERAL_TEMPLATE_INDICES.iter())
            .copied()
            .collect();
        covered.sort_unstable();
        covered.dedup();
        assert_eq!(covered, (0..ALL.len()).collect::<Vec<_>>());

        let prevs = previews();
        assert_eq!(prevs.len(), ALL.len());
        for &idx in &FINANCIAL_SHOWCASE_INDICES {
            let tpl = &ALL[idx];
            assert_eq!(tpl.category(), TemplateCategory::Finance);
            assert!(!tpl.subtitle().is_empty());
            let pv = &prevs[idx];
            assert_eq!(pv.cells.len(), 3);
            assert_eq!(pv.total_row.len(), 4);
            let has_tabular_total = pv
                .total_row
                .iter()
                .any(|c| c.is_numeric && crate::system_fonts::is_tabular_numeric_display(&c.text));
            assert!(
                has_tabular_total,
                "financial template {} preview total_row must include formatted tabular figure",
                tpl.name
            );
        }
    }
}
