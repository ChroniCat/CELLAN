//! Project heterogeneous sources onto a common ledger, retaining original coordinates.
use super::{Table, check_amount_unit, layout, settlement};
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
    text_bytes: usize,
    left_sources: usize,
}

fn detect(
    table: &Table,
    role: &str,
    explicit: Option<&Value>,
    side: usize,
) -> Result<Option<usize>, String> {
    if let Some(v) = explicit {
        return table.column(v).map(Some);
    }
    let mut candidates = Vec::new();
    for (i, field) in table.layout.fields.iter().enumerate() {
        let key = layout::canonical(field);
        let matches = match role {
            "party" => matches!(
                key.as_str(),
                "客户名称" | "客户" | "往来单位" | "往来方" | "付款单位" | "客户编号" | "付款人"
            ),
            "amount" => {
                layout::role(field) == Some(role)
                    || match side {
                        0 => matches!(
                            key.as_str(),
                            "应收金额" | "应收金额(元)" | "应收款" | "应收"
                        ),
                        _ => matches!(
                            key.as_str(),
                            "回款金额"
                                | "到账金额"
                                | "收款金额"
                                | "实收金额"
                                | "付款金额"
                                | "实收"
                                | "回款金额(元)"
                        ),
                    }
            }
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
    // A customer name is descriptive, a customer code may itself be the join key.
    if role == "party" && candidates.len() > 1 {
        candidates.retain(|&i| layout::canonical(&table.layout.fields[i]) != "客户编号");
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
        let s = usize::from(right);
        let src = &table.source;
        if table.layout.uncertain
            && (src.header_row.is_none() || src.key_col.is_none() || src.amount_col.is_none())
        {
            return Err("表头不明确，请指定 header_row、key_col 和 amount_col".into());
        }
        let key = detect(&table, "key", src.key_col.as_ref(), s)?.ok_or("缺少业务编号")?;
        let amount = detect(&table, "amount", src.amount_col.as_ref(), s)?.ok_or("缺少金额列")?;
        check_amount_unit(&table.layout.fields[amount])?;
        let currency = detect(&table, "currency", src.currency_col.as_ref(), s)?;
        let mut party = detect(&table, "party", party_col.as_ref(), s)?;
        if party == Some(key) && party_col.is_none() {
            party = None
        }
        if party.is_some_and(|i| i == key || i == amount || Some(i) == currency) {
            return Err("往来方与编号、金额、币种必须使用不同列".into());
        }
        if let Some(i) = party
            && party_col.is_none()
        {
            let code = layout::canonical(&table.layout.fields[i]) == "客户编号";
            if self.party_code.replace(code).is_some_and(|old| old != code) {
                return Err("客户名称和客户编号不能直接对应，请明确指定可比的 party_col".into());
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

    pub(crate) fn finish(
        self,
        mode: &str,
        limit: usize,
        export: bool,
    ) -> Result<(Value, Option<Vec<Value>>), String> {
        let [left, right] = self
            .sides
            .each_ref()
            .map(|rows| rows.iter().map(Row::entry).collect());
        let (mut report, sheets) = settlement::settle(left, right, mode, limit, export)?;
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
}
