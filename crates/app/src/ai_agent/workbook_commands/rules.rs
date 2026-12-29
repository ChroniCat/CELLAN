use super::{JsonValue, Region, SheetApp, text};
#[cfg(test)]
use super::json;
use sheetcore::{
    Sheet,
    cf::{CfKind, Cfvo},
    dv::{DataValidation, DvKind, DvOp},
    sort_filter::{CmpOp, Criterion, Filter},
};

pub(super) enum RulePlan {
    Filter(Option<Filter>),
    Conditional(Option<CfKind>),
    Validation(Option<DataValidation>),
}

fn color(args: &JsonValue, key: &str, fallback: [u8; 3]) -> Result<[u8; 3], String> {
    let Some(v) = args.get(key) else {
        return Ok(fallback);
    };
    let value = v
        .as_str()
        .and_then(|s| s.strip_prefix('#'))
        .ok_or_else(|| format!("{key} 应为 #RRGGBB"))?;
    if value.len() != 6 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{key} 应为 #RRGGBB"));
    }
    let v = u32::from_str_radix(value, 16).map_err(|_| format!("无效颜色 {key}"))?;
    Ok([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

fn boolean(args: &JsonValue, field: &str, default: bool) -> Result<bool, String> {
    args.get(field)
        .map(|v| v.as_bool().ok_or_else(|| format!("{field} 需要布尔值")))
        .unwrap_or(Ok(default))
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
            let condition = match text(args, "operator")? {
                "between" => Criterion::between(value, text(args, "second")?),
                op => Criterion::new(
                    match op {
                        "equal" => CmpOp::Eq,
                        "not_equal" => CmpOp::Ne,
                        "greater" => CmpOp::Gt,
                        "less" => CmpOp::Lt,
                        "greater_equal" => CmpOp::Ge,
                        "less_equal" => CmpOp::Le,
                        "contains" => CmpOp::Contains,
                        "begins" => CmpOp::Begins,
                        "ends" => CmpOp::Ends,
                        _ => return Err("无效筛选比较符".into()),
                    },
                    value,
                ),
            };
            f.criteria.insert(c, condition);
        }
        "clear_column" => {}
        _ => return Err("未知筛选操作".into()),
    }
    Ok(RulePlan::Filter(Some(f)))
}

fn validation_plan(args: &JsonValue) -> Result<RulePlan, String> {
    let name = text(args, "kind")?;
    if name == "clear" {
        return Ok(RulePlan::Validation(None));
    }
    let kind = DvKind::from_xml(name);
    if kind.to_xml() != name {
        return Err("不支持的数据验证类型".into());
    }
    let op_name = args
        .get("operator")
        .map(|_| text(args, "operator"))
        .transpose()?
        .unwrap_or("between");
    let op = DvOp::from_xml(op_name);
    if op.to_xml() != op_name {
        return Err("不支持的数据验证运算符".into());
    }
    let f1 = if args.get("items").is_some() {
        if kind != DvKind::List || args.get("formula1").is_some() {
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
        text(args, "formula1")?.to_owned()
    };
    let f2 = if !matches!(kind, DvKind::List | DvKind::Custom)
        && matches!(op, DvOp::Between | DvOp::NotBetween)
    {
        text(args, "formula2")?.to_owned()
    } else {
        String::new()
    };
    let multi_select = boolean(args, "multi_select", false)?;
    if multi_select && kind != DvKind::List {
        return Err("多选只适用于列表验证".into());
    }
    Ok(RulePlan::Validation(Some(DataValidation {
        kind,
        op,
        f1,
        f2,
        multi_select,
        allow_blank: boolean(args, "allow_blank", true)?,
        ..Default::default()
    })))
}

pub(super) fn plan(
    sh: &Sheet,
    name: &str,
    rect: Region,
    args: &JsonValue,
) -> Result<RulePlan, String> {
    match name {
        "set_filter" => filter_plan(sh, rect, args),
        "set_validation" => validation_plan(args),
        "set_conditional_format" => Ok(RulePlan::Conditional(match text(args, "operation")? {
            "clear" => None,
            "data_bar" => Some(CfKind::bar_default(
                color(args, "high_color", [71, 136, 217])?,
                Cfvo::min(),
                Cfvo::max(),
            )),
            "color_scale" => Some(CfKind::Scale {
                points: vec![
                    (Cfvo::min(), color(args, "low_color", [248, 105, 107])?),
                    (
                        Cfvo::new(sheetcore::cf::CfvoKind::Percentile, 50.0),
                        color(args, "mid_color", [255, 235, 132])?,
                    ),
                    (Cfvo::max(), color(args, "high_color", [99, 190, 123])?),
                ],
            }),
            _ => return Err("未知条件格式操作".into()),
        })),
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
        columns.push((
            col,
            format!(
                "{} {} {}",
                rule.op.label(),
                rule.val,
                rule.val2.as_deref().unwrap_or("")
            ),
        ))
    }
    columns.sort_unstable();
    let descriptions: Vec<_> = columns
        .into_iter()
        .map(|(c, v)| format!("{} {v}", sheetcore::model::col_label(c)))
        .collect();
    format!(
        "筛选 {} {}",
        super::range_label((f.range.0, f.range.1), (f.range.2, f.range.3)),
        descriptions.join("；")
    )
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
            Self::Conditional(kind) => {
                let count: usize = sh
                    .cf
                    .blocks
                    .iter()
                    .filter(|b| b.ranges.iter().any(|&r| intersects(r, rect)))
                    .map(|b| b.rules.len())
                    .sum();
                let desc = match kind {
                    Some(CfKind::Scale { points }) => format!(
                        "添加色阶 {}",
                        points
                            .iter()
                            .map(|(_, c)| format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]))
                            .collect::<Vec<_>>()
                            .join(" → ")
                    ),
                    Some(CfKind::Bar { color, .. }) => format!(
                        "添加 #{:02X}{:02X}{:02X} 数据条",
                        color[0], color[1], color[2]
                    ),
                    Some(_) => "添加条件格式".into(),
                    None => "清除区域内条件格式".into(),
                };
                (format!("相交规则 {count} 条"), desc)
            }
            Self::Validation(rule) => {
                let describe = |d: &DataValidation| {
                    format!(
                        "{}，多选：{}，允许空白：{}，{} {} {}",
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
        }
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
            Self::Conditional(Some(kind)) => {
                if !app.add_cf_with_opts(vec![rect], kind, false) {
                    return Err(if app.status.is_empty() {
                        "添加条件格式被拒绝".into()
                    } else {
                        app.status.clone()
                    });
                }
            }
            Self::Conditional(None) => {
                if !app.clear_cf() {
                    return Err(if app.status.is_empty() {
                        "清除条件格式被拒绝".into()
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
