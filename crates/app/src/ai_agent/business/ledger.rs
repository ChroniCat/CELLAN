//! Project heterogeneous sources onto a common ledger, retaining original coordinates.
pub(super) mod semantics;

use super::{Table, layout, settlement};
use serde_json::{Value, json};
use std::collections::BTreeSet;

struct Row {
    source: usize,
    row: usize,
    key: Value,
    amount: Value,
    currency: Option<Value>,
    party: Option<Value>,
}

impl Row {
    fn entry(&self) -> settlement::Entry<'_> {
        settlement::Entry {
            source: self.source,
            row: self.row,
            key: &self.key,
            amount: &self.amount,
            currency: self.currency.as_ref(),
            party: self.party.as_ref(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Ledger {
    sides: [Vec<Row>; 2],
    sources: Vec<Value>,
    keys: BTreeSet<String>,
    implicit_key: bool,
    party: [Option<bool>; 2],
    currency: Option<bool>,
    party_code: Option<bool>,
    amounts: semantics::Basis,
    text_bytes: usize,
    left_sources: usize,
}

fn detect(table: &Table, role: &str, explicit: Option<&Value>) -> Result<Option<usize>, String> {
    if let Some(v) = explicit {
        return table.column(v).map(Some);
    }
    let mut candidates = Vec::new();
    for (i, field) in table.layout.fields.iter().enumerate() {
        let key = layout::canonical(field);
        let matches = match role {
            "party" => matches!(
                key.as_str(),
                "客户名称"
                    | "客户"
                    | "往来单位"
                    | "往来方"
                    | "付款单位"
                    | "客户编号"
                    | "付款人"
                    | "供应商编号"
                    | "供应商名称"
                    | "供应商"
                    | "收款单位"
                    | "收款人"
            ),
            "key" => {
                matches!(
                    key.as_str(),
                    "订单编号"
                        | "凭证编号"
                        | "单据编号"
                        | "发票号码"
                        | "合同编号"
                        | "流水号"
                        | "编号"
                ) || matches!(key.as_str(), "核销号" | "匹配编号" | "结算单号")
            }
            "currency" => ["币种", "币别", "货币", "currency", "ccy"]
                .iter()
                .any(|word| key.contains(word)),
            _ => false,
        };
        if matches {
            candidates.push(i)
        }
    }
    // Prefer a name only over its own code, never over another party.
    if role == "party" && candidates.len() == 2 {
        for (code, names) in [
            ("客户编号", ["客户名称", "客户"]),
            ("供应商编号", ["供应商名称", "供应商"]),
        ] {
            let field = |i: usize| layout::canonical(&table.layout.fields[i]);
            if candidates
                .iter()
                .any(|&i| names.contains(&field(i).as_str()))
            {
                candidates.retain(|&i| field(i) != code);
            }
        }
    }
    match candidates.as_slice() {
        [] if matches!(role, "currency" | "party") => Ok(None),
        [c] if role != "currency"
            || layout::role(&table.layout.fields[*c]) == Some(role)
            || matches!(
                layout::canonical(&table.layout.fields[*c]).as_str(),
                "币别" | "ccy"
            ) =>
        {
            Ok(Some(*c))
        }
        _ => Err(format!("无法确定唯一的 {role} 字段，请明确指定 {role}_col")),
    }
}

impl Ledger {
    pub(crate) fn push(
        &mut self,
        table: Table,
        right: bool,
        party_col: Option<Value>,
    ) -> Result<(), String> {
        table.check_totals()?;
        let s = usize::from(right);
        let src = &table.source;
        if table.layout.uncertain
            && (src.header_row.is_none() || src.key_col.is_none() || src.amount_col.is_none())
        {
            return Err("表头不明确，请指定 header_row、key_col 和 amount_col".into());
        }
        let key = detect(&table, "key", src.key_col.as_ref())?.ok_or("缺少业务编号")?;
        let (amount, role) = self.amounts.select(&table, right)?;
        let currency = detect(&table, "currency", src.currency_col.as_ref())?;
        let mut party = detect(&table, "party", party_col.as_ref())?;
        if party == Some(key) && party_col.is_none() {
            party = None
        }
        if party.is_some_and(|i| i == key || i == amount || Some(i) == currency) {
            return Err("往来方与编号、金额、币种必须使用不同列".into());
        }
        if let Some(i) = party
            && party_col.is_none()
        {
            let code = matches!(
                layout::canonical(&table.layout.fields[i]).as_str(),
                "客户编号" | "供应商编号"
            );
            if self.party_code.replace(code).is_some_and(|old| old != code) {
                return Err(
                    "往来方名称和客户编号、供应商编号不能直接对应，请明确指定可比的 party_col"
                        .into(),
                );
            }
        }
        let side = table.side(key, amount, currency)?;
        if let Some(p) = party
            && table.cached.iter().any(|pos| {
                pos[1] == p
                    && pos[0]
                        .as_u64()
                        .is_some_and(|r| r as usize >= table.layout.header + table.layout.depth)
            })
        {
            return Err("附件往来方含公式缓存，请先核实并转成值".into());
        }
        self.keys
            .insert(layout::canonical(&table.layout.fields[key]));
        self.implicit_key |= src.key_col.is_none();
        if self.implicit_key && self.keys.len() > 1 {
            return Err("各来源编号口径不一致，请确认业务含义并为每份来源指定 key_col".into());
        }
        if self
            .currency
            .replace(currency.is_some())
            .is_some_and(|v| v != currency.is_some())
        {
            return Err("币种列覆盖不完整，请为全部来源指定对应币种列".into());
        }
        if self.party[s]
            .replace(party.is_some())
            .is_some_and(|v| v != party.is_some())
        {
            return Err("同一侧的往来方字段覆盖不完整，请确认各表的 party_col".into());
        }
        let source = self.sources.len() + 1;
        if !right {
            self.left_sources += 1;
        }
        let col = |i: usize| json!({"col":table.first+i,"field":table.layout.fields[i]});
        self.sources.push(json!({"source":source,"side":if right {"回款"}else{"订单"},
            "path":src.path,"range":src.range,"sheet":table.sheet,"header_row":table.start+table.layout.header,
            "header_depth":table.layout.depth,"rows":side.indices.len(),"skipped_totals":table.layout.totals.len(),
            "skipped_headers":table.layout.repeated.len(),"key":col(key),"amount":col(amount),
            "amount_role":role, "tax_basis":self.amounts.tax_basis(),
            "currency":currency.map(col),"party":party.map(col)}));
        for &i in side.indices {
            let row = &side.rows[i];
            for c in [Some(key), Some(amount), currency, party]
                .into_iter()
                .flatten()
            {
                self.text_bytes += row[c].as_str().map_or(0, str::len);
            }
            if self.text_bytes > 32 * 1024 * 1024 {
                return Err("核销关键列文本超过 32 MiB，请按完整业务组拆分".into());
            }
            self.sides[s].push(Row {
                source,
                row: table.start + i,
                key: row[key].clone(),
                amount: row[amount].clone(),
                currency: currency.map(|c| row[c].clone()),
                party: party.map(|c| row[c].clone()),
            });
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn finish(
        self,
        mode: &str,
        limit: usize,
        export: bool,
    ) -> Result<(Value, Option<Vec<Value>>), String> {
        self.finish_with_progress(mode, limit, export, || true)
    }

    pub(crate) fn finish_with_progress(
        mut self,
        mode: &str,
        limit: usize,
        export: bool,
        mut keep_going: impl FnMut() -> bool,
    ) -> Result<(Value, Option<Vec<Value>>), String> {
        let payable = self.amounts.flow() == "payable";
        if payable {
            for source in &mut self.sources {
                source["side"] = json!(if source["side"] == "订单" {
                    "应付"
                } else {
                    "付款"
                });
            }
        }
        let [left, right] = self
            .sides
            .each_ref()
            .map(|rows| rows.iter().map(Row::entry).collect());
        let (mut report, sheets) = settlement::settle_with_progress(
            left,
            right,
            mode,
            limit,
            export,
            payable,
            &mut keep_going,
        )?;
        self.amounts.annotate(&mut report);
        let fields = |v: &Value| {
            if v.is_null() {
                String::new()
            } else {
                format!("{} · {}", v["col"], v["field"].as_str().unwrap_or_default())
            }
        };
        let sheets = sheets.map(|mut specs| {
            let mut list = vec![json!([
                "来源序号",
                "类别",
                "文件或当前区域",
                "工作表",
                "表头行",
                "明细行数",
                "编号列",
                "金额列",
                "币种列",
                "往来方列",
                "排除合计行",
                "重复表头行"
            ])];
            for v in &self.sources {
                list.push(json!([
                    v["source"],
                    v["side"],
                    v["path"].as_str().or(v["range"].as_str()),
                    v["sheet"],
                    v["header_row"],
                    v["rows"],
                    fields(&v["key"]),
                    fields(&v["amount"]),
                    fields(&v["currency"]),
                    fields(&v["party"]),
                    v["skipped_totals"],
                    v["skipped_headers"]
                ]));
            }
            specs.push(json!({"name":"来源清单","rows":list,"col_widths":{"A":90,"B":85,"C":300,"D":170,"E":88,"F":93,"G":185,"H":185,"I":160,"J":170,"K":108,"L":115}}));
            specs
        });
        report["sources"] = json!(self.sources.len());
        report["left_sources"] = json!(self.left_sources);
        report["right_sources"] = json!(self.sources.len() - self.left_sources);
        report["rows"] = json!(self.sides.iter().map(Vec::len).sum::<usize>());
        report["mapped"] = json!(true);
        report["party"] = json!(self.party[0] == Some(true));
        report["party_right"] = json!(self.party[1] == Some(true));
        report["mode"] = json!(mode);
        report["currency_declared"] = json!(self.currency == Some(true));
        report["source_sample"] = json!(self.sources.iter().take(4).collect::<Vec<_>>());
        report["sources_truncated"] = json!(self.sources.len() > 4);
        Ok((report, sheets))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_agent::business::Source;

    fn sample(fields: Value, row: Value) -> Table {
        Table::new(
            Source::parse(&json!({"path":"/input/a.csv","header_row":1})).unwrap(),
            json!({"sheet":"a","rows":[fields,row]}),
        )
        .unwrap()
    }

    #[test]
    fn ledger_requires_document_keys_and_consistent_currency_and_party_roles() {
        for field in ["客户编号", "商品编号", "SKU"] {
            let mut ledger = Ledger::default();
            assert!(
                ledger
                    .push(
                        sample(json!([field, "金额"]), json!(["01", 5])),
                        false,
                        None
                    )
                    .is_err()
            );
        }
        let orders = || {
            sample(
                json!(["客户编号", "订单号", "金额", "币种"]),
                json!(["C1", "01", 5, "CNY"]),
            )
        };
        let mut ledger = Ledger::default();
        ledger.push(orders(), false, None).unwrap();
        assert!(
            ledger
                .push(
                    sample(json!(["订单号", "金额"]), json!(["01", 5])),
                    true,
                    None
                )
                .unwrap_err()
                .contains("币种")
        );
        let mut ledger = Ledger::default();
        ledger.push(orders(), false, None).unwrap();
        assert!(
            ledger
                .push(
                    sample(
                        json!(["订单号", "金额", "客户名", "币种"]),
                        json!(["01", 5, "C1", "CNY"])
                    ),
                    true,
                    None
                )
                .unwrap_err()
                .contains("客户编号")
        );
        let mut ledger = Ledger::default();
        ledger.push(orders(), false, None).unwrap();
        ledger
            .push(
                sample(
                    json!(["订单编号", "币种", "回款金额", "客户编号"]),
                    json!(["01", "CNY", 5, "C1"]),
                ),
                true,
                None,
            )
            .unwrap();
        let (v, _) = ledger.finish("strict", 8, false).unwrap();
        assert_eq!(v["matched"], true);
        assert_eq!(v["source_sample"][0]["key"]["col"], 2);
    }

    #[test]
    fn ledger_semantics_selects_directional_columns_and_reports_payable_balances() {
        let mut book = Ledger::default();
        let table = |expected: i32, paid: i32| {
            sample(
                json!([
                    "单据号",
                    "供应商名称",
                    "应付/金额（不含税）",
                    "未税实付金额"
                ]),
                json!(["001", "甲", expected, paid]),
            )
        };
        book.push(table(100, 0), false, None).unwrap();
        book.push(table(200, 75), true, None).unwrap();
        let (report, sheets) = book.finish("strict", 8, true).unwrap();
        assert_eq!(report["tax_basis"], "exclusive");
        assert_eq!(report["amount_flow"], "payable");
        assert_eq!(
            report["totals_by_currency"]["unspecified"]["outstanding_cents"],
            2500
        );
        assert_eq!(report["source_sample"][0]["amount"]["col"], 3);
        assert_eq!(report["source_sample"][1]["amount"]["col"], 4);
        assert_eq!(report["source_sample"][1]["amount_role"], "实付");
        let sheets = sheets.unwrap();
        assert_eq!(sheets[1]["name"], "未付清");
        assert_eq!(sheets[1]["rows"][1][2], "甲");
        assert_eq!(sheets[6]["rows"][1][1], "应付");
        assert_eq!(sheets[6]["rows"][2][1], "付款");
        assert!(!json!(sheets).to_string().contains("未收齐"));
        let mut book = Ledger::default();
        book.push(
            sample(json!(["订单号", "含税应收金额"]), json!(["001", 100])),
            false,
            None,
        )
        .unwrap();
        book.push(
            sample(json!(["实收金额（含税）", "订单编号"]), json!([100, "001"])),
            true,
            None,
        )
        .unwrap();
        let (report, _) = book.finish("strict", 8, false).unwrap();
        assert_eq!(report["matched"], true);
        assert_eq!(report["amount_flow"], "receivable");
        assert_eq!(report["tax_basis"], "inclusive");
    }

    #[test]
    fn ledger_semantics_never_bypasses_tax_or_direction_conflicts_with_explicit_columns() {
        let explicit = |field: &str| {
            let mut t = sample(json!(["订单号", field]), json!(["001", 100]));
            t.source.amount_col = Some(json!(2));
            t.source.key_col = Some(json!(1));
            t
        };
        for (a, b, reason) in [
            ("应收金额", "实付金额", "方向"),
            ("应付金额", "实收金额", "方向"),
            ("应收金额(含税)", "实收金额(不含税)", "口径"),
            ("价税合计", "未税金额", "口径"),
            ("含税金额", "金额", "口径"),
            ("金额", "冲销金额", "冲销"),
            ("金额", "退款金额", "退款"),
            ("金额", "税额", "税额"),
            ("金额", "是否含税", "税额"),
            ("应收金额", "本币实付金额", "口径"),
        ] {
            let mut book = Ledger::default();
            book.push(explicit(a), false, None).unwrap();
            let error = book.push(explicit(b), true, None).unwrap_err();
            assert!(error.contains(reason), "{a}/{b}: {error}");
            let mut right = explicit(b);
            right.source.path = Some("/input/b.csv".into());
            let report = super::super::analyze(explicit(a), Some(right), true, 2, false).unwrap();
            assert_eq!(report["compared"], false, "{a}/{b}: {report}");
            assert!(report["reason"].as_str().unwrap().contains(reason));
        }
        let mut book = Ledger::default();
        let wrong = book.push(explicit("实收金额"), false, None).unwrap_err();
        assert!(wrong.contains("左右来源"));
        let ambiguous = sample(
            json!(["订单号", "含税金额", "不含税金额"]),
            json!(["001", 113, 100]),
        );
        let error = book.push(ambiguous, false, None).unwrap_err();
        assert!(error.contains("2、3") && error.contains("amount_col"));
    }

    #[test]
    fn ledger_semantics_flags_positive_refunds_reversals_and_cached_adjustments() {
        for (field, value) in [
            ("交易类型", json!("原单退款")),
            ("业务类型", json!("红字冲销")),
            ("是否冲正", json!(true)),
            ("退款金额", json!(2)),
            ("冲销金额", json!("-2.00")),
        ] {
            let mut book = Ledger::default();
            let mut t = sample(
                json!(["订单号", "实收金额", field]),
                json!(["001", 100, value]),
            );
            t.start = 21;
            t.first = 3;
            let message = book.push(t, true, None).unwrap_err();
            assert!(
                message.contains("第 22 行第 5 列") && message.contains("退款"),
                "{message}"
            );
        }
        let mut book = Ledger::default();
        let base = || {
            sample(
                json!(["订单号", "实收金额", "退款金额", "业务类型", "是否冲销"]),
                json!(["001", 100, "0.00", "正常收款", "否"]),
            )
        };
        book.push(base(), true, None).unwrap();
        let wrong_direction = sample(
            json!(["订单号", "金额", "流水/收支方向"]),
            json!(["001", 100, "支出"]),
        );
        assert!(
            book.push(wrong_direction, true, None)
                .unwrap_err()
                .contains("方向口径")
        );
        let mut cached = base();
        cached.cached.push(json!([1, 2]));
        assert!(
            book.push(cached, true, None)
                .unwrap_err()
                .contains("公式缓存")
        );
    }
}
