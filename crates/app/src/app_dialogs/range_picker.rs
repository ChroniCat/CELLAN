//! Explicitly confirmed grid picks for dialog fields. The field owns its draft,
//! address formatting and validation. Picking never submits the parent command.

use crate::{cell_edit::GridSelection, sheet_edit_target::SheetEditTarget, ui_kit};
use eframe::egui;

#[derive(Clone)]
pub(crate) struct DialogRangePick {
    pub(crate) original: GridSelection,
    finish_after_drag: bool,
}

pub(crate) enum RangePickOutcome {
    Pending(DialogRangePick),
    Accepted {
        address: String,
        source: SheetEditTarget,
    },
    Cancelled,
    Invalidated,
}

impl DialogRangePick {
    pub(crate) fn new(original: GridSelection) -> Self {
        Self {
            original,
            finish_after_drag: false,
        }
    }

    pub(crate) fn action(
        &mut self,
        ctx: &egui::Context,
        title: &str,
        hint: &str,
        preview: Result<&str, &str>,
        grid_pressed: bool,
    ) -> ui_kit::RangePickAction {
        use ui_kit::RangePickAction;
        let action = ui_kit::range_pick_bar(ctx, title, hint, preview);
        let pending = std::mem::take(&mut self.finish_after_drag);
        if action == RangePickAction::Cancel || (!pending && action == RangePickAction::Wait) {
            return action;
        }
        // The bar runs before the grid. Wait for the final release point if
        // Enter arrives in the same frame as the end of a drag.
        if ctx.input(|i| {
            i.pointer.primary_down()
                || (i.pointer.primary_released() && (grid_pressed || i.pointer.primary_pressed()))
        }) {
            self.finish_after_drag = true;
            ctx.request_repaint();
            RangePickAction::Wait
        } else if preview.is_ok() {
            RangePickAction::Accept
        } else {
            RangePickAction::Wait
        }
    }
}

/// Keys are explicit because several dialogs contain identical labels, and a
/// sheet switch can rebuild the surrounding egui widgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PickField {
    ChartWizard,
    ChartSource,
    ChartName,
    ChartCategory,
    ChartValues,
    ChartBubble,
    ValidationList,
    CascadeSource,
    CascadeGroup,
    CascadeFirst,
    CascadeSecond,
    CascadeThird,
    CascadeHelper,
    AdvancedList,
    AdvancedCriteria,
    AdvancedCopy,
    Consolidate,
    SplitDestination,
    Forecast,
    SubtotalRange,
    SubtotalGroup,
    SubtotalColumns,
    FlashRange,
    FlashSource,
    FlashTarget,
    FlashHelper,
    GoalTarget,
    GoalInput,
    TableRow,
    TableColumn,
    ScenarioVariables,
    ScenarioResults,
    SolverTarget,
    SolverVariables,
    SolverConstraint,
    NameRefers,
    Hyperlink,
    RenameCell,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner {
    Wizard,
    Studio,
    Dv,
    Cascade,
    Advanced,
    Consolidate,
    Split,
    Forecast,
    Subtotal,
    Flash,
    Goal,
    Table,
    Scenario,
    Solver,
    Names,
    Hyperlink,
    Manage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Origin,      // relative address on the original sheet
    Separate,    // sheet selector and address stored separately
    Qualified,   // consolidation source
    Absolute,    // chart series and defined names
    Validation,  // absolute, with explicit sheet if different
    Link,        // internal hyperlink
    Coordinate,  // use the same coordinate on each selected sheet
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    Cell, Range, Series, SingleColumn, Column, Columns, Areas,
}

pub(crate) struct FieldPick {
    pub(crate) field: PickField,
    pub(crate) origin: SheetEditTarget,
    pub(crate) chart: Option<crate::chart_ui::ChartPickState>,
    pub(crate) step: PickStep,
}

pub(crate) enum PickStep {
    Selecting(DialogRangePick),
    // A rename can invalidate a qualified address without a coordinate change.
    Returning(Option<(String, SheetEditTarget, String)>),
}

impl PickField {
    pub(crate) fn spec(self) -> (Owner, Shape, Scope, &'static str) {
        use crate::i18n::pick as tr;
        use {Owner::*, Scope::*, Shape::*};
        match self {
            Self::ChartWizard => (Wizard, Range, Origin, tr("拾取图表数据区域", "Pick Chart Data")),
            Self::ChartSource => (Studio, Range, Absolute, tr("拾取源数据区域", "Pick Chart Source")),
            Self::ChartName => (Studio, Cell, Absolute, tr("拾取名称引用", "Pick Name Reference")),
            Self::ChartCategory => (Studio, Series, Absolute, tr("拾取分类引用", "Pick Category Reference")),
            Self::ChartValues => (Studio, Series, Absolute, tr("拾取数值引用", "Pick Values Reference")),
            Self::ChartBubble => (Studio, Series, Absolute, tr("拾取气泡大小", "Pick Bubble Sizes")),
            Self::ValidationList => (Dv, Range, Validation, tr("拾取序列来源", "Pick List Source")),
            Self::CascadeSource => (Cascade, Range, Separate, tr("拾取来源区域", "Pick Source Range")),
            Self::CascadeGroup => (Cascade, Range, Separate, tr("拾取三级分组区域", "Pick Level 3 Groups")),
            Self::CascadeFirst => (Cascade, SingleColumn, Separate, tr("拾取一级目标区域", "Pick Level 1 Target")),
            Self::CascadeSecond => (Cascade, SingleColumn, Separate, tr("拾取二级目标区域", "Pick Level 2 Target")),
            Self::CascadeThird => (Cascade, SingleColumn, Separate, tr("拾取三级目标区域", "Pick Level 3 Target")),
            Self::CascadeHelper => (Cascade, Cell, Separate, tr("拾取辅助区域起始格", "Pick Helper Start Cell")),
            Self::AdvancedList => (Advanced, Range, Origin, tr("拾取列表区域", "Pick List Range")),
            Self::AdvancedCriteria => (Advanced, Range, Origin, tr("拾取条件区域", "Pick Criteria Range")),
            Self::AdvancedCopy => (Advanced, Cell, Origin, tr("拾取复制起点", "Pick Copy Destination")),
            Self::Consolidate => (Consolidate, Range, Qualified, tr("拾取合并计算引用", "Pick Consolidation Range")),
            Self::SplitDestination => (Split, Cell, Origin, tr("拾取分列目标起点", "Pick Split Destination")),
            Self::Forecast => (Forecast, Range, Origin, tr("拾取预测数据区域", "Pick Forecast Data")),
            Self::SubtotalRange => (Subtotal, Range, Origin, tr("拾取分类汇总区域", "Pick Subtotal Range")),
            Self::SubtotalGroup => (Subtotal, Column, Origin, tr("拾取分组列", "Pick Group Column")),
            Self::SubtotalColumns => (Subtotal, Columns, Origin, tr("拾取汇总列", "Pick Subtotal Columns")),
            Self::FlashRange => (Flash, Range, Origin, tr("拾取填充区域", "Pick Fill Range")),
            Self::FlashSource => (Flash, Column, Origin, tr("拾取源列", "Pick Source Column")),
            Self::FlashTarget => (Flash, Column, Origin, tr("拾取目标列", "Pick Target Column")),
            Self::FlashHelper => (Flash, Column, Origin, tr("拾取辅助列", "Pick Helper Column")),
            Self::GoalTarget => (Goal, Cell, Origin, tr("拾取目标单元格", "Pick Target Cell")),
            Self::GoalInput => (Goal, Cell, Origin, tr("拾取可变单元格", "Pick Changing Cell")),
            Self::TableRow => (Table, Cell, Origin, tr("拾取行输入单元格", "Pick Row Input Cell")),
            Self::TableColumn => (Table, Cell, Origin, tr("拾取列输入单元格", "Pick Column Input Cell")),
            Self::ScenarioVariables => (Scenario, Range, Origin, tr("拾取可变单元格", "Pick Changing Cells")),
            Self::ScenarioResults => (Scenario, Areas, Origin, tr("拾取结果单元格", "Pick Result Cells")),
            Self::SolverTarget => (Solver, Cell, Origin, tr("拾取求解目标", "Pick Solver Objective")),
            Self::SolverVariables => (Solver, Areas, Origin, tr("拾取可变单元格", "Pick Variable Cells")),
            Self::SolverConstraint => (Solver, Cell, Origin, tr("拾取约束引用", "Pick Constraint Reference")),
            Self::NameRefers => (Names, Range, Absolute, tr("拾取名称引用", "Pick Name Reference")),
            Self::Hyperlink => (Hyperlink, Range, Link, tr("拾取工作簿内地址", "Pick Link Destination")),
            Self::RenameCell => (Manage, Cell, Coordinate, tr("拾取取名单元格", "Pick Worksheet Name Cell")),
        }
    }

    pub(crate) fn title(self) -> &'static str {
        self.spec().3
    }

    pub(crate) fn hint(self) -> &'static str {
        use crate::i18n::pick as tr;
        match self.spec() {
            (_, Shape::Areas, ..) => tr(
                "按住 Ctrl 可加选区域。Enter 确认，Esc 取消。",
                "Ctrl to add ranges. Enter to accept, Esc to cancel.",
            ),
            (_, Shape::Column | Shape::Columns, ..) => tr(
                "在原表拖选所需列。Enter 确认，Esc 取消。",
                "Select columns on the original sheet. Enter to accept, Esc to cancel.",
            ),
            (_, _, Scope::Origin, _) => tr(
                "在原工作表选择。Enter 确认，Esc 取消。",
                "Select on the original sheet. Enter to accept, Esc to cancel.",
            ),
            (_, _, Scope::Coordinate, _) => tr(
                "各表均使用此格地址。Enter 确认，Esc 取消。",
                "Use this cell on every selected sheet. Enter to accept, Esc to cancel.",
            ),
            (_, _, Scope::Separate, _) => tr(
                "同时更新工作表和地址。Enter 确认，Esc 取消。",
                "Sets the sheet and address. Enter to accept, Esc to cancel.",
            ),
            _ => tr(
                "可切换工作表。Enter 确认，Esc 取消。",
                "Switch sheets to select. Enter to accept, Esc to cancel.",
            ),
        }
    }

    /// Render only coordinates. Even a whole-sheet selection does not visit cells.
    pub(crate) fn format_rect(
        self, rect: crate::grid::CellRect, name: &str, same_sheet: bool,
    ) -> Result<String, &'static str> {
        use crate::i18n::pick as tr;
        use sheetcore::col_label;
        let (_, shape, scope, _) = self.spec();
        let (r1, c1, r2, c2) = rect;
        match shape {
            Shape::Cell if r1 != r2 || c1 != c2 =>
                return Err(tr("请选择单个单元格", "Select a single cell")),
            Shape::Column | Shape::SingleColumn if c1 != c2 =>
                return Err(tr("请选择一列", "Select a single column")),
            Shape::Column => return Ok(col_label(c1)),
            Shape::Columns => return Ok((c1..=c2).map(col_label).collect::<Vec<_>>().join(",")),
            Shape::Series if c1 != c2 && r1 != r2 =>
                return Err(tr("请选择一行或一列", "Select a single row or column")),
            _ => {}
        }
        if self == Self::ScenarioVariables && u64::from(c2-c1+1) * u64::from(r2-r1+1) > 32 {
            return Err(tr("最多选择 32 个可变单元格", "Select up to 32 changing cells"));
        }
        if self == Self::Consolidate && name.contains(['[', ']', '\n', '\r']) {
            return Err(tr("此表名无法用于合并计算", "Sheet name cannot be used for consolidation"));
        }
        let absolute = matches!(scope, Scope::Absolute | Scope::Validation);
        let prefix = match scope {
            Scope::Absolute | Scope::Qualified => Some(format!("'{}'", name.replace('\'', "''"))),
            Scope::Link => Some(crate::sheet_ref_name(name)),
            Scope::Validation if !same_sheet => Some(crate::sheet_ref_name(name)),
            _ => None,
        };
        let mut address = crate::pick_qualified_range_label(prefix.as_deref(), absolute, (r1, c1), (r2, c2));
        if self == Self::ChartSource && r1 == r2 && c1 == c2 {
            address.push(':');
            address.push_str(&crate::formula_edit::references::abs_cell_name(r1, c1));
        }
        if scope == Scope::Link {
            address.insert(0, '#');
        }
        Ok(address)
    }

    pub(crate) fn format_areas(self, rects: &[crate::grid::CellRect]) -> Result<String, &'static str> {
        use crate::i18n::pick as tr;
        let (limit, sep, message) = if self == Self::ScenarioResults {
            (32, " ", tr("结果单元格最多 32 格", "Select up to 32 result cells"))
        } else {
            (1024, ",", tr("可变单元格最多 1024 格", "Select up to 1,024 variable cells"))
        };
        // Count overlaps once. Stop on the first oversized rectangle before iterating it.
        let mut seen = std::collections::HashSet::new();
        let mut refs = Vec::new();
        for &(r1, c1, r2, c2) in rects {
            if u64::from(c2-c1+1) * u64::from(r2-r1+1) > limit as u64 {
                return Err(message);
            }
            let before = seen.len();
            for r in r1..=r2 {
                for c in c1..=c2 {
                    seen.insert((r,c));
                    if seen.len() > limit {
                        return Err(message);
                    }
                }
            }
            if seen.len() > before {
                refs.push(crate::pick_qualified_range_label(None, false, (r1, c1), (r2, c2)));
            }
        }
        Ok(refs.join(sep))
    }
}
