//! Build workbook specifications only. The sandbox bridge owns authorization,
//! creation, and file receipts. All source text is written as literal strings.
use super::{ResultGroup, Totals};
use crate::ai_sandbox::io_helpers::MAX_XLSX_EXPORT_CELLS;
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn label(status: &str) -> &'static str {
    match status {
        "matched" => "已核平",
        "partial" => "部分核销",
        "unpaid" => "未支付",
        "overpaid" => "超额支付",
        "right_only" => "未匹配流水",
        "currency_mismatch" => "币种不一致",
        "invalid_currency" => "币种无效或同编号存在未知币种",
        "invalid_amount" => "金额缺失或无效",
        "invalid_key" => "编号缺失或无效",
        "invalid_party" => "往来方缺失或无效",
        "party_mismatch" => "往来方不一致",
        "mixed_sign" => "正负方向混杂",
        "ambiguous_group" => "重复编号或分组关系不明确",
        _ => "待确认",
    }
}

fn literal(value: &Value) -> Result<Value, String> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let s = if let Some(s) = value.as_str() {
        s.to_owned()
    } else {
        value.to_string()
    };
    if s.encode_utf16().count() > 32767
        || s.chars()
            .any(|c| c < ' ' && !matches!(c, '\t' | '\r' | '\n'))
    {
        return Err("来源文字超出 Excel 单元格限制，请先核对原始编号和往来方".into());
    }
    Ok(Value::String(s))
}

// Excel retains 15 significant digits. Larger values are exact decimal text.
fn money(cents: i128) -> Value {
    if cents.abs() <= 999_999_999_999_999 {
        json!({"value":cents as f64/100.0,"format":"#,##0.00;[Red](#,##0.00);0.00"})
    } else {
        let mag = cents.unsigned_abs();
        json!(format!(
            "{}{}.{:02}",
            if cents < 0 { "-" } else { "" },
            mag / 100,
            mag % 100
        ))
    }
}

fn heading(fields: &[&str]) -> Value {
    Value::Array(
        fields
            .iter()
            .map(|s| json!({"value":s, "bold":true, "fill_hex":"#22445A","font_hex":"#FFFFFF"}))
            .collect(),
    )
}

struct Page {
    name: &'static str,
    rows: Vec<Value>,
    widths: Vec<u32>,
}
impl Page {
    fn new(name: &'static str, fields: &[&str], widths: &[u32]) -> Self {
        Self {
            name,
            rows: vec![heading(fields)],
            widths: widths.to_vec(),
        }
    }
    fn spec(self) -> Value {
        let widths: BTreeMap<String, u32> = self
            .widths
            .into_iter()
            .enumerate()
            .map(|(i, v)| ((i + 1).to_string(), v))
            .collect();
        let mut spec = json!({"name":self.name,"col_widths":widths,"row_heights":{"1":28}});
        spec["rows"] = Value::Array(self.rows);
        spec
    }
}

pub(super) struct Report {
    payable: bool,
    due: Page,
    differences: Page,
    unmatched: Page,
    issues: Page,
    details: Page,
    cells: usize,
}

impl Report {
    pub(super) fn new(payable: bool) -> Self {
        let due = Page::new(
            if payable { "未付清" } else { "未收齐" },
            &[
                "组号",
                "业务编号",
                "往来方",
                "币种",
                if payable {
                    "应付绝对额"
                } else {
                    "应收绝对额"
                },
                "已核销绝对额",
                if payable {
                    "待付绝对额"
                } else {
                    "待收绝对额"
                },
                "状态",
            ],
            &[76, 170, 180, 110, 150, 150, 150, 120],
        );
        let differences = Page::new(
            "金额差异",
            &[
                "组号",
                "业务编号",
                "往来方",
                "币种",
                "左侧净额",
                "右侧净额",
                "差额（左减右）",
                "状态",
            ],
            &[76, 170, 180, 110, 150, 150, 160, 120],
        );
        let unmatched = Page::new(
            "未匹配",
            &[
                "组号",
                "业务编号",
                "往来方",
                "币种",
                "左侧笔数",
                "右侧笔数",
                "原因",
            ],
            &[76, 170, 180, 110, 110, 110, 255],
        );
        let issues = Page::new(
            "异常清单",
            &[
                "组号",
                "业务编号",
                "往来方",
                "币种",
                "左侧笔数",
                "右侧笔数",
                "问题",
                "处置建议",
            ],
            &[76, 170, 180, 110, 110, 110, 255, 310],
        );
        let details = Page::new(
            "核销明细",
            &[
                "组号",
                "方向",
                "来源序号",
                "原始行号",
                "业务编号",
                "往来方",
                "币种",
                "原始金额",
                "组状态",
            ],
            &[76, 90, 105, 105, 170, 180, 110, 155, 255],
        );
        Self {
            payable,
            due,
            differences,
            unmatched,
            issues,
            details,
            cells: 0,
        }
    }

    pub(super) fn add(&mut self, item: &ResultGroup<'_, '_>) -> Result<(), String> {
        let g = item.group;
        let id = item.id;
        let status = item.status;
        let desc = label(status);
        let code = item.code.unwrap_or("待核实");
        let code = if code == "unspecified" {
            "未声明"
        } else {
            code
        };
        let [left, right] = g.net;
        let [l, r] = g.counts;
        let due = matches!(status, "partial" | "unpaid");
        let diff = matches!(status, "partial" | "overpaid" | "unpaid") && r > 0;
        let missing = l == 0 || r == 0 || status == "ambiguous_group";
        self.cells += 9 * g.lines.len()
            + 8 * (due as usize + diff as usize + usize::from(status != "matched"))
            + 7 * usize::from(missing);
        if self.cells > MAX_XLSX_EXPORT_CELLS {
            return Err("完整核销报告超过导出单元格上限，请按独立业务键分区导出".into());
        }
        for line in &g.lines {
            let e = &line.entry;
            let amount = match line.amount {
                Some(n) => money(i128::from(n)),
                None => literal(e.amount)?,
            };
            let party = e.party.map(literal).transpose()?;
            let raw_currency = e.currency.map(literal).transpose()?;
            self.details.rows.push(json!([
                id,
                if line.side == 0 { "左侧" } else { "右侧" },
                e.source,
                e.row,
                literal(e.key)?,
                party,
                raw_currency,
                amount,
                desc
            ]));
        }
        if status == "matched" {
            return Ok(());
        }
        let key = literal(g.lines[0].entry.key)?;
        let party = if g.party_mismatch || g.bad_party {
            "见核销明细"
        } else {
            g.party.as_deref().unwrap_or("")
        };
        if due {
            self.due.rows.push(json!([
                id,
                key,
                party,
                code,
                money(left.abs()),
                money(right.abs()),
                money(left.abs() - right.abs()),
                desc
            ]));
        }
        if diff {
            self.differences.rows.push(json!([
                id,
                key,
                party,
                code,
                money(left),
                money(right),
                money(left - right),
                desc
            ]));
        }
        if missing {
            self.unmatched
                .rows
                .push(json!([id, key, party, code, l, r, desc]));
        }
        let action = match status {
            "partial" | "unpaid" if self.payable => "按原始编号和往来方确认待付余额",
            "partial" | "unpaid" => "按原始编号和往来方确认待收余额",
            "overpaid" => "核实超付金额及归属",
            "right_only" => "核查流水对应的原始单据",
            "ambiguous_group" => "补充分组凭据，不自动分摊",
            _ => "按组号回查核销明细，核实后重新核对",
        };
        self.issues
            .rows
            .push(json!([id, key, party, code, l, r, desc, action]));
        Ok(())
    }

    pub(super) fn finish(
        self,
        summary: &Value,
        totals: &BTreeMap<&str, Totals>,
    ) -> Result<Vec<Value>, String> {
        let mut cover = Page::new(
            "核销汇总",
            &[
                "核销方式",
                "左侧明细数",
                "右侧明细数",
                "分组数",
                "已核平组",
                "异常组",
                "受阻组",
                "金额合计完整",
            ],
            &[165, 145, 145, 145, 145, 145, 145, 145, 145, 145],
        );
        let mode = match summary["mode"].as_str() {
            Some("one_to_many") => "一对多",
            Some("many_to_one") => "多对一",
            Some("auto") => "按组判断单边多笔",
            _ => "严格一对一",
        };
        cover.rows.push(json!([
            mode,
            summary["left_rows"],
            summary["right_rows"],
            summary["group_count"],
            summary["matched_groups"],
            summary["issue_count"],
            summary["blocked_groups"],
            if summary["totals_complete"] == true {
                "是"
            } else {
                "否，存在无效金额或币种"
            }
        ]));
        cover.rows.push(heading(&[
            "币种",
            "左侧净额",
            "右侧净额",
            "差额（左减右）",
            "已核销",
            self.due.name,
            "超额支付",
            "未分配流水",
            "左侧待核",
            "右侧待核",
        ]));
        for (&code, t) in totals {
            cover.rows.push(json!([
                if code == "unspecified" {
                    "未声明"
                } else {
                    code
                },
                money(t.net[0]),
                money(t.net[1]),
                money(t.net[0] - t.net[1]),
                money(t.applied),
                money(t.outstanding),
                money(t.overpaid),
                money(t.unallocated),
                money(t.held[0]),
                money(t.held[1])
            ]));
        }
        for note in [
            "金额按各币种主单位显示，保留两位小数。超出 Excel 有效精度的金额以文本保留。",
            "净额仅统计有效金额和币种。已核销、未收齐、超额、未分配及待核均为绝对金额。未声明币种按同币种假设。",
            "组号贯穿各表。受阻组不核销，待核仅计可识别的金额。合并付款未按单据擅自分摊。",
            "明细来源序号对应来源清单。仅核对明细，不验证原表合计。未收齐、金额差异、未匹配可能包含相同组。",
        ] {
            cover
                .rows
                .push(json!([note.replace("未收齐", self.due.name)]));
        }
        let pages = [
            cover,
            self.due,
            self.differences,
            self.unmatched,
            self.issues,
            self.details,
        ];
        let cells: usize = pages
            .iter()
            .flat_map(|p| &p.rows)
            .map(|r| r.as_array().unwrap().len())
            .sum();
        if cells > MAX_XLSX_EXPORT_CELLS {
            return Err("完整核销报告超过导出单元格上限，请按独立业务键分区导出".into());
        }
        Ok(pages.into_iter().map(Page::spec).collect())
    }
}
