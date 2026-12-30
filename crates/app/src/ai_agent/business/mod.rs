//! One read-only pass over each source. No workbook or path access lives here.
pub(crate) mod combine;
mod layout;
pub(crate) mod ledger;
pub(crate) mod plan;
mod reconcile;
mod settlement;

use crate::ai_sandbox::io_helpers::parse_col_0based;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    pub(crate) path: Option<String>,
    pub(crate) range: Option<String>,
    pub(crate) sheet: Option<String>,
    header_row: Option<usize>,
    header_depth: Option<usize>,
    key_col: Option<Value>,
    amount_col: Option<Value>,
    currency_col: Option<Value>,
}

impl Source {
    pub(crate) fn parse(value: &Value) -> Result<Self, String> {
        let s: Self =
            serde_json::from_value(value.clone()).map_err(|e| format!("分析来源参数无效，{e}"))?;
        if s.path.is_some() == s.range.is_some()
            || [&s.sheet, &s.path, &s.range]
                .into_iter()
                .flatten()
                .any(|v| v.trim().is_empty() || v.len() > 1024)
        {
            return Err("每个来源必须指定当前表 range 或附件虚拟 path，不能混用或留空".into());
        }
        if s.header_row == Some(0) || s.header_depth.is_some_and(|n| !(1..=2).contains(&n)) {
            return Err("header_row 使用原表行号，header_depth 为 1 或 2".into());
        }
        for col in [&s.key_col, &s.amount_col, &s.currency_col]
            .into_iter()
            .flatten()
        {
            parse_col_0based(col)?;
        }
        if let Some(range) = &s.range
            && !range.trim().eq_ignore_ascii_case("used")
        {
            let (r, c, r2, c2) = crate::ai_sandbox::host_ops::parse_a1_range(range.trim())
                .ok_or("分析区域必须是 A1 区域或 used")?;
            if (r2 - r + 1) as u64 * (c2 - c + 1) as u64
                > crate::ai_sandbox::host_ops::MAX_READ_RANGE_CELLS
            {
                return Err("当前表分析范围过大，请按业务分区核对".into());
            }
        }
        if let Some(path) = &s.path
            && s.sheet.is_some()
            && path.rsplit('.').next().is_some_and(|ext| {
                matches!(ext.to_ascii_lowercase().as_str(), "csv" | "txt" | "tsv")
            })
        {
            return Err("文本附件不能指定工作表".into());
        }
        Ok(s)
    }
}

#[derive(Clone)]
pub(crate) struct Table {
    rows: Vec<Value>,
    start: usize,
    first: usize,
    source: Source,
    sheet: String,
    layout: layout::Layout,
    details: Vec<usize>,
    cached: Vec<Value>,
}

impl Table {
    pub(crate) fn new(source: Source, mut data: Value) -> Result<Self, String> {
        if data["truncated"] == true {
            return Err("来源已截断，不能把样本作为完整数据".into());
        }
        let start = data["start_row"].as_u64().unwrap_or(1) as usize;
        let first = data["start_col"].as_u64().unwrap_or(1) as usize;
        let field = if source.path.is_some() {
            "rows"
        } else {
            "values"
        };
        let Value::Array(rows) = data[field].take() else {
            return Err("无效的表格来源".into());
        };
        let sheet = data["sheet"].as_str().unwrap_or_default().to_owned();
        let cached = match data["cached_formulas"].take() {
            Value::Array(c) => c,
            _ => vec![],
        };
        let header = source
            .header_row
            .map(|n| {
                n.checked_sub(start)
                    .filter(|i| *i < rows.len())
                    .ok_or("表头行不在指定区域内")
            })
            .transpose()?;
        let layout = layout::detect(&rows, header, source.header_depth)?;
        let mut skip = vec![false; rows.len()];
        for &i in layout.totals.iter().chain(&layout.repeated) {
            skip[i] = true;
        }
        let details = (layout.header + layout.depth..rows.len())
            .filter(|&i| {
                !skip[i]
                    && rows[i].as_array().is_some_and(|cols| {
                        cols.iter().any(|v| {
                            !v.is_null() && !v.as_str().is_some_and(|s| s.trim().is_empty())
                        })
                    })
            })
            .collect();
        Ok(Self {
            rows,
            start,
            first,
            source,
            sheet,
            layout,
            details,
            cached,
        })
    }

    pub(crate) fn bounds(&self) -> (&str, usize, usize, usize, usize) {
        (
            &self.sheet,
            self.start,
            self.first,
            self.rows.len(),
            self.layout.fields.len(),
        )
    }

    fn describe(&self, limit: usize) -> Value {
        let l = &self.layout;
        let sample = |list: &[usize]| {
            list.iter()
                .take(limit)
                .map(|i| self.start + i)
                .collect::<Vec<_>>()
        };
        let fields: Vec<_> = l
            .fields
            .iter()
            .take(64)
            .map(|f| f.chars().take(80).collect::<String>())
            .collect();
        json!({
            "sheet":self.sheet, "path":self.source.path, "range":self.source.range,
            "start_col":self.first, "header_row":self.start+l.header, "header_depth":l.depth,
            "uncertain":l.uncertain, "fields":fields, "field_count":l.fields.len(),
            "fields_truncated":l.fields.len()>64 || l.fields.iter().take(64).any(|f|f.chars().count()>80),
            "detail_rows":self.details.len(),"total_rows":sample(&l.totals),"total_count":l.totals.len(),
            "repeated_headers":sample(&l.repeated),"repeat_count":l.repeated.len(),
            "unclear_rows":sample(&l.unclear),"unclear_count":l.unclear.len(),
            "excluded_examples_truncated":l.totals.len()>limit || l.repeated.len()>limit,
            "cached_formula_count":self.cached.len(),
        })
    }

    /// 有合计字样却无法核实的行。排除会漏掉记录，保留会重复计入，都要先由用户确认。
    fn check_totals(&self) -> Result<(), String> {
        let Some(&first) = self.layout.unclear.first() else {
            return Ok(());
        };
        let more = match self.layout.unclear.len() {
            1 => String::new(),
            n => format!("等 {n} 行"),
        };
        Err(format!(
            "原表第 {} 行{more}写着合计字样，但与上方明细对不上，无法确认是合计还是业务记录。若是合计，请核对金额和币种列。若是业务记录，请改用能区分的编号",
            self.start + first
        ))
    }

    fn column(&self, raw: &Value) -> Result<usize, String> {
        let absolute = parse_col_0based(raw)? as usize + 1;
        absolute
            .checked_sub(self.first)
            .filter(|&c| c < self.layout.fields.len())
            .ok_or_else(|| "指定列不在来源范围内".into())
    }

    fn candidates(&self, role: &str) -> Vec<usize> {
        self.layout
            .fields
            .iter()
            .enumerate()
            .filter_map(|(i, f)| (layout::role(f) == Some(role)).then_some(i))
            .collect()
    }

    fn side(
        &self,
        key: usize,
        amount: usize,
        currency: Option<usize>,
    ) -> Result<reconcile::Side<'_>, String> {
        if key == amount || currency == Some(key) || currency == Some(amount) {
            return Err("编号、金额、币种须分别指定不同列".into());
        }
        if self.details.is_empty() {
            return Err("缺少可供对账的明细行".into());
        }
        if self.cached.iter().any(|pos| {
            let r = pos[0].as_u64().unwrap_or_default() as usize;
            let c = pos[1].as_u64().unwrap_or_default() as usize;
            (c == key || c == amount || Some(c) == currency)
                && r >= self.layout.header + self.layout.depth
                && self.layout.totals.binary_search(&r).is_err()
                && self.layout.repeated.binary_search(&r).is_err()
        }) {
            return Err("附件对账列含公式缓存，请重算后提供已核实的值或在当前工作簿计算".into());
        }
        Ok(reconcile::Side {
            rows: &self.rows,
            indices: &self.details,
            start_row: self.start,
            key,
            amount,
            currency,
        })
    }
}

// An explicit pair may intentionally map different business terminology.
// Automatic inference requires exactly one role candidate on *both* sides and a
// mutual field match. Never choose the first of several plausible columns.
fn pair(
    left: &Table,
    right: &Table,
    mapping: &Value,
    role: &str,
    a: Option<&Value>,
    b: Option<&Value>,
) -> Result<Option<(usize, usize)>, String> {
    match (a, b) {
        (Some(x), Some(y)) => return Ok(Some((left.column(x)?, right.column(y)?))),
        (None, None) => {}
        _ => return Err(format!("请在两侧同时指定 {role}_col")),
    }
    let (l, r) = (left.candidates(role), right.candidates(role));
    if role == "currency" {
        if [&left, &right].iter().any(|t| {
            t.layout.fields.iter().any(|f| {
                let lower = layout::normalize(f);
                layout::role(f) != Some("currency")
                    && ["币种", "币别", "货币", "currency", "ccy"]
                        .iter()
                        .any(|word| lower.contains(word))
            })
        }) {
            return Err("存在不明确的币种列，请指定两侧 currency_col".into());
        }
        if l.is_empty() && r.is_empty() {
            return Ok(None);
        }
    }
    if mapping["truncated"] == false
        && let ([x], [y]) = (l.as_slice(), r.as_slice())
        && mapping["mappings"].as_array().is_some_and(|v| {
            v.iter()
                .any(|m| m["left_col"] == left.first + x && m["right_col"] == right.first + y)
        })
    {
        return Ok(Some((*x, *y)));
    }
    Err(format!(
        "无法唯一确定 {role} 字段，请核对表头并显式指定两侧 {role}_col"
    ))
}

/// 单独写出的计量单位。「元」就是默认单位，不在此列。
fn other_unit(part: &str) -> bool {
    let part = part.strip_prefix("单位").unwrap_or(part).trim_start_matches(':');
    let part = part.strip_prefix('以').unwrap_or(part);
    let part = part.strip_suffix("为单位").or_else(|| part.strip_suffix('计')).unwrap_or(part);
    matches!(
        part,
        "分" | "角" | "厘" | "毫" | "百" | "千" | "万" | "十万" | "百万" | "千万" | "亿" | "十亿"
            | "cent" | "cents" | "fen" | "jiao" | "k" | "w" | "m" | "mn" | "bn"
            | "thousand" | "thousands" | "million" | "millions" | "billion" | "billions"
    ) || reconcile::currency(&json!(part)).is_some()
}

fn check_amount_unit(field: &str) -> Result<(), String> {
    let field = layout::normalize(field);
    // 「金额/分」「金额[分]」「金额（单位：分）」和「金额分」都是同一个意思。
    let written_apart = field
        .split(|c: char| "/\\-_|,、()[]{}【】〔〕—–".contains(c))
        .flat_map(|part| part.split(':'))
        .any(other_unit);
    let attached = ["分", "角", "厘"].iter().any(|unit| {
        field.strip_suffix(unit).is_some_and(|rest| {
            ["额", "款", "应收", "应付", "实收", "实付"].iter().any(|end| rest.ends_with(end))
        })
    }) || field.ends_with("cents") || field.ends_with("fen");
    if written_apart || attached || [
        "万元",
        "千元",
        "亿元",
        "百元",
        "美元",
        "欧元",
        "港元",
        "日元",
        "人民币",
        "$",
        "￥",
        "¥",
        "€",
        "USD",
        "CNY",
        "RMB",
    ]
    .iter()
    .any(|unit| field.to_ascii_uppercase().contains(unit))
    {
        return Err("金额表头标注单位或币种，请先核实并统一单位、分列注明币种后核对".into());
    }

    Ok(())
}

fn compare(
    left: &Table,
    right: &Table,
    map: &Value,
    limit: usize,
    same_file: bool,
) -> Result<Value, String> {
    left.check_totals()?;
    right.check_totals()?;
    let l = &left.source;
    let r = &right.source;
    let key = pair(
        left,
        right,
        map,
        "key",
        l.key_col.as_ref(),
        r.key_col.as_ref(),
    )?
    .ok_or("缺少编号列")?;
    let amount = pair(
        left,
        right,
        map,
        "amount",
        l.amount_col.as_ref(),
        r.amount_col.as_ref(),
    )?
    .ok_or("缺少金额列")?;
    let mut basis = ledger::semantics::Basis::default();
    basis.check(left, amount.0)?;
    basis.check(right, amount.1)?;
    let currency = pair(
        left,
        right,
        map,
        "currency",
        l.currency_col.as_ref(),
        r.currency_col.as_ref(),
    )?;
    // 两边都是附件又都没有写工作表时，读的是同一张默认表。文本附件没有表名，也走这里。
    let same_default = l.path.is_some() && r.path.is_some() && l.sheet.is_none() && r.sheet.is_none();
    if (same_file || (l.path.is_none() && r.path.is_none()))
        && (left.sheet.eq_ignore_ascii_case(&right.sheet) || same_default)
        && left.first + key.0 == right.first + key.1
        && left.first + amount.0 == right.first + amount.1
        && left.start < right.start + right.rows.len()
        && right.start < left.start + left.rows.len()
    {
        return Err("双方指向同一数据区域，请提供独立来源".into());
    }
    let a = left.side(key.0, amount.0, currency.map(|c| c.0))?;
    let b = right.side(key.1, amount.1, currency.map(|c| c.1))?;
    let mut report = reconcile::reconcile(a, b, limit)?;
    basis.annotate(&mut report);
    report["columns"] = json!({
        "key":[left.first+key.0,right.first+key.1],
        "amount":[left.first+amount.0,right.first+amount.1],
        "currency":currency.map(|(x,y)|[left.first+x,right.first+y]),
    });
    Ok(report)
}

// All coordinates at the external interface are absolute and one-based.
fn alignment(left: &Table, right: &Table) -> Value {
    let mut v = layout::align(&left.layout.fields, &right.layout.fields);
    let shift = |n: &mut Value, first: usize| *n = json!(n.as_u64().unwrap() + first as u64 - 1);
    for m in v["mappings"].as_array_mut().unwrap() {
        shift(&mut m["left_col"], left.first);
        shift(&mut m["right_col"], right.first);
    }
    for m in v["ambiguous"].as_array_mut().unwrap() {
        shift(&mut m["left_col"], left.first);
        for i in m["right_cols"].as_array_mut().unwrap() {
            shift(i, right.first)
        }
    }
    for (field, start) in [
        ("unmatched_left", left.first),
        ("unmatched_right", right.first),
    ] {
        for i in v[field].as_array_mut().unwrap() {
            shift(i, start)
        }
    }
    v
}

pub(crate) fn analyze(
    left: Table,
    right: Option<Table>,
    reconcile: bool,
    limit: usize,
    same_file: bool,
) -> Result<Value, String> {
    let mut result = json!({"left":left.describe(limit),"compared":false,"status":"analyzed"});
    let mut review = left.layout.uncertain;
    let mut totals = left.check_totals();
    if let Some(right) = right {
        let mapping = alignment(&left, &right);
        totals = totals.and_then(|()| right.check_totals());
        review |= right.layout.uncertain
            || mapping["ambiguous_count"] != 0
            || mapping["unmatched_left_count"] != 0
            || mapping["unmatched_right_count"] != 0
            || mapping["mapping_count"] == 0
            || mapping["truncated"] == true;
        result["right"] = right.describe(limit);
        if reconcile {
            let specified = |t: &Table| {
                t.source.header_row.is_some()
                    && t.source.key_col.is_some()
                    && t.source.amount_col.is_some()
            };
            let check = if [&left, &right]
                .into_iter()
                .any(|t| t.layout.uncertain && !specified(t))
            {
                Err("表头或字段有歧义，请核对来源并指定 header_row、key_col、amount_col".into())
            } else {
                compare(&left, &right, &mapping, limit, same_file)
            };
            match check {
                Ok(report) => {
                    result["compared"] = json!(true);
                    result["matched"] = report["matched"].clone();
                    result["status"] = json!(if report["matched"] == true {
                        "matched"
                    } else {
                        "differences"
                    });
                    result["reconciliation"] = report;
                    result["scope"] =
                        json!("只核对明细，不验证小计、合计行。金额单位为分，差额为左减右。");
                }
                Err(reason) => {
                    result["status"] = json!("needs_review");
                    result["reason"] = json!(reason);
                }
            }
        }
        result["alignment"] = mapping;
    } else if reconcile {
        return Err("缺少右侧来源".into());
    }
    if !reconcile && review {
        result["status"] = json!("needs_review");
        result["reason"] = json!("表头或字段对应不唯一或不完整，请核对原始列，禁止猜配");
    }
    if !reconcile && let Err(reason) = totals {
        result["status"] = json!("needs_review");
        result["reason"] = json!(reason);
    }
    Ok(result)
}

// Per-script evidence survives the script returning a different expression,
// catching a host error, or generating stdout larger than the observation limit.
#[derive(Default, Clone, serde::Serialize, Deserialize)]
pub(crate) struct Receipt {
    calls: u64,
    compared: u64,
    issues: u64,
    review: u64,
    example: Option<Value>,
    #[serde(default)]
    stale: bool,
}
impl Receipt {
    pub(crate) fn record(&mut self, report: Option<&Value>) {
        self.calls += 1;
        let Some(r) = report else {
            self.review += 1;
            return;
        };
        self.compared += u64::from(r["compared"] == true);
        self.review += u64::from(r["status"] == "needs_review");
        let audit = &r["reconciliation"];
        self.issues += audit["issue_count"].as_u64().unwrap_or(0);
        if self.example.is_none()
            && let Some(e) = audit["examples"].get(0)
        {
            self.example = Some(e.clone());
        }
    }

    pub(crate) fn invalidate(&mut self) {
        if self.calls > 0 && !self.stale {
            self.review += 1;
            self.stale = true;
        }
    }

    pub(crate) fn summary(&self) -> Option<Value> {
        (self.calls > 0).then(|| {
            json!({
                "calls":self.calls,"compared":self.compared,"issues":self.issues,"stale":self.stale,
                "needs_review":self.review,"first_issue":self.example,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(path: &str, rows: Value, info: Value, cached: Value) -> Table {
        let mut s = json!({"path":path});
        s.as_object_mut()
            .unwrap()
            .extend(info.as_object().unwrap().clone());
        Table::new(
            Source::parse(&s).unwrap(),
            json!({"rows":rows, "sheet":"明细", "cached_formulas":cached}),
        )
        .unwrap()
    }

    #[test]
    fn business_defers_unit_currency_and_cached_formula_uncertainty() {
        let explicit = json!({"header_row":1,"key_col":"A","amount_col":2});
        let normal = json!([["订单号", "金额"], ["01", 1]]);
        for (rows, cached) in [
            (json!([["订单号", "金额（万元）"], ["01", 1]]), json!([])),
            (
                json!([
                    ["订单号", "金额", "币种", "原币币种"],
                    ["01", 1, "CNY", "USD"]
                ]),
                json!([]),
            ),
            (
                json!([["订单号", "金额"], ["01", 1], [null, null]]),
                json!([[2, 1]]),
            ),
            (normal.clone(), json!([[1, 1]])),
        ] {
            let a = source("/input/a.xlsx", normal.clone(), explicit.clone(), json!([]));
            let b = source("/input/b.xlsx", rows, explicit.clone(), cached);
            let r = analyze(a, Some(b), true, 4, false).unwrap();
            assert_eq!(r["status"], "needs_review", "{r}");
            assert_eq!(r["compared"], false);
            assert!(r.get("matched").is_none() && r["reason"].is_string());
        }
        let a = source("/input/a.xlsx", normal.clone(), json!({}), json!([]));
        let b = source("/input/b.xlsx", normal, json!({}), json!([]));
        let r = analyze(a, Some(b), true, 4, false).unwrap();
        assert_eq!(r["matched"], true, "{r}");
    }

    #[test]
    fn business_large_reordered_ledgers_report_every_difference_with_bounded_samples() {
        let mut a = vec![json!(["订单编号", "币种", "金额"])];
        let mut b = vec![json!(["金额", "订单号", "货币代码"])];
        for n in 1..=10000 {
            a.push(json!([format!("{n:06}"), "人民币", "10.00"]));
            let m = 10001 - n;
            b.push(json!([
                if m > 9990 { "9.99" } else { "10.00" },
                format!("{m:06}"),
                "CNY"
            ]));
        }
        let left = source("/input/left.xlsx", Value::Array(a), json!({}), json!([]));
        let right = source("/input/right.csv", Value::Array(b), json!({}), json!([]));
        let r = analyze(left, Some(right), true, 3, false).unwrap();
        let audit = &r["reconciliation"];
        assert_eq!(audit["matched_pairs"], 9990, "{r}");
        assert_eq!(audit["issue_counts"]["amount_mismatch"], 10);
        assert_eq!(audit["totals_by_currency"]["CNY"]["delta_cents"], 10);
        assert_eq!(audit["examples_truncated"], true);
        assert_eq!(audit["examples"].as_array().unwrap().len(), 3);
        assert_eq!(audit["examples"][0]["left_row"], 9992);
        assert_eq!(audit["examples"][0]["right_row"], 11);
        assert!(r.to_string().len() < 4096);
    }

    #[test]
    fn business_rejects_partial_sources_and_preserves_absolute_mapping() {
        for invalid in [
            json!({}),
            json!({"range":"used","path":"x"}),
            json!({"range":"A1:XFD99"}),
            json!({"path":"/input/a.csv","sheet":"S"}),
            json!({"range":"A1:C5","header_row":0}),
            json!({"range":"A1:C5","amount_col":"ZZZZ"}),
            json!({"range":"used","amout_col":2}),
        ] {
            assert!(Source::parse(&invalid).is_err(), "{invalid}");
        }
        let spec = || Source::parse(&json!({"path":"/input/a.xlsx"})).unwrap();
        assert!(Table::new(spec(), json!({"rows":[["编号"]],"truncated":true})).is_err());
        let a = Table::new(
            spec(),
            json!({"start_col":5,"start_row":50,"rows":[["订单号","金额","备注"],["01",1,null]]}),
        )
        .unwrap();
        let b = source(
            "/input/b.csv",
            json!([["订单编号", "金额", "金额"], ["01", 1, 2]]),
            json!({}),
            json!([]),
        );
        let report = analyze(a, Some(b), false, 1, false).unwrap();
        assert_eq!(report["status"], "needs_review");
        assert_eq!(report["alignment"]["mappings"][0]["left_col"], 5);
        assert_eq!(report["alignment"]["ambiguous"][0]["left_col"], 6);
        assert_eq!(report["alignment"]["unmatched_left"], json!([7]));
        assert_eq!(report["left"]["header_row"], 50);
    }
}

#[cfg(test)]
mod m5p2a_r;
