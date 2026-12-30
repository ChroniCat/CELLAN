//! Financial column selection. Keep directional and tax qualifiers even when
//! an explicit column is supplied. A column index cannot authorize netting.
use super::super::{Table, check_amount_unit, layout, reconcile};
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    DueIn,
    DueOut,
    Received,
    Paid,
    General,
    Explicit,
}
impl Role {
    fn label(self) -> &'static str {
        match self {
            Self::DueIn => "应收",
            Self::DueOut => "应付",
            Self::Received => "实收",
            Self::Paid => "实付",
            Self::General => "通用金额",
            Self::Explicit => "指定金额",
        }
    }

    fn suitable(self, right: bool) -> bool {
        match self {
            Self::DueIn | Self::DueOut => !right,
            Self::Received | Self::Paid => right,
            Self::General | Self::Explicit => true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    In,
    Out,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tax {
    Inclusive,
    Exclusive,
    Unmarked,
}

#[derive(Default)]
pub(in crate::ai_agent::business) struct Basis {
    flow: Option<Flow>,
    tax: Option<Tax>,
}

fn adjustment(s: &str) -> bool {
    [
        "退款",
        "退货",
        "退回款",
        "红冲",
        "冲销",
        "冲红",
        "冲正",
        "红字",
        "冲回",
        "冲减",
        "退付款",
        "退费",
        "refund",
        "reversal",
    ]
    .iter()
    .any(|v| s.contains(v))
}

/// 说明、原因、日期一类的列只描述退款，列里的数字不是金额。
fn adjustment_amount(name: &str) -> bool {
    if !adjustment(name) {
        return false;
    }
    let bare = without_yuan(name);
    let written_in_yuan = bare != name;
    let bare = match bare.rsplit_once(['(', '[', '/', '-', '_']) {
        Some((head, code))
            if reconcile::currency(&json!(code.trim_end_matches([')', ']']))).is_some() =>
        {
            head.to_owned()
        }
        _ => bare,
    };
    if written_in_yuan
        || bare.ends_with('额')
        || bare.contains("金额")
        || ["合计", "总计"].iter().any(|end| bare.ends_with(end))
        || matches!(bare.as_str(), "退款" | "冲销" | "红冲" | "冲正" | "退费")
    {
        return true;
    }
    let words: String = bare.chars().filter(char::is_ascii_alphanumeric).collect();
    let currency = words.get(words.len().saturating_sub(3)..).unwrap_or_default();
    let words = if reconcile::currency(&json!(currency)).is_some() {
        &words[..words.len() - currency.len()]
    } else {
        words.as_str()
    };
    matches!(
        words,
        "refund" | "refunds" | "refunded" | "reversal" | "reversals"
    ) || ["amount", "amt", "total", "value", "sum"]
        .iter()
        .any(|word| words.contains(word))
        && !["note", "reason", "date", "remark", "memo", "comment", "status", "type"]
            .iter()
            .any(|word| words.contains(word))
}

/// 去掉表头里写明的「元」。元就是默认单位，写与不写含义相同。
fn without_yuan(name: &str) -> String {
    let mut name = name.to_owned();
    for (open, close) in [("(", ")"), ("[", "]"), ("{", "}"), ("【", "】")] {
        for unit in ["元", "单位:元", "单位元"] {
            name = name.replace(&format!("{open}{unit}{close}"), "");
        }
    }
    for end in ["/元", "-元", ":元", "_元"] {
        if let Some(rest) = name.strip_suffix(end) {
            return rest.to_owned();
        }
    }
    name
}

// A refund can have a positive amount in the statement. Do not infer its
// direction from the sign, or certify the gross column while ignoring it.
fn check_adjustments(table: &Table, mut flow: Option<Flow>) -> Result<Option<Flow>, String> {
    for (c, field) in table.layout.fields.iter().enumerate() {
        let name = layout::canonical(field);
        let leaf = name.rsplit('/').next().unwrap_or_default();
        let kind = matches!(
            leaf,
            "业务类型"
                | "交易类型"
                | "交易类别"
                | "收支类型"
                | "款项类型"
                | "单据类型"
                | "业务性质"
                | "交易性质"
                | "交易种类"
                | "收支方向"
                | "交易方向"
                | "流水类型"
                | "transactiontype"
        );
        let flag = matches!(
            leaf,
            "是否退款"
                | "是否冲销"
                | "是否冲正"
                | "是否红冲"
                | "退款标志"
                | "冲销标志"
                | "红字标志"
        );
        let separate = adjustment_amount(&name);
        if !kind && !separate && !flag {
            continue;
        }
        if table.cached.iter().any(|v| {
            v[1] == c
                && v[0]
                    .as_u64()
                    .is_some_and(|r| table.details.binary_search(&(r as usize)).is_ok())
        }) {
            return Err(format!(
                "第 {} 列退款或冲销依据含公式缓存，请先核实并提供已重算的值",
                table.first + c
            ));
        }
        for &r in &table.details {
            let v = &table.rows[r][c];
            // 「付 款」「退　款」里的空白和全角字母不改变含义。
            let raw = layout::normalize(v.as_str().unwrap_or_default());
            if v.is_null() || (v.is_string() && raw.is_empty()) {
                continue;
            }
            let problem = if kind {
                let direction = match raw.as_str() {
                    "收款" | "回款" | "收入" | "到账" | "入账收款" | "收" => {
                        Some(Flow::In)
                    }
                    "付款" | "支付" | "支出" | "转出" | "付" => Some(Flow::Out),
                    _ => None,
                };
                if flow.is_some() && direction.is_some() && flow != direction {
                    return Err(format!(
                        "原表第 {} 行第 {} 列收付方向口径冲突，请将收款和付款分开核对",
                        table.start + r,
                        table.first + c
                    ));
                }
                flow = flow.or(direction);
                adjustment(&raw)
            } else if flag {
                v != false
                    && !matches!(raw.as_str(), "否" | "无" | "false" | "no" | "n")
                    && reconcile::cents(v) != Some(0)
            } else {
                reconcile::cents(v) != Some(0)
            };
            if problem {
                return Err(format!(
                    "原表第 {} 行第 {} 列含退款、冲销或未确认的调整，请核实原单和方向并分开处理，不能直接抵扣",
                    table.start + r,
                    table.first + c
                ));
            }
        }
    }
    Ok(flow)
}

struct Meaning {
    role: Role,
    tax: Tax,
}

fn classify(field: &str) -> Result<Meaning, String> {
    let normalized = layout::canonical(field);
    if adjustment(&normalized) {
        return Err("退款或冲销列不能用作普通核销金额，请核实原单、方向并单独处理".into());
    }
    let mut name = without_yuan(&normalized).replace('/', "");
    let mut tax = Tax::Unmarked;
    // Longer labels must be consumed first, in particular 不含税/含税.
    for (tag, basis) in [
        ("不含税", Tax::Exclusive),
        ("未含税", Tax::Exclusive),
        ("未税", Tax::Exclusive),
        ("除税", Tax::Exclusive),
        ("含税", Tax::Inclusive),
        ("价税合计", Tax::Inclusive),
    ] {
        if name.contains(tag) {
            if !matches!(tax, Tax::Unmarked) && tax != basis {
                return Err("同一字段混有含税和未税口径，请拆分并明确指定 amount_col".into());
            }
            tax = basis;
            name = name.replace(tag, "");
        }
    }
    let name = name.replace("()", "");
    let role = match name.as_str() {
        "金额" | "交易金额" | "订单金额" | "amount" => Role::General,
        "" if normalized.contains("价税合计") => Role::General,
        "应收" | "应收款" | "应收金额" | "应收款金额" | "本期应收金额" | "应收账款金额"
        | "应收合计" => Role::DueIn,
        "应付" | "应付款" | "应付金额" | "应付款金额" | "本期应付金额" | "应付账款金额"
        | "应付合计" => Role::DueOut,
        "实收" | "实收款" | "实收金额" | "实收款金额" | "实际收款金额" | "实际收款"
        | "收款金额" | "回款金额" | "到账金额" | "实收合计" | "本期回款金额" => {
            Role::Received
        }
        "实付" | "实付款" | "实付金额" | "实付款金额" | "实际付款金额" | "实际付款"
        | "付款金额" | "支付金额" | "实际支付金额" | "实付合计" | "本期付款金额" => {
            Role::Paid
        }
        _ if name.starts_with("是否")
            || name.ends_with("税额")
            || name.ends_with("税率")
            || name.ends_with("单价")
            || name.ends_with("余额")
            || name.ends_with("数量")
            || name.ends_with("编号") =>
        {
            return Err(
                "所选列是税额、税率、单价、余额、数量或编号等非核销字段，请核实 amount_col".into(),
            );
        }
        _ if [
            "应收", "应付", "实收", "实付", "回款", "收款", "付款", "支付",
        ]
        .iter()
        .any(|tag| name.contains(tag)) =>
        {
            return Err("金额列含未确认的收付口径，请先核实字段含义，不能按普通金额核销".into());
        }
        _ => Role::Explicit,
    };
    Ok(Meaning { role, tax })
}

impl Basis {
    pub(super) fn flow(&self) -> &'static str {
        match self.flow {
            Some(Flow::In) => "receivable",
            Some(Flow::Out) => "payable",
            None => "unspecified",
        }
    }

    pub(super) fn tax_basis(&self) -> &'static str {
        match self.tax {
            Some(Tax::Inclusive) => "inclusive",
            Some(Tax::Exclusive) => "exclusive",
            _ => "unspecified",
        }
    }

    pub(in crate::ai_agent::business) fn annotate(&self, report: &mut Value) {
        report["amount_flow"] = json!(self.flow());
        report["tax_basis"] = json!(self.tax_basis());
    }

    pub(super) fn select(
        &mut self,
        table: &Table,
        right: bool,
    ) -> Result<(usize, &'static str), String> {
        let col = if let Some(amount) = &table.source.amount_col {
            table.column(amount)?
        } else {
            let mut choices = Vec::new();
            for (i, name) in table.layout.fields.iter().enumerate() {
                if let Ok(m) = classify(name)
                    && m.role != Role::Explicit
                    && m.role.suitable(right)
                {
                    choices.push(i);
                }
            }
            match choices.as_slice() {
                [c] => *c,
                [] => {
                    if table.layout.fields.iter().any(|f| adjustment(f)) {
                        return Err("仅发现退款或冲销等调整字段，请核实金额口径并分开处理".into());
                    }
                    let want = if right {
                        "实收或实付"
                    } else {
                        "应收或应付"
                    };
                    return Err(format!(
                        "缺少可识别的{want}金额列，请核实方向和口径后指定 amount_col"
                    ));
                }
                _ => {
                    let cols = choices
                        .iter()
                        .take(8)
                        .map(|c| (table.first + c).to_string())
                        .collect::<Vec<_>>()
                        .join("、");
                    return Err(format!(
                        "可选金额列有 {cols}，请确认收付方向和含税口径后指定唯一 amount_col"
                    ));
                }
            }
        };
        let role = self.accept(table, col, Some(right))?;
        Ok((col, role.label()))
    }

    pub(in crate::ai_agent::business) fn check(
        &mut self,
        table: &Table,
        col: usize,
    ) -> Result<(), String> {
        self.accept(table, col, None).map(|_| ())
    }

    fn accept(&mut self, table: &Table, col: usize, right: Option<bool>) -> Result<Role, String> {
        let field = &table.layout.fields[col];
        check_amount_unit(field)?;
        let info = classify(field)?;
        if right.is_some_and(|r| !info.role.suitable(r)) {
            return Err(format!(
                "第 {} 列是{}，请核实左右来源及 amount_col，左侧用应收或应付，右侧用实收或实付",
                table.first + col,
                info.role.label()
            ));
        }
        let flow = match info.role {
            Role::DueIn | Role::Received => Some(Flow::In),
            Role::DueOut | Role::Paid => Some(Flow::Out),
            _ => None,
        };
        if self.flow.is_some() && flow.is_some() && self.flow != flow {
            return Err("收付方向口径冲突，应收对应实收，应付对应实付，请按业务方向拆分来源并复核 amount_col".into());
        }
        if self.tax.is_some_and(|old| old != info.tax) {
            return Err(
                "各来源税价口径不一致，含税、未税和未声明不能混用，请统一口径后再指定 amount_col"
                    .into(),
            );
        }
        self.flow = check_adjustments(table, self.flow.or(flow))?;
        self.tax = Some(info.tax);
        Ok(info.role)
    }
}
