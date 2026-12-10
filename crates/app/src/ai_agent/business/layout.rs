//! Read-only layout hints over a rectangular or ragged JSON table. Row offsets
//! stay relative to the supplied range. No conversion of identifiers or amounts.
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Clone)]
pub(super) struct Layout {
    pub(super) header: usize,
    pub(super) depth: usize,
    pub(super) fields: Vec<String>,
    pub(super) totals: Vec<usize>,
    pub(super) repeated: Vec<usize>,
    pub(super) uncertain: bool,
}

// Preserve units, punctuation and qualifiers. In particular, never drop a group
// prefix just to make leaf names match across workbooks.
fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| {
            match c {
                '！'..='～' => char::from_u32(c as u32 - 0xfee0).unwrap(),
                _ => c,
            }
            .to_ascii_lowercase()
        })
        .collect()
}

pub(super) fn canonical(field: &str) -> String {
    let name = normalize(field);
    let alias = match name.as_str() {
        "订单号"
        | "订单编号"
        | "订单/编号"
        | "订单信息/编号"
        | "订单信息/订单号"
        | "订单信息/订单编号" => "订单编号",
        "客户编码"
        | "客户编号"
        | "客户/编号"
        | "客户/编码"
        | "客户信息/编号"
        | "客户信息/编码"
        | "客户信息/客户编号"
        | "客户信息/客户编码" => "客户编号",
        "客户名称" | "客户名" | "客户/名称" | "客户信息/名称" | "客户信息/客户名称" => {
            "客户名称"
        }
        "供应商编码" | "供应商编号" | "供应商/编码" | "供应商/编号" => {
            "供应商编号"
        }
        "商品编号" | "商品编码" | "商品/编号" | "商品/编码" => "商品编号",
        "物料编号" | "物料编码" => "物料编号",
        "货号" | "商品货号" => "货号",
        "sku" | "sku编码" | "sku号" => "sku",
        "凭证号" | "凭证编号" => "凭证编号",
        "单据号" | "单据编号" => "单据编号",
        "发票号" | "发票号码" => "发票号码",
        "合同号" | "合同编号" => "合同编号",
        "流水号" | "交易流水号" => "流水号",
        "币种" | "货币种类" | "货币代码" => "币种",
        _ => return name,
    };
    alias.to_owned()
}

pub(super) fn role(field: &str) -> Option<&'static str> {
    Some(match canonical(field).as_str() {
        "订单编号" | "客户编号" | "供应商编号" | "商品编号" | "物料编号" | "货号" | "sku"
        | "凭证编号" | "单据编号" | "发票号码" | "合同编号" | "流水号" | "编号" => {
            "key"
        }
        "金额" | "金额(元)" | "交易金额" | "交易金额(元)" | "订单金额" | "订单金额(元)" => {
            "amount"
        }
        "币种" | "currency" => "currency",
        _ => return None,
    })
}

fn is_label(text: &str) -> bool {
    let s = normalize(text);
    matches!(
        s.as_str(),
        "sku"
            | "id"
            | "amount"
            | "currency"
            | "name"
            | "单价"
            | "序号"
            | "单位"
            | "税率"
            | "备注"
            | "项目"
            | "摘要"
            | "规格"
            | "部门"
            | "类别"
            | "科目"
            | "品名"
            | "借方"
            | "贷方"
            | "状态"
            | "编号"
            | "编码"
            | "币种"
            | "货号"
            | "客户"
            | "供应商"
            | "产品"
            | "余额"
    ) || [
        "日期",
        "时间",
        "名称",
        "编号",
        "编码",
        "号码",
        "订单号",
        "流水号",
        "发票号",
        "单据号",
        "凭证号",
        "合同号",
        "数量",
        "金额",
        "金额(元)",
        "单价",
        "税额",
        "币种",
    ]
    .iter()
    .any(|suffix| s.ends_with(suffix))
}

fn blank(cell: &Value) -> bool {
    cell.is_null() || cell.as_str().is_some_and(|s| s.trim().is_empty())
}

fn cells(row: &Value) -> &[Value] {
    row.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn labels(row: &Value) -> (usize, usize) {
    let mut count = 0;
    let mut known = 0;
    for v in cells(row).iter().filter(|v| !blank(v)) {
        let Some(s) = v.as_str() else { return (0, 0) };
        if s.len() > 384 || s.trim().parse::<f64>().is_ok() || s.starts_with('#') {
            return (0, 0);
        }
        count += 1;
        known += usize::from(is_label(s));
    }
    (count, known)
}

fn grouped(top: &Value, bottom: &Value) -> bool {
    let (parents, _) = labels(top);
    let (children, known) = labels(bottom);
    // A single report title must not be filled right over a normal header.
    if parents < 2
        || children < 2
        || known < 2
        || cells(top)
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s.contains(['：', ':']) || s.starts_with("制表人") || s.starts_with("编制人"))
    {
        return false;
    }
    cells(bottom)
        .iter()
        .enumerate()
        .any(|(i, child)| i > 0 && !blank(child) && blank(&top[i]) && !blank(&bottom[i - 1]))
}

fn choose_header(rows: &[Value], depth: Option<usize>) -> (usize, bool) {
    let mut fallback = None;
    let mut weak = None;
    let mut possible_data = false;
    let one_column = rows
        .iter()
        .take(32)
        .all(|r| cells(r).iter().skip(1).all(blank));
    for (i, row) in rows.iter().take(32).enumerate() {
        if cells(row).iter().all(blank) {
            continue;
        }
        fallback.get_or_insert(i);
        let (n, known) = labels(row);
        if known > 0 && (n >= 2 || one_column) {
            if depth != Some(1) && i > 0 && grouped(&rows[i - 1], row) {
                return (i - 1, possible_data);
            }
            return (i, possible_data || weak.is_some());
        }
        if n >= 2 {
            weak.get_or_insert(i);
        }
        if n == 0 && cells(row).iter().filter(|v| !blank(v)).count() >= 2 {
            possible_data = true;
        }
    }
    (weak.or(fallback).unwrap_or(0), true)
}

fn field(cell: &Value) -> String {
    match cell {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn field_names(rows: &[Value], width: usize) -> Result<Vec<String>, String> {
    let mut group = String::new();
    let mut fields = Vec::with_capacity(width);
    for c in 0..width {
        let top = field(&rows[0][c]);
        let bottom = rows.get(1).map(|row| field(&row[c])).unwrap_or_default();
        if top.len() + bottom.len() > 384 {
            return Err("表头字段过长，请核对表头行".into());
        }
        if !top.is_empty() {
            group.clone_from(&top);
        }
        let name = if bottom.is_empty() {
            if top.is_empty() {
                group.clear();
            }
            top
        } else if group.is_empty() || group == bottom {
            bottom
        } else {
            format!("{group}/{bottom}")
        };
        fields.push(name);
    }
    Ok(fields)
}

fn total(row: &Value) -> bool {
    let mut values = cells(row).iter().filter(|v| !blank(v));
    let Some(text) = values.next().and_then(Value::as_str) else {
        return false;
    };
    if text.len() > 64
        || !matches!(
            normalize(text).trim_end_matches(':'),
            "合计"
                | "总计"
                | "小计"
                | "本页小计"
                | "本月合计"
                | "本期合计"
                | "累计"
                | "subtotal"
                | "total"
                | "grandtotal"
        )
    {
        return false;
    }
    // A name like "合计公司" or a code followed by a free-text description
    // is not enough evidence to exclude a record.
    let mut found = false;
    for cell in values {
        if !cell.is_number()
            && !cell.as_str().is_some_and(|s| {
                let s = s.trim();
                if s.len() > 64 {
                    return false;
                }
                let s = s
                    .strip_prefix('(')
                    .and_then(|x| x.strip_suffix(')'))
                    .unwrap_or(s);
                let s = s.strip_prefix(['￥', '¥', '$']).unwrap_or(s);
                let n = s.strip_prefix(['+', '-']).unwrap_or(s);
                if n.starts_with('0') && n.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
                    return false;
                }
                s.replace(',', "").parse::<f64>().is_ok_and(f64::is_finite)
            })
        {
            return false;
        }
        found = true;
    }
    found
}

fn same_row(a: &Value, b: &Value) -> bool {
    let a = cells(a);
    let b = cells(b);
    (0..a.len().max(b.len())).all(|i| match (a.get(i), b.get(i)) {
        (Some(x), Some(y)) => x == y || blank(x) && blank(y),
        (Some(x), None) | (None, Some(x)) => blank(x),
        _ => true,
    })
}

pub(super) fn detect(
    rows: &[Value],
    header: Option<usize>,
    depth: Option<usize>,
) -> Result<Layout, String> {
    if rows.is_empty() || rows.iter().any(|r| !r.is_array()) {
        return Err("请提供非空的二维表格".into());
    }
    let (header, mut uncertain) = header.map_or_else(|| choose_header(rows, depth), |h| (h, false));
    if header >= rows.len() {
        return Err("表头行超出输入范围".into());
    }
    let depth = depth.unwrap_or_else(|| {
        if rows
            .get(header + 1)
            .is_some_and(|r| grouped(&rows[header], r))
        {
            2
        } else {
            1
        }
    });
    if !matches!(depth, 1 | 2) || depth > rows.len() - header {
        return Err("表头层数需为 1 或 2，且不能超过输入范围".into());
    }
    let width = rows[header..]
        .iter()
        .filter_map(|row| cells(row).iter().rposition(|v| !blank(v)))
        .max()
        .map_or(0, |i| i + 1);
    if width == 0 || width > 500 {
        return Err("请提供至少一列有内容且不超过 500 列的表格".into());
    }
    let headers = &rows[header..header + depth];
    let fields = field_names(headers, width)?;
    let mut names = HashSet::new();
    uncertain |= fields
        .iter()
        .any(|s| s.is_empty() || !names.insert(canonical(s)));
    let many_labels = headers.iter().any(|row| labels(row).0 >= 2);
    let mut repeated = Vec::new();
    let mut totals = Vec::new();
    let mut i = header + depth;
    while i < rows.len() {
        if many_labels
            && i + depth <= rows.len()
            && headers
                .iter()
                .enumerate()
                .all(|(j, h)| same_row(h, &rows[i + j]))
        {
            repeated.extend(i..i + depth);
            i += depth;
        } else {
            if total(&rows[i]) {
                totals.push(i);
            }
            i += 1;
        }
    }
    Ok(Layout {
        header,
        depth,
        fields,
        totals,
        repeated,
        uncertain,
    })
}

fn by_name(fields: &[String]) -> HashMap<String, Vec<usize>> {
    let mut columns = HashMap::new();
    for (i, name) in fields.iter().enumerate() {
        let key = canonical(name);
        if !key.is_empty() {
            columns.entry(key).or_insert_with(Vec::new).push(i + 1);
        }
    }
    columns
}

pub(super) fn align(left: &[String], right: &[String]) -> Value {
    const SHOW: usize = 64;
    const CANDIDATES: usize = 8;
    let a = by_name(left);
    let b = by_name(right);
    let mut mappings = Vec::new();
    let mut ambiguous = Vec::new();
    let mut unmatched_left = Vec::new();
    let mut truncated = false;
    for (i, name) in left.iter().enumerate() {
        let key = canonical(name);
        let Some(matches) = b.get(&key) else {
            unmatched_left.push(i + 1);
            continue;
        };
        if matches.len() != 1 || a[&key].len() != 1 {
            truncated |= matches.len() > CANDIDATES;
            ambiguous.push(json!({
                "left_col":i+1, "right_cols": &matches[..matches.len().min(CANDIDATES)],
                "right_count":matches.len()
            }));
            continue;
        }
        let j = matches[0];
        let reason = if *name == right[j - 1] {
            "exact"
        } else if normalize(name) == normalize(&right[j - 1]) {
            "normalized"
        } else {
            "alias"
        };
        mappings.push(json!({"left_col":i+1, "right_col":j, "reason":reason}));
    }
    let unmatched_right: Vec<_> = right
        .iter()
        .enumerate()
        .filter_map(|(i, s)| (!a.contains_key(&canonical(s))).then_some(i + 1))
        .collect();
    let counts = [
        mappings.len(),
        ambiguous.len(),
        unmatched_left.len(),
        unmatched_right.len(),
    ];
    truncated |= counts.iter().any(|&n| n > SHOW);
    json!({
        "mappings":&mappings[..counts[0].min(SHOW)], "mapping_count":counts[0],
        "ambiguous":&ambiguous[..counts[1].min(SHOW)], "ambiguous_count":counts[1],
        "unmatched_left":&unmatched_left[..counts[2].min(SHOW)], "unmatched_left_count":counts[2],
        "unmatched_right":&unmatched_right[..counts[3].min(SHOW)], "unmatched_right_count":counts[3],
        "truncated":truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_headers_keep_source_offsets_and_exclude_only_clear_summaries() {
        let table = json!([
            ["明细账（十二月）"],
            [],
            ["客户信息", null, "本期", null],
            ["编码", "名称", "金额", "数量"],
            ["001", "合计商贸", 125.5, 2],
            ["客户信息", null, "本期", null],
            ["编码", "名称", "金额", "数量"],
            ["002", "小计", 20, 1],
            [null, "小 计", "145.50", "3"],
            ["总计", null, 145.5, 3],
            ["合计", "真实客户", 3, 1],
            ["合计", "2026-12-10", 3, 1],
            ["合计", "001", 3, 1]
        ]);
        let l = detect(table.as_array().unwrap(), None, None).unwrap();
        assert_eq!((l.header, l.depth, l.uncertain), (2, 2, false));
        assert_eq!(
            l.fields,
            ["客户信息/编码", "客户信息/名称", "本期/金额", "本期/数量"]
        );
        assert_eq!(l.repeated, [5, 6]);
        assert_eq!(l.totals, [8, 9]);
        assert_eq!(role(&l.fields[0]), Some("key"));
        assert_eq!(role(&l.fields[2]), None);
        let totals = json!([["订单号", "金额"], ["001", 12], ["合计", "(¥1,000.00)"]]);
        assert_eq!(
            detect(totals.as_array().unwrap(), None, None)
                .unwrap()
                .totals,
            [2]
        );
    }

    #[test]
    fn layout_handles_titles_ragged_rows_and_explicit_overrides() {
        let table = json!([
            ["2026 订单明细", null, null],
            ["备注：含退货"],
            ["订单号", "金额", null],
            ["0001", "10.12"],
            ["订单号", "金额"],
            ["订单号", "金额", "实收"],
            ["汇总公司", "10"]
        ]);
        let rows = table.as_array().unwrap();
        let l = detect(rows, None, None).unwrap();
        assert_eq!((l.header, l.depth), (2, 1));
        assert_eq!(l.repeated, [4]);
        assert!(l.uncertain && l.fields[2].is_empty());
        assert!(l.totals.is_empty());
        let titles = json!([["2026年度交易金额"], ["订单编号", "金额"], ["A", 100]]);
        let clear = detect(titles.as_array().unwrap(), None, None).unwrap();
        assert_eq!((clear.header, clear.depth, clear.uncertain), (1, 1, false));
        let titles = json!([
            ["制表人：李明", null, "单位：元"],
            ["订单编号", "客户名称", "金额"],
            ["A", "李", 100]
        ]);
        let clear = detect(titles.as_array().unwrap(), None, None).unwrap();
        assert_eq!((clear.header, clear.depth), (1, 1));
        let forced = detect(rows, Some(5), Some(1)).unwrap();
        assert_eq!(forced.header, 5);
        assert!(!forced.uncertain);
        assert!(detect(rows, Some(6), Some(2)).is_err());
        assert!(detect(rows, Some(usize::MAX), Some(1)).is_err());
        assert!(detect(rows, None, Some(3)).is_err());
        assert!(detect(&[json!([]), json!([null])], None, None).is_err());
        assert!(detect(&[json!(1)], None, None).is_err());
        for data in [
            json!([["编号", "金额", "金额"], ["001", 1, 2]]),
            json!([["订单号", "订单编号"], ["A", "B"]]),
            json!([["001", 10], ["002", 20]]),
            json!([["A", "B"], ["C", "D"]]),
        ] {
            assert!(
                detect(data.as_array().unwrap(), None, None)
                    .unwrap()
                    .uncertain
            );
        }
    }

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn alignment_preserves_tax_currency_and_duplicate_ambiguity() {
        let a = names(&[
            "订单号",
            "客户编码",
            "客户名称",
            "含税金额",
            "金额（元）",
            "应收/金额",
            " SKU ",
            "币种",
            "",
        ]);
        let b = names(&[
            "客户编号",
            "订单编号",
            "客户名",
            "未税金额",
            "金额(元)",
            "应付/金额",
            "ｓｋｕ",
            "货币代码",
            "币种",
        ]);
        let out = align(&a, &b);
        assert_eq!(out["mapping_count"], 5);
        assert_eq!(
            out["mappings"][0],
            json!({"left_col":1,"right_col":2,"reason":"alias"})
        );
        assert_eq!(out["mappings"][3]["reason"], "normalized");
        assert_eq!(out["unmatched_left"], json!([4, 6, 9]));
        assert_eq!(out["unmatched_right"], json!([4, 6]));
        assert_eq!(out["ambiguous"][0]["right_cols"], json!([8, 9]));
        assert_eq!(out["truncated"], false);
        assert_eq!(align(&b, &a)["ambiguous_count"], 2);
        assert_eq!(role("订单号"), Some("key"));
        assert_eq!(role("金额（元）"), Some("amount"));
        assert_eq!(role("货币代码"), Some("currency"));
        for s in [
            "客户名称",
            "应收/金额",
            "未税金额",
            "含税金额",
            "金额(万元)",
            "余额",
            "客户编号备注",
        ] {
            assert_eq!(role(s), None);
        }
    }

    #[test]
    fn alignment_limits_samples_without_losing_counts() {
        let fields: Vec<_> = (0..80).map(|i| format!("x{i}")).collect();
        let out = align(&fields, &fields);
        assert_eq!(out["mapping_count"], 80);
        assert_eq!(out["mappings"].as_array().unwrap().len(), 64);
        assert_eq!(out["truncated"], true);
        let duplicated = vec![String::from("客户编号"); 80];
        let out = align(&names(&["客户编码"]), &duplicated);
        assert_eq!(out["mapping_count"], 0);
        assert_eq!(out["ambiguous"][0]["right_count"], 80);
        assert_eq!(
            out["ambiguous"][0]["right_cols"].as_array().unwrap().len(),
            8
        );
        assert_eq!(out["truncated"], true);
    }
}
