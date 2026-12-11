use super::{JsonValue, Region, SheetApp, definition, json, text};
use crate::{cell_name, pivot_ui::{PivotCreateWizard, validate_output}, range_label};
use sheetcore::{
    chart_engine::build_smart_chart,
    charts::{Chart, ChartKind},
    pivot::Agg,
    pivot_engine::{
        ComputedPivot, PivotPreset, PivotTableModel, compute_table, detect_expanded_source,
    },
    pivot_multi::{AxisField, PivotSpec2, ValueField},
    sync::{MAX_COLS, MAX_ROWS},
};

pub(super) fn definitions() -> Vec<JsonValue> {
    vec![
        definition(
            "manage_chart",
            "创建图表时 range 是含标签与数值的数据区域。更改或删除时 range 的左上角须在目标图表或其数据源内，target 是现有图表的完整标题。",
            json!({
                "operation":{"type":"string","enum":["create","update","delete"]},
                "kind":{"type":"string","enum":["column","bar","line","area","pie","scatter"]},
                "title":{"type":"string","description":"新增或修改后的标题"},
                "target":{"type":"string","description":"更新或删除的图表标题"}
            }),
            &["operation"],
        ),
        definition(
            "manage_pivot",
            "创建可刷新的透视表。range 含表头，group_column/value_column 是源区域内从 1 起计的相对列号，destination 是同一张表上的空白起始单格。刷新或删除时在 range 的左上角指定现有透视表内任意单元格。",
            json!({
                "operation":{"type":"string","enum":["create","refresh","delete"]},
                "group_column":{"type":"integer","minimum":1},
                "value_column":{"type":"integer","minimum":1},
                "aggregation":{"type":"string","enum":["sum","count","average","min","max","product","count_numbers","stddev","stddevp","var","varp"]},
                "destination":{"type":"string"}
            }),
            &["operation"],
        ),
    ]
}

enum Action {
    NewChart(Chart),
    EditChart {
        id: u64,
        kind: Option<ChartKind>,
        title: Option<String>,
    },
    DeleteChart(u64),
    NewPivot(PivotCreateWizard, ComputedPivot),
    RefreshPivot {
        id: u64,
        rev: u64,
        source: Region,
        computed: ComputedPivot,
    },
    DeletePivot(u64),
}

pub(super) struct ObjectPlan {
    before: String,
    after: String,
    area: Region,
    action: Action,
    guards: Vec<AreaGuard>,
}

#[derive(Clone, Copy)]
enum Access {
    Source,
    Chart,
    Pivot,
}

struct AreaGuard {
    sheet: usize,
    identity: u64,
    revision: u64,
    rect: Region,
    access: Access,
}
impl AreaGuard {
    fn new(wb: &sheetcore::Workbook, sheet: usize, rect: Region, access: Access) -> Self {
        let sh = wb.sheet(sheet);
        Self {
            sheet,
            identity: sh.identity,
            revision: sh.cell_revision(),
            rect,
            access,
        }
    }
}
fn describe(rect: Region) -> String {
    range_label((rect.0, rect.1), (rect.2, rect.3))
}
fn contains(rect: Region, r: u32, c: u32) -> bool {
    (rect.0..=rect.2).contains(&r) && (rect.1..=rect.3).contains(&c)
}

fn check_object_area(app: &SheetApp, sheet: usize, rect: Region) -> Result<(), String> {
    let site = app.net.as_ref().map_or(0, |net| net.site);
    if let Some(((_, r, c), holder)) = app
        .doc.collab.locks
        .iter()
        .find(|((s, r, c), holder)| *s == sheet && holder.site != site && contains(rect, *r, *c))
    {
        return Err(format!(
            "{} 正在编辑 {}!{}",
            holder.name,
            app.wb.sheet(sheet).name,
            cell_name(r, c)
        ));
    }
    Ok(())
}

impl ObjectPlan {
    /// A calculated shadow may have newer formula-cache revisions than the
    /// document that produced it. Keep approval tied to the captured live edits.
    pub(super) fn bind_live_revisions(&mut self, versions: &[(u64, u64)]) -> Result<(), String> {
        for guard in &mut self.guards {
            let &(_, revision) = versions
                .get(guard.sheet)
                .filter(|(identity, _)| *identity == guard.identity)
                .ok_or("计算快照的工作表已变化，请重新预览")?;
            guard.revision = revision;
            if matches!(guard.access, Access::Source)
                && let Action::RefreshPivot { rev, .. } = &mut self.action
            {
                *rev = revision;
            }
        }
        Ok(())
    }

    pub(super) fn check_live(&self, app: &SheetApp, si: usize) -> Result<(), String> {
        use sheetcore::protection::ProtOp;
        let is_pivot = !matches!(
            self.action,
            Action::NewChart(_) | Action::EditChart { .. } | Action::DeleteChart(_)
        );
        if !is_pivot {
            if app.doc.collab.room_lost {
                return Err("协作连接中断，重连后再管理图表".into());
            }
            if app
                .net
                .as_ref()
                .is_some_and(|n| !n.supports_canvas_object_tx())
            {
                return Err(
                    "当前协作房间存在旧版成员，暂不支持协同管理图表，请升级客户端后再试".into(),
                );
            }
        }
        if is_pivot && app.pivot_ui.bg_rx.is_some() {
            return Err("数据透视表正在后台刷新，请稍后再试".into());
        }
        if self.guards.first().is_none_or(|g| g.sheet != si) {
            return Err("目标工作表已变更".into());
        }
        for guard in &self.guards {
            let sh = app
                .wb
                .sheets
                .get(guard.sheet)
                .filter(|s| s.identity == guard.identity && s.cell_revision() == guard.revision)
                .ok_or("工作表数据已变化，请重新生成预览")?;
            let permission = match guard.access {
                Access::Source => None,
                Access::Chart => Some(ProtOp::EditObjects),
                Access::Pivot => Some(ProtOp::PivotTables),
            };
            if let Some(protection) = &sh.protection
                && (permission.is_some_and(|op| !protection.can(op))
                    || matches!(guard.access, Access::Pivot)
                        && protection.sheet
                        && app.local_has_any_locked(sh, guard.rect))
            {
                return Err(format!(
                    "工作表 {} 的保护设置禁止变更 {}",
                    sh.name,
                    describe(guard.rect)
                ));
            }
            check_object_area(app, guard.sheet, guard.rect)?;
        }
        Ok(())
    }
    pub(super) fn summary(&self) -> (String, String) {
        (self.before.clone(), self.after.clone())
    }
    pub(super) fn affected(&self, _: Region) -> Region {
        self.area
    }
    pub(super) fn apply(self, app: &mut SheetApp) -> Result<(), String> {
        self.check_live(app, app.sheet_idx)?;
        let idx = |app: &SheetApp, id: u64| {
            app.wb
                .sheet(app.sheet_idx)
                .charts
                .iter()
                .position(|c| c.uid.raw() == id)
                .ok_or_else(|| "图表已变更".to_owned())
        };
        match self.action {
            Action::NewChart(chart) => {
                app.ai.pending_canvas_room_tx = None;
                app.insert_chart_in_memory(chart)
                    .ok_or_else(|| app.status.clone())?;
            }
            Action::EditChart { id, kind, title } => {
                let ci = idx(app, id)?;
                app.ai.pending_canvas_room_tx = None;
                if !app.mutate_chart_at(ci, "AI 修改图表", |chart| {
                    if let Some(k) = kind {
                        chart.kind = k;
                    }
                    if let Some(t) = title {
                        chart.title = t;
                    }
                    true
                }) {
                    return Err(app.status.clone());
                }
            }
            Action::DeleteChart(id) => {
                let ci = idx(app, id)?;
                app.ai.pending_canvas_room_tx = None;
                app.delete_chart_at(ci);
                if app.ai.pending_canvas_room_tx.is_none() && idx(app, id).is_ok() {
                    return Err(app.status.clone());
                }
            }
            Action::NewPivot(wizard, computed) => {
                app.try_create_pivot_from_plan(&wizard, Some(computed))?;
            }
            Action::DeletePivot(id) => {
                let existed = app.wb.pivots.iter().any(|p| p.id == id);
                app.delete_pivot_by_id(id);
                if existed && app.wb.pivots.iter().any(|p| p.id == id) {
                    return Err(app.status.clone());
                }
            }
            Action::RefreshPivot {
                id,
                rev,
                source,
                computed,
            } => {
                let before = app.wb.pivots.clone();
                if !app.commit_computed_pivot(
                    id,
                    rev,
                    source,
                    computed,
                    "AI 刷新数据透视表",
                    true,
                    before,
                ) {
                    return Err(app.status.clone());
                }
            }
        }
        Ok(())
    }
}

pub(super) fn plan(
    app: &SheetApp,
    name: &str,
    si: usize,
    rect: Region,
    args: &JsonValue,
) -> Result<ObjectPlan, String> {
    let prepared = prepare(&app.wb, name, si, rect, args)?;
    prepared.check_live(app, si)?;
    Ok(prepared)
}

pub(super) fn prepare(
    wb: &sheetcore::Workbook,
    name: &str,
    si: usize,
    rect: Region,
    args: &JsonValue,
) -> Result<ObjectPlan, String> {
    let op = text(args, "operation")?;
    if name == "manage_chart" {
        chart_plan(wb, si, rect, op, args)
    } else if name == "manage_pivot" {
        pivot_plan(wb, si, rect, op, args)
    } else {
        Err("未知的分析对象工具".into())
    }
}

fn chart_kind(value: &str) -> Result<ChartKind, String> {
    Ok(match value {
        "column" => ChartKind::Column,
        "bar" => ChartKind::Bar,
        "line" => ChartKind::Line,
        "area" => ChartKind::Area,
        "pie" => ChartKind::Pie,
        "scatter" => ChartKind::Scatter,
        _ => return Err("不支持的图表类型".into()),
    })
}

fn chart_plan(
    wb: &sheetcore::Workbook,
    si: usize,
    rect: Region,
    op: &str,
    args: &JsonValue,
) -> Result<ObjectPlan, String> {
    let sh = wb.sheet(si);
    let kind = args
        .get("kind")
        .map(|_| text(args, "kind").and_then(chart_kind))
        .transpose()?;
    let title = args
        .get("title")
        .map(|_| text(args, "title").map(str::to_owned))
        .transpose()?;
    if op == "create" {
        if rect.2 <= rect.0 || rect.3 <= rect.1 {
            return Err("图表需要分类与数值列，至少两行两列".into());
        }
        if rect.2 - rect.0 > 50_000 || rect.3 - rect.1 >= 256 {
            return Err("所选区域超过图表引擎单图 50001 行 / 256 列的上限".into());
        }
        let kind = kind.unwrap_or(ChartKind::Column);
        let title = title.unwrap_or_else(|| kind.label().to_owned());
        let mut chart = build_smart_chart(
            sh,
            &sh.name,
            rect,
            &title,
            kind,
            false,
            Some(&wb.styles),
            wb.date_system,
        );
        if !chart
            .series
            .iter()
            .any(|series| series.vals.iter().any(|value| value.is_finite()))
        {
            return Err("所选区域没有可绘制的数值系列".into());
        }
        // build_smart_chart positions the object to the right of the input. Keep the full
        // object on-sheet even for a range ending on XFD or row 1048576.
        let r = chart.anchor.0.min(MAX_ROWS - 19);
        let c = chart.anchor.1.min(MAX_COLS - 10);
        chart.anchor = (r, c, r + 16, c + 8);

        return Ok(ObjectPlan {
            before: format!("{} 个图表", sh.charts.len()),
            after: format!(
                "新增{}「{}」，{} 个系列，来源 {}",
                kind.label(),
                chart.title,
                chart.series.len(),
                describe(rect)
            ),
            guards: vec![
                AreaGuard::new(wb, si, rect, Access::Source),
                AreaGuard::new(wb, si, chart.anchor, Access::Chart),
            ],
            area: rect,
            action: Action::NewChart(chart),
        });
    }
    if !matches!(op, "update" | "delete") {
        return Err("未知的图表操作".into());
    }
    let target = text(args, "target")?;
    let mut candidates = sh.charts.iter().filter(|ch| {
        ch.title == target
            && (contains(ch.anchor, rect.0, rect.1)
                || sheetcore::chart_engine::infer_source_rect(ch).is_some_and(|(name, src)| {
                    name.is_none_or(|name| name.eq_ignore_ascii_case(&sh.name))
                        && contains(src, rect.0, rect.1)
                }))
    });
    let chart = candidates.next().ok_or("找不到范围和标题都匹配的图表")?;

    if candidates.next().is_some() {
        return Err("范围和标题匹配多个图表，请用目标图表独有的锚点".into());
    }
    let before = format!("{}「{}」", chart.kind.label(), chart.title);
    let id = chart.uid.raw();
    let (after, action) = if op == "delete" {
        ("删除此图表".into(), Action::DeleteChart(id))
    } else {
        if chart.kind == ChartKind::Unknown {
            return Err("该图表使用未支持的原生图型，请在来源应用程序中编辑".into());
        }
        let next_kind = kind.unwrap_or(chart.kind);
        let next_title = title.as_deref().unwrap_or(&chart.title);
        if next_kind == chart.kind && next_title == chart.title {
            return Err("图表属性与请求相同".into());
        }
        (
            format!("{}「{}」", next_kind.label(), next_title),
            Action::EditChart { id, kind, title },
        )
    };
    Ok(ObjectPlan {
        before,
        after,
        guards: vec![AreaGuard::new(wb, si, chart.anchor, Access::Chart)],
        area: chart.anchor,
        action,
    })
}

fn relative_col(args: &JsonValue, field: &str, rect: Region) -> Result<u32, String> {
    let col = args[field]
        .as_u64()
        .and_then(|c| u32::try_from(c).ok())
        .filter(|c| (1..=rect.3 - rect.1 + 1).contains(c))
        .ok_or_else(|| format!("{field} 超出源区域"))?;
    Ok(rect.1 + (col - 1))
}

fn sample_pivot(computed: &ComputedPivot) -> String {
    computed
        .grid
        .rows
        .iter()
        .take(3)
        .map(|row| {
            row.iter()
                .take(4)
                .map(|v| v.display().chars().take(40).collect::<String>())
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .collect::<Vec<_>>()
        .join("；")
}

fn pivot_plan(
    wb: &sheetcore::Workbook,
    si: usize,
    rect: Region,
    op: &str,
    args: &JsonValue,
) -> Result<ObjectPlan, String> {
    let sh = wb.sheet(si);
    if op == "create" {
        if rect.2 <= rect.0 {
            return Err("透视表源区域需要表头与数据行".into());
        }
        let group = relative_col(args, "group_column", rect)?;
        let value = relative_col(args, "value_column", rect)?;
        let agg = match args
            .get("aggregation")
            .map(|_| text(args, "aggregation"))
            .transpose()?
            .unwrap_or("sum")
        {
            "sum" => Agg::Sum,
            "count" => Agg::Count,
            "average" => Agg::Avg,
            "min" => Agg::Min,
            "max" => Agg::Max,
            "product" => Agg::Product,
            "count_numbers" => Agg::CountNums,
            "stddev" => Agg::StdDev,
            "stddevp" => Agg::StdDevP,
            "var" => Agg::Var,
            "varp" => Agg::VarP,
            "distinct_count" | "median" => {
                return Err("普通工作表透视表支持求和、计数等标准汇总方式，请重新选择".into());
            }
            _ => return Err("不支持的汇总方式".into()),
        };
        let dest = super::checked_ai_range(text(args, "destination")?)
            .ok_or("destination 需要表格内的 A1 单格地址")?;
        if dest.0 != dest.2 || dest.1 != dest.3 {
            return Err("destination 需要一个起始单格".into());
        }
        let spec = PivotSpec2 {
            source: rect,
            rows: vec![AxisField::plain(group)],
            cols: vec![],
            values: vec![ValueField {
                col: value,
                agg,
                label: None,
                show_as: Default::default(),
                base: None,
            }],
            filters: vec![],
            layout: Default::default(),
        };
        let model = PivotTableModel::new(
            "数据透视表".into(),
            sh.name.clone(),
            Some(sh.identity),
            si,
            (dest.0, dest.1),
            spec.clone(),
        );
        let computed =
            sheetcore::formula::with_date_system(wb.date_system, || compute_table(sh, &model));
        let area = computed.meta.rect;
        validate_output(wb, si, area, Some(rect), None)?;
        let wizard = PivotCreateWizard {
            moving: None,
            source_sheet_idx: si,
            source_sheet_name: sh.name.clone(),
            source_rect: rect,
            source_text: describe(rect),
            has_source: true,
            dest_new_sheet: false,
            dest_sheet_idx: si,
            dest_cell_text: cell_name(dest.0, dest.1),
            dest_cell_manual: true,
            profiles: vec![],
            presets: vec![PivotPreset {
                title: "自定义汇总".into(),
                subtitle: String::new(),
                spec,
                options: model.options,
            }],
            selected_preset: Some(0),
            auto_expand: false,
            auto_refresh: true,
            error_msg: None,
            pick_target: None,
            pick_time: 0.0,
            pick_saw_grid_press: false,
            pick_last_sheet: si,
            pick_last_sel: (dest.0, dest.1),
            pick_last_sel_end: (dest.0, dest.1),
            orig_sheet_idx: si,
            orig_sel: (dest.0, dest.1),
            orig_sel_end: (dest.0, dest.1),
        };
        return Ok(ObjectPlan {
            before: format!("空白区域 {}", describe(area)),
            after: format!(
                "在 {} 按「{}」分组，对「{}」执行{}。结果预览 {}",
                describe(area),
                sheetcore::style::format_cell_display(sh, &wb.styles, wb.date_system, rect.0, group),
                sheetcore::style::format_cell_display(sh, &wb.styles, wb.date_system, rect.0, value),
                agg.label(),
                sample_pivot(&computed)
            ),
            area,
            guards: vec![
                AreaGuard::new(wb, si, area, Access::Pivot),
                AreaGuard::new(wb, si, rect, Access::Source),
            ],
            action: Action::NewPivot(wizard, computed),
        });
    }
    if !matches!(op, "refresh" | "delete") {
        return Err("未知的透视表操作".into());
    }
    if wb.external_pivots.iter().any(|p| p.contains(sh.identity, (rect.0, rect.1))) {
        return Err("此处是外部连接透视表，请通过数据透视表工具管理".into());
    }
    let current = wb
        .pivots
        .iter()
        .find(|p| p.contains_cell(si, rect.0, rect.1))
        .ok_or("指定单元格不在透视表中")?;
    let before = format!("透视表「{}」 {}", current.name, describe(current.rect));
    let mut linked = Vec::new();
    let mut guards = vec![AreaGuard::new(wb, si, current.rect, Access::Pivot)];
    for (chart_sheet, sheet) in wb.sheets.iter().enumerate() {
        for chart in sheet.charts.iter().filter(|chart| {
            chart
                .pivot_source
                .rsplit_once('!')
                .is_some_and(|(_, name)| name.eq_ignore_ascii_case(&current.name))
        }) {
            let label = format!("{}!{}", sheet.name, chart.title);
            if op == "delete" {
                return Err(format!("请先移除关联图表「{label}」，再删除透视表"));
            }
            if sheet
                .protection
                .as_ref()
                .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::EditObjects))
            {
                return Err(format!("关联图表「{label}」受工作表保护"));
            }
            guards.push(AreaGuard::new(wb, chart_sheet, chart.anchor, Access::Chart));
            linked.push(label);
        }
    }
    if op == "delete" {
        validate_output(wb, si, current.rect, None, Some(current))?;
        return Ok(ObjectPlan {
            before,
            after: format!("移除透视表并清空 {}", describe(current.rect)),
            area: current.rect,
            guards,
            action: Action::DeletePivot(current.id),
        });
    }
    let source_idx = current
        .source_sheet_id
        .map_or_else(
            || {
                wb.sheets
                    .iter()
                    .position(|s| s.name.eq_ignore_ascii_case(&current.source_sheet))
            },
            |id| wb.sheets.iter().position(|s| s.identity == id),
        )
        .ok_or("透视表数据源已不存在")?;
    let source = wb.sheet(source_idx);
    let mut model = current.clone();
    let (r1, c1, r2, c2) = model.spec.source;
    if r1 > r2 || c1 > c2 || r2 >= MAX_ROWS || c2 >= MAX_COLS
        || model.anchor.0 >= MAX_ROWS || model.anchor.1 >= MAX_COLS
    {
        return Err("透视表的源区域或起点超出工作表边界".into());
    }
    model.ensure_ext_synced();
    if model.options.auto_expand_source
        && let Some(expanded) = detect_expanded_source(source, model.spec.source)
    {
        model.spec.source = expanded;
    }
    let computed =
        sheetcore::formula::with_date_system(wb.date_system, || compute_table(source, &model));
    let new_rect =
        if model.spec.rows.is_empty() && model.spec.cols.is_empty() && model.spec.values.is_empty()
        {
            (
                model.anchor.0,
                model.anchor.1,
                model.anchor.0 + 3,
                model.anchor.1 + 2,
            )
        } else {
            computed.meta.rect
        };
    let old = current.rect;
    let area = (
        old.0.min(new_rect.0),
        old.1.min(new_rect.1),
        old.2.max(new_rect.2),
        old.3.max(new_rect.3),
    );
    let same_sheet_source = (source_idx == si).then_some(model.spec.source);
    validate_output(wb, si, old, same_sheet_source, Some(current))?;
    validate_output(wb, si, new_rect, same_sheet_source, Some(current))?;
    guards.push(AreaGuard::new(wb, si, new_rect, Access::Pivot));
    guards.push(AreaGuard::new(
        wb,
        source_idx,
        model.spec.source,
        Access::Source,
    ));
    Ok(ObjectPlan {
        before,
        after: format!(
            "从 {}!{} 刷新至 {}。结果预览 {}{}",
            source.name,
            describe(model.spec.source),
            describe(new_rect),
            sample_pivot(&computed),
            if linked.is_empty() {
                String::new()
            } else {
                format!("。同步图表 {}", linked.join("、"))
            }
        ),
        area,
        guards,
        action: Action::RefreshPivot {
            id: current.id,
            rev: source.cell_revision(),
            source: model.spec.source,
            computed,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::{Cell, Value};

    #[test]
    fn shadow_calculation_accepts_its_live_source_and_rechecks_permissions_and_edits() {
        let _env = crate::test_env::TestEnv::new("ai-shadow-object");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let rect = (0, 0, 1, 1);
        let sh = app.wb.sheet_mut(0);
        for (r, c, label) in [(0, 0, "类别"), (0, 1, "金额"), (1, 0, "东")] {
            sh.set(
                r,
                c,
                Cell {
                    value: Value::Text(label.into()),
                    formula: None,
                },
            );
        }
        sheetcore::formula::set_formula(sh, 1, 1, "=2+3", sheetcore::formula::FValue::Empty);
        let revisions = vec![(sh.identity, sh.cell_revision())];
        let mut shadow = app.wb.clone();
        shadow
            .sheet_mut(0)
            .set_formula_cache(1, 1, Value::Number(5.));
        assert_ne!(shadow.sheet(0).cell_revision(), revisions[0].1);
        let args =
            json!({"operation":"create","group_column":1,"value_column":2,"destination":"E1"});
        let mut planned = prepare(&shadow, "manage_pivot", 0, rect, &args).unwrap();
        planned.bind_live_revisions(&revisions).unwrap();
        planned.check_live(&app, 0).unwrap();
        assert!(planned.summary().1.contains('5'));
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        assert!(planned.check_live(&app, 0).is_err());
        app.wb.sheet_mut(0).protection = None;
        app.wb.sheet_mut(0).set(
            1,
            1,
            Cell {
                value: Value::Number(40.),
                formula: None,
            },
        );
        assert!(planned.apply(&mut app).is_err());
        assert!(app.wb.pivots.is_empty());
    }

    #[test]
    fn ai_objects_group_nonfirst_columns_and_undo_without_clobbering_existing_values() {
        let env = crate::test_env::TestEnv::new("ai-objects");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let sh = app.wb.sheet_mut(0);
        for (r, label, amount) in [(0, "区域", 0.), (1, "东", 2.), (2, "东", 3.), (3, "西", 7.)]
        {
            sh.set(
                r,
                2,
                Cell {
                    value: Value::Text(label.into()),
                    formula: None,
                },
            );
            sh.set(
                r,
                3,
                Cell {
                    value: if r == 0 {
                        Value::Text("金额".into())
                    } else {
                        Value::Number(amount)
                    },
                    formula: None,
                },
            );
        }
        sheetcore::formula::set_formula(
            sh,
            0,
            10,
            "=COUNT(G1:G100)",
            sheetcore::formula::FValue::Empty,
        );
        app.recalc_all_and_deps_adaptive();
        let rect = (0, 1, 3, 3);
        let args =
            json!({"operation":"create","group_column":2,"value_column":3,"destination":"F1"});
        for unsupported in ["median", "distinct_count"] {
            let mut request = args.clone();
            request["aggregation"] = json!(unsupported);
            assert!(matches!(plan(&app, "manage_pivot", 0, rect, &request),
                Err(message) if message.contains("标准汇总")));
        }
        let p = plan(&app, "manage_pivot", 0, rect, &args).unwrap();
        let area = p.area;
        p.apply(&mut app).unwrap();
        assert_eq!(app.wb.pivots[0].rect, area);
        assert_eq!(app.wb.pivots[0].spec.values[0].col, 3);
        let saved = env.path("pivot.xlsx");
        sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&saved).unwrap();
        assert_eq!(reopened.pivots.len(), 1);
        assert_eq!(reopened.pivots[0].spec.source, rect);
        assert_eq!(reopened.pivots[0].spec.values[0].col, 3);
        assert!(
            app.wb
                .sheet(0)
                .iter_rect_views(area)
                .any(|(p, _)| app.wb.sheet(0).value(p.row, p.col) == Value::Number(5.))
        );
        assert!(plan(&app, "manage_pivot", 0, rect, &args).is_err());
        assert!(matches!(app.wb.sheet(0).value(0,10), Value::Number(n) if n > 0.));
        let mut chart_sheet = sheetcore::Sheet::new("图表页");
        let pivot = &app.wb.pivots[0];
        chart_sheet.charts.push(sheetcore::charts::Chart {
            title: "关联销售图".into(),
            pivot_source: format!("{}!{}", app.wb.sheet(0).name, pivot.name),
            source_range: "刷新前".into(),
            series: vec![sheetcore::charts::Series {
                vals: vec![5.],
                ..Default::default()
            }],
            ..Default::default()
        });
        app.wb.sheets.push(chart_sheet);
        assert!(
            plan(
                &app,
                "manage_pivot",
                0,
                area,
                &json!({"operation":"delete"})
            )
            .is_err()
        );
        app.wb.sheet_mut(0).set(
            1,
            3,
            Cell {
                value: Value::Number(12.),
                formula: None,
            },
        );
        plan(
            &app,
            "manage_pivot",
            0,
            area,
            &json!({"operation":"refresh"}),
        )
        .unwrap()
        .apply(&mut app)
        .unwrap();
        assert!(
            app.wb
                .sheet(0)
                .iter_rect_views(area)
                .any(|(p, _)| app.wb.sheet(0).value(p.row, p.col) == Value::Number(15.))
        );
        assert!(
            app.wb.sheet(1).charts[0]
                .series
                .iter()
                .any(|s| s.vals.contains(&15.))
        );
        app.do_undo(false);
        assert_eq!(app.wb.sheet(1).charts[0].source_range, "刷新前");
        assert_eq!(app.wb.sheet(1).charts[0].series[0].vals, vec![5.]);
        app.do_undo(true);
        assert!(
            app.wb.sheet(1).charts[0]
                .series
                .iter()
                .any(|s| s.vals.contains(&15.))
        );
        let mut source_cells = Vec::new();
        for r in 1..=3 {
            for c in 2..=3 {
                source_cells.push((r, c, app.wb.sheet(0).get(r, c).unwrap().into_owned()));
                app.wb.sheet_mut(0).remove(r, c);
            }
        }
        plan(
            &app,
            "manage_pivot",
            0,
            area,
            &json!({"operation":"refresh"}),
        )
        .unwrap()
        .apply(&mut app)
        .unwrap();
        assert!(app.wb.sheet(1).charts[0].series.is_empty());
        assert!(app.wb.sheet(1).charts[0].source_range.is_empty());
        app.do_undo(false);
        assert!(
            app.wb.sheet(1).charts[0]
                .series
                .iter()
                .any(|s| s.vals.contains(&15.))
        );
        for (r, c, cell) in source_cells {
            app.wb.sheet_mut(0).set(r, c, cell);
        }
        app.wb.sheet_mut(1).charts.clear();
        plan(
            &app,
            "manage_pivot",
            0,
            area,
            &json!({"operation":"delete"}),
        )
        .unwrap()
        .apply(&mut app)
        .unwrap();
        assert_eq!(app.wb.sheet(0).value(0, 10), Value::Number(0.));
        app.do_undo(false);
        assert_eq!(app.wb.pivots.len(), 1);
        app.do_undo(false);
        app.do_undo(false);
        assert!(app.wb.pivots.is_empty());
        assert_eq!(app.wb.sheet(0).value(0, 10), Value::Number(0.));
        let outside = json!({"destination":"XFD1048576","operation":"create","group_column":2,"value_column":3});
        assert!(plan(&app, "manage_pivot", 0, rect, &outside).is_err());
        let bad =
            json!({"destination":"C2","operation":"create","group_column":2,"value_column":3});
        assert!(plan(&app, "manage_pivot", 0, rect, &bad).is_err());
        let chart = plan(
            &app,
            "manage_chart",
            0,
            (0, 2, 3, 3),
            &json!({"operation":"create","kind":"line","title":"销售"}),
        )
        .unwrap();
        chart.apply(&mut app).unwrap();
        let anchor = app.wb.sheet(0).charts[0].anchor;
        plan(
            &app,
            "manage_chart",
            0,
            anchor,
            &json!({"operation":"update","target":"销售","title":"月报"}),
        )
        .unwrap()
        .apply(&mut app)
        .unwrap();
        assert_eq!(app.wb.sheet(0).charts[0].title, "月报");
        plan(
            &app,
            "manage_chart",
            0,
            anchor,
            &json!({"operation":"delete","target":"月报"}),
        )
        .unwrap()
        .apply(&mut app)
        .unwrap();
        assert!(app.wb.sheet(0).charts.is_empty());
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).charts[0].title, "月报");
        let saved = env.path("chart.xlsx");
        sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&saved).unwrap();
        assert_eq!(reopened.sheet(0).charts[0].title, "月报");
    }

    #[test]
    fn ai_manage_pivot_allowed_in_collab_guest_and_room_lost_while_propagating_errors() {
        let _env = crate::test_env::TestEnv::new("ai-pivot-collab-unblock");
        let ctx = eframe::egui::Context::default();
        let make_app = || {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            let sh = app.wb.sheet_mut(0);
            for (r, label, amount) in [(0, "区域", 0.0), (1, "东", 10.0), (2, "西", 25.0)] {
                sh.set(r, 0, Cell { value: Value::Text(label.into()), formula: None });
                sh.set(
                    r,
                    1,
                    Cell {
                        value: if r == 0 { Value::Text("金额".into()) } else { Value::Number(amount) },
                        formula: None,
                    },
                );
            }
            app
        };

        // 1) Connected collab guest: manage_pivot create/refresh/delete all succeed via both direct command & PreparedObject
        {
            let mut app = make_app();
            let (host_net, port) = crate::net::host_for_test(1, "Host", "ai-pivot.xlsx", "pw");
            let addr = format!("127.0.0.1:{port}");
            app.net = Some(crate::net::join(2, "Guest".into(), "ai-pivot.xlsx".into(), &addr, "pw".into()).unwrap());
            app.doc.collab.joined_doc = true;
            let create_args = json!({
                "sheet": "Sheet1",
                "range": "A1:B3",
                "operation": "create",
                "group_column": 1,
                "value_column": 2,
                "destination": "E1"
            });
            let call = crate::ai_agent::ToolCallSpec {
                name: "manage_pivot".into(),
                arguments: create_args.clone(),
            };
            let prepared = super::super::prepare_ai_object(&app, &call, &ctx)
                .unwrap()
                .recv()
                .unwrap()
                .unwrap();
            let (_, created) = prepared.apply(&mut app);
            assert_eq!(created["ok"], true, "guest manage_pivot create must succeed: {created}");
            assert_eq!(app.wb.pivots.len(), 1);

            // Refresh via ai_workbook_command
            app.wb.sheet_mut(0).set(1, 1, Cell { value: Value::Number(40.0), formula: None });
            let area = app.wb.pivots[0].rect;
            let area_str = range_label((area.0, area.1), (area.2, area.3));
            let (_, refreshed) = app.ai_workbook_command(
                "manage_pivot",
                &json!({"sheet": "Sheet1", "range": area_str, "operation": "refresh"}),
            );
            assert_eq!(refreshed["ok"], true, "guest manage_pivot refresh must succeed: {refreshed}");

            // Delete via ai_workbook_command
            let (_, deleted) = app.ai_workbook_command(
                "manage_pivot",
                &json!({"sheet": "Sheet1", "range": area_str, "operation": "delete"}),
            );
            assert_eq!(deleted["ok"], true, "guest manage_pivot delete must succeed: {deleted}");
            assert!(app.wb.pivots.is_empty());

            // Under Gen 5, non-pivot manage_chart is allowed once Gen 5 handshake completes,
            // and rejected cleanly when room_lost is active.
            app.doc.collab.room_lost = true;
            let (_, chart_res) = app.ai_workbook_command(
                "manage_chart",
                &json!({"sheet": "Sheet1", "range": "A1:B3", "operation": "create", "kind": "column", "title": "图"}),
            );
            assert_eq!(chart_res["ok"], false, "non-pivot manage_chart must block while room_lost");
            drop(host_net);
        }

        // 2) Offline room_lost (both guest-disconnected and local room_lost): manage_pivot create + PreparedObject apply succeed
        for with_guest_net in [true, false] {
            let mut app = make_app();
            let _host = if with_guest_net {
                let (host_net, port) = crate::net::host_for_test(1, "Host", "ai-pivot-lost.xlsx", "pw");
                let addr = format!("127.0.0.1:{port}");
                app.net = Some(crate::net::join(2, "LostGuest".into(), "ai-pivot-lost.xlsx".into(), &addr, "pw".into()).unwrap());
                app.doc.collab.joined_doc = true;
                Some(host_net)
            } else {
                None
            };
            app.doc.collab.room_lost = true;
            let create_args = json!({
                "sheet": "Sheet1",
                "range": "A1:B3",
                "operation": "create",
                "group_column": 1,
                "value_column": 2,
                "destination": "E1"
            });
            let call = crate::ai_agent::ToolCallSpec {
                name: "manage_pivot".into(),
                arguments: create_args,
            };
            let prepared = super::super::prepare_ai_object(&app, &call, &ctx)
                .unwrap()
                .recv()
                .unwrap()
                .unwrap();
            let (_, created) = prepared.apply(&mut app);
            assert_eq!(created["ok"], true, "room_lost manage_pivot must succeed: {created}");
            assert_eq!(app.wb.pivots.len(), 1);
        }

        // 3) ObjectPlan::apply must propagate Err if pivot creation/deletion fails (e.g. destination occupied after planning)
        {
            let mut app = make_app();
            let rect = (0, 0, 2, 1);
            let args = json!({"operation":"create","group_column":1,"value_column":2,"destination":"E1"});
            let planned = plan(&app, "manage_pivot", 0, rect, &args).unwrap();
            // Occupy E1 without changing source sheet revision by inserting a pivot at E1 directly
            let mut blocker = PivotTableModel::new(
                "Blocker".into(),
                "Sheet1".into(),
                Some(app.wb.sheets[0].identity),
                0,
                (0, 4),
                PivotSpec2 {
                    source: rect,
                    rows: Vec::new(),
                    cols: Vec::new(),
                    values: Vec::new(),
                    filters: Vec::new(),
                    layout: Default::default(),
                },
            );
            blocker.rect = (0, 4, 3, 6);
            app.wb.pivots.push(blocker);
            let err = planned.apply(&mut app);
            assert!(err.is_err(), "ObjectPlan::apply must propagate Err when pivot write fails");
            assert_eq!(app.wb.pivots.len(), 1);
        }
    }

    #[test]
    fn ai_manage_chart_collab_guest_create_update_delete_and_undo() {
        let env = crate::test_env::TestEnv::new("ai-manage-chart-collab-guest");
        let ctx = eframe::egui::Context::default();
        let (mut host, mut guest) = crate::data_reorder::sort_apps_with_baseline(&env, |wb| {
            let sh = wb.sheet_mut(0);
            for (r, label, amount) in [(0, "区域", 0.0), (1, "东", 10.0), (2, "西", 25.0)] {
                sh.set(r, 0, Cell { value: Value::Text(label.into()), formula: None });
                sh.set(
                    r,
                    1,
                    Cell {
                        value: if r == 0 { Value::Text("金额".into()) } else { Value::Number(amount) },
                        formula: None,
                    },
                );
            }
        });

        // 1) Guest prepares & submits manage_chart create -> pending_room_tx + pending_canvas_objects
        let create_call = crate::ai_agent::ToolCallSpec {
            name: "manage_chart".into(),
            arguments: json!({
                "sheet": "Sheet1",
                "range": "A1:B3",
                "operation": "create",
                "kind": "column",
                "title": "访客图表"
            }),
        };
        let prepared = super::super::prepare_ai_object(&guest, &create_call, &ctx)
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        let (_, pending_create) = prepared.apply(&mut guest);
        assert_eq!(pending_create["pending_canvas_objects"], true, "{pending_create}");
        let create_tx = pending_create["pending_room_tx"].as_u64().unwrap();
        assert!(guest.wb.sheet(0).charts.is_empty(), "must wait for host commit before mutating");
        crate::data_reorder::until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).charts.len() == 1 && g.wb.sheet(0).charts.len() == 1
        });
        assert!(guest.undo.room_tx_undo_id(create_tx).is_some());
        assert_eq!(host.wb.sheet(0).charts[0].title, "访客图表");
        assert_eq!(guest.wb.sheet(0).charts[0].title, "访客图表");

        // 2) Guest updates chart title & kind via ai_workbook_command -> converges on host & guest
        let (_, pending_update) = guest.ai_workbook_command(
            "manage_chart",
            &json!({
                "sheet": "Sheet1",
                "range": "A1:B3",
                "operation": "update",
                "target": "访客图表",
                "kind": "line",
                "title": "修订折线图"
            }),
        );
        assert_eq!(pending_update["pending_canvas_objects"], true, "{pending_update}");
        let update_tx = pending_update["pending_room_tx"].as_u64().unwrap();
        crate::data_reorder::until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).charts[0].title == "修订折线图"
                && g.wb.sheet(0).charts[0].title == "修订折线图"
        });
        assert!(guest.undo.room_tx_undo_id(update_tx).is_some());
        assert_eq!(host.wb.sheet(0).charts[0].kind, sheetcore::charts::ChartKind::Line);

        // 3) Guest deletes chart via ai_workbook_command -> converges, then Undo restores it!
        let (_, pending_del) = guest.ai_workbook_command(
            "manage_chart",
            &json!({
                "sheet": "Sheet1",
                "range": "A1:B3",
                "operation": "delete",
                "target": "修订折线图"
            }),
        );
        assert_eq!(pending_del["pending_canvas_objects"], true, "{pending_del}");
        let del_tx = pending_del["pending_room_tx"].as_u64().unwrap();
        crate::data_reorder::until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).charts.is_empty() && g.wb.sheet(0).charts.is_empty()
        });
        assert!(guest.undo.room_tx_undo_id(del_tx).is_some());

        assert!(guest.apply_undo(false), "{}", guest.status);
        crate::data_reorder::until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).charts.len() == 1 && g.wb.sheet(0).charts.len() == 1
        });
        assert_eq!(host.wb.sheet(0).charts[0].title, "修订折线图");

        // 4) Guest room_lost rejects non-pivot manage_chart cleanly
        guest.doc.collab.room_lost = true;
        let (_, blocked) = guest.ai_workbook_command(
            "manage_chart",
            &json!({"sheet": "Sheet1", "range": "A1:B3", "operation": "create", "kind": "bar", "title": "断线图"}),
        );
        assert_eq!(blocked["ok"], false, "{blocked}");
    }
}
