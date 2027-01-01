use super::{JsonValue, Region, SheetApp, text};
#[cfg(test)]
use super::json;
use crate::{cell_name, pivot_ui::{PivotCreateWizard, validate_output}, range_label};
use sheetcore::{
    chart_engine::{
        build_smart_chart, chart_control_capabilities, infer_source_rect, split_combo_series,
        switch_row_column,
    },
    charts::{
        AxisConfig, Chart, ChartKind, ChartPlacement, ChartThemeId, LineDash, RefLineAxis,
        RefLineMode, ReferenceLine, Trendline, TrendlineKind, needs_sheet_quotes, parse_ref_rect,
    },
    pivot::{Agg, GroupBy},
    pivot_engine::{
        AxisFieldExt, ComputedPivot, FieldSortMode, PivotPreset, PivotSlicerSpec, PivotStyleTheme,
        PivotTableModel, PivotTableOptions, ReportLayout, SubtotalPos, ValueFieldExt,
        compute_table_with_styles, distinct_field_items_with_styles, next_pivot_id,
    },
    pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField},
    sync::{MAX_COLS, MAX_ROWS},
    undo::PivotUndoEdit,
};

enum Action {
    NewChart(Chart),
    EditChart {
        id: u64,
        updated: Box<Chart>,
    },
    DeleteChart(u64),
    NewPivot(PivotCreateWizard, ComputedPivot),
    RefreshPivot {
        id: u64,
        rev: u64,
        source: Region,
        computed: ComputedPivot,
    },
    UpdatePivot {
        id: u64,
        rev: u64,
        source: Region,
        updated: Box<PivotTableModel>,
        computed: ComputedPivot,
    },
    AddPivotSlicer {
        id: u64,
        target_sheet: usize,
        slicer: PivotSlicerSpec,
    },
    DeletePivot(u64),
}

pub(super) struct ObjectPlan {
    before: String,
    after: String,
    preview_sheet: usize,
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
    super::rect_lock_conflict_error(app, sheet, rect, true)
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
            if matches!(guard.access, Access::Source) {
                match &mut self.action {
                    Action::RefreshPivot { rev, .. } | Action::UpdatePivot { rev, .. } => {
                        *rev = revision;
                    }
                    _ => {}
                }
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
            if let Action::NewChart(ch) = &self.action
                && !ch.pivot_source.is_empty()
                && app.find_pivot_for_chart_source(&ch.pivot_source).is_none()
            {
                return Err("关联透视表已变更，请重新生成预览".into());
            }
        }
        if is_pivot && app.pivot_ui.bg_rx.is_some() {
            return Err("数据透视表正在后台刷新，请稍后再试".into());
        }
        if let Action::NewPivot(wiz, _) = &self.action {
            if wiz.dest_new_sheet && app.wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                return Err("工作簿结构已受保护，无法新建工作表".into());
            }
            if let Some(name) = wiz.custom_name.as_deref() {
                validate_pivot_name(&app.wb, name, None)?;
            }
        }
        if let Action::AddPivotSlicer {
            id, target_sheet, ..
        } = &self.action
        {
            if !app.wb.pivots.iter().any(|p| p.id == *id) {
                return Err("透视表已变更".into());
            }
            if let Some(sh) = app.wb.sheets.get(*target_sheet)
                && sh
                    .protection
                    .as_ref()
                    .is_some_and(|p| !p.can(ProtOp::EditObjects))
            {
                return Err(format!("工作表 {} 的保护设置禁止添加切片器", sh.name));
            }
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
            if matches!(guard.access, Access::Source) {
                let computed = match &self.action {
                    Action::RefreshPivot {
                        id,
                        source,
                        computed,
                        ..
                    }
                    | Action::UpdatePivot {
                        id,
                        source,
                        computed,
                        ..
                    } => {
                        let current = app.wb.pivots.iter().find(|p| p.id == *id).ok_or("透视表已变更")?;
                        if crate::pivot_ui::resolved_pivot_source(&app.wb, guard.sheet, current)? != *source {
                            return Err("透视表源区域已变化，请重新生成预览".into());
                        }
                        Some(computed)
                    }
                    Action::NewPivot(_, computed) => Some(computed),
                    _ => None,
                };
                if computed.and_then(|p| p.meta.source_formats)
                    .is_some_and(|f| !f.matches(sh, &app.wb.styles, app.wb.date_system))
                {
                    return Err("透视表源格式已变化，请重新生成预览".into());
                }
            }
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
    pub(super) fn preview_target(&self, _default_sheet: usize, _default_range: Region) -> (usize, Region) {
        (self.preview_sheet, self.area)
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
            Action::EditChart { id, updated } => {
                let ci = idx(app, id)?;
                app.ai.pending_canvas_room_tx = None;
                if !app.mutate_chart_at(ci, "AI 修改图表", |chart| {
                    *chart = *updated;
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
            Action::UpdatePivot {
                id,
                rev,
                source,
                updated,
                computed,
            } => {
                let Some(pidx) = app.wb.pivots.iter().position(|p| p.id == id) else {
                    return Err("透视表已变更".into());
                };
                let before = app.wb.pivots.clone();
                let mut next = *updated;
                next.rect = app.wb.pivots[pidx].rect;
                next.last_meta = app.wb.pivots[pidx].last_meta.clone();
                app.wb.pivots[pidx] = next;
                if !app.commit_computed_pivot(
                    id,
                    rev,
                    source,
                    computed,
                    "AI 修改数据透视表",
                    true,
                    before,
                ) {
                    return Err(app.status.clone());
                }
            }
            Action::AddPivotSlicer {
                id,
                target_sheet,
                slicer,
            } => {
                let Some(pidx) = app.wb.pivots.iter().position(|p| p.id == id) else {
                    return Err("透视表已变更".into());
                };
                let pivots_before = app.wb.pivots.clone();
                let removed_before = app.wb.pivots_removed_parts.clone();
                let label = if slicer.timeline {
                    "AI 添加透视表日程表"
                } else {
                    "AI 添加透视表切片器"
                };
                app.wb.pivots[pidx].options.slicers.push(slicer);
                app.wb.pivots[pidx].modified = true;
                let entry = app.commit_pivot_tx(
                    label,
                    (app.sheet_idx, app.sel.0, app.sel.1),
                    PivotUndoEdit {
                        relocation: None,
                        target_sheet,
                        inserted_sheets: Vec::new(),
                        linked_charts: Vec::new(),
                        deltas: Vec::new(),
                        col_widths: Vec::new(),
                        pivots_before,
                        pivots_after: app.wb.pivots.clone(),
                        removed_before,
                        removed_after: app.wb.pivots_removed_parts.clone(),
                    },
                );
                if entry == 0 || app.pivot_edit_refused() {
                    return Err(if app.status.is_empty() {
                        "添加透视表切片器失败".into()
                    } else {
                        app.status.clone()
                    });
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
        "column_stacked" | "columnStacked" => ChartKind::ColumnStacked,
        "column_stacked_100" | "columnStacked100" => ChartKind::ColumnStacked100,
        "bar" => ChartKind::Bar,
        "bar_stacked" | "barStacked" => ChartKind::BarStacked,
        "bar_stacked_100" | "barStacked100" => ChartKind::BarStacked100,
        "line" => ChartKind::Line,
        "line_stacked" | "lineStacked" => ChartKind::LineStacked,
        "area" => ChartKind::Area,
        "area_stacked" | "areaStacked" => ChartKind::AreaStacked,
        "area_stacked_100" | "areaStacked100" => ChartKind::AreaStacked100,
        "pie" => ChartKind::Pie,
        "doughnut" => ChartKind::Doughnut,
        "scatter" => ChartKind::Scatter,
        "bubble" => ChartKind::Bubble,
        "radar" => ChartKind::Radar,
        "combo" => ChartKind::Combo,
        "waterfall" => ChartKind::Waterfall,
        "funnel" => ChartKind::Funnel,
        "treemap" => ChartKind::Treemap,
        "histogram" => ChartKind::Histogram,
        "box_whisker" | "boxWhisker" => ChartKind::BoxWhisker,
        _ => return Err("不支持的图表类型".into()),
    })
}

fn parse_chart_theme(value: &str) -> Result<ChartThemeId, String> {
    Ok(match value {
        "cellan_modern" | "cellanModern" | "modern" => ChartThemeId::CellanModern,
        "financial" => ChartThemeId::Financial,
        "executive" => ChartThemeId::Executive,
        "morandi" => ChartThemeId::Morandi,
        "colorblind_safe" | "colorblindSafe" => ChartThemeId::ColorblindSafe,
        "dark_bi" | "darkBi" => ChartThemeId::DarkBi,
        "monochrome" => ChartThemeId::Monochrome,
        "office_classic" | "officeClassic" | "office" => ChartThemeId::OfficeClassic,
        _ => return Err(format!("不支持的图表主题：{value}")),
    })
}

fn parse_hex_rgb(raw: &str, field: &str) -> Result<[u8; 3], String> {
    let hex = raw
        .trim()
        .strip_prefix('#')
        .ok_or_else(|| format!("{field} 应为 #RRGGBB"))?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{field} 应为 #RRGGBB"));
    }
    let v = u32::from_str_radix(hex, 16).map_err(|_| format!("无效颜色 {field}"))?;
    Ok([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

fn opt_bool(args: &JsonValue, field: &str) -> Result<Option<bool>, String> {
    match args.get(field) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("{field} 需要布尔值")),
    }
}

fn opt_finite_f64(obj: &JsonValue, field: &str) -> Result<Option<Option<f64>>, String> {
    match obj.get(field) {
        None => Ok(None),
        Some(JsonValue::Null) => Ok(Some(None)),
        Some(v) => {
            let n = v
                .as_f64()
                .filter(|n| n.is_finite())
                .ok_or_else(|| format!("{field} 需要有限数值"))?;
            Ok(Some(Some(n)))
        }
    }
}

fn parse_line_dash(raw: &str) -> Result<LineDash, String> {
    Ok(match raw {
        "solid" => LineDash::Solid,
        "dash" => LineDash::Dash,
        "dot" | "sysDot" => LineDash::Dot,
        "dash_dot" | "dashDot" => LineDash::DashDot,
        _ => return Err(format!("不支持的线型：{raw}")),
    })
}

fn parse_label_pos(raw: &str) -> Result<&'static str, String> {
    Ok(match raw {
        "" | "default" | "auto" => "",
        "ctr" | "center" => "ctr",
        "inBase" | "in_base" => "inBase",
        "inEnd" | "in_end" => "inEnd",
        "outEnd" | "out_end" => "outEnd",
        "bestFit" | "best_fit" => "bestFit",
        "l" | "left" => "l",
        "r" | "right" => "r",
        "t" | "top" => "t",
        "b" | "bottom" => "b",
        _ => return Err(format!("不支持的数据标签位置：{raw}")),
    })
}

fn apply_axis_config(ax: &mut AxisConfig, obj: &JsonValue, name: &str) -> Result<(), String> {
    if !obj.is_object() {
        return Err(format!("{name} 应为坐标轴配置对象"));
    }
    if let Some(v) = obj.get("title") {
        if v.is_null() {
            ax.title.clear();
        } else {
            ax.title = v
                .as_str()
                .ok_or_else(|| format!("{name}.title 需要文本"))?
                .to_owned();
        }
    }
    if let Some(min) = opt_finite_f64(obj, "min")? {
        ax.min = min;
    }
    if let Some(max) = opt_finite_f64(obj, "max")? {
        ax.max = max;
    }
    if let (Some(lo), Some(hi)) = (ax.min, ax.max)
        && lo >= hi
    {
        return Err(format!("{name} 的 min 必须小于 max"));
    }
    if let Some(unit) = opt_finite_f64(obj, "major_unit")? {
        if let Some(u) = unit
            && u <= 0.0
        {
            return Err(format!("{name}.major_unit 必须大于 0"));
        }
        ax.major_unit = unit;
    }
    if let Some(log_base) = opt_finite_f64(obj, "log_base")? {
        if let Some(b) = log_base
            && !(2.0..=1000.0).contains(&b)
        {
            return Err(format!("{name}.log_base 应在 2..=1000 之间"));
        }
        ax.log_base = log_base;
    }
    if let Some(rev) = opt_bool(obj, "reverse")? {
        ax.reverse = rev;
    }
    if let Some(v) = obj.get("num_fmt") {
        if v.is_null() {
            ax.num_fmt.clear();
        } else {
            ax.num_fmt = v
                .as_str()
                .ok_or_else(|| format!("{name}.num_fmt 需要文本"))?
                .to_owned();
        }
    }
    if let Some(g) = opt_bool(obj, "gridlines")?.or(opt_bool(obj, "show_major_grid")?) {
        ax.show_major_grid = g;
    }
    if let Some(mg) = opt_bool(obj, "minor_gridlines")?.or(opt_bool(obj, "show_minor_grid")?) {
        ax.show_minor_grid = mg;
    }
    if let Some(h) = opt_bool(obj, "hidden")? {
        ax.hidden = h;
    }
    Ok(())
}

fn apply_chart_options(
    chart: &mut Chart,
    sh: &sheetcore::Sheet,
    args: &JsonValue,
) -> Result<(), String> {
    if let Some(v) = args.get("anchor").filter(|v| !v.is_null()) {
        let anchor_str = v.as_str().ok_or("anchor 应为 A1 范围字符串")?;
        let anchor_rect = super::checked_ai_range(anchor_str)
            .ok_or("anchor 应为有效的 A1 范围，例如 F2:N18")?;
        if anchor_rect.2 <= anchor_rect.0 || anchor_rect.3 <= anchor_rect.1 {
            return Err("anchor 应为包含宽高的 A1 范围，例如 F2:N18".into());
        }
        let was_free = chart.placement.is_free();
        chart.anchor = anchor_rect;
        chart.placement = ChartPlacement::CellFit;
        if was_free {
            let (w_emu, h_emu) = chart.size_emu_on_sheet(sh);
            chart.placement = ChartPlacement::FreeSize {
                col_off: 0,
                row_off: 0,
                width_emu: w_emu,
                height_emu: h_emu,
            }
            .normalized();
        }
        chart.sync_free_anchor_span_on_sheet(sh);
    }

    if let Some(v) = args.get("subtitle") {
        if v.is_null() {
            chart.subtitle.clear();
        } else {
            chart.subtitle = v.as_str().ok_or("subtitle 需要文本")?.to_owned();
        }
    }

    if let Some(leg) = opt_bool(args, "legend")? {
        chart.legend = leg;
        if leg && chart.legend_pos.is_empty() {
            chart.legend_pos = "r".into();
        } else if !leg {
            chart.legend_pos.clear();
        }
    }
    if let Some(v) = args.get("legend_pos").filter(|v| !v.is_null()) {
        let raw = v.as_str().ok_or("legend_pos 需要文本")?.trim();
        match raw {
            "top" | "t" => {
                chart.legend = true;
                chart.legend_pos = "t".into();
            }
            "bottom" | "b" => {
                chart.legend = true;
                chart.legend_pos = "b".into();
            }
            "left" | "l" => {
                chart.legend = true;
                chart.legend_pos = "l".into();
            }
            "right" | "r" => {
                chart.legend = true;
                chart.legend_pos = "r".into();
            }
            "none" | "" => {
                chart.legend = false;
                chart.legend_pos.clear();
            }
            _ => return Err("legend_pos 仅支持 top/bottom/left/right/none".into()),
        }
    }

    if let Some(dl) = args.get("data_labels").filter(|v| !v.is_null()) {
        if !dl.is_object() {
            return Err("data_labels 应为配置对象".into());
        }
        if let Some(b) = opt_bool(dl, "show_value")? {
            chart.show_labels = b;
        }
        if let Some(b) = opt_bool(dl, "show_category")? {
            chart.label_opts.show_cat = b;
        }
        if let Some(b) = opt_bool(dl, "show_series")? {
            chart.label_opts.show_ser = b;
        }
        if let Some(b) = opt_bool(dl, "show_percent")? {
            chart.label_opts.show_pct = b;
        }
        if let Some(b) = opt_bool(dl, "show_legend_key")? {
            chart.label_opts.show_legend_key = b;
        }
        if let Some(b) = opt_bool(dl, "leader_lines")? {
            chart.label_opts.leader_lines = b;
        }
        if let Some(v) = dl.get("position") {
            if v.is_null() {
                chart.label_opts.position.clear();
            } else {
                let pos = v.as_str().ok_or("data_labels.position 需要文本")?;
                chart.label_opts.position = parse_label_pos(pos.trim())?.to_owned();
            }
        }
        if let Some(v) = dl.get("num_fmt") {
            if v.is_null() {
                chart.label_opts.num_fmt.clear();
            } else {
                chart.label_opts.num_fmt = v
                    .as_str()
                    .ok_or("data_labels.num_fmt 需要文本")?
                    .to_owned();
            }
        }
    }

    if let Some(ax) = args.get("x_axis").filter(|v| !v.is_null()) {
        apply_axis_config(&mut chart.x_axis, ax, "x_axis")?;
    }
    if let Some(ax) = args.get("y_axis").filter(|v| !v.is_null()) {
        apply_axis_config(&mut chart.y_axis, ax, "y_axis")?;
    }
    if let Some(ax) = args.get("y2_axis").filter(|v| !v.is_null()) {
        apply_axis_config(&mut chart.y2_axis, ax, "y2_axis")?;
    }

    if let Some(v) = args.get("theme").filter(|v| !v.is_null()) {
        let raw = v.as_str().ok_or("theme 需要文本")?;
        chart.style.theme = parse_chart_theme(raw.trim())?;
    }

    if let Some(tl_val) = args.get("trendline") {
        if tl_val.is_null() {
            for s in &mut chart.series {
                s.trendlines.clear();
            }
        } else {
            if !chart_control_capabilities(chart.kind).trendlines {
                return Err(format!("{}不支持趋势线", chart.kind.label()));
            }
            let obj = tl_val.as_object().ok_or("trendline 应为配置对象或 null")?;
            let kind_str = obj
                .get("kind")
                .and_then(JsonValue::as_str)
                .ok_or("trendline 缺少 kind")?;
            let order_or_period = |default: u8, min: u8, max: u8, field: &str| -> Result<u8, String> {
                match obj.get("order").or_else(|| obj.get("period")).filter(|v| !v.is_null()) {
                    None => Ok(default),
                    Some(v) => v
                        .as_u64()
                        .and_then(|n| u8::try_from(n).ok())
                        .filter(|&n| (min..=max).contains(&n))
                        .ok_or_else(|| format!("trendline.{field} 应在 {min}..={max} 之间")),
                }
            };
            let kind = match kind_str.trim() {
                "linear" => TrendlineKind::Linear,
                "exponential" => TrendlineKind::Exponential,
                "logarithmic" => TrendlineKind::Logarithmic,
                "polynomial" => TrendlineKind::Polynomial(order_or_period(2, 2, 4, "order")?),
                "power" => TrendlineKind::Power,
                "moving_average" => {
                    TrendlineKind::MovingAverage(order_or_period(2, 2, 30, "order/period")?)
                }
                other => return Err(format!("不支持的趋势线类型：{other}")),
            };
            let sidx = match obj.get("series_index").filter(|v| !v.is_null()) {
                None => 0usize,
                Some(v) => v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or("trendline.series_index 应为非负整数")?,
            };
            if sidx >= chart.series.len() {
                return Err("trendline.series_index 超出系列数量".into());
            }
            let show_equation = opt_bool(tl_val, "show_eq")?
                .or(opt_bool(tl_val, "show_equation")?)
                .unwrap_or(true);
            let show_r2 = opt_bool(tl_val, "show_r2")?.unwrap_or(true);
            let forward = opt_finite_f64(tl_val, "forward")?.flatten().unwrap_or(0.0);
            let backward = opt_finite_f64(tl_val, "backward")?.flatten().unwrap_or(0.0);
            if forward < 0.0 || backward < 0.0 {
                return Err("trendline 的 forward/backward 不能为负数".into());
            }
            let name = match obj.get("name").filter(|v| !v.is_null()) {
                None => String::new(),
                Some(v) => v.as_str().ok_or("trendline.name 需要文本")?.to_owned(),
            };
            let color = match obj.get("color_hex").filter(|v| !v.is_null()) {
                None => None,
                Some(v) => {
                    let s = v.as_str().ok_or("trendline.color_hex 应为 #RRGGBB")?;
                    Some(parse_hex_rgb(s, "trendline.color_hex")?)
                }
            };
            let dash = match obj.get("dash").filter(|v| !v.is_null()) {
                None => LineDash::Dash,
                Some(v) => parse_line_dash(v.as_str().ok_or("trendline.dash 需要文本")?.trim())?,
            };
            chart.series[sidx].trendlines = vec![Trendline {
                kind,
                name,
                forward,
                backward,
                show_equation,
                show_r2,
                color,
                dash,
            }];
        }
    }

    if let Some(rl_val) = args.get("ref_lines").filter(|v| !v.is_null()) {
        let arr = rl_val.as_array().ok_or("ref_lines 应为数组")?;
        if !arr.is_empty() && !chart_control_capabilities(chart.kind).reference_lines {
            return Err(format!("{}不支持参考线", chart.kind.label()));
        }
        let mut parsed = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let obj = item
                .as_object()
                .ok_or_else(|| format!("ref_lines[{idx}] 应为对象"))?;
            let kind_str = match obj.get("kind").and_then(JsonValue::as_str) {
                Some(k) => k,
                None if obj.get("value").is_some_and(|v| !v.is_null()) => "fixed",
                None => return Err(format!("ref_lines[{idx}] 缺少 kind")),
            };
            let mode = match kind_str.trim() {
                "fixed" | "constant" => {
                    let v = opt_finite_f64(item, "value")?
                        .flatten()
                        .ok_or_else(|| format!("ref_lines[{idx}] fixed 类型需要数值 value"))?;
                    RefLineMode::Fixed(v)
                }
                "mean" | "average" | "avg" => RefLineMode::Mean,
                "median" => RefLineMode::Median,
                "min" => RefLineMode::Min,
                "max" => RefLineMode::Max,
                "percentile" => {
                    let raw = opt_finite_f64(item, "value")?
                        .flatten()
                        .ok_or_else(|| format!("ref_lines[{idx}] percentile 类型需要数值 value"))?;
                    let frac = if (0.0..=1.0).contains(&raw) {
                        raw
                    } else if raw > 1.0 && raw <= 100.0 {
                        raw / 100.0
                    } else {
                        return Err(format!("ref_lines[{idx}].value 分位数应在 0..=1 或 0..=100 之间"));
                    };
                    RefLineMode::Percentile(frac)
                }
                "band" => {
                    let low = opt_finite_f64(item, "low")?
                        .flatten()
                        .ok_or_else(|| format!("ref_lines[{idx}] band 类型需要 low"))?;
                    let high = opt_finite_f64(item, "high")?
                        .flatten()
                        .ok_or_else(|| format!("ref_lines[{idx}] band 类型需要 high"))?;
                    if low > high {
                        return Err(format!("ref_lines[{idx}] low 不能大于 high"));
                    }
                    RefLineMode::Band { low, high }
                }
                "std_dev_band" => RefLineMode::StdDevBand,
                other => return Err(format!("ref_lines[{idx}] 不支持的类型：{other}")),
            };
            let label = match obj.get("label").filter(|v| !v.is_null()) {
                None => mode.label().to_owned(),
                Some(v) => v
                    .as_str()
                    .ok_or_else(|| format!("ref_lines[{idx}].label 需要文本"))?
                    .to_owned(),
            };
            let color = match obj.get("color_hex").filter(|v| !v.is_null()) {
                None => [220, 76, 62],
                Some(v) => {
                    let s = v
                        .as_str()
                        .ok_or_else(|| format!("ref_lines[{idx}].color_hex 应为 #RRGGBB"))?;
                    parse_hex_rgb(s, "ref_lines[].color_hex")?
                }
            };
            let axis = match obj.get("axis").filter(|v| !v.is_null()) {
                None => RefLineAxis::YPrimary,
                Some(v) => match v
                    .as_str()
                    .ok_or_else(|| format!("ref_lines[{idx}].axis 需要文本"))?
                    .trim()
                {
                    "y1" | "y_primary" | "primary" => RefLineAxis::YPrimary,
                    "y2" | "y_secondary" | "secondary" => RefLineAxis::YSecondary,
                    "x" => RefLineAxis::X,
                    other => return Err(format!("ref_lines[{idx}].axis 不支持：{other}")),
                },
            };
            let dash = match obj.get("dash").filter(|v| !v.is_null()) {
                None => LineDash::Dash,
                Some(v) => parse_line_dash(
                    v.as_str()
                        .ok_or_else(|| format!("ref_lines[{idx}].dash 需要文本"))?
                        .trim(),
                )?,
            };
            parsed.push(ReferenceLine {
                label,
                axis,
                mode,
                color,
                dash,
            });
        }
        chart.ref_lines = parsed;
    }

    chart.sync_axis_compat();
    Ok(())
}

fn format_pivot_chart_source(book: &str, sheet_name: &str, pivot_name: &str) -> String {
    let book_prefix = if book.is_empty() {
        "[]".to_owned()
    } else {
        format!("[{book}]")
    };
    let book_needs_quote = book.contains(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.'));
    if needs_sheet_quotes(sheet_name) || book_needs_quote {
        let body = format!("{book_prefix}{sheet_name}").replace('\'', "''");
        format!("'{body}'!{pivot_name}")
    } else {
        format!("{book_prefix}{sheet_name}!{pivot_name}")
    }
}

fn unquote_sheet(raw: &str) -> String {
    let t = raw.trim();
    t.strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .map_or_else(|| t.to_owned(), |inner| inner.replace("''", "'"))
}

fn resolve_pivot_source_arg<'a>(
    wb: &'a sheetcore::Workbook,
    default_si: usize,
    raw: &str,
) -> Result<&'a PivotTableModel, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("pivot_source 不能为空".into());
    }
    let (sheet_hint, body) = match trimmed.rsplit_once('!') {
        Some((s, b)) => (Some(unquote_sheet(s)), b.trim()),
        None => (None, trimmed),
    };
    let target_si = if let Some(ref sh_name) = sheet_hint {
        Some(
            wb.sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(sh_name))
                .ok_or_else(|| format!("找不到 pivot_source 指定的工作表「{sh_name}」"))?,
        )
    } else {
        None
    };

    // 1. Match by pivot name (preferring specified/current sheet, then workbook-wide unique match)
    if let Some(tsi) = target_si {
        if let Some(p) = wb
            .pivots
            .iter()
            .find(|p| p.target_sheet == tsi && p.name.eq_ignore_ascii_case(body))
        {
            return Ok(p);
        }
    } else {
        if let Some(p) = wb
            .pivots
            .iter()
            .find(|p| p.target_sheet == default_si && p.name.eq_ignore_ascii_case(body))
        {
            return Ok(p);
        }
        let mut matches = wb.pivots.iter().filter(|p| p.name.eq_ignore_ascii_case(body));
        if let Some(first) = matches.next() {
            if matches.next().is_some() {
                return Err(format!("存在多个名为「{body}」的透视表，请加工作表前缀（如 Sheet1!{body}）"));
            }
            return Ok(first);
        }
    }

    // 2. Fallback: match by A1 cell address inside a pivot table
    let cell_si = target_si.unwrap_or(default_si);
    if let Some((r, c, _, _)) = super::checked_ai_range(body)
        && let Some(p) = wb.pivots.iter().find(|p| p.contains_cell(cell_si, r, c))
    {
        return Ok(p);
    }

    Err(format!("找不到 pivot_source「{trimmed}」对应的数据透视表"))
}

fn resolve_chart_source_range(
    wb: &sheetcore::Workbook,
    default_si: usize,
    raw: &str,
) -> Result<(usize, Region), String> {
    let trimmed = raw.trim();
    if let Some(rect) = super::checked_ai_range(trimmed) {
        return Ok((default_si, rect));
    }
    if let Some((sheet_opt, rect)) = parse_ref_rect(trimmed) {
        let si = match sheet_opt {
            Some(name) => wb
                .sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(&name))
                .ok_or_else(|| format!("找不到 source_range 指定的工作表「{name}」"))?,
            None => default_si,
        };
        return Ok((si, rect));
    }
    Err("source_range 应为有效的 A1 区域".into())
}

/// What a chart update changes besides its type and title, for the preview.
fn chart_changes(old: &Chart, new: &Chart) -> String {
    let mut out = Vec::new();
    if old.source_range != new.source_range {
        out.push(format!("数据源改为 {}", new.source_range));
    }
    if old.style.switch_row_col != new.style.switch_row_col {
        out.push("行列互换".to_owned());
    }
    if old.anchor != new.anchor {
        out.push(format!("位置改为 {}", describe(new.anchor)));
    }
    let lines = |chart: &Chart| -> Vec<Vec<Trendline>> {
        chart.series.iter().map(|s| s.trendlines.clone()).collect()
    };
    for (changed, what) in [
        (old.subtitle != new.subtitle, "副标题"),
        ((old.legend, &old.legend_pos) != (new.legend, &new.legend_pos), "图例"),
        (
            old.show_labels != new.show_labels || old.label_opts != new.label_opts,
            "数据标签",
        ),
        (old.x_axis != new.x_axis, "横轴"),
        (old.y_axis != new.y_axis, "纵轴"),
        (old.y2_axis != new.y2_axis, "次纵轴"),
        (old.style.theme != new.style.theme, "主题"),
        (lines(old) != lines(new), "趋势线"),
        (old.ref_lines != new.ref_lines, "参考线"),
    ] {
        if changed {
            out.push(format!("修改{what}"));
        }
    }
    if out.is_empty() { String::new() } else { format!("：{}", out.join("、")) }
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
        .filter(|v| !v.is_null())
        .map(|_| text(args, "kind").and_then(chart_kind))
        .transpose()?;
    let title = args
        .get("title")
        .filter(|v| !v.is_null())
        .map(|_| text(args, "title").map(str::to_owned))
        .transpose()?;
    if op == "create" {
        let kind = kind.unwrap_or(ChartKind::Column);
        let pivot_src_arg = args
            .get("pivot_source")
            .filter(|v| !v.is_null())
            .map(|_| text(args, "pivot_source"))
            .transpose()?;
        if let Some(pivot_ref) = pivot_src_arg {
            let pivot = resolve_pivot_source_arg(wb, si, pivot_ref)?;
            crate::pivot_ui::pivot_chart_capacity(pivot).map_err(|e| e.to_owned())?;
            let p_sh = wb.sheet(pivot.target_sheet);
            let mut chart = crate::pivot_ui::pivot_chart(
                pivot,
                p_sh,
                &wb.styles,
                wb.date_system,
                kind,
            )
            .ok_or("该透视表暂无可绘制的数据区域")?;
            if !chart
                .series
                .iter()
                .any(|series| series.vals.iter().any(|value| value.is_finite()))
            {
                return Err("关联透视表没有可绘制的数值系列".into());
            }
            chart.title = title.unwrap_or_else(|| pivot.name.clone());
            let book = wb
                .path
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|v| v.to_str())
                .unwrap_or("");
            chart.pivot_source = format_pivot_chart_source(book, &p_sh.name, &pivot.name);
            let r = pivot.rect.0.min(MAX_ROWS - 19);
            let c = pivot.rect.3.saturating_add(2).min(MAX_COLS - 10);
            chart.anchor = (r, c, r + 16, c + 8);
            chart.sync_free_anchor_span_on_sheet(sh);
            apply_chart_options(&mut chart, sh, args)?;

            return Ok(ObjectPlan {
                before: format!("{} 个图表", sh.charts.len()),
                after: format!(
                    "新增透视图{}「{}」，{} 个系列，关联透视表「{}」",
                    kind.label(),
                    chart.title,
                    chart.series.len(),
                    pivot.name
                ),
                guards: vec![
                    AreaGuard::new(wb, si, chart.anchor, Access::Chart),
                    AreaGuard::new(wb, pivot.target_sheet, pivot.rect, Access::Source),
                ],
                preview_sheet: si,
                area: chart.anchor,
                action: Action::NewChart(chart),
            });
        }

        let single_col_ok = kind == ChartKind::Histogram;
        if rect.2 <= rect.0 || (!single_col_ok && rect.3 <= rect.1) {
            return Err(if single_col_ok {
                "直方图至少需要两行数据".into()
            } else {
                "图表需要分类与数值列，至少两行两列".into()
            });
        }
        if rect.2 - rect.0 > 50_000 || rect.3 - rect.1 >= 256 {
            return Err("所选区域超过图表引擎单图 50001 行 / 256 列的上限".into());
        }
        let title = title.unwrap_or_else(|| kind.label().to_owned());
        let switch_row_col = opt_bool(args, "switch_row_col")?.unwrap_or(false);
        let mut chart = build_smart_chart(
            sh,
            &sh.name,
            rect,
            &title,
            kind,
            switch_row_col,
            Some(&wb.styles),
            wb.date_system,
        );
        chart.style.switch_row_col = switch_row_col;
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
        chart.sync_free_anchor_span_on_sheet(sh);
        apply_chart_options(&mut chart, sh, args)?;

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
            preview_sheet: si,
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
                || infer_source_rect(ch).is_some_and(|(name, src)| {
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
    let mut guards = vec![AreaGuard::new(wb, si, chart.anchor, Access::Chart)];
    let (after, area, action) = if op == "delete" {
        ("删除此图表".into(), chart.anchor, Action::DeleteChart(id))
    } else {
        if chart.kind == ChartKind::Unknown || chart.is_chartex {
            return Err("该图表使用未支持的原生图型，请在来源应用程序中编辑".into());
        }
        let mut updated = chart.clone();
        if let Some(t) = title {
            updated.title = t;
        }
        let req_switch = opt_bool(args, "switch_row_col")?;
        if let Some(src_val) = args.get("source_range").filter(|v| !v.is_null()) {
            if !updated.pivot_source.is_empty() {
                return Err("透视图数据源由关联透视表决定，不能直接修改 source_range".into());
            }
            if let Some(k) = kind {
                updated.kind = k;
            }
            let src_str = src_val.as_str().ok_or("source_range 应为 A1 范围字符串")?;
            let (src_si, src_rect) = resolve_chart_source_range(wb, si, src_str)?;
            let single_col_ok = updated.kind == ChartKind::Histogram;
            if src_rect.2 <= src_rect.0 || (!single_col_ok && src_rect.3 <= src_rect.1) {
                return Err("source_range 至少需要两行两列（直方图至少两行）".into());
            }
            if src_rect.2 - src_rect.0 > 50_000 || src_rect.3 - src_rect.1 >= 256 {
                return Err("source_range 超过图表引擎单图 50001 行 / 256 列的上限".into());
            }
            let src_sh = wb.sheet(src_si);
            let sw = req_switch.unwrap_or(updated.style.switch_row_col);
            let rebuilt = build_smart_chart(
                src_sh,
                &src_sh.name,
                src_rect,
                &updated.title,
                updated.kind,
                sw,
                Some(&wb.styles),
                wb.date_system,
            );
            if !rebuilt
                .series
                .iter()
                .any(|series| series.vals.iter().any(|value| value.is_finite()))
            {
                return Err("新的 source_range 没有可绘制的数值系列".into());
            }
            // Emptied so that the same range with rows and columns switched still rebinds.
            updated.source_range.clear();
            crate::chart_ui::rebind_chart_data(&mut updated, rebuilt);
            updated.style.switch_row_col = sw;
            guards.push(AreaGuard::new(wb, src_si, src_rect, Access::Source));
        } else if let Some(sw) = req_switch
            && sw != updated.style.switch_row_col
        {
            if !updated.pivot_source.is_empty() {
                return Err("透视图不支持行列互换".into());
            }
            let resolved_src = if !updated.source_range.is_empty() {
                parse_ref_rect(&updated.source_range)
            } else {
                infer_source_rect(&updated)
            }
            .and_then(|(sheet_opt, src_rect)| {
                let src_si = match sheet_opt.as_deref() {
                    Some(n) if !n.contains('[') && !n.contains(']') => wb
                        .sheets
                        .iter()
                        .position(|s| s.name.eq_ignore_ascii_case(n))?,
                    Some(_) => return None,
                    None => si,
                };
                Some((src_si, src_rect))
            });
            // Run switch_row_column before changing `updated.kind` so its reference
            // verification compares against the chart's current kind instead of failing
            // when `kind` and `switch_row_col` change simultaneously.
            if !switch_row_column(
                &mut updated,
                &wb.sheets,
                si,
                Some(&wb.styles),
                wb.date_system,
            ) {
                return Err("无法对该图表执行行列互换（可能缺少连续数据源区域）".into());
            }
            if let Some((src_si, src_rect)) = resolved_src {
                guards.push(AreaGuard::new(wb, src_si, src_rect, Access::Source));
            }
            if let Some(k) = kind {
                updated.kind = k;
                if k != chart.kind
                    && matches!(
                        k,
                        ChartKind::Scatter | ChartKind::Bubble | ChartKind::Histogram
                    )
                    && let Some((src_si, src_rect)) = resolved_src
                {
                    let src_sh = wb.sheet(src_si);
                    let rebuilt = build_smart_chart(
                        src_sh,
                        &src_sh.name,
                        src_rect,
                        &updated.title,
                        k,
                        sw,
                        Some(&wb.styles),
                        wb.date_system,
                    );
                    if rebuilt
                        .series
                        .iter()
                        .any(|series| series.vals.iter().any(|value| value.is_finite()))
                    {
                        updated.source_range.clear();
                        crate::chart_ui::rebind_chart_data(&mut updated, rebuilt);
                        updated.style.switch_row_col = sw;
                    }
                }
            }
        } else if let Some(k) = kind {
            updated.kind = k;
        }
        if let Some(k) = kind.filter(|&k| k != chart.kind) {
            crate::chart_ui::set_chart_kind(&mut updated, k);
            if k == ChartKind::Combo {
                split_combo_series(&mut updated.series);
            }
        }
        apply_chart_options(&mut updated, sh, args)?;
        if updated == *chart {
            return Err("图表属性与请求相同".into());
        }
        if updated.anchor != chart.anchor {
            guards.push(AreaGuard::new(wb, si, updated.anchor, Access::Chart));
        }
        let next_area = updated.anchor;
        (
            format!(
                "{}「{}」{}",
                updated.kind.label(),
                updated.title,
                chart_changes(chart, &updated)
            ),
            next_area,
            Action::EditChart {
                id,
                updated: Box::new(updated),
            },
        )
    };
    Ok(ObjectPlan {
        before,
        after,
        guards,
        preview_sheet: si,
        area,
        action,
    })
}

fn parse_relative_col_val(val: &JsonValue, field: &str, rect: Region) -> Result<u32, String> {
    let col = val
        .as_u64()
        .and_then(|c| u32::try_from(c).ok())
        .filter(|c| (1..=rect.3 - rect.1 + 1).contains(c))
        .ok_or_else(|| format!("{field} 超出源区域"))?;
    Ok(rect.1 + (col - 1))
}

fn relative_col(args: &JsonValue, field: &str, rect: Region) -> Result<u32, String> {
    parse_relative_col_val(&args[field], field, rect)
}

fn parse_agg(raw: &str) -> Result<Agg, String> {
    Ok(match raw {
        "sum" => Agg::Sum,
        "count" => Agg::Count,
        "average" | "avg" => Agg::Avg,
        "min" => Agg::Min,
        "max" => Agg::Max,
        "product" => Agg::Product,
        "count_numbers" | "count_nums" | "countNums" => Agg::CountNums,
        "stddev" | "std_dev" | "stdDev" => Agg::StdDev,
        "stddevp" | "std_dev_p" | "stdDevp" => Agg::StdDevP,
        "var" => Agg::Var,
        "varp" | "var_p" => Agg::VarP,
        "distinct_count" | "median" => {
            return Err("普通工作表透视表支持求和、计数等标准汇总方式，请重新选择".into());
        }
        _ => return Err("不支持的汇总方式".into()),
    })
}

fn parse_show_as(raw: &str) -> Result<ShowAs, String> {
    Ok(match raw {
        "normal" => ShowAs::Normal,
        "percent_of_row" | "percentOfRow" => ShowAs::PercentOfRow,
        "percent_of_column" | "percent_of_col" | "percentOfCol" | "percentOfColumn" => {
            ShowAs::PercentOfColumn
        }
        "percent_of_total" | "percentOfTotal" => ShowAs::PercentOfTotal,
        "percent_of_parent_row" | "percentOfParentRow" => ShowAs::PercentOfParentRow,
        "percent_of_parent_col" | "percent_of_parent_column" | "percentOfParentCol" => {
            ShowAs::PercentOfParentCol
        }
        "percent_of_parent" | "percentOfParent" => ShowAs::PercentOfParent,
        "running_total" | "runTotal" => ShowAs::RunningTotal,
        "percent_running_total" | "percentOfRunningTotal" => ShowAs::PercentRunningTotal,
        "rank_desc" | "rankDescending" => ShowAs::RankDesc,
        "rank_asc" | "rankAscending" => ShowAs::RankAsc,
        "diff_prev" | "difference" => ShowAs::DifferencePrev,
        "percent_diff_prev" | "percentDiff" => ShowAs::PercentDifferencePrev,
        "percent_of_item" | "percent" => ShowAs::PercentOfItem,
        "index" => ShowAs::Index,
        _ => return Err(format!("不支持的值显示方式 show_as：{raw}")),
    })
}

fn parse_group_by(obj: &serde_json::Map<String, JsonValue>) -> Result<GroupBy, String> {
    let Some(raw) = obj
        .get("group_by")
        .filter(|v| !v.is_null())
        .map(|v| v.as_str().ok_or("group_by 需要文本"))
        .transpose()?
    else {
        return Ok(GroupBy::None);
    };
    Ok(match raw.trim() {
        "none" | "" => GroupBy::None,
        "year" => GroupBy::Year,
        "quarter" => GroupBy::Quarter,
        "month" => GroupBy::Month,
        "week" => GroupBy::Week,
        "day" => GroupBy::Day,
        "hours" | "hour" => GroupBy::Hours,
        "minutes" | "minute" => GroupBy::Minutes,
        "seconds" | "second" => GroupBy::Seconds,
        "bucket" => {
            let size = obj
                .get("bucket_size")
                .and_then(JsonValue::as_f64)
                .filter(|n| n.is_finite() && *n > 0.0)
                .ok_or("group_by 为 bucket 时需要正数 bucket_size")?;
            GroupBy::Bucket(size)
        }
        other => return Err(format!("不支持的透视表分组方式 group_by：{other}")),
    })
}

fn parse_field_sort(obj: &serde_json::Map<String, JsonValue>) -> Result<FieldSortMode, String> {
    let Some(raw) = obj
        .get("sort")
        .filter(|v| !v.is_null())
        .map(|v| v.as_str().ok_or("sort 需要文本"))
        .transpose()?
    else {
        return Ok(FieldSortMode::PinyinAsc);
    };
    let val_idx = match obj.get("sort_value_index").filter(|v| !v.is_null()) {
        None => 0usize,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or("sort_value_index 应为非负整数")?,
    };
    Ok(match raw.trim() {
        "pinyin_asc" | "asc" | "label_asc" => FieldSortMode::PinyinAsc,
        "pinyin_desc" | "desc" | "label_desc" => FieldSortMode::PinyinDesc,
        "value_desc" => FieldSortMode::ValueDesc(val_idx),
        "value_asc" => FieldSortMode::ValueAsc(val_idx),
        "source" => FieldSortMode::Source,
        "manual" => FieldSortMode::Manual,
        other => return Err(format!("不支持的字段排序方式 sort：{other}")),
    })
}

fn parse_axis_columns(
    arr: &JsonValue,
    field_name: &str,
    source: Region,
) -> Result<(Vec<AxisField>, Vec<AxisFieldExt>), String> {
    let items = arr
        .as_array()
        .ok_or_else(|| format!("{field_name} 应为数组"))?;
    let mut fields = Vec::with_capacity(items.len());
    let mut exts = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        if let Some(obj) = item.as_object() {
            let col_val = obj
                .get("column")
                .or_else(|| obj.get("col"))
                .ok_or_else(|| format!("{field_name}[{i}] 缺少 column"))?;
            let col = parse_relative_col_val(col_val, field_name, source)?;
            let group = parse_group_by(obj)?;
            let sort = parse_field_sort(obj)?;
            let mut ext = AxisFieldExt::default();
            ext.sort = sort;
            fields.push(AxisField { col, group });
            exts.push(ext);
        } else {
            let col = parse_relative_col_val(item, field_name, source)?;
            fields.push(AxisField::plain(col));
            exts.push(AxisFieldExt::default());
        }
    }
    Ok((fields, exts))
}

/// Keys of the field members written as the report shows them. A name without a member would
/// leave the report empty.
fn pivot_members(
    wb: &sheetcore::Workbook,
    sheet: &sheetcore::Sheet,
    source: Region,
    col: u32,
    names: &[String],
) -> Result<Vec<String>, String> {
    use sheetcore::pivot::{member_date, member_matches};
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let items = sheetcore::formula::with_date_system(wb.date_system, || {
        distinct_field_items_with_styles(sheet, Some(&wb.styles), source, col, &GroupBy::None)
    });
    let mut keys = Vec::new();
    for name in names {
        let date = sheetcore::clipboard_xmlss::iso_to_serial(wb.date_system, name)
            .map(|(serial, _)| serial);
        let found = keys.len();
        keys.extend(
            items
                .iter()
                .filter(|item| {
                    item.label == *name
                        || member_matches(&item.key, name)
                        || (date.is_some() && member_date(&item.key) == date)
                })
                .map(|item| item.key.clone()),
        );
        if keys.len() == found {
            return Err(format!("筛选字段中没有「{name}」这一项"));
        }
    }
    let mut seen = std::collections::HashSet::new();
    keys.retain(|key| seen.insert(key.clone()));
    Ok(keys)
}

fn parse_filter_columns(
    wb: &sheetcore::Workbook,
    sheet: &sheetcore::Sheet,
    arr: &JsonValue,
    source: Region,
) -> Result<Vec<FilterField>, String> {
    let items = arr
        .as_array()
        .ok_or("filter_columns 应为数组")?;
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        if let Some(obj) = item.as_object() {
            let col_val = obj
                .get("column")
                .or_else(|| obj.get("col"))
                .ok_or_else(|| format!("filter_columns[{i}] 缺少 column"))?;
            let col = parse_relative_col_val(col_val, "filter_columns", source)?;
            let keep = match obj.get("keep").filter(|v| !v.is_null()) {
                None => Vec::new(),
                Some(v) => v
                    .as_array()
                    .ok_or_else(|| format!("filter_columns[{i}].keep 应为文本数组"))?
                    .iter()
                    .map(|x| {
                        x.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| format!("filter_columns[{i}].keep 只能包含文本"))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            };
            out.push(FilterField { col, keep: pivot_members(wb, sheet, source, col, &keep)? });
        } else {
            let col = parse_relative_col_val(item, "filter_columns", source)?;
            out.push(FilterField {
                col,
                keep: Vec::new(),
            });
        }
    }
    Ok(out)
}

fn parse_value_fields(
    arr: &JsonValue,
    source: Region,
) -> Result<(Vec<ValueField>, Vec<ValueFieldExt>), String> {
    let items = arr.as_array().ok_or("values 应为值字段对象数组")?;
    let mut fields = Vec::with_capacity(items.len());
    let mut exts = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("values[{i}] 应为对象"))?;
        let col_val = obj
            .get("column")
            .or_else(|| obj.get("col"))
            .ok_or_else(|| format!("values[{i}] 缺少 column"))?;
        let col = parse_relative_col_val(col_val, "values[].column", source)?;
        let agg = match obj
            .get("aggregation")
            .or_else(|| obj.get("agg"))
            .filter(|v| !v.is_null())
        {
            None => Agg::Sum,
            Some(v) => parse_agg(
                v.as_str()
                    .ok_or_else(|| format!("values[{i}].aggregation 需要文本"))?
                    .trim(),
            )?,
        };
        let label = match obj
            .get("label")
            .or_else(|| obj.get("name"))
            .filter(|v| !v.is_null())
        {
            None => None,
            Some(v) => {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("values[{i}].label 需要文本"))?;
                (!s.trim().is_empty()).then(|| s.to_owned())
            }
        };
        let show_as = match obj.get("show_as").filter(|v| !v.is_null()) {
            None => ShowAs::Normal,
            Some(v) => parse_show_as(
                v.as_str()
                    .ok_or_else(|| format!("values[{i}].show_as 需要文本"))?
                    .trim(),
            )?,
        };
        let num_format = match obj.get("num_format").filter(|v| !v.is_null()) {
            None => None,
            Some(v) => {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("values[{i}].num_format 需要文本"))?;
                (!s.trim().is_empty()).then(|| s.to_owned())
            }
        };
        fields.push(ValueField {
            col,
            agg,
            label,
            show_as,
            base: None,
        });
        exts.push(ValueFieldExt {
            num_format,
            ..Default::default()
        });
    }
    Ok((fields, exts))
}

/// Whether entry `i` of a field list names one of `keys` itself.
fn names_key(items: &JsonValue, i: usize, keys: &[&str]) -> bool {
    items[i]
        .as_object()
        .is_some_and(|o| keys.iter().any(|k| o.get(*k).is_some_and(|v| !v.is_null())))
}

/// Replaces the fields of a pivot. A field that stays keeps its filters, sorting, captions and
/// formats unless the request names them, and rankings follow their value field.
fn update_pivot_fields(
    wb: &sheetcore::Workbook,
    sheet: &sheetcore::Sheet,
    model: &mut PivotTableModel,
    args: &JsonValue,
) -> Result<(), String> {
    let source = model.spec.source;
    let given = |key: &str| args.get(key).filter(|v| !v.is_null());
    if let Some(items) = given("values") {
        let (mut values, mut exts) = parse_value_fields(items, source)?;
        let old = std::mem::take(&mut model.spec.values);
        let old_ext = std::mem::take(&mut model.options.val_ext);
        let mut moved: Vec<Option<usize>> = vec![None; old.len()];
        // An entry with an aggregation means exactly that field; one without takes the next
        // remaining field of its column.
        for by_agg in [true, false] {
            for i in 0..values.len() {
                if names_key(items, i, &["aggregation", "agg"]) != by_agg {
                    continue;
                }
                let Some(j) = old.iter().enumerate().position(|(j, o)| {
                    moved[j].is_none()
                        && o.col == values[i].col
                        && (!by_agg || o.agg == values[i].agg)
                }) else {
                    continue;
                };
                moved[j] = Some(i);
                let (value, prior) = (&mut values[i], &old[j]);
                value.agg = prior.agg;
                if !names_key(items, i, &["label", "name"]) {
                    value.label = prior.label.clone();
                }
                if !names_key(items, i, &["show_as"]) {
                    value.show_as = prior.show_as;
                    value.base = prior.base.clone();
                }
                let format = std::mem::take(&mut exts[i]).num_format;
                exts[i] = old_ext.get(j).cloned().unwrap_or_default();
                if names_key(items, i, &["num_format"]) {
                    exts[i].num_format = format;
                }
            }
        }
        let count = values.len();
        model.options.remap_value_indices(|k| {
            moved.get(k).copied().unwrap_or_else(|| Some(k - old.len() + count))
        });
        model.spec.values = values;
        model.options.val_ext = exts;
    }
    let old: Vec<(AxisField, AxisFieldExt)> = model
        .spec
        .rows
        .iter()
        .cloned()
        .zip(model.options.row_ext.iter().cloned())
        .chain(model.spec.cols.iter().cloned().zip(model.options.col_ext.iter().cloned()))
        .collect();
    let mut used = vec![false; old.len()];
    for (key, is_row) in [("row_columns", true), ("col_columns", false)] {
        let Some(items) = given(key) else {
            continue;
        };
        let (mut fields, mut exts) = parse_axis_columns(items, key, source)?;
        for i in 0..fields.len() {
            let grouped = names_key(items, i, &["group_by"]);
            let Some(j) = old.iter().enumerate().position(|(j, (o, _))| {
                !used[j] && o.col == fields[i].col && (!grouped || *o == fields[i])
            }) else {
                continue;
            };
            used[j] = true;
            fields[i] = old[j].0.clone();
            let sort = exts[i].sort;
            exts[i] = old[j].1.clone();
            if names_key(items, i, &["sort"]) {
                exts[i].sort = sort;
            }
        }
        let (spec, ext, collapsed) = if is_row {
            (&mut model.spec.rows, &mut model.options.row_ext, &mut model.options.collapsed_rows)
        } else {
            (&mut model.spec.cols, &mut model.options.col_ext, &mut model.options.collapsed_cols)
        };
        if *spec != fields {
            // Collapsed paths are positions in the previous field order.
            collapsed.clear();
        }
        *spec = fields;
        *ext = exts;
    }
    if let Some(items) = given("filter_columns") {
        let mut filters = parse_filter_columns(wb, sheet, items, source)?;
        for (i, filter) in filters.iter_mut().enumerate() {
            if !names_key(items, i, &["keep"])
                && let Some(prior) = model.spec.filters.iter().find(|f| f.col == filter.col)
            {
                filter.keep = prior.keep.clone();
            }
        }
        model.spec.filters = filters;
    }
    Ok(())
}

/// Refuse field lists the report or its file cannot hold: one field with the same grouping
/// twice, a report filter that is also a row or column, and a sort by a value that is not there.
fn check_pivot_fields(
    spec: &PivotSpec2,
    options: &PivotTableOptions,
    header: impl Fn(u32) -> String,
) -> Result<(), String> {
    let axes: Vec<&AxisField> = spec.rows.iter().chain(&spec.cols).collect();
    for (i, field) in axes.iter().enumerate() {
        if axes[..i].contains(field) {
            return Err(format!("字段「{}」在行、列区域中重复", header(field.col)));
        }
    }
    for (i, filter) in spec.filters.iter().enumerate() {
        if spec.filters[..i].iter().any(|f| f.col == filter.col)
            || axes.iter().any(|f| f.col == filter.col)
        {
            return Err(format!(
                "字段「{}」不能重复用作筛选，或同时用作筛选和行、列",
                header(filter.col)
            ));
        }
    }
    let count = spec.values.len() + options.calc_fields.len();
    for ext in options.row_ext.iter().chain(&options.col_ext) {
        if let FieldSortMode::ValueAsc(i) | FieldSortMode::ValueDesc(i) = ext.sort
            && i >= count
        {
            return Err(format!("sort_value_index {i} 超出值字段数量（共 {count} 个，从 0 开始）"));
        }
    }
    Ok(())
}

/// Columns filtered before an update and no longer filtered after it.
fn dropped_filters(old: &PivotTableModel, new: &PivotTableModel) -> Vec<u32> {
    let filtered = |model: &PivotTableModel| -> Vec<u32> {
        let axis = |fields: &[AxisField], exts: &[AxisFieldExt]| -> Vec<u32> {
            fields.iter().zip(exts).filter(|(_, e)| e.is_filtered()).map(|(f, _)| f.col).collect()
        };
        let mut cols = axis(&model.spec.rows, &model.options.row_ext);
        cols.extend(axis(&model.spec.cols, &model.options.col_ext));
        cols.extend(model.spec.filters.iter().filter(|f| !f.keep.is_empty()).map(|f| f.col));
        cols
    };
    let kept = filtered(new);
    let mut out: Vec<u32> = filtered(old).into_iter().filter(|col| !kept.contains(col)).collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn apply_pivot_options(
    opts: &mut PivotTableOptions,
    layout: &mut PivotLayout,
    args: &JsonValue,
) -> Result<(), String> {
    if let Some(v) = args.get("layout").filter(|v| !v.is_null()) {
        let raw = v.as_str().ok_or("layout 需要文本")?.trim();
        match raw {
            "compact" => {
                opts.report_layout = ReportLayout::Compact;
                layout.tabular = false;
            }
            "outline" => {
                opts.report_layout = ReportLayout::Outline;
                layout.tabular = false;
            }
            "tabular" => {
                opts.report_layout = ReportLayout::Tabular;
                layout.tabular = true;
            }
            _ => return Err("layout 仅支持 compact/outline/tabular".into()),
        }
    }
    if let Some(v) = args.get("subtotals").filter(|v| !v.is_null()) {
        let raw = v.as_str().ok_or("subtotals 需要文本")?.trim();
        match raw {
            "bottom" => {
                opts.subtotal_pos = SubtotalPos::Bottom;
                layout.subtotals = true;
            }
            "top" => {
                opts.subtotal_pos = SubtotalPos::Top;
                layout.subtotals = true;
            }
            "off" | "none" => {
                opts.subtotal_pos = SubtotalPos::Off;
                layout.subtotals = false;
            }
            _ => return Err("subtotals 仅支持 bottom/top/off".into()),
        }
    }
    if let Some(b) = opt_bool(args, "row_grand_totals")? {
        opts.row_grand_totals = b;
        layout.grand_totals = b;
    }
    if let Some(b) = opt_bool(args, "col_grand_totals")? {
        opts.col_grand_totals = b;
    }
    if let Some(v) = args.get("style_name").filter(|v| !v.is_null()) {
        let s = v.as_str().ok_or("style_name 需要文本")?.trim();
        opts.style_name = Some(s.to_owned());
        opts.style_theme = PivotStyleTheme::from_ooxml_name(Some(s));
    }
    if let Some(b) = opt_bool(args, "banded_rows")? {
        opts.banded_rows = b;
    }
    if let Some(b) = opt_bool(args, "banded_cols")? {
        opts.banded_cols = b;
    }
    if let Some(b) = opt_bool(args, "repeat_labels")? {
        opts.repeat_labels = b;
    }
    Ok(())
}

fn validate_pivot_name(
    wb: &sheetcore::Workbook,
    raw: &str,
    exclude_id: Option<u64>,
) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 255 {
        return Err("透视表名称不能为空且不超过 255 个字符".into());
    }
    if name.contains('!') || name.chars().any(char::is_control) {
        return Err("透视表名称不能包含感叹号「!」或控制字符".into());
    }
    if wb
        .pivots
        .iter()
        .any(|p| Some(p.id) != exclude_id && p.name.eq_ignore_ascii_case(name))
        || wb
            .external_pivots
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(name))
    {
        return Err(format!("已存在名为「{name}」的数据透视表"));
    }
    Ok(name.to_owned())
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
        let has_rich_fields = args.get("row_columns").is_some_and(|v| !v.is_null())
            || args.get("col_columns").is_some_and(|v| !v.is_null())
            || args.get("filter_columns").is_some_and(|v| !v.is_null())
            || args.get("values").is_some_and(|v| !v.is_null());

        let (rows, row_ext) = if let Some(rc) = args.get("row_columns").filter(|v| !v.is_null()) {
            parse_axis_columns(rc, "row_columns", rect)?
        } else if args.get("group_column").is_some_and(|v| !v.is_null()) {
            let group = relative_col(args, "group_column", rect)?;
            (vec![AxisField::plain(group)], vec![AxisFieldExt::default()])
        } else if !has_rich_fields {
            let group = relative_col(args, "group_column", rect)?;
            (vec![AxisField::plain(group)], vec![AxisFieldExt::default()])
        } else {
            (Vec::new(), Vec::new())
        };

        let (cols, col_ext) = if let Some(cc) = args.get("col_columns").filter(|v| !v.is_null()) {
            parse_axis_columns(cc, "col_columns", rect)?
        } else {
            (Vec::new(), Vec::new())
        };

        let filters = if let Some(fc) = args.get("filter_columns").filter(|v| !v.is_null()) {
            parse_filter_columns(wb, sh, fc, rect)?
        } else {
            Vec::new()
        };

        let (values, val_ext) = if let Some(vs) = args.get("values").filter(|v| !v.is_null()) {
            parse_value_fields(vs, rect)?
        } else if args.get("value_column").is_some_and(|v| !v.is_null()) || !has_rich_fields {
            let value = relative_col(args, "value_column", rect)?;
            let agg = parse_agg(
                args.get("aggregation")
                    .filter(|v| !v.is_null())
                    .map(|_| text(args, "aggregation"))
                    .transpose()?
                    .unwrap_or("sum"),
            )?;
            (
                vec![ValueField {
                    col: value,
                    agg,
                    label: None,
                    show_as: Default::default(),
                    base: None,
                }],
                vec![ValueFieldExt::default()],
            )
        } else {
            (Vec::new(), Vec::new())
        };

        if rows.is_empty() && cols.is_empty() && values.is_empty() {
            return Err("透视表至少需要一个行字段、列字段或值字段".into());
        }

        let custom_name = match args.get("name").filter(|v| !v.is_null()) {
            None => None,
            Some(_) => Some(validate_pivot_name(wb, text(args, "name")?, None)?),
        };

        let new_sheet = opt_bool(args, "new_sheet")?.unwrap_or(false);
        let (dest_si, dest_anchor) = if new_sheet {
            if wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                return Err("工作簿结构已受保护，无法新建工作表".into());
            }
            (si + 1, (2u32, 0u32))
        } else {
            let dest_raw = text(args, "destination")?;
            let (sheet_from_dest, cell_part) = match dest_raw.rsplit_once('!') {
                Some((s, c)) => (Some(unquote_sheet(s)), c.trim()),
                None => (None, dest_raw.trim()),
            };
            let dsi = if let Some(ds) = args
                .get("destination_sheet")
                .filter(|v| !v.is_null())
                .map(|_| text(args, "destination_sheet"))
                .transpose()?
            {
                wb.sheets
                    .iter()
                    .position(|s| s.name.eq_ignore_ascii_case(ds.trim()))
                    .ok_or_else(|| format!("未找到目标工作表「{ds}」"))?
            } else if let Some(sh_name) = sheet_from_dest {
                wb.sheets
                    .iter()
                    .position(|s| s.name.eq_ignore_ascii_case(&sh_name))
                    .ok_or_else(|| format!("未找到目标工作表「{sh_name}」"))?
            } else {
                si
            };
            let dest = super::checked_ai_range(cell_part)
                .ok_or("destination 需要表格内的 A1 单格地址")?;
            if dest.0 != dest.2 || dest.1 != dest.3 {
                return Err("destination 需要一个起始单格".into());
            }
            (dsi, (dest.0, dest.1))
        };

        let mut layout = PivotLayout::default();
        let mut opts = PivotTableOptions {
            auto_expand_source: false,
            auto_refresh: true,
            row_ext,
            col_ext,
            val_ext,
            ..Default::default()
        };
        apply_pivot_options(&mut opts, &mut layout, args)?;

        let spec = PivotSpec2 {
            source: rect,
            rows,
            cols,
            values,
            filters,
            layout,
        };
        let display_name = custom_name
            .clone()
            .unwrap_or_else(|| "数据透视表".into());
        let mut model = PivotTableModel::new(
            display_name.clone(),
            sh.name.clone(),
            Some(sh.identity),
            dest_si,
            dest_anchor,
            spec.clone(),
        );
        model.options = opts;
        model.ensure_ext_synced();
        check_pivot_fields(&model.spec, &model.options, |col| {
            sheetcore::style::format_cell_display(sh, &wb.styles, wb.date_system, rect.0, col)
        })?;
        let computed = sheetcore::formula::with_date_system(wb.date_system, || {
            compute_table_with_styles(sh, &wb.styles, &model)
        });
        let area = crate::pivot_ui::pivot_output_rect(&model, &computed)?;
        if !new_sheet {
            let same_sheet_source = (dest_si == si).then_some(rect);
            validate_output(wb, dest_si, area, same_sheet_source, None)?;
        }
        let wizard = PivotCreateWizard {
            moving: None,
            source_sheet_idx: si,
            source_sheet_name: sh.name.clone(),
            source_rect: rect,
            source_text: describe(rect),
            has_source: true,
            dest_new_sheet: new_sheet,
            dest_sheet_idx: if new_sheet { si } else { dest_si },
            dest_cell_text: cell_name(dest_anchor.0, dest_anchor.1),
            dest_cell_manual: true,
            profile_basis: None,
            profiles: vec![],
            presets: vec![PivotPreset {
                title: "自定义汇总".into(),
                subtitle: String::new(),
                spec: model.spec.clone(),
                options: model.options.clone(),
            }],
            selected_preset: Some(0),
            auto_expand: false,
            auto_refresh: true,
            error_msg: None,
            pick_target: None,
            pick_time: 0.0,
            pick_saw_grid_press: false,
            pick_last_sheet: if new_sheet { si } else { dest_si },
            pick_last_sel: dest_anchor,
            pick_last_sel_end: dest_anchor,
            orig_sheet_idx: si,
            orig_sel: dest_anchor,
            orig_sel_end: dest_anchor,
            custom_name,
        };

        let header_of = |col: u32| {
            sheetcore::style::format_cell_display(sh, &wb.styles, wb.date_system, rect.0, col)
        };
        let dest_label = if new_sheet {
            "新工作表".into()
        } else if dest_si != si {
            format!("{}!{}", wb.sheet(dest_si).name, describe(area))
        } else {
            describe(area)
        };
        let before = if new_sheet {
            "新建工作表".into()
        } else {
            format!("空白区域 {dest_label}")
        };
        let row_desc = if model.spec.rows.is_empty() {
            "无行字段".into()
        } else {
            model
                .spec
                .rows
                .iter()
                .map(|f| format!("「{}」", header_of(f.col)))
                .collect::<Vec<_>>()
                .join("、")
        };
        let val_desc = if model.spec.values.is_empty() {
            "无值字段".into()
        } else {
            model
                .spec
                .values
                .iter()
                .map(|v| format!("「{}」({})", header_of(v.col), v.agg.label()))
                .collect::<Vec<_>>()
                .join("、")
        };
        let mut guards = vec![AreaGuard::new(wb, si, rect, Access::Source)];
        if !new_sheet {
            guards.push(AreaGuard::new(wb, dest_si, area, Access::Pivot));
        }
        return Ok(ObjectPlan {
            before,
            after: format!(
                "在 {dest_label} 按 {row_desc} 分组，汇总 {val_desc}。结果预览 {}",
                sample_pivot(&computed)
            ),
            preview_sheet: if new_sheet { si } else { dest_si },
            area: if new_sheet { rect } else { area },
            guards,
            action: Action::NewPivot(wizard, computed),
        });
    }
    if !matches!(op, "refresh" | "update" | "add_slicer" | "delete") {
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

    if op == "add_slicer" {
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
        let source_sheet = wb.sheet(source_idx);
        let src_rect = crate::pivot_ui::resolved_pivot_source(wb, source_idx, current)?;
        let col_arg = args.get("column").ok_or("add_slicer 缺少 column")?;
        let col = if let Some(name_str) = col_arg.as_str() {
            let want = name_str.trim();
            if want.is_empty() {
                return Err("column 不能为空".into());
            }
            (src_rect.1..=src_rect.3)
                .find(|&c| {
                    sheetcore::style::format_cell_display(
                        source_sheet,
                        &wb.styles,
                        wb.date_system,
                        src_rect.0,
                        c,
                    )
                    .trim()
                    .eq_ignore_ascii_case(want)
                })
                .ok_or_else(|| format!("在透视表源表头中找不到字段「{want}」"))?
        } else {
            parse_relative_col_val(col_arg, "column", src_rect)?
        };
        let timeline = opt_bool(args, "timeline")?.unwrap_or(false);
        if timeline && !crate::pivot_ui::source_col_is_dates(wb, source_sheet, src_rect, col) {
            return Err("日程表只能用于每一项都是日期的字段".into());
        }
        if current
            .options
            .slicers
            .iter()
            .any(|s| s.col == col && s.timeline == timeline)
        {
            return Err(if timeline {
                "该字段已存在日程表".into()
            } else {
                "该字段已存在切片器".into()
            });
        }
        let default_title = {
            let hdr = sheetcore::style::format_cell_display(
                source_sheet,
                &wb.styles,
                wb.date_system,
                src_rect.0,
                col,
            );
            if hdr.trim().is_empty() {
                sheetcore::model::col_label(col)
            } else {
                hdr
            }
        };
        let title = match args.get("title").filter(|v| !v.is_null()) {
            None => default_title,
            Some(_) => text(args, "title")?.to_owned(),
        };
        let columns = match args.get("columns").filter(|v| !v.is_null()) {
            None => {
                if timeline {
                    1
                } else {
                    2
                }
            }
            Some(v) => v
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .filter(|&n| (1..=8).contains(&n))
                .ok_or("columns 应为 1..=8 的整数")?,
        };
        let width = opt_finite_f64(args, "width")?
            .flatten()
            .map(|w| (w as f32).clamp(120.0, 900.0))
            .unwrap_or(if timeline { 312.0 } else { 224.0 });
        let height = opt_finite_f64(args, "height")?
            .flatten()
            .map(|h| (h as f32).clamp(80.0, 800.0))
            .unwrap_or(if timeline { 138.0 } else { 196.0 });
        let style_preset = match args.get("style_preset").filter(|v| !v.is_null()) {
            None => 0u8,
            Some(v) => v
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .filter(|&n| n <= 5)
                .ok_or("style_preset 应为 0..=5")?,
        };
        let multi_select = opt_bool(args, "multi_select")?.unwrap_or(false);
        let timeline_level = match args.get("timeline_level").filter(|v| !v.is_null()) {
            None => 2u8,
            Some(v) => v
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .filter(|&n| n <= 3)
                .ok_or("timeline_level 应为 0..=3（0=年/1=季/2=月/3=日）")?,
        };
        let offset = current.options.slicers.len() as f32;
        let anchor_x = ((current.rect.3 + 2) as f32) * 64.0 + offset * 28.0;
        let anchor_y = (current.anchor.0 as f32) * 20.0 + offset * 24.0;
        let slicer = PivotSlicerSpec {
            id: next_pivot_id(),
            col,
            title: title.clone(),
            pos: [anchor_x, anchor_y],
            width,
            height,
            columns,
            style_preset,
            multi_select,
            timeline,
            timeline_level,
            ..Default::default()
        };
        let kind_label = if timeline { "日程表" } else { "切片器" };
        return Ok(ObjectPlan {
            before,
            after: format!("为透视表「{}」添加{kind_label}「{title}」", current.name),
            preview_sheet: si,
            area: current.rect,
            guards: vec![AreaGuard::new(wb, si, current.rect, Access::Pivot)],
            action: Action::AddPivotSlicer {
                id: current.id,
                target_sheet: si,
                slicer,
            },
        });
    }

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
            preview_sheet: si,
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
    let mut dropped = String::new();
    let (r1, c1, r2, c2) = model.spec.source;
    if r1 > r2 || c1 > c2 || r2 >= MAX_ROWS || c2 >= MAX_COLS
        || model.anchor.0 >= MAX_ROWS || model.anchor.1 >= MAX_COLS
    {
        return Err("透视表的源区域或起点超出工作表边界".into());
    }
    model.ensure_ext_synced();
    model.spec.source = crate::pivot_ui::resolved_pivot_source(wb, source_idx, &model)?;
    let header_row = model.spec.source.0;
    let header_of = |col: u32| {
        sheetcore::style::format_cell_display(source, &wb.styles, wb.date_system, header_row, col)
    };
    if op == "update" {
        update_pivot_fields(wb, source, &mut model, args)?;
        if args.get("name").is_some_and(|v| !v.is_null()) {
            model.name = validate_pivot_name(wb, text(args, "name")?, Some(current.id))?;
        }
        apply_pivot_options(&mut model.options, &mut model.spec.layout, args)?;
        model.ensure_ext_synced();
        if model.spec.rows.is_empty()
            && model.spec.cols.is_empty()
            && model.spec.values.is_empty()
        {
            return Err("透视表至少需要保留一个行字段、列字段或值字段".into());
        }
        if ["row_columns", "col_columns", "filter_columns", "values"]
            .iter()
            .any(|key| args.get(*key).is_some_and(|v| !v.is_null()))
        {
            check_pivot_fields(&model.spec, &model.options, header_of)?;
        }
        if model.spec == current.spec
            && model.options == current.options
            && model.name == current.name
        {
            return Err("透视表配置与请求相同".into());
        }
        let lost: Vec<_> = dropped_filters(current, &model)
            .into_iter()
            .map(|col| format!("「{}」", header_of(col)))
            .collect();
        if !lost.is_empty() {
            dropped = format!("。移除筛选 {}", lost.join("、"));
        }
    }
    let computed = sheetcore::formula::with_date_system(wb.date_system, || {
        compute_table_with_styles(source, &wb.styles, &model)
    });
    let new_rect = crate::pivot_ui::pivot_output_rect(&model, &computed)?;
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
    let verb = if op == "update" { "更新" } else { "刷新" };
    let source_rev = source.cell_revision();
    let src_rect = model.spec.source;
    let preview_sample = sample_pivot(&computed);
    let action = if op == "update" {
        Action::UpdatePivot {
            id: current.id,
            rev: source_rev,
            source: src_rect,
            updated: Box::new(model),
            computed,
        }
    } else {
        Action::RefreshPivot {
            id: current.id,
            rev: source_rev,
            source: src_rect,
            computed,
        }
    };
    Ok(ObjectPlan {
        before,
        after: format!(
            "从 {}!{} {verb}至 {}{dropped}。结果预览 {preview_sample}{}",
            source.name,
            describe(src_rect),
            describe(new_rect),
            if linked.is_empty() {
                String::new()
            } else {
                format!("。同步图表 {}", linked.join("、"))
            }
        ),
        preview_sheet: si,
        area,
        guards,
        action,
    })
}

#[cfg(test)]
mod m4x17;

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
