use super::{JsonValue, Region, SheetApp, text};
use crate::ai_agent::formula_refs::{check as check_formula, rule_operand, validation_operand};
#[cfg(test)]
use super::json;
use sheetcore::{
    Sheet, Workbook,
    cascade_dv::{
        CascadeApplyOptions, CascadeFormulaPreview, CascadeHelperPlacement, CascadeHelperWrite,
        CascadeValidationIntent, DetailSourceSpec, GroupedSourceSpec, allocate_helper_sheet_name,
        build_tree_from_detail, build_tree_from_grouped, parse_a1_cell, parse_a1_range,
        plan_cascade_validation,
    },
    cf::{CfKind, CfOp, Cfvo, CfvoKind, Dxf, DxfBorder, TextOp, TimePeriod},
    dv::{DataValidation, DvKind, DvOp, DvStyle},
    sort_filter::{CmpOp, ColorFilter, Criterion, DynamicFilter, Filter, TopFilter},
};

pub(super) enum ConditionalPlan {
    Add {
        kind: CfKind,
        dxf: Option<Dxf>,
        stop: bool,
    },
    ClearRange,
    ClearSheet,
}

pub(super) enum RulePlan {
    Filter(Option<Filter>),
    Conditional(ConditionalPlan),
    Validation(Option<DataValidation>),
    CascadeValidation {
        intent: Box<CascadeValidationIntent>,
        preview: CascadeFormulaPreview,
    },
}

fn parse_hex_rgb(raw: &str, key: &str) -> Result<[u8; 3], String> {
    let value = raw
        .trim()
        .strip_prefix('#')
        .ok_or_else(|| format!("{key} 应为 #RRGGBB"))?;
    if value.len() != 6 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{key} 应为 #RRGGBB"));
    }
    let v = u32::from_str_radix(value, 16).map_err(|_| format!("无效颜色 {key}"))?;
    Ok([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

fn color(args: &JsonValue, key: &str, fallback: [u8; 3]) -> Result<[u8; 3], String> {
    let Some(v) = args.get(key).filter(|v| !v.is_null()) else {
        return Ok(fallback);
    };
    let s = v.as_str().ok_or_else(|| format!("{key} 应为 #RRGGBB"))?;
    parse_hex_rgb(s, key)
}

fn opt_color(args: &JsonValue, key: &str) -> Result<Option<[u8; 3]>, String> {
    let Some(v) = args.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let s = v.as_str().ok_or_else(|| format!("{key} 应为 #RRGGBB"))?;
    if s.trim().is_empty() || s.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    parse_hex_rgb(s, key).map(Some)
}

fn boolean(args: &JsonValue, field: &str, default: bool) -> Result<bool, String> {
    args.get(field)
        .filter(|v| !v.is_null())
        .map(|v| v.as_bool().ok_or_else(|| format!("{field} 需要布尔值")))
        .unwrap_or(Ok(default))
}

fn opt_string(args: &JsonValue, field: &str) -> Result<Option<String>, String> {
    let Some(v) = args.get(field) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(Some(String::new()));
    }
    v.as_str()
        .map(|s| Some(s.to_owned()))
        .ok_or_else(|| format!("{field} 需要文本"))
}

fn scalar_text(args: &JsonValue, field: &str) -> Result<Option<String>, String> {
    let Some(v) = args.get(field) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    if let Some(s) = v.as_str() {
        if s.trim().is_empty() {
            return Err(format!("缺少或无效的 {field}"));
        }
        return Ok(Some(s.to_owned()));
    }
    if let Some(n) = v.as_f64().filter(|n| n.is_finite()) {
        return Ok(Some(n.to_string()));
    }
    if let Some(b) = v.as_bool() {
        return Ok(Some(if b { "TRUE" } else { "FALSE" }.to_owned()));
    }
    Err(format!("{field} 需要文本或数值"))
}

fn finite_number(v: &JsonValue, field: &str) -> Result<f64, String> {
    let n = if let Some(n) = v.as_f64() {
        n
    } else if let Some(s) = v.as_str() {
        s.trim()
            .parse::<f64>()
            .map_err(|_| format!("{field} 需要有限数值"))?
    } else {
        return Err(format!("{field} 需要有限数值"));
    };
    if !n.is_finite() {
        return Err(format!("{field} 需要有限数值"));
    }
    Ok(n)
}

fn strings(args: &JsonValue, key: &str) -> Result<Vec<String>, String> {
    args.get(key)
        .and_then(JsonValue::as_array)
        .ok_or_else(|| format!("{key} 应是文本数组"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{key} 只能包含文本"))
        })
        .collect()
}

fn default_highlight_dxf() -> Dxf {
    Dxf {
        color: Some([156, 0, 6]),
        fill: Some([255, 199, 206]),
        ..Default::default()
    }
}

fn apply_dxf_fields(src: &JsonValue, out: &mut Dxf, any_set: &mut bool) -> Result<(), String> {
    for key in ["fill_hex", "fill"] {
        if src.get(key).is_some_and(|v| !v.is_null()) {
            *any_set = true;
            out.fill = opt_color(src, key)?;
            break;
        }
    }
    for key in ["font_hex", "font_color", "color"] {
        if src.get(key).is_some_and(|v| !v.is_null()) {
            *any_set = true;
            out.color = opt_color(src, key)?;
            break;
        }
    }
    if src.get("bold").is_some_and(|v| !v.is_null()) {
        *any_set = true;
        out.bold = boolean(src, "bold", false)?;
    }
    if src.get("italic").is_some_and(|v| !v.is_null()) {
        *any_set = true;
        out.italic = boolean(src, "italic", false)?;
    }
    for key in ["format", "num_fmt"] {
        if let Some(v) = src.get(key).filter(|v| !v.is_null()) {
            *any_set = true;
            let s = v.as_str().ok_or_else(|| format!("{key} 需要文本"))?;
            out.num_fmt = (!s.trim().is_empty()).then(|| s.to_owned());
            break;
        }
    }
    for key in ["font", "font_name"] {
        if let Some(v) = src.get(key).filter(|v| !v.is_null()) {
            *any_set = true;
            let s = v.as_str().ok_or_else(|| format!("{key} 需要文本"))?;
            out.font = (!s.trim().is_empty()).then(|| s.to_owned());
            break;
        }
    }
    for key in ["border_hex", "border"] {
        if src.get(key).is_some_and(|v| !v.is_null()) {
            *any_set = true;
            out.border = opt_color(src, key)?.map(|rgb| DxfBorder {
                sides: [
                    Some(("thin".to_owned(), rgb)),
                    Some(("thin".to_owned(), rgb)),
                    Some(("thin".to_owned(), rgb)),
                    Some(("thin".to_owned(), rgb)),
                ],
            });
            break;
        }
    }
    Ok(())
}

const DXF_KEYS: [&str; 12] = [
    "fill_hex", "fill", "font_hex", "font_color", "color", "bold", "italic", "format", "num_fmt",
    "font", "font_name", "border_hex",
];

fn parse_dxf(args: &JsonValue) -> Result<Dxf, String> {
    let mut out = Dxf::default();
    let mut any_set = false;
    if let Some(obj) = args.get("dxf")
        && !obj.is_null()
    {
        let fields = obj.as_object().ok_or("dxf 应为格式对象")?;
        // Unread, such a key would leave the default red highlight in its place.
        if let Some(key) = fields.iter().find_map(|(key, v)| {
            (!v.is_null() && key != "border" && !DXF_KEYS.contains(&key.as_str())).then_some(key)
        }) {
            return Err(format!("dxf 不支持 {key}，可用：{}", DXF_KEYS.join("、")));
        }
        apply_dxf_fields(obj, &mut out, &mut any_set)?;
    }
    apply_dxf_fields(args, &mut out, &mut any_set)?;
    if !any_set {
        return Ok(default_highlight_dxf());
    }
    Ok(out)
}

fn parse_cfvo_kind(raw: &str, field: &str) -> Result<CfvoKind, String> {
    match raw {
        "min" => Ok(CfvoKind::Min),
        "max" => Ok(CfvoKind::Max),
        "num" | "number" => Ok(CfvoKind::Num),
        "percent" => Ok(CfvoKind::Percent),
        "percentile" => Ok(CfvoKind::Percentile),
        "formula" => Ok(CfvoKind::Formula),
        _ => Err(format!("不支持的 {field} 阈值类型：{raw}")),
    }
}

fn parse_cfvo_pair(
    args: &JsonValue,
    type_key: &str,
    val_key: &str,
    default: Cfvo,
) -> Result<Cfvo, String> {
    let ty_val = args.get(type_key).filter(|v| !v.is_null());
    let val_val = args.get(val_key).filter(|v| !v.is_null());
    if ty_val.is_none() && val_val.is_none() {
        return Ok(default);
    }
    let kind = if let Some(tv) = ty_val {
        let s = tv.as_str().ok_or_else(|| format!("{type_key} 应为文本"))?;
        parse_cfvo_kind(s.trim(), type_key)?
    } else if val_val.and_then(JsonValue::as_str).is_some_and(|s| s.trim().starts_with('=')) {
        CfvoKind::Formula
    } else if matches!(default.kind, CfvoKind::Min | CfvoKind::Max) {
        CfvoKind::Num
    } else {
        default.kind
    };
    match kind {
        CfvoKind::Min => Ok(Cfvo::min()),
        CfvoKind::Max => Ok(Cfvo::max()),
        CfvoKind::Formula => {
            let f = val_val
                .and_then(JsonValue::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| format!("{type_key}=formula 时需要公式 {val_key}"))?;
            Ok(Cfvo {
                exclusive: false,
                kind: CfvoKind::Formula,
                val: 0.0,
                formula: f.to_owned(),
            })
        }
        CfvoKind::Num | CfvoKind::Percent | CfvoKind::Percentile => {
            let v = match val_val {
                Some(vv) => finite_number(vv, val_key)?,
                None if kind == default.kind => default.val,
                None => return Err(format!("{type_key} 需要数值 {val_key}")),
            };
            if matches!(kind, CfvoKind::Percent | CfvoKind::Percentile) && !(0.0..=100.0).contains(&v)
            {
                return Err(format!("{val_key} 百分比/分位值应在 0..=100 之间"));
            }
            Ok(Cfvo::new(kind, v))
        }
    }
}

fn parse_cfvo_item(v: &JsonValue, idx: usize) -> Result<Cfvo, String> {
    if let Some(obj) = v.as_object() {
        let ty = obj
            .get("type")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("thresholds[{idx}] 缺少 type"))?;
        let kind = parse_cfvo_kind(ty.trim(), "thresholds[].type")?;
        let exclusive = obj
            .get("exclusive")
            .filter(|v| !v.is_null())
            .map(|b| b.as_bool().ok_or_else(|| format!("thresholds[{idx}].exclusive 需要布尔值")))
            .transpose()?
            .unwrap_or(false);
        let val_node = obj
            .get("val")
            .filter(|x| !x.is_null())
            .or_else(|| obj.get("value").filter(|x| !x.is_null()));
        let mut cfvo = match kind {
            CfvoKind::Min => Cfvo::min(),
            CfvoKind::Max => Cfvo::max(),
            CfvoKind::Formula => {
                let f = val_node
                    .or_else(|| obj.get("formula").filter(|x| !x.is_null()))
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| format!("thresholds[{idx}] 公式类型缺少 val/formula"))?;
                Cfvo {
                    exclusive: false,
                    kind: CfvoKind::Formula,
                    val: 0.0,
                    formula: f.to_owned(),
                }
            }
            CfvoKind::Num | CfvoKind::Percent | CfvoKind::Percentile => {
                let n = val_node
                    .ok_or_else(|| format!("thresholds[{idx}] 缺少数值 val"))
                    .and_then(|vv| finite_number(vv, "thresholds[].val"))?;
                if matches!(kind, CfvoKind::Percent | CfvoKind::Percentile)
                    && !(0.0..=100.0).contains(&n)
                {
                    return Err(format!("thresholds[{idx}] 百分比/分位值应在 0..=100 之间"));
                }
                Cfvo::new(kind, n)
            }
        };
        cfvo.exclusive = exclusive;
        Ok(cfvo)
    } else if let Some(n) = v.as_f64().filter(|n| n.is_finite()) {
        Ok(Cfvo::new(CfvoKind::Percent, n.clamp(0.0, 100.0)))
    } else {
        Err(format!("thresholds[{idx}] 应为阈值对象 {{type, val}}"))
    }
}

fn parse_cf_op(raw: &str) -> Result<CfOp, String> {
    match raw {
        "gt" | "greater" | "greater_than" | "greaterThan" => Ok(CfOp::Greater),
        "lt" | "less" | "less_than" | "lessThan" => Ok(CfOp::Less),
        "ge" | "gte" | "greater_equal" | "greater_than_or_equal" | "greaterThanOrEqual" => {
            Ok(CfOp::GreaterEq)
        }
        "le" | "lte" | "less_equal" | "less_than_or_equal" | "lessThanOrEqual" => Ok(CfOp::LessEq),
        "eq" | "equal" => Ok(CfOp::Equal),
        "ne" | "neq" | "not_equal" | "notEqual" => Ok(CfOp::NotEqual),
        "between" => Ok(CfOp::Between),
        "not_between" | "notBetween" => Ok(CfOp::NotBetween),
        _ => Err(format!("不支持的条件格式比较运算符：{raw}")),
    }
}

fn parse_text_op(raw: &str) -> Result<TextOp, String> {
    match raw {
        "contains" | "containsText" => Ok(TextOp::Contains),
        "not_contains" | "notContains" | "notContainsText" => Ok(TextOp::NotContains),
        "begins_with" | "beginsWith" | "begins" => Ok(TextOp::BeginsWith),
        "ends_with" | "endsWith" | "ends" => Ok(TextOp::EndsWith),
        _ => Err(format!("不支持的文本条件运算符：{raw}")),
    }
}

fn parse_time_period(raw: &str) -> Result<TimePeriod, String> {
    if let Some(p) = TimePeriod::from_ooxml(raw) {
        return Ok(p);
    }
    match raw {
        "last_7_days" => Ok(TimePeriod::Last7Days),
        "this_week" => Ok(TimePeriod::ThisWeek),
        "last_week" => Ok(TimePeriod::LastWeek),
        "next_week" => Ok(TimePeriod::NextWeek),
        "this_month" => Ok(TimePeriod::ThisMonth),
        "last_month" => Ok(TimePeriod::LastMonth),
        "next_month" => Ok(TimePeriod::NextMonth),
        _ => Err(format!("不支持的日期区间：{raw}")),
    }
}

fn parse_cmp_op(raw: &str) -> Result<CmpOp, String> {
    match raw {
        "equal" | "eq" => Ok(CmpOp::Eq),
        "not_equal" | "notEqual" | "ne" => Ok(CmpOp::Ne),
        "greater" | "greaterThan" | "gt" => Ok(CmpOp::Gt),
        "less" | "lessThan" | "lt" => Ok(CmpOp::Lt),
        "greater_equal" | "greaterThanOrEqual" | "ge" => Ok(CmpOp::Ge),
        "less_equal" | "lessThanOrEqual" | "le" => Ok(CmpOp::Le),
        "contains" => Ok(CmpOp::Contains),
        "not_contains" | "notContains" => Ok(CmpOp::NotContains),
        "begins" | "begins_with" | "beginsWith" => Ok(CmpOp::Begins),
        "ends" | "ends_with" | "endsWith" => Ok(CmpOp::Ends),
        _ => Err("无效筛选比较符".into()),
    }
}

fn parse_dynamic_filter(raw: &str) -> Result<DynamicFilter, String> {
    if let Some(d) = DynamicFilter::from_ooxml(raw) {
        return Ok(d);
    }
    match raw {
        "above_average" => Ok(DynamicFilter::AboveAverage),
        "below_average" => Ok(DynamicFilter::BelowAverage),
        "today" => Ok(DynamicFilter::Today),
        "yesterday" => Ok(DynamicFilter::Yesterday),
        "tomorrow" => Ok(DynamicFilter::Tomorrow),
        "this_week" => Ok(DynamicFilter::ThisWeek),
        "last_week" => Ok(DynamicFilter::LastWeek),
        "next_week" => Ok(DynamicFilter::NextWeek),
        "this_month" => Ok(DynamicFilter::ThisMonth),
        "last_month" => Ok(DynamicFilter::LastMonth),
        "next_month" => Ok(DynamicFilter::NextMonth),
        "this_year" => Ok(DynamicFilter::ThisYear),
        "last_year" => Ok(DynamicFilter::LastYear),
        "next_year" => Ok(DynamicFilter::NextYear),
        _ => Err(format!("不支持的动态筛选条件：{raw}")),
    }
}

fn filter_plan(sh: &Sheet, rect: Region, args: &JsonValue) -> Result<RulePlan, String> {
    let op = text(args, "operation")?;
    let target_table = sh.tables.iter().any(|t| t.filter_range() == Some(rect));
    if !target_table && sh.tables.iter().any(|t| intersects(t.range, rect)) {
        return Err("表格筛选范围必须与表头和数据行完全一致，不含汇总行".into());
    }
    if !target_table && sh.filter.as_ref().is_some_and(|f| f.range != rect &&
        !sh.tables.iter().any(|t| t.filter_range() == Some(f.range))) {
        return Err("已有筛选器使用另一范围；请明确移除原范围的筛选后再创建".into());
    }
    if op == "remove" {
        return Ok(RulePlan::Filter(None));
    }
    if rect.0 == rect.2 {
        return Err("筛选范围必须包含表头和数据行".into());
    }
    if op == "enable" {
        let f = sh
            .filter_for_range(rect)
            .cloned()
            .unwrap_or_else(|| Filter::new(rect.0, rect.1, rect.2, rect.3));
        return Ok(RulePlan::Filter(Some(f)));
    }
    let column = text(args, "column")?;
    if !column.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err("column 应为绝对列字母".into());
    }
    let (_, c) = super::super::checked_address(&format!("{column}1")).ok_or("列号无效")?;
    if !(rect.1..=rect.3).contains(&c) {
        return Err("筛选列不在指定范围内".into());
    }
    if op == "clear_column" && sh.filter_for_range(rect).is_none() {
        return Ok(RulePlan::Filter(None));
    }
    let mut f = sh
        .filter_for_range(rect)
        .cloned()
        .unwrap_or_else(|| Filter::new(rect.0, rect.1, rect.2, rect.3));
    f.clear_col_all(c);
    match op {
        "values" => {
            f.allows
                .insert(c, strings(args, "values")?.into_iter().collect());
        }
        "compare" => {
            let value = args
                .get("value")
                .and_then(JsonValue::as_str)
                .ok_or("需要比较值 value")?;
            let op_str = text(args, "operator")?;
            let has_second_cond = args.get("operator2").is_some_and(|v| !v.is_null());
            if !has_second_cond && args.get("value2").is_some_and(|v| !v.is_null()) {
                return Err("提供 value2 时必须同时指定 operator2".into());
            }
            let condition = if op_str == "between" {
                if has_second_cond {
                    return Err("between 比较不能再附加 operator2 复合条件".into());
                }
                Criterion::between(value, text(args, "second")?)
            } else {
                let op1 = parse_cmp_op(op_str)?;
                if has_second_cond {
                    let op2_str = text(args, "operator2")?;
                    if op2_str == "between" {
                        return Err("operator2 不支持 between".into());
                    }
                    let op2 = parse_cmp_op(op2_str)?;
                    let val2 = args
                        .get("value2")
                        .and_then(JsonValue::as_str)
                        .ok_or("需要第二比较值 value2")?;
                    let and_op = boolean(args, "and_op", true)?;
                    Criterion::compound(op1, value, and_op, op2, val2)
                } else {
                    Criterion::new(op1, value)
                }
            };
            f.criteria.insert(c, condition);
        }
        "color" => {
            let has_fill = args.get("fill_hex").is_some();
            let has_font = args.get("font_hex").is_some_and(|v| !v.is_null());
            if has_fill && has_font {
                return Err("颜色筛选不能同时指定 fill_hex 和 font_hex".into());
            }
            if !has_fill && !has_font {
                return Err("颜色筛选需要指定 fill_hex 或 font_hex".into());
            }
            let cf = if has_fill {
                ColorFilter::Fill(opt_color(args, "fill_hex")?)
            } else {
                let rgb = opt_color(args, "font_hex")?
                    .ok_or("font_hex 应为 #RRGGBB")?;
                ColorFilter::Font(rgb)
            };
            f.color_filters.insert(c, cf);
        }
        "top" => {
            let top = boolean(args, "top", true)?;
            let percent = boolean(args, "percent", false)?;
            let count = match args.get("count").filter(|v| !v.is_null()) {
                None => 10u32,
                Some(v) => {
                    let raw = v
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n >= 1)
                        .ok_or("count 应为正整数")?;
                    let limit = TopFilter::max_count(percent);
                    if raw > limit {
                        return Err(format!("count 超出上限（最大 {limit}）"));
                    }
                    raw
                }
            };
            f.top_filters.insert(
                c,
                TopFilter {
                    top,
                    count,
                    percent,
                }
                .normalized(),
            );
        }
        "dynamic" => {
            let dyn_raw = args
                .get("dynamic")
                .filter(|v| !v.is_null())
                .or_else(|| args.get("filter").filter(|v| !v.is_null()))
                .or_else(|| args.get("period").filter(|v| !v.is_null()))
                .or_else(|| args.get("operator").filter(|v| !v.is_null()))
                .and_then(JsonValue::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or("缺少动态筛选条件 dynamic")?;
            let df = parse_dynamic_filter(dyn_raw.trim())?;
            f.dynamic_filters.insert(c, df);
        }
        "clear_column" => {}
        _ => return Err("未知筛选操作".into()),
    }
    Ok(RulePlan::Filter(Some(f)))
}

fn parse_option_colors(args: &JsonValue) -> Result<Vec<(String, [u8; 3])>, String> {
    let Some(v) = args.get("option_colors") else {
        return Ok(Vec::new());
    };
    if v.is_null() {
        return Ok(Vec::new());
    }
    let mut out: Vec<(String, [u8; 3])> = Vec::new();
    if let Some(map) = v.as_object() {
        for (label, col_v) in map {
            let key = label.trim();
            if key.is_empty() {
                return Err("option_colors 选项名不能为空".into());
            }
            let hex = col_v
                .as_str()
                .ok_or_else(|| format!("option_colors[{key}] 应为 #RRGGBB"))?;
            let rgb = parse_hex_rgb(hex, "option_colors")?;
            if !out.iter().any(|(k, _)| k == key) {
                out.push((key.to_owned(), rgb));
            }
        }
        return Ok(out);
    }
    if let Some(arr) = v.as_array() {
        for (idx, item) in arr.iter().enumerate() {
            let obj = item
                .as_object()
                .ok_or_else(|| format!("option_colors[{idx}] 应为 {{option, color_hex}} 对象"))?;
            let label = obj
                .get("option")
                .filter(|v| !v.is_null())
                .or_else(|| obj.get("label").filter(|v| !v.is_null()))
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("option_colors[{idx}] 缺少 option"))?;
            let hex = obj
                .get("color_hex")
                .filter(|v| !v.is_null())
                .or_else(|| obj.get("color").filter(|v| !v.is_null()))
                .and_then(JsonValue::as_str)
                .ok_or_else(|| format!("option_colors[{idx}] 缺少 color_hex"))?;
            let rgb = parse_hex_rgb(hex, "option_colors[].color_hex")?;
            if !out.iter().any(|(k, _)| k == label) {
                out.push((label.to_owned(), rgb));
            }
        }
        return Ok(out);
    }
    Err("option_colors 应为 {选项: \"#RRGGBB\"} 映射或 [{option, color_hex}] 数组".into())
}

fn parse_dv_kind(name: &str) -> Option<DvKind> {
    match name {
        "text_length" => Some(DvKind::TextLength),
        "any" | "none" => Some(DvKind::Any),
        _ => {
            let k = DvKind::from_xml(name);
            (k.to_xml() == name).then_some(k)
        }
    }
}

fn parse_dv_op(name: &str) -> Option<DvOp> {
    match name {
        "not_between" => Some(DvOp::NotBetween),
        "not_equal" | "ne" => Some(DvOp::NotEqual),
        "greater" | "greater_than" | "gt" => Some(DvOp::Greater),
        "less" | "less_than" | "lt" => Some(DvOp::Less),
        "greater_equal" | "greater_than_or_equal" | "ge" => Some(DvOp::GreaterEq),
        "less_equal" | "less_than_or_equal" | "le" => Some(DvOp::LessEq),
        "eq" => Some(DvOp::Equal),
        _ => {
            let op = DvOp::from_xml(name);
            (op.to_xml() == name).then_some(op)
        }
    }
}

fn parse_dv_error_style(raw: &str) -> Result<DvStyle, String> {
    match raw {
        "stop" => Ok(DvStyle::Stop),
        "warning" => Ok(DvStyle::Warning),
        "information" | "info" => Ok(DvStyle::Information),
        _ => Err("error_style 仅支持 stop/warning/information".into()),
    }
}

fn resolve_sheet_by_name(wb: &Workbook, name: &str) -> Result<usize, String> {
    wb.sheets
        .iter()
        .position(|s| s.name.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(|| format!("未找到工作表「{name}」"))
}

fn cascade_validation_plan(
    wb: &Workbook,
    si: usize,
    rect: Region,
    args: &JsonValue,
) -> Result<RulePlan, String> {
    let source_sheet = match args.get("source_sheet").and_then(JsonValue::as_str) {
        Some(name) if !name.trim().is_empty() => resolve_sheet_by_name(wb, name)?,
        _ => si,
    };
    let source_rect = match args.get("source_range").and_then(JsonValue::as_str) {
        Some(s) if !s.trim().is_empty() => {
            parse_a1_range(s).ok_or("source_range 应为有效的 A1 区域")?
        }
        _ => rect,
    };
    let target_arr = args
        .get("target_ranges")
        .and_then(JsonValue::as_array)
        .filter(|a| a.len() == 2 || a.len() == 3)
        .ok_or("多级联动需要 target_ranges（含 2 或 3 个单列 A1 范围，如 [\"E2:E100\", \"F2:F100\"]）")?;
    let mut targets = Vec::with_capacity(target_arr.len());
    for (idx, item) in target_arr.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| format!("target_ranges[{idx}] 应为 A1 范围字符串"))?;
        let r = parse_a1_range(s)
            .ok_or_else(|| format!("target_ranges[{idx}] 格式无效：{s}"))?;
        targets.push(r);
    }
    let layout = args
        .get("layout")
        .and_then(JsonValue::as_str)
        .unwrap_or("detail");
    let tree = match layout {
        "detail" | "detail_columns" => {
            let has_header = boolean(args, "has_header", true)?;
            let col_span = source_rect.3.saturating_sub(source_rect.1) + 1;
            let want_levels = targets.len() as u32;
            if col_span < want_levels {
                return Err(format!("数据源至少需要 {want_levels} 列以构建 {want_levels} 级联动"));
            }
            let spec = DetailSourceSpec {
                sheet: source_sheet,
                rect: source_rect,
                has_header,
                col_l1: source_rect.1,
                col_l2: source_rect.1 + 1,
                col_l3: (want_levels >= 3).then_some(source_rect.1 + 2),
            };
            build_tree_from_detail(wb, &spec)?
        }
        "grouped" | "grouped_columns" => {
            let rect_l23 = if let Some(s23) = args.get("source_l23_range").and_then(JsonValue::as_str)
                && !s23.trim().is_empty()
            {
                let sh23 = match args.get("source_l23_sheet").and_then(JsonValue::as_str) {
                    Some(n) if !n.trim().is_empty() => resolve_sheet_by_name(wb, n)?,
                    _ => source_sheet,
                };
                let r23 = parse_a1_range(s23).ok_or("source_l23_range 应为有效的 A1 区域")?;
                Some((sh23, r23))
            } else {
                None
            };
            let spec = GroupedSourceSpec {
                sheet: source_sheet,
                rect_l12: source_rect,
                rect_l23,
            };
            build_tree_from_grouped(wb, &spec)?
        }
        _ => return Err("cascade layout 仅支持 detail 或 grouped".into()),
    };

    let helper_mode = args
        .get("helper_mode")
        .and_then(JsonValue::as_str)
        .unwrap_or("hidden_sheet");
    let helper = match helper_mode {
        "hidden_sheet" => {
            let preferred = args
                .get("helper_sheet")
                .and_then(JsonValue::as_str)
                .unwrap_or("联动数据");
            CascadeHelperPlacement::NewHiddenSheet {
                name: allocate_helper_sheet_name(wb, preferred),
            }
        }
        "visible_sheet" => {
            let preferred = args
                .get("helper_sheet")
                .and_then(JsonValue::as_str)
                .unwrap_or("联动数据");
            CascadeHelperPlacement::NewVisibleSheet {
                name: allocate_helper_sheet_name(wb, preferred),
            }
        }
        "existing_area" => {
            let h_sheet = match args.get("helper_sheet").and_then(JsonValue::as_str) {
                Some(n) if !n.trim().is_empty() => resolve_sheet_by_name(wb, n)?,
                _ => si,
            };
            let start_str = text(args, "helper_start")?;
            let (sr, sc) = parse_a1_cell(start_str).ok_or("helper_start 应为单个 A1 单元格地址")?;
            CascadeHelperPlacement::ExistingArea {
                sheet: h_sheet,
                start_row: sr,
                start_col: sc,
                allow_overwrite: boolean(args, "allow_overwrite", false)?,
            }
        }
        _ => return Err("helper_mode 仅支持 hidden_sheet/visible_sheet/existing_area".into()),
    };

    let opts = CascadeApplyOptions {
        target_sheet: si,
        range_l1: targets[0],
        range_l2: targets[1],
        range_l3: targets.get(2).copied(),
        helper,
        cascade_clear: boolean(args, "cascade_clear", true)?,
        pill_style: boolean(args, "pill_style", false)?,
        allow_blank: boolean(args, "allow_blank", true)?,
        show_dropdown: boolean(args, "show_dropdown", true)?,
    };
    let (intent, preview) = plan_cascade_validation(wb, &tree, &opts)?;
    if let CascadeHelperWrite::WriteArea(batch) = &intent.helper {
        let helper = wb.sheets.get(batch.sheet).ok_or("辅助数据工作表不存在")?;
        crate::ai_agent::ensure_table_headers_kept(
            helper,
            batch.writes.iter().filter_map(|w| Some((w.row, w.col, w.cell.as_ref()?))),
        )?;
    }
    Ok(RulePlan::CascadeValidation {
        intent: Box::new(intent),
        preview,
    })
}

fn validation_plan(
    wb: &Workbook,
    si: usize,
    rect: Region,
    args: &JsonValue,
) -> Result<RulePlan, String> {
    let name = text(args, "kind")?;
    if name == "clear" {
        return Ok(RulePlan::Validation(None));
    }
    if name == "cascade" {
        return cascade_validation_plan(wb, si, rect, args);
    }
    let kind = parse_dv_kind(name).ok_or("不支持的数据验证类型")?;
    let op_name = args
        .get("operator")
        .filter(|v| !v.is_null())
        .map(|_| text(args, "operator"))
        .transpose()?
        .unwrap_or("between");
    let op = parse_dv_op(op_name).ok_or("不支持的数据验证运算符")?;
    let f1 = if kind == DvKind::Any {
        String::new()
    } else if args.get("items").is_some_and(|v| !v.is_null()) {
        if kind != DvKind::List || args.get("formula1").is_some_and(|v| !v.is_null()) {
            return Err("静态 items 仅适用于不带 formula1 的列表验证".into());
        }
        let items = strings(args, "items")?;
        if items.is_empty()
            || items
                .iter()
                .any(|s| s.is_empty() || s.contains([',', '"', '\r', '\n']))
        {
            return Err("内联列表需要非空值；带逗号、引号或换行的选项请使用区域引用".into());
        }
        let joined = items.join(",");
        if joined.encode_utf16().count() > 255 {
            return Err("内联列表超过 Excel 255 字符限制，请使用区域引用".into());
        }
        format!("\"{joined}\"")
    } else {
        let raw = scalar_text(args, "formula1")?.ok_or("缺少或无效的 formula1")?;
        let literals = !matches!(kind, DvKind::List | DvKind::Custom);
        validation_operand(wb, &raw, literals).map_err(|e| {
            if kind == DvKind::List { format!("{e}（固定选项请用 items）") } else { e }
        })?;
        raw
    };
    let f2 = if !matches!(kind, DvKind::Any | DvKind::List | DvKind::Custom)
        && matches!(op, DvOp::Between | DvOp::NotBetween)
    {
        let raw = scalar_text(args, "formula2")?.ok_or("缺少或无效的 formula2")?;
        validation_operand(wb, &raw, true)?;
        raw
    } else {
        String::new()
    };
    let multi_select = boolean(args, "multi_select", false)?;
    if multi_select && kind != DvKind::List {
        return Err("多选只适用于列表验证".into());
    }
    let pill_style = boolean(args, "pill_style", false)?;
    if pill_style && kind != DvKind::List {
        return Err("彩色胶囊样式仅适用于列表验证".into());
    }
    let option_colors = parse_option_colors(args)?;
    if !option_colors.is_empty() && kind != DvKind::List {
        return Err("选项配色仅适用于列表验证".into());
    }
    let cascade_clear = boolean(args, "cascade_clear", false)?;
    if cascade_clear && kind != DvKind::List {
        return Err("级联清空仅适用于列表验证".into());
    }
    let defaults = DataValidation::default();
    let error_style = match args.get("error_style").filter(|v| !v.is_null()) {
        Some(_) => parse_dv_error_style(text(args, "error_style")?)?,
        None => defaults.error_style,
    };
    let show_prompt = boolean(args, "show_prompt", defaults.show_prompt)?;
    let prompt_title = opt_string(args, "prompt_title")?.unwrap_or(defaults.prompt_title);
    let prompt_msg = opt_string(args, "prompt_msg")?.unwrap_or(defaults.prompt_msg);
    if kind == DvKind::Any && prompt_title.is_empty() && prompt_msg.is_empty() {
        return Err("any 类型验证需提供 prompt_title 或 prompt_msg；清除验证请用 kind=\"clear\"".into());
    }
    let show_error = boolean(args, "show_error", defaults.show_error)?;
    let error_title = opt_string(args, "error_title")?.unwrap_or(defaults.error_title);
    let error_msg = opt_string(args, "error_msg")?.unwrap_or(defaults.error_msg);
    let show_dropdown = boolean(args, "show_dropdown", defaults.show_dropdown)?;
    Ok(RulePlan::Validation(Some(DataValidation {
        ranges: Vec::new(),
        kind,
        op,
        f1,
        f2,
        multi_select,
        allow_blank: boolean(args, "allow_blank", true)?,
        show_dropdown,
        pill_style,
        option_colors,
        cascade_clear,
        error_style,
        show_error,
        show_prompt,
        error_title,
        error_msg,
        prompt_title,
        prompt_msg,
    })))
}

fn parse_ooxml_icon_set(raw: &str) -> Result<(&'static str, usize), String> {
    const VALID: &[(&str, usize)] = &[
        ("3Arrows", 3),
        ("3ArrowsGray", 3),
        ("3Flags", 3),
        ("3TrafficLights1", 3),
        ("3TrafficLights2", 3),
        ("3Signs", 3),
        ("3Symbols", 3),
        ("3Symbols2", 3),
        ("3Stars", 3),
        ("3Triangles", 3),
        ("4Arrows", 4),
        ("4ArrowsGray", 4),
        ("4RedToBlack", 4),
        ("4Rating", 4),
        ("4TrafficLights", 4),
        ("5Arrows", 5),
        ("5ArrowsGray", 5),
        ("5Rating", 5),
        ("5Quarters", 5),
        ("5Boxes", 5),
    ];
    let trimmed = raw.trim();
    VALID
        .iter()
        .copied()
        .find(|&(name, _)| name == trimmed)
        .ok_or_else(|| format!("不支持的 OOXML 图标集名称：{trimmed}"))
}

fn conditional_plan(wb: &Workbook, args: &JsonValue) -> Result<RulePlan, String> {
    let op = text(args, "operation")?;
    if op == "clear" {
        return Ok(RulePlan::Conditional(ConditionalPlan::ClearRange));
    }
    if op == "clear_sheet" {
        return Ok(RulePlan::Conditional(ConditionalPlan::ClearSheet));
    }
    let stop = if args.get("stop_if_true").is_some_and(|v| !v.is_null()) {
        boolean(args, "stop_if_true", false)?
    } else if args.get("stop").is_some_and(|v| !v.is_null()) {
        boolean(args, "stop", false)?
    } else {
        false
    };
    let (kind, dxf) = match op {
        "data_bar" => {
            let bar_color = if args.get("high_color").is_some_and(|v| !v.is_null()) {
                color(args, "high_color", [71, 136, 217])?
            } else if args.get("color").is_some_and(|v| !v.is_null()) {
                color(args, "color", [71, 136, 217])?
            } else {
                [71, 136, 217]
            };
            let neg_color = if args.get("neg_color").is_some() {
                opt_color(args, "neg_color")?
            } else {
                Some([220, 53, 69])
            };
            let show_value = boolean(args, "show_value", true)?;
            let min = parse_cfvo_pair(args, "min_type", "min_val", Cfvo::min())?;
            let max = parse_cfvo_pair(args, "max_type", "max_val", Cfvo::max())?;
            (
                CfKind::Bar {
                    color: bar_color,
                    neg_color,
                    min,
                    max,
                    show_value,
                },
                None,
            )
        }
        "color_scale" => {
            let two_color_flag = boolean(args, "two_color", false)?;
            let points_count = match args.get("points").filter(|v| !v.is_null()) {
                None => None,
                Some(v) => match v.as_u64() {
                    Some(2) => Some(2),
                    Some(3) => Some(3),
                    _ => return Err("points 仅支持 2 或 3".into()),
                },
            };
            let has_mid = args.get("mid_color").is_some_and(|v| !v.is_null())
                || args.get("mid_type").is_some_and(|v| !v.is_null());
            let is_two_color = !has_mid && (two_color_flag || points_count == Some(2));
            let low_cfvo = parse_cfvo_pair(args, "low_type", "low_val", Cfvo::min())?;
            let high_cfvo = parse_cfvo_pair(args, "high_type", "high_val", Cfvo::max())?;
            let low_rgb = color(args, "low_color", [248, 105, 107])?;
            let high_rgb = color(args, "high_color", [99, 190, 123])?;
            let points = if is_two_color {
                vec![(low_cfvo, low_rgb), (high_cfvo, high_rgb)]
            } else {
                let mid_cfvo = parse_cfvo_pair(
                    args,
                    "mid_type",
                    "mid_val",
                    Cfvo::new(CfvoKind::Percentile, 50.0),
                )?;
                let mid_rgb = color(args, "mid_color", [255, 235, 132])?;
                vec![(low_cfvo, low_rgb), (mid_cfvo, mid_rgb), (high_cfvo, high_rgb)]
            };
            (CfKind::Scale { points }, None)
        }
        "icon_set" => {
            let set_raw = args
                .get("set")
                .filter(|v| !v.is_null())
                .map(|_| text(args, "set"))
                .transpose()?
                .unwrap_or("3TrafficLights1");
            let (set, levels_usize) = parse_ooxml_icon_set(set_raw)?;
            let reverse = boolean(args, "reverse", false)?;
            let show_value = boolean(args, "show_value", true)?;
            let thresholds = if let Some(arr) = args.get("thresholds").filter(|v| !v.is_null()) {
                let items = arr
                    .as_array()
                    .ok_or("thresholds 应为阈值数组")?;
                let mut parsed = Vec::with_capacity(levels_usize);
                if items.len() == levels_usize.saturating_sub(1) {
                    parsed.push(Cfvo::min());
                } else if items.len() != levels_usize {
                    return Err(format!(
                        "图标集 {set} 需要 {levels_usize} 个阈值（或 {} 个分界阈值）",
                        levels_usize.saturating_sub(1)
                    ));
                }
                for (i, item) in items.iter().enumerate() {
                    parsed.push(parse_cfvo_item(item, i)?);
                }
                parsed
            } else {
                let mut th = vec![Cfvo::min()];
                for i in 1..levels_usize {
                    th.push(Cfvo::new(
                        CfvoKind::Percent,
                        (i as f64) * 100.0 / (levels_usize as f64),
                    ));
                }
                th
            };
            (
                CfKind::IconSet {
                    set: set.to_owned(),
                    reverse,
                    thresholds,
                    show_value,
                },
                None,
            )
        }
        "cell_is" => {
            let cmp = parse_cf_op(text(args, "operator")?)?;
            let operand = |formula: &str, value: &str, missing: &str| -> Result<String, String> {
                if let Some(raw) = scalar_text(args, formula)? {
                    return rule_operand(wb, &raw, true);
                }
                let raw = scalar_text(args, value)?.ok_or(missing)?;
                rule_operand(wb, &raw, false)
            };
            let a = operand("formula1", "value", "cell_is 需要 formula1 或 value")?;
            let b = if matches!(cmp, CfOp::Between | CfOp::NotBetween) {
                operand("formula2", "second", "between / not_between 需要 formula2 或 second")?
            } else {
                String::new()
            };
            (
                CfKind::CellIs {
                    op: cmp,
                    a,
                    b,
                    dxf: 0,
                },
                Some(parse_dxf(args)?),
            )
        }
        "text_match" => {
            let text_op = match args.get("operator").filter(|v| !v.is_null()) {
                Some(_) => parse_text_op(text(args, "operator")?)?,
                None => TextOp::Contains,
            };
            let needle = args
                .get("text")
                .filter(|v| !v.is_null())
                .or_else(|| args.get("value").filter(|v| !v.is_null()))
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
                .ok_or("text_match 需要非空 text")?;
            (
                CfKind::TextMatch {
                    op: text_op,
                    text: needle.to_owned(),
                    dxf: 0,
                },
                Some(parse_dxf(args)?),
            )
        }
        "time_period" => {
            let period = parse_time_period(text(args, "period")?)?;
            (CfKind::TimePeriod { period, dxf: 0 }, Some(parse_dxf(args)?))
        }
        "blanks" => (CfKind::Blanks { blank: true, dxf: 0 }, Some(parse_dxf(args)?)),
        "not_blanks" => (
            CfKind::Blanks {
                blank: false,
                dxf: 0,
            },
            Some(parse_dxf(args)?),
        ),
        "errors" => (CfKind::Errors { error: true, dxf: 0 }, Some(parse_dxf(args)?)),
        "not_errors" => (
            CfKind::Errors {
                error: false,
                dxf: 0,
            },
            Some(parse_dxf(args)?),
        ),
        "duplicate" => (CfKind::Dup { unique: false, dxf: 0 }, Some(parse_dxf(args)?)),
        "unique" => (CfKind::Dup { unique: true, dxf: 0 }, Some(parse_dxf(args)?)),
        "above_average" | "below_average" => {
            let above = op == "above_average";
            let equal = boolean(args, "equal", false)?;
            let std_dev = match args.get("std_dev").filter(|v| !v.is_null()) {
                None => 0i32,
                Some(v) => {
                    let raw = v
                        .as_u64()
                        .and_then(|n| u8::try_from(n).ok())
                        .ok_or("std_dev 应为非负整数（0..=255）")?;
                    i32::from(raw)
                }
            };
            (
                CfKind::Avg {
                    above,
                    dxf: 0,
                    equal,
                    std_dev,
                },
                Some(parse_dxf(args)?),
            )
        }
        "top" | "bottom" => {
            let top = op == "top";
            let percent = boolean(args, "percent", false)?;
            let n = match args.get("n").filter(|v| !v.is_null()) {
                None => 10u32,
                Some(v) => {
                    let raw = v
                        .as_u64()
                        .and_then(|x| u32::try_from(x).ok())
                        .filter(|&x| x >= 1)
                        .ok_or("n 应为正整数")?;
                    if percent && raw > 100 {
                        return Err("百分比前/后项 n 应在 1..=100 之间".into());
                    }
                    raw
                }
            };
            (
                CfKind::Top {
                    top,
                    n,
                    percent,
                    dxf: 0,
                },
                Some(parse_dxf(args)?),
            )
        }
        "formula" => {
            let formula = text(args, "formula")?.to_owned();
            check_formula(wb, &formula)?;
            (CfKind::Expr { formula, dxf: 0 }, Some(parse_dxf(args)?))
        }
        _ => return Err("未知条件格式操作".into()),
    };
    let limits: Vec<&Cfvo> = match &kind {
        CfKind::Bar { min, max, .. } => vec![min, max],
        CfKind::Scale { points } => points.iter().map(|(limit, _)| limit).collect(),
        CfKind::IconSet { thresholds, .. } => thresholds.iter().collect(),
        _ => Vec::new(),
    };
    for limit in limits.into_iter().filter(|limit| limit.kind == CfvoKind::Formula) {
        check_formula(wb, &limit.formula)?;
    }
    Ok(RulePlan::Conditional(ConditionalPlan::Add {
        kind,
        dxf,
        stop,
    }))
}

pub(super) fn plan(
    wb: &Workbook,
    si: usize,
    name: &str,
    rect: Region,
    args: &JsonValue,
) -> Result<RulePlan, String> {
    let sh = wb.sheet(si);
    match name {
        "set_filter" => filter_plan(sh, rect, args),
        "set_validation" => validation_plan(wb, si, rect, args),
        "set_conditional_format" => conditional_plan(wb, args),
        _ => Err("未知规则".into()),
    }
}

fn intersects(a: Region, b: Region) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

fn filter_description(f: Option<&Filter>) -> String {
    let Some(f) = f else {
        return "无筛选器".into();
    };
    let mut columns = Vec::new();
    for (&col, values) in &f.allows {
        let mut values: Vec<_> = values.iter().map(String::as_str).collect();
        values.sort_unstable();
        let count = values.len();
        values.truncate(8);
        columns.push((col, format!("{} 个值 [{}]", count, values.join("、"))));
    }
    for (&col, rule) in &f.criteria {
        let base = if let Some(v2) = rule.val2.as_deref() {
            format!("{} {} 和 {}", rule.op.label(), rule.val, v2)
        } else {
            format!("{} {}", rule.op.label(), rule.val)
        };
        let desc = if let Some((is_and, op2, val2)) = &rule.second {
            format!(
                "{base} {} {} {val2}",
                if *is_and { "且" } else { "或" },
                op2.label()
            )
        } else {
            base
        };
        columns.push((col, desc));
    }
    for (&col, cf) in &f.color_filters {
        let desc = match cf {
            ColorFilter::Fill(Some(rgb)) => {
                format!("填充色 #{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
            }
            ColorFilter::Fill(None) => "无填充色".into(),
            ColorFilter::Font(rgb) => {
                format!("字体色 #{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
            }
        };
        columns.push((col, desc));
    }
    for (&col, tf) in &f.top_filters {
        let dir = if tf.top { "前" } else { "后" };
        let unit = if tf.percent { "%" } else { "项" };
        columns.push((col, format!("{dir} {}{unit}", tf.count)));
    }
    for (&col, df) in &f.dynamic_filters {
        columns.push((col, df.label().to_owned()));
    }
    columns.sort_unstable();
    let range_txt = super::range_label((f.range.0, f.range.1), (f.range.2, f.range.3));
    if columns.is_empty() {
        return format!("筛选 {range_txt}（已启用筛选箭头）");
    }
    let descriptions: Vec<_> = columns
        .into_iter()
        .map(|(c, v)| format!("{} {v}", sheetcore::model::col_label(c)))
        .collect();
    format!("筛选 {range_txt} {}", descriptions.join("；"))
}

impl RulePlan {
    /// Conditional formats and validation are sent through the ordered room edit queue.
    pub(super) fn uses_room_queue(&self) -> bool {
        matches!(self, Self::Conditional(_) | Self::Validation(_))
    }

    pub(super) fn summary(&self, sh: &Sheet, rect: Region) -> (String, String) {
        match self {
            Self::Filter(f) => (
                filter_description(sh.filter_for_range(rect)),
                filter_description(f.as_ref()),
            ),
            Self::Conditional(plan) => {
                let count: usize = match plan {
                    ConditionalPlan::ClearSheet => sh.cf.blocks.iter().map(|b| b.rules.len()).sum(),
                    _ => sh
                        .cf
                        .blocks
                        .iter()
                        .filter(|b| b.ranges.iter().any(|&r| intersects(r, rect)))
                        .map(|b| b.rules.len())
                        .sum(),
                };
                let desc = match plan {
                    ConditionalPlan::Add {
                        kind: CfKind::Scale { points },
                        ..
                    } => format!(
                        "添加色阶 {}",
                        points
                            .iter()
                            .map(|(_, c)| format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]))
                            .collect::<Vec<_>>()
                            .join(" → ")
                    ),
                    ConditionalPlan::Add {
                        kind: CfKind::Bar { color, .. },
                        ..
                    } => format!(
                        "添加 #{:02X}{:02X}{:02X} 数据条",
                        color[0], color[1], color[2]
                    ),
                    ConditionalPlan::Add { kind, .. } => format!("添加条件格式：{}", kind.describe()),
                    ConditionalPlan::ClearRange => "清除区域内条件格式".into(),
                    ConditionalPlan::ClearSheet => "清除整表条件格式".into(),
                };
                let prior = match plan {
                    ConditionalPlan::ClearSheet => format!("整表规则 {count} 条"),
                    _ => format!("相交规则 {count} 条"),
                };
                (prior, desc)
            }
            Self::Validation(rule) => {
                let describe = |d: &DataValidation| {
                    // Say when a rule stops refusing bad input.
                    let enforced = if !d.show_error {
                        "，不拦截错误输入".to_owned()
                    } else if d.error_style != DvStyle::Stop {
                        format!("，错误输入仅提示（{}）", d.error_style.label())
                    } else {
                        String::new()
                    };
                    format!(
                        "{}，多选：{}，允许空白：{}，{} {} {}{enforced}",
                        d.kind.label(),
                        if d.multi_select { "是" } else { "否" },
                        if d.allow_blank { "是" } else { "否" },
                        d.op.label(),
                        d.f1,
                        d.f2
                    )
                };
                let rules: Vec<_> = sh
                    .dv
                    .iter()
                    .filter(|d| d.ranges.iter().any(|&r| intersects(r, rect)))
                    .collect();
                let prior = if rules.is_empty() {
                    "无数据验证".into()
                } else {
                    format!(
                        "{} 条验证：{}",
                        rules.len(),
                        rules
                            .iter()
                            .take(4)
                            .map(|d| describe(d))
                            .collect::<Vec<_>>()
                            .join("；")
                    )
                };
                (
                    prior,
                    rule.as_ref()
                        .map(describe)
                        .unwrap_or_else(|| "清除验证".into()),
                )
            }
            Self::CascadeValidation { intent, preview } => {
                let levels = if preview.level3_formula.is_some() { 3 } else { 2 };
                let targets = &intent.dv_rects_to_clear;
                let replaced = sh
                    .dv
                    .iter()
                    .filter(|d| {
                        d.ranges.iter().any(|&r| targets.iter().any(|&target| intersects(r, target)))
                    })
                    .count();
                let places: Vec<_> = targets
                    .iter()
                    .map(|t| super::range_label((t.0, t.1), (t.2, t.3)))
                    .collect();
                (
                    if replaced == 0 {
                        "目标区域无数据验证".into()
                    } else {
                        format!("目标区域已有 {replaced} 条验证，将被替换")
                    },
                    format!(
                        "在 {} 设置 {levels} 级联动下拉（生成 {} 个名称，辅助区 {}×{}）",
                        places.join("、"),
                        preview.defined_name_count,
                        preview.helper_rows_needed,
                        preview.helper_cols_needed
                    ),
                )
            }
        }
    }

    /// The cells a linked dropdown is set on. The command's own range is its source list.
    pub(super) fn target_rects(&self) -> Option<&[Region]> {
        match self {
            Self::CascadeValidation { intent, .. } => Some(&intent.dv_rects_to_clear),
            _ => None,
        }
    }

    /// Filled cells the helper area of a linked dropdown would replace, and a
    /// sample of them.
    pub(super) fn helper_overwrites(
        &self,
        wb: &Workbook,
    ) -> Option<(usize, super::AiPendingPreview)> {
        let Self::CascadeValidation { intent, .. } = self else {
            return None;
        };
        let CascadeHelperWrite::WriteArea(batch) = &intent.helper else {
            return None;
        };
        let sheet = wb.sheets.get(batch.sheet)?;
        let mut count = 0usize;
        let mut cells = Vec::new();
        for write in &batch.writes {
            let (r, c) = (write.row, write.col);
            if sheet.authored_input(r, c).is_none_or(|cell| cell.is_blank()) {
                continue;
            }
            count += 1;
            if cells.len() < 64 {
                let after = write.cell.as_ref().map(|cell| cell.value.display());
                cells.push((r, c, wb.display_cell(batch.sheet, r, c), after.unwrap_or_default()));
            }
        }
        (count > 0).then(|| {
            let rects = cells.iter().map(|&(r, c, _, _)| (r, c, r, c)).collect();
            (count, super::AiPendingPreview { sheet_idx: batch.sheet, rects, cells })
        })
    }

    pub(super) fn apply(self, app: &mut SheetApp, rect: Region) -> Result<(), String> {
        match self {
            Self::Filter(next) => {
                let si = app.sheet_idx;
                if app.rect_overlaps_any_pivot(si, rect) {
                    return Err("不能在数据透视表区域设置筛选".into());
                }
                let old = app.wb.sheet(si).filter_for_range(rect).cloned();
                if old == next {
                    return Ok(());
                }
                if app.block_unsynced_filter_edit(rect, "AI 筛选") {
                    return Err(app.status.clone());
                }
                let before_filter_dirty = app.wb.sheet(si).filter_dirty;
                let was_adv = app.wb.has_in_place_advanced_filter(si);
                let Some((before_filter, hidden, _)) = app.wb.apply_filter_for_range(si, rect, next)
                else {
                    return Err("无法应用筛选范围".into());
                };
                if !crate::structural_ops::record_filter_undo_for_range_with_adv(
                    app,
                    "AI 筛选",
                    before_filter,
                    hidden,
                    before_filter_dirty,
                    was_adv,
                    was_adv,
                    rect,
                ) {
                    return Err(app.status.clone());
                }
            }
            Self::Conditional(ConditionalPlan::Add {
                kind,
                dxf: Some(dxf),
                stop,
            }) => {
                let cp = app.undo.checkpoint();
                let queued = app.last_forward_paste_tx();
                app.add_cf_with_dxf_opts(vec![rect], dxf, kind, stop);
                if app.undo.ids_since(cp).is_empty() && app.last_forward_paste_tx() == queued {
                    return Err(if app.status.is_empty() {
                        "添加条件格式被拒绝".into()
                    } else {
                        app.status.clone()
                    });
                }
            }
            Self::Conditional(ConditionalPlan::Add {
                kind,
                dxf: None,
                stop,
            }) => {
                if !app.add_cf_with_opts(vec![rect], kind, stop) {
                    return Err(if app.status.is_empty() {
                        "添加条件格式被拒绝".into()
                    } else {
                        app.status.clone()
                    });
                }
            }
            Self::Conditional(ConditionalPlan::ClearRange) => {
                if !app.clear_cf() {
                    return Err(if app.status.is_empty() {
                        "清除条件格式被拒绝".into()
                    } else {
                        app.status.clone()
                    });
                }
            }
            Self::Conditional(ConditionalPlan::ClearSheet) => {
                let mut ran = false;
                let mut had_rules = false;
                let ok = app.mutate_cf("清除整表条件格式", |cf| {
                    ran = true;
                    if cf.blocks.is_empty() {
                        false
                    } else {
                        had_rules = true;
                        cf.blocks.clear();
                        true
                    }
                });
                if !ok && !(ran && !had_rules) {
                    return Err(if app.status.is_empty() {
                        "清除整表条件格式被拒绝".into()
                    } else {
                        app.status.clone()
                    });
                }
            }
            Self::Validation(rule) => {
                if app.doc.collab.room_lost {
                    return Err("协作连接已断开，请重连后再修改数据验证".into());
                }
                let _ = app.replace_validation_rule_checked(rect, rule)?;
            }
            Self::CascadeValidation { intent, .. } => {
                app.execute_cascade_validation_tx(*intent)?;
            }
        }
        Ok(())
    }
}

#[test]
fn table_filter_ai_targets_one_range_and_keeps_ordinary_filter_and_other_table() {
    let _env = crate::test_env::TestEnv::new("table-ai-filter");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    let sh = app.wb.sheet_mut(0);
    let ordinary = Filter::new(9, 0, 12, 0);
    sh.filter = Some(ordinary.clone());
    for (name, c) in [("Left", 0), ("Right", 2)] {
        let f = Filter::new(0, c, 3, c + 1);
        sh.tables.push(sheetcore::table::Table {
            name: name.into(), display: name.into(), range: f.range,
            columns: vec!["Key".into(), "Note".into()], filter: Some(Box::new(f)),
            ..Default::default()
        });
    }
    let args = json!({"operation":"values","column":"C","values":["east"]});
    let rect = (0,2,3,3);
    assert!(filter_plan(sh, (0,1,3,2), &args).is_err());
    filter_plan(sh, rect, &args).unwrap().apply(&mut app, rect).unwrap();
    assert!(app.wb.sheet(0).filter_at(1,2).unwrap().allows[&2].contains("east"));
    filter_plan(app.wb.sheet(0), rect, &json!({"operation":"remove"})).unwrap()
        .apply(&mut app, rect).unwrap();
    assert!(app.wb.sheet(0).filter_at(1,2).is_none());
    assert!(app.apply_undo(false));
    let sh = app.wb.sheet(0);
    assert_eq!(sh.filter.as_ref(), Some(&ordinary));
    assert!(!sh.filter_at(1,0).unwrap().has_any_active());
    assert!(sh.filter_at(1,2).unwrap().allows[&2].contains("east"));
}

#[cfg(test)]
mod m10_tests {
    use super::*;

    #[test]
    fn m10_ai_set_filter_rejects_pivot_overlap() {
        let _env = crate::test_env::TestEnv::new("m10-ai-set-filter-pivot");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, sheetcore::Cell { value: sheetcore::Value::Text("Cat".into()), formula: None });
            sh.set(1, 0, sheetcore::Cell { value: sheetcore::Value::Text("A".into()), formula: None });
            sh.set(2, 0, sheetcore::Cell { value: sheetcore::Value::Text("B".into()), formula: None });
        }
        let mut blocker = sheetcore::pivot_engine::PivotTableModel::new(
            "Pivot1".into(),
            "Sheet1".into(),
            Some(app.wb.sheets[0].identity),
            0,
            (0, 0),
            sheetcore::pivot_multi::PivotSpec2 {
                source: (10, 0, 12, 1),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: Default::default(),
            },
        );
        blocker.rect = (0, 0, 3, 1);
        app.wb.pivots.push(blocker);
        let sheet_name = app.wb.sheet(0).name.clone();
        let args = json!({
            "sheet": sheet_name,
            "range": "A1:B3",
            "operation": "values",
            "column": "A",
            "values": ["A"]
        });
        let (_msg, res) = app.ai_workbook_command("set_filter", &args);
        assert_eq!(res["ok"], false, "Plan::build must reject set_filter overlapping a PivotTable");
        assert!(app.wb.sheet(0).filter.is_none());

        // Direct `RulePlan::Filter::apply` also rejects pivot overlap cleanly.
        let direct_plan = filter_plan(app.wb.sheet(0), (0, 0, 2, 1), &args).unwrap();
        let err = direct_plan.apply(&mut app, (0, 0, 2, 1)).unwrap_err();
        assert!(err.contains("透视表"), "unexpected error: {err}");
        assert!(app.wb.sheet(0).filter.is_none());
    }
}
