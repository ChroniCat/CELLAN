//! 现代化数据透视表 UI 引擎：
//! - 创建向导（自动探测数据源、新工作表或已有工作表、跨表拾取和推荐布局）
//! - 右侧可停靠「数据透视表字段」侧边栏（字段搜索、类型徽标、悬停统计画像、真实鼠标拖拽四宫格、实时刷新）
//! - 格内数据条（Sparkbar）、异常高亮、展开/折叠 `[+]/[-]`、格内 `▾` 筛选排序弹窗、源数据变动浮标提示
//! - 双击任意数据/小计/总计格下钻明细生成新表
//! - 现代卡片式多字段多列按钮切片器（即点即刷）
//! - 全流程可撤销/重做（不清空历史撤销栈）

#[path = "pivot_desktop.rs"]
mod desktop;
mod calc_dialogs;
mod chart_members;
mod fields;
mod filter_pages;
mod grid_filter;
pub(crate) use grid_filter::PivotFilterPopupState;
mod options_dialog;
mod output;
mod report_actions;
mod slicer_ui;
mod wps_interact;
#[cfg(test)]
mod refresh_tests;
#[cfg(test)]
mod background_tests;
#[cfg(test)]
mod accuracy_tests;
#[cfg(test)]
mod m5p1_format;
pub(crate) use calc_dialogs::{PivotCalcFieldDialog, PivotCalcItemDialog, PivotSolveOrderDialog};
pub(crate) use output::validate_output;
pub(crate) use slicer_ui::{
    PivotReportConnectionsDialog, PivotSlicerSettingsDialog, TimelineCacheEntry,
};
pub(crate) use wps_interact::{PivotGroupDialog, PivotMoreSortDialog};
use grid_filter::scope::DialogScope;
use fields::{
    ChipAct, apply_field_drop, draw_values_virtual_chip, draw_zone_chip, field_placement_menu,
    remove_col_everywhere, remove_from_zone,
};
use crate::{cell_name, theme, ui_kit, SheetApp};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::model::{Cell, Sheet, Value};
use sheetcore::pivot::{Agg, GroupBy};
use sheetcore::pivot::{member_caption, member_is_selected, member_matches};
#[cfg(test)]
use sheetcore::pivot_engine::compute_table;
use sheetcore::pivot_engine::{
    build_drill_down_sheet, compute_filter_pages_with_styles, compute_table_with_styles,
    detect_expanded_source_excluding,
    distinct_field_items_with_counts_and_date, distinct_field_items_with_styles_arc,
    next_pivot_id, pivot_item_matches_query, profile_source_fields,
    source_field_names, suggest_presets, write_table_styled, AxisFieldExt, ComputedPivot,
    DistinctFieldItem, DistinctFieldItemsSummary, FieldKind, FieldProfile, FieldSortMode,
    PivotFilterTarget, PivotGridMeta, PivotPreset, PivotRowKind, PivotSlicerSpec,
    PivotStyleTheme, PivotTableModel, ReportLayout, SubtotalMode, SubtotalPos, TopNFilter,
    TopNKind, TopNMode, ValueFieldExt, ValuesAxis, PIVOT_STYLE_GALLERY,
};
use sheetcore::pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::pivot_parse::parse_a1_range;
use sheetcore::pivot_source::SourceFormats;
use sheetcore::undo::{CellDelta, PivotUndoEdit};

/// A blocked expansion must become eligible when its destination changes, even if the
/// source lives on a different sheet and did not change during that interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutoRefreshStamp {
    source_rev: u64,
    formats: SourceFormats,
    destination: Option<(u64, u64, u64)>,
}

impl AutoRefreshStamp {
    pub(crate) fn capture(source_rev: u64, formats: SourceFormats, destination: Option<&Sheet>) -> Self {
        Self {
            source_rev,
            formats,
            destination: destination.map(|s| (s.identity, s.cell_revision(), s.merges_revision())),
        }
    }
}

fn format_union_cols_ref(sheet_name: &str, col_start: u32, col_end: u32, rows: &[u32]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let c1 = sheetcore::model::col_label(col_start.min(col_end));
    let c2 = sheetcore::model::col_label(col_start.max(col_end));
    let escaped = sheet_name.replace('\'', "''");
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for &r in rows {
        if let Some(last) = spans.last_mut()
            && r == last.1 + 1
        {
            last.1 = r;
        } else {
            spans.push((r, r));
        }
    }
    let parts: Vec<String> = spans
        .iter()
        .map(|&(a, b)| format!("'{escaped}'!${c1}${}:${c2}${}", a + 1, b + 1))
        .collect();
    if parts.len() == 1 {
        parts.into_iter().next().unwrap_or_default()
    } else {
        format!("({})", parts.join(","))
    }
}

fn format_union_col_ref(sheet_name: &str, col: u32, rows: &[u32]) -> String {
    format_union_cols_ref(sheet_name, col, col, rows)
}

/// The same report as far as a user can tell; refresh and save bookkeeping is left out.
fn same_pivot_settings(a: &PivotTableModel, b: &PivotTableModel) -> bool {
    a.id == b.id
        && a.name == b.name
        && a.source_sheet == b.source_sheet
        && a.source_name == b.source_name
        && a.target_sheet == b.target_sheet
        && a.anchor == b.anchor
        && a.rect == b.rect
        && a.spec == b.spec
        && a.options == b.options
}

/// The field a sort by value applies to when a cell without a field of its own is selected:
/// the level that the clicked row belongs to, or the columns on the grand total row.
fn value_sort_target(model: &PivotTableModel, rel_r: usize, rel_c: usize) -> Option<(bool, usize)> {
    let meta = &model.last_meta;
    let level = |paths: &[Option<Vec<String>>], at: usize, fields: usize| {
        paths.get(at).and_then(Option::as_ref).map(Vec::len).filter(|&n| n > 0)
            .unwrap_or(fields).min(fields).saturating_sub(1)
    };
    let (rows, cols) = (model.spec.rows.len(), model.spec.cols.len());
    let on_columns = || (cols > 0).then(|| (false, level(&meta.col_paths_by_grid_col, rel_c, cols)));
    let kind = meta.row_kinds.get(rel_r).copied();
    match kind {
        Some(PivotRowKind::GrandTotal) if cols > 0 => on_columns(),
        _ if rows == 0 => on_columns(),
        Some(PivotRowKind::Detail | PivotRowKind::CalcItem) => Some((true, level(&meta.row_paths_by_grid_row, rel_r, rows))),
        Some(PivotRowKind::Subtotal(d) | PivotRowKind::GroupHeader(d)) => Some((true, d.min(rows - 1))),
        _ => Some((true, 0)),
    }
}

fn pivot_source_matches(
    pivot_source: &str,
    mut external_names: impl Iterator<Item = impl AsRef<str>>,
    sheet_name: &str,
    pivot_name: &str,
) -> bool {
    let trimmed = pivot_source.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some((prefix, p)) = trimmed.rsplit_once('!') {
        if !p.eq_ignore_ascii_case(pivot_name) {
            return false;
        }
        let (book, sheet, quoted) = pivot_chart_location(prefix);
        // Renamed local files can retain the old [filename] in a PivotChart.
        // Reject external indices, paths and registered links, but keep such local
        // aliases. CELLAN and OOXML use [] and [0] for the current book.
        if !matches!(book, "" | "[]" | "[0]") {
            let Some(name) = book.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
                return false;
            };
            let name = name.replace("''", "'");
            if name.parse::<usize>().is_ok()
                || name.contains(['/', '\\', ':'])
                || external_names.any(|file| file.as_ref().eq_ignore_ascii_case(&name))
            {
                return false;
            }
        }
        let sheet_unesc = if quoted {
            sheet.replace("''", "'")
        } else {
            sheet.to_string()
        };
        sheet_unesc.is_empty() || sheet_unesc.eq_ignore_ascii_case(sheet_name)
    } else {
        trimmed.eq_ignore_ascii_case(pivot_name)
    }
}

fn f64_slice_eq_nan_aware(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(&x, &y)| (x.is_nan() && y.is_nan()) || x == y)
}

fn series_eq_nan_aware(a: &sheetcore::charts::Series, b: &sheetcore::charts::Series) -> bool {
    a.name == b.name
        && a.cats == b.cats
        && f64_slice_eq_nan_aware(&a.vals, &b.vals)
        && a.name_ref == b.name_ref
        && a.cat_ref == b.cat_ref
        && a.val_ref == b.val_ref
        && a.color == b.color
        && f64_slice_eq_nan_aware(&a.xv, &b.xv)
        && a.kind == b.kind
        && a.secondary == b.secondary
        && a.size_ref == b.size_ref
        && f64_slice_eq_nan_aware(&a.sizes, &b.sizes)
        && a.smooth == b.smooth
        && a.stepped == b.stepped
        && a.marker == b.marker
        && a.line_width == b.line_width
        && a.dash == b.dash
        && a.hidden == b.hidden
        && a.trendlines == b.trendlines
        && a.error_bars == b.error_bars
        && a.raw_custom_err_bars == b.raw_custom_err_bars
        && a.point_colors == b.point_colors
        && a.raw_dpts == b.raw_dpts
        && a.raw_dlbls == b.raw_dlbls
        && a.raw_dlbls_ext == b.raw_dlbls_ext
        && a.raw_ser_ext == b.raw_ser_ext
}

fn merge_pivot_chart_series_styles(
    existing: &[sheetcore::charts::Series],
    refreshed: Vec<sheetcore::charts::Series>,
    remap: Option<&chart_members::Remap>,
) -> Vec<sheetcore::charts::Series> {
    let mut out = Vec::with_capacity(refreshed.len());
    for (idx, mut s) in refreshed.into_iter().enumerate() {
        let matched = match remap {
            Some(map) => map.series.get(idx).copied().flatten(),
            None => {
                let mut hits = existing.iter().enumerate().filter(|(_, prev)|
                    !s.name.is_empty() && prev.name.eq_ignore_ascii_case(&s.name));
                hits.next().filter(|_| hits.next().is_none()).map(|(i, _)| i)
            }
        };
        if let Some(prev) = matched.and_then(|i| existing.get(i)) {
            s.color = prev.color;
            s.kind = prev.kind;
            s.secondary = prev.secondary;
            s.smooth = prev.smooth;
            s.stepped = prev.stepped;
            s.marker = prev.marker;
            s.line_width = prev.line_width;
            s.dash = prev.dash;
            s.hidden = prev.hidden;
            s.trendlines = prev.trendlines.clone();
            s.error_bars = prev.error_bars.clone();
            s.raw_custom_err_bars = prev.raw_custom_err_bars.clone();
            s.point_colors = prev.point_colors.clone();
            s.raw_dpts = prev.raw_dpts.clone();
            s.raw_dlbls = prev.raw_dlbls.clone();
            s.raw_dlbls_ext = prev.raw_dlbls_ext.clone();
            s.raw_ser_ext = prev.raw_ser_ext.clone();
        }
        out.push(s);
    }
    out
}

/// The chart wizard and the PivotChart command must both reject an
/// unsupported binding rather than silently using the ordinary table range.
pub(crate) fn pivot_chart_capacity(model: &PivotTableModel) -> Result<(), &'static str> {
    chart_members::Axes::new(&model.last_meta, model).map(|_| ())
}

pub(crate) fn pivot_chart(
    model: &PivotTableModel,
    sheet: &sheetcore::model::Sheet,
    styles: &sheetcore::style::StyleTable,
    date_system: sheetcore::model::DateSystem,
    kind: sheetcore::charts::ChartKind,
) -> Option<sheetcore::charts::Chart> {
    let meta = &model.last_meta;
    let header_rel = meta
        .row_kinds
        .iter()
        .rposition(|k| *k == PivotRowKind::Header)
        .or_else(|| {
            meta.row_kinds
                .iter()
                .position(|k| {
                    matches!(
                        k,
                        PivotRowKind::Detail
                            | PivotRowKind::CalcItem
                            | PivotRowKind::Subtotal(_)
                            | PivotRowKind::GroupHeader(_)
                            | PivotRowKind::GrandTotal
                    )
                })?
                .checked_sub(1)
        })?;
    let header_row = model.rect.0 + header_rel as u32;

    let chart_members::Axes {rows: data_rows, cols: data_cols} = chart_members::Axes::new(meta, model).ok()?;
    if data_rows.is_empty() || data_cols.is_empty() { return None; }
    let label_cols = (meta.row_label_cols as usize).max(1);

    let row_indices: Vec<u32> = data_rows.iter().map(|&(_, r)| r).collect();
    let fmt_cell = |r: u32, c: u32| -> String {
        sheetcore::style::format_cell_display(sheet, styles, date_system, r, c)
    };
    let cats: Vec<String> = data_rows
        .iter()
        .map(|&(rel_r, r)| {
            if label_cols > 1 {
                let row_path = meta
                    .row_paths_by_grid_row
                    .get(rel_r)
                    .and_then(|o| o.as_deref())
                    .unwrap_or(&[]);
                let mut parts: Vec<String> = Vec::with_capacity(label_cols);
                for off in 0..label_cols {
                    let cell_txt = fmt_cell(r, model.rect.1 + off as u32);
                    if !cell_txt.trim().is_empty() {
                        parts.push(cell_txt);
                    } else if let Some(key) = row_path.get(off) {
                        let cap = sheetcore::pivot::member_caption(key);
                        if !cap.trim().is_empty() {
                            parts.push(cap.into_owned());
                        }
                    }
                }
                parts.join(" ")
            } else {
                let label = fmt_cell(r, model.rect.1);
                let path = meta.row_paths_by_grid_row.get(rel_r).and_then(Option::as_deref).unwrap_or_default();
                if path.len() <= 1 { return label; }
                path[..path.len()-1].iter().map(|k| member_caption(k).into_owned())
                    .chain(std::iter::once(label)).collect::<Vec<_>>().join(" ")
            }
        })
        .collect();

    let sheet_escaped = sheet.name.replace('\'', "''");
    let cat_col_end = model.rect.1 + (label_cols.saturating_sub(1)) as u32;
    let cat_ref = format_union_cols_ref(&sheet.name, model.rect.1, cat_col_end, &row_indices);
    let parse_num = |v: &sheetcore::model::Value| -> Option<f64> {
        match v {
            sheetcore::model::Value::Number(n) => Some(*n),
            sheetcore::model::Value::Text(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
    };

    let measure_count = model.spec.values.len() + model.options.calc_fields.len();
    let mut series = Vec::with_capacity(data_cols.len());
    for (idx, &(rel_c, col)) in data_cols.iter().enumerate() {
        let hdr_text = fmt_cell(header_row, col);
        let name = if let Some(Some(col_path)) = meta.col_paths_by_grid_col.get(rel_c)
            && !col_path.is_empty()
        {
            let mut parts: Vec<String> = col_path
                .iter()
                .map(|p| sheetcore::pivot::member_caption(p).into_owned())
                .filter(|p| !p.trim().is_empty())
                .collect();
            let trimmed_hdr = hdr_text.trim();
            if !trimmed_hdr.is_empty() {
                if parts
                    .last()
                    .is_some_and(|last| last.eq_ignore_ascii_case(trimmed_hdr))
                {
                    if let Some(last) = parts.last_mut() {
                        *last = trimmed_hdr.to_string();
                    }
                } else if parts.len() == 1 && measure_count <= 1 {
                    parts[0] = trimmed_hdr.to_string();
                } else {
                    parts.push(trimmed_hdr.to_string());
                }
            }
            if parts.is_empty() {
                format!("系列{}", idx + 1)
            } else {
                parts.join(" ")
            }
        } else if !hdr_text.trim().is_empty() {
            hdr_text
        } else {
            format!("系列{}", idx + 1)
        };

        let mut vals = Vec::with_capacity(row_indices.len());
        let mut xv = Vec::new();
        for &r in &row_indices {
            let y = sheet.get(r, col).and_then(|v| parse_num(&v.value));
            if kind == sheetcore::charts::ChartKind::Scatter {
                let x = sheet.get(r, model.rect.1).and_then(|v| parse_num(&v.value));
                if let (Some(x), Some(y)) = (x, y) {
                    xv.push(x);
                    vals.push(y);
                }
            } else {
                vals.push(y.unwrap_or(f64::NAN));
            }
        }
        let col_lbl = sheetcore::model::col_label(col);
        series.push(sheetcore::charts::Series {
            name,
            cats: cats.clone(),
            vals,
            name_ref: format!("'{sheet_escaped}'!${col_lbl}${}", header_row + 1),
            cat_ref: cat_ref.clone(),
            val_ref: format_union_col_ref(&sheet.name, col, &row_indices),
            xv,
            ..sheetcore::charts::Series::default()
        });
    }

    let last_col = data_cols.last().map(|&(_, c)| c)?;
    let last_row = *row_indices.last()?;
    let src_ref = format!(
        "'{sheet_escaped}'!${}${}:${}${}",
        sheetcore::model::col_label(model.rect.1),
        header_row + 1,
        sheetcore::model::col_label(last_col),
        last_row + 1
    );
    Some(sheetcore::charts::Chart {
        kind,
        title: model.name.clone(),
        series,
        legend: true,
        source_range: src_ref,
        ..sheetcore::charts::Chart::default()
    })
}

fn format_pivot_chart_source(book: &str, sheet_name: &str, pivot_name: &str) -> String {
    let book_prefix = if book.is_empty() {
        "[]".to_owned()
    } else {
        format!("[{book}]")
    };
    let book_needs_quote = book.contains(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.'));
    if sheetcore::charts::needs_sheet_quotes(sheet_name) || book_needs_quote {
        let body = format!("{book_prefix}{sheet_name}").replace('\'', "''");
        format!("'{body}'!{pivot_name}")
    } else {
        format!("{book_prefix}{sheet_name}!{pivot_name}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PivotZone {
    Filter,
    Col,
    Row,
    Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PivotDragSource {
    FieldList(u32),
    Zone(PivotZone, usize),
    ValuesVirtual,
}

#[derive(Clone, Debug)]
pub(crate) struct PivotDragPayload {
    pub source: PivotDragSource,
    pub col: u32,
    pub label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PivotWizardPickTarget {
    Source,
    Dest,
}

#[derive(Clone, Debug)]
pub(crate) struct PivotCreateWizard {
    pub moving: Option<u64>,
    pub source_sheet_idx: usize,
    pub source_sheet_name: String,
    pub source_rect: (u32, u32, u32, u32),
    pub source_text: String,
    pub has_source: bool,
    pub dest_new_sheet: bool,
    pub dest_sheet_idx: usize,
    pub dest_cell_text: String,
    pub dest_cell_manual: bool,
    /// 推荐字段的实际来源；手工指定报表规格的调用者不依赖推荐。
    pub profile_basis: Option<(u64, u64, u64)>,
    pub profiles: Vec<FieldProfile>,
    pub presets: Vec<PivotPreset>,
    /// `None` = 空白透视表（手动拖字段）；`Some(i)` = 套用第 i 个智能推荐预设
    pub selected_preset: Option<usize>,
    pub auto_expand: bool,
    pub auto_refresh: bool,
    pub error_msg: Option<String>,
    pub pick_target: Option<PivotWizardPickTarget>,
    pub pick_time: f64,
    pub pick_saw_grid_press: bool,
    pub pick_last_sheet: usize,
    pub pick_last_sel: (u32, u32),
    pub pick_last_sel_end: (u32, u32),
    pub orig_sheet_idx: usize,
    pub orig_sel: (u32, u32),
    pub orig_sel_end: (u32, u32),
    pub custom_name: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) enum FieldSettingsPopup {
    Value {
        pivot_id: u64,
        val_idx: usize,
        name_draft: String,
        fmt_draft: String,
        field: ValueField,
        extra: ValueFieldExt,
    },
    Axis {
        pivot_id: u64,
        is_row: bool,
        field_idx: usize,
        field: AxisField,
        ext: AxisFieldExt,
        field_kind: FieldKind,
        bucket_step: String,
        top_n_count: String,
        search: String,
        selected: std::collections::HashSet<String>,
        distinct_items: Vec<DistinctFieldItem>,
        scope: DialogScope,
    },
    Filter {
        pivot_id: u64,
        filter_idx: usize,
        selected: std::collections::HashSet<String>,
        search: String,
        distinct_items: Vec<DistinctFieldItem>,
        scope: DialogScope,
    },
}

/// Only edits made by this command before computation belong to its history.
/// A shared slicer can change several reports. A plain refresh changes none yet.
#[derive(Default)]
struct PivotRefreshBefore {
    /// Whether the command recorded the reports before it edited them.
    captured: bool,
    // Set only when dispatched. A queued request still carries record_undo.
    undoable_definition: bool,
    /// The running command was asked to add a history step. Set only when dispatched.
    records: bool,
    changed: std::collections::HashMap<u64, PivotTableModel>,
}

impl PivotRefreshBefore {
    fn capture(before: Vec<PivotTableModel>, live: &[PivotTableModel]) -> Self {
        let current: std::collections::HashMap<_, _> = live.iter().map(|p| (p.id, p)).collect();
        let changed = before.into_iter()
            .filter(|p| current.get(&p.id).is_some_and(|&model| model != p))
            .map(|p| (p.id, p))
            .collect();
        Self { captured: true, undoable_definition: false, records: false, changed }
    }

    fn coalesce(&mut self, later: Self) {
        self.captured &= later.captured;
        for (id, model) in later.changed {
            self.changed.entry(id).or_insert(model);
        }
    }

    // An inserted sheet renumbers a report without relocating it. Moves are
    // blocked while a refresh is running. Match by report ID, not the old tab.
    fn previous(&mut self, live: &PivotTableModel) -> Option<PivotTableModel> {
        let mut old = self.changed.remove(&live.id)?;
        old.target_sheet = live.target_sheet;
        Some(old)
    }

    // Build the transaction in current order, including new reports and excluding deleted ones.
    fn materialize(mut self, live: &[PivotTableModel]) -> Vec<PivotTableModel> {
        live.iter()
            .map(|p| self.previous(p).unwrap_or_else(|| p.clone()))
            .collect()
    }
}

enum PreparedPivotDiff {
    Full {
        deltas: Vec<CellDelta>,
        col_widths: Vec<(u32, Option<f32>, Option<f32>)>,
    },
    CoordsOnly(Vec<(usize, u32, u32)>),
}

// Every computation depends on the same inputs, including a capacity rejection.
// Reading a name can expand the source, so keep the original definition separately.
struct PivotSourceGuard {
    source_cells: sheetcore::store::CellVersion,
    source_styles: sheetcore::store::CellStyles,
    source_row_styles: sheetcore::layout::AxisStyles,
    source_col_styles: sheetcore::layout::AxisStyles,
    source_name: Option<String>,
    source_rect_before: Region,
    date_system: sheetcore::model::DateSystem,
    styles_before: sheetcore::style::StyleTable,
}

impl PivotSourceGuard {
    fn capture(
        sheet: &Sheet,
        model: &PivotTableModel,
        date_system: sheetcore::model::DateSystem,
        styles: &sheetcore::style::StyleTable,
    ) -> Self {
        Self {
            source_cells: sheet.cell_version().clone(),
            source_styles: sheet.styles.clone(),
            source_row_styles: sheet.row_styles.clone(),
            source_col_styles: sheet.col_styles.clone(),
            source_name: model.source_name.clone(),
            source_rect_before: model.spec.source,
            date_system,
            styles_before: styles.clone(),
        }
    }

    fn matches(&self, wb: &sheetcore::model::Workbook, sh: &Sheet, p: &PivotTableModel, rect: Region) -> bool {
        // Dates and grouping read the source's formats too. Appending a new style
        // does not reinterpret formats in the existing prefix.
        let (r1, c1, r2, c2) = rect;
        p.source_name == self.source_name
            && p.spec.source == self.source_rect_before
            && sh.cell_version() == &self.source_cells
            && sh.same_explicit_styles_in(&self.source_styles, rect)
            && sh.row_styles.equal_in_range(&self.source_row_styles, r1, r2)
            && sh.col_styles.equal_in_range(&self.source_col_styles, c1, c2)
            && wb.date_system == self.date_system
            && self.styles_before.is_unchanged_in(&wb.styles)
    }
}

struct BgPreparedWriteback {
    target_sheet: usize,
    target_before: sheetcore::pivot_engine::PivotWritebackBase,
    styles_before: sheetcore::style::StyleTable,
    old_rect: Region,
    need_full_deltas: bool,
    target_after: Sheet,
    styles_after: sheetcore::style::StyleTable,
    new_rect: Region,
    full_r: Region,
    overrides: std::collections::BTreeMap<
        sheetcore::pivot_engine::PivotStyleKey,
        sheetcore::style::CellStyle,
    >,
    diff: PreparedPivotDiff,
}

#[cfg(test)]
thread_local! {
    static BG_PIVOT_PREPARED_ADOPTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static UI_PIVOT_FULL_DELTAS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static UI_PIVOT_COORD_DIFFS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) struct BgModelPivotDone {
    source: PivotSourceGuard,
    pub doc_uid: u64,
    pub coord_epoch: u64,
    pub source_id: u64,
    pub target_id: u64,
    pub pivot_id: u64,
    pub source_rev: u64,
    pub source_rect: (u32, u32, u32, u32),
    pub computed: ComputedPivot,
    pub label: String,
    pub record_undo: bool,
    top_undo_id: Option<u64>,
    doc_rev_len: usize,
    prepared: Option<BgPreparedWriteback>,
}

/// How long an undo may hold up the window for a refresh that is about to finish.
const UNDO_WAIT: std::time::Duration = std::time::Duration::from_millis(30);

// A pending manual change has no history ID yet. Only its own receipt
// can supply one, and a later manual change can invalidate the request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DefinitionUndo {
    Pending(u64),
    Recorded(u64),
    Superseded,
}

/// An undo or redo asked for while a refresh was running, see [`SheetApp::undo_waits_for_pivot`].
pub(crate) struct WaitingUndo {
    redo: bool,
    /// Several steps picked from the history list.
    steps: Option<usize>,
    /// Edits numbered from here on were made after the request.
    asked_at: u64,
    /// Steps the awaited refreshes have added since.
    refreshes: Vec<u64>,
    // Only unqualified Undo can refer to a still-uncommitted report change.
    // Release it only on a real history entry for that report.
    definition: Option<DefinitionUndo>,
    /// The request is aimed at the step an awaited refresh was asked to add. When none of
    /// them adds one (rejected, unchanged, superseded), older edits are not a substitute.
    awaits_step: bool,
    /// A save was already waiting for the refresh, so it comes first.
    after_save: bool,
}

/// Only the worker and its dependent commands travel with the document.
/// Dialogs, drag state and other foreground UI always stay in the window.
pub(crate) struct ParkedPivotRefresh {
    running: Option<std::sync::mpsc::Receiver<BgModelPivotDone>>,
    queue: std::collections::VecDeque<QueuedPivotRefresh>,
    // Keep the old definitions on the owner thread even if a worker exits without a result.
    running_before: Option<(u64, PivotRefreshBefore)>,
    slicer_batches: Vec<SlicerRefreshBatch>,
    save: Option<(u64, bool, Option<crate::document_sign_ui::SignatureChoice>)>,
}

impl ParkedPivotRefresh {
    pub(crate) fn has_pending_save(&self) -> bool {
        self.save.is_some()
    }
}

// A report connection updates one target per existing pivot transaction.
// Leave later definitions out of the live workbook until that target's turn.
struct SlicerRefreshBatch {
    current: u64,
    label: &'static str,
    record_undo: bool,
    total: usize,
    completed: usize,
    remaining: std::collections::VecDeque<(PivotTableModel, PivotTableModel)>,
}

struct QueuedPivotRefresh {
    document: u64,
    id: u64,
    label: String,
    record_undo: bool,
    before: PivotRefreshBefore,
}

struct DeferredFieldLayout {
    base: PivotTableModel,
    edited: PivotTableModel,
}

/// The field list owns the report layout. Moving the floating control or
/// changing its click mode must neither invalidate nor be undone by that draft.
/// Keep comparing identities, connections, filters and timeline selections.
fn sync_slicer_presentation(model: &mut PivotTableModel, live: &PivotTableModel) {
    for (dst, src) in model.options.slicers.iter_mut().zip(&live.options.slicers) {
        if dst.id == src.id {
            dst.pos = src.pos;
            dst.width = src.width;
            dst.height = src.height;
            dst.multi_select = src.multi_select;
        }
    }
}

pub(crate) struct BgDrillDownDone {
    model: PivotTableModel,
    source: PivotSourceGuard,
    pub doc_uid: u64,
    pub doc_gen: u64,
    pub coord_epoch: u64,
    pub source_id: u64,
    pub source_rev: u64,
    pub styles_len_before: usize,
    pub ins_idx: usize,
    pub prev_focus: (usize, u32, u32),
    pub sh_name: String,
    pub detail_sh: Sheet,
    pub data_rows: usize,
    pub styles: sheetcore::style::StyleTable,
}

#[derive(Clone, Debug)]
pub(crate) struct PivotChangeSourceDialog {
    pub pivot_id: u64,
    pub source_sheet_idx: usize,
    pub source_text: String,
    pub auto_expand: bool,
    pub error_msg: Option<String>,
    pub picking: bool,
    pub pick_time: f64,
    pub pick_saw_grid_press: bool,
    pub pick_last_sheet: usize,
    pub pick_last_sel: (u32, u32),
    pub pick_last_sel_end: (u32, u32),
    pub orig_sheet_idx: usize,
    pub orig_sel: (u32, u32),
    pub orig_sel_end: (u32, u32),
    pub return_to_options: Option<PivotOptionsDraft>,
    /// 缓存「更改数据源」弹窗的自动扩展探测，避免每帧对源表跑 5 万行扫描。
    pub expand_probe_cache: Option<(u64, u64, (u32, u32, u32, u32), u64, bool)>,
}

#[derive(Clone, Debug)]
pub(crate) struct PivotOptionsDraft {
    pub pivot_id: u64,
    pub tab: usize,
    pub model: PivotTableModel,
    pub source_sheet_idx: usize,
    pub err_enabled: bool,
    pub err_txt: String,
    pub error_msg: Option<String>,
}

#[inline]
fn f64_cache_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0_f64.to_bits()
    } else if v.is_nan() {
        f64::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

/// 零分配可哈希的 `GroupBy` 缓存键，替代每帧 `format!("{group:?}")`
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum GroupByCacheKey {
    None,
    Year,
    Quarter,
    Month,
    Week,
    Day,
    Hours,
    Minutes,
    Seconds,
    DayInterval {
        start_bits: u64,
        end_bits: u64,
        step_days: u32,
        auto_start: bool,
        auto_end: bool,
    },
    Bucket(u64),
    MonthOfYear,
    QuarterOfYear,
    BoundedBucket {
        start_bits: u64,
        end_bits: u64,
        step_bits: u64,
        auto_start: bool,
        auto_end: bool,
    },
    Manual(std::sync::Arc<std::collections::BTreeMap<String, String>>),
    DateBounds { part: Box<GroupByCacheKey>, start_bits: Option<u64>, end_bits: Option<u64> },
}

impl GroupByCacheKey {
    pub(crate) fn from_group(group: &GroupBy) -> Self {
        match group {
            GroupBy::None => Self::None,
            GroupBy::Year => Self::Year,
            GroupBy::Quarter => Self::Quarter,
            GroupBy::Month => Self::Month,
            GroupBy::Week => Self::Week,
            GroupBy::Day => Self::Day,
            GroupBy::Hours => Self::Hours,
            GroupBy::Minutes => Self::Minutes,
            GroupBy::Seconds => Self::Seconds,
            GroupBy::DayInterval {
                start,
                end,
                step_days,
                auto_start,
                auto_end,
            } => Self::DayInterval {
                start_bits: f64_cache_bits(*start),
                end_bits: f64_cache_bits(*end),
                step_days: *step_days,
                auto_start: *auto_start,
                auto_end: *auto_end,
            },
            GroupBy::Bucket(w) => Self::Bucket(f64_cache_bits(*w)),
            GroupBy::MonthOfYear => Self::MonthOfYear,
            GroupBy::QuarterOfYear => Self::QuarterOfYear,
            GroupBy::BoundedBucket {
                start,
                end,
                step,
                auto_start,
                auto_end,
            } => Self::BoundedBucket {
                start_bits: f64_cache_bits(*start),
                end_bits: f64_cache_bits(*end),
                step_bits: f64_cache_bits(*step),
                auto_start: *auto_start,
                auto_end: *auto_end,
            },
            GroupBy::Manual(map) => Self::Manual(std::sync::Arc::clone(map)),
            GroupBy::DateBounds { part, start, end } => Self::DateBounds {
                part: Box::new(Self::from_group(part)),
                start_bits: start.map(f64_cache_bits),
                end_bits: end.map(f64_cache_bits),
            },
        }
    }
}

/// 去重字段项缓存键 `(doc_uid, sheet_id, source, col, group)`。
/// 修订号与样式版本存放在条目值内，源表变更时就地覆写而非堆积过期副本。
pub(crate) type DistinctItemsCacheKey = (
    u64,
    u64,
    (u32, u32, u32, u32),
    u32,
    GroupByCacheKey,
);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DistinctItemsRev {
    pub(crate) cell_rev: u64,
    pub(crate) style_rev: u64,
    pub(crate) styles_len: usize,
    pub(crate) is_1904: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct DistinctItemsCacheEntry {
    pub(crate) rev: DistinctItemsRev,
    pub(crate) items: std::sync::Arc<[DistinctFieldItem]>,
    pub(crate) summary: Option<std::sync::Arc<DistinctFieldItemsSummary>>,
    pub(crate) summary_count_max_rows: usize,
    pub(crate) approx_bytes: usize,
    pub(crate) last_used: u64,
}

// A visible slicer owns a live result even if its field cannot fit in the LRU.
// It is released on the first draw without that slicer, or on document change.
#[derive(Default)]
struct SlicerDisplay {
    seen: bool,
    result: Option<(DistinctItemsRev, std::sync::Arc<[DistinctFieldItem]>)>,
}

pub(crate) struct SlicerDistinctItems {
    pub(crate) items: std::sync::Arc<[DistinctFieldItem]>,
    pub(crate) loading: bool,
    pub(crate) stale: bool,
}

pub(crate) struct BgDistinctItemsDone {
    epoch: u64,
    key: DistinctItemsCacheKey,
    rev: DistinctItemsRev,
    items: std::sync::Arc<[DistinctFieldItem]>,
    approx_bytes: usize,
}

pub(crate) const DISTINCT_ITEMS_CACHE_MAX_ENTRIES: usize = 64;
pub(crate) const DISTINCT_ITEMS_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const BG_DISTINCT_SCAN_MIN_ROWS: u32 = 8_000;

fn remove_bg_distinct_latest_if_match(
    latest: &std::sync::Mutex<
        std::collections::HashMap<DistinctItemsCacheKey, (u64, DistinctItemsRev)>,
    >,
    key: &DistinctItemsCacheKey,
    epoch: u64,
    rev: DistinctItemsRev,
) {
    if let Ok(mut guard) = latest.lock()
        && guard.get(key) == Some(&(epoch, rev))
    {
        guard.remove(key);
    }
}

fn approx_distinct_items_bytes(items: &[DistinctFieldItem]) -> usize {
    let mut bytes = std::mem::size_of_val(items).saturating_add(64);
    for it in items {
        bytes = bytes
            .saturating_add(it.key.capacity())
            .saturating_add(it.label.capacity());
    }
    bytes
}

fn approx_distinct_entry_bytes(
    items: &[DistinctFieldItem],
    summary: Option<&DistinctFieldItemsSummary>,
) -> usize {
    let mut bytes = approx_distinct_items_bytes(items)
        .saturating_add(std::mem::size_of::<DistinctItemsCacheEntry>())
        .saturating_add(std::mem::size_of::<DistinctItemsCacheKey>());
    if let Some(s) = summary {
        // `s.items` 与 `entry.items` 共享同一 Arc，不再重复计费；只计入 `item_counts` 与结构开销。
        bytes = bytes
            .saturating_add(std::mem::size_of::<DistinctFieldItemsSummary>())
            .saturating_add(
                s.item_counts.capacity().saturating_mul(
                    std::mem::size_of::<String>() + std::mem::size_of::<u32>() + 8,
                ),
            );
        for k in s.item_counts.keys() {
            bytes = bytes.saturating_add(k.capacity());
        }
    }
    bytes
}

#[derive(Default)]
pub(crate) struct PivotUiState {
    desktop: desktop::DesktopState,
    pub sidebar_pinned: bool,
    pub sidebar_dismissed_id: Option<u64>,
    /// WPS 字段面板 5 种布局：0=上下堆叠, 1=左右并排, 2=仅字段, 3=仅区域2×2, 4=仅区域1×4
    pub sidebar_layout: u8,
    pub active_pivot_id: Option<u64>,
    pub create_wizard: Option<PivotCreateWizard>,
    pub change_source: Option<PivotChangeSourceDialog>,
    pub field_search: String,
    pub drag: Option<PivotDragPayload>,
    /// 侧栏字段列号、芯片槽位只在拖起时的报表上有意义。
    drag_owner: Option<u64>,
    pub field_settings: Option<FieldSettingsPopup>,
    pub val_fmt_picker_open: bool,
    pub val_fmt_cur_search: String,
    deferred_field_layouts: std::collections::HashMap<u64, DeferredFieldLayout>,
    pub grid_filter: Option<PivotFilterPopupState>,
    pub options_pivot_id: Option<u64>,
    pub options_draft: Option<PivotOptionsDraft>,
    pub group_dialog: Option<PivotGroupDialog>,
    pub more_sort: Option<PivotMoreSortDialog>,
    pub calc_field_dialog: Option<PivotCalcFieldDialog>,
    pub calc_item_dialog: Option<PivotCalcItemDialog>,
    pub solve_order_dialog: Option<PivotSolveOrderDialog>,
    pub slicer_settings_dialog: Option<PivotSlicerSettingsDialog>,
    pub report_connections_dialog: Option<PivotReportConnectionsDialog>,
    filter_pages: Option<filter_pages::FilterPagesDialog>,
    pub new_calc_field_name: String,
    pub new_calc_field_formula: String,
    pub new_calc_item_name: String,
    pub new_calc_item_expr: String,
    pub source_range_edit: String,
    pub slicer_picker_pivot_id: Option<u64>,
    pub slicer_picker_checked: Vec<u32>,
    pub timeline_picker: bool,
    /// 最近一帧网格坐标系 `(gx(0), gy(0), scale, grid_vis)`，供切片器/日程表绑定网格滚动与缩放
    pub last_grid_origin: Option<(f32, f32, f32, Rect)>,
    /// 隐藏数据透视图上的交互式字段筛选按钮
    pub hide_chart_field_buttons: bool,
    pub profiles_cache: Option<(u64, u64, (u64, SourceFormats), Region, Vec<FieldProfile>)>,
    /// 去重字段项缓存（`Arc` 共享、就地按修订号覆写并受总字节与条目上限 LRU 约束）
    pub distinct_items_cache: std::collections::HashMap<
        DistinctItemsCacheKey,
        DistinctItemsCacheEntry,
    >,
    pub(crate) distinct_items_cache_bytes: usize,
    slicer_displays: std::collections::HashMap<DistinctItemsCacheKey, SlicerDisplay>,
    distinct_items_cache_clock: u64,
    distinct_items_cache_epoch: u64,
    bg_distinct_tx: Option<std::sync::mpsc::Sender<BgDistinctItemsDone>>,
    bg_distinct_rx: Option<std::sync::mpsc::Receiver<BgDistinctItemsDone>>,
    bg_distinct_in_flight: std::collections::HashMap<DistinctItemsCacheKey, DistinctItemsRev>,
    bg_distinct_latest: Option<
        std::sync::Arc<
            std::sync::Mutex<
                std::collections::HashMap<DistinctItemsCacheKey, (u64, DistinctItemsRev)>,
            >,
        >,
    >,
    /// 最近一帧现代切片器实际虚拟化渲染的按钮行数（用于回归校验）
    pub(crate) last_slicer_rendered_rows: usize,
    /// 日程表切片器分桶缓存：`(pivot_id, slicer_id) -> TimelineCacheEntry`（保活 `items` `Arc` 防 ABA）
    pub(crate) timeline_cache: std::collections::HashMap<(u64, u64), TimelineCacheEntry>,
    /// 累计实际调用 `build_timeline_buckets` 的次数（用于缓存命中回归校验）
    pub(crate) timeline_bucket_builds: usize,
    /// 最近一帧日程表切片器实际虚拟化渲染的横向瓦片数量（用于虚拟化回归校验）
    pub(crate) last_timeline_rendered_tiles: usize,
    /// 本帧表内透视表交互覆盖层（[+]/[-]、▾、刷新浮标）命中矩形，用于阻止网格点击穿透与公式取引用
    pub overlay_hit_rects: Vec<Rect>,
    /// 记录网格筛选弹窗因点击外部关闭时的帧号，防止同一点击松手时立即重新打开
    pub grid_filter_closed_pass: u64,
    /// 时间线滑块拖动草稿：(pivot_id, slicer_id) -> (lo, hi)
    pub timeline_drag_draft: std::collections::HashMap<(u64, u64), (usize, usize)>,
    /// 仅在界面保存切片器几何草稿。松手后从当时的报表生成单步历史。
    pub(crate) slicer_drag_before: Option<slicer_ui::SlicerDrag>,
    pub bg_rx: Option<std::sync::mpsc::Receiver<BgModelPivotDone>>,
    ready_bg_writeback: Option<BgPreparedWriteback>,
    /// Set for the next `commit_computed_pivot` when its command recorded the reports first.
    before_captured: bool,
    bg_filter_pages_rx: Option<std::sync::mpsc::Receiver<filter_pages::BgFilterPagesDone>>,
    ready_bg_filter_pages: Option<filter_pages::ReadyBgFilterPages>,
    bg_drill_rx: Option<std::sync::mpsc::Receiver<BgDrillDownDone>>,
    ready_bg_drill: Option<BgDrillDownDone>,
    pub(crate) slicer_keep_cache: std::collections::HashMap<(u64, u64), std::sync::Arc<slicer_ui::CachedSlicerKeep>>,
    queued_refreshes: std::collections::VecDeque<QueuedPivotRefresh>,
    // Keep the old definitions on the owner thread even if a worker exits without a result.
    running_before: Option<(u64, PivotRefreshBefore)>,
    slicer_batches: Vec<SlicerRefreshBatch>,
    pub(super) save_after_refresh: Option<(u64, bool, Option<crate::document_sign_ui::SignatureChoice>)>,
    pub last_auto_check_rev: std::collections::HashMap<u64, AutoRefreshStamp>,
    /// 源表扩展行探测缓存：pivot_id -> (src_sheet_identity, src_cell_rev, source_rect, excluded_fp, extra_rows)
    source_expand_cache: std::collections::HashMap<u64, (u64, u64, (u32, u32, u32, u32), u64, u32)>,
    /// 修改透视表规格前捕获的 `wb.pivots` 快照，保证 `Ctrl+Z` 精确还原所有选项/字段改动
    pub pending_undo_pivots_before: Option<Vec<PivotTableModel>>,
}

impl PivotUiState {
    fn pending_definitions(&self, owner: u64) -> impl Iterator<Item = &PivotRefreshBefore> {
        self.running_before.iter().map(|(_, old)| old)
            .chain(self.queued_refreshes.iter().filter(move |q| q.document == owner).map(|q| &q.before))
    }

    pub(crate) fn clear_desktop_dismissed_if(&mut self, key: &(u64, String)) {
        if self.desktop.dismissed_table.as_ref() == Some(key) {
            self.desktop.dismissed_table = None;
        }
    }

    pub(crate) fn dismiss_desktop_table(&mut self, fallback: Option<(u64, String)>) {
        if let Some(key) = self.desktop.table.clone().or(fallback) {
            self.desktop.dismissed_table = Some(key);
        }
    }

    pub(crate) fn clear_distinct_items_cache(&mut self) {
        if !self.distinct_items_cache.is_empty() {
            let old = std::mem::take(&mut self.distinct_items_cache);
            if self.distinct_items_cache_bytes >= 256 * 1024 {
                crate::recalc_sched::dispose_large_value(old);
            }
        }
        if !self.slicer_displays.is_empty() {
            crate::recalc_sched::dispose_large_value(std::mem::take(&mut self.slicer_displays));
        }
        self.distinct_items_cache_bytes = 0;
        self.distinct_items_cache_epoch = self.distinct_items_cache_epoch.wrapping_add(1);
        self.bg_distinct_in_flight.clear();
        if let Some(latest) = &self.bg_distinct_latest
            && let Ok(mut guard) = latest.lock()
        {
            guard.clear();
        }
        self.bg_distinct_tx = None;
        if let Some(rx) = self.bg_distinct_rx.take() {
            crate::recalc_sched::dispose_large_value(rx);
        }
    }

    pub(crate) fn finish_slicer_displays(&mut self) {
        self.slicer_displays.retain(|_, display| {
            let visible = std::mem::take(&mut display.seen);
            if !visible && let Some((_, old)) = display.result.take() {
                crate::recalc_sched::dispose_large_value(old);
            }
            visible
        });
    }

    fn touch_distinct_items_clock(&mut self) -> u64 {
        self.distinct_items_cache_clock = self.distinct_items_cache_clock.wrapping_add(1);
        self.distinct_items_cache_clock
    }

    pub(crate) fn insert_distinct_items_entry(
        &mut self,
        key: DistinctItemsCacheKey,
        entry: DistinctItemsCacheEntry,
    ) {
        self.insert_distinct_items_entry_with_caps(
            key,
            entry,
            DISTINCT_ITEMS_CACHE_MAX_ENTRIES,
            DISTINCT_ITEMS_CACHE_MAX_BYTES,
        );
    }

    pub(crate) fn insert_distinct_items_entry_with_caps(
        &mut self,
        key: DistinctItemsCacheKey,
        mut entry: DistinctItemsCacheEntry,
        max_entries: usize,
        max_bytes: usize,
    ) {
        if let Some(old) = self.distinct_items_cache.remove(&key) {
            self.distinct_items_cache_bytes = self
                .distinct_items_cache_bytes
                .saturating_sub(old.approx_bytes);
            if old.approx_bytes >= 256 * 1024 {
                crate::recalc_sched::dispose_large_value(old);
            }
        }
        if max_entries == 0 || max_bytes == 0 || entry.approx_bytes > max_bytes {
            return;
        }
        while !self.distinct_items_cache.is_empty()
            && (self.distinct_items_cache.len() >= max_entries
                || self
                    .distinct_items_cache_bytes
                    .saturating_add(entry.approx_bytes)
                    > max_bytes)
        {
            let Some(victim_key) = self
                .distinct_items_cache
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(evicted) = self.distinct_items_cache.remove(&victim_key) {
                self.distinct_items_cache_bytes = self
                    .distinct_items_cache_bytes
                    .saturating_sub(evicted.approx_bytes);
                if evicted.approx_bytes >= 256 * 1024 {
                    crate::recalc_sched::dispose_large_value(evicted);
                }
            }
        }
        entry.last_used = self.touch_distinct_items_clock();
        self.distinct_items_cache_bytes = self
            .distinct_items_cache_bytes
            .saturating_add(entry.approx_bytes);
        self.distinct_items_cache.insert(key, entry);
    }

    /// 切换工作簿标签页或打开新文档时清理所有跨文档临时透视表弹窗、草稿与缓存。
    pub(crate) fn clear_transient_on_doc_switch(&mut self) {
        self.desktop.reset_on_doc_switch();
        self.sidebar_pinned = false;
        self.sidebar_dismissed_id = None;
        self.active_pivot_id = None;
        self.create_wizard = None;
        self.change_source = None;
        self.field_search.clear();
        self.drag = None;
        self.field_settings = None;
        self.val_fmt_picker_open = false;
        self.val_fmt_cur_search.clear();
        self.deferred_field_layouts.clear();
        self.grid_filter = None;
        self.options_pivot_id = None;
        self.options_draft = None;
        self.group_dialog = None;
        self.more_sort = None;
        self.calc_field_dialog = None;
        self.calc_item_dialog = None;
        self.solve_order_dialog = None;
        self.slicer_settings_dialog = None;
        self.report_connections_dialog = None;
        self.filter_pages = None;
        self.slicer_picker_pivot_id = None;
        self.slicer_picker_checked.clear();
        self.last_grid_origin = None;
        self.profiles_cache = None;
        self.source_expand_cache.clear();
        self.clear_distinct_items_cache();
        self.timeline_cache.clear();
        self.slicer_keep_cache.clear();
        if let Some(wb_prep) = self.ready_bg_writeback.take() {
            crate::recalc_sched::dispose_large_value(wb_prep);
        }
        if let Some(rx) = self.bg_filter_pages_rx.take() {
            crate::recalc_sched::dispose_large_value(rx);
        }
        self.ready_bg_filter_pages = None;
        if let Some(rx) = self.bg_drill_rx.take() {
            crate::recalc_sched::dispose_large_value(rx);
        }
        self.ready_bg_drill = None;
        self.overlay_hit_rects.clear();
        self.timeline_drag_draft.clear();
        self.slicer_drag_before = None;
        self.pending_undo_pivots_before = None;
    }
}

const NUMBER_FORMAT_PRESETS: &[(&str, &str)] = &[
    ("自动（推荐）", ""),
    ("整数千分位 (1,234)", "#,##0"),
    ("两位小数 (1,234.56)", "#,##0.00"),
    ("人民币 (¥1,234.56)", "¥#,##0.00"),
    ("美元 ($1,234.56)", "$#,##0.00"),
    ("欧元 (€1,234.56)", "€#,##0.00"),
    ("英镑 (£1,234.56)", "[$£-809]#,##0.00"),
    ("港币 (HK$1,234.56)", "[$HK$-C04]#,##0.00"),
    ("日元 (¥1,235)", "[$¥-411]#,##0"),
    ("新台币 (NT$1,234.56)", "[$NT$-404]#,##0.00"),
    ("新加坡元 (S$1,234.56)", "[$S$-4809]#,##0.00"),
    ("瑞士法郎 (CHF 1,234.56)", "[$CHF-807] #,##0.00"),
    ("韩元 (₩1,235)", "[$₩-412]#,##0"),
    ("百分比 (12.3%)", "0.0%"),
    ("两位百分比 (12.34%)", "0.00%"),
    // 末尾逗号除以千，再把个位前的点当字面量，Excel 与 WPS 都按万元显示。
    ("万元显示", "0\\.0,\"万\""),
];

impl SheetApp {
    /// 在修改 `self.wb.pivots` 之前记录快照，确保随后的 `recompute_pivot_by_id` 撤销能准确恢复旧配置。
    pub(crate) fn capture_pivot_undo_before(&mut self) {
        if self.pivot_ui.pending_undo_pivots_before.is_none() {
            self.pivot_ui.pending_undo_pivots_before = Some(self.wb.pivots.clone());
        }
    }

    /// 返回当前选中格所在的透视表在 `wb.pivots` 中的下标。
    pub(crate) fn pivot_at_sel(&self) -> Option<usize> {
        self.wb
            .pivots
            .iter()
            .position(|p| p.contains_cell(self.sheet_idx, self.sel.0, self.sel.1))
    }

    /// Chart selection leaves the grid cursor in place. Resolve the actual binding
    /// before consulting either that cursor or a previously pinned field list.
    fn pivot_at_focus(&self) -> Option<usize> {
        if self.interaction.selected_chart().is_some() {
            let source = &self.chart_at_sel()?.pivot_source;
            return self.find_pivot_for_chart_source(source);
        }
        self.pivot_at_sel()
    }

    pub(crate) fn active_pivot_index(&self) -> Option<usize> {
        let focused = self.pivot_at_focus();
        if focused.is_some() || self.interaction.selected_chart().is_some() {
            return focused;
        }
        if let Some(id) = self.pivot_ui.active_pivot_id
            && let Some(i) = self
                .wb
                .pivots
                .iter()
                .position(|p| p.id == id && p.target_sheet == self.sheet_idx)
        {
            return Some(i);
        }
        None
    }

    pub(crate) fn active_pivot(&self) -> Option<&PivotTableModel> {
        self.active_pivot_index().and_then(|i| self.wb.pivots.get(i))
    }

    /// 返回指定工作表上所有（原生与外部）透视表占用的矩形区域，供源区自动扩展避让与保护校验使用。
    pub(crate) fn excluded_pivot_rects_on_sheet(&self, sheet_idx: usize) -> Vec<(u32, u32, u32, u32)> {
        excluded_reports(&self.wb, sheet_idx)
    }

    /// 判断指定单元格是否落在本工作表任意透视表（原生或外部）区域内。
    pub(crate) fn cell_in_any_pivot(&self, sheet_idx: usize, r: u32, c: u32) -> bool {
        if self.wb.pivots.iter().any(|p| p.contains_cell(sheet_idx, r, c)) {
            return true;
        }
        if let Some(sh) = self.wb.sheets.get(sheet_idx) {
            let sid = sh.identity;
            if self
                .wb
                .external_pivots
                .iter()
                .any(|ep| ep.sheet_id == sid && rect_contains(ep.rect, r, c))
            {
                return true;
            }
        }
        false
    }

    /// 判断给定矩形是否与指定工作表上任意透视表重叠。
    pub(crate) fn rect_overlaps_any_pivot(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool {
        self.excluded_pivot_rects_on_sheet(sheet_idx)
            .into_iter()
            .any(|pr| rect_overlaps(pr, rect))
    }

    /// 判断一组单元格坐标是否任意一格落在透视表区域内。
    pub(crate) fn keys_overlap_any_pivot(&self, sheet_idx: usize, keys: &[(u32, u32)]) -> bool {
        let rects = self.excluded_pivot_rects_on_sheet(sheet_idx);
        if rects.is_empty() {
            return false;
        }
        keys.iter()
            .any(|&(r, c)| rects.iter().any(|&pr| rect_contains(pr, r, c)))
    }

    /// 判断行列插入/删除操作是否会“腰斩”任意透视表结果区域（部分切穿而非整体平移或整体删除）。
    pub(crate) fn structural_partially_slices_pivot(
        &self,
        sheet_idx: usize,
        op: &sheetcore::structural::Structural,
    ) -> bool {
        use sheetcore::structural::Structural;
        let rects = self.excluded_pivot_rects_on_sheet(sheet_idx);
        if rects.is_empty() {
            return false;
        }
        for &(r1, c1, r2, c2) in &rects {
            match *op {
                Structural::InsertRows { at, n } if n > 0 => {
                    if at > r1 && at <= r2 {
                        return true;
                    }
                }
                Structural::InsertCols { at, n } if n > 0 => {
                    if at > c1 && at <= c2 {
                        return true;
                    }
                }
                Structural::DeleteRows { at, n } if n > 0 => {
                    let end = at.saturating_add(n - 1);
                    let overlaps = at <= r2 && end >= r1;
                    let covers_all = at <= r1 && end >= r2;
                    if overlaps && !covers_all {
                        return true;
                    }
                }
                Structural::DeleteCols { at, n } if n > 0 => {
                    let end = at.saturating_add(n - 1);
                    let overlaps = at <= c2 && end >= c1;
                    let covers_all = at <= c1 && end >= c2;
                    if overlaps && !covers_all {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// 判断选区是否命中任意透视表自身管理的标签合并区域。
    pub(crate) fn rect_overlaps_pivot_merges(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool {
        self.wb.pivots.iter().any(|p| {
            p.target_sheet == sheet_idx
                && p.last_meta
                    .label_merge_ranges()
                    .any(|m| rect_overlaps(m, rect))
        })
    }

    fn source_sheet_index_of(&self, model: &PivotTableModel) -> Option<usize> {
        if let Some(sid) = model.source_sheet_id
            && let Some(i) = self.wb.sheets.iter().position(|s| s.identity == sid)
        {
            return Some(i);
        }
        self.wb
            .sheets
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(&model.source_sheet))
    }

    fn pivot_source_changed(&self, model: &PivotTableModel, sheet: &Sheet) -> bool {
        model.last_meta.stale_grid || sheet.cell_revision() != model.last_source_rev || model.last_meta.source_formats
            .is_some_and(|f| !f.matches(sheet, &self.wb.styles, self.wb.date_system))
    }

    fn profiles_for_pivot(&mut self, model: &PivotTableModel) -> Vec<FieldProfile> {
        let Some(si) = self.source_sheet_index_of(model) else {
            return Vec::new();
        };
        let sheet_id = self.wb.sheets[si].identity;
        let sheet = &self.wb.sheets[si];
        let rev = (sheet.cell_revision(), SourceFormats::capture(sheet, &self.wb.styles, self.wb.date_system));
        let src = model.spec.source;
        if let Some((uid, cached_sid, cached_rev, cached_src, profs)) = &self.pivot_ui.profiles_cache
            && *uid == self.doc_uid
            && *cached_sid == sheet_id
            && cached_rev.0 == rev.0
            && cached_rev.1.matches(sheet, &self.wb.styles, self.wb.date_system)
            && *cached_src == src
        {
            return profs.clone();
        }
        let profs = sheetcore::formula::with_date_system(self.wb.date_system, || {
            profile_source_fields(sheet, &self.wb.styles, src)
        });
        self.pivot_ui.profiles_cache = Some((self.doc_uid, sheet_id, rev, src, profs.clone()));
        profs
    }

    fn field_header_name(&self, model: &PivotTableModel, col: u32) -> String {
        let Some(si) = self.source_sheet_index_of(model) else { return sheetcore::model::col_label(col) };
        let sheet = self.wb.sheet(si);
        let src = model.spec.source;
        let idx = col.wrapping_sub(src.1) as usize;
        if let Some((doc, sid, rev, rect, fields)) = &self.pivot_ui.profiles_cache
            && (*doc, *sid, rev.0, *rect) == (self.doc_uid, sheet.identity, sheet.cell_revision(), src)
            && rev.1.matches(sheet, &self.wb.styles, self.wb.date_system)
            && let Some(field) = fields.get(idx) {
            return field.name.clone();
        }
        source_field_names(sheet, src).get(idx).cloned().unwrap_or_else(|| sheetcore::model::col_label(col))
    }

    /// 在当前工作表预选一个空闲位置，也可以手动切换到新工作表。
    pub(crate) fn open_pivot_create_wizard(&mut self, explicit_rect: Option<(u32, u32, u32, u32)>) {
        self.open_pivot_wizard(explicit_rect, None);
    }

    fn open_pivot_wizard(&mut self, explicit_rect: Option<Region>, moving: Option<usize>) {
        if self.pivot_auto_refresh_blocked() {
            self.status = "工作簿正在同步或重算，请稍后创建数据透视表".into();
            return;
        }
        let cur_sheet_idx = self.sheet_idx;
        let sel_rect = self.sel_rect();
        let detected = match moving {
            Some(i) => self.source_sheet_index_of(&self.wb.pivots[i])
                .map(|si| (si, self.wb.pivots[i].spec.source)),
            None => detect_pivot_source(&self.wb, cur_sheet_idx, explicit_rect, sel_rect, self.sel),
        };

        let (source_sheet_idx, source_rect, source_text, has_source, profiles, presets) =
            if let Some((si, rect)) = detected {
                let sh = self.wb.sheet(si);
                let profiles = if moving.is_some() { Vec::new() } else {
                    profile_source_fields(sh, &self.wb.styles, rect)
                };
                let presets = suggest_presets(rect, &profiles);
                let source_text = match moving {
                    Some(i) => pivot_model_source_text(&self.wb.pivots[i]),
                    None => picked_source_label(sh, explicit_rect.unwrap_or(sel_rect), rect),
                };
                (si, rect, source_text, true, profiles, presets)
            } else {
                (
                    cur_sheet_idx,
                    (self.sel.0, self.sel.1, self.sel.0, self.sel.1),
                    String::new(),
                    false,
                    Vec::new(),
                    Vec::new(),
                )
            };

        let source_sheet_name = self.wb.sheet(source_sheet_idx).name.clone();
        // 插入数据透视表默认创建空白透视表（由用户在右侧字段面板拖拽，也可在下方任选智能推荐视图）
        let default_preset: Option<usize> = None;
        let (est_h, est_w) = if let Some(index) = moving {
            let rect = self.wb.pivots[index].rect;
            (rect.2 - rect.0 + 1, rect.3 - rect.1 + 1)
        } else if has_source {
            estimate_pivot_footprint(
                &self.wb,
                source_sheet_idx,
                source_rect,
                default_preset.and_then(|i| presets.get(i)),
            )
        } else {
            (4, 3)
        };
        let dest_anchor = pick_default_pivot_destination(
            &self.wb,
            cur_sheet_idx,
            source_sheet_idx,
            has_source.then_some(source_rect),
            self.sel,
            est_h,
            est_w,
        );
        let dest_cell_text = cell_name(dest_anchor.0, dest_anchor.1);
        self.pivot_ui.create_wizard = Some(PivotCreateWizard {
            moving: moving.map(|i| self.wb.pivots[i].id),
            source_sheet_idx,
            source_sheet_name,
            source_rect,
            source_text,
            has_source,
            dest_new_sheet: false,
            dest_sheet_idx: cur_sheet_idx,
            dest_cell_text,
            dest_cell_manual: false,
            profile_basis: (has_source && moving.is_none())
                .then(|| Self::pivot_profile_basis(self.wb.sheet(source_sheet_idx))),
            profiles,
            presets,
            selected_preset: default_preset,
            auto_expand: false,
            auto_refresh: false,
            error_msg: None,
            pick_target: None,
            pick_time: 0.0,
            pick_saw_grid_press: false,
            pick_last_sheet: cur_sheet_idx,
            pick_last_sel: self.sel,
            pick_last_sel_end: self.sel_end,
            orig_sheet_idx: cur_sheet_idx,
            orig_sel: self.sel,
            orig_sel_end: self.sel_end,
            custom_name: None,
        });
    }

    fn pivot_profile_basis(sh: &Sheet) -> (u64, u64, u64) {
        (sh.identity, sh.cell_revision(), sh.display_style_revision())
    }

    fn sync_pivot_wizard_source(&self, wiz: &mut PivotCreateWizard, keep_preset_if_selected: bool) {
        wiz.error_msg = None;
        match parse_pivot_source_text(&self.wb, wiz.source_sheet_idx, &wiz.source_text) {
            Ok((si, rect)) => {
                let basis = Self::pivot_profile_basis(self.wb.sheet(si));
                // 拾取、下拉切换已替换 source_sheet_idx，画像仍属于原来的表。
                let sheet_changed = wiz.profile_basis.is_none_or(|b| b.0 != basis.0);
                let changed = !wiz.has_source || wiz.profile_basis != Some(basis) || wiz.source_rect != rect;
                wiz.source_sheet_idx = si;
                wiz.source_sheet_name = self.wb.sheet(si).name.clone();
                wiz.source_rect = rect;
                wiz.has_source = true;
                if changed {
                    let sh = self.wb.sheet(si);
                    wiz.profile_basis = Some(basis);
                    wiz.profiles = profile_source_fields(sh, &self.wb.styles, rect);
                    wiz.presets = suggest_presets(rect, &wiz.profiles);
                    wiz.selected_preset =
                        if wiz.presets.is_empty() || !keep_preset_if_selected || sheet_changed {
                            None
                        } else {
                            wiz.selected_preset.map(|i| i.min(wiz.presets.len() - 1))
                        };
                    self.refresh_wizard_dest_if_auto(wiz);
                }
            }
            Err(_) => {
                wiz.has_source = false;
                wiz.profiles.clear();
                wiz.presets.clear();
                wiz.selected_preset = None;
            }
        }
    }

    fn refresh_wizard_dest_if_auto(&self, wiz: &mut PivotCreateWizard) {
        if wiz.dest_cell_manual || wiz.dest_new_sheet {
            return;
        }
        let dest_si = wiz.dest_sheet_idx.min(self.wb.sheets.len().saturating_sub(1));
        let (est_h, est_w) = if let Some(p) = wiz.moving.and_then(|id| self.wb.pivots.iter().find(|p| p.id == id)) {
            (p.rect.2 - p.rect.0 + 1, p.rect.3 - p.rect.1 + 1)
        } else if wiz.has_source {
            estimate_pivot_footprint(
                &self.wb,
                wiz.source_sheet_idx,
                wiz.source_rect,
                wiz.selected_preset.and_then(|i| wiz.presets.get(i)),
            )
        } else {
            (4, 3)
        };
        let same_sheet_src =
            (wiz.has_source && dest_si == wiz.source_sheet_idx).then_some(wiz.source_rect);
        // 若当前默认放置格仍不冲突，保持稳定不跳动；仅在冲突或非法时重选空闲位
        if let Ok((parsed_si, anc)) = parse_pivot_dest_cell(&self.wb, dest_si, &wiz.dest_cell_text)
            && parsed_si == dest_si
            && let Some(r2) = anc.0.checked_add(est_h.saturating_sub(1))
            && let Some(c2) = anc.1.checked_add(est_w.saturating_sub(1))
            && validate_output(&self.wb, dest_si, (anc.0, anc.1, r2, c2), same_sheet_src, None).is_ok()
        {
            return;
        }
        let pref_sel = if dest_si == wiz.orig_sheet_idx {
            wiz.orig_sel
        } else {
            (0, 0)
        };
        let anchor = pick_default_pivot_destination(
            &self.wb,
            dest_si,
            wiz.source_sheet_idx,
            wiz.has_source.then_some(wiz.source_rect),
            pref_sel,
            est_h,
            est_w,
        );
        wiz.dest_cell_text = cell_name(anchor.0, anchor.1);
    }

    /// 生成不重名的新透视表名与工作表名
    fn next_unique_pivot_name(&self, prefix: &str) -> String {
        let mut n = self.wb.pivots.len() + 1;
        loop {
            let cand = format!("{prefix}{n}");
            let exists_p = self.wb.pivots.iter().any(|p| p.name.eq_ignore_ascii_case(&cand))
                || self.wb.external_pivots.iter().any(|p| p.name.eq_ignore_ascii_case(&cand));
            let exists_s = self
                .wb
                .sheets
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(&cand));
            if !exists_p && !exists_s {
                return cand;
            }
            n += 1;
        }
    }

    /// 根据向导配置创建一等公民透视表并接入可撤销栈。
    pub(crate) fn create_pivot_from_wizard(&mut self, wiz: PivotCreateWizard) {
        self.create_pivot_from_plan(wiz, None);
    }

    pub(crate) fn create_pivot_from_plan(&mut self, wiz: PivotCreateWizard, computed: Option<ComputedPivot>) {
        if let Err(reason) = self.try_create_pivot_from_plan(&wiz, computed) {
            self.status = reason;
        }
    }

    pub(crate) fn try_create_pivot_from_plan(
        &mut self,
        wiz: &PivotCreateWizard,
        computed: Option<ComputedPivot>,
    ) -> Result<(), String> {
        if self.pivot_auto_refresh_blocked() {
            return Err("工作簿正在同步或重算，请稍后创建数据透视表".into());
        }
        if let Some(id) = wiz.moving {
            return self.move_pivot_report(id, wiz);
        }
        let (src_idx, src_rect) =
            parse_pivot_source_text(&self.wb, wiz.source_sheet_idx, &wiz.source_text)?;
        if computed.is_none() {
            validate_pivot_headers(self.wb.sheet(src_idx), src_rect)?;
        }
        let src_sheet_name = self.wb.sheets[src_idx].name.clone();
        let src_sheet_id = self.wb.sheets[src_idx].identity;
        let src_rev = self.wb.sheets[src_idx].cell_revision();

        let preset_fits_source = |preset: &PivotPreset| {
            let in_cols = |col: u32| col >= src_rect.1 && col <= src_rect.3;
            preset.spec.rows.iter().all(|f| in_cols(f.col))
                && preset.spec.cols.iter().all(|f| in_cols(f.col))
                && preset.spec.values.iter().all(|f| in_cols(f.col))
                && preset.spec.filters.iter().all(|f| in_cols(f.col))
        };
        let (mut spec, mut opts) = if let Some(pi) = wiz.selected_preset
            && let Some(preset) = wiz.presets.get(pi)
            && preset_fits_source(preset)
        {
            let mut sp = preset.spec.clone();
            sp.source = src_rect;
            (sp, preset.options.clone())
        } else {
            (
                PivotSpec2 {
                    source: src_rect,
                    rows: Vec::new(),
                    cols: Vec::new(),
                    values: Vec::new(),
                    filters: Vec::new(),
                    layout: PivotLayout::default(),
                },
                sheetcore::pivot_engine::PivotTableOptions {
                    report_layout: ReportLayout::Compact,
                    subtotal_pos: SubtotalPos::Top,
                    hide_values_row: false,
                    ..Default::default()
                },
            )
        };
        opts.auto_expand_source = wiz.auto_expand;
        opts.auto_refresh = wiz.auto_refresh;
        spec.source = src_rect;

        let pivots_before = self.wb.pivots.clone();
        let removed_before = self.wb.pivots_removed_parts.clone();
        let focus_before = (self.sheet_idx, self.sel.0, self.sel.1);
        let pivot_name = if let Some(custom) = wiz
            .custom_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if custom.chars().count() > 255
                || custom.contains('!')
                || custom.chars().any(char::is_control)
            {
                return Err("透视表名称无效（不能含感叹号或控制字符，且不超过 255 个字符）".into());
            }
            if self
                .wb
                .pivots
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(custom))
                || self
                    .wb
                    .external_pivots
                    .iter()
                    .any(|p| p.name.eq_ignore_ascii_case(custom))
            {
                return Err(format!("已存在名为「{custom}」的数据透视表"));
            }
            custom.to_owned()
        } else {
            self.next_unique_pivot_name("数据透视表")
        };
        let new_sheet_name = if wiz.dest_new_sheet {
            let valid_tab = !pivot_name.is_empty()
                && pivot_name.chars().count() <= 31
                && !pivot_name
                    .chars()
                    .any(|c| c.is_control() || "[]:*?/\\".contains(c))
                && !pivot_name.starts_with('\'')
                && !pivot_name.ends_with('\'')
                && !self
                    .wb
                    .sheets
                    .iter()
                    .any(|s| s.name.eq_ignore_ascii_case(&pivot_name));
            if valid_tab {
                pivot_name.clone()
            } else {
                self.next_unique_pivot_name("数据透视表")
            }
        } else {
            String::new()
        };

        let dest_base_idx = wiz.dest_sheet_idx.min(self.wb.sheets.len().saturating_sub(1));
        let (target_sheet_idx, anchor) = if wiz.dest_new_sheet {
            if let Some(reason) = self.pivot_new_sheet_unavailable_reason() {
                return Err(reason.into());
            }
            if self.legacy_pivot_insert_would_shift_sheets(dest_base_idx + 1) {
                return Err("当前主持人不支持同步透视表插页。请改用现有工作表，或在所有成员升级后重试。".into());
            }
            (dest_base_idx + 1, (2, 0))
        } else {
            parse_pivot_dest_cell(&self.wb, dest_base_idx, &wiz.dest_cell_text)?
        };

        let mut model = PivotTableModel::new(
            pivot_name.clone(),
            src_sheet_name,
            Some(src_sheet_id),
            target_sheet_idx,
            anchor,
            spec,
        );
        model.options = opts;
        model.source_name = pivot_source_name(&wiz.source_text);
        model.options.source_whole_columns = is_whole_column_text(&wiz.source_text);
        model.ensure_ext_synced();
        model.last_source_rev = src_rev;

        // 计算并写入样式化网格
        let computed = computed.unwrap_or_else(|| {
            let src = &self.wb.sheets[src_idx];
            sheetcore::formula::with_date_system(self.wb.date_system, || {
                compute_table_with_styles(src, &self.wb.styles, &model)
            })
        });

        let est_rect = pivot_output_rect(&model, &computed)?;
        if wiz.dest_new_sheet {
            let mut sheet = Sheet::new_blank(&new_sheet_name);
            sheet.edited = true;
            sheetcore::sheet_ops::insert_sheet(&mut self.wb, target_sheet_idx, sheet);
        } else {
            let same_sheet_source = (target_sheet_idx == src_idx).then_some(src_rect);
            self.check_pivot_write(target_sheet_idx, est_rect)?;
            validate_output(&self.wb, target_sheet_idx, est_rect, same_sheet_source, None)?;
        }
        let layout_was_shared = self.sheet_layout_is_shared(target_sheet_idx);
        let sheet = &mut self.wb.sheets[target_sheet_idx];
        let before = (!wiz.dest_new_sheet).then(|| (
            capture_rect_cells(sheet, est_rect),
            capture_col_widths(sheet, est_rect.1, est_rect.3),
        ));
        let formats_before = SourceFormats::capture(sheet, &self.wb.styles, self.wb.date_system);
        let rev_before_write = sheet.cell_revision();
        let rect = Self::write_pivot_report(sheet, &mut self.wb.styles, &model, &computed);
        let (deltas, col_widths) = before.map(|(cells, widths)| (
            build_rect_deltas(target_sheet_idx, &cells, sheet, rect),
            build_col_width_deltas(&widths, sheet, rect.1, rect.3),
        )).unwrap_or_default();

        let rev_after_write = self.wb.sheets[target_sheet_idx].cell_revision();
        model.rect = rect;
        model.last_source_rev = if !wiz.dest_new_sheet && target_sheet_idx == src_idx {
            rev_after_write
        } else {
            src_rev
        };
        model.last_meta = computed.meta;
        model.last_meta.rect = rect;
        if !wiz.dest_new_sheet && target_sheet_idx == src_idx {
            model.last_meta.source_formats = Some(SourceFormats::capture(
                self.wb.sheet(src_idx), &self.wb.styles, self.wb.date_system,
            ));
        }
        model.last_meta.record_written_styles(&self.wb.sheets[target_sheet_idx]);
        let new_id = model.id;
        self.wb.pivots.push(model);
        self.sync_same_sheet_pivot_revs_after_write(
            new_id,
            target_sheet_idx,
            rect,
            formats_before,
            rev_before_write,
            rev_after_write,
        );
        let post_write_digests =
            self.capture_same_sheet_source_digests(target_sheet_idx, rev_after_write);

        let inserted_sheet = wiz.dest_new_sheet.then(|| (target_sheet_idx, self.wb.sheets[target_sheet_idx].clone()));
        self.commit_pivot_tx(
            format!("创建数据透视表「{pivot_name}」"),
            focus_before,
            PivotUndoEdit {
                relocation: None,
                target_sheet: target_sheet_idx,
                inserted_sheets: inserted_sheet.into_iter().collect(),
                linked_charts: Vec::new(),
                deltas,
                col_widths,
                pivots_before,
                pivots_after: self.wb.pivots.clone(),
                removed_before,
                removed_after: self.wb.pivots_removed_parts.clone(),
            },
        );
        if self.pivot_edit_refused() {
            return Err(self.status.clone());
        }
        self.mark_sent_pivot_widths(layout_was_shared);
        self.sync_same_sheet_pivot_revs_after_recalc(
            target_sheet_idx,
            rev_after_write,
            &post_write_digests,
        );

        if self.sheet_idx != target_sheet_idx {
            self.load_sheet_view(target_sheet_idx);
        }
        self.sel = anchor;
        self.sel_end = anchor;
        self.doc.view.extra_sel.clear();
        self.ensure_visible();
        self.pivot_ui.active_pivot_id = Some(new_id);
        self.pivot_ui.sidebar_dismissed_id = None;
        self.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::PivotFields);
        self.chrome.ribbon_tab = 103; // 自动切到「透视表分析」上下文页签
        self.status = format!(
            "已创建数据透视表「{pivot_name}」（可在右侧拖拽字段实时调整，支持 Ctrl+Z 撤销）"
        );
        Ok(())
    }

    fn check_pivot_write(&self, sheet_idx: usize, rect: Region) -> Result<(), String> {
        let sheet = &self.wb.sheets[sheet_idx];
        if let Some(protection) = &sheet.protection
            && (!protection.can(sheetcore::protection::ProtOp::PivotTables)
                || (protection.sheet && self.local_has_any_locked(sheet, rect)))
        {
            return Err(format!("工作表「{}」的保护设置禁止修改该透视表区域", sheet.name));
        }
        Ok(())
    }

    fn write_pivot_report(
        sheet: &mut Sheet,
        styles: &mut sheetcore::style::StyleTable,
        model: &PivotTableModel,
        computed: &ComputedPivot,
    ) -> Region {
        if pivot_has_fields(model) {
            write_table_styled(sheet, styles, model.anchor, computed, model)
        } else {
            model.last_meta.remove_label_merges(sheet);
            Self::write_empty_pivot_placeholder(sheet, styles, model.anchor, &model.name)
        }
    }

    fn write_empty_pivot_placeholder(
        sheet: &mut Sheet,
        styles: &mut sheetcore::style::StyleTable,
        anchor: (u32, u32),
        name: &str,
    ) -> (u32, u32, u32, u32) {
        let (r0, c0) = anchor;
        let b = sheetcore::style::Border {
            style: 5, // dashed
            color: [148, 163, 184],
        };
        let title_st = styles.intern(sheetcore::style::CellStyle {
            bold: true,
            color: [30, 64, 138],
            fill: Some([238, 244, 252]),
            halign: 1,
            valign: 2,
            border: [b, b, b, sheetcore::style::Border::default()],
            ..sheetcore::style::CellStyle::default_dark()
        });
        let hint_st = styles.intern(sheetcore::style::CellStyle {
            italic: true,
            color: [100, 116, 139],
            fill: Some([248, 250, 252]),
            halign: 1,
            valign: 2,
            border: [b, b, sheetcore::style::Border::default(), b],
            ..sheetcore::style::CellStyle::default_dark()
        });
        sheet.set(
            r0,
            c0,
            Cell {
                value: Value::Text(name.into()),
                formula: None,
            },
        );
        sheet.set_style(r0, c0, title_st);
        sheet.set(
            r0 + 1,
            c0,
            Cell {
                value: Value::Text("请在右侧「数据透视表字段」面板勾选或拖拽字段以生成报表".into()),
                formula: None,
            },
        );
        sheet.set_style(r0 + 1, c0, hint_st);
        let widths_before = sheet.cols.revision();
        sheet.cols.set(c0, 220.0);
        sheet.layout_dirty |= sheet.cols.revision() != widths_before;
        sheet.styles_dirty = true;
        (r0, c0, r0 + 3, c0 + 2)
    }

    /// 重算并原地刷新指定透视表（支持大表后台线程计算、源区自动扩展、可撤销）。
    pub(crate) fn recompute_pivot_by_id(
        &mut self,
        pivot_id: u64,
        label: &str,
        record_undo: bool,
    ) {
        let _ = self.recompute_pivot_by_id_checked(pivot_id, label, record_undo);
    }

    fn settle_pivot_source(&self, src_idx: usize, model: &mut PivotTableModel) -> bool {
        sheetcore::formula::with_date_system(self.wb.date_system, || {
            sheetcore::pivot_source::settle(&self.wb.sheets[src_idx], &self.wb.styles, model)
        })
    }

    /// Keeps a slicer and the item list of the same field in step after either was edited.
    fn settle_pivot_selection(&mut self, pivot_id: u64) {
        let Some(before) = self.pivot_ui.pending_undo_pivots_before.as_ref()
            .and_then(|models| models.iter().find(|p| p.id == pivot_id)) else { return };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else { return };
        let Some(si) = self.source_sheet_index_of(&self.wb.pivots[pidx]) else { return };
        if self.wb.pivots[pidx].spec == before.spec && self.wb.pivots[pidx].options == before.options {
            return;
        }
        let mut model = self.wb.pivots[pidx].clone();
        let changed = sheetcore::formula::with_date_system(self.wb.date_system, || {
            sheetcore::pivot_source::settle_selection(&self.wb.sheets[si], &self.wb.styles, before, &mut model)
        });
        if changed {
            self.wb.pivots[pidx] = model;
        }
    }

    // Defer every follower until its predecessor really committed. A worker
    // being scheduled says nothing yet about whether its output will fit.
    fn plan_shared_slicer_followers(&mut self, pivot_id: u64, record_undo: bool) {
        let models = &self.wb.pivots;
        let Some(before) = self.pivot_ui.pending_undo_pivots_before.as_ref()
            .and_then(|models| models.iter().find(|p| p.id == pivot_id)) else { return };
        let Some(edited) = models.iter().find(|p| p.id == pivot_id) else { return };
        let batches = &mut self.pivot_ui.slicer_batches;
        let mut plan = SlicerRefreshBatch {
            current: pivot_id, label: "同步共用切片器筛选", record_undo,
            total: 1, completed: 0, remaining: Default::default(),
        };
        let batch = batches.iter_mut().find(|b| b.current == pivot_id).unwrap_or(&mut plan);
        for slicer in edited.options.slicers.iter().filter(|s| !s.cache_name.is_empty()) {
            let Some(old) = before.options.slicers.iter().find(|s| s.id == slicer.id) else { continue };
            let keep = slicer_ui::slicer_active_keep_slice(edited, slicer.col);
            if keep == slicer_ui::slicer_active_keep_slice(before, old.col) && slicer.timeline_range == old.timeline_range {
                continue;
            }
            for peer in models.iter().filter(|p| p.id != pivot_id) {
                let Some(linked) = peer.options.slicers.iter().find(|s| s.cache_name == slicer.cache_name) else { continue };
                let next = if let Some((_, next)) = batch.remaining.iter_mut().find(|(p, _)| p.id == peer.id) {
                    // A second click while the first computation is running
                    // replaces the planned selection, even back to the original.
                    next
                } else {
                    if slicer_ui::slicer_active_keep_slice(peer, linked.col) == keep && linked.timeline_range == slicer.timeline_range {
                        continue;
                    }
                    batch.remaining.push_back((peer.clone(), peer.clone()));
                    batch.total += 1;
                    &mut batch.remaining.back_mut().unwrap().1
                };
                slicer_ui::set_slicer_keep_non_intrusive(next, linked.col, keep.to_vec());
                for item in next.options.slicers.iter_mut().filter(|s| s.cache_name == slicer.cache_name) {
                    item.timeline_range.clone_from(&slicer.timeline_range);
                }
            }
        }
        if !plan.remaining.is_empty() {
            batches.push(plan);
        }
    }

    pub(crate) fn recompute_pivot_by_id_checked(
        &mut self,
        pivot_id: u64,
        label: &str,
        record_undo: bool,
    ) -> bool {
        self.settle_pivot_selection(pivot_id);
        self.plan_shared_slicer_followers(pivot_id, record_undo);
        self.recompute_one_pivot(pivot_id, label, record_undo)
    }

    fn pivot_definition_pending(&self, id: u64) -> bool {
        let ui = &self.pivot_ui;
        ui.pending_definitions(self.doc_uid).any(|old| old.changed.contains_key(&id))
            || ui.slicer_batches.iter().any(|b| b.current == id || b.remaining.iter().any(|(p, _)| p.id == id))
    }

    // History, the collaboration packet and its post-commit digest all take
    // whole lists. During this synchronous commit, give them the same view
    // of other reports, even if those reports have queued changes as well.
    pub(crate) fn suspend_pivot_drafts(
        &mut self,
        mut edit: PivotUndoEdit,
    ) -> (PivotUndoEdit, std::collections::HashMap<u64, PivotTableModel>) {
        let mut originals = std::collections::HashMap::new();
        for before in self.pivot_ui.pending_definitions(self.doc_uid) {
            for (&id, old) in &before.changed {
                originals.entry(id).or_insert(old);
            }
        }
        if originals.is_empty() {
            return (edit, Default::default());
        }
        let replace = |p: &mut PivotTableModel| {
            let mut committed = (*originals.get(&p.id)?).clone();
            // An independent command may have inserted a sheet before this one.
            committed.target_sheet = p.target_sheet;
            Some(std::mem::replace(p, committed))
        };
        for model in edit.pivots_before.iter_mut().chain(&mut edit.pivots_after) {
            let _ = replace(model);
        }
        let drafts = if self.net.is_none() && !self.doc.collab.room_lost {
            Default::default()
        } else {
            self.wb.pivots.iter_mut().filter_map(replace).map(|p| (p.id, p)).collect()
        };
        (edit, drafts)
    }

    pub(crate) fn resume_pivot_drafts(&mut self, mut drafts: std::collections::HashMap<u64, PivotTableModel>) {
        if drafts.is_empty() { return }
        // No worker is polled during a commit. A refused broadcast can,
        // however, have rolled back a sheet insertion or cancelled a job.
        for model in &mut self.wb.pivots {
            let Some(mut draft) = drafts.remove(&model.id) else { continue };
            let Some(original) = self.pivot_ui.pending_definitions(self.doc_uid)
                .find_map(|old| old.changed.get(&model.id)) else { continue };
            if original.spec != model.spec || original.options != model.options || original.anchor != model.anchor {
                continue;
            }
            draft.target_sheet = model.target_sheet;
            *model = draft;
            if drafts.is_empty() { break }
        }
    }

    // Standalone object transactions must not put an uncommitted layout
    // into their own history. Filter changes may still coalesce in the queue.
    fn require_committed_pivot(&mut self, id: u64) -> bool {
        if !self.pivot_definition_pending(id) {
            return true;
        }
        self.status = "透视表正在应用更改，请待刷新完成后再操作".into();
        false
    }

    /// Keep the current host change with the first affected report. If the
    /// second one fails, neither its new definition nor later ones have been
    /// published as part of the first report's undo or collaboration packet.
    fn refresh_slicer_changes(
        &mut self,
        before: Vec<PivotTableModel>,
        ids: &[u64],
        label: &'static str,
    ) -> bool {
        let Some((&first, rest)) = ids.split_first() else { return false };
        let mut batch = SlicerRefreshBatch {
            current: first, label, record_undo: true, total: 1, completed: 0, remaining: Default::default(),
        };
        let mut seen = std::collections::HashSet::from([first]);
        for &id in rest {
            if !seen.insert(id) { continue }
            let Some(old) = before.iter().find(|p| p.id == id) else {
                self.restore_pivot_refresh_models(before);
                self.status = "连接目标已变化，请重新打开报表连接".into();
                return false;
            };
            let Some(live) = self.wb.pivots.iter_mut().find(|p| p.id == id) else {
                self.restore_pivot_refresh_models(before);
                self.status = "连接目标已变化，请重新打开报表连接".into();
                return false;
            };
            let next = std::mem::replace(live, old.clone());
            batch.remaining.push_back((old.clone(), next));
            batch.total += 1;
        }
        self.pivot_ui.pending_undo_pivots_before = Some(before);
        self.run_slicer_batch(batch)
    }

    fn run_slicer_batch(&mut self, mut batch: SlicerRefreshBatch) -> bool {
        loop {
            let (id, label, undo) = (batch.current, batch.label, batch.record_undo);
            self.settle_pivot_selection(id);
            // A failure can be reported by either the synchronous writer or the
            // background completion. Both need the same owner and progress.
            let slot = self.pivot_ui.slicer_batches.len();
            self.pivot_ui.slicer_batches.push(batch);
            let started = self.start_pivot_refresh(id, label, undo);
            if started && self.pivot_ui.bg_rx.is_some() {
                return true;
            }
            batch = self.pivot_ui.slicer_batches.remove(slot);
            if !started {
                self.slicer_batch_failed(&batch);
                return false;
            }
            if !self.next_slicer_report(&mut batch) {
                return batch.remaining.is_empty();
            }
        }
    }

    fn next_slicer_report(&mut self, batch: &mut SlicerRefreshBatch) -> bool {
        batch.completed += 1;
        let Some((expected, next)) = batch.remaining.front_mut() else {
            self.status = format!("已{}", batch.label);
            return false;
        };
        let Some(index) = self.wb.pivots.iter().position(|p| p.id == expected.id) else {
            self.status = "后续报表已移除，请重新核对连接".into();
            self.slicer_batch_failed(batch);
            return false;
        };
        let live = &self.wb.pivots[index];
        // The previous report can advance a disjoint same-sheet peer's source
        // revision. Carry that derived value forward, still check all settings.
        expected.last_source_rev = live.last_source_rev;
        next.last_source_rev = live.last_source_rev;
        if live != expected {
            self.status = "后续报表已变化，请重新核对连接".into();
            self.slicer_batch_failed(batch);
            return false;
        };
        if let Err(reason) = self.check_pivot_write(live.target_sheet, live.rect) {
            self.status = reason;
            self.slicer_batch_failed(batch);
            return false;
        }
        self.capture_pivot_undo_before();
        let (_, edited) = batch.remaining.pop_front().unwrap();
        batch.current = edited.id;
        self.wb.pivots[index] = edited;
        true
    }

    fn slicer_failure_detail(&self, batch: &SlicerRefreshBatch) -> String {
        format!("{}已完成 {}/{}，其余报表未更新。{}", batch.label, batch.completed, batch.total, self.status)
    }

    fn slicer_batch_failed(&mut self, batch: &SlicerRefreshBatch) {
        if batch.total > 1 {
            self.status = self.slicer_failure_detail(batch);
        }
    }

    fn remember_pivot_failure(&mut self, id: u64, tag: &'static str) {
        // The status belongs to the foreground and may be restored by a tab
        // switch or replaced by a queued save. Keep one owner-scoped notice.
        let detail = self.pivot_ui.slicer_batches.iter()
            .find(|batch| batch.current == id && batch.total > 1)
            .map_or_else(|| self.status.clone(), |batch| self.slicer_failure_detail(batch));
        self.doc.load.push_notice(crate::NoticeBanner {
            level: crate::NoticeLevel::Warn,
            title: "透视表保留上次结果".into(),
            detail,
            actions: Vec::new(),
            tag: Some(tag),
            target_doc_uid: Some(self.doc_uid),
        });
    }

    fn finish_slicer_refresh(&mut self, id: u64, accepted: bool) {
        let Some(at) = self.pivot_ui.slicer_batches.iter().position(|b| b.current == id) else { return };
        let mut batch = self.pivot_ui.slicer_batches.remove(at);
        if !accepted {
            self.slicer_batch_failed(&batch);
        } else if self.next_slicer_report(&mut batch) {
            self.run_slicer_batch(batch);
        }
    }

    fn recompute_one_pivot(
        &mut self,
        pivot_id: u64,
        label: &str,
        record_undo: bool,
    ) -> bool {
        let ok = self.start_pivot_refresh(pivot_id, label, record_undo);
        if !ok || self.pivot_ui.bg_rx.is_none() {
            self.finish_slicer_refresh(pivot_id, ok);
        }
        ok
    }

    fn start_pivot_refresh(
        &mut self,
        pivot_id: u64,
        label: &str,
        record_undo: bool,
    ) -> bool {
        if self.pivot_ui.bg_rx.is_some() {
            let before = self.pivot_ui.pending_undo_pivots_before.take()
                .map(|models| PivotRefreshBefore::capture(models, &self.wb.pivots))
                .unwrap_or_default();
            if record_undo && !before.changed.is_empty() {
                // Two commands for this report can be coalesced into a single
                // computation. The first key press cannot own the later edit.
                for ask in &mut self.doc.calc.waiting_undo {
                    if ask.definition == Some(DefinitionUndo::Pending(pivot_id)) {
                        ask.definition = Some(DefinitionUndo::Superseded);
                    }
                }
            }
            if let Some(existing) = self
                .pivot_ui
                .queued_refreshes
                .iter_mut()
                .rev()
                .find(|q| q.document == self.doc_uid && q.id == pivot_id)
            {
                existing.before.coalesce(before);
                let prev_undo = existing.record_undo;
                existing.record_undo |= record_undo;
                if record_undo || !prev_undo {
                    existing.label = label.to_owned();
                }
            } else {
                self.pivot_ui.queued_refreshes.push_back(QueuedPivotRefresh {
                    document: self.doc_uid, id: pivot_id, label: label.to_owned(), record_undo, before,
                });
            }
            return true;
        }
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            return false;
        };
        let mut pending_before = self.pivot_ui.pending_undo_pivots_before.take();
        let captured = pending_before.is_some();
        let Some(src_idx) = self.source_sheet_index_of(&self.wb.pivots[pidx]) else {
            self.status = format!("找不到透视表源工作表「{}」", self.wb.pivots[pidx].source_sheet);
            if let Some(before) = pending_before {
                self.restore_pivot_refresh_models(before);
            }
            return false;
        };
        // Normalize the copy first. The live layout must not change before the write checks.
        let mut model_snap = self.wb.pivots[pidx].clone_for_compute();
        model_snap.ensure_ext_synced();
        model_snap.spec.source = match resolved_pivot_source(&self.wb, src_idx, &model_snap) {
            Ok(rect) => rect,
            Err(reason) => {
                self.status = reason;
                if let Some(before) = pending_before {
                    self.restore_pivot_refresh_models(before);
                }
                return false;
            }
        };
        // Columns, date ranges and automatic groups follow the source before anything is computed.
        let mut settled = self.wb.pivots[pidx].clone();
        settled.spec.source = model_snap.spec.source;
        if self.settle_pivot_source(src_idx, &mut settled) {
            model_snap = settled.clone_for_compute();
            settled.spec.source = self.wb.pivots[pidx].spec.source;
            pending_before.get_or_insert_with(|| self.wb.pivots.clone());
            self.wb.pivots[pidx] = settled;
        } else {
            self.wb.pivots[pidx].options.source_fields = settled.options.source_fields;
        }
        let src_rev = self.wb.sheets[src_idx].cell_revision();
        let src_rect = model_snap.spec.source;
        let row_span = src_rect.2.saturating_sub(src_rect.0);

        if row_span > 8_000 {
            let mut before = pending_before
                .map(|models| PivotRefreshBefore::capture(models, &self.wb.pivots))
                .unwrap_or_default();
            before.captured = captured;
            before.undoable_definition = record_undo && captured && !before.changed.is_empty();
            before.records = record_undo;
            let doc_uid = self.doc_uid;
            let coord_epoch = self.wb.coord_epoch();
            let source_id = self.wb.sheets[src_idx].identity;
            let target_sheet = model_snap.target_sheet;
            let target_id = self.wb.sheets[target_sheet].identity;
            let ds = self.wb.date_system;
            let src_snap = self.wb.sheets[src_idx].clone();
            let src_is_target = src_idx == target_sheet;
            let target_snap = (!src_is_target).then(|| self.wb.sheets[target_sheet].clone());
            let old_rect = self.wb.pivots[pidx].rect;
            let need_full_deltas =
                record_undo || self.net.is_some() || self.doc.collab.room_lost;
            let mut write_model = self.wb.pivots[pidx].clone();
            let top_undo_id = self.undo.top_undo_id();
            let doc_rev_len = self.doc.audit.rev.len();
            let styles_snap = self.wb.styles.clone();
            let lbl = label.to_string();
            let (tx, rx) = std::sync::mpsc::channel();
            self.pivot_ui.running_before = Some((pivot_id, before));
            self.pivot_ui.bg_rx = Some(rx);
            self.status = format!("正在后台刷新透视表「{}」…", model_snap.name);
            let _ = crate::recalc_sched::bg_calc_worker_pool().submit(move || {
                let mut computed = sheetcore::formula::with_date_system(ds, || {
                    compute_table_with_styles(&src_snap, &styles_snap, &model_snap)
                });
                // F48: Build the writeback sheet, styles, and sparse diff off the UI thread so
                // UI adoption becomes an O(1) swap when target sheet stayed unchanged.
                write_model.ensure_ext_synced();
                let source = PivotSourceGuard::capture(&src_snap, &write_model, ds, &styles_snap);
                let send = |computed, prepared| tx.send(BgModelPivotDone {
                    source,
                    doc_uid,
                    coord_epoch,
                    source_id,
                    target_id,
                    pivot_id,
                    source_rev: src_rev,
                    source_rect: src_rect,
                    computed,
                    label: lbl,
                    record_undo,
                    top_undo_id,
                    doc_rev_len,
                    prepared,
                });
                let Ok(est_new) = pivot_output_rect(&write_model, &computed) else {
                    // Keep the original owner and queue checks on the UI thread.
                    // Do not clear the old report on a detached copy either.
                    let _ = send(computed, None);
                    return;
                };
                let dirty_rect = union_rect(old_rect, est_new);
                let mut target_after = target_snap.unwrap_or(src_snap);
                let target_before = sheetcore::pivot_engine::PivotWritebackBase::capture(&target_after);
                let mut styles_after = styles_snap.clone();
                let before_cells = capture_rect_cells(&target_after, dirty_rect);
                let before_widths = if need_full_deltas {
                    capture_col_widths(&target_after, dirty_rect.1, dirty_rect.3)
                } else {
                    Vec::new()
                };
                write_model.snapshot_user_style_overrides(&target_after, &styles_after);
                target_after.clear_cells_rect(old_rect.0, old_rect.1, old_rect.2, old_rect.3);
                target_after.set_style_rect(old_rect.0, old_rect.1, old_rect.2, old_rect.3, 0);
                let new_rect = Self::write_pivot_report(
                    &mut target_after,
                    &mut styles_after,
                    &write_model,
                    &computed,
                );
                let full_r = union_rect(dirty_rect, new_rect);
                computed.meta.rect = new_rect;
                computed.meta.record_written_styles(&target_after);
                let diff = if need_full_deltas {
                    PreparedPivotDiff::Full {
                        deltas: build_rect_deltas(
                            target_sheet,
                            &before_cells,
                            &target_after,
                            full_r,
                        ),
                        col_widths: build_col_width_deltas(
                            &before_widths,
                            &target_after,
                            full_r.1,
                            full_r.3,
                        ),
                    }
                } else {
                    PreparedPivotDiff::CoordsOnly(
                        sheetcore::pivot_engine::build_rect_changed_coords_fast(
                            target_sheet,
                            &before_cells,
                            &target_after,
                            full_r,
                        ),
                    )
                };
                let prepared = Some(BgPreparedWriteback {
                    target_sheet,
                    target_before,
                    styles_before: styles_snap,
                    old_rect,
                    need_full_deltas,
                    target_after,
                    styles_after,
                    new_rect,
                    full_r,
                    overrides: write_model.options.cell_style_overrides,
                    diff,
                });
                let _ = send(computed, prepared);
            });
            return true;
        }

        let computed = sheetcore::formula::with_date_system(self.wb.date_system, || {
            compute_table_with_styles(&self.wb.sheets[src_idx], &self.wb.styles, &model_snap)
        });
        let pivots_before = pending_before.unwrap_or_else(|| {
            if record_undo || self.net.is_some() || self.doc.collab.room_lost {
                self.wb.pivots.clone()
            } else {
                vec![self.wb.pivots[pidx].clone()]
            }
        });
        self.pivot_ui.before_captured = captured;
        self.commit_computed_pivot(
            pivot_id,
            src_rev,
            src_rect,
            computed,
            label,
            record_undo,
            pivots_before,
        )
    }

    pub(crate) fn open_pivot_change_source_dialog(&mut self, pid: u64) {
        if self.edit_blocked() {
            return;
        }
        let Some(p) = self.wb.pivots.iter().find(|p| p.id == pid).cloned() else {
            return;
        };
        let src_si = self
            .source_sheet_index_of(&p)
            .unwrap_or_else(|| self.sheet_idx.min(self.wb.sheets.len().saturating_sub(1)));
        let source_text = pivot_model_source_text(&p);
        self.pivot_ui.options_pivot_id = None;
        self.pivot_ui.options_draft = None;
        self.pivot_ui.change_source = Some(PivotChangeSourceDialog {
            pivot_id: pid,
            source_sheet_idx: src_si,
            source_text,
            auto_expand: p.options.auto_expand_source,
            error_msg: None,
            picking: false,
            pick_time: 0.0,
            pick_saw_grid_press: false,
            pick_last_sheet: self.sheet_idx,
            pick_last_sel: self.sel,
            pick_last_sel_end: self.sel_end,
            orig_sheet_idx: self.sheet_idx,
            orig_sel: self.sel,
            orig_sel_end: self.sel_end,
            return_to_options: None,
            expand_probe_cache: None,
        });
    }

    pub(crate) fn open_pivot_options_dialog(&mut self, pid: u64) {
        if self.edit_blocked() {
            return;
        }
        let Some(p) = self.wb.pivots.iter().find(|p| p.id == pid).cloned() else {
            return;
        };
        let src_si = self
            .source_sheet_index_of(&p)
            .unwrap_or_else(|| self.sheet_idx.min(self.wb.sheets.len().saturating_sub(1)));
        self.pivot_ui.source_range_edit = pivot_model_source_text(&p);
        self.pivot_ui.change_source = None;
        self.pivot_ui.options_pivot_id = Some(pid);
        self.pivot_ui.options_draft = Some(PivotOptionsDraft {
            pivot_id: pid,
            tab: 0,
            err_enabled: p.options.error_cell_text.is_some(),
            err_txt: p.options.error_cell_text.clone().unwrap_or_default(),
            source_sheet_idx: src_si,
            model: p,
            error_msg: None,
        });
    }

    /// 更改既有透视表的数据源（支持跨工作表、行/列缩扩、整列语法、自动重映射/清理越界字段、可撤销）。
    pub(crate) fn apply_pivot_source_change(
        &mut self,
        pivot_id: u64,
        fallback_sheet_idx: usize,
        source_text: &str,
        desired_auto_expand: bool,
    ) -> Result<(), String> {
        if self.edit_blocked() {
            return Err("当前工作表处于只读或受保护状态".into());
        }
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            return Err("找不到目标数据透视表".into());
        };
        let (new_src_si, new_src_rect) =
            parse_pivot_source_text(&self.wb, fallback_sheet_idx, source_text)?;
        let mut updated = self.wb.pivots[pidx].clone();
        let (pruned, auto_expand_clamped) = prepare_pivot_source_change(
            &self.wb,
            &mut updated,
            new_src_si,
            new_src_rect,
            desired_auto_expand,
        )?;
        updated.source_name = pivot_source_name(source_text);
        updated.options.source_whole_columns = is_whole_column_text(source_text);
        let pivot_name = updated.name.clone();
        let src_sheet_name = updated.source_sheet.clone();
        let src_label = format!(
            "{}!{}:{}",
            src_sheet_name,
            cell_name(new_src_rect.0, new_src_rect.1),
            cell_name(new_src_rect.2, new_src_rect.3)
        );

        self.capture_pivot_undo_before();
        self.wb.pivots[pidx] = updated;
        self.pivot_ui.profiles_cache = None;
        self.pivot_ui.field_settings = None;
        self.pivot_ui.grid_filter = None;

        if !self.recompute_pivot_by_id_checked(pivot_id, "更改透视表数据源", true) {
            return Err(self.status.clone());
        }
        self.pivot_ui.active_pivot_id = Some(pivot_id);
        self.pivot_ui.sidebar_dismissed_id = None;
        self.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::PivotFields);
        if self.pivot_ui.bg_rx.is_none() {
            let mut msg = format!("已将透视表「{pivot_name}」数据源更改为 {src_label}");
            if pruned > 0 {
                msg.push_str(&format!("（已移除 {pruned} 个在新区域中不存在的字段）"));
            }
            if auto_expand_clamped {
                msg.push_str("（已自动关闭新增行扩展以保持所选范围）");
            }
            self.status = msg;
        }
        Ok(())
    }

    pub(crate) fn poll_pivot_model_bg(&mut self) {
        self.advance_pivot_refreshes(None);
        self.run_waiting_undo(false);
        // The two insertion jobs change both the selected sheet and its
        // neighbours' indices. Do not move an open edit or steal this frame's
        // command. A committed edit must still pass the original source guards.
        if (self.pivot_ui.bg_filter_pages_rx.is_some() || self.pivot_ui.bg_drill_rx.is_some())
            && crate::doc_io::tabs::foreground_input_pending(self)
        {
            return;
        }
        self.poll_bg_filter_pages();
        self.poll_bg_drill_down();
    }

    /// A committed remote pivot patch supplies the full authoritative model
    /// list. A local worker can have the same source revision and anchor yet
    /// carry a superseded layout and an obsolete undo snapshot.
    pub(crate) fn discard_superseded_pivot_refreshes(&mut self) {
        if self.workspace.polling_parked_collab {
            if let Some(job) = &mut self.doc.calc.parked_pivot {
                if let Some(rx) = job.running.take() {
                    crate::recalc_sched::dispose_large_value(rx);
                }
                job.queue.clear();
                job.running_before = None;
                job.slicer_batches.clear();
                if job.save.is_none() {
                    self.doc.calc.parked_pivot = None;
                }
            }
        } else {
            if let Some(rx) = self.pivot_ui.bg_rx.take() {
                crate::recalc_sched::dispose_large_value(rx);
            }
            self.pivot_ui.queued_refreshes.clear();
            self.pivot_ui.running_before = None;
            self.pivot_ui.slicer_batches.clear();
            self.pivot_ui.pending_undo_pivots_before = None;
        }
    }

    pub(crate) fn park_pivot_refreshes(&mut self) {
        if self.tasks.save_after_recalc {
            self.pivot_ui.save_after_refresh.get_or_insert((self.doc_uid, false, None));
            self.tasks.save_after_recalc = false;
        }
        if self.pivot_ui.bg_rx.is_some() || !self.pivot_ui.queued_refreshes.is_empty()
            || self.pivot_ui.save_after_refresh.is_some()
        {
            self.doc.calc.parked_pivot = Some(Box::new(ParkedPivotRefresh {
                running: self.pivot_ui.bg_rx.take(),
                queue: std::mem::take(&mut self.pivot_ui.queued_refreshes),
                running_before: self.pivot_ui.running_before.take(),
                slicer_batches: std::mem::take(&mut self.pivot_ui.slicer_batches),
                save: self.pivot_ui.save_after_refresh.take(),
            }));
        }
    }

    pub(crate) fn restore_pivot_refreshes(&mut self) {
        self.restore_parked_pivot_job();
        // A foreground Ctrl+S can now satisfy the deferred request. Keep only
        // one owner for it, without consuming a Save As or a signing choice.
        if self.wb.dirty && self.pivot_ui.bg_rx.is_none() && self.pivot_ui.queued_refreshes.is_empty()
            && matches!(&self.pivot_ui.save_after_refresh, Some((uid, false, None)) if *uid == self.doc_uid)
        {
            self.pivot_ui.save_after_refresh = None;
            self.tasks.save_after_recalc = true;
        }
    }

    fn restore_parked_pivot_job(&mut self) {
        if let Some(job) = self.doc.calc.parked_pivot.take() {
            self.pivot_ui.bg_rx = job.running;
            self.pivot_ui.queued_refreshes = job.queue;
            self.pivot_ui.running_before = job.running_before;
            self.pivot_ui.slicer_batches = job.slicer_batches;
            self.pivot_ui.save_after_refresh = job.save;
        }
    }

    pub(crate) fn poll_parked_pivot_refreshes(&mut self, ctx: &egui::Context) {
        for idx in 0..self.workspace.tabs.len() {
            let crate::TabSlot::Parked(doc) = &self.workspace.tabs[idx] else { continue };
            if doc.state.calc.parked_pivot.is_none() || doc.state.collab.in_snapshot { continue; }
            ctx.request_repaint_after(std::time::Duration::from_millis(30));
            let foreground = std::mem::take(&mut self.pivot_ui);
            let activate = self.with_parked_doc_shielded(idx, |app| {
                app.restore_parked_pivot_job();
                // A save request may require a native dialog. Do not open a dialog
                // or finish an edit on behalf of another tab in the temporary swap.
                let save = app.pivot_ui.save_after_refresh.take();
                app.poll_pivot_model_bg();
                let mut activate = false;
                if let Some((doc, dialog, certificate)) = save.filter(|s| s.0 == app.doc_uid) {
                    let running = app.pivot_ui.bg_rx.is_some();
                    let interactive = dialog || certificate.is_some()
                        || app.wb.path.as_deref().is_none_or(|path| !sheetcore::xlsx::can_save_document_to(&app.wb, path))
                        || app.wb.document_signature_source.is_some()
                        || app.wb.file_sharing.as_ref().is_some_and(|f| f.requires_password())
                        || app.shared_source_requires_host() || app.is_delegated_collab_client()
                        // An undo asked for before this save runs once the tab is in front.
                        || app.doc.calc.waiting_undo.iter().any(|u| !u.after_save);
                    if !running && !interactive {
                        app.poll_silent_recalc();
                        app.start_silent_recalc(ctx);
                    }
                    if !running && !interactive && !crate::doc_io::save::active_calculation_in_flight(app) {
                        crate::doc_io::save::save_committed(app, false, None);
                        if app.tasks.saving.is_none() && !app.tasks.manual_save_queued
                            && !app.tasks.save_after_recalc
                        {
                            app.set_notice(crate::NoticeBanner {
                                level: crate::NoticeLevel::Error,
                                title: "后台保存未开始".into(),
                                detail: app.status.clone(),
                                actions: Vec::new(),
                                tag: Some("parked_save"),
                                target_doc_uid: Some(doc),
                            });
                        }
                    } else {
                        app.pivot_ui.save_after_refresh = Some((doc, dialog, certificate));
                        activate = !running && interactive;
                    }
                }
                app.park_pivot_refreshes();
                activate
            });
            self.pivot_ui = foreground;
            if activate == Some(true) && self.editing.is_none() && !ctx.wants_keyboard_input() {
                self.switch_tab(idx);
                // The normal foreground poll handles this document's deferred dialog.
                break;
            }
        }
    }

    /// An edit whose report is still being computed is not in the history yet. Undo has to
    /// see it there first, or it would take back an older step and the result would then be
    /// written over the restored layout.
    pub(crate) fn settle_pivot_refresh_before_undo(&mut self) {
        if self.editing.is_none() {
            self.finish_pivot_refreshes_before_park();
        }
    }

    fn wait_briefly_for_pivot(&mut self) {
        let until = std::time::Instant::now() + UNDO_WAIT;
        while self.pivot_ui.bg_rx.is_some() {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            self.advance_pivot_refreshes(Some(left));
        }
    }

    /// The same rule for an undo the user asked for, without holding up the window: a refresh
    /// that needs longer than a moment leaves the request with the document instead.
    /// `steps` is the number of steps picked from the history list.
    pub(crate) fn undo_waits_for_pivot(&mut self, redo: bool, steps: Option<usize>) -> bool {
        if self.editing.is_some() {
            return false;
        }
        let first = self.doc.calc.waiting_undo.is_empty();
        if first && self.pivot_ui.bg_rx.is_none() {
            return false;
        }
        let awaiting_definition = if !redo && steps.is_none() {
            let ui = &self.pivot_ui;
            ui.queued_refreshes.iter().rev()
                .find(|q| q.document == self.doc_uid && q.record_undo && !q.before.changed.is_empty())
                .map(|q| q.id)
                .or_else(|| ui.running_before.as_ref()
                    .and_then(|(id, before)| before.undoable_definition.then_some(*id)))
        } else {
            None
        };
        let awaits_step = !redo && steps.is_none() && {
            let ui = &self.pivot_ui;
            ui.running_before.as_ref().is_some_and(|(_, before)| before.records)
                || ui.queued_refreshes.iter().any(|q| q.document == self.doc_uid && q.record_undo)
        };
        let registered = awaiting_definition.is_some() || awaits_step;
        if first && !registered {
            self.wait_briefly_for_pivot();
            if self.pivot_ui.bg_rx.is_none() {
                return false;
            }
        }
        self.doc.calc.waiting_undo.push(WaitingUndo {
            redo,
            steps,
            asked_at: self.undo.checkpoint(),
            refreshes: Vec::new(),
            definition: awaiting_definition.map(DefinitionUndo::Pending),
            awaits_step,
            after_save: self.pivot_ui.save_after_refresh.is_some(),
        });
        if first && registered {
            // Register a key aimed at a pending edit before polling. Even a
            // rejection in the short wait must not consume the preceding edit.
            self.wait_briefly_for_pivot();
            if self.pivot_ui.bg_rx.is_none() {
                self.run_waiting_undo(false);
                return true;
            }
        }
        self.status = if redo {
            crate::i18n::pick("正在刷新透视表，完成后自动重做", "Refreshing a PivotTable. Redo will follow")
        } else {
            crate::i18n::pick("正在刷新透视表，完成后自动撤销", "Refreshing a PivotTable. Undo will follow")
        }.into();
        true
    }

    /// Carry out the waiting requests in the order they were made. `before_save` stops at the
    /// first one made after a save that is still waiting too.
    fn run_waiting_undo(&mut self, before_save: bool) {
        while self.pivot_ui.bg_rx.is_none() && self.editing.is_none() && !self.workspace.polling_parked_collab
            && self.doc.calc.waiting_undo.first().is_some_and(|u| !(before_save && u.after_save))
        {
            let ask = self.doc.calc.waiting_undo.remove(0);
            if let Some(target) = ask.definition {
                let still_on_top = matches!(
                    target, DefinitionUndo::Recorded(entry) if self.undo.top_undo_id() == Some(entry)
                );
                if !still_on_top {
                    self.status = crate::i18n::pick(
                        "等待的透视表更改已取消或被后续操作替代，未撤销其他编辑",
                        "The requested PivotTable change was cancelled or superseded. Other edits were left intact.",
                    ).into();
                    continue;
                }
            }
            if ask.definition.is_none() && ask.awaits_step && ask.refreshes.is_empty() {
                // Keep what the refresh reported, usually the reason it was rejected.
                let kept = crate::i18n::pick(
                    "没有撤销之前的编辑，如仍需要请再按一次",
                    "Earlier edits were not undone. Undo again if you still want to",
                );
                let waiting = [
                    "正在刷新透视表，完成后自动撤销",
                    "Refreshing a PivotTable. Undo will follow",
                ];
                self.status = if self.status.is_empty() || waiting.contains(&self.status.as_str()) {
                    kept.into()
                } else if self.status.contains(kept) {
                    continue;
                } else {
                    let said = crate::i18n::tr_status(&self.status);
                    crate::i18n::pick("{0}（{1}）", "{0} ({1})").replace("{0}", &said).replace("{1}", kept)
                };
                continue;
            }
            let newer = |id: &u64| !ask.refreshes.contains(id);
            let edited = self.undo.ids_since(ask.asked_at).iter().any(newer);
            // A newer edit is not what the user wanted to take back. The refresh itself is,
            // when it is still the latest step.
            let refresh_on_top = self.undo.top_undo_id().is_some_and(|id| ask.refreshes.contains(&id));
            if edited && (ask.redo || ask.steps.is_some_and(|n| n != 1) || !refresh_on_top) {
                self.status = if ask.redo {
                    crate::i18n::pick("等待透视表刷新时有新的编辑，没有重做", "Not redone: the workbook was edited while a PivotTable refreshed")
                } else {
                    crate::i18n::pick(
                        "等待透视表刷新时有新的编辑，没有撤销，如仍需要请再按一次",
                        "Not undone: the workbook was edited while a PivotTable refreshed. Undo again if you still want to",
                    )
                }.into();
                continue;
            }
            match ask.steps {
                Some(count) => { self.apply_undo_steps_now(ask.redo, count); }
                None => self.do_undo_now(ask.redo),
            }
        }
    }

    /// An undo asked for before a save goes first. It cannot run while a newer draft is open, so
    /// the save stays queued until the draft is finished.
    pub(crate) fn undo_goes_before_save(&mut self) -> bool {
        self.run_waiting_undo(true);
        !self.workspace.polling_parked_collab
            && self.doc.calc.waiting_undo.first().is_some_and(|u| !u.after_save)
    }

    // Replacing an entire document from a restore point still needs a barrier.
    // Ordinary switches and opens transfer the receiver without waiting.
    pub(crate) fn finish_pivot_refreshes_before_park(&mut self) {
        if self.pivot_ui.bg_rx.is_none() { return; }
        while self.pivot_ui.bg_rx.is_some() { self.advance_pivot_refreshes(Some(std::time::Duration::MAX)); }
        self.run_waiting_undo(false);
    }

    /// Take in finished refreshes and start the queued ones, waiting up to `wait` for the
    /// running one.
    fn advance_pivot_refreshes(&mut self, wait: Option<std::time::Duration>) {
        let mark = self.undo.checkpoint();
        self.poll_running_pivot(wait);
        while self.pivot_ui.bg_rx.is_none() {
            let Some(request) = self.pivot_ui.queued_refreshes.pop_front() else {
                self.note_refresh_steps(mark);
                let undo_first = self.undo_goes_before_save();
                if self.pivot_ui.bg_rx.is_some() { return; }
                if undo_first { break; }
                if let Some((document, dialog, cert)) = self.pivot_ui.save_after_refresh.take()
                    && document == self.doc_uid {
                    crate::doc_io::save::save_committed(self, dialog, cert);
                }
                break;
            };
            if request.document != self.doc_uid { continue; }
            if !request.before.changed.is_empty() && self.wb.pivots.iter().any(|p| p.id == request.id) {
                self.pivot_ui.pending_undo_pivots_before =
                    Some(request.before.materialize(&self.wb.pivots));
            }
            self.recompute_pivot_by_id(request.id, &request.label, request.record_undo);
        }
        self.note_refresh_steps(mark);
    }

    /// Everything recorded since `mark` came from refreshes. Tell the waiting requests.
    fn note_refresh_steps(&mut self, mark: u64) {
        if self.doc.calc.waiting_undo.is_empty() { return; }
        let ids = self.undo.ids_since(mark);
        for ask in &mut self.doc.calc.waiting_undo { ask.refreshes.extend(&ids); }
    }

    fn poll_running_pivot(&mut self, wait: Option<std::time::Duration>) {
        let Some(rx) = &self.pivot_ui.bg_rx else {
            return;
        };
        let result = match wait {
            None => rx.try_recv(),
            Some(std::time::Duration::MAX) => rx.recv().map_err(|_| std::sync::mpsc::TryRecvError::Disconnected),
            Some(limit) => rx.recv_timeout(limit).map_err(|e| match e {
                std::sync::mpsc::RecvTimeoutError::Timeout => std::sync::mpsc::TryRecvError::Empty,
                std::sync::mpsc::RecvTimeoutError::Disconnected => std::sync::mpsc::TryRecvError::Disconnected,
            }),
        };
        match result {
            Ok(mut done) => {
                self.pivot_ui.bg_rx = None;
                let mut before = self.pivot_ui.running_before.take()
                    .filter(|(id, _)| *id == done.pivot_id)
                    .map(|(_, old)| old)
                    .unwrap_or_default();
                if done.doc_uid != self.doc_uid {
                    crate::recalc_sched::dispose_large_value(done);
                    return;
                }
                let Some(p) = self.wb.pivots.iter().find(|p| p.id == done.pivot_id) else {
                    self.pivot_ui.slicer_batches.retain(|b| b.current != done.pivot_id);
                    crate::recalc_sched::dispose_large_value(done);
                    return;
                };
                let same_report = p.anchor == done.computed.meta.anchor
                    && self.wb.sheets.get(p.target_sheet).is_some_and(|s| s.identity == done.target_id);
                let same_location = same_report && self.wb.coord_epoch() == done.coord_epoch;
                let same_source = self.source_sheet_index_of(p).is_some_and(|si| {
                    let sh = &self.wb.sheets[si];
                    sh.identity == done.source_id && sh.cell_revision() == done.source_rev
                        && p.source_name.as_ref().is_none_or(|name| {
                            sheetcore::pivot_parse::named_pivot_source(&self.wb, Some(si), name)
                                == Some((si, done.source_rect))
                        })
                        && done.source.matches(&self.wb, sh, p, done.source_rect)
                });
                crate::recalc_sched::dispose_large_value(done.source);
                let queued_idx = self
                    .pivot_ui
                    .queued_refreshes
                    .iter()
                    .position(|q| q.document == done.doc_uid && q.id == done.pivot_id);
                if !same_location || !same_source || queued_idx.is_some() {
                    crate::recalc_sched::dispose_large_value((done.prepared.take(), done.computed));
                    // Recompute against today's sheet coordinates and contents, coalescing any
                    // already-queued refresh for the same pivot so stale intermediate outputs
                    // are never materialized and overwritten immediately.
                    let superseded =
                        queued_idx.and_then(|idx| self.pivot_ui.queued_refreshes.remove(idx));
                    let record_undo =
                        done.record_undo || superseded.as_ref().is_some_and(|q| q.record_undo);
                    if let Some(request) = superseded {
                        if request.record_undo || !done.record_undo {
                            done.label = request.label;
                        }
                        before.coalesce(request.before);
                    }
                    if same_report && !before.changed.is_empty() {
                        self.pivot_ui.pending_undo_pivots_before =
                            Some(before.materialize(&self.wb.pivots));
                    }
                    self.recompute_pivot_by_id(done.pivot_id, &done.label, record_undo);
                    return;
                }
                let captured = before.captured;
                let pivots_before = if done.record_undo || self.net.is_some() || self.doc.collab.room_lost {
                    before.materialize(&self.wb.pivots)
                } else {
                    // Local automatic refresh needs only the target for rollback and name lookup.
                    vec![before.previous(p).unwrap_or_else(|| p.clone())]
                };
                let can_use_prepared = self.undo.top_undo_id() == done.top_undo_id
                    && self.doc.audit.rev.len() == done.doc_rev_len;
                let prepared = if can_use_prepared {
                    done.prepared.take()
                } else {
                    if let Some(stale) = done.prepared.take() {
                        crate::recalc_sched::dispose_large_value(stale);
                    }
                    None
                };
                if let Some(prev) = std::mem::replace(&mut self.pivot_ui.ready_bg_writeback, prepared) {
                    crate::recalc_sched::dispose_large_value(prev);
                }
                self.pivot_ui.before_captured = captured;
                let accepted = self.commit_computed_pivot(
                    done.pivot_id,
                    done.source_rev,
                    done.source_rect,
                    done.computed,
                    &done.label,
                    done.record_undo,
                    pivots_before,
                );
                self.finish_slicer_refresh(done.pivot_id, accepted);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pivot_ui.bg_rx = None;
                if let Some((id, mut before)) = self.pivot_ui.running_before.take() {
                    if let Some(next) = self.pivot_ui.queued_refreshes.iter_mut()
                        .find(|q| q.document == self.doc_uid && q.id == id)
                    {
                        before.coalesce(std::mem::take(&mut next.before));
                        next.before = before;
                        return;
                    }
                    for live in &mut self.wb.pivots {
                        if let Some(old) = before.previous(live) {
                            *live = old;
                        }
                    }
                    self.status = "透视表后台刷新中断，已保留上次结果".into();
                    self.remember_pivot_failure(id, "pivot_interrupted");
                    self.finish_slicer_refresh(id, false);
                }
            }
        }
    }

    // A failed linked refresh must also undo its preparatory edits on the slicer host.
    // Background snapshots already contain the latest versions of unrelated reports.
    fn restore_pivot_refresh_models(&mut self, before: Vec<PivotTableModel>) {
        let mut previous: std::collections::HashMap<_, _> =
            before.into_iter().map(|p| (p.id, p)).collect();
        for model in &mut self.wb.pivots {
            if let Some(old) = previous.remove(&model.id) {
                *model = old;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_computed_pivot(
        &mut self,
        pivot_id: u64,
        src_rev: u64,
        src_rect: (u32, u32, u32, u32),
        computed: ComputedPivot,
        label: &str,
        record_undo: bool,
        pivots_before: Vec<PivotTableModel>,
    ) -> bool {
        let prepared = self.pivot_ui.ready_bg_writeback.take();
        let before_captured = std::mem::take(&mut self.pivot_ui.before_captured);
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            if let Some(stale) = prepared {
                crate::recalc_sched::dispose_large_value(stale);
            }
            return false;
        };
        let target_sheet = self.wb.pivots[pidx].target_sheet;
        if target_sheet >= self.wb.sheets.len() {
            if let Some(stale) = prepared {
                crate::recalc_sched::dispose_large_value(stale);
            }
            return false;
        }
        let anchor = self.wb.pivots[pidx].anchor;
        let old_rect = self.wb.pivots[pidx].rect;
        let removed_before = self.wb.pivots_removed_parts.clone();

        let model = &self.wb.pivots[pidx];
        let est_new = match pivot_output_rect(model, &computed) {
            Ok(rect) => rect,
            Err(reason) => {
                if let Some(stale) = prepared {
                    crate::recalc_sched::dispose_large_value(stale);
                }
                self.status = format!("透视表「{}」刷新已停止，{reason}", model.name);
                self.restore_pivot_refresh_models(pivots_before);
                self.remember_pivot_failure(pivot_id, "pivot_capacity");
                return false;
            }
        };
        let dirty_rect = union_rect(old_rect, est_new);
        if let Err(reason) = self.check_pivot_write(target_sheet, dirty_rect) {
            if let Some(stale) = prepared {
                crate::recalc_sched::dispose_large_value(stale);
            }
            self.status = reason;
            self.restore_pivot_refresh_models(pivots_before);
            return false;
        }
        let same_sheet_source = (self.source_sheet_index_of(model) == Some(target_sheet)).then_some(src_rect);
        if same_sheet_source.is_some_and(|src| rect_overlaps(src, est_new)) {
            if let Some(stale) = prepared {
                crate::recalc_sched::dispose_large_value(stale);
            }
            self.status = format!("透视表「{}」刷新已停止：透视表输出覆盖了源数据", model.name);
            self.restore_pivot_refresh_models(pivots_before);
            return false;
        }
        // Linked charts commit with their report. Reject oversize projections
        // before any grid, history, or peer state has been written.
        let old_name = pivots_before.iter().find(|p| p.id == pivot_id).map_or(&model.name, |p| &p.name);
        if self.wb.sheets.iter().flat_map(|s| &s.charts).any(|ch|
            pivot_source_matches(&ch.pivot_source, self.wb.links.iter().map(|link|link.file_name()),
                &self.wb.sheets[target_sheet].name, old_name))
            && let Err(reason) = chart_members::Axes::new(&computed.meta, model)
        {
            if let Some(stale) = prepared { crate::recalc_sched::dispose_large_value(stale); }
            self.status = format!("刷新已停止，{reason}");
            self.restore_pivot_refresh_models(pivots_before);
            return false;
        }
        for added in sheetcore::cf::subtract_rect(&[est_new], old_rect) {
            if let Err(reason) = validate_output(&self.wb, target_sheet, added, same_sheet_source, Some(model)) {
                if let Some(stale) = prepared {
                    crate::recalc_sched::dispose_large_value(stale);
                }
                self.status = format!("透视表「{}」刷新已停止：{reason}", model.name);
                self.restore_pivot_refresh_models(pivots_before);
                return false;
            }
        }
        self.wb.pivots[pidx].ensure_ext_synced();
        let need_full_deltas = record_undo || self.net.is_some() || self.doc.collab.room_lost;
        let formats_before = SourceFormats::capture(
            &self.wb.sheets[target_sheet], &self.wb.styles, self.wb.date_system,
        );
        let rev_before_write = self.wb.sheets[target_sheet].cell_revision();
        let can_adopt_prepared = prepared.as_ref().is_some_and(|p| {
            p.target_sheet == target_sheet
                && p.old_rect == old_rect
                && p.styles_before.ptr_eq(&self.wb.styles)
                && p.target_before.matches(&self.wb.sheets[target_sheet])
                && p.need_full_deltas == need_full_deltas
        });

        let layout_was_shared = self.sheet_layout_is_shared(target_sheet);
        let (new_rect, full_r, prepared_diff, written_styles_recorded) = if can_adopt_prepared
            && let Some(p) = prepared
        {
            #[cfg(test)]
            BG_PIVOT_PREPARED_ADOPTED.with(|c| c.set(c.get() + 1));
            self.wb.pivots[pidx].options.cell_style_overrides = p.overrides;
            let old_sheet =
                self.wb
                    .adopt_prepared_pivot_sheet(target_sheet, p.target_after, p.styles_after);
            crate::recalc_sched::dispose_large_value((
                old_sheet, p.target_before, p.styles_before,
            ));
            (p.new_rect, p.full_r, p.diff, true)
        } else {
            if let Some(stale) = prepared {
                crate::recalc_sched::dispose_large_value(stale);
            }
            let before_cells = capture_rect_cells(&self.wb.sheets[target_sheet], dirty_rect);
            let before_widths = if need_full_deltas {
                capture_col_widths(&self.wb.sheets[target_sheet], dirty_rect.1, dirty_rect.3)
            } else {
                Vec::new()
            };

            // 在清理旧单元格前快照用户的手动格式化覆盖（对齐 WPS「更新时保留单元格格式」）
            self.wb.pivots[pidx]
                .snapshot_user_style_overrides(&self.wb.sheets[target_sheet], &self.wb.styles);

            // 清除旧透视表占用的单元格与样式并写入新透视报表
            let model_clone = self.wb.pivots[pidx].clone_for_write();
            let new_rect =
                self.wb
                    .replace_pivot_report_rect(target_sheet, old_rect, |sh, styles| {
                        Self::write_pivot_report(sh, styles, &model_clone, &computed)
                    });
            let full_r = union_rect(dirty_rect, new_rect);
            let diff = if need_full_deltas {
                #[cfg(test)]
                UI_PIVOT_FULL_DELTAS_BUILT.with(|c| c.set(c.get() + 1));
                PreparedPivotDiff::Full {
                    deltas: build_rect_deltas(
                        target_sheet,
                        &before_cells,
                        &self.wb.sheets[target_sheet],
                        full_r,
                    ),
                    col_widths: build_col_width_deltas(
                        &before_widths,
                        &self.wb.sheets[target_sheet],
                        full_r.1,
                        full_r.3,
                    ),
                }
            } else {
                #[cfg(test)]
                UI_PIVOT_COORD_DIFFS_BUILT.with(|c| c.set(c.get() + 1));
                PreparedPivotDiff::CoordsOnly(
                    sheetcore::pivot_engine::build_rect_changed_coords_fast(
                        target_sheet,
                        &before_cells,
                        &self.wb.sheets[target_sheet],
                        full_r,
                    ),
                )
            };
            (new_rect, full_r, diff, false)
        };
        let rev_after_write = self.wb.sheets[target_sheet].cell_revision();
        let source_idx = self.source_sheet_index_of(&self.wb.pivots[pidx]);
        let src_is_target = source_idx == Some(target_sheet);

        let prev_theme_palette = self.wb.pivots[pidx].last_meta.theme_accent_palette;
        let model = &mut self.wb.pivots[pidx];
        model.spec.source = src_rect;
        model.rect = new_rect;
        model.last_source_rev = if src_is_target {
            rev_after_write
        } else {
            src_rev
        };
        model.modified = true;
        model.last_meta = computed.meta;
        model.last_meta.rect = new_rect;
        model.last_meta.source_formats = source_idx.map(|si| SourceFormats::capture(
            &self.wb.sheets[si], &self.wb.styles, self.wb.date_system,
        ));
        if model.last_meta.theme_accent_palette.is_none() {
            model.last_meta.theme_accent_palette = prev_theme_palette;
        }
        if !written_styles_recorded {
            model
                .last_meta
                .record_written_styles(&self.wb.sheets[target_sheet]);
        }
        let name = model.name.clone();
        self.sync_same_sheet_pivot_revs_after_write(
            pivot_id,
            target_sheet,
            full_r,
            formats_before,
            rev_before_write,
            rev_after_write,
        );
        let previous = pivots_before.iter().find(|p| p.id == pivot_id);
        let old_name = previous.map_or(name.as_str(), |p| p.name.as_str());
        let (linked_charts, dropped_filter) = self.update_pivot_charts(
            pidx,
            previous,
            old_name,
            target_sheet,
            need_full_deltas,
        );

        let post_write_digests =
            self.capture_same_sheet_source_digests(target_sheet, rev_after_write);
        // Choosing the option that is already active must not add an empty undo step. Without a
        // copy made before the command, an edit could go unnoticed here.
        let nothing_changed = record_undo
            && before_captured
            && linked_charts.is_empty()
            && matches!(&prepared_diff, PreparedPivotDiff::Full { deltas, col_widths } if deltas.is_empty() && col_widths.is_empty())
            && pivots_before.len() == self.wb.pivots.len()
            && pivots_before.iter().zip(&self.wb.pivots).all(|(old, new)| same_pivot_settings(old, new));
        if record_undo {
            let PreparedPivotDiff::Full { deltas, col_widths } = prepared_diff else {
                unreachable!("record_undo always builds full deltas")
            };
            if nothing_changed {
                for (old, new) in pivots_before.iter().zip(&mut self.wb.pivots) {
                    new.modified = old.modified;
                }
            } else {
                let entry = self.commit_pivot_tx(
                    label.to_string(),
                    (self.sheet_idx, self.sel.0, self.sel.1),
                    PivotUndoEdit {
                        relocation: None,
                        target_sheet,
                        inserted_sheets: Vec::new(),
                        linked_charts,
                        deltas,
                        col_widths,
                        pivots_before,
                        pivots_after: self.wb.pivots.clone(),
                        removed_before,
                        removed_after: self.wb.pivots_removed_parts.clone(),
                    },
                );
                if self.pivot_edit_refused() {
                    return false;
                }
                if self.undo.top_undo_id() == Some(entry) {
                    for ask in &mut self.doc.calc.waiting_undo {
                        if ask.definition == Some(DefinitionUndo::Pending(pivot_id)) {
                            ask.definition = Some(DefinitionUndo::Recorded(entry));
                        }
                    }
                }
            }
        } else {
            let was_shared_only = self.only_shared_cell_edits();
            let (mut changed, sync_payload) = match prepared_diff {
                PreparedPivotDiff::Full { deltas, col_widths } => {
                    let changed: Vec<_> = deltas.iter().map(|d| (d.sheet, d.row, d.col)).collect();
                    let sync_payload = (self.net.is_some() || self.doc.collab.room_lost).then(|| {
                        let full_pivots_before = if pivots_before.len() == self.wb.pivots.len() {
                            pivots_before
                        } else {
                            let mut full = self.wb.pivots.clone();
                            if let Some(prev) = pivots_before.into_iter().find(|p| p.id == pivot_id) {
                                full[pidx] = prev;
                            }
                            full
                        };
                        let temp_edit = PivotUndoEdit {
                            relocation: None,
                            target_sheet,
                            inserted_sheets: Vec::new(),
                            linked_charts,
                            deltas,
                            col_widths,
                            pivots_before: full_pivots_before,
                            pivots_after: self.wb.pivots.clone(),
                            removed_before,
                            removed_after: self.wb.pivots_removed_parts.clone(),
                        };
                        let (temp_edit, drafts) = self.suspend_pivot_drafts(temp_edit);
                        let patch = sheetcore::pivot_sync::PivotSyncPatch::from_undo_edit(
                            label, &temp_edit, &self.wb, true,
                        );
                        let base_sheets = Self::pre_pivot_sheet_names(&self.wb, &patch, &[]);
                        (patch, base_sheets, temp_edit, drafts)
                    });
                    (changed, sync_payload)
                }
                PreparedPivotDiff::CoordsOnly(coords) => (coords, None),
            };
            changed.push((target_sheet, anchor.0, anchor.1));
            let effects = sheetcore::tx::TxEffects {
                recalc: sheetcore::tx::RecalcScope::Cells(changed),
                invalidate_render_caches: true,
                touched_sheets: vec![target_sheet],
                ..Default::default()
            };
            self.apply_tx_effects(label, &effects);
            if let Some((patch, base_sheets, edit, drafts)) = sync_payload {
                self.doc.collab.shift_intro.unrecorded_pivot = Some(Box::new(edit));
                self.broadcast_pivot_sync(patch, base_sheets, was_shared_only);
                self.resume_pivot_drafts(drafts);
                if self.pivot_edit_refused() {
                    return false;
                }
            }
        }
        self.mark_sent_pivot_widths(layout_was_shared);
        self.sync_same_sheet_pivot_revs_after_recalc(
            target_sheet,
            rev_after_write,
            &post_write_digests,
        );
        self.pivot_ui.last_auto_check_rev.remove(&pivot_id);

        self.pivot_ui.profiles_cache = None;
        self.pivot_ui.timeline_cache.clear();
        // 透视表刷新后若尺寸收缩，把原本停在透视表内的光标夹紧到新矩形内，
        // 避免误判离开透视表导致字段面板关闭与上下文页签消失。
        if self.sheet_idx == target_sheet
            && rect_contains(old_rect, self.sel.0, self.sel.1)
            && !rect_contains(new_rect, self.sel.0, self.sel.1)
        {
            let nr = self.sel.0.clamp(new_rect.0, new_rect.2);
            let nc = self.sel.1.clamp(new_rect.1, new_rect.3);
            self.sel = (nr, nc);
            self.sel_end = (nr, nc);
            self.doc.view.extra_sel.clear();
        }
        self.status = if crate::i18n::is_en() {
            format!(
                "PivotTable \"{name}\" updated: {} rows × {} cols",
                new_rect.2 - new_rect.0 + 1,
                new_rect.3 - new_rect.1 + 1
            )
        } else {
            format!(
                "透视表「{name}」已更新：{} 行 × {} 列",
                new_rect.2 - new_rect.0 + 1,
                new_rect.3 - new_rect.1 + 1
            )
        };
        if dropped_filter {
            self.status.push_str(crate::i18n::pick("。部分图表类别已变更，请重新检查筛选。", ". Some chart categories changed. Review the filters."));
        }
        true
    }

    fn update_pivot_charts(&mut self, pidx: usize, previous: Option<&PivotTableModel>, old_name: &str, old_sheet: usize, collect_links: bool) -> (Vec<sheetcore::undo::PivotChartData>, bool) {
        let target_sheet = self.wb.pivots[pidx].target_sheet;
        let report_sheet = self.wb.sheets[target_sheet].name.clone();
        let name = self.wb.pivots[pidx].name.clone();
        let old_sheet_name = &self.wb.sheets[old_sheet].name;
        let linked: Vec<_> = self
            .wb
            .sheets
            .iter()
            .enumerate()
            .flat_map(|(si, sh)| {
                sh.charts
                    .iter()
                    .enumerate()
                    .filter(|(_, ch)| pivot_source_matches(
                        &ch.pivot_source, self.wb.links.iter().map(|link| link.file_name()),
                        old_sheet_name, old_name,
                    ))
                    .map(move |(i, ch)| (si, i, ch.kind))
            })
            .collect();
        let mut linked_charts = Vec::new();
        if linked.is_empty() { return (linked_charts, false); }
        let mut dropped_filter = false;
        let report = &self.wb.pivots[pidx];
        let remap = chart_members::Remap::new(previous.unwrap_or(report), report);
        for (si, i, kind) in linked {
            // An empty pivot has no data range. Its linked charts should clear
            // the previous report while retaining the pivot link for the next refresh.
            let (range, raw_series) = pivot_chart(
                &self.wb.pivots[pidx],
                self.wb.sheet(target_sheet),
                &self.wb.styles,
                self.wb.date_system,
                kind,
            )
            .map(|c| (c.source_range, c.series))
            .unwrap_or_default();
            // Plan against the read-only chart. Unchanged charts must not
            // detach the sheet's shared chart collection from its snapshot.
            let target = self.wb.sheet(si);
            let ch = &target.charts[i];
            let series = merge_pivot_chart_series_styles(&ch.series, raw_series, remap.as_ref());
            let hidden = remap.as_ref().map(|map| map.hidden(&ch.hidden_categories)).unwrap_or_default();
            dropped_filter |= hidden.len() < ch.hidden_categories.len();
            let new_link = if let Some((old_prefix, _)) = ch.pivot_source.rsplit_once('!') {
                if old_sheet == target_sheet {
                    format!("{old_prefix}!{name}")
                } else {
                    let (book, _, quoted) = pivot_chart_location(old_prefix);
                    let book_inner = book.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(book);
                    let book_needs_quote =
                        book_inner.contains(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.'));
                    let needs_quote = quoted
                        || sheetcore::charts::needs_sheet_quotes(&report_sheet)
                        || book_needs_quote;
                    if needs_quote {
                        format!("'{book}{}'!{name}", report_sheet.replace('\'', "''"))
                    } else {
                        format!("{book}{report_sheet}!{name}")
                    }
                }
            } else {
                name.clone()
            };
            let same_series = ch.series.len() == series.len()
                && ch
                    .series
                    .iter()
                    .zip(series.iter())
                    .all(|(a, b)| series_eq_nan_aware(a, b));
            if ch.source_range == range && same_series && ch.pivot_source == new_link && hidden == ch.hidden_categories {
                continue;
            }
            let sheet_id = target.identity;
            // The linked indices come from this same snapshot. No chart has
            // been added or removed while preparing this pivot transaction.
            let ch = self.wb.sheets[si].charts.get_mut(i).expect("linked pivot chart");
            let hidden_categories = (hidden != ch.hidden_categories).then(|| {
                (std::mem::replace(&mut ch.hidden_categories, hidden), ch.hidden_categories.clone())
            });
            let before = (
                std::mem::replace(&mut ch.source_range, range),
                std::mem::replace(&mut ch.series, series),
                std::mem::replace(&mut ch.pivot_source, new_link),
            );
            if collect_links {
                linked_charts.push(sheetcore::undo::PivotChartData {
                    hidden_categories,
                    sheet_id,
                    chart_id: ch.uid.raw(),
                    before,
                    after: (ch.source_range.clone(), ch.series.clone(), ch.pivot_source.clone()),
                });
            }
            ch.content_dirty = true;
            self.wb.sheets[si].charts_dirty = true;
        }

        (linked_charts, dropped_filter)
    }

    /// 删除指定透视表（清除单元格 + 标记移除导入部件 + 支持 Ctrl+Z 撤销）。
    pub(crate) fn delete_pivot_by_id(&mut self, pivot_id: u64) {
        if self.edit_blocked() || !self.require_committed_pivot(pivot_id) {
            return;
        }
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            return;
        };
        let target_sheet = self.wb.pivots[pidx].target_sheet;
        let rect = self.wb.pivots[pidx].rect;
        if let Err(reason) = self.check_pivot_write(target_sheet, rect) {
            self.status = reason;
            return;
        }
        let name = self.wb.pivots[pidx].name.clone();
        let pivots_before = self.wb.pivots.clone();
        let removed_before = self.wb.pivots_removed_parts.clone();
        let before_cells = capture_rect_cells(&self.wb.sheets[target_sheet], rect);
        {
            let sh = &mut self.wb.sheets[target_sheet];
            for r in rect.0..=rect.2 {
                for c in rect.1..=rect.3 {
                    sh.remove(r, c);
                    sh.set_style(r, c, 0);
                }
            }
            sh.styles_dirty = true;
        }
        let removed = self.wb.pivots.remove(pidx);
        removed.last_meta.remove_label_merges(&mut self.wb.sheets[target_sheet]);
        if let Some(part) = removed.imported_part {
            self.wb.pivots_removed_parts.push(part);
        }
        let target_sheet_name = self.wb.sheets[target_sheet].name.clone();
        let mut linked_charts = Vec::new();
        // Only the names are needed while detaching charts. Keep the external
        // caches and defined names out of the mutable sheet traversal.
        let external_names: Vec<_> = self.wb.links.iter().map(|link| link.file_name()).collect();
        for sh in &mut self.wb.sheets {
            for ch in &mut sh.charts {
                let matches = pivot_source_matches(
                    &ch.pivot_source, external_names.iter(), &target_sheet_name, &name,
                );
                if matches {
                    let before = (
                        ch.source_range.clone(),
                        ch.series.clone(),
                        std::mem::take(&mut ch.pivot_source),
                    );
                    linked_charts.push(sheetcore::undo::PivotChartData {
                        hidden_categories: None,
                        sheet_id: sh.identity,
                        chart_id: ch.uid.raw(),
                        before,
                        after: (ch.source_range.clone(), ch.series.clone(), String::new()),
                    });
                    ch.content_dirty = true;
                    sh.charts_dirty = true;
                }
            }
        }
        let deltas = build_rect_deltas(
            target_sheet,
            &before_cells,
            &self.wb.sheets[target_sheet],
            rect,
        );
        self.commit_pivot_tx(
            format!("删除透视表「{name}」"),
            (self.sheet_idx, self.sel.0, self.sel.1),
            PivotUndoEdit {
                relocation: None,
                target_sheet,
                inserted_sheets: Vec::new(),
                linked_charts,
                deltas,
                col_widths: Vec::new(),
                pivots_before,
                pivots_after: self.wb.pivots.clone(),
                removed_before,
                removed_after: self.wb.pivots_removed_parts.clone(),
            },
        );
        if self.pivot_edit_refused() {
            return;
        }
        if self.pivot_ui.active_pivot_id == Some(pivot_id) {
            self.pivot_ui.active_pivot_id = None;
            self.pivot_ui.sidebar_pinned = false;
            self.close_non_ai_sidebar(
                crate::app_state::RightSidebarSlot::PivotFields,
                crate::app_state::CloseReason::Preempted,
            );
        }
        if self.pivot_ui.sidebar_dismissed_id == Some(pivot_id) {
            self.pivot_ui.sidebar_dismissed_id = None;
        }
        if self.pivot_ui.change_source.as_ref().is_some_and(|d| d.pivot_id == pivot_id) {
            self.pivot_ui.change_source = None;
        }
        if self.pivot_ui.options_pivot_id == Some(pivot_id) {
            self.pivot_ui.options_pivot_id = None;
            self.pivot_ui.options_draft = None;
        }
        if self.pivot_ui.slicer_picker_pivot_id == Some(pivot_id) {
            self.pivot_ui.slicer_picker_pivot_id = None;
            self.pivot_ui.slicer_picker_checked.clear();
        }
        if self.pivot_ui.calc_field_dialog.as_ref().is_some_and(|d| d.pivot_id == pivot_id) {
            self.pivot_ui.calc_field_dialog = None;
        }
        if self.pivot_ui.calc_item_dialog.as_ref().is_some_and(|d| d.pivot_id == pivot_id) {
            self.pivot_ui.calc_item_dialog = None;
        }
        if self.pivot_ui.solve_order_dialog.as_ref().is_some_and(|d| d.pivot_id == pivot_id) {
            self.pivot_ui.solve_order_dialog = None;
        }
        if self.pivot_ui.slicer_settings_dialog.as_ref().is_some_and(|d| d.pivot_id == pivot_id) {
            self.pivot_ui.slicer_settings_dialog = None;
        }
        if self.pivot_ui.report_connections_dialog.as_ref().is_some_and(|d| d.host_pivot_id == pivot_id) {
            self.pivot_ui.report_connections_dialog = None;
        }
        self.pivot_ui.field_settings = None;
        self.pivot_ui.val_fmt_picker_open = false;
        self.pivot_ui.grid_filter = None;
        self.pivot_ui.drag = None;
        self.pivot_ui.profiles_cache = None;
        self.pivot_ui.clear_distinct_items_cache();
        self.pivot_ui.timeline_cache.clear();
        self.status = format!("已删除透视表「{name}」（可 Ctrl+Z 撤销）");
    }

    /// 供「插入图表」向导在透视表内自动识别透视图数据区与 `pivot_source` 联动串。
    pub(crate) fn pivot_chart_rect_and_source(
        &self,
        model: &PivotTableModel,
    ) -> Option<((u32, u32, u32, u32), String)> {
        if !pivot_has_fields(model) {
            return None;
        }
        let meta = &model.last_meta;
        let header = meta
            .row_kinds
            .iter()
            .rposition(|k| *k == PivotRowKind::Header)
            .or_else(|| {
                meta.row_kinds
                    .iter()
                    .position(|k| {
                        matches!(
                            k,
                            PivotRowKind::Detail
                                | PivotRowKind::Subtotal(_)
                                | PivotRowKind::GrandTotal
                        )
                    })?
                    .checked_sub(1)
            })?;
        let rect = (
            model.rect.0 + header as u32,
            model.rect.1,
            model.rect.2.checked_sub(u32::from(
                meta.row_kinds.last() == Some(&PivotRowKind::GrandTotal),
            ))?,
            model.rect.3.checked_sub(
                meta.col_is_grand_total
                    .iter()
                    .rev()
                    .take_while(|&&v| v)
                    .count() as u32,
            )?,
        );
        if rect.2 <= rect.0 || rect.3 <= rect.1 {
            return None;
        }
        let sheet = self.wb.sheets.get(model.target_sheet)?;
        let book = self
            .wb
            .path
            .as_deref()
            .and_then(|p| p.file_name())
            .and_then(|v| v.to_str())
            .unwrap_or("");
        Some((rect, format_pivot_chart_source(book, &sheet.name, &model.name)))
    }

    /// 根据图表的 `pivot_source` 字符串反查对应的透视表下标，供透视图字段筛选按钮使用。
    pub(crate) fn find_pivot_for_chart_source(&self, pivot_source: &str) -> Option<usize> {
        if pivot_source.trim().is_empty() {
            return None;
        }
        let mut matches = self.wb.pivots.iter().enumerate().filter_map(|(i, p)| {
            let sheet = self.wb.sheets.get(p.target_sheet)?;
            pivot_source_matches(
                pivot_source, self.wb.links.iter().map(|link| link.file_name()), &sheet.name, &p.name,
            ).then_some(i)
        });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    /// 刷新当前透视表（或整簿全部透视表），兼顾新对象模型与旧兼容路径。
    pub(crate) fn refresh_pivots_modern(&mut self, all: bool) {
        if self.pivot_auto_refresh_blocked() {
            self.status = "工作簿正在同步或重算，请稍后刷新透视表".into();
            return;
        }
        if all {
            let ids: Vec<u64> = self.wb.pivots.iter().map(|p| p.id).collect();
            if ids.is_empty() {
                self.status = if self.wb.external_pivots.is_empty() {
                    "当前工作簿中没有数据透视表".into()
                } else {
                    "当前工作簿使用外部数据模型，请选中报表并在字段面板中执行 Excel 刷新".into()
                };
                return;
            }
            let count = ids.len();
            let mut errors = Vec::new();
            for id in ids {
                if !self.recompute_pivot_by_id_checked(id, "刷新全部透视表", true) {
                    errors.push(self.status.clone());
                }
            }
            self.status = if let Some(first) = errors.first() {
                format!("{} 个透视表中有 {} 个未能刷新。{first}", count, errors.len())
            } else if self.pivot_ui.bg_rx.is_some() {
                format!("正在刷新 {count} 个数据透视表…")
            } else {
                format!("已刷新 {count} 个数据透视表")
            };
            if !self.wb.external_pivots.is_empty() {
                self.status.push_str("。外部数据模型请在对应报表的字段面板中刷新");
            }
            return;
        }
        if let Some(idx) = self.pivot_at_focus() {
            let id = self.wb.pivots[idx].id;
            self.recompute_pivot_by_id(id, "刷新数据透视表", true);
        } else {
            self.status = "请先选中一个数据透视表".into();
        }
    }

    /// 同表透视表写回后，同步同表其它原本未过期的兄弟透视表 `last_source_rev`，
    /// 避免写透视表自身单元格推进 `cell_revision` 后造成虚假“源数据已更新”或双透视表互相循环刷新。
    fn sync_same_sheet_pivot_revs_after_write(
        &mut self,
        written_pivot_id: u64,
        target_sheet: usize,
        written_rect: Region,
        formats_before: SourceFormats,
        rev_before_write: u64,
        rev_after_write: u64,
    ) {
        let sheet = &self.wb.sheets[target_sheet];
        let formats_after = SourceFormats::capture(sheet, &self.wb.styles, self.wb.date_system);
        if rev_after_write == rev_before_write && formats_after == formats_before {
            return;
        }
        let target_identity = self.wb.sheets.get(target_sheet).map(|s| s.identity);
        let target_name = self.wb.sheets.get(target_sheet).map(|s| s.name.clone());
        for p in &mut self.wb.pivots {
            if p.id == written_pivot_id || p.last_source_rev != rev_before_write {
                continue;
            }
            let sourced_from_target = match (p.source_sheet_id, target_identity) {
                (Some(sid), Some(tid)) => sid == tid,
                _ => target_name
                    .as_deref()
                    .is_some_and(|n| p.source_sheet.eq_ignore_ascii_case(n)),
            };
            if sourced_from_target && !rect_overlaps(written_rect, pivot_source_watch_rect(p)) {
                p.last_source_rev = rev_after_write;
                // Only advance a sibling that was fresh before this write.
                // A pending format change in its own source must still refresh.
                if p.last_meta.source_formats.is_some_and(|old| old == formats_before) {
                    p.last_meta.source_formats = Some(formats_after);
                }
            }
        }
    }

    /// 若同表存在依赖本表源区的透视表且本表含公式，在重算下游公式（如同表 `GETPIVOTDATA`）前记录各源区公式摘要。
    fn capture_same_sheet_source_digests(
        &self,
        target_sheet: usize,
        expected_rev: u64,
    ) -> Vec<(u64, Region, u64)> {
        let Some(sh) = self.wb.sheets.get(target_sheet) else {
            return Vec::new();
        };
        if !sh.has_formulas() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for p in &self.wb.pivots {
            if p.last_source_rev == expected_rev && self.source_sheet_index_of(p) == Some(target_sheet) {
                let watch = pivot_source_watch_rect(p);
                out.push((p.id, watch, source_formula_digest(sh, watch)));
            }
        }
        out
    }

    /// 透视表写回后若下游公式重算仅改动了源区外的公式格（如本表 `GETPIVOTDATA`），同步推进 `last_source_rev`，
    /// 防止触发虚假刷新提示或无限自动刷新循环。
    fn sync_same_sheet_pivot_revs_after_recalc(
        &mut self,
        target_sheet: usize,
        rev_before_recalc: u64,
        digests: &[(u64, Region, u64)],
    ) {
        if digests.is_empty() {
            return;
        }
        let Some(sh) = self.wb.sheets.get(target_sheet) else {
            return;
        };
        let rev_after_recalc = sh.cell_revision();
        if rev_after_recalc == rev_before_recalc {
            return;
        }
        for &(pid, watch, before_digest) in digests {
            if source_formula_digest(sh, watch) == before_digest
                && let Some(p) = self.wb.pivots.iter_mut().find(|p| p.id == pid)
                && p.last_source_rev == rev_before_recalc
            {
                p.last_source_rev = rev_after_recalc;
            }
        }
    }

    pub(crate) fn pivot_auto_refresh_blocked(&self) -> bool {
        (self.is_collab_guest() && !self.doc.collab.joined_doc && !self.doc.collab.room_lost)
            || self.net.as_ref().is_some_and(crate::net::Net::pending_structure)
            || self.doc.calc.deps_pending
            || self.closing_document(self.doc_uid)
    }

    fn is_pivot_sync_deferred_guest(&self) -> bool {
        !self.doc.collab.room_lost
            && self
                .net
                .as_ref()
                .is_some_and(|n| !n.hosting && n.is_live() && n.supports_pivot_sync())
    }

    fn pivot_auto_refresh_debounce_remaining(&self) -> Option<std::time::Duration> {
        const PIVOT_AUTO_REFRESH_DEBOUNCE: std::time::Duration =
            std::time::Duration::from_millis(200);
        let last_activity = match (self.tasks.last_edit, self.app.last_typing_input) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let elapsed = last_activity?.elapsed();
        (elapsed < PIVOT_AUTO_REFRESH_DEBOUNCE).then(|| PIVOT_AUTO_REFRESH_DEBOUNCE - elapsed)
    }

    /// P2：自动检测源表修改，若透视表开启了「自动刷新」则静默重算。
    pub(crate) fn tick_pivot_auto_refresh(&mut self) {
        self.tick_pivot_auto_refresh_with_ctx(None);
    }

    /// 带 GUI 上下文的自动刷新巡检：在连续录入期间将自动刷新防抖 200ms，
    /// 避免每次敲 Enter 立刻在 UI 线程重算透视表造成「打字慢半拍」。
    pub(crate) fn tick_pivot_auto_refresh_with_ctx(&mut self, ctx: Option<&egui::Context>) {
        if self.wb.document_signature_source.is_some() {
            self.tasks.refresh_pivots_on_open.clear();
            return;
        }
        if self.wb.pivots.is_empty() && self.tasks.refresh_pivots_on_open.is_empty() {
            return;
        }
        if self.editing.is_some()
            || self.pivot_ui.bg_rx.is_some()
            || self.pivot_auto_refresh_blocked()
            || self.doc.load.load_diag.as_ref().is_some_and(|d| d.has_fatal())
            || self.tasks.open_rx.is_some()
            || self.tasks.checking_open_formulas
        {
            return;
        }
        // Wait for initial shared-file collaboration discovery/join to settle before
        // running either `refresh_on_load` or `auto_refresh` pivots; otherwise mutating
        // the workbook during the async SMB probe marks `wb.dirty = true` and blocks
        // automatic joining.
        if self.net.is_none()
            && (self.doc.collab.pending_host_start.is_some()
                || self.doc.collab.awaiting_initial_discovery)
        {
            return;
        }
        if !self.tasks.refresh_pivots_on_open.is_empty() {
            if !self.doc.calc.manual_calc && !self.wb.calc_manual && self.tasks.recalc_pending() {
                return;
            }
            let ids = std::mem::take(&mut self.tasks.refresh_pivots_on_open);
            if !self.doc.collab.joined_doc && !self.doc.collab.in_snapshot {
                for id in ids {
                    self.recompute_pivot_by_id(id, "打开文件时刷新透视表", false);
                }
            }
            return;
        }
        // Connected `pivot_sync` guests defer automatic background refresh to the host
        // so host broadcasts a single authoritative `PivotSyncCommitted` (zero ping-pong).
        // Local, solo host, multi-user host, offline `room_lost` guests, and legacy `!pivot_sync`
        // guests run auto-refresh locally without restriction.
        if self.is_pivot_sync_deferred_guest() {
            return;
        }
        let mut to_refresh = Vec::new();
        for p in &self.wb.pivots {
            if !p.options.auto_refresh {
                continue;
            }
            if let Some(si) = self.source_sheet_index_of(p) {
                let sheet = &self.wb.sheets[si];
                let rev = AutoRefreshStamp::capture(
                    sheet.cell_revision(),
                    SourceFormats::capture(sheet, &self.wb.styles, self.wb.date_system),
                    self.wb.sheets.get(p.target_sheet),
                );
                if self.pivot_source_changed(p, sheet)
                    && self.pivot_ui.last_auto_check_rev.get(&p.id) != Some(&rev)
                    && self.check_pivot_write(p.target_sheet, p.rect).is_ok()
                {
                    to_refresh.push((p.id, rev));
                }
            }
        }
        if to_refresh.is_empty() {
            return;
        }
        if let Some(ctx) = ctx
            && let Some(rem) = self.pivot_auto_refresh_debounce_remaining()
        {
            ctx.request_repaint_after(rem);
            return;
        }
        for (id, rev) in to_refresh {
            self.pivot_ui.last_auto_check_rev.insert(id, rev);
            self.recompute_pivot_by_id(id, "源数据变动自动刷新透视表", false);
        }
    }

    fn poll_bg_drill_down(&mut self) {
        let Some(rx) = &self.pivot_ui.bg_drill_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(done) => {
                self.pivot_ui.bg_drill_rx = None;
                if done.doc_uid != self.doc_uid {
                    return;
                }
                let still_valid = self.doc_gen == done.doc_gen
                    && self.wb.coord_epoch() == done.coord_epoch
                    && self.wb.styles.len() == done.styles_len_before
                    && !self.pivot_definition_pending(done.model.id)
                    && self.wb.pivots.iter().find(|p| p.id == done.model.id).is_some_and(|p| {
                        same_pivot_settings(p, &done.model)
                            && p.last_meta == done.model.last_meta
                            && self.source_sheet_index_of(p).is_some_and(|index| {
                                let sh = self.wb.sheet(index);
                                sh.identity == done.source_id && sh.cell_revision() == done.source_rev
                                    && done.source.matches(&self.wb, sh, p, p.spec.source)
                            })
                    })
                    && !self.is_edit_blocked()
                    && self.pivot_new_sheet_unavailable_reason().is_none()
                    && !self
                        .wb
                        .sheets
                        .iter()
                        .any(|s| s.name.eq_ignore_ascii_case(&done.sh_name));
                if !still_valid {
                    self.status = crate::i18n::pick(
                        "工作簿在后台提取下钻明细期间已变更，请重试",
                        "Workbook changed while extracting drill-down details; please retry",
                    )
                    .into();
                    return;
                }
                self.pivot_ui.ready_bg_drill = Some(done);
                self.try_drill_down_pivot_at(u32::MAX, u32::MAX);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pivot_ui.bg_drill_rx = None;
            }
        }
    }

    fn legacy_pivot_insert_would_shift_sheets(&self, index: usize) -> bool {
        index < self.wb.sheets.len()
            && self.net.as_ref().is_some_and(|n| !n.hosting && !n.supports_pivot_sync())
    }

    /// 双击透视表数据/小计/总计格 → 自动新建明细工作表展示构成该数字的全部源记录。
    pub(crate) fn try_drill_down_pivot_at(&mut self, r: u32, c: u32) -> bool {
        let (ins_idx, prev_focus, sh_name, detail_sh, data_rows) =
            if let Some(done) = self.pivot_ui.ready_bg_drill.take() {
                if self.legacy_pivot_insert_would_shift_sheets(done.ins_idx) {
                    self.status = "当前主持人不支持同步透视明细插页，已保留原工作表顺序。".into();
                    return true;
                }
                self.wb.styles = done.styles;
                (
                    done.ins_idx,
                    done.prev_focus,
                    done.sh_name,
                    done.detail_sh,
                    done.data_rows,
                )
            } else {
                if self.external_pivot_at((r, c)).is_some() {
                    self.sel = (r, c);
                    return self.external_pivot_command("PivotDrillDown");
                }
                let Some(pidx) = self
                    .wb
                    .pivots
                    .iter()
                    .position(|p| p.contains_cell(self.sheet_idx, r, c))
                else {
                    return false;
                };
                if self.wb.pivots[pidx].last_meta.stale_grid {
                    self.status = crate::i18n::pick("数据透视表已过期，请先刷新再查看明细。", "Refresh this PivotTable before showing details.").into();
                    return true;
                }
                let Some(drill) = self.wb.pivots[pidx].last_meta.drill_filter_at(r, c) else {
                    return false;
                };
                // The visible total belongs to the last committed definition.
                if !self.require_committed_pivot(self.wb.pivots[pidx].id) {
                    return true;
                }
                if !self.wb.pivots[pidx].options.enable_drill {
                    self.status = "当前数据透视表已禁用“显示明细数据”（可在「数据透视表选项 → 数据」中开启）".into();
                    return true;
                }
                if self.edit_blocked() {
                    return true;
                }
                if let Some(reason) = self.pivot_new_sheet_unavailable_reason() {
                    self.status = reason.into();
                    return true;
                }
                if self.pivot_ui.bg_drill_rx.is_some() {
                    self.status = crate::i18n::pick(
                        "正在后台提取下钻明细，请稍候…",
                        "Extracting drill-down details in background…",
                    )
                    .into();
                    return true;
                }
                let model = self.wb.pivots[pidx].clone();
                let Some(src_idx) = self.source_sheet_index_of(&model) else {
                    self.status = format!("找不到源工作表「{}」，无法下钻明细", model.source_sheet);
                    return true;
                };
                // 生成合法且唯一的工作表名（Excel 限制 <= 31 字符且不含 \/?*[]:' 与控制字符）
                let clean_lbl: String = drill
                    .label
                    .chars()
                    .filter(|ch| !ch.is_control() && !matches!(ch, '\\' | '/' | '?' | '*' | '[' | ']' | ':' | '\''))
                    .take(18)
                    .collect();
                let clean_lbl = clean_lbl.trim();
                let base_name = if clean_lbl.is_empty() {
                    "透视明细".to_string()
                } else {
                    format!("明细-{clean_lbl}")
                };
                let mut sh_name: String = base_name.chars().take(31).collect();
                let mut seq = 2usize;
                while self
                    .wb
                    .sheets
                    .iter()
                    .any(|s| s.name.eq_ignore_ascii_case(&sh_name))
                {
                    let suffix = format!("({seq})");
                    let prefix: String = base_name
                        .chars()
                        .take(31usize.saturating_sub(suffix.chars().count()))
                        .collect();
                    sh_name = format!("{prefix}{suffix}");
                    seq += 1;
                }
                let ins_idx = self.sheet_idx + 1;
                if self.legacy_pivot_insert_would_shift_sheets(ins_idx) {
                    self.status = "当前主持人不支持同步透视明细插页，已保留原工作表顺序。".into();
                    return true;
                }
                let prev_focus = (self.sheet_idx, self.sel.0, self.sel.1);
                let source_rows = model.spec.source.2.saturating_sub(model.spec.source.0) as usize;
                if source_rows > 8_000 {
                    let doc_uid = self.doc_uid;
                    let doc_gen = self.doc_gen;
                    let coord_epoch = self.wb.coord_epoch();
                    let source_id = self.wb.sheets[src_idx].identity;
                    let source_rev = self.wb.sheets[src_idx].cell_revision();
                    let styles_len_before = self.wb.styles.len();
                    let ds = self.wb.date_system;
                    let src_snap = self.wb.sheets[src_idx].clone();
                    let mut styles_snap = self.wb.styles.clone();
                    let name_clone = sh_name.clone();
                    let (tx, rx) = std::sync::mpsc::channel();
                    let source = PivotSourceGuard::capture(&src_snap, &model, ds, &styles_snap);
                    self.pivot_ui.bg_drill_rx = Some(rx);
                    self.status = format!("正在后台提取下钻明细「{sh_name}」…");
                    let _ = crate::recalc_sched::bg_calc_worker_pool().submit(move || {
                        let (detail_sh, data_rows) = build_drill_down_sheet(
                            &src_snap,
                            &mut styles_snap,
                            ds,
                            &model,
                            &drill,
                            &name_clone,
                        );
                        let _ = tx.send(BgDrillDownDone {
                            model,
                            source,
                            doc_uid,
                            doc_gen,
                            coord_epoch,
                            source_id,
                            source_rev,
                            styles_len_before,
                            ins_idx,
                            prev_focus,
                            sh_name: name_clone,
                            detail_sh,
                            data_rows,
                            styles: styles_snap,
                        });
                    });
                    return true;
                }
                let src_snap = self.wb.sheets[src_idx].clone();
                let (detail_sh, data_rows) = build_drill_down_sheet(
                    &src_snap,
                    &mut self.wb.styles,
                    self.wb.date_system,
                    &model,
                    &drill,
                    &sh_name,
                );
                (ins_idx, prev_focus, sh_name, detail_sh, data_rows)
            };

        let pivots_before = self.wb.pivots.clone();
        let removed_before = self.wb.pivots_removed_parts.clone();
        let sheet_undo = detail_sh.clone();
        self.remember_sheet_view();
        if !sheetcore::sheet_ops::insert_sheet(&mut self.wb, ins_idx, detail_sh) {
            self.status = format!("下钻明细失败：无法创建工作表「{sh_name}」");
            return true;
        }
        self.interaction.selected_sheets.clear();
        self.clear_internal_clip();
        self.commit_pivot_tx(
            format!("下钻明细「{sh_name}」"),
            prev_focus,
            PivotUndoEdit {
                relocation: None,
                target_sheet: ins_idx,
                inserted_sheets: vec![(ins_idx, sheet_undo)],
                linked_charts: Vec::new(),
                deltas: Vec::new(),
                col_widths: Vec::new(),
                pivots_before,
                pivots_after: self.wb.pivots.clone(),
                removed_before,
                removed_after: self.wb.pivots_removed_parts.clone(),
            },
        );
        if self.pivot_edit_refused() {
            return true;
        }
        self.load_sheet_view(ins_idx);
        self.sel = (0, 0);
        self.sel_end = (0, 0);
        self.doc.view.extra_sel.clear();
        self.ensure_visible();
        self.status = format!("已下钻明细「{sh_name}」：共 {data_rows} 条源记录（可 Ctrl+Z 撤销）");
        true
    }

    /// 切换某个行/列分组前缀的折叠状态并立即重算。
    pub(crate) fn toggle_pivot_collapse(&mut self, pivot_id: u64, is_row: bool, path: Vec<String>) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            return;
        };
        let source = self.source_sheet_index_of(&self.wb.pivots[pidx]);
        self.capture_pivot_undo_before();
        let model = &mut self.wb.pivots[pidx];
        let (list, axes, fields) = if is_row {
            (&mut model.options.collapsed_rows, &model.spec.rows, &mut model.options.row_ext)
        } else {
            (&mut model.options.collapsed_cols, &model.spec.cols, &mut model.options.col_ext)
        };
        let Some(depth) = path.len().checked_sub(1) else { return };
        let Some(field) = fields.get_mut(depth) else { return };
        let native_fold = field.collapsed_items.iter().any(|k| member_matches(&path[depth], k));
        let matches_path = |actual: &[String], saved: &[String]| actual.len() == saved.len()
            && actual.iter().zip(saved).all(|(a, s)| member_matches(a, s));
        let collapsing = !native_fold && !list.iter().any(|saved| matches_path(&path, saved));
        if collapsing {
            if depth == 0 { list.push(path); } else { field.collapsed_items.push(path[depth].clone()); }
        } else {
            field.collapsed_items.retain(|k| !member_matches(&path[depth], k));
            let legacy: Vec<_> = list.iter().filter(|saved| **saved != path && matches_path(&path, saved)).cloned().collect();
            list.retain(|saved| !matches_path(&path, saved));
            if !legacy.is_empty() && let Some(si) = source && let Some(fields) = axes.get(..path.len()) {
                // An older caption may collapse both numeric 1 and text "1". Expanding one
                // retains its siblings, including members hidden by a current report filter.
                let sh = &self.wb.sheets[si];
                let (r, c, rr, cc) = model.spec.source;
                let mut seen_rows = std::collections::HashSet::new();
                let mut preserved = std::collections::BTreeSet::new();
                sheetcore::formula::with_date_system(self.wb.date_system, || {
                    for (pos, cell) in sh.iter_rect_views((r.saturating_add(1), c, rr, cc)) {
                        if matches!(cell.value().as_ref(), Value::Empty) || !seen_rows.insert(pos.row) { continue; }
                        let candidate: Vec<_> = fields.iter().map(|f|
                            sheetcore::pivot_engine::source_member_key(sh, &self.wb.styles, pos.row, f.col, &f.group)
                        ).collect();
                        if candidate != path && legacy.iter().any(|saved| matches_path(&candidate, saved)) {
                            preserved.insert(candidate);
                        }
                    }
                });
                preserved.retain(|sibling| !list.contains(sibling));
                list.extend(preserved);
            }
        }
        self.recompute_pivot_by_id(
            pivot_id,
            if collapsing { "折叠透视表分组" } else { "展开透视表分组" },
            true,
        );
    }

    /// 展开或折叠当前透视表的全部分组。
    pub(crate) fn pivot_expand_or_collapse_all(&mut self, collapse: bool) {
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        let pid = self.wb.pivots[pidx].id;
        self.pivot_expand_or_collapse_all_by_id(pid, collapse);
    }

    /// 按透视表 ID 展开或折叠全部分组（支持多级行/列字段，含无变化保护与只读/锁定校验）。
    pub(crate) fn pivot_expand_or_collapse_all_by_id(&mut self, pid: u64, collapse: bool) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        if !collapse {
            let m = &self.wb.pivots[pidx];
            if m.options.collapsed_rows.is_empty()
                && m.options.collapsed_cols.is_empty()
                && m.options
                    .row_ext
                    .iter()
                    .chain(&m.options.col_ext)
                    .all(|f| f.collapsed_items.is_empty())
            {
                self.status = crate::i18n::pick(
                    "当前透视表所有分组均已展开",
                    "All PivotTable groups are already expanded",
                )
                .into();
                return;
            }
            self.capture_pivot_undo_before();
            let opts = &mut self.wb.pivots[pidx].options;
            opts.collapsed_rows.clear();
            opts.collapsed_cols.clear();
            for f in opts.row_ext.iter_mut().chain(&mut opts.col_ext) {
                f.collapsed_items.clear();
            }
            self.recompute_pivot_by_id(pid, "展开透视表全部分组", true);
            return;
        }
        let row_n = self.wb.pivots[pidx].spec.rows.len();
        let col_n = self.wb.pivots[pidx].spec.cols.len();
        if row_n < 2 && col_n < 2 {
            self.status = crate::i18n::pick(
                "当前透视表为单级字段，无需折叠分组",
                "Single-level PivotTable has no groups to collapse",
            )
            .into();
            return;
        }
        let snap = Self::clone_pivot_light(&self.wb.pivots[pidx]);
        let mut new_row_paths: Vec<Vec<String>> = Vec::new();
        let mut new_row_inner: Vec<(usize, Vec<String>)> = Vec::new();
        for d in 0..row_n.saturating_sub(1) {
            let f = &snap.spec.rows[d];
            let items = self.distinct_items_for_col_arc(&snap, f.col, &f.group);
            if d == 0 {
                new_row_paths = items.iter().map(|it| vec![it.key.clone()]).collect();
            } else {
                new_row_inner.push((d, items.iter().map(|it| it.key.clone()).collect()));
            }
        }
        let mut new_col_paths: Vec<Vec<String>> = Vec::new();
        let mut new_col_inner: Vec<(usize, Vec<String>)> = Vec::new();
        for d in 0..col_n.saturating_sub(1) {
            let f = &snap.spec.cols[d];
            let items = self.distinct_items_for_col_arc(&snap, f.col, &f.group);
            if d == 0 {
                new_col_paths = items.iter().map(|it| vec![it.key.clone()]).collect();
            } else {
                new_col_inner.push((d, items.iter().map(|it| it.key.clone()).collect()));
            }
        }
        let cur = &self.wb.pivots[pidx];
        let unchanged = (row_n < 2
            || (cur.options.collapsed_rows == new_row_paths
                && cur
                    .options
                    .row_ext
                    .first()
                    .is_none_or(|e| e.collapsed_items.is_empty())
                && new_row_inner.iter().all(|(d, keys)| {
                    cur.options
                        .row_ext
                        .get(*d)
                        .is_some_and(|e| e.collapsed_items == *keys)
                })))
            && (col_n < 2
                || (cur.options.collapsed_cols == new_col_paths
                    && cur
                        .options
                        .col_ext
                        .first()
                        .is_none_or(|e| e.collapsed_items.is_empty())
                    && new_col_inner.iter().all(|(d, keys)| {
                        cur.options
                            .col_ext
                            .get(*d)
                            .is_some_and(|e| e.collapsed_items == *keys)
                    })));
        if unchanged {
            self.status = crate::i18n::pick(
                "当前透视表所有分组均已折叠",
                "All PivotTable groups are already collapsed",
            )
            .into();
            return;
        }
        self.capture_pivot_undo_before();
        self.wb.pivots[pidx].ensure_ext_synced();
        let opts = &mut self.wb.pivots[pidx].options;
        if row_n >= 2 {
            opts.collapsed_rows = new_row_paths;
            if let Some(ext0) = opts.row_ext.first_mut() {
                ext0.collapsed_items.clear();
            }
            for (d, keys) in new_row_inner {
                if let Some(ext) = opts.row_ext.get_mut(d) {
                    ext.collapsed_items = keys;
                }
            }
        }
        if col_n >= 2 {
            opts.collapsed_cols = new_col_paths;
            if let Some(ext0) = opts.col_ext.first_mut() {
                ext0.collapsed_items.clear();
            }
            for (d, keys) in new_col_inner {
                if let Some(ext) = opts.col_ext.get_mut(d) {
                    ext.collapsed_items = keys;
                }
            }
        }
        self.recompute_pivot_by_id(pid, "折叠透视表全部分组", true);
    }

    /// 按透视表 ID 与轴字段索引展开或折叠整个字段。
    pub(crate) fn pivot_expand_or_collapse_field_by_id(
        &mut self,
        pid: u64,
        is_row: bool,
        field_idx: usize,
        collapse: bool,
    ) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let axis_len = if is_row {
            self.wb.pivots[pidx].spec.rows.len()
        } else {
            self.wb.pivots[pidx].spec.cols.len()
        };
        if field_idx + 1 >= axis_len {
            self.status = crate::i18n::pick(
                "最内层字段没有可展开或折叠的下级项",
                "Innermost field has no child items to expand or collapse",
            )
            .into();
            return;
        }
        if collapse {
            let snap = Self::clone_pivot_light(&self.wb.pivots[pidx]);
            let f = if is_row {
                &snap.spec.rows[field_idx]
            } else {
                &snap.spec.cols[field_idx]
            };
            let keys: Vec<String> = self
                .distinct_items_for_col_arc(&snap, f.col, &f.group)
                .iter()
                .map(|it| it.key.clone())
                .collect();
            let cur = &self.wb.pivots[pidx];
            let (cur_ext, cur_paths) = if is_row {
                (cur.options.row_ext.get(field_idx), &cur.options.collapsed_rows)
            } else {
                (cur.options.col_ext.get(field_idx), &cur.options.collapsed_cols)
            };
            let has_path_at_lvl = cur_paths.iter().any(|p| p.len() == field_idx + 1);
            if cur_ext.is_some_and(|e| e.collapsed_items == keys) && !has_path_at_lvl {
                return;
            }
            self.capture_pivot_undo_before();
            self.wb.pivots[pidx].ensure_ext_synced();
            let opts = &mut self.wb.pivots[pidx].options;
            let (exts, paths) = if is_row {
                (&mut opts.row_ext, &mut opts.collapsed_rows)
            } else {
                (&mut opts.col_ext, &mut opts.collapsed_cols)
            };
            exts[field_idx].collapsed_items = keys;
            paths.retain(|p| p.len() != field_idx + 1);
            self.recompute_pivot_by_id(pid, "折叠整个字段", true);
        } else {
            let cur = &self.wb.pivots[pidx];
            let (cur_ext, cur_paths) = if is_row {
                (cur.options.row_ext.get(field_idx), &cur.options.collapsed_rows)
            } else {
                (cur.options.col_ext.get(field_idx), &cur.options.collapsed_cols)
            };
            let has_collapsed_items = cur_ext.is_some_and(|e| !e.collapsed_items.is_empty());
            let has_path_at_lvl = cur_paths.iter().any(|p| p.len() == field_idx + 1);
            if !has_collapsed_items && !has_path_at_lvl {
                return;
            }
            self.capture_pivot_undo_before();
            self.wb.pivots[pidx].ensure_ext_synced();
            let opts = &mut self.wb.pivots[pidx].options;
            let (exts, paths) = if is_row {
                (&mut opts.row_ext, &mut opts.collapsed_rows)
            } else {
                (&mut opts.col_ext, &mut opts.collapsed_cols)
            };
            exts[field_idx].collapsed_items.clear();
            paths.retain(|p| p.len() != field_idx + 1);
            self.recompute_pivot_by_id(pid, "展开整个字段", true);
        }
    }

    /// 按透视表 ID 将指定轴展开至 `target_depth` 级（0 = 仅显示最外层，axis_len-1 = 全部展开）。
    pub(crate) fn pivot_expand_to_level_by_id(
        &mut self,
        pid: u64,
        is_row: bool,
        target_depth: usize,
    ) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let axis_len = if is_row {
            self.wb.pivots[pidx].spec.rows.len()
        } else {
            self.wb.pivots[pidx].spec.cols.len()
        };
        if axis_len < 2 {
            return;
        }
        let target_depth = target_depth.min(axis_len - 1);
        let snap = Self::clone_pivot_light(&self.wb.pivots[pidx]);
        let collapsible_levels = axis_len - 1;
        let mut desired: Vec<Vec<String>> = Vec::with_capacity(collapsible_levels);
        for d in 0..collapsible_levels {
            if d < target_depth {
                desired.push(Vec::new());
            } else {
                let f = if is_row {
                    &snap.spec.rows[d]
                } else {
                    &snap.spec.cols[d]
                };
                let keys = self
                    .distinct_items_for_col_arc(&snap, f.col, &f.group)
                    .iter()
                    .map(|it| it.key.clone())
                    .collect();
                desired.push(keys);
            }
        }
        let cur = &self.wb.pivots[pidx];
        let (cur_exts, cur_paths) = if is_row {
            (&cur.options.row_ext, &cur.options.collapsed_rows)
        } else {
            (&cur.options.col_ext, &cur.options.collapsed_cols)
        };
        let unchanged = cur_paths.is_empty()
            && desired.iter().enumerate().all(|(d, keys)| {
                cur_exts
                    .get(d)
                    .is_some_and(|e| e.collapsed_items == *keys)
            });
        if unchanged {
            return;
        }
        self.capture_pivot_undo_before();
        self.wb.pivots[pidx].ensure_ext_synced();
        let opts = &mut self.wb.pivots[pidx].options;
        let (exts, paths) = if is_row {
            (&mut opts.row_ext, &mut opts.collapsed_rows)
        } else {
            (&mut opts.col_ext, &mut opts.collapsed_cols)
        };
        paths.clear();
        for (d, keys) in desired.into_iter().enumerate() {
            if let Some(ext) = exts.get_mut(d) {
                ext.collapsed_items = keys;
            }
        }
        self.recompute_pivot_by_id(pid, &format!("展开透视表至第 {} 级", target_depth + 1), true);
    }

    /// The ribbon and command dispatcher must agree, including keyboard and palette calls.
    pub(crate) fn pivot_chart_command_disabled_reason(&self, action: &str) -> Option<&'static str> {
        if self.interaction.selected_chart().is_none()
            || matches!(action, "PivotRefreshAll" | "PivotToggleGenerateGetPivotData")
        {
            return None;
        }
        let Some(report) = self.active_pivot() else {
            return Some(crate::i18n::pick(
                "找不到唯一关联的透视表，请先选中目标透视表",
                "Select a PivotTable. The chart has no unique linked report.",
            ));
        };
        if matches!(action, "PivotDrillDown" | "PivotGroupSelection" | "PivotGroupField"
            | "PivotUngroup" | "PivotActiveFieldSettings")
        {
            return Some(crate::i18n::pick("请先选中透视表中的目标单元格", "Select a PivotTable cell first."));
        }
        // Refresh and display/filter commands address the report by ID. Dialogs
        // and structural operations can also depend on the current sheet or view.
        if report.target_sheet != self.sheet_idx
            && !matches!(action, "PivotRefresh" | "PivotToggleAutoRefresh" | "PivotClearFilters"
                | "PivotToggleFieldHeaders" | "PivotToggleDrillButtons" | "PivotToggleChartFieldButtons"
                | "PivotExpandAll" | "PivotCollapseAll" | "PivotSelectReport"
                | "PivotSelectLabelsAndData" | "PivotSelectLabels" | "PivotSelectValues"
                | "PivotSelectMenu" | "PivotClearMenu" | "PivotName" | "PivotSourceRange")
        {
            return Some(crate::i18n::pick(
                "请先切换到关联透视表所在工作表",
                "Switch to the linked PivotTable's sheet first.",
            ));
        }
        None
    }

    /// 供「透视表分析 / 透视表设计」与右键菜单调用的快捷命令执行。
    pub(crate) fn run_pivot_command(&mut self, action: &str) -> bool {
        if let Some(reason) = self.pivot_chart_command_disabled_reason(action) {
            self.status = reason.into();
            return true;
        }
        // A chart can be selected while the old grid cursor is on an external report.
        if self.interaction.selected_chart().is_none() && self.external_pivot_command(action) {
            return true;
        }
        let pid_opt = self.active_pivot().map(|p| p.id);
        match action {
            "PivotRefresh" => {
                self.refresh_pivots_modern(false);
                true
            }
            "PivotRefreshAll" => {
                self.refresh_pivots_modern(true);
                true
            }
            "PivotFieldList" => {
                use crate::app_state::{CloseReason, RightSidebarSlot};
                if let Some(pid) = pid_opt {
                    self.pivot_ui.active_pivot_id = Some(pid);
                    if self.is_non_ai_sidebar_open(RightSidebarSlot::PivotFields) {
                        self.close_non_ai_sidebar(
                            RightSidebarSlot::PivotFields,
                            CloseReason::UserDismiss,
                        );
                    } else {
                        self.open_non_ai_sidebar(RightSidebarSlot::PivotFields);
                    }
                } else {
                    self.status = "请先选中一个数据透视表".into();
                }
                true
            }
            "PivotDrillDown" => {
                if !self.try_drill_down_pivot_at(self.sel.0, self.sel.1) {
                    self.status = "请先选中透视表中的数值汇总单元格再查看明细".into();
                }
                true
            }
            "PivotExpandAll" => {
                self.pivot_expand_or_collapse_all(false);
                true
            }
            "PivotCollapseAll" => {
                self.pivot_expand_or_collapse_all(true);
                true
            }
            "PivotChangeSource" => {
                if let Some(p) = self.active_pivot().cloned() {
                    self.open_pivot_change_source_dialog(p.id);
                } else if self.external_pivot_at(self.sel).is_some() {
                    self.status = "外部数据模型透视表暂不支持直接更改数据源，请在 Excel 中调整".into();
                } else {
                    self.status = "请先选中一个数据透视表".into();
                }
                true
            }
            "PivotOptionsDialog" => {
                if let Some(p) = self.active_pivot().cloned() {
                    self.open_pivot_options_dialog(p.id);
                } else {
                    self.status = "请先选中一个数据透视表".into();
                }
                true
            }
            "PivotCalcField" => {
                if let Some(p) = self.active_pivot().cloned() {
                    self.open_pivot_calc_field_dialog(p.id);
                } else {
                    self.status = "请先选中一个数据透视表".into();
                }
                true
            }
            "PivotCalcItem" => {
                if let Some(p) = self.active_pivot().cloned() {
                    self.open_pivot_calc_item_dialog(p.id);
                } else {
                    self.status = "请先选中一个数据透视表".into();
                }
                true
            }
            "PivotSolveOrder" => {
                if let Some(p) = self.active_pivot().cloned() {
                    self.open_pivot_solve_order_dialog(p.id);
                } else {
                    self.status = "请先选中一个数据透视表".into();
                }
                true
            }
            "PivotListFormulas" => {
                self.pivot_list_formulas();
                true
            }
            "PivotActiveFieldSettings" => {
                self.pivot_open_field_settings_at_sel();
                true
            }
            "PivotReportConnections" => {
                if let Some(p) = self.active_pivot().cloned() {
                    if let Some(sl) = p.options.slicers.first() {
                        self.open_pivot_report_connections_dialog(p.id, sl.id);
                    } else {
                        self.status = "当前透视表还没有切片器或日程表，请先插入后再配置报表连接".into();
                    }
                } else {
                    self.status = "请先选中一个数据透视表".into();
                }
                true
            }
            "PivotToggleChartFieldButtons" => {
                self.pivot_ui.hide_chart_field_buttons = !self.pivot_ui.hide_chart_field_buttons;
                self.status = if self.pivot_ui.hide_chart_field_buttons {
                    "已隐藏数据透视图字段筛选按钮".into()
                } else {
                    "已显示数据透视图字段筛选按钮".into()
                };
                true
            }
            "PivotChart" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(pivot) = self.active_pivot().cloned() {
                    let sheet = self.wb.sheet(pivot.target_sheet);
                    if let Err(reason) = pivot_chart_capacity(&pivot) {
                        self.status = reason.into();
                        return true;
                    }
                    let Some(mut chart) = pivot_chart(
                        &pivot,
                        sheet,
                        &self.wb.styles,
                        self.wb.date_system,
                        sheetcore::charts::ChartKind::Column,
                    ) else {
                        self.status = "请先添加透视表字段".into();
                        return true;
                    };
                    let book = self
                        .wb
                        .path
                        .as_deref()
                        .and_then(|p| p.file_name())
                        .and_then(|v| v.to_str())
                        .unwrap_or("");
                    chart.pivot_source = format_pivot_chart_source(book, &sheet.name, &pivot.name);
                    self.insert_chart_in_memory(chart);
                } else {
                    self.status = "请先选中数据透视表".into();
                }
                true
            }
            "PivotInsertSlicer" | "PivotTimeline" => {
                if self.edit_blocked() {
                    return true;
                }
                self.pivot_ui.timeline_picker = action == "PivotTimeline";
                if let Some(p) = self.active_pivot().cloned() {
                    self.pivot_ui.slicer_picker_pivot_id = Some(p.id);
                    self.pivot_ui.slicer_picker_checked = p
                        .options
                        .slicers
                        .iter()
                        .filter(|s| s.timeline == self.pivot_ui.timeline_picker)
                        .map(|s| s.col)
                        .collect();
                } else {
                    self.status = "请先新建或选中一个数据透视表".into();
                }
                true
            }
            "PivotShowFilterPages" => {
                if let Some(id) = pid_opt { self.open_pivot_filter_pages(id); }
                true
            }
            "PivotMove"
            | "PivotClearFields"
            | "PivotClearFilters"
            | "PivotSelectReport"
            | "PivotSelectLabelsAndData"
            | "PivotSelectLabels"
            | "PivotSelectValues" => {
                let Some(index) = self.active_pivot_index() else {
                    self.status = "请先选中要操作的数据透视表".into();
                    return true;
                };
                match action {
                    "PivotMove" => self.open_pivot_wizard(None, Some(index)),
                    "PivotSelectReport"
                    | "PivotSelectLabelsAndData"
                    | "PivotSelectLabels"
                    | "PivotSelectValues" => {
                        let target_si = self.wb.pivots[index].target_sheet;
                        if target_si != self.sheet_idx && !self.switch_sheet_view(target_si) {
                            self.status = "无法切换到关联透视表所在工作表".into();
                            return true;
                        }
                        let model = &self.wb.pivots[index];
                        let (r1, c1, r2, c2) = model.rect;
                        let meta = &model.last_meta;
                        let body_r1 = r1.saturating_add(meta.page_filter_rows);
                        let data_r1 = body_r1.saturating_add(meta.header_rows).min(r2);
                        let data_c1 = c1.saturating_add(meta.row_label_cols).min(c2);
                        let (sr1, sc1, sr2, sc2) = match action {
                            "PivotSelectLabelsAndData" => (body_r1.min(r2), c1, r2, c2),
                            "PivotSelectLabels" => {
                                let lbl_c2 = if meta.row_label_cols > 0 {
                                    c1.saturating_add(meta.row_label_cols - 1).min(c2)
                                } else {
                                    c1
                                };
                                (data_r1, c1, r2, lbl_c2)
                            }
                            "PivotSelectValues" => (data_r1, data_c1, r2, c2),
                            _ => (r1, c1, r2, c2),
                        };
                        self.interaction.nav_rect = None;
                        self.sel = (sr1, sc1);
                        self.sel_end = (sr2, sc2);
                        self.doc.view.extra_sel.clear();
                        self.doc.view.bump_extra_sel_rev();
                        self.clear_canvas_focus();
                        self.ensure_visible();
                    }
                    _ => self.clear_pivot_items(index, action == "PivotClearFields"),
                }
                true
            }
            "PivotDelete" => {
                if let Some(pid) = pid_opt {
                    self.delete_pivot_by_id(pid);
                }
                true
            }
            "PivotToggleAutoRefresh" => {
                if let Some(idx) = self.active_pivot_index() {
                    let next = !self.wb.pivots[idx].options.auto_refresh;
                    self.set_pivot_auto_refresh(idx, next);
                }
                true
            }
            "PivotToggleGenerateGetPivotData" => {
                self.app.prefs.generate_getpivotdata = !self.app.prefs.generate_getpivotdata;
                self.app.prefs.save();
                self.status = if self.app.prefs.generate_getpivotdata {
                    "已开启：点选透视表数值格时自动生成 GETPIVOTDATA 公式".into()
                } else {
                    "已关闭：点选透视表数值格时改用普通单元格引用".into()
                };
                true
            }
            "PivotToggleDrillButtons" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    let next = !self.wb.pivots[idx].options.show_drill;
                    self.wb.pivots[idx].options.show_drill = next;
                    self.recompute_pivot_by_id(pid, "切换 +/- 按钮显示", true);
                }
                true
            }
            "PivotToggleFieldHeaders" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    let next = !self.wb.pivots[idx].options.show_headers;
                    self.wb.pivots[idx].options.show_headers = next;
                    self.recompute_pivot_by_id(pid, "切换字段标题显示", true);
                }
                true
            }
            "PivotGroupSelection" => {
                self.pivot_group_selection();
                true
            }
            "PivotGroupField" => {
                self.pivot_open_group_dialog();
                true
            }
            "PivotUngroup" => {
                self.pivot_ungroup_active_field();
                true
            }
            "PivotToggleDataBars" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    let next = !self.wb.pivots[idx].options.show_data_bars;
                    self.wb.pivots[idx].options.show_data_bars = next;
                    self.recompute_pivot_by_id(pid, "切换透视表内置数据条", true);
                }
                true
            }
            "PivotToggleOutliers" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    let next = !self.wb.pivots[idx].options.highlight_outliers;
                    self.wb.pivots[idx].options.highlight_outliers = next;
                    self.recompute_pivot_by_id(pid, "切换透视表极值高亮", true);
                }
                true
            }
            "PivotLayoutCompact" | "PivotLayoutOutline" | "PivotLayoutTabular" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    self.wb.pivots[idx].options.report_layout = match action {
                        "PivotLayoutCompact" => ReportLayout::Compact,
                        "PivotLayoutOutline" => ReportLayout::Outline,
                        _ => ReportLayout::Tabular,
                    };
                    self.recompute_pivot_by_id(pid, "切换透视表报表布局", true);
                }
                true
            }
            "PivotRepeatLabels" | "PivotBlankLines" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    self.wb.pivots[idx].ensure_ext_synced();
                    let pid = self.wb.pivots[idx].id;
                    let opts = &mut self.wb.pivots[idx].options;
                    let label = if action == "PivotBlankLines" {
                        let enabled = !opts.row_ext.iter().any(|f| f.blank_line);
                        for f in &mut opts.row_ext { f.blank_line = enabled; }
                        "切换每项后的空行"
                    } else {
                        opts.repeat_labels = !opts.repeat_labels;
                        for f in opts.row_ext.iter_mut().chain(&mut opts.col_ext) { f.repeat_labels = opts.repeat_labels; }
                        "切换重复项目标签"
                    };
                    self.recompute_pivot_by_id(pid, label, true);
                }
                true
            }
            "PivotSubtotalsOff" | "PivotSubtotalsBottom" | "PivotSubtotalsTop" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    self.wb.pivots[idx].options.subtotal_pos = match action {
                        "PivotSubtotalsOff" => SubtotalPos::Off,
                        "PivotSubtotalsTop" => SubtotalPos::Top,
                        _ => SubtotalPos::Bottom,
                    };
                    self.recompute_pivot_by_id(pid, "调整透视表分类汇总", true);
                }
                true
            }
            "PivotGrandBoth" | "PivotGrandRow" | "PivotGrandCol" | "PivotGrandOff" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    let (rg, cg) = match action {
                        "PivotGrandBoth" => (true, true),
                        "PivotGrandRow" => (true, false),
                        "PivotGrandCol" => (false, true),
                        _ => (false, false),
                    };
                    self.wb.pivots[idx].options.row_grand_totals = rg;
                    self.wb.pivots[idx].options.col_grand_totals = cg;
                    self.recompute_pivot_by_id(pid, "调整透视表总计开关", true);
                }
                true
            }
            "PivotBandedRows" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    let next = !self.wb.pivots[idx].options.banded_rows;
                    self.wb.pivots[idx].options.banded_rows = next;
                    self.recompute_pivot_by_id(pid, "切换透视表镶边行", true);
                }
                true
            }
            "PivotBandedCols" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    let next = !self.wb.pivots[idx].options.banded_cols;
                    self.wb.pivots[idx].options.banded_cols = next;
                    self.recompute_pivot_by_id(pid, "切换透视表镶边列", true);
                }
                true
            }
            "PivotShowRowHeaders" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    let next = !self.wb.pivots[idx].options.show_row_headers;
                    self.wb.pivots[idx].options.show_row_headers = next;
                    self.recompute_pivot_by_id(pid, "切换透视表行标题", true);
                }
                true
            }
            "PivotShowColHeaders" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    let next = !self.wb.pivots[idx].options.show_col_headers;
                    self.wb.pivots[idx].options.show_col_headers = next;
                    self.recompute_pivot_by_id(pid, "切换透视表列标题", true);
                }
                true
            }
            "PivotStyleBlue"
            | "PivotStyleGreen"
            | "PivotStyleSlate"
            | "PivotStyleAmber"
            | "PivotStyleDark"
            | "PivotStyleMinimal" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    self.wb.pivots[idx].options.style_theme = match action {
                        "PivotStyleGreen" => PivotStyleTheme::Green,
                        "PivotStyleSlate" => PivotStyleTheme::Slate,
                        "PivotStyleAmber" => PivotStyleTheme::Amber,
                        "PivotStyleDark" => PivotStyleTheme::Dark,
                        "PivotStyleMinimal" => PivotStyleTheme::Minimal,
                        _ => PivotStyleTheme::Blue,
                    };
                    self.wb.pivots[idx].options.style_name = None;
                    self.recompute_pivot_by_id(pid, "切换透视表样式主题", true);
                }
                true
            }
            "PivotClearStyle" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    self.wb.pivots[idx].options.style_theme = PivotStyleTheme::Minimal;
                    self.wb.pivots[idx].options.style_name = Some(String::new());
                    self.recompute_pivot_by_id(pid, "清除透视表样式", true);
                }
                true
            }
            s if s.starts_with("PivotApplyStyle:") => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(name) = s.strip_prefix("PivotApplyStyle:")
                    && let Some(idx) = self.active_pivot_index()
                {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    self.wb.pivots[idx].options.style_name = Some(name.to_string());
                    self.wb.pivots[idx].options.style_theme =
                        PivotStyleTheme::from_ooxml_name(Some(name));
                    let label = PIVOT_STYLE_GALLERY
                        .iter()
                        .find(|p| p.ooxml_name.eq_ignore_ascii_case(name))
                        .map(|p| format!("应用透视表样式：{}", p.label))
                        .unwrap_or_else(|| format!("应用透视表样式：{name}"));
                    self.recompute_pivot_by_id(pid, &label, true);
                }
                true
            }
            _ => false,
        }
    }

    /// 供透视表右键菜单快速改值字段汇总方式或显示方式或排序。
    pub(crate) fn pivot_quick_set_agg(&mut self, agg: Agg) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let pid = self.wb.pivots[pidx].id;
        let rel_r = self.sel.0.saturating_sub(self.wb.pivots[pidx].anchor.0) as usize;
        let rel_c = self.sel.1.saturating_sub(self.wb.pivots[pidx].anchor.1) as usize;
        let ctx_vi = match self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1) {
            wps_interact::PivotCellContext::ValueCell { val_idx }
            | wps_interact::PivotCellContext::Header {
                val_idx: Some(val_idx),
                ..
            }
            | wps_interact::PivotCellContext::GrandTotal {
                val_idx: Some(val_idx),
                ..
            } => Some(val_idx),
            _ => None,
        };
        let raw_vi = ctx_vi.or_else(|| self.wb.pivots[pidx].last_meta.value_idx_at(rel_r, rel_c));
        if let Some(vi) = raw_vi
            && vi >= self.wb.pivots[pidx].spec.values.len()
        {
            self.status = "计算字段不支持直接更改汇总方式，请在「透视表选项」中修改公式".into();
            return;
        }
        let vi = raw_vi.unwrap_or(0);
        if vi < self.wb.pivots[pidx].spec.values.len() {
            let col = self.wb.pivots[pidx].spec.values[vi].col;
            let old_agg = self.wb.pivots[pidx].spec.values[vi].agg;
            if old_agg == agg {
                return;
            }
            let fname = self.field_header_name(&self.wb.pivots[pidx], col);
            self.capture_pivot_undo_before();
            let vf = &mut self.wb.pivots[pidx].spec.values[vi];
            vf.agg = agg;
            // 若用户未设置自定义名称或名称等于旧聚合默认名称，则清空以自动跟随新汇总方式；保留用户自定义名称
            let is_auto_label = vf.label.as_deref().is_none_or(|l| {
                l.is_empty()
                    || l == format!("{}:{}", sheetcore::pivot::agg_prefix(old_agg), fname)
                    || l == format!("{}:{}", old_agg.label(), fname)
            });
            if is_auto_label {
                vf.label = None;
            }
            self.recompute_pivot_by_id(pid, &format!("汇总方式改为{}", agg.label()), true);
        } else {
            self.status = "当前透视表还没有可调整的值字段".into();
        }
    }

    pub(crate) fn pivot_quick_set_show_as(&mut self, show_as: ShowAs) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let pid = self.wb.pivots[pidx].id;
        let rel_r = self.sel.0.saturating_sub(self.wb.pivots[pidx].anchor.0) as usize;
        let rel_c = self.sel.1.saturating_sub(self.wb.pivots[pidx].anchor.1) as usize;
        let ctx_vi = match self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1) {
            wps_interact::PivotCellContext::ValueCell { val_idx }
            | wps_interact::PivotCellContext::Header {
                val_idx: Some(val_idx),
                ..
            }
            | wps_interact::PivotCellContext::GrandTotal {
                val_idx: Some(val_idx),
                ..
            } => Some(val_idx),
            _ => None,
        };
        let raw_vi = ctx_vi.or_else(|| self.wb.pivots[pidx].last_meta.value_idx_at(rel_r, rel_c));
        if let Some(vi) = raw_vi
            && vi >= self.wb.pivots[pidx].spec.values.len()
        {
            self.status = "计算字段不支持直接更改值显示方式".into();
            return;
        }
        let vi = raw_vi.unwrap_or(0);
        if vi < self.wb.pivots[pidx].spec.values.len() {
            if self.wb.pivots[pidx].spec.values[vi].show_as == show_as {
                return;
            }
            self.capture_pivot_undo_before();
            self.wb.pivots[pidx].spec.values[vi].show_as = show_as;
            self.recompute_pivot_by_id(pid, &format!("值显示方式改为{}", show_as.label()), true);
        } else {
            self.status = "当前透视表还没有可调整的值字段".into();
        }
    }

    pub(crate) fn pivot_quick_sort(&mut self, mode: FieldSortMode) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let pid = self.wb.pivots[pidx].id;
        let n_vals = self.wb.pivots[pidx].spec.values.len()
            + self.wb.pivots[pidx].options.calc_fields.len();
        let cell_ctx = self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1);
        let rel_r = self.sel.0.saturating_sub(self.wb.pivots[pidx].anchor.0) as usize;
        let rel_c = self.sel.1.saturating_sub(self.wb.pivots[pidx].anchor.1) as usize;
        let clicked_vi = match &cell_ctx {
            wps_interact::PivotCellContext::ValueCell { val_idx }
            | wps_interact::PivotCellContext::Header {
                val_idx: Some(val_idx),
                ..
            }
            | wps_interact::PivotCellContext::GrandTotal {
                val_idx: Some(val_idx),
                ..
            } => (*val_idx < n_vals).then_some(*val_idx),
            _ => self.wb.pivots[pidx]
                .last_meta
                .value_idx_at(rel_r, rel_c)
                .filter(|&vi| vi < n_vals),
        };
        let resolved_mode = match mode {
            FieldSortMode::ValueDesc(_) => {
                if n_vals == 0 {
                    self.status = "当前透视表没有数值字段，无法按汇总值排序".into();
                    return;
                }
                FieldSortMode::ValueDesc(clicked_vi.unwrap_or(0))
            }
            FieldSortMode::ValueAsc(_) => {
                if n_vals == 0 {
                    self.status = "当前透视表没有数值字段，无法按汇总值排序".into();
                    return;
                }
                FieldSortMode::ValueAsc(clicked_vi.unwrap_or(0))
            }
            other => other,
        };
        let target: Option<(bool, usize)> = match cell_ctx {
            wps_interact::PivotCellContext::AxisLabel {
                is_row, field_idx, ..
            }
            | wps_interact::PivotCellContext::Header {
                is_row: Some(is_row),
                field_idx: Some(field_idx),
                ..
            } => Some((is_row, field_idx)),
            _ => value_sort_target(&self.wb.pivots[pidx], rel_r, rel_c),
        };
        let Some((is_row, fi)) = target else {
            self.status = "当前透视表没有可排序的行或列字段".into();
            return;
        };
        let already = if is_row {
            self.wb.pivots[pidx]
                .options
                .row_ext
                .get(fi)
                .is_some_and(|e| e.sort == resolved_mode)
        } else {
            self.wb.pivots[pidx]
                .options
                .col_ext
                .get(fi)
                .is_some_and(|e| e.sort == resolved_mode)
        };
        if already {
            return;
        }
        self.capture_pivot_undo_before();
        self.wb.pivots[pidx].ensure_ext_synced();
        if is_row {
            self.wb.pivots[pidx].options.row_ext[fi].sort = resolved_mode;
        } else {
            self.wb.pivots[pidx].options.col_ext[fi].sort = resolved_mode;
        }
        self.recompute_pivot_by_id(pid, &format!("透视表排序：{}", resolved_mode.label()), true);
    }

    // =========================================================================
    // 1. 「创建数据透视表」智能向导对话框
    // =========================================================================

    pub(crate) fn draw_pivot_create_wizard(&mut self, ctx: &egui::Context) {
        let Some(mut wiz) = self.pivot_ui.create_wizard.take() else {
            return;
        };
        let pal = theme::palette();
        let en = crate::i18n::is_en();

        // 拾取模式：收起为非模态悬浮条，放行工作表拖选与切换工作表标签
        if let Some(target) = wiz.pick_target {
            if self.interaction.grid_press.is_some() {
                wiz.pick_saw_grid_press = true;
            }
            if self.sheet_idx != wiz.pick_last_sheet {
                wiz.pick_last_sheet = self.sheet_idx;
                wiz.pick_last_sel = self.sel;
                wiz.pick_last_sel_end = self.sel_end;
                wiz.pick_saw_grid_press = false;
            }
            let cur_sh_name = self.wb.sheet(self.sheet_idx).name.clone();
            let preview_text = match target {
                PivotWizardPickTarget::Source => {
                    let sr = self.sel_rect();
                    let preview_rect = if sr.0 == sr.2 && sr.1 == sr.3 {
                        let reg = sheetcore::sort_filter::current_region(
                            self.wb.sheet(self.sheet_idx),
                            sr.0,
                            sr.1,
                        );
                        if reg.2 > reg.0 { reg } else { sr }
                    } else {
                        normalize_source_rect(self.wb.sheet(self.sheet_idx), sr)
                    };
                    format!(
                        "{}!{}:{}",
                        cur_sh_name,
                        cell_name(preview_rect.0, preview_rect.1),
                        cell_name(preview_rect.2, preview_rect.3)
                    )
                }
                PivotWizardPickTarget::Dest => {
                    format!("{}!{}", cur_sh_name, cell_name(self.sel.0, self.sel.1))
                }
            };
            let title = match target {
                PivotWizardPickTarget::Source => {
                    crate::i18n::pick("拾取透视表数据源", "Select PivotTable Data Source")
                }
                PivotWizardPickTarget::Dest => {
                    crate::i18n::pick("拾取透视表放置位置", "Select PivotTable Location")
                }
            };
            let mut bar_open = true;
            let mut finish_btn = false;
            let mut cancel_pick = false;
            let bar_out = ui_kit::window(ctx, title, if en { 480.0_f32 } else { 450.0_f32 })
                .collapsible(false)
                .resizable(false)
                .block_background(false)
                .anchor(Align2::CENTER_TOP, [0.0, 96.0])
                .open(&mut bar_open)
                .show(ctx, |ui| {
                    let tip = match target {
                        PivotWizardPickTarget::Source => crate::i18n::pick(
                            "在表格中拖选数据源区域（支持切换工作表），松开鼠标自动填入",
                            "Drag to select the data source range (you can switch sheets); release to fill automatically",
                        ),
                        PivotWizardPickTarget::Dest => crate::i18n::pick(
                            "在表格中点选透视表起始单元格（支持切换工作表），松开鼠标自动填入",
                            "Click the top-left cell for the PivotTable (you can switch sheets); release to fill automatically",
                        ),
                    };
                    ui.label(egui::RichText::new(tip).size(12.0).color(pal.text_weak));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(&preview_text)
                                .monospace()
                                .strong()
                                .color(pal.accent),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::secondary_button(ui, crate::i18n::pick("取消", "Cancel"))
                                .clicked()
                            {
                                cancel_pick = true;
                            }
                            if ui_kit::primary_button(ui, crate::i18n::pick("完成拾取", "Done"))
                                .clicked()
                            {
                                finish_btn = true;
                            }
                        });
                    });
                });
            let bar_rect = bar_out.map(|r| r.response.rect);
            let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            if cancel_pick || !bar_open || esc {
                wiz.pick_target = None;
                wiz.pick_saw_grid_press = false;
                if self.sheet_idx != wiz.orig_sheet_idx && wiz.orig_sheet_idx < self.wb.sheets.len() {
                    self.load_sheet_view(wiz.orig_sheet_idx);
                }
                self.sel = wiz.orig_sel;
                self.sel_end = wiz.orig_sel_end;
                self.pivot_ui.create_wizard = Some(wiz);
                return;
            }
            let released = ctx.input(|i| i.time) > wiz.pick_time
                && ctx.input(|i| i.pointer.any_released());
            let over_bar = ctx
                .input(|i| i.pointer.latest_pos())
                .is_some_and(|p| bar_rect.is_some_and(|r| r.contains(p)));
            let sel_changed = self.sheet_idx == wiz.pick_last_sheet
                && (self.sel != wiz.pick_last_sel || self.sel_end != wiz.pick_last_sel_end);
            if finish_btn || (released && !over_bar && (wiz.pick_saw_grid_press || sel_changed)) {
                match target {
                    PivotWizardPickTarget::Source => {
                        let picked_si = self.sheet_idx;
                        let sh = self.wb.sheet(picked_si);
                        let sr = self.sel_rect();
                        let rect = if sr.0 == sr.2 && sr.1 == sr.3 {
                            let reg = sheetcore::sort_filter::current_region(sh, sr.0, sr.1);
                            if reg.2 > reg.0 { reg } else { sr }
                        } else {
                            normalize_source_rect(sh, sr)
                        };
                        wiz.source_sheet_idx = picked_si;
                        wiz.source_sheet_name = sh.name.clone();
                        wiz.source_text = picked_source_label(sh, sr, rect);
                        self.sync_pivot_wizard_source(&mut wiz, true);
                        if self.sheet_idx != wiz.dest_sheet_idx
                            && wiz.dest_sheet_idx < self.wb.sheets.len()
                        {
                            self.load_sheet_view(wiz.dest_sheet_idx);
                        }
                        if self.sheet_idx == wiz.orig_sheet_idx {
                            self.sel = wiz.orig_sel;
                            self.sel_end = wiz.orig_sel_end;
                        }
                        self.status = if en {
                            format!(
                                "Selected data source {}!{}",
                                wiz.source_sheet_name, wiz.source_text
                            )
                        } else {
                            format!(
                                "已拾取数据源 {}!{}",
                                wiz.source_sheet_name, wiz.source_text
                            )
                        };
                    }
                    PivotWizardPickTarget::Dest => {
                        let picked_si = self.sheet_idx;
                        let (r, c) = self.sel;
                        wiz.dest_sheet_idx = picked_si;
                        wiz.dest_new_sheet = false;
                        wiz.dest_cell_text = cell_name(r, c);
                        wiz.dest_cell_manual = true;
                        wiz.error_msg = None;
                        self.status = if en {
                            format!(
                                "Selected destination {}!{}",
                                self.wb.sheet(picked_si).name,
                                wiz.dest_cell_text
                            )
                        } else {
                            format!(
                                "已拾取放置位置 {}!{}",
                                self.wb.sheet(picked_si).name,
                                wiz.dest_cell_text
                            )
                        };
                    }
                }
                wiz.pick_target = None;
                wiz.pick_saw_grid_press = false;
            }
            self.pivot_ui.create_wizard = Some(wiz);
            return;
        }

        let mut open = true;
        let mut confirm = false;
        let mut cancel = false;
        let mut source_text_changed = false;
        let mut source_sheet_switched: Option<usize> = None;
        let mut preset_changed = false;
        let mut start_pick: Option<PivotWizardPickTarget> = None;

        let sheet_names: Vec<String> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        let dest_si_clamped = wiz.dest_sheet_idx.min(sheet_names.len().saturating_sub(1));
        let dest_sheet_name = sheet_names
            .get(dest_si_clamped)
            .cloned()
            .unwrap_or_else(|| "Sheet1".into());

        let preset_title_text = |title: &str| -> String {
            if !en {
                return title.to_string();
            }
            if let Some(d1) = title.strip_prefix("按「").and_then(|s| s.strip_suffix("」降序排行")) {
                format!("Rank by \"{d1}\" (Descending)")
            } else if let Some(dt) = title.strip_prefix("按「").and_then(|s| s.strip_suffix("」月度趋势")) {
                format!("Monthly Trend by \"{dt}\"")
            } else if let Some(inner) = title.strip_prefix('「').and_then(|s| s.strip_suffix("」交叉透视"))
                && let Some((d1, d2)) = inner.split_once("」×「")
            {
                format!("\"{d1}\" × \"{d2}\" Cross-Tab")
            } else if let Some(first) = title.strip_prefix("按「").and_then(|s| s.strip_suffix("」频次统计")) {
                format!("Frequency Count by \"{first}\"")
            } else {
                title.to_string()
            }
        };
        let preset_subtitle_text = |subtitle: &str| -> String {
            if !en {
                return subtitle.to_string();
            }
            if let Some(v1) = subtitle.strip_suffix(" 求和 + 占比 + 格内数据条") {
                format!("Sum of {v1} + % of Total + In-cell Data Bars")
            } else if let Some((dt, rest)) = subtitle.split_once(" 按月 × ")
                && let Some((cf, v1)) = rest.split_once(" 交叉分析 ")
            {
                format!("{dt} (Monthly) × {cf} Cross-Tab of {v1}")
            } else if let Some((dt, rest)) = subtitle.split_once(" 按月汇总 ")
                && let Some(v1) = rest.strip_suffix(" 与环比趋势")
            {
                format!("Monthly {v1} summary & trend by {dt}")
            } else if let Some(v1) = subtitle.strip_prefix("按 ").and_then(|s| s.strip_suffix(" 汇总，行列总计一览")) {
                format!("Summarized by {v1} with row & column grand totals")
            } else if subtitle == "统计各类别出现次数并降序排列" {
                "Count occurrences per category (descending)".to_string()
            } else {
                subtitle.to_string()
            }
        };

        let creating = wiz.moving.is_none();
        let win_title = if creating {
            crate::i18n::pick("创建数据透视表", "Create PivotTable")
        } else {
            crate::i18n::pick("移动数据透视表", "Move PivotTable")
        };
        ui_kit::window(ctx, win_title, if en { 590.0_f32 } else { 540.0_f32 })
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::Grid::new("pivot_wiz_grid")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            if creating {
                                ui.label(crate::i18n::pick("源工作表", "Source Sheet"));
                                ui.horizontal(|ui| {
                                    let cur_src_name = sheet_names
                                        .get(wiz.source_sheet_idx)
                                        .cloned()
                                        .unwrap_or_else(|| wiz.source_sheet_name.clone());
                                    ui_kit::combo_box_custom(
                                        ui,
                                        "pivot_wiz_src_sheet",
                                        &cur_src_name,
                                        136.0,
                                        |ui, close| {
                                            for (si, name) in sheet_names.iter().enumerate() {
                                                if ui_kit::combo_option_row(
                                                    ui,
                                                    name,
                                                    wiz.source_sheet_idx == si,
                                                    124.0,
                                                )
                                                .clicked()
                                                {
                                                    if wiz.source_sheet_idx != si {
                                                        source_sheet_switched = Some(si);
                                                    }
                                                    *close = true;
                                                }
                                            }
                                        },
                                    );
                                    if wiz.has_source {
                                        let rows_cnt = wiz.source_rect.2.saturating_sub(wiz.source_rect.0);
                                        let cols_cnt = wiz.source_rect.3.saturating_sub(wiz.source_rect.1) + 1;
                                        let dim_text = if en {
                                            format!("({rows_cnt} rows × {cols_cnt} cols)")
                                        } else {
                                            format!("（共 {rows_cnt} 行 × {cols_cnt} 列）")
                                        };
                                        ui.label(
                                            egui::RichText::new(dim_text).color(pal.text_weak),
                                        );
                                    } else {
                                        ui.label(
                                            egui::RichText::new(crate::i18n::pick(
                                                "（未检测到数据表，请输入或拾取区域）",
                                                "(No data table detected; enter or select a range)",
                                            ))
                                            .size(11.0)
                                            .color(pal.warn_fg),
                                        );
                                    }
                                });
                                ui.end_row();

                                ui.label(crate::i18n::pick("数据区域", "Table/Range"));
                                ui.horizontal(|ui| {
                                    let resp = ui_kit::singleline_input(
                                        ui,
                                        &mut wiz.source_text,
                                        155.0,
                                        crate::i18n::pick("如 A1:F20", "e.g. A1:F20"),
                                    );
                                    if resp.changed() {
                                        source_text_changed = true;
                                    }
                                    if ui_kit::compact_button(
                                        ui,
                                        crate::i18n::pick("拾取", "Select"),
                                    )
                                    .on_hover_text(crate::i18n::pick(
                                        "在工作表中拖选数据源区域（支持切换工作表）",
                                        "Drag to select the data source range on a worksheet (sheet switching supported)",
                                    ))
                                    .clicked()
                                    {
                                        start_pick = Some(PivotWizardPickTarget::Source);
                                    }
                                    ui.checkbox(
                                        &mut wiz.auto_expand,
                                        crate::i18n::pick(
                                            "刷新时自动包含新增行",
                                            "Auto-include new rows on refresh",
                                        ),
                                    );
                                });
                                ui.end_row();
                            }
                            ui.label(crate::i18n::pick("放置位置", "Destination"));
                            ui.horizontal(|ui| {
                                let prev_new = wiz.dest_new_sheet;
                                ui.add_enabled_ui(self.pivot_new_sheet_unavailable_reason().is_none(), |ui| {
                                    ui.radio_value(
                                        &mut wiz.dest_new_sheet,
                                        true,
                                        crate::i18n::pick("新工作表", "New Worksheet"),
                                    );
                                });
                                ui.radio_value(
                                    &mut wiz.dest_new_sheet,
                                    false,
                                    crate::i18n::pick("现有工作表", "Existing Worksheet"),
                                );
                                if wiz.dest_new_sheet != prev_new {
                                    wiz.error_msg = None;
                                    if !wiz.dest_new_sheet {
                                        preset_changed = true;
                                    }
                                }
                            });
                            ui.end_row();

                            if !wiz.dest_new_sheet {
                                ui.label(crate::i18n::pick("起始位置", "Location"));
                                ui.horizontal(|ui| {
                                    if !wiz.dest_cell_text.contains('!') {
                                        ui.label(
                                            egui::RichText::new(format!("{dest_sheet_name}!"))
                                                .color(pal.text_weak),
                                        );
                                    }
                                    let resp = ui_kit::singleline_input(
                                        ui,
                                        &mut wiz.dest_cell_text,
                                        86.0,
                                        crate::i18n::pick("如 G1", "e.g. G1"),
                                    );
                                    if resp.changed() {
                                        wiz.dest_cell_manual = true;
                                        wiz.error_msg = None;
                                    }
                                    if ui_kit::compact_button(
                                        ui,
                                        crate::i18n::pick("拾取", "Select"),
                                    )
                                    .on_hover_text(crate::i18n::pick(
                                        "在工作表中点选放置透视表的起始单元格",
                                        "Click the top-left cell where the PivotTable will be placed",
                                    ))
                                    .clicked()
                                    {
                                        start_pick = Some(PivotWizardPickTarget::Dest);
                                    }
                                });
                                ui.end_row();
                            }

                            if creating {
                                ui.label(crate::i18n::pick("刷新方式", "Refresh"));
                                ui.checkbox(
                                    &mut wiz.auto_refresh,
                                    crate::i18n::pick(
                                        "源数据更改时自动刷新",
                                        "Auto-refresh when source data changes",
                                    ),
                                );
                                ui.end_row();
                            }
                        });

                    if creating {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(crate::i18n::pick("初始布局", "Initial Layout"));
                            let blank_lbl = crate::i18n::pick("空白数据透视表", "Blank PivotTable");
                            let selected = wiz
                                .selected_preset
                                .and_then(|i| wiz.presets.get(i))
                                .map_or_else(|| blank_lbl.to_string(), |preset| preset_title_text(&preset.title));
                            let mut picked_preset: Option<Option<usize>> = None;
                            let layout_w = if en { 300.0_f32 } else { 240.0_f32 };
                            ui_kit::combo_box_custom(
                                ui,
                                "pivot_wiz_layout",
                                &selected,
                                layout_w,
                                |ui, close| {
                                    if ui_kit::combo_option_row(
                                        ui,
                                        blank_lbl,
                                        wiz.selected_preset.is_none(),
                                        layout_w - 12.0_f32,
                                    )
                                    .clicked()
                                    {
                                        picked_preset = Some(None);
                                        *close = true;
                                    }
                                    for (i, preset) in wiz.presets.iter().enumerate() {
                                        let p_title = preset_title_text(&preset.title);
                                        let p_sub = preset_subtitle_text(&preset.subtitle);
                                        if ui_kit::combo_option_row(
                                            ui,
                                            &p_title,
                                            wiz.selected_preset == Some(i),
                                            layout_w - 12.0_f32,
                                        )
                                        .on_hover_text(p_sub)
                                        .clicked()
                                        {
                                            picked_preset = Some(Some(i));
                                            *close = true;
                                        }
                                    }
                                },
                            );
                            if let Some(p) = picked_preset
                                && wiz.selected_preset != p
                            {
                                wiz.selected_preset = p;
                                preset_changed = true;
                            }
                        });
                    }
                });
                let card_w = ui.available_width();

                if let Some(err) = &wiz.error_msg {
                    egui::Frame::NONE
                        .fill(pal.err_bg)
                        .stroke(Stroke::new(1.0_f32, pal.err_border()))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width((card_w - 22.0).max(200.0));
                            ui.label(egui::RichText::new(err).size(12.0).color(pal.err_fg));
                        });
                }

                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    crate::i18n::pick("确定", "OK"),
                    true,
                    crate::i18n::pick("取消", "Cancel"),
                );
                if ok_clicked {
                    confirm = true;
                }
                if cancel_clicked {
                    cancel = true;
                }
            });

        if let Some(new_si) = source_sheet_switched {
            wiz.source_sheet_idx = new_si;
            wiz.source_sheet_name = self.wb.sheet(new_si).name.clone();
            let (multi, single) = find_best_data_region_on_sheet(&self.wb, new_si);
            let picked = multi.or_else(|| {
                single.and_then(|r| {
                    let r2 = r.0.saturating_add(1).min(sheetcore::sync::MAX_ROWS - 1);
                    (r2 > r.0).then_some((r.0, r.1, r2, r.3))
                })
            });
            if let Some(r) = picked {
                wiz.source_text = pivot_source_label(self.wb.sheet(new_si), r);
                self.sync_pivot_wizard_source(&mut wiz, false);
            } else {
                wiz.source_text.clear();
                wiz.has_source = false;
                wiz.profiles.clear();
                wiz.presets.clear();
                wiz.selected_preset = None;
                wiz.error_msg = None;
                self.refresh_wizard_dest_if_auto(&mut wiz);
            }
        } else if source_text_changed {
            self.sync_pivot_wizard_source(&mut wiz, true);
        } else if preset_changed {
            self.refresh_wizard_dest_if_auto(&mut wiz);
        }

        if let Some(target) = start_pick {
            wiz.pick_target = Some(target);
            wiz.pick_time = ctx.input(|i| i.time);
            wiz.pick_saw_grid_press = false;
            wiz.pick_last_sheet = self.sheet_idx;
            wiz.pick_last_sel = self.sel;
            wiz.pick_last_sel_end = self.sel_end;
            self.status = match target {
                PivotWizardPickTarget::Source => crate::i18n::pick(
                    "请在表格中拖选数据源区域（支持切换工作表），松开鼠标自动填入",
                    "Drag to select the data source range on a worksheet (you can switch sheets); release to fill",
                )
                .into(),
                PivotWizardPickTarget::Dest => crate::i18n::pick(
                    "请在表格中点选放置透视表的起始单元格",
                    "Click the top-left cell for the PivotTable on a worksheet",
                )
                .into(),
            };
            self.pivot_ui.create_wizard = Some(wiz);
            return;
        }

        if confirm {
            if wiz.moving.is_none()
                && wiz.selected_preset.is_some()
                && let Ok((si, rect)) =
                    parse_pivot_source_text(&self.wb, wiz.source_sheet_idx, &wiz.source_text)
                && (wiz.profile_basis != Some(Self::pivot_profile_basis(self.wb.sheet(si)))
                    || wiz.source_rect != rect)
            {
                self.sync_pivot_wizard_source(&mut wiz, false);
                wiz.error_msg = Some(crate::i18n::pick(
                    "来源已变更，请重新选择推荐方案",
                    "The source changed. Please choose a recommendation again.",
                ).into());
                self.pivot_ui.create_wizard = Some(wiz);
                return;
            }
            match self.try_create_pivot_from_plan(&wiz, None) {
                Ok(()) => {}
                Err(reason) => {
                    self.status = reason.clone();
                    wiz.error_msg = Some(reason);
                    self.pivot_ui.create_wizard = Some(wiz);
                }
            }
        } else if !cancel && open {
            self.pivot_ui.create_wizard = Some(wiz);
        }
    }

    // =========================================================================
    // 2. 右侧可停靠「数据透视表字段」侧边栏（含搜索、画像悬停、真实拖拽四宫格）
    // =========================================================================

    pub(crate) fn sync_pivot_sidebar_selection(&mut self) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        let grid_focused = self.interaction.canvas_focus().is_grid();
        if let Some(pidx) = self.pivot_at_focus() {
            let pid = self.wb.pivots[pidx].id;
            if self.pivot_ui.active_pivot_id != Some(pid) {
                self.pivot_ui.active_pivot_id = Some(pid);
                self.pivot_ui.drag = None;
                self.pivot_ui.field_settings = None;
                self.pivot_ui.grid_filter = None;
                self.pivot_ui.field_search.clear();
                if grid_focused && self.pivot_ui.sidebar_dismissed_id != Some(pid) {
                    self.pivot_ui.sidebar_dismissed_id = None;
                    self.open_non_ai_sidebar(RightSidebarSlot::PivotFields);
                }
            }
        } else if !self.pivot_ui.sidebar_pinned || self.interaction.selected_chart().is_some() {
            if self.pivot_ui.active_pivot_id.is_some() {
                self.pivot_ui.field_search.clear();
                self.pivot_ui.drag = None;
                self.pivot_ui.field_settings = None;
                self.pivot_ui.grid_filter = None;
            }
            if self.interaction.selected_chart().is_some() || self.external_pivot_at(self.sel).is_none() {
                self.close_non_ai_sidebar(RightSidebarSlot::PivotFields, CloseReason::Preempted);
            }
            self.pivot_ui.active_pivot_id = None;
            // 离开透视表后解除单次关闭抑制，确保再次点击透视表时侧边栏稳定弹出
            self.pivot_ui.sidebar_dismissed_id = None;
        } else {
            self.pivot_ui.sidebar_dismissed_id = None;
            if let Some(aid) = self.pivot_ui.active_pivot_id
                && !self.wb.pivots.iter().any(|p| p.id == aid)
            {
                self.pivot_ui.sidebar_pinned = false;
                self.close_non_ai_sidebar(RightSidebarSlot::PivotFields, CloseReason::Preempted);
                self.pivot_ui.active_pivot_id = None;
            }
        }
        self.select_external_pivot();
        self.sync_contextual_ribbon_tab();
    }

    /// 显式点击表格单元格落入透视表时的侧边栏同步：
    /// 若侧边栏此前仅因图表设计器、画布对象或其它侧边栏互斥而被 `Preempted` 收起（非用户手动点 `×`），
    /// 即使光标仍停留在同一透视表内（含重复点击同一单元格），也应立即恢复展开。
    pub(crate) fn on_pivot_cell_clicked(&mut self) {
        use crate::app_state::RightSidebarSlot;
        self.sync_pivot_sidebar_selection();
        if !self.interaction.canvas_focus().is_grid() {
            return;
        }
        if let Some(pidx) = self.pivot_at_sel() {
            let pid = self.wb.pivots[pidx].id;
            if self.pivot_ui.sidebar_dismissed_id != Some(pid) {
                self.open_non_ai_sidebar(RightSidebarSlot::PivotFields);
            }
        } else if let Some(ext) = self.external_pivot_at(self.sel) {
            let key = (self.doc_uid, ext.part.clone());
            if self.pivot_ui.desktop.dismissed_table.as_ref() != Some(&key) {
                self.open_non_ai_sidebar(RightSidebarSlot::PivotFields);
            }
        }
    }

    /// 判断当前是否为原生透视表占据字段侧边栏。
    pub(crate) fn is_native_pivot_sidebar_open(&self) -> bool {
        self.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::PivotFields)
            && self.active_pivot_index().is_some()
    }

    /// 判断当前是否为外部数据模型透视表占据字段侧边栏。
    pub(crate) fn is_external_pivot_sidebar_open(&self) -> bool {
        self.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::PivotFields)
            && self.active_pivot_index().is_none()
            && self.external_pivot_at(self.sel).is_some()
    }

    /// Lightweight clone of a pivot table for per-frame sidebar/slicer UI without
    /// duplicating large `last_meta` vectors (`row_kinds`, `collapse_buttons`, `cell_contexts`).
    fn clone_pivot_light(src: &PivotTableModel) -> PivotTableModel {
        let mut light_meta = PivotGridMeta::default();
        light_meta.matched_row_count = src.last_meta.matched_row_count;
        PivotTableModel {
            id: src.id,
            name: src.name.clone(),
            source_sheet: src.source_sheet.clone(),
            source_sheet_id: src.source_sheet_id,
            target_sheet: src.target_sheet,
            anchor: src.anchor,
            rect: src.rect,
            spec: src.spec.clone(),
            options: src.options.clone(),
            last_source_rev: src.last_source_rev,
            imported_part: src.imported_part.clone(),
            imported_cache: src.imported_cache.clone(),
            source_name: src.source_name.clone(),
            modified: src.modified,
            preserved_formats_xml: src.preserved_formats_xml.clone(),
            preserved_cf_xml: src.preserved_cf_xml.clone(),
            preserved_chart_formats_xml: src.preserved_chart_formats_xml.clone(),
            last_meta: light_meta,
        }
    }

    pub(crate) fn draw_pivot_sidebar(&mut self, ctx: &egui::Context) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        self.poll_external_pivot_pending(ctx);
        self.sync_pivot_sidebar_selection();
        if !self.is_non_ai_sidebar_open(RightSidebarSlot::PivotFields) {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            if !self.draw_external_pivot(ctx) {
                self.close_non_ai_sidebar(RightSidebarSlot::PivotFields, CloseReason::Preempted);
            }
            return;
        };
        self.discard_stale_field_layout(pidx);
        let mut edit_model = self.pivot_field_layout(pidx);
        let pid = edit_model.id;
        let profiles = self.profiles_for_pivot(&edit_model);
        let source_idx = self.source_sheet_index_of(&edit_model);
        let value_captions = source_idx.map(|si| edit_model.value_captions(self.wb.sheet(si))).unwrap_or_default();
        let pal = theme::palette();

        let mut close_clicked = false;
        let mut dirty_label: Option<String> = None;
        let mut manual_refresh = false;
        let mut open_change_source = false;
        let mut open_options = false;
        let mut open_calc_field = false;
        let mut open_slicers = false;
        let mut create_chart = false;
        let mut open_timeline = false;
        let mut open_filter_req: Option<(PivotFilterTarget, Pos2)> = None;
        let mut defer_toggled: Option<bool> = None;
        let mut auto_refresh_toggled: Option<bool> = None;

        // 按 WPS「按数据源顺序 / 按 A 到 Z 排序」排布字段列表
        let mut display_profiles = profiles.clone();
        if edit_model.options.field_list_sort_az {
            display_profiles.sort_by(|a, b| {
                sheetcore::collate::sort_key(&a.name)
                    .cmp(&sheetcore::collate::sort_key(&b.name))
                    .then_with(|| a.col.cmp(&b.col))
            });
        }

        // 拖拽落点收集：记录四宫格屏幕矩形与各区芯片纵坐标中心，支持上下任意位置重排
        let mut zone_rects: [(PivotZone, Rect); 4] = [
            (PivotZone::Filter, Rect::NOTHING),
            (PivotZone::Col, Rect::NOTHING),
            (PivotZone::Row, Rect::NOTHING),
            (PivotZone::Value, Rect::NOTHING),
        ];
        let mut chip_mid_ys: [Vec<f32>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];

        let default_w = if self.pivot_ui.sidebar_layout == 1 { 420.0 } else { 326.0 };
        ui_kit::side_panel_card("pivot_field_sidebar", default_w, 280.0..=560.0)
            .with_header()
            .show(ctx, |ui, inner_w| {
                // 侧边栏支持拖拽字段到四宫格，禁用 Label 文字划选防止拖动时误选整片字段名（搜索框 TextEdit 不受影响）
                ui.style_mut().interaction.selectable_labels = false;
                let panel_rect = ui.max_rect();
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                let mut changed_label: Option<String> = None;
                let mut placement: Option<(PivotDragPayload, PivotZone, Option<usize>)> = None;
                let mut dropped_across_values = None;

                let layout_menu_id = egui::Id::new("pivot_sidebar_layout_menu");
                let layout_menu_pass = layout_menu_id.with("pass");
                let mut gear_anchor: Option<Rect> = None;

                let hdr_rect = ui_kit::side_panel_header(
                    ui,
                    crate::ui_icons::Icon::Pivot,
                    pal.accent_tint,
                    pal.accent_border(),
                    pal.brand_ink(),
                    crate::i18n::pick("透视表字段", "PivotTable Fields"),
                    None,
                    |ui| {
                        if ui_kit::close_icon_button(
                            ui,
                            crate::i18n::pick("关闭字段列表", "Close Field List"),
                        )
                        .clicked()
                        {
                            close_clicked = true;
                        }
                        // 矢量齿轮布局菜单按钮
                        let menu_open = ui.memory(|m| m.is_popup_open(layout_menu_id));
                        let (gr, gresp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
                        gear_anchor = Some(gr);
                        if gresp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let ghov = ui_kit::anim_hover(
                            ui.ctx(),
                            gresp.id.with("pgear"),
                            gresp.hovered() || menu_open,
                        );
                        let gbg = if menu_open || gresp.is_pointer_button_down_on() {
                            pal.pressed
                        } else {
                            ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, ghov)
                        };
                        if gbg != Color32::TRANSPARENT {
                            ui.painter().rect_filled(gr, 4.0, gbg);
                        }
                        crate::ui_icons::draw_mono(
                            ui.painter(),
                            gr.shrink(4.0),
                            crate::ui_icons::Icon::PivotOptions,
                            ui_kit::lerp_color(pal.text_weak, pal.text, ghov),
                        );
                        ui_kit::focus_ring(ui, &gresp, gr, 4.0);
                        ui_kit::a11y_name(
                            &gresp,
                            crate::i18n::pick("字段列表布局与选项", "Field list layout and options"),
                            true,
                            Some(menu_open),
                        );
                        if gresp
                            .on_hover_text(crate::i18n::pick(
                                "切换字段列表 5 种布局、排序方式与透视表选项",
                                "Switch field list layout, sort order, and PivotTable options",
                            ))
                            .clicked()
                        {
                            ui.memory_mut(|m| m.toggle_popup(layout_menu_id));
                            if !menu_open {
                                ui_kit::clear_popup_dismiss_pass(ui.ctx(), layout_menu_pass);
                            }
                        }

                        // 矢量刷新图标按钮
                        let (rr, rresp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
                        if rresp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let rhov =
                            ui_kit::anim_hover(ui.ctx(), rresp.id.with("pref"), rresp.hovered());
                        let rbg = if rresp.is_pointer_button_down_on() {
                            pal.pressed
                        } else {
                            ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, rhov)
                        };
                        if rbg != Color32::TRANSPARENT {
                            ui.painter().rect_filled(rr, 4.0, rbg);
                        }
                        crate::ui_icons::draw_mono(
                            ui.painter(),
                            rr.shrink(4.0),
                            crate::ui_icons::Icon::Refresh,
                            ui_kit::lerp_color(pal.text_weak, pal.text, rhov),
                        );
                        ui_kit::focus_ring(ui, &rresp, rr, 4.0);
                        ui_kit::a11y_name(
                            &rresp,
                            crate::i18n::pick("刷新透视表", "Refresh PivotTable"),
                            true,
                            None,
                        );
                        if rresp
                            .on_hover_text(crate::i18n::pick(
                                "立即刷新数据透视表",
                                "Refresh PivotTable now",
                            ))
                            .clicked()
                        {
                            manual_refresh = true;
                        }

                        // 固定侧边栏切换（窄宽或英文窄屏时切为紧凑矢量图钉，确保标题完整可读）
                        let pinned = self.pivot_ui.sidebar_pinned;
                        let compact_pin = inner_w < if crate::i18n::is_en() { 344.0 } else { 296.0 };
                        let pin_lbl = if pinned {
                            crate::i18n::pick("已固定", "Pinned")
                        } else {
                            crate::i18n::pick("固定", "Pin")
                        };
                        let (pr, presp, pg_opt) = if compact_pin {
                            let (r, resp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
                            (r, resp, None)
                        } else {
                            let pfont = if pinned {
                                ui_kit::medium_in(ui.ctx(), 11.0)
                            } else {
                                FontId::proportional(11.0)
                            };
                            let pg = ui
                                .painter()
                                .layout_no_wrap(pin_lbl.to_owned(), pfont, Color32::PLACEHOLDER);
                            let (r, resp) = ui.allocate_exact_size(
                                Vec2::new((pg.size().x + 12.0).max(36.0), 22.0),
                                Sense::click(),
                            );
                            (r, resp, Some(pg))
                        };
                        if presp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let phov = ui_kit::anim_hover(
                            ui.ctx(),
                            presp.id.with("ppin"),
                            !pinned && presp.hovered(),
                        );
                        let (pfill, pborder, pink) = if pinned {
                            (pal.accent_tint, pal.accent_border(), pal.accent)
                        } else {
                            (
                                ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, phov),
                                ui_kit::lerp_color(pal.chrome_separator(), pal.card_border, phov),
                                ui_kit::lerp_color(pal.text_weak, pal.text, phov),
                            )
                        };
                        ui.painter().rect(
                            pr,
                            4.0,
                            pfill,
                            Stroke::new(1.0_f32, pborder),
                            egui::StrokeKind::Inside,
                        );
                        if let Some(pg) = pg_opt {
                            let ppos = Align2::CENTER_CENTER
                                .anchor_size(pr.center(), pg.size())
                                .min;
                            ui.painter().galley_with_override_text_color(ppos, pg, pink);
                        } else {
                            crate::ui_icons::draw_mono(
                                ui.painter(),
                                pr.shrink(4.0),
                                crate::ui_icons::Icon::Pin,
                                pink,
                            );
                        }
                        ui_kit::focus_ring(ui, &presp, pr, 4.0);
                        ui_kit::a11y_name(&presp, pin_lbl, true, Some(pinned));
                        if presp
                            .on_hover_text(crate::i18n::pick(
                                "固定侧边栏（点选透视表外时不自动收起）",
                                "Pin sidebar (keep open when clicking outside the PivotTable)",
                            ))
                            .clicked()
                        {
                            self.pivot_ui.sidebar_pinned = !self.pivot_ui.sidebar_pinned;
                        }
                    },
                );

                // 布局与排序弹出菜单（自动夹紧在屏幕可视区内）
                if ui.memory(|m| m.is_popup_open(layout_menu_id))
                    && let Some(anchor) = gear_anchor
                {
                    let screen = ui.ctx().screen_rect();
                    let pop_w = (if crate::i18n::is_en() { 236.0_f32 } else { 204.0_f32 })
                        .min((screen.width() - 16.0).max(160.0));
                    let pos_x = anchor.left().clamp(
                        screen.left() + 4.0,
                        (screen.right() - pop_w - 4.0).max(screen.left() + 4.0),
                    );
                    let pos_y = (anchor.bottom() + 4.0)
                        .min((screen.bottom() - 260.0).max(screen.top() + 4.0));
                    let mut close_menu = false;
                    let area = egui::Area::new(layout_menu_id)
                        .order(egui::Order::Tooltip)
                        .fixed_pos(Pos2::new(pos_x, pos_y))
                        .constrain(true)
                        .show(ui.ctx(), |ui| {
                            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                                ui.set_min_width((pop_w - 12.0).max(150.0));
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick(
                                        "字段列表布局",
                                        "Field List Layout",
                                    ))
                                    .strong()
                                    .size(11.0)
                                    .color(pal.text_weak),
                                );
                                for &(idx, zh, en) in &[
                                    (0u8, "字段和区域上下堆叠", "Fields & Areas Stacked"),
                                    (1u8, "字段和区域并排 (2合1)", "Fields & Areas Side-by-Side"),
                                    (2u8, "仅字段部分", "Fields Section Only"),
                                    (3u8, "仅区域部分 (2×2)", "Areas Section Only (2×2)"),
                                    (4u8, "仅区域部分 (1×4)", "Areas Section Only (1×4)"),
                                ] {
                                    if ui
                                        .radio_value(
                                            &mut self.pivot_ui.sidebar_layout,
                                            idx,
                                            crate::i18n::pick(zh, en),
                                        )
                                        .clicked()
                                    {
                                        close_menu = true;
                                    }
                                }
                                ui.separator();
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick("字段排序", "Sort Fields"))
                                        .strong()
                                        .size(11.0)
                                        .color(pal.text_weak),
                                );
                                if ui
                                    .radio_value(
                                        &mut edit_model.options.field_list_sort_az,
                                        false,
                                        crate::i18n::pick(
                                            "按数据源顺序排序",
                                            "Sort in Data Source Order",
                                        ),
                                    )
                                    .changed()
                                {
                                    changed_label = Some("字段列表按数据源顺序排序".into());
                                    close_menu = true;
                                }
                                if ui
                                    .radio_value(
                                        &mut edit_model.options.field_list_sort_az,
                                        true,
                                        crate::i18n::pick("按 A 到 Z 排序", "Sort A to Z"),
                                    )
                                    .changed()
                                {
                                    changed_label = Some("字段列表按 A 到 Z 排序".into());
                                    close_menu = true;
                                }
                                ui.separator();
                                let row_w = (pop_w - 20.0).max(140.0);
                                if ui_kit::combo_option_row(
                                    ui,
                                    crate::i18n::pick("计算字段…", "Calculated Field…"),
                                    false,
                                    row_w,
                                )
                                .clicked()
                                {
                                    open_calc_field = true;
                                    close_menu = true;
                                }
                                if ui_kit::combo_option_row(
                                    ui,
                                    crate::i18n::pick(
                                        "数据透视表选项…",
                                        "PivotTable Options…",
                                    ),
                                    false,
                                    row_w,
                                )
                                .clicked()
                                {
                                    open_options = true;
                                    close_menu = true;
                                }
                            });
                        });
                    if close_menu
                        || ui_kit::should_dismiss_popup(
                            ui.ctx(),
                            layout_menu_pass,
                            &[anchor, area.response.rect],
                        )
                    {
                        ui.memory_mut(|m| m.close_popup());
                        ui_kit::clear_popup_dismiss_pass(ui.ctx(), layout_menu_pass);
                    }
                } else {
                    ui_kit::clear_popup_dismiss_pass(ui.ctx(), layout_menu_pass);
                }

                if let Some(mut body_ui) = ui_kit::side_panel_body(ui, panel_rect, hdr_rect) {
                    let body_rect = body_ui.max_rect();
                let inner_w = (body_rect.width() - 20.0).max(160.0);
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(&mut body_ui, |ui| {
                        ui.set_width(inner_w);
                        let subtitle = if crate::i18n::is_en() {
                            format!(
                                "{} · Source {}!{}:{} ({} rows)",
                                edit_model.name,
                                edit_model.source_sheet,
                                cell_name(edit_model.spec.source.0, edit_model.spec.source.1),
                                cell_name(edit_model.spec.source.2, edit_model.spec.source.3),
                                edit_model.last_meta.matched_row_count
                            )
                        } else {
                            format!(
                                "{} · 源 {}!{}:{}（{} 条匹配）",
                                edit_model.name,
                                edit_model.source_sheet,
                                cell_name(edit_model.spec.source.0, edit_model.spec.source.1),
                                cell_name(edit_model.spec.source.2, edit_model.spec.source.3),
                                edit_model.last_meta.matched_row_count
                            )
                        };
                        ui.horizontal(|ui| {
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui_kit::compact_button(
                                    ui,
                                    crate::i18n::pick("改源", "Source"),
                                )
                                .on_hover_text(crate::i18n::pick(
                                    "更改数据透视表的数据源区域或工作表",
                                    "Change the PivotTable data source range or worksheet",
                                ))
                                .clicked()
                                {
                                    open_change_source = true;
                                }
                                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&subtitle)
                                                .size(11.0)
                                                .color(pal.text_weak),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&subtitle);
                                });
                            });
                        });
                        ui.add_space(6.0);

                        let layout_mode = self.pivot_ui.sidebar_layout;
                        let show_fields_pane = matches!(layout_mode, 0 | 1 | 2);
                        let show_zones_pane = matches!(layout_mode, 0 | 1 | 3 | 4);
                        let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
                        if self.pivot_ui.drag_owner != Some(pid) {
                            self.pivot_ui.drag = None;
                        }
                        let is_dragging = self.pivot_ui.drag.is_some();
                        let mut open_settings_req: Option<FieldSettingsPopup> = None;

                        let total_vals_for_virtual =
                            edit_model.spec.values.len() + edit_model.options.calc_fields.len();
                        let show_val_in_col = total_vals_for_virtual >= 2
                            && edit_model.options.values_axis == ValuesAxis::Col;
                        let show_val_in_row = total_vals_for_virtual >= 2
                            && edit_model.options.values_axis == ValuesAxis::Row;
                        let val_col_slot = edit_model
                            .options
                            .values_pos
                            .unwrap_or(edit_model.spec.cols.len())
                            .min(edit_model.spec.cols.len());
                        let val_row_slot = edit_model
                            .options
                            .values_pos
                            .unwrap_or(edit_model.spec.rows.len())
                            .min(edit_model.spec.rows.len());
                        let virtual_label = format!(
                            "Σ {}",
                            crate::i18n::tr_dyn(&edit_model.options.data_caption)
                        );

                        // ---- 字段搜索框（仅在显示字段部分时展示）----
                        if show_fields_pane {
                            ui.horizontal(|ui| {
                                ui.set_width(inner_w);
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if !self.pivot_ui.field_search.is_empty()
                                        && ui_kit::close_icon_button(ui, crate::i18n::pick("清空搜索", "Clear search")).clicked()
                                    {
                                        self.pivot_ui.field_search.clear();
                                    }
                                    let edit_w = ui.available_width().max(60.0);
                                    let edit_id = ui.make_persistent_id("pivot_field_search");
                                    let _ = ui_kit::singleline_edit_with_id(
                                        ui, edit_id,
                                        &mut self.pivot_ui.field_search,
                                        |te| {
                                            te.desired_width(edit_w)
                                                .min_size(Vec2::new(edit_w, 24.0))
                                                .hint_text(crate::i18n::pick(
                                                    "搜索字段（勾选或拖入下方区域）…",
                                                    "Search fields (check or drag below)…",
                                                ))
                                        },
                                    );
                                });
                            });
                            ui.add_space(6.0);
                        }

                        let body_avail_h = (ui.available_height() - 56.0).max(120.0);
                        if layout_mode == 1 {
                            let col_gap = 8.0;
                            let left_w = ((inner_w - col_gap) * 0.44).floor().max(110.0);
                            let right_w = (inner_w - col_gap - left_w).floor().max(130.0);
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = col_gap;
                                ui.vertical(|ui| {
                                    ui.set_width(left_w);
                                    self.draw_sidebar_field_list(
                                        ui,
                                        left_w,
                                        body_avail_h,
                                        &display_profiles,
                                        source_idx,
                                        &mut edit_model,
                                        &mut placement,
                                        &mut changed_label,
                                        &mut open_calc_field,
                                        &mut open_filter_req,
                                    );
                                });
                                ui.vertical(|ui| {
                                    ui.set_width(right_w);
                                    self.draw_sidebar_drop_zones(
                                        ui,
                                        pid,
                                        right_w,
                                        body_avail_h,
                                        false,
                                        &profiles,
                                        &value_captions,
                                        &mut edit_model,
                                        is_dragging,
                                        pointer_pos,
                                        show_val_in_col,
                                        show_val_in_row,
                                        val_col_slot,
                                        val_row_slot,
                                        &virtual_label,
                                        &mut zone_rects,
                                        &mut chip_mid_ys,
                                        &mut placement,
                                        &mut changed_label,
                                        &mut open_settings_req,
                                        &mut open_filter_req,
                                    );
                                });
                            });
                        } else {
                            if show_fields_pane {
                                let list_h = if layout_mode == 2 {
                                    body_avail_h
                                } else {
                                    (body_avail_h * 0.36).clamp(96.0, 175.0)
                                };
                                self.draw_sidebar_field_list(
                                    ui,
                                    inner_w,
                                    list_h,
                                    &display_profiles,
                                    source_idx,
                                    &mut edit_model,
                                    &mut placement,
                                    &mut changed_label,
                                    &mut open_calc_field,
                                    &mut open_filter_req,
                                );
                                if show_zones_pane {
                                    ui.add_space(6.0);
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(crate::i18n::pick(
                                                "将字段拖到以下区域",
                                                "Drag fields between areas below",
                                            ))
                                            .size(11.0)
                                            .color(pal.text_weak),
                                        )
                                        .wrap(),
                                    );
                                    ui.add_space(4.0);
                                }
                            }
                            if show_zones_pane {
                                let zones_h = (ui.available_height() - 55.0).max(110.0);
                                self.draw_sidebar_drop_zones(
                                    ui,
                                    pid,
                                    inner_w,
                                    zones_h,
                                    layout_mode == 4,
                                    &profiles,
                                    &value_captions,
                                    &mut edit_model,
                                    is_dragging,
                                    pointer_pos,
                                    show_val_in_col,
                                    show_val_in_row,
                                    val_col_slot,
                                    val_row_slot,
                                    &virtual_label,
                                    &mut zone_rects,
                                    &mut chip_mid_ys,
                                    &mut placement,
                                    &mut changed_label,
                                    &mut open_settings_req,
                                    &mut open_filter_req,
                                );
                            }
                        }

                        if let Some(req) = open_settings_req {
                            self.pivot_ui.field_settings = Some(req);
                        }

                        if !is_dragging && self.pivot_ui.drag.is_some() {
                            self.pivot_ui.drag_owner = Some(pid);
                        }

                        // ---- 拖拽松手落点结算 ----
                        if let Some(payload) = self.pivot_ui.drag.clone() {
                            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                                self.pivot_ui.drag = None;
                            } else {
                                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                                // 绘制跟随鼠标的悬浮拖拽芯片
                                if let Some(pos) = pointer_pos {
                                    egui::Area::new(egui::Id::new("pivot_drag_ghost"))
                                        .order(egui::Order::Tooltip)
                                        .fixed_pos(pos + Vec2::new(10.0, 10.0))
                                        .interactable(false)
                                        .show(ctx, |ui| {
                                            egui::Frame::NONE
                                                .fill(pal.accent)
                                                .corner_radius(4.0)
                                                .inner_margin(egui::Margin::symmetric(8, 4))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        egui::RichText::new(&payload.label)
                                                            .color(pal.on_accent())
                                                            .strong()
                                                            .size(12.0),
                                                    );
                                                });
                                        });
                                }
                                let drop = pointer_pos.and_then(|pos| {
                                    let (zi, &(zone, rect)) = zone_rects.iter().enumerate()
                                        .find(|(_, (_, rect))| rect.contains(pos))?;
                                    let mids = &chip_mid_ys[zi];
                                    let at = mids.partition_point(|&y| y < pos.y);
                                    let y = match (at.checked_sub(1).and_then(|i| mids.get(i)), mids.get(at)) {
                                        (Some(&prev), Some(&next)) => (prev + next) / 2.0,
                                        (Some(&prev), None) => prev + 10.0,
                                        (None, Some(&next)) => next - 10.0,
                                        (None, None) => rect.top() + 22.0,
                                    }.clamp(rect.top() + 19.0, rect.bottom() - 4.0);
                                    ui.painter().hline((rect.left() + 5.0)..=(rect.right() - 5.0), y, Stroke::new(2.0_f32, pal.accent));
                                    Some((zone, at))
                                });
                                if ctx.input(|i| i.pointer.primary_released()) {
                                    let handoff_to_classic_grid = drop.is_none()
                                        && edit_model.options.classic_layout
                                        && pointer_pos.is_some_and(|p| {
                                            self.pivot_ui
                                                .last_grid_origin
                                                .is_some_and(|(_, _, _, vis)| vis.contains(p))
                                        });
                                    if let Some((zone, at)) = drop {
                                        if payload.source != PivotDragSource::ValuesVirtual {
                                            dropped_across_values = match zone {
                                                PivotZone::Col if show_val_in_col => Some(val_col_slot),
                                                PivotZone::Row if show_val_in_row => Some(val_row_slot),
                                                _ => None,
                                            };
                                        }
                                        placement = Some((payload, zone, Some(at)));
                                        self.pivot_ui.drag = None;
                                    } else if handoff_to_classic_grid {
                                        // 留给紧随其后的 `draw_pivot_grid_overlays` 结算经典网格拖放区
                                    } else {
                                        if let PivotDragSource::Zone(src_z, src_i) = payload.source
                                            && pointer_pos.is_some()
                                            && src_z.col_at(&edit_model, src_i) == Some(payload.col)
                                        {
                                            remove_from_zone(&mut edit_model, src_z, src_i);
                                            changed_label = Some(format!("拖出移除字段「{}」", payload.label));
                                        }
                                        self.pivot_ui.drag = None;
                                    }
                                } else if !ctx.input(|i| i.pointer.primary_down()) {
                                    self.pivot_ui.drag = None;
                                }
                            }
                        }

                        if let Some((payload, target, at)) = placement
                            && let Some(si) = source_idx
                        {
                            let changed = sheetcore::formula::with_date_system(self.wb.date_system, || {
                                if let (Some(slot), Some(boundary)) = (dropped_across_values, at) {
                                    fields::drop_around_values(&mut edit_model, &payload, target, boundary, slot, self.wb.sheet(si), &self.wb.styles)
                                } else {
                                    apply_field_drop(&mut edit_model, &payload, target, at, self.wb.sheet(si), &self.wb.styles)
                                }
                            });
                            if changed {
                                changed_label = Some(format!("调整字段「{}」", payload.label));
                            }
                        }

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);

                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .checkbox(
                                    &mut edit_model.options.defer_layout_update,
                                    crate::i18n::pick("延迟布局更新", "Defer Layout Update"),
                                )
                                .on_hover_text(crate::i18n::pick(
                                    "点「更新」一次应用字段布局的所有改动",
                                    "Click Update to apply all field layout changes at once",
                                ))
                                .changed()
                            {
                                defer_toggled = Some(edit_model.options.defer_layout_update);
                            }
                            let has_draft = self.pivot_ui.deferred_field_layouts.contains_key(&pid)
                                || changed_label.is_some();
                            if ui
                                .add_enabled_ui(
                                    edit_model.options.defer_layout_update && has_draft,
                                    |ui| {
                                        ui_kit::compact_button(
                                            ui,
                                            crate::i18n::pick("更新", "Update"),
                                        )
                                        .clicked()
                                    },
                                )
                                .inner
                            {
                                manual_refresh = true;
                            }
                            ui.menu_button(crate::i18n::pick("更多", "More"), |ui| {
                                ui.set_width(if crate::i18n::is_en() { 236.0 } else { 208.0 });
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                                    ui.label(
                                        egui::RichText::new(crate::i18n::pick("配色", "Theme"))
                                            .size(11.0)
                                            .color(pal.text_weak),
                                    );
                                    for th in PivotStyleTheme::ALL {
                                        let p = th.palette();
                                        let col = Color32::from_rgb(p.header_bg[0], p.header_bg[1], p.header_bg[2]);
                                        let active = edit_model.options.style_theme == *th;
                                        let (r, resp) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::click());
                                        ui.painter().rect_filled(r, 3.0, col);
                                        ui.painter().rect_stroke(
                                            r,
                                            3.0,
                                            Stroke::new(
                                                if active { 2.0 } else { 1.0_f32 },
                                                if active { pal.accent } else { pal.card_border },
                                            ),
                                            egui::StrokeKind::Inside,
                                        );
                                        if resp.on_hover_text(crate::i18n::tr(th.label())).clicked() {
                                            edit_model.options.style_theme = *th;
                                            edit_model.options.style_name = None;
                                            changed_label = Some(format!("切换主题：{}", th.label()));
                                        }
                                    }
                                });
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                    if ui_kit::compact_button(
                                        ui,
                                        crate::i18n::pick("切片器…", "Slicer…"),
                                    )
                                    .clicked()
                                    {
                                        open_slicers = true;
                                    }
                                    if ui_kit::compact_button(
                                        ui,
                                        crate::i18n::pick("透视图", "PivotChart"),
                                    )
                                    .clicked()
                                    {
                                        create_chart = true;
                                    }
                                    if ui_kit::compact_button(
                                        ui,
                                        crate::i18n::pick("日程表", "Timeline"),
                                    )
                                    .clicked()
                                    {
                                        open_timeline = true;
                                    }
                                });

                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    if ui
                                        .checkbox(
                                            &mut edit_model.options.show_data_bars,
                                            crate::i18n::pick("数据条", "Data Bars"),
                                        )
                                        .on_hover_text(crate::i18n::pick(
                                            "在数值列中绘制直观占比条",
                                            "Draw inline proportional bars in value columns",
                                        ))
                                        .changed()
                                    {
                                        changed_label = Some("切换内置数据条".into());
                                    }
                                    if ui
                                        .checkbox(
                                            &mut edit_model.options.row_grand_totals,
                                            crate::i18n::pick("行总计", "Row Totals"),
                                        )
                                        .changed()
                                    {
                                        changed_label = Some("切换行总计".into());
                                    }
                                    if ui
                                        .checkbox(
                                            &mut edit_model.options.col_grand_totals,
                                            crate::i18n::pick("列总计", "Col Totals"),
                                        )
                                        .changed()
                                    {
                                        changed_label = Some("切换列总计".into());
                                    }
                                });
                                if ui
                                    .checkbox(
                                        &mut edit_model.options.auto_refresh,
                                        crate::i18n::pick(
                                            "源数据更改时自动刷新",
                                            "Auto-refresh on source change",
                                        ),
                                    )
                                    .changed()
                                {
                                    auto_refresh_toggled = Some(edit_model.options.auto_refresh);
                                }
                            });
                        });
                    });
                }

                if let Some(lbl) = changed_label {
                    dirty_label = Some(lbl);
                }
            });
        if close_clicked {
            self.close_non_ai_sidebar(RightSidebarSlot::PivotFields, CloseReason::UserDismiss);
        }
        if let Some(defer) = defer_toggled {
            if !self.pivot_fields_edit_blocked(pidx)
                && let Some(slot) = self.wb.pivots.iter_mut().find(|p| p.id == pid)
            {
                if !defer && self.pivot_ui.deferred_field_layouts.contains_key(&pid) {
                    manual_refresh = true;
                } else {
                    slot.options.defer_layout_update = defer;
                }
            }
        }
        if let Some(enabled) = auto_refresh_toggled {
            self.set_pivot_auto_refresh(pidx, enabled);
        }
        if open_change_source {
            self.run_pivot_command("PivotChangeSource");
        }
        if open_options {
            self.run_pivot_command("PivotOptionsDialog");
        }
        if open_calc_field {
            self.open_pivot_calc_field_dialog(pid);
        }
        if open_timeline {
            self.run_pivot_command("PivotTimeline");
        }
        if create_chart {
            self.run_pivot_command("PivotChart");
        }
        if open_slicers {
            self.run_pivot_command("PivotInsertSlicer");
        }
        if let Some((target, pos)) = open_filter_req {
            self.open_pivot_grid_filter(pid, target, pos);
        }
        if let Some(lbl) = dirty_label {
            self.apply_pivot_field_layout(pidx, edit_model, &lbl, false);
        } else if manual_refresh && self.pivot_ui.deferred_field_layouts.contains_key(&pid) {
            self.apply_pivot_field_layout(pidx, edit_model, "更新透视表布局", true);
        } else if manual_refresh && !self.pivot_fields_edit_blocked(pidx) {
            self.recompute_pivot_by_id(pid, "更新透视表布局", true);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_sidebar_field_list(
        &mut self,
        ui: &mut egui::Ui,
        pane_w: f32,
        list_h: f32,
        profiles: &[FieldProfile],
        source_idx: Option<usize>,
        edit_model: &mut PivotTableModel,
        placement: &mut Option<(PivotDragPayload, PivotZone, Option<usize>)>,
        changed_label: &mut Option<String>,
        open_calc_field: &mut bool,
        open_filter_req: &mut Option<(PivotFilterTarget, Pos2)>,
    ) {
        let pal = theme::palette();
        ui_kit::dialog_list_frame(pal)
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                let list_w = (pane_w - 14.0).max(80.0);
                ui.set_min_width(list_w);
                ui.set_max_width(list_w);
                let base_widgets = ui.visuals().widgets.clone();
                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("pivot_field_list_scroll")
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.visuals_mut().widgets = base_widgets;
                        let q = self.pivot_ui.field_search.trim().to_lowercase();
                        for prof in profiles {
                            if !q.is_empty() && !prof.name.to_lowercase().contains(&q) {
                                continue;
                            }
                            let row_idx = edit_model.spec.rows.iter().position(|f| f.col == prof.col);
                            let col_idx = edit_model.spec.cols.iter().position(|f| f.col == prof.col);
                            let in_val = edit_model.spec.values.iter().any(|f| f.col == prof.col);
                            let flt_idx = edit_model.spec.filters.iter().position(|f| f.col == prof.col);
                            let mut checked =
                                row_idx.is_some() || col_idx.is_some() || in_val || flt_idx.is_some();
                            let filter_target = row_idx
                                .map(PivotFilterTarget::RowField)
                                .or_else(|| col_idx.map(PivotFilterTarget::ColField))
                                .or_else(|| flt_idx.map(PivotFilterTarget::PageFilter));
                            let is_field_filtered = match filter_target {
                                Some(PivotFilterTarget::RowField(i)) => edit_model
                                    .options
                                    .row_ext
                                    .get(i)
                                    .is_some_and(AxisFieldExt::is_filtered),
                                Some(PivotFilterTarget::ColField(i)) => edit_model
                                    .options
                                    .col_ext
                                    .get(i)
                                    .is_some_and(AxisFieldExt::is_filtered),
                                Some(PivotFilterTarget::PageFilter(i)) => edit_model
                                    .spec
                                    .filters
                                    .get(i)
                                    .is_some_and(|f| !f.keep.is_empty()),
                                None => false,
                            };

                            ui.horizontal(|ui| {
                                let payload = PivotDragPayload {
                                    source: PivotDragSource::FieldList(prof.col),
                                    col: prof.col,
                                    label: prof.name.clone(),
                                };
                                let mut toggle = ui.checkbox(&mut checked, "").changed();
                                let badge_col = match prof.kind {
                                    FieldKind::Numeric => pal.accent,
                                    FieldKind::Date => pal.info_fg,
                                    FieldKind::Text => pal.text_weak,
                                };
                                let badge_bg = match prof.kind {
                                    FieldKind::Numeric => pal.accent_tint,
                                    FieldKind::Date => pal.info_bg,
                                    FieldKind::Text => pal.surface_subtle(),
                                };
                                let filter_btn_w = if filter_target.is_some() { 20.0 } else { 0.0 };
                                let lbl_max_w = (ui.available_width() - filter_btn_w - 4.0).max(40.0);
                                let drag_lbl = ui
                                    .allocate_ui_with_layout(
                                        Vec2::new(lbl_max_w, 20.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0;
                                            let badge_txt = crate::i18n::tr(prof.kind.badge());
                                            let badge_g = ui.painter().layout_no_wrap(
                                                badge_txt.to_owned(),
                                                FontId::proportional(11.0),
                                                badge_col,
                                            );
                                            let bw = (badge_g.size().x + 8.0).max(22.0);
                                            let (br, bresp) = ui.allocate_exact_size(
                                                Vec2::new(bw, 16.0),
                                                Sense::click_and_drag(),
                                            );
                                            ui.painter().rect(
                                                br,
                                                3.0,
                                                badge_bg,
                                                Stroke::new(
                                                    1.0_f32,
                                                    if pal.theme == theme::AppTheme::HighContrast {
                                                        badge_col
                                                    } else {
                                                        pal.card_border
                                                    },
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                            let bpos = Align2::CENTER_CENTER
                                                .anchor_size(br.center(), badge_g.size())
                                                .min;
                                            ui.painter().galley(bpos, badge_g, badge_col);
                                            let name_w = (ui.available_width() - 2.0).max(24.0);
                                            let mut job = egui::text::LayoutJob::simple_singleline(
                                                prof.name.clone(),
                                                if checked {
                                                    ui_kit::medium_in(ui.ctx(), 12.0)
                                                } else {
                                                    FontId::proportional(12.0)
                                                },
                                                if checked { pal.text } else { pal.text_weak },
                                            );
                                            job.wrap =
                                                egui::text::TextWrapping::truncate_at_width(name_w);
                                            let nresp = ui.add(
                                                egui::Label::new(job)
                                                    .selectable(false)
                                                    .sense(Sense::click_and_drag()),
                                            );
                                            bresp.union(nresp)
                                        },
                                    )
                                    .inner;
                                if let Some(ft) = filter_target {
                                    let (frect, fresp) =
                                        ui.allocate_exact_size(Vec2::new(18.0, 18.0), Sense::click());
                                    if is_field_filtered {
                                        ui.painter().rect_filled(frect, 3.0, pal.accent_tint);
                                    } else if fresp.hovered() {
                                        ui.painter().rect_filled(frect, 3.0, pal.hover);
                                    }
                                    if fresp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    let fg = if is_field_filtered { pal.accent } else { pal.text_weak };
                                    if is_field_filtered {
                                        crate::ui_icons::draw_mono(
                                            ui.painter(),
                                            frect.shrink(3.0),
                                            crate::ui_icons::Icon::Filter,
                                            fg,
                                        );
                                    } else {
                                        ui_kit::caret(ui, frect.center(), fg);
                                    }
                                    if fresp
                                        .on_hover_text(crate::i18n::pick(
                                            "打开字段筛选与排序菜单",
                                            "Open field filter & sort menu",
                                        ))
                                        .clicked()
                                    {
                                        *open_filter_req = Some((
                                            ft,
                                            Pos2::new(
                                                (frect.left() - 300.0).max(8.0),
                                                frect.top(),
                                            ),
                                        ));
                                    }
                                }
                                if drag_lbl.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                                }
                                if drag_lbl.drag_started() {
                                    self.pivot_ui.drag = Some(payload.clone());
                                } else if drag_lbl.clicked() {
                                    checked = !checked;
                                    toggle = true;
                                }
                                drag_lbl.context_menu(|ui| {
                                    if let Some(zone) = field_placement_menu(ui, None) {
                                        *placement = Some((payload.clone(), zone, None));
                                    }
                                    if checked
                                        && ui_kit::popup_item(
                                            ui, crate::i18n::pick("移除字段", "Remove Field"), true, 0.0,
                                        ).clicked()
                                    {
                                        checked = false;
                                        toggle = true;
                                        ui.close_menu();
                                    }
                                });
                                if toggle {
                                    if checked {
                                        if let Some(si) = source_idx {
                                            let source = self.wb.sheet(si);
                                            let agg = sheetcore::pivot_engine::default_value_aggregation(
                                                source,
                                                &self.wb.styles,
                                                edit_model.spec.source,
                                                prof.col,
                                            );
                                            if agg == Agg::Sum {
                                                fields::insert_value(edit_model, prof.col, usize::MAX, agg);
                                                *changed_label = Some(format!("添加值字段「{}」", prof.name));
                                            } else {
                                                *placement = Some((payload, PivotZone::Row, None));
                                            }
                                        }
                                    } else {
                                        remove_col_everywhere(edit_model, prof.col);
                                        *changed_label = Some(format!("移除字段「{}」", prof.name));
                                    }
                                }
                                drag_lbl.on_hover_ui(|ui| {
                                    let badge = crate::i18n::tr(prof.kind.badge());
                                    ui.label(
                                        egui::RichText::new(if crate::i18n::is_en() {
                                            format!("{} ({})", prof.name, badge)
                                        } else {
                                            format!("{}（{}）", prof.name, badge)
                                        })
                                        .strong()
                                        .color(badge_col),
                                    );
                                    let scanned = prof.total_rows.min(sheetcore::pivot_engine::FIELD_PROFILE_ROWS as usize);
                                    if scanned < prof.total_rows {
                                        ui.label(if crate::i18n::is_en() {
                                            format!("Sample: first {scanned} of {} rows", prof.total_rows)
                                        } else {
                                            format!("抽样统计：前 {scanned} 行，共 {} 行", prof.total_rows)
                                        });
                                    }
                                    ui.label(if crate::i18n::is_en() {
                                        format!(
                                            "Non-empty: {}/{} · Unique: {}{}",
                                            prof.non_empty,
                                            scanned,
                                            prof.unique_count,
                                            if prof.unique_count >= 1000 { "+" } else { "" }
                                        )
                                    } else {
                                        format!(
                                            "非空：{}/{} · 唯一值：{}{}",
                                            prof.non_empty,
                                            scanned,
                                            prof.unique_count,
                                            if prof.unique_count >= 1000 { "+" } else { "" }
                                        )
                                    });
                                    if let (Some(lo), Some(hi)) = (prof.min_num, prof.max_num) {
                                        ui.label(if crate::i18n::is_en() {
                                            format!(
                                                "Range: {} – {}",
                                                sheetcore::model::format_number(lo),
                                                sheetcore::model::format_number(hi)
                                            )
                                        } else {
                                            format!(
                                                "范围：{} ~ {}",
                                                sheetcore::model::format_number(lo),
                                                sheetcore::model::format_number(hi)
                                            )
                                        });
                                    }
                                    if !prof.samples.is_empty() {
                                        ui.label(
                                            egui::RichText::new(if crate::i18n::is_en() {
                                                format!("Samples: {}", prof.samples.join(", "))
                                            } else {
                                                format!("示例：{}", prof.samples.join("、"))
                                            })
                                            .weak()
                                            .size(11.0),
                                        );
                                    }
                                    ui.label(
                                        egui::RichText::new(crate::i18n::pick(
                                            "拖动可放入下方 筛选 / 列 / 行 / 值",
                                            "Drag into Filters / Columns / Rows / Values below",
                                        ))
                                        .weak()
                                        .size(11.0),
                                    );
                                });
                            });
                        }
                        // 在字段列表末尾列出已定义的计算字段（带 `[fx]` 徽标，支持取消勾选删除与点击编辑）
                        let mut remove_cf: Option<usize> = None;
                        for (ci, (cname, cformula)) in edit_model.options.calc_fields.iter().enumerate() {
                            if !q.is_empty() && !cname.to_lowercase().contains(&q) {
                                continue;
                            }
                            ui.horizontal(|ui| {
                                let mut on = true;
                                if ui.checkbox(&mut on, "").changed() && !on {
                                    remove_cf = Some(ci);
                                }
                                let lbl = ui
                                    .add(
                                        egui::Label::new(
                                            egui::RichText::new(format!("[fx] {cname}"))
                                                .size(12.0)
                                                .color(pal.accent)
                                                .strong(),
                                        )
                                        .truncate()
                                        .selectable(false)
                                        .sense(Sense::click()),
                                    )
                                    .on_hover_text(if crate::i18n::is_en() {
                                        format!("Calculated field formula: {cformula} (click to edit)")
                                    } else {
                                        format!("计算字段公式：{cformula}（点击打开计算字段管理器）")
                                    });
                                if lbl.clicked() {
                                    *open_calc_field = true;
                                }
                                lbl.context_menu(|ui| {
                                    if ui_kit::popup_item(
                                        ui, crate::i18n::pick("编辑计算字段…", "Edit Calculated Field…"), true, 0.0,
                                    ).clicked()
                                    {
                                        *open_calc_field = true;
                                        ui.close_menu();
                                    }
                                    if ui_kit::popup_item(
                                        ui, crate::i18n::pick("删除计算字段", "Delete Calculated Field"), true, 0.0,
                                    ).clicked()
                                    {
                                        remove_cf = Some(ci);
                                        ui.close_menu();
                                    }
                                });
                            });
                        }
                        if let Some(ci) = remove_cf {
                            let (nm, _) = edit_model.options.remove_calc_field(ci, edit_model.spec.values.len());
                            *changed_label = Some(format!("删除计算字段「{nm}」"));
                        }
                    });
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_sidebar_drop_zones(
        &mut self,
        ui: &mut egui::Ui,
        pid: u64,
        pane_w: f32,
        total_h: f32,
        stacked_1x4: bool,
        profiles: &[FieldProfile],
        value_captions: &[String],
        edit_model: &mut PivotTableModel,
        is_dragging: bool,
        pointer_pos: Option<Pos2>,
        show_val_in_col: bool,
        show_val_in_row: bool,
        val_col_slot: usize,
        val_row_slot: usize,
        virtual_label: &str,
        zone_rects: &mut [(PivotZone, Rect); 4],
        chip_mid_ys: &mut [Vec<f32>; 4],
        placement: &mut Option<(PivotDragPayload, PivotZone, Option<usize>)>,
        changed_label: &mut Option<String>,
        open_settings_req: &mut Option<FieldSettingsPopup>,
        open_filter_req: &mut Option<(PivotFilterTarget, Pos2)>,
    ) {
        let zone_gap = 6.0;
        let card_w = if stacked_1x4 {
            pane_w.max(100.0)
        } else {
            ((pane_w - zone_gap) * 0.5).floor().max(80.0)
        };
        let card_h = if stacked_1x4 {
            ((total_h - zone_gap * 3.0) * 0.25).clamp(48.0, 120.0)
        } else {
            ((total_h - zone_gap) * 0.5).clamp(54.0, 180.0)
        };

        if stacked_1x4 {
            zone_rects[0].1 = self.draw_sidebar_filter_zone(
                ui, pid, card_w, card_h, is_dragging, pointer_pos, edit_model,
                &mut chip_mid_ys[0], placement, changed_label, open_settings_req, open_filter_req,
            );
            ui.add_space(zone_gap);
            zone_rects[1].1 = self.draw_sidebar_col_zone(
                ui, pid, card_w, card_h, is_dragging, pointer_pos, profiles, edit_model,
                show_val_in_col, val_col_slot, virtual_label,
                &mut chip_mid_ys[1], placement, changed_label, open_settings_req, open_filter_req,
            );
            ui.add_space(zone_gap);
            zone_rects[2].1 = self.draw_sidebar_row_zone(
                ui, pid, card_w, card_h, is_dragging, pointer_pos, profiles, edit_model,
                show_val_in_row, val_row_slot, virtual_label,
                &mut chip_mid_ys[2], placement, changed_label, open_settings_req, open_filter_req,
            );
            ui.add_space(zone_gap);
            zone_rects[3].1 = self.draw_sidebar_val_zone(
                ui, pid, card_w, card_h, is_dragging, pointer_pos, value_captions, edit_model,
                &mut chip_mid_ys[3], placement, changed_label, open_settings_req,
            );
        } else {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = zone_gap;
                zone_rects[0].1 = self.draw_sidebar_filter_zone(
                    ui, pid, card_w, card_h, is_dragging, pointer_pos, edit_model,
                    &mut chip_mid_ys[0], placement, changed_label, open_settings_req, open_filter_req,
                );
                zone_rects[1].1 = self.draw_sidebar_col_zone(
                    ui, pid, card_w, card_h, is_dragging, pointer_pos, profiles, edit_model,
                    show_val_in_col, val_col_slot, virtual_label,
                    &mut chip_mid_ys[1], placement, changed_label, open_settings_req, open_filter_req,
                );
            });
            ui.add_space(zone_gap);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = zone_gap;
                zone_rects[2].1 = self.draw_sidebar_row_zone(
                    ui, pid, card_w, card_h, is_dragging, pointer_pos, profiles, edit_model,
                    show_val_in_row, val_row_slot, virtual_label,
                    &mut chip_mid_ys[2], placement, changed_label, open_settings_req, open_filter_req,
                );
                zone_rects[3].1 = self.draw_sidebar_val_zone(
                    ui, pid, card_w, card_h, is_dragging, pointer_pos, value_captions, edit_model,
                    &mut chip_mid_ys[3], placement, changed_label, open_settings_req,
                );
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_sidebar_filter_zone(
        &mut self,
        ui: &mut egui::Ui,
        pid: u64,
        card_w: f32,
        card_h: f32,
        is_dragging: bool,
        pointer_pos: Option<Pos2>,
        edit_model: &mut PivotTableModel,
        chip_mids: &mut Vec<f32>,
        placement: &mut Option<(PivotDragPayload, PivotZone, Option<usize>)>,
        changed_label: &mut Option<String>,
        open_settings_req: &mut Option<FieldSettingsPopup>,
        open_filter_req: &mut Option<(PivotFilterTarget, Pos2)>,
    ) -> Rect {
        Self::draw_drop_zone_card(ui, crate::i18n::pick("筛选", "Filters"), PivotZone::Filter, card_w, card_h, is_dragging, pointer_pos, |ui| {
            let n = edit_model.spec.filters.len();
            for i in 0..n {
                let col = edit_model.spec.filters[i].col;
                let fname = self.field_header_name(edit_model, col);
                let keep_n = edit_model.spec.filters[i].keep.len();
                let chip_txt = if keep_n == 0 {
                    fname.clone()
                } else {
                    format!("{fname} ({keep_n})")
                };
                let (act, mid_y) = draw_zone_chip(
                    ui,
                    &chip_txt,
                    keep_n > 0,
                    &mut self.pivot_ui.drag,
                    (PivotZone::Filter, i, n),
                    col,
                    &fname,
                    None,
                    placement,
                );
                chip_mids.push(mid_y);
                match act {
                    ChipAct::Click => {
                        let items = self.distinct_items_for_col(edit_model, col, &GroupBy::None);
                        let keep = &edit_model.spec.filters[i].keep;
                        let selected = grid_filter::selected_member_keys(&items, keep, true);
                        *open_settings_req = Some(FieldSettingsPopup::Filter {
                            pivot_id: pid,
                            filter_idx: i,
                            selected,
                            search: String::new(),
                            distinct_items: items,
                            scope: Default::default(),
                        });
                    }
                    ChipAct::FilterSort => {
                        let anchor = pointer_pos.unwrap_or(Pos2::new(280.0, 200.0));
                        *open_filter_req = Some((
                            PivotFilterTarget::PageFilter(i),
                            Pos2::new((anchor.x - 300.0).max(8.0), anchor.y),
                        ));
                    }
                    ChipAct::Remove => {
                        remove_from_zone(edit_model, PivotZone::Filter, i);
                        *changed_label = Some(format!("移除筛选字段「{fname}」"));
                        break;
                    }
                    ChipAct::ToggleSubtotal | ChipAct::ExpandField | ChipAct::CollapseField | ChipAct::None => {}
                }
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_sidebar_col_zone(
        &mut self,
        ui: &mut egui::Ui,
        pid: u64,
        card_w: f32,
        card_h: f32,
        is_dragging: bool,
        pointer_pos: Option<Pos2>,
        profiles: &[FieldProfile],
        edit_model: &mut PivotTableModel,
        show_val_in_col: bool,
        val_col_slot: usize,
        virtual_label: &str,
        chip_mids: &mut Vec<f32>,
        placement: &mut Option<(PivotDragPayload, PivotZone, Option<usize>)>,
        changed_label: &mut Option<String>,
        open_settings_req: &mut Option<FieldSettingsPopup>,
        open_filter_req: &mut Option<(PivotFilterTarget, Pos2)>,
    ) -> Rect {
        Self::draw_drop_zone_card(ui, crate::i18n::pick("列", "Columns"), PivotZone::Col, card_w, card_h, is_dragging, pointer_pos, |ui| {
            let n = edit_model.spec.cols.len();
            let vis_n = n + usize::from(show_val_in_col);
            for slot in 0..=n {
                if show_val_in_col && slot == val_col_slot {
                    let mid_y = draw_values_virtual_chip(
                        ui,
                        virtual_label,
                        &mut self.pivot_ui.drag,
                        PivotZone::Col,
                        slot,
                        vis_n,
                        placement,
                    );
                    chip_mids.push(mid_y);
                }
                if slot == n {
                    break;
                }
                let i = slot;
                let col = edit_model.spec.cols[i].col;
                let grp = edit_model.spec.cols[i].group.clone();
                let fname = self.field_header_name(edit_model, col);
                let ext = edit_model.options.col_ext.get(i).cloned().unwrap_or_default();
                let filtered = ext.is_filtered();
                let chip_txt = if grp == GroupBy::None {
                    fname.clone()
                } else {
                    format!("{fname} ({})", crate::i18n::tr_dyn(&grp.label()))
                };
                let sub_on = edit_model.options.subtotal_pos != SubtotalPos::Off
                    && ext.effective_subtotal_mode().is_enabled();
                let (act, mid_y) = draw_zone_chip(
                    ui,
                    &chip_txt,
                    filtered,
                    &mut self.pivot_ui.drag,
                    (PivotZone::Col, i, n),
                    col,
                    &fname,
                    Some(sub_on),
                    placement,
                );
                chip_mids.push(mid_y);
                match act {
                    ChipAct::Click => {
                        let items = self.distinct_items_for_col(edit_model, col, &grp);
                        let step = match grp {
                            GroupBy::Bucket(w) => format!("{w}"),
                            GroupBy::BoundedBucket { step, .. } => format!("{step}"),
                            _ => "100".into(),
                        };
                        let tn = ext
                            .top_n
                            .map(|t| t.threshold.to_string())
                            .unwrap_or_else(|| "10".into());
                        let fkind = profiles
                            .iter()
                            .find(|p| p.col == col)
                            .map(|p| p.kind)
                            .unwrap_or(FieldKind::Text);
                        let selected = grid_filter::selected_member_keys(&items, &ext.hidden_items, false);
                        *open_settings_req = Some(FieldSettingsPopup::Axis {
                            pivot_id: pid,
                            is_row: false,
                            field_idx: i,
                            field: edit_model.spec.cols[i].clone(),
                            ext,
                            field_kind: fkind,
                            bucket_step: step,
                            top_n_count: tn,
                            search: String::new(),
                            selected,
                            distinct_items: items,
                            scope: Default::default(),
                        });
                    }
                    ChipAct::FilterSort => {
                        let anchor = pointer_pos.unwrap_or(Pos2::new(280.0, 200.0));
                        *open_filter_req = Some((
                            PivotFilterTarget::ColField(i),
                            Pos2::new((anchor.x - 300.0).max(8.0), anchor.y),
                        ));
                    }
                    ChipAct::ToggleSubtotal => {
                        edit_model.ensure_ext_synced();
                        let pos_off = edit_model.options.subtotal_pos == SubtotalPos::Off;
                        if let Some(ce) = edit_model.options.col_ext.get_mut(i) {
                            if ce.effective_subtotal_mode().is_enabled() && !pos_off {
                                ce.set_subtotal_mode(SubtotalMode::None);
                            } else {
                                let next = match &ce.subtotal_mode {
                                    SubtotalMode::Custom(v) if !v.is_empty() => {
                                        SubtotalMode::Custom(v.clone())
                                    }
                                    _ => SubtotalMode::Auto,
                                };
                                ce.set_subtotal_mode(next);
                                if pos_off {
                                    edit_model.options.subtotal_pos = SubtotalPos::Bottom;
                                }
                            }
                        }
                        *changed_label = Some(format!("切换列字段「{fname}」分类汇总"));
                    }
                    ChipAct::ExpandField => {
                        edit_model.ensure_ext_synced();
                        if let Some(ce) = edit_model.options.col_ext.get_mut(i) {
                            ce.collapsed_items.clear();
                        }
                        edit_model.options.collapsed_cols.retain(|p| p.len() != i + 1);
                        *changed_label = Some(format!("展开列字段「{fname}」"));
                    }
                    ChipAct::CollapseField => {
                        let items = self.distinct_items_for_col_arc(edit_model, col, &grp);
                        edit_model.ensure_ext_synced();
                        if let Some(ce) = edit_model.options.col_ext.get_mut(i) {
                            ce.collapsed_items = items.iter().map(|it| it.key.clone()).collect();
                        }
                        edit_model.options.collapsed_cols.retain(|p| p.len() != i + 1);
                        *changed_label = Some(format!("折叠列字段「{fname}」"));
                    }
                    ChipAct::Remove => {
                        remove_from_zone(edit_model, PivotZone::Col, i);
                        *changed_label = Some(format!("移除列字段「{fname}」"));
                        break;
                    }
                    ChipAct::None => {}
                }
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_sidebar_row_zone(
        &mut self,
        ui: &mut egui::Ui,
        pid: u64,
        card_w: f32,
        card_h: f32,
        is_dragging: bool,
        pointer_pos: Option<Pos2>,
        profiles: &[FieldProfile],
        edit_model: &mut PivotTableModel,
        show_val_in_row: bool,
        val_row_slot: usize,
        virtual_label: &str,
        chip_mids: &mut Vec<f32>,
        placement: &mut Option<(PivotDragPayload, PivotZone, Option<usize>)>,
        changed_label: &mut Option<String>,
        open_settings_req: &mut Option<FieldSettingsPopup>,
        open_filter_req: &mut Option<(PivotFilterTarget, Pos2)>,
    ) -> Rect {
        Self::draw_drop_zone_card(ui, crate::i18n::pick("行", "Rows"), PivotZone::Row, card_w, card_h, is_dragging, pointer_pos, |ui| {
            let n = edit_model.spec.rows.len();
            let vis_n = n + usize::from(show_val_in_row);
            for slot in 0..=n {
                if show_val_in_row && slot == val_row_slot {
                    let mid_y = draw_values_virtual_chip(
                        ui,
                        virtual_label,
                        &mut self.pivot_ui.drag,
                        PivotZone::Row,
                        slot,
                        vis_n,
                        placement,
                    );
                    chip_mids.push(mid_y);
                }
                if slot == n {
                    break;
                }
                let i = slot;
                let col = edit_model.spec.rows[i].col;
                let grp = edit_model.spec.rows[i].group.clone();
                let fname = self.field_header_name(edit_model, col);
                let ext = edit_model.options.row_ext.get(i).cloned().unwrap_or_default();
                let filtered = ext.is_filtered();
                let chip_txt = if grp == GroupBy::None {
                    fname.clone()
                } else {
                    format!("{fname} ({})", crate::i18n::tr_dyn(&grp.label()))
                };
                let sub_on = edit_model.options.subtotal_pos != SubtotalPos::Off
                    && ext.effective_subtotal_mode().is_enabled();
                let (act, mid_y) = draw_zone_chip(
                    ui,
                    &chip_txt,
                    filtered,
                    &mut self.pivot_ui.drag,
                    (PivotZone::Row, i, n),
                    col,
                    &fname,
                    Some(sub_on),
                    placement,
                );
                chip_mids.push(mid_y);
                match act {
                    ChipAct::Click => {
                        let items = self.distinct_items_for_col(edit_model, col, &grp);
                        let step = match grp {
                            GroupBy::Bucket(w) => format!("{w}"),
                            GroupBy::BoundedBucket { step, .. } => format!("{step}"),
                            _ => "100".into(),
                        };
                        let tn = ext
                            .top_n
                            .map(|t| t.threshold.to_string())
                            .unwrap_or_else(|| "10".into());
                        let fkind = profiles
                            .iter()
                            .find(|p| p.col == col)
                            .map(|p| p.kind)
                            .unwrap_or(FieldKind::Text);
                        let selected = grid_filter::selected_member_keys(&items, &ext.hidden_items, false);
                        *open_settings_req = Some(FieldSettingsPopup::Axis {
                            pivot_id: pid,
                            is_row: true,
                            field_idx: i,
                            field: edit_model.spec.rows[i].clone(),
                            ext,
                            field_kind: fkind,
                            bucket_step: step,
                            top_n_count: tn,
                            search: String::new(),
                            selected,
                            distinct_items: items,
                            scope: Default::default(),
                        });
                    }
                    ChipAct::FilterSort => {
                        let anchor = pointer_pos.unwrap_or(Pos2::new(280.0, 200.0));
                        *open_filter_req = Some((
                            PivotFilterTarget::RowField(i),
                            Pos2::new((anchor.x - 300.0).max(8.0), anchor.y),
                        ));
                    }
                    ChipAct::ToggleSubtotal => {
                        edit_model.ensure_ext_synced();
                        let pos_off = edit_model.options.subtotal_pos == SubtotalPos::Off;
                        if let Some(re) = edit_model.options.row_ext.get_mut(i) {
                            if re.effective_subtotal_mode().is_enabled() && !pos_off {
                                re.set_subtotal_mode(SubtotalMode::None);
                            } else {
                                let next = match &re.subtotal_mode {
                                    SubtotalMode::Custom(v) if !v.is_empty() => {
                                        SubtotalMode::Custom(v.clone())
                                    }
                                    _ => SubtotalMode::Auto,
                                };
                                re.set_subtotal_mode(next);
                                if pos_off {
                                    edit_model.options.subtotal_pos = SubtotalPos::Bottom;
                                }
                            }
                        }
                        *changed_label = Some(format!("切换行字段「{fname}」分类汇总"));
                    }
                    ChipAct::ExpandField => {
                        edit_model.ensure_ext_synced();
                        if let Some(re) = edit_model.options.row_ext.get_mut(i) {
                            re.collapsed_items.clear();
                        }
                        edit_model.options.collapsed_rows.retain(|p| p.len() != i + 1);
                        *changed_label = Some(format!("展开行字段「{fname}」"));
                    }
                    ChipAct::CollapseField => {
                        let items = self.distinct_items_for_col_arc(edit_model, col, &grp);
                        edit_model.ensure_ext_synced();
                        if let Some(re) = edit_model.options.row_ext.get_mut(i) {
                            re.collapsed_items = items.iter().map(|it| it.key.clone()).collect();
                        }
                        edit_model.options.collapsed_rows.retain(|p| p.len() != i + 1);
                        *changed_label = Some(format!("折叠行字段「{fname}」"));
                    }
                    ChipAct::Remove => {
                        remove_from_zone(edit_model, PivotZone::Row, i);
                        *changed_label = Some(format!("移除行字段「{fname}」"));
                        break;
                    }
                    ChipAct::None => {}
                }
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_sidebar_val_zone(
        &mut self,
        ui: &mut egui::Ui,
        pid: u64,
        card_w: f32,
        card_h: f32,
        is_dragging: bool,
        pointer_pos: Option<Pos2>,
        value_captions: &[String],
        edit_model: &mut PivotTableModel,
        chip_mids: &mut Vec<f32>,
        placement: &mut Option<(PivotDragPayload, PivotZone, Option<usize>)>,
        changed_label: &mut Option<String>,
        open_settings_req: &mut Option<FieldSettingsPopup>,
    ) -> Rect {
        Self::draw_drop_zone_card(ui, crate::i18n::pick("值", "Values"), PivotZone::Value, card_w, card_h, is_dragging, pointer_pos, |ui| {
            let n = edit_model.spec.values.len();
            for i in 0..n {
                let vf = &edit_model.spec.values[i];
                let col = vf.col;
                let fname = self.field_header_name(edit_model, col);
                let caption = value_captions.get(i).cloned().unwrap_or_else(|| fname.clone());
                let has_bar = edit_model
                    .options
                    .val_ext
                    .get(i)
                    .is_some_and(|e| e.data_bar);
                let chip_txt = if vf.show_as != ShowAs::Normal {
                    format!("{caption} [{}]", crate::i18n::tr(vf.show_as.label()))
                } else {
                    caption
                };
                let (act, mid_y) = draw_zone_chip(
                    ui,
                    &chip_txt,
                    has_bar || vf.show_as != ShowAs::Normal,
                    &mut self.pivot_ui.drag,
                    (PivotZone::Value, i, n),
                    col,
                    &fname,
                    None,
                    placement,
                );
                chip_mids.push(mid_y);
                match act {
                    ChipAct::Click => {
                        let fmt = edit_model
                            .options
                            .val_ext
                            .get(i)
                            .and_then(|e| e.num_format.clone())
                            .unwrap_or_default();
                        *open_settings_req = Some(FieldSettingsPopup::Value {
                            pivot_id: pid,
                            val_idx: i,
                            name_draft: vf.label.clone().unwrap_or_default(),
                            fmt_draft: fmt,
                            field: vf.clone(),
                            extra: edit_model.options.val_ext.get(i).cloned().unwrap_or_default(),
                        });
                    }
                    ChipAct::Remove => {
                        remove_from_zone(edit_model, PivotZone::Value, i);
                        *changed_label = Some(format!("移除值字段「{fname}」"));
                        break;
                    }
                    ChipAct::FilterSort
                    | ChipAct::ToggleSubtotal
                    | ChipAct::ExpandField
                    | ChipAct::CollapseField
                    | ChipAct::None => {}
                }
            }
        })
    }

    fn pivot_fields_edit_blocked(&mut self, index: usize) -> bool {
        if self.edit_blocked() {
            return true;
        }
        let model = &self.wb.pivots[index];
        if let Err(reason) = self.check_pivot_write(model.target_sheet, model.rect) {
            self.status = reason;
            return true;
        }
        false
    }

    fn discard_stale_field_layout(&mut self, index: usize) -> bool {
        let live = &self.wb.pivots[index];
        let stale = self.pivot_ui.deferred_field_layouts.get_mut(&live.id).is_some_and(|draft| {
            sync_slicer_presentation(&mut draft.base, live);
            sync_slicer_presentation(&mut draft.edited, live);
            let base = &draft.base;
            base.spec != live.spec || base.options != live.options
                || base.source_sheet != live.source_sheet || base.source_sheet_id != live.source_sheet_id
                || base.target_sheet != live.target_sheet || base.anchor != live.anchor
        });
        if stale {
            self.pivot_ui.deferred_field_layouts.remove(&live.id);
            self.pivot_ui.field_settings = None;
            self.status = format!("「{}」的布局已更改，已重新载入字段列表", live.name);
        }
        stale
    }

    fn pivot_field_layout(&self, index: usize) -> PivotTableModel {
        let live = &self.wb.pivots[index];
        let mut current = Self::clone_pivot_light(live);
        if let Some(draft) = self.pivot_ui.deferred_field_layouts.get(&live.id) {
            current.spec = draft.edited.spec.clone();
            current.options = draft.edited.options.clone();
        }
        current
    }

    fn apply_pivot_field_layout(&mut self, index: usize, mut edited: PivotTableModel, label: &str, update: bool) {
        if self.discard_stale_field_layout(index) || self.pivot_fields_edit_blocked(index) {
            return;
        }
        let live = &self.wb.pivots[index];
        let pid = live.id;
        if self.source_sheet_index_of(live).is_none() {
            self.status = format!("找不到透视表源工作表「{}」", live.source_sheet);
            return;
        }
        // An already-open field settings dialog may still hold an older snapshot.
        sync_slicer_presentation(&mut edited, live);
        edited.ensure_ext_synced();
        self.pivot_ui.field_settings = None;
        self.pivot_ui.grid_filter = None;
        if !update && edited.spec == live.spec && edited.options == live.options {
            self.pivot_ui.deferred_field_layouts.remove(&pid);
            return;
        }
        if edited.options.defer_layout_update && !update {
            use std::collections::hash_map::Entry;
            match self.pivot_ui.deferred_field_layouts.entry(pid) {
                Entry::Occupied(mut draft) => draft.get_mut().edited = edited,
                Entry::Vacant(entry) => { entry.insert(DeferredFieldLayout { base: Self::clone_pivot_light(live), edited }); }
            }
            self.status = format!("已暂存「{label}」，点击字段列表中的「更新」应用布局");
            return;
        }
        self.capture_pivot_undo_before();
        self.wb.pivots[index].spec = edited.spec;
        self.wb.pivots[index].options = edited.options;
        if self.recompute_pivot_by_id_checked(pid, label, true) {
            self.pivot_ui.deferred_field_layouts.remove(&pid);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_drop_zone_card(
        ui: &mut egui::Ui,
        title: &str,
        zone: PivotZone,
        width: f32,
        height: f32,
        is_dragging: bool,
        pointer_pos: Option<Pos2>,
        content: impl FnOnce(&mut egui::Ui),
    ) -> Rect {
        let pal = theme::palette();
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
        let hovered = is_dragging && pointer_pos.is_some_and(|p| rect.contains(p));
        let fill = if hovered { pal.accent_tint } else { pal.page_bg };
        let stroke = if hovered {
            Stroke::new(1.8_f32, pal.accent)
        } else if is_dragging {
            Stroke::new(1.2_f32, pal.accent.gamma_multiply(0.55))
        } else {
            Stroke::new(1.0_f32, pal.card_border)
        };
        ui.painter().rect(rect, 5.0, fill, stroke, egui::StrokeKind::Inside);

        let inner = rect.shrink(5.0);
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        child.set_clip_rect(inner);
        child.style_mut().interaction.selectable_labels = false;
        child.add(
            egui::Label::new(
                egui::RichText::new(title)
                    .strong()
                    .size(11.0)
                    .color(if hovered { pal.accent } else { pal.text_weak }),
            )
            .selectable(false),
        );
        child.add_space(2.0);
        let base_widgets = child.visuals().widgets.clone();
        ui_kit::style_list_scrollbar(&mut child);
        egui::ScrollArea::vertical()
            .id_salt(("pivot_zone_scroll", zone as u8))
            .max_height((inner.height() - 18.0).max(32.0))
            .auto_shrink([false, false])
            .show(&mut child, |ui| {
                ui.visuals_mut().widgets = base_widgets;
                content(ui);
            });
        rect
    }

    fn distinct_items_rev_for_sheet(&self, si: usize) -> DistinctItemsRev {
        let sheet = &self.wb.sheets[si];
        DistinctItemsRev {
            cell_rev: sheet.cell_revision(),
            style_rev: sheet.display_style_revision(),
            styles_len: self.wb.styles.len(),
            is_1904: self.wb.date_system.is_1904(),
        }
    }

    pub(crate) fn poll_bg_distinct_items(&mut self) -> bool {
        let mut applied = false;
        let mut disconnected = false;
        let cur_doc_uid = self.doc_uid;
        let cur_epoch = self.pivot_ui.distinct_items_cache_epoch;
        let mut received = Vec::new();
        if let Some(rx) = &self.pivot_ui.bg_distinct_rx {
            loop {
                match rx.try_recv() {
                    Ok(done) => received.push(done),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.pivot_ui.bg_distinct_rx = None;
            self.pivot_ui.bg_distinct_tx = None;
            self.pivot_ui.bg_distinct_in_flight.clear();
            if let Some(latest) = &self.pivot_ui.bg_distinct_latest
                && let Ok(mut guard) = latest.lock()
            {
                guard.clear();
            }
        }
        for done in received {
            if self.pivot_ui.bg_distinct_in_flight.get(&done.key) == Some(&done.rev) {
                self.pivot_ui.bg_distinct_in_flight.remove(&done.key);
            }
            if let Some(latest) = &self.pivot_ui.bg_distinct_latest {
                remove_bg_distinct_latest_if_match(latest, &done.key, done.epoch, done.rev);
            }
            if done.epoch != cur_epoch || done.key.0 != cur_doc_uid {
                if done.approx_bytes >= 256 * 1024 {
                    crate::recalc_sched::dispose_large_value(done.items);
                }
                continue;
            }
            let live_rev = self
                .wb
                .sheets
                .iter()
                .position(|sh| sh.identity == done.key.1)
                .map(|si| self.distinct_items_rev_for_sheet(si));
            let existing_matches_live = live_rev.is_some_and(|live| {
                self.pivot_ui
                    .distinct_items_cache
                    .get(&done.key)
                    .is_some_and(|e| e.rev == live)
            });
            if existing_matches_live && live_rev != Some(done.rev) {
                if done.approx_bytes >= 256 * 1024 {
                    crate::recalc_sched::dispose_large_value(done.items);
                }
                continue;
            }
            if done.approx_bytes > DISTINCT_ITEMS_CACHE_MAX_BYTES {
                if live_rev != Some(done.rev) || !self.pivot_ui.slicer_displays.contains_key(&done.key) {
                    crate::recalc_sched::dispose_large_value(done.items);
                    continue;
                }
                if let Some(display) = self.pivot_ui.slicer_displays.get_mut(&done.key) {
                    display.result = Some((done.rev, done.items.clone()));
                }
            }
            let entry = DistinctItemsCacheEntry {
                rev: done.rev,
                items: done.items,
                summary: None,
                summary_count_max_rows: 0,
                approx_bytes: done.approx_bytes,
                last_used: 0,
            };
            self.pivot_ui.insert_distinct_items_entry(done.key, entry);
            applied = true;
        }
        applied
    }

    pub(super) fn distinct_items_for_slicer(
        &mut self,
        ctx: &egui::Context,
        src_si: Option<usize>,
        source: (u32, u32, u32, u32),
        col: u32,
        group: &GroupBy,
    ) -> SlicerDistinctItems {
        self.poll_bg_distinct_items();
        let Some(si) = src_si else {
            return SlicerDistinctItems {
                items: std::sync::Arc::from(Vec::new()),
                loading: false,
                stale: false,
            };
        };
        let sheet_id = self.wb.sheets[si].identity;
        let rev = self.distinct_items_rev_for_sheet(si);
        let key: DistinctItemsCacheKey = (
            self.doc_uid,
            sheet_id,
            source,
            col,
            GroupByCacheKey::from_group(group),
        );
        let display = self.pivot_ui.slicer_displays.entry(key.clone()).or_default();
        display.seen = true;
        if let Some((saved, items)) = &display.result
            && *saved == rev
        {
            return SlicerDistinctItems { items: items.clone(), loading: false, stale: false };
        }
        if let Some((_, old)) = display.result.take() {
            crate::recalc_sched::dispose_large_value(old);
        }
        let mut stale_items = None;
        if let Some(cached) = self.pivot_ui.distinct_items_cache.get(&key) {
            if cached.rev == rev {
                let items = std::sync::Arc::clone(&cached.items);
                let ts = self.pivot_ui.touch_distinct_items_clock();
                if let Some(cached_mut) = self.pivot_ui.distinct_items_cache.get_mut(&key) {
                    cached_mut.last_used = ts;
                }
                return SlicerDistinctItems {
                    items,
                    loading: false,
                    stale: false,
                };
            }
            stale_items = Some(std::sync::Arc::clone(&cached.items));
        }

        let populated_rows = {
            let sheet = &self.wb.sheets[si];
            let first = source.0.saturating_add(1);
            let scan_r2 = sheet
                .used_bounds()
                .map_or(source.0, |(_, _, ur2, _)| ur2.min(source.2));
            if first <= scan_r2 {
                scan_r2 - first + 1
            } else {
                0
            }
        };

        if populated_rows > BG_DISTINCT_SCAN_MIN_ROWS {
            let need_submit = self.pivot_ui.bg_distinct_in_flight.get(&key) != Some(&rev);
            let mut submitted_ok = !need_submit;
            if need_submit {
                if self.pivot_ui.bg_distinct_tx.is_none() || self.pivot_ui.bg_distinct_rx.is_none()
                {
                    let (tx, rx) = std::sync::mpsc::channel();
                    self.pivot_ui.bg_distinct_tx = Some(tx);
                    self.pivot_ui.bg_distinct_rx = Some(rx);
                }
                let latest = self
                    .pivot_ui
                    .bg_distinct_latest
                    .get_or_insert_with(|| {
                        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()))
                    })
                    .clone();
                let epoch = self.pivot_ui.distinct_items_cache_epoch;
                if let Ok(mut guard) = latest.lock() {
                    guard.insert(key.clone(), (epoch, rev));
                }
                if let Some(tx) = self.pivot_ui.bg_distinct_tx.clone() {
                    let sheet_snap = self.wb.sheets[si].clone();
                    let styles_snap = self.wb.styles.clone();
                    let date_system = self.wb.date_system;
                    let group_owned = group.clone();
                    let key_bg = key.clone();
                    let latest_bg = latest.clone();
                    let repaint_ctx = ctx.clone();
                    if crate::recalc_sched::bg_calc_worker_pool().submit(move || {
                        if let Ok(guard) = latest_bg.lock()
                            && guard.get(&key_bg) != Some(&(epoch, rev))
                        {
                            return;
                        }
                        let items = sheetcore::formula::with_date_system(date_system, || {
                            distinct_field_items_with_styles_arc(
                                &sheet_snap,
                                Some(&styles_snap),
                                source,
                                col,
                                &group_owned,
                            )
                        });
                        remove_bg_distinct_latest_if_match(&latest_bg, &key_bg, epoch, rev);
                        let approx_bytes = approx_distinct_entry_bytes(&items, None);
                        let _ = tx.send(BgDistinctItemsDone {
                            epoch,
                            key: key_bg,
                            rev,
                            items,
                            approx_bytes,
                        });
                        repaint_ctx.request_repaint();
                    })
                    .is_ok()
                    {
                        self.pivot_ui.bg_distinct_in_flight.insert(key.clone(), rev);
                        submitted_ok = true;
                    }
                }
                if !submitted_ok {
                    remove_bg_distinct_latest_if_match(&latest, &key, epoch, rev);
                }
            }
            if submitted_ok {
                ctx.request_repaint_after(std::time::Duration::from_millis(32));
                return match stale_items {
                    Some(items) => SlicerDistinctItems {
                        items,
                        loading: true,
                        stale: true,
                    },
                    None => SlicerDistinctItems {
                        items: std::sync::Arc::from(Vec::new()),
                        loading: true,
                        stale: false,
                    },
                };
            }
        }

        let items = self.distinct_items_for_source_arc(src_si, source, col, group);
        if !self.pivot_ui.distinct_items_cache.contains_key(&key)
            && let Some(display) = self.pivot_ui.slicer_displays.get_mut(&key)
        {
            display.result = Some((rev, items.clone()));
        }
        SlicerDistinctItems {
            items,
            loading: false,
            stale: false,
        }
    }

    pub(super) fn distinct_items_for_source_arc(
        &mut self,
        src_si: Option<usize>,
        source: (u32, u32, u32, u32),
        col: u32,
        group: &GroupBy,
    ) -> std::sync::Arc<[DistinctFieldItem]> {
        self.poll_bg_distinct_items();
        let Some(si) = src_si else {
            return std::sync::Arc::from(Vec::new());
        };
        let sheet_id = self.wb.sheets[si].identity;
        let rev = self.distinct_items_rev_for_sheet(si);
        let key: DistinctItemsCacheKey = (
            self.doc_uid,
            sheet_id,
            source,
            col,
            GroupByCacheKey::from_group(group),
        );
        if let Some(cached) = self.pivot_ui.distinct_items_cache.get(&key)
            && cached.rev == rev
        {
            let items = std::sync::Arc::clone(&cached.items);
            let ts = self.pivot_ui.touch_distinct_items_clock();
            if let Some(cached_mut) = self.pivot_ui.distinct_items_cache.get_mut(&key) {
                cached_mut.last_used = ts;
            }
            return items;
        }
        let items = sheetcore::formula::with_date_system(self.wb.date_system, || {
            distinct_field_items_with_styles_arc(
                &self.wb.sheets[si],
                Some(&self.wb.styles),
                source,
                col,
                group,
            )
        });
        let approx_bytes = approx_distinct_entry_bytes(&items, None);
        self.pivot_ui.insert_distinct_items_entry(
            key,
            DistinctItemsCacheEntry {
                rev,
                items: std::sync::Arc::clone(&items),
                summary: None,
                summary_count_max_rows: 0,
                approx_bytes,
                last_used: 0,
            },
        );
        items
    }

    pub(super) fn distinct_items_for_col_arc(
        &mut self,
        model: &PivotTableModel,
        col: u32,
        group: &GroupBy,
    ) -> std::sync::Arc<[DistinctFieldItem]> {
        let si = self.source_sheet_index_of(model);
        self.distinct_items_for_source_arc(si, model.spec.source, col, group)
    }

    pub(super) fn distinct_field_summary_for_col(
        &mut self,
        model: &PivotTableModel,
        col: u32,
        group: &GroupBy,
        count_max_rows: usize,
    ) -> std::sync::Arc<DistinctFieldItemsSummary> {
        self.poll_bg_distinct_items();
        let Some(si) = self.source_sheet_index_of(model) else {
            return std::sync::Arc::new(DistinctFieldItemsSummary::default());
        };
        let sheet_id = self.wb.sheets[si].identity;
        let rev = self.distinct_items_rev_for_sheet(si);
        let key: DistinctItemsCacheKey = (
            self.doc_uid,
            sheet_id,
            model.spec.source,
            col,
            GroupByCacheKey::from_group(group),
        );
        if let Some(cached) = self.pivot_ui.distinct_items_cache.get(&key)
            && cached.rev == rev
            && cached.summary_count_max_rows == count_max_rows
            && let Some(summary) = &cached.summary
        {
            let summary = std::sync::Arc::clone(summary);
            let ts = self.pivot_ui.touch_distinct_items_clock();
            if let Some(cached_mut) = self.pivot_ui.distinct_items_cache.get_mut(&key) {
                cached_mut.last_used = ts;
            }
            return summary;
        }
        let summary = std::sync::Arc::new(sheetcore::formula::with_date_system(
            self.wb.date_system,
            || {
                distinct_field_items_with_counts_and_date(
                    &self.wb.sheets[si],
                    Some(&self.wb.styles),
                    model.spec.source,
                    col,
                    group,
                    count_max_rows,
                )
            },
        ));
        let items = std::sync::Arc::clone(&summary.items);
        let approx_bytes = approx_distinct_entry_bytes(&items, Some(&summary));
        self.pivot_ui.insert_distinct_items_entry(
            key,
            DistinctItemsCacheEntry {
                rev,
                items,
                summary: Some(std::sync::Arc::clone(&summary)),
                summary_count_max_rows: count_max_rows,
                approx_bytes,
                last_used: 0,
            },
        );
        summary
    }

    fn distinct_items_for_col(
        &mut self,
        model: &PivotTableModel,
        col: u32,
        group: &GroupBy,
    ) -> Vec<DistinctFieldItem> {
        let items = self.distinct_items_for_col_arc(model, col, group);
        #[cfg(test)]
        crate::m5p2b_s_work::add(items.len());
        items.to_vec()
    }

    // =========================================================================
    // 3. 字段设置弹窗（值设置 / 行列分组排序TopN筛选 / 页筛选）
    // =========================================================================

    pub(crate) fn draw_pivot_field_settings_popup(&mut self, ctx: &egui::Context) {
        let Some(mut popup) = self.pivot_ui.field_settings.take() else {
            return;
        };
        let en = crate::i18n::is_en();
        let mut open = true;
        let pid = match &popup {
            FieldSettingsPopup::Value { pivot_id, .. } | FieldSettingsPopup::Axis { pivot_id, .. }
            | FieldSettingsPopup::Filter { pivot_id, .. } => *pivot_id,
        };
        let Some(index) = self.wb.pivots.iter().position(|p| p.id == pid) else { return };
        if self.discard_stale_field_layout(index) { return }
        let mut edited = self.pivot_field_layout(index);
        edited.ensure_ext_synced();
        let mut applied = None;
        let mut keep_open = true;

        match &mut popup {
            FieldSettingsPopup::Value {
                pivot_id: _,
                val_idx,
                name_draft,
                fmt_draft,
                field: vf,
                extra: vext,
            } => {
                let vi = *val_idx;
                if edited.spec.values.get(vi).is_none_or(|v| v.col != vf.col) {
                    return;
                }
                let model = Self::clone_pivot_light(&edited);
                let model = &model;
                let fname = self.field_header_name(&edited, vf.col);

                let show_as_label = |sa: ShowAs| -> &'static str {
                    if en && sa == ShowAs::Normal {
                        "No Calculation"
                    } else {
                        crate::i18n::tr(sa.label())
                    }
                };
                let num_fmt_preset_label = |lbl: &'static str, code: &'static str| -> &'static str {
                    if !en {
                        return lbl;
                    }
                    match code {
                        "" => "Auto (Recommended)",
                        "#,##0" => "Integer (1,234)",
                        "#,##0.00" => "2 Decimals (1,234.56)",
                        "¥#,##0.00" => "CNY (¥1,234.56)",
                        "$#,##0.00" => "USD ($1,234.56)",
                        "€#,##0.00" => "EUR (€1,234.56)",
                        "[$£-809]#,##0.00" => "GBP (£1,234.56)",
                        "[$HK$-C04]#,##0.00" => "HKD (HK$1,234.56)",
                        "[$¥-411]#,##0" => "JPY (¥1,235)",
                        "[$NT$-404]#,##0.00" => "TWD (NT$1,234.56)",
                        "[$S$-4809]#,##0.00" => "SGD (S$1,234.56)",
                        "[$CHF-807] #,##0.00" => "CHF (CHF 1,234.56)",
                        "[$₩-412]#,##0" => "KRW (₩1,235)",
                        "0.0%" => "Percentage (12.3%)",
                        "0.00%" => "2-Dec % (12.34%)",
                        "0.00\"万\"" => "Ten Thousands (万)",
                        _ => lbl,
                    }
                };

                let win_title = if en {
                    format!("Value Field Settings · {fname}")
                } else {
                    format!("值字段设置 · {fname}")
                };
                let pal = theme::palette();
                ui_kit::window(ctx, &win_title, if en { 496.0_f32 } else { 420.0_f32 })
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            egui::Grid::new("pivot_val_set_grid")
                                .num_columns(2)
                                .spacing([10.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label(crate::i18n::pick("自定义名称", "Custom Name"));
                                    let hint_name = if en {
                                        format!("{} of {fname}", crate::i18n::tr(vf.agg.label()))
                                    } else {
                                        format!("{}:{}", sheetcore::pivot::agg_prefix(vf.agg), fname)
                                    };
                                    let _ = ui_kit::singleline_input(ui, name_draft, 240.0, hint_name);
                                    ui.end_row();

                                ui.label(crate::i18n::pick("汇总方式", "Summarize Values By"));
                                let agg_lbl = crate::i18n::tr(vf.agg.label());
                                ui_kit::combo_box_custom(
                                    ui,
                                    "pvs_agg",
                                    agg_lbl,
                                    240.0,
                                    |ui, close| {
                                        for &a in Agg::NATIVE {
                                            if ui_kit::combo_option_row(
                                                ui,
                                                crate::i18n::tr(a.label()),
                                                vf.agg == a,
                                                228.0,
                                            )
                                            .clicked()
                                            {
                                                vf.agg = a;
                                                *close = true;
                                            }
                                        }
                                    },
                                );
                                ui.end_row();

                                ui.label(crate::i18n::pick("值显示方式", "Show Values As"));
                                let show_as_lbl = show_as_label(vf.show_as);
                                ui_kit::combo_box_custom(
                                    ui,
                                    "pvs_showas",
                                    show_as_lbl,
                                    240.0,
                                    |ui, close| {
                                        for &sa in ShowAs::ALL {
                                            if ui_kit::combo_option_row(
                                                ui,
                                                show_as_label(sa),
                                                vf.show_as == sa,
                                                228.0,
                                            )
                                            .clicked()
                                            {
                                                vf.show_as = sa;
                                                *close = true;
                                            }
                                        }
                                    },
                                );
                                ui.end_row();

                                if matches!(
                                    vf.show_as,
                                    ShowAs::PercentOfItem
                                        | ShowAs::PercentOfParent
                                        | ShowAs::DifferencePrev
                                        | ShowAs::PercentDifferencePrev
                                        | ShowAs::RunningTotal
                                        | ShowAs::PercentRunningTotal
                                        | ShowAs::RankAsc
                                        | ShowAs::RankDesc
                                ) {
                                    use sheetcore::pivot_multi::{NEXT_ITEM, PREVIOUS_ITEM};
                                    let axes = &model.spec;
                                    let difference = matches!(
                                        vf.show_as,
                                        ShowAs::DifferencePrev
                                            | ShowAs::PercentDifferencePrev
                                            | ShowAs::PercentOfItem
                                    );
                                    let default = if difference {
                                        axes.cols.last().or_else(|| axes.rows.last())
                                    } else if vf.show_as == ShowAs::PercentOfParent {
                                        axes.rows.first().or_else(|| axes.cols.first())
                                    } else {
                                        axes.rows.last().or_else(|| axes.cols.last())
                                    }
                                    .map(|f| f.col);
                                    let selected = vf.base.as_ref().map(|(f, _)| *f).or(default);
                                    ui.label(crate::i18n::pick("基准字段", "Base Field"));
                                    let sel_field_lbl = selected
                                        .map(|f| self.field_header_name(model, f))
                                        .unwrap_or_default();
                                    ui_kit::combo_box_custom(
                                        ui,
                                        "pivot_base_field",
                                        &sel_field_lbl,
                                        240.0,
                                        |ui, close| {
                                            for axis in axes.rows.iter().chain(&axes.cols) {
                                                let lbl = self.field_header_name(model, axis.col);
                                                if ui_kit::combo_option_row(
                                                    ui,
                                                    &lbl,
                                                    selected == Some(axis.col),
                                                    228.0,
                                                )
                                                .clicked()
                                                {
                                                    vf.base =
                                                        Some((axis.col, PREVIOUS_ITEM.to_owned()));
                                                    *close = true;
                                                }
                                            }
                                        },
                                    );
                                    ui.end_row();
                                    if difference && let Some(col) = selected {
                                        ui.label(crate::i18n::pick("基准项", "Base Item"));
                                        let item = vf
                                            .base
                                            .as_ref()
                                            .map(|(_, v)| v.clone())
                                            .unwrap_or_else(|| PREVIOUS_ITEM.to_owned());
                                        let grp = axes
                                            .rows
                                            .iter()
                                            .chain(&axes.cols)
                                            .find(|f| f.col == col)
                                            .map(|f| f.group.clone())
                                            .unwrap_or(GroupBy::None);
                                        let base_items = self.distinct_items_for_col_arc(model, col, &grp);
                                        let prev_lbl = crate::i18n::pick("（上一项）", "(previous)");
                                        let next_lbl = crate::i18n::pick("（下一项）", "(next)");
                                        let display = |item: &str| match item {
                                            PREVIOUS_ITEM => prev_lbl.to_owned(),
                                            NEXT_ITEM => next_lbl.to_owned(),
                                            _ => base_items
                                                .iter()
                                                .find(|it| member_matches(&it.key, item))
                                                .map(|it| it.label.clone())
                                                .unwrap_or_else(|| member_caption(item).into_owned()),
                                        };
                                        let cur_item_lbl = display(&item);
                                        ui_kit::combo_box_custom(
                                            ui,
                                            "pivot_base_item",
                                            &cur_item_lbl,
                                            240.0,
                                            |ui, close| {
                                                let search_id = egui::Id::new((
                                                    "pivot_base_item_search",
                                                    pid,
                                                    vi,
                                                    col,
                                                ));
                                                let mut base_item_search: String = ui
                                                    .ctx()
                                                    .data(|d| d.get_temp::<String>(search_id))
                                                    .unwrap_or_default();
                                                let search_resp = ui_kit::singleline_edit(
                                                    ui,
                                                    &mut base_item_search,
                                                    |te| {
                                                        te.desired_width(224.0).hint_text(
                                                            crate::i18n::pick(
                                                                "搜索基本项…",
                                                                "Search base item…",
                                                            ),
                                                        )
                                                    },
                                                );
                                                if search_resp.changed() {
                                                    ui.ctx().data_mut(|d| {
                                                        d.insert_temp(
                                                            search_id,
                                                            base_item_search.clone(),
                                                        );
                                                    });
                                                }
                                                ui.add_space(4.0);
                                                let q = base_item_search.trim();
                                                let prev_match = q.is_empty()
                                                    || prev_lbl
                                                        .to_lowercase()
                                                        .contains(&q.to_lowercase());
                                                let next_match = q.is_empty()
                                                    || next_lbl
                                                        .to_lowercase()
                                                        .contains(&q.to_lowercase());
                                                // Cache filtered item indices by (Arc ptr, len, query) so
                                                // scrolling/hovering a 50k base-item list stays O(visible).
                                                #[derive(Clone)]
                                                struct BaseItemFilterCache {
                                                    ptr: usize,
                                                    len: usize,
                                                    query: String,
                                                    indices: std::sync::Arc<[usize]>,
                                                }
                                                let cache_id = egui::Id::new("pivot_base_item_flt");
                                                let arc_ptr = base_items.as_ptr() as usize;
                                                let filtered_indices: std::sync::Arc<[usize]> =
                                                    if q.is_empty() {
                                                        std::sync::Arc::from([])
                                                    } else if let Some(c) = ui.ctx().data(|d| {
                                                        d.get_temp::<BaseItemFilterCache>(cache_id)
                                                    }) && c.ptr == arc_ptr
                                                        && c.len == base_items.len()
                                                        && c.query == q
                                                    {
                                                        c.indices
                                                    } else {
                                                        let matched: Vec<usize> = base_items
                                                            .iter()
                                                            .enumerate()
                                                            .filter(|(_, it)| {
                                                                pivot_item_matches_query(it, q)
                                                            })
                                                            .map(|(idx, _)| idx)
                                                            .collect();
                                                        let arc: std::sync::Arc<[usize]> =
                                                            std::sync::Arc::from(matched);
                                                        ui.ctx().data_mut(|d| {
                                                            d.insert_temp(
                                                                cache_id,
                                                                BaseItemFilterCache {
                                                                    ptr: arc_ptr,
                                                                    len: base_items.len(),
                                                                    query: q.to_owned(),
                                                                    indices: std::sync::Arc::clone(
                                                                        &arc,
                                                                    ),
                                                                },
                                                            );
                                                        });
                                                        arc
                                                    };
                                                let mut specials: [(&str, &str); 2] = [("", ""); 2];
                                                let mut n_specials = 0usize;
                                                if prev_match {
                                                    specials[n_specials] = (PREVIOUS_ITEM, prev_lbl);
                                                    n_specials += 1;
                                                }
                                                if next_match {
                                                    specials[n_specials] = (NEXT_ITEM, next_lbl);
                                                    n_specials += 1;
                                                }
                                                let dyn_count = if q.is_empty() {
                                                    base_items.len()
                                                } else {
                                                    filtered_indices.len()
                                                };
                                                let total_rows = n_specials + dyn_count;
                                                let row_h = 24.0_f32;
                                                let list_h =
                                                    ((total_rows.max(1) as f32) * (row_h + 2.0))
                                                        .min(200.0);
                                                egui::ScrollArea::vertical()
                                                    .id_salt("pivot_base_item_scroll")
                                                    .max_height(list_h)
                                                    .auto_shrink([false, false])
                                                    .show_rows(ui, row_h, total_rows, |ui, range| {
                                                        for row_i in range {
                                                            let (choice_key, choice_label): (
                                                                &str,
                                                                &str,
                                                            ) = if row_i < n_specials {
                                                                specials[row_i]
                                                            } else {
                                                                let bi = row_i - n_specials;
                                                                let real_idx = if q.is_empty() {
                                                                    bi
                                                                } else {
                                                                    filtered_indices[bi]
                                                                };
                                                                let it = &base_items[real_idx];
                                                                (it.key.as_str(), it.label.as_str())
                                                            };
                                                            if ui_kit::combo_option_row(
                                                                ui,
                                                                choice_label,
                                                                member_matches(choice_key, &item),
                                                                218.0,
                                                            )
                                                            .clicked()
                                                            {
                                                                vf.base = Some((
                                                                    col,
                                                                    choice_key.to_owned(),
                                                                ));
                                                                *close = true;
                                                            }
                                                        }
                                                    });
                                            },
                                        );
                                        ui.end_row();
                                    }
                                }
                                ui.label(crate::i18n::pick("数字格式", "Number Format"));
                                ui.horizontal(|ui| {
                                    let fmt_sel_lbl = if fmt_draft.is_empty() {
                                        crate::i18n::pick("自动（推荐）", "Auto (Recommended)")
                                    } else {
                                        fmt_draft.as_str()
                                    };
                                    let mut picked_fmt: Option<String> = None;
                                    let fmt_combo_w = if en { 184.0_f32 } else { 168.0_f32 };
                                    ui_kit::combo_box_custom(
                                        ui,
                                        "pvs_fmt",
                                        fmt_sel_lbl,
                                        fmt_combo_w,
                                        |ui, close| {
                                            for &(lbl, code) in NUMBER_FORMAT_PRESETS {
                                                if ui_kit::combo_option_row(
                                                    ui,
                                                    num_fmt_preset_label(lbl, code),
                                                    fmt_draft == code,
                                                    fmt_combo_w - 12.0_f32,
                                                )
                                                .clicked()
                                                {
                                                    picked_fmt = Some(code.to_string());
                                                    *close = true;
                                                }
                                            }
                                        },
                                    );
                                    if let Some(code) = picked_fmt {
                                        *fmt_draft = code;
                                    }
                                    if ui_kit::selectable_item(
                                        ui,
                                        self.pivot_ui.val_fmt_picker_open,
                                        crate::i18n::pick("数字格式…", "Number Format…"),
                                    )
                                        .on_hover_text(crate::i18n::pick(
                                            "展开分类、小数位、千分位与货币符号可视化格式面板",
                                            "Show visual format builder for category, decimals, separators, and currency symbols",
                                        ))
                                        .clicked()
                                    {
                                        self.pivot_ui.val_fmt_picker_open = !self.pivot_ui.val_fmt_picker_open;
                                    }
                                });
                                ui.end_row();

                                if self.pivot_ui.val_fmt_picker_open {
                                    ui.label(crate::i18n::pick("格式构建器", "Format Builder"));
                                    ui.vertical(|ui| {
                                        let preview_code = if fmt_draft.trim().is_empty() {
                                            "General"
                                        } else {
                                            fmt_draft.trim()
                                        };
                                        let sample = sheetcore::style::format_value(
                                            &Value::Number(12345.678),
                                            preview_code,
                                        );
                                        let sample_text = if en {
                                            format!("Sample (12345.678): {sample}")
                                        } else {
                                            format!("示例预览 (12345.678)：{sample}")
                                        };
                                        ui.label(
                                            egui::RichText::new(sample_text)
                                                .size(11.0)
                                                .strong()
                                                .color(theme::palette().accent),
                                        );
                                        ui.horizontal_wrapped(|ui| {
                                            for &(zh_lbl, en_lbl, code) in &[
                                                ("常规", "General", ""),
                                                ("整数", "Integer", "#,##0"),
                                                ("两位小数", "2 Decimals", "#,##0.00"),
                                                ("货币 ¥", "Currency ¥", "¥#,##0.00"),
                                                ("会计 ¥", "Accounting ¥", "_ ¥* #,##0.00_ ;_ ¥* -#,##0.00_ ;_ ¥* \"-\"??_ ;_ @_ "),
                                                ("美元 $", "USD $", "$#,##0.00"),
                                                ("欧元 €", "EUR €", "€#,##0.00"),
                                                ("英镑 £", "GBP £", "[$£-809]#,##0.00"),
                                                ("港币 HK$", "HKD HK$", "[$HK$-C04]#,##0.00"),
                                                ("百分比", "Percent", "0.0%"),
                                                ("百分比(2位)", "Percent (2 dec)", "0.00%"),
                                                ("科学计数", "Scientific", "0.00E+00"),
                                                ("日期", "Date", "yyyy-mm-dd"),
                                                ("负红千分位", "Red Negatives", "#,##0.00;[Red]-#,##0.00"),
                                            ] {
                                                let cat_lbl = if en { en_lbl } else { zh_lbl };
                                                if ui_kit::selectable_item(ui, fmt_draft == code, cat_lbl).clicked() {
                                                    *fmt_draft = code.to_string();
                                                }
                                            }
                                        });
                                        ui.add_space(4.0);
                                        let insp = sheetcore::currency::inspect_number_format(fmt_draft);
                                        let mut cur_idx = insp.currency_idx;
                                        let mut cur_mode = insp.currency_mode;
                                        let is_acc = insp.category == 3;
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(crate::i18n::pick(
                                                    "全部币种：",
                                                    "All Currencies:",
                                                ))
                                                    .size(11.0)
                                                    .color(theme::palette().text_weak),
                                            );
                                            let picker_w =
                                                (ui.available_width() - 4.0).clamp(130.0, 186.0);
                                            if crate::wps_dialogs::draw_currency_picker(
                                                ui,
                                                "pivot_val_currency_picker",
                                                &mut cur_idx,
                                                cur_mode,
                                                &mut self.pivot_ui.val_fmt_cur_search,
                                                picker_w,
                                            ) {
                                                let dec = sheetcore::currency::get(cur_idx).default_decimals;
                                                *fmt_draft = if is_acc {
                                                    sheetcore::currency::build_accounting_format(cur_idx, cur_mode, dec)
                                                } else {
                                                    sheetcore::currency::build_currency_format(cur_idx, cur_mode, dec, 0)
                                                };
                                            }
                                        });
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                            if ui_kit::compact_button(
                                                ui,
                                                if is_acc {
                                                    crate::i18n::pick("切货币", "Currency")
                                                } else {
                                                    crate::i18n::pick("切会计", "Accounting")
                                                },
                                            )
                                            .clicked()
                                            {
                                                let dec = if insp.category == 2 || insp.category == 3 {
                                                    insp.decimals
                                                } else {
                                                    sheetcore::currency::get(cur_idx).default_decimals
                                                };
                                                *fmt_draft = if is_acc {
                                                    sheetcore::currency::build_currency_format(cur_idx, cur_mode, dec, 0)
                                                } else {
                                                    sheetcore::currency::build_accounting_format(cur_idx, cur_mode, dec)
                                                };
                                            }
                                            let next_mode_lbl = match cur_mode {
                                                sheetcore::currency::CurrencyDisplayMode::Symbol => {
                                                    crate::i18n::pick("ISO码", "ISO Code")
                                                }
                                                sheetcore::currency::CurrencyDisplayMode::IsoCode => {
                                                    crate::i18n::pick("符号", "Symbol")
                                                }
                                            };
                                            if cur_idx != sheetcore::currency::CURRENCY_NONE_IDX
                                                && ui_kit::compact_button(ui, next_mode_lbl)
                                                    .on_hover_text(crate::i18n::pick(
                                                        "切换符号与 ISO 4217 三字码",
                                                        "Toggle between currency symbol and ISO 4217 code",
                                                    ))
                                                    .clicked()
                                            {
                                                cur_mode = match cur_mode {
                                                    sheetcore::currency::CurrencyDisplayMode::Symbol => {
                                                        sheetcore::currency::CurrencyDisplayMode::IsoCode
                                                    }
                                                    sheetcore::currency::CurrencyDisplayMode::IsoCode => {
                                                        sheetcore::currency::CurrencyDisplayMode::Symbol
                                                    }
                                                };
                                                let dec = if insp.category == 2 || insp.category == 3 {
                                                    insp.decimals
                                                } else {
                                                    sheetcore::currency::get(cur_idx).default_decimals
                                                };
                                                *fmt_draft = if is_acc {
                                                    sheetcore::currency::build_accounting_format(cur_idx, cur_mode, dec)
                                                } else {
                                                    sheetcore::currency::build_currency_format(cur_idx, cur_mode, dec, 0)
                                                };
                                            }
                                        });
                                    });
                                    ui.end_row();
                                }

                                ui.label(crate::i18n::pick("自定义格式码", "Custom Format"));
                                let _ = ui_kit::singleline_input(
                                    ui,
                                    fmt_draft,
                                    240.0,
                                    crate::i18n::pick(
                                        "留空按汇总/百分比自动匹配",
                                        "Leave blank to auto-format by aggregation/percentage",
                                    ),
                                );
                                ui.end_row();

                                ui.label(crate::i18n::pick("可视化增强", "Visuals"));
                                ui.checkbox(
                                    &mut vext.data_bar,
                                    crate::i18n::pick(
                                        "在此值列显示格内数据条",
                                        "Show in-cell data bars in this value column",
                                    ),
                                );
                                ui.end_row();
                            });
                        });

                        let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                            ui,
                            crate::i18n::pick("应用", "Apply"),
                            true,
                            crate::i18n::pick("取消", "Cancel"),
                        );
                        if cancel_clicked {
                            self.pivot_ui.val_fmt_picker_open = false;
                            keep_open = false;
                        }
                        if ok_clicked {
                            vf.label = (!name_draft.trim().is_empty())
                                .then(|| name_draft.trim().to_string());
                            vext.num_format = (!fmt_draft.trim().is_empty())
                                .then(|| fmt_draft.trim().to_string());
                            edited.spec.values[vi] = vf.clone();
                            edited.options.val_ext[vi] = vext.clone();
                            applied = Some(if en {
                                format!("Update value field \"{fname}\" settings")
                            } else {
                                format!("修改值字段「{fname}」设置")
                            });
                            self.pivot_ui.val_fmt_picker_open = false;
                            keep_open = false;
                        }
                    });
            }
            FieldSettingsPopup::Axis {
                pivot_id: _,
                is_row,
                field_idx,
                field,
                ext,
                field_kind,
                bucket_step,
                top_n_count,
                search,
                selected: sel_set,
                distinct_items,
                scope,
            } => {
                let fi = *field_idx;
                let row_flag = *is_row;
                let fkind = *field_kind;
                let zone = if row_flag { PivotZone::Row } else { PivotZone::Col };
                if zone.col_at(&edited, fi) != Some(field.col) {
                    return;
                }
                let model_snap = Self::clone_pivot_light(&edited);
                scope.sync(ctx, distinct_items, || {
                    let mut model = Self::clone_pivot_light(&edited);
                    let (axis, target) = if row_flag {
                        (&mut model.spec.rows[fi], PivotFilterTarget::RowField(fi))
                    } else {
                        (&mut model.spec.cols[fi], PivotFilterTarget::ColField(fi))
                    };
                    axis.group = field.group.clone();
                    self.pivot_scope_job(model, target)
                });
                let fname = self.field_header_name(&model_snap, field.col);
                let val_names = self.source_sheet_index_of(&model_snap)
                    .map(|si| model_snap.all_value_captions(self.wb.sheet(si))).unwrap_or_default();
                let mut group_changed = false;
                let mut quick_ym = false;

                let group_by_label = |g: &GroupBy| -> String {
                    if !en {
                        return g.label();
                    }
                    match g.part() {
                        GroupBy::None => "Ungrouped".into(),
                        GroupBy::Year => "Years".into(),
                        GroupBy::Quarter => "Quarters".into(),
                        GroupBy::Month => "Months".into(),
                        GroupBy::Week => "Weeks".into(),
                        GroupBy::Day => "Days".into(),
                        GroupBy::Hours => "Hours".into(),
                        GroupBy::Minutes => "Minutes".into(),
                        GroupBy::Seconds => "Seconds".into(),
                        GroupBy::DayInterval { step_days, .. } => format!("Every {step_days} days"),
                        GroupBy::Bucket(n) => format!("Bins of {n}"),
                        GroupBy::MonthOfYear => "Month of Year".into(),
                        GroupBy::QuarterOfYear => "Quarter of Year".into(),
                        GroupBy::BoundedBucket { start, end, step, .. } => {
                            format!("{start} to {end}, by {step}")
                        }
                        GroupBy::Manual(_) => "Manual Group".into(),
                        GroupBy::DateBounds { .. } => "Dates".into(),
                    }
                };

                let win_title = if en {
                    format!("Field Settings · {fname}")
                } else {
                    format!("字段设置 · {fname}")
                };
                let pal = theme::palette();
                ui_kit::window(ctx, &win_title, if en { 480.0_f32 } else { 420.0_f32 })
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.spacing_mut().item_spacing.y = 8.0;
                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            egui::Grid::new("pivot_axis_set_grid")
                                .num_columns(2)
                                .spacing([10.0, 6.0])
                                .show(ui, |ui| {
                                ui.label(crate::i18n::pick("分组方式", "Grouping"));
                                ui.horizontal(|ui| {
                                    let grp_lbl = group_by_label(&field.group);
                                    let mut picked_grp: Option<GroupBy> = None;
                                    let grp_w = if en { 148.0_f32 } else { 136.0_f32 };
                                    ui_kit::combo_box_custom(
                                        ui,
                                        "pas_grp",
                                        &grp_lbl,
                                        grp_w,
                                        |ui, close| {
                                            for g in [
                                                GroupBy::None,
                                                GroupBy::Year,
                                                GroupBy::Quarter,
                                                GroupBy::Month,
                                                GroupBy::Week,
                                                GroupBy::Day,
                                            ] {
                                                let gl = group_by_label(&g);
                                                if ui_kit::combo_option_row(
                                                    ui,
                                                    &gl,
                                                    field.group == g,
                                                    grp_w - 12.0_f32,
                                                )
                                                .clicked()
                                                {
                                                    picked_grp = Some(g);
                                                    *close = true;
                                                }
                                            }
                                            let is_b = matches!(field.group, GroupBy::Bucket(_));
                                            if ui_kit::combo_option_row(
                                                ui,
                                                crate::i18n::pick("按数值区间", "Numeric Bins"),
                                                is_b,
                                                grp_w - 12.0_f32,
                                            )
                                            .clicked()
                                            {
                                                if !is_b {
                                                    let w = bucket_step
                                                        .trim()
                                                        .parse::<f64>()
                                                        .unwrap_or(100.0)
                                                        .max(0.01);
                                                    picked_grp = Some(GroupBy::Bucket(w));
                                                }
                                                *close = true;
                                            }
                                        },
                                    );
                                    if let Some(g) = picked_grp
                                        && field.group != g
                                    {
                                        field.group = g;
                                        group_changed = true;
                                    }
                                    if matches!(field.group, GroupBy::Bucket(_)) {
                                        ui.label(crate::i18n::pick("步长", "Step"));
                                        if ui_kit::singleline_edit(ui, bucket_step, |te| {
                                            te.desired_width(60.0)
                                        })
                                        .changed()
                                        {
                                            if let Ok(w) = bucket_step.trim().parse::<f64>()
                                                && w.is_finite()
                                                && w > 0.0
                                            {
                                                field.group = GroupBy::Bucket(w);
                                                group_changed = true;
                                            }
                                        }
                                    } else if fkind == FieldKind::Date
                                        && ui_kit::compact_button(
                                            ui,
                                            crate::i18n::pick("年+月组合", "Year + Month"),
                                        )
                                        .on_hover_text(crate::i18n::pick(
                                            "一键展开为「按年 → 按月」两级层次",
                                            "Expand into a two-level Year → Month hierarchy",
                                        ))
                                        .clicked()
                                    {
                                        quick_ym = true;
                                    }
                                });
                                ui.end_row();

                                ui.label(crate::i18n::pick("排序方式", "Sort Order"));
                                let sort_lbl = if en {
                                    match ext.sort {
                                        FieldSortMode::PinyinAsc => "Label Ascending (A→Z)",
                                        FieldSortMode::PinyinDesc => "Label Descending (Z→A)",
                                        FieldSortMode::ValueDesc(_) => "By Value (Descending)",
                                        FieldSortMode::ValueAsc(_) => "By Value (Ascending)",
                                        FieldSortMode::Source => "Data Source Order",
                                        FieldSortMode::Manual => "Manual Sort",
                                    }
                                } else {
                                    ext.sort.label()
                                };
                                let mut picked_sort: Option<FieldSortMode> = None;
                                let sort_w = if en { 270.0_f32 } else { 236.0_f32 };
                                ui_kit::combo_box_custom(
                                    ui,
                                    "pas_sort",
                                    sort_lbl,
                                    sort_w,
                                    |ui, close| {
                                        if ui_kit::combo_option_row(
                                            ui,
                                            crate::i18n::pick(
                                                "标签升序 (A→Z)",
                                                "Label Ascending (A→Z)",
                                            ),
                                            ext.sort == FieldSortMode::PinyinAsc,
                                            sort_w - 12.0_f32,
                                        )
                                        .clicked()
                                        {
                                            picked_sort = Some(FieldSortMode::PinyinAsc);
                                            *close = true;
                                        }
                                        if ui_kit::combo_option_row(
                                            ui,
                                            crate::i18n::pick(
                                                "标签降序 (Z→A)",
                                                "Label Descending (Z→A)",
                                            ),
                                            ext.sort == FieldSortMode::PinyinDesc,
                                            sort_w - 12.0_f32,
                                        )
                                        .clicked()
                                        {
                                            picked_sort = Some(FieldSortMode::PinyinDesc);
                                            *close = true;
                                        }
                                        for (vi, vn) in val_names.iter().enumerate() {
                                            let desc_lbl = if en {
                                                format!("By \"{vn}\" (High→Low)")
                                            } else {
                                                format!("按「{vn}」降序")
                                            };
                                            if ui_kit::combo_option_row(
                                                ui,
                                                &desc_lbl,
                                                ext.sort == FieldSortMode::ValueDesc(vi),
                                                sort_w - 12.0_f32,
                                            )
                                            .clicked()
                                            {
                                                picked_sort = Some(FieldSortMode::ValueDesc(vi));
                                                *close = true;
                                            }
                                            let asc_lbl = if en {
                                                format!("By \"{vn}\" (Low→High)")
                                            } else {
                                                format!("按「{vn}」升序")
                                            };
                                            if ui_kit::combo_option_row(
                                                ui,
                                                &asc_lbl,
                                                ext.sort == FieldSortMode::ValueAsc(vi),
                                                sort_w - 12.0_f32,
                                            )
                                            .clicked()
                                            {
                                                picked_sort = Some(FieldSortMode::ValueAsc(vi));
                                                *close = true;
                                            }
                                        }
                                        if ui_kit::combo_option_row(
                                            ui,
                                            crate::i18n::pick("数据源顺序", "Data Source Order"),
                                            ext.sort == FieldSortMode::Source,
                                            sort_w - 12.0_f32,
                                        )
                                        .clicked()
                                        {
                                            picked_sort = Some(FieldSortMode::Source);
                                            *close = true;
                                        }
                                    },
                                );
                                if let Some(s) = picked_sort {
                                    ext.sort = s;
                                }
                                ui.end_row();

                                ui.label(crate::i18n::pick("前十项筛选", "Top 10 Filter"));
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 5.0;
                                    ui.horizontal(|ui| {
                                        let mut on = ext.top_n.is_some();
                                        if ui
                                            .add_enabled(
                                                !val_names.is_empty() || on,
                                                egui::Checkbox::without_text(&mut on),
                                            )
                                            .changed()
                                        {
                                            if on {
                                                ext.top_n =
                                                    Some(TopNFilter::items(TopNKind::Top, 10, 0));
                                            } else {
                                                ext.top_n = None;
                                            }
                                        }
                                        if let Some(tn) = ext.top_n.as_mut() {
                                            ui_kit::combo_box(
                                                ui,
                                                "pas_tn_kind",
                                                &mut tn.kind,
                                                &[
                                                    (TopNKind::Top, crate::i18n::pick("前", "Top")),
                                                    (
                                                        TopNKind::Bottom,
                                                        crate::i18n::pick("后", "Bottom"),
                                                    ),
                                                ],
                                                if en { 78.0_f32 } else { 64.0_f32 },
                                            );
                                            let _ = ui_kit::singleline_edit(
                                                ui,
                                                top_n_count,
                                                |te| te.desired_width(52.0),
                                            );
                                            let rank_opts = [
                                                (
                                                    TopNMode::Items,
                                                    crate::i18n::pick("项数", "Items"),
                                                ),
                                                (
                                                    TopNMode::Percent,
                                                    crate::i18n::pick("百分比", "Percent"),
                                                ),
                                                (
                                                    TopNMode::Sum,
                                                    crate::i18n::pick("求和", "Sum"),
                                                ),
                                            ];
                                            ui_kit::combo_box(
                                                ui,
                                                "pivot_ranking_unit",
                                                &mut tn.mode,
                                                &rank_opts,
                                                if en { 82.0_f32 } else { 68.0_f32 },
                                            );
                                            if let Some(value) = tn.mode.parse_threshold(top_n_count)
                                            {
                                                tn.threshold = value;
                                            }
                                        } else {
                                            ui.label(
                                                egui::RichText::new(crate::i18n::pick(
                                                    "关闭（显示全部）",
                                                    "Off (Show all)",
                                                ))
                                                .weak(),
                                            );
                                        }
                                    });
                                    if let Some(tn) = ext.top_n.as_mut()
                                        && val_names.len() > 1
                                    {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(crate::i18n::pick(
                                                    "依据值：",
                                                    "By Value:",
                                                ))
                                                    .size(11.0)
                                                    .color(theme::palette().text_weak),
                                            );
                                            let cur_vi = tn.value_idx.min(val_names.len() - 1);
                                            tn.value_idx = cur_vi;
                                            let mut picked_vi: Option<usize> = None;
                                            ui_kit::combo_box_custom(
                                                ui,
                                                "pas_tn_val",
                                                &val_names[cur_vi],
                                                176.0,
                                                |ui, close| {
                                                    for (vi, vn) in val_names.iter().enumerate() {
                                                        if ui_kit::combo_option_row(
                                                            ui,
                                                            vn,
                                                            tn.value_idx == vi,
                                                            164.0,
                                                        )
                                                        .clicked()
                                                        {
                                                            picked_vi = Some(vi);
                                                            *close = true;
                                                        }
                                                    }
                                                },
                                            );
                                            if let Some(vi) = picked_vi {
                                                tn.value_idx = vi;
                                            }
                                        });
                                    }
                                });
                                ui.end_row();

                                ui.label(crate::i18n::pick("分类汇总", "Subtotals"));
                                ui.vertical(|ui| {
                                    let cur_mode = ext.effective_subtotal_mode();
                                    let mut kind_sel: u8 = match cur_mode {
                                        SubtotalMode::Auto => 0,
                                        SubtotalMode::None => 1,
                                        SubtotalMode::Custom(_) => 2,
                                    };
                                    ui.horizontal(|ui| {
                                        if ui
                                            .radio_value(
                                                &mut kind_sel,
                                                0,
                                                crate::i18n::pick("自动", "Automatic"),
                                            )
                                            .changed()
                                        {
                                            ext.set_subtotal_mode(SubtotalMode::Auto);
                                        }
                                        if ui
                                            .radio_value(
                                                &mut kind_sel,
                                                1,
                                                crate::i18n::pick("无", "None"),
                                            )
                                            .changed()
                                        {
                                            ext.set_subtotal_mode(SubtotalMode::None);
                                        }
                                        if ui
                                            .radio_value(
                                                &mut kind_sel,
                                                2,
                                                crate::i18n::pick("自定义", "Custom"),
                                            )
                                            .changed()
                                        {
                                            let init = match cur_mode {
                                                SubtotalMode::Custom(v) if !v.is_empty() => v,
                                                _ => vec![Agg::Sum],
                                            };
                                            ext.set_subtotal_mode(SubtotalMode::Custom(init));
                                        }
                                    });
                                    if let SubtotalMode::Custom(mut aggs) = ext.effective_subtotal_mode() {
                                        let mut changed = false;
                                        ui.horizontal_wrapped(|ui| {
                                            for &a in Agg::NATIVE {
                                                let mut on = aggs.contains(&a);
                                                if ui
                                                    .checkbox(&mut on, crate::i18n::tr(a.label()))
                                                    .changed()
                                                {
                                                    changed = true;
                                                    if on {
                                                        if !aggs.contains(&a) {
                                                            aggs.push(a);
                                                        }
                                                    } else {
                                                        aggs.retain(|&x| x != a);
                                                    }
                                                }
                                            }
                                        });
                                        if changed {
                                            if aggs.is_empty() {
                                                ext.set_subtotal_mode(SubtotalMode::None);
                                            } else {
                                                // 按 Agg::NATIVE 固定顺序排列，与 WPS 保持一致
                                                let ordered: Vec<Agg> = Agg::NATIVE
                                                    .iter()
                                                    .copied()
                                                    .filter(|a| aggs.contains(a))
                                                    .collect();
                                                ext.set_subtotal_mode(SubtotalMode::Custom(ordered));
                                            }
                                        }
                                    }
                                });
                                ui.end_row();

                                ui.label(crate::i18n::pick("布局与打印", "Layout & Print"));
                                ui.vertical(|ui| {
                                    ui.checkbox(
                                        &mut ext.repeat_labels,
                                        crate::i18n::pick("重复项目标签", "Repeat item labels"),
                                    );
                                    if row_flag {
                                        ui.checkbox(
                                            &mut ext.blank_line,
                                            crate::i18n::pick(
                                                "每个项目后插入空行",
                                                "Insert blank line after each item label",
                                            ),
                                        );
                                    }
                                    ui.checkbox(
                                        &mut ext.show_all_items,
                                        crate::i18n::pick(
                                            "显示无数据的项目",
                                            "Show items with no data",
                                        ),
                                    );
                                });
                                ui.end_row();
                            });
                        });

                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui_kit::dialog_section_title(
                                ui,
                                crate::i18n::pick("筛选项目", "Filter Items"),
                            );
                            ui.add_space(4.0);
                            let flt_w = ui.available_width().max(200.0);
                            scope.show_warning(ui);
                            let Some(shown_items) = scope.list(distinct_items) else {
                                grid_filter::scope::draw_loading(ui, flt_w, 150.0);
                                return;
                            };
                            let flt_out = ui_kit::filter_list_box(
                                ui,
                                ui_kit::FilterListConfig {
                                    scroll_salt: "pas_items_scroll",
                                    width: flt_w,
                                    list_height: 150.0,
                                    search_hint: crate::i18n::pick("搜索项目…", "Search items…"),
                                    empty_text: crate::i18n::pick("无匹配项", "No matching items"),
                                    row_height: 22.0,
                                },
                                search,
                                shown_items,
                                |it| it.key.as_str(),
                                |it| it.label.as_str(),
                                pivot_item_matches_query,
                                sel_set,
                            );
                            if flt_out.changed {
                                ext.hidden_items = distinct_items
                                    .iter()
                                    .filter(|it| !sel_set.contains(&it.key))
                                    .map(|it| it.key.clone())
                                    .collect();
                            }
                        });

                        let has_selection = distinct_items.is_empty() || scope.list(distinct_items)
                            .is_some_and(|items| items.iter().any(|it| sel_set.contains(&it.key)));
                        let step_valid = !matches!(field.group, GroupBy::Bucket(_))
                            || bucket_step.trim().parse::<f64>().is_ok_and(|w| w.is_finite() && w > 0.0);
                        if !step_valid {
                            ui.colored_label(ui.visuals().error_fg_color,
                                crate::i18n::pick("步长必须是大于零的数字", "Enter a positive numeric step"));
                        }
                        let rank_valid = ext
                            .top_n
                            .is_none_or(|r| r.mode.parse_threshold(top_n_count).is_some());
                        ui_kit::footer(ui, |ui| {
                            if ui_kit::secondary_button(ui, crate::i18n::pick("取消", "Cancel"))
                                .clicked()
                            {
                                keep_open = false;
                            }
                            let apply = ui.add_enabled_ui(has_selection && rank_valid && step_valid, |ui| {
                                ui_kit::primary_button(ui, crate::i18n::pick("应用", "Apply"))
                            });
                            apply.response.on_disabled_hover_text(if !step_valid {
                                crate::i18n::pick("步长必须是大于零的数字", "Enter a positive numeric step")
                            } else if rank_valid {
                                crate::i18n::pick("请至少勾选一项", "Select at least one item")
                            } else {
                                crate::i18n::pick(
                                    "请输入非负数，百分比范围为 0 至 100",
                                    "Enter a non-negative number (0 to 100 for percent)",
                                )
                            });
                            if apply.inner.clicked() {
                                let siblings = if row_flag {
                                    &edited.spec.rows
                                } else {
                                    &edited.spec.cols
                                };
                                if siblings[fi].group != field.group
                                    && siblings.iter().enumerate().any(|(i, other)| {
                                        i != fi && other.col == field.col && other.group == field.group
                                    })
                                {
                                    self.status = crate::i18n::pick(
                                        "该字段的相同分组已在此区域中",
                                        "This field already uses the same grouping in this area",
                                    )
                                    .into();
                                    return;
                                }
                                if siblings[fi].group != field.group {
                                    zone.invalidate_collapsed_paths(&mut edited, fi);
                                }
                                if row_flag {
                                    edited.spec.rows[fi] = field.clone();
                                    edited.options.row_ext[fi] = ext.clone();
                                } else {
                                    edited.spec.cols[fi] = field.clone();
                                    edited.options.col_ext[fi] = ext.clone();
                                }
                                applied = Some(if en {
                                    format!("Update field \"{fname}\" settings")
                                } else {
                                    format!("修改字段「{fname}」设置")
                                });
                                keep_open = false;
                            }
                        });
                    });

                if quick_ym {
                    if fields::group_year_month(&mut edited, zone, fi) {
                        applied = Some(if en {
                            format!("Group \"{fname}\" by Year + Month")
                        } else {
                            format!("「{fname}」按年+月层次组合")
                        });
                    }
                    keep_open = false;
                } else if group_changed {
                    let new_items = self.distinct_items_for_col(&model_snap, field.col, &field.group);
                    *distinct_items = new_items;
                    *scope = DialogScope::NotStarted;
                    ext.hidden_items.clear();
                    *sel_set = grid_filter::selected_member_keys(distinct_items, &ext.hidden_items, false);
                }
            }
            FieldSettingsPopup::Filter {
                pivot_id: _,
                filter_idx,
                selected,
                search,
                distinct_items,
                scope,
            } => {
                let fi = *filter_idx;
                if fi >= edited.spec.filters.len() {
                    return;
                }
                let col = edited.spec.filters[fi].col;
                let fname = self.field_header_name(&edited, col);
                scope.sync(ctx, distinct_items, || {
                    self.pivot_scope_job(
                        Self::clone_pivot_light(&edited),
                        PivotFilterTarget::PageFilter(fi),
                    )
                });

                let win_title = if en {
                    format!("Report Filter · {fname}")
                } else {
                    format!("报表筛选 · {fname}")
                };
                ui_kit::window(ctx, &win_title, if en { 360.0_f32 } else { 340.0_f32 })
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        let flt_w = ui.available_width().max(220.0);
                        scope.show_warning(ui);
                        let shown_items = scope.list(distinct_items);
                        if let Some(shown_items) = shown_items {
                            let _ = ui_kit::filter_list_box(
                                ui,
                                ui_kit::FilterListConfig {
                                    scroll_salt: "pfs_scroll",
                                    width: flt_w,
                                    list_height: 210.0,
                                    search_hint: crate::i18n::pick(
                                        "搜索筛选值…",
                                        "Search filter values…",
                                    ),
                                    empty_text: crate::i18n::pick("无匹配项", "No matching items"),
                                    row_height: 22.0,
                                },
                                search,
                                shown_items,
                                |it| it.key.as_str(),
                                |it| it.label.as_str(),
                                pivot_item_matches_query,
                                selected,
                            );
                        } else {
                            grid_filter::scope::draw_loading(ui, flt_w, 210.0);
                        }
                        // 列表已收窄时，至少要勾选一个看得见的项目，避免报表变成空表。
                        let can_confirm = distinct_items.is_empty()
                            || shown_items.is_some_and(|items| {
                                items.iter().any(|it| selected.contains(&it.key))
                            });
                        ui_kit::footer(ui, |ui| {
                            if ui_kit::secondary_button(ui, crate::i18n::pick("取消", "Cancel"))
                                .clicked()
                            {
                                keep_open = false;
                            }
                            let ok_resp = ui.add_enabled_ui(can_confirm, |ui| {
                                ui_kit::primary_button(ui, crate::i18n::pick("确定", "OK"))
                            });
                            if !can_confirm {
                                ok_resp.response.on_disabled_hover_text(crate::i18n::pick(
                                    "请至少勾选一项",
                                    "Select at least one item",
                                ));
                            } else if ok_resp.inner.clicked() {
                                keep_open = false;
                                if *selected
                                    == grid_filter::selected_member_keys(
                                        distinct_items,
                                        &edited.spec.filters[fi].keep,
                                        true,
                                    )
                                {
                                    return;
                                }
                                let all_selected = !distinct_items.is_empty()
                                    && distinct_items
                                        .iter()
                                        .all(|it| selected.contains(&it.key));
                                let new_keep = if all_selected {
                                    Vec::new()
                                } else {
                                    distinct_items
                                        .iter()
                                        .filter(|it| selected.contains(&it.key))
                                        .map(|it| it.key.clone())
                                        .collect()
                                };
                                edited.options.page_multiple.insert(edited.spec.filters[fi].col);
                                edited.spec.filters[fi].keep = new_keep;
                                applied = Some(if en {
                                    format!("Report filter \"{fname}\"")
                                } else {
                                    format!("报表筛选「{fname}」")
                                });
                            }
                        });
                    });
            }
        }

        if let Some(label) = applied {
            self.apply_pivot_field_layout(index, edited, &label, false);
        } else if keep_open && open {
            self.pivot_ui.field_settings = Some(popup);
        }
    }

    // =========================================================================
    // 4. 更改透视表数据源 / 透视表选项 / 计算字段与计算项对话框
    // =========================================================================

    pub(crate) fn draw_pivot_change_source_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.pivot_ui.change_source.take() else {
            return;
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == dlg.pivot_id) else {
            return;
        };
        let pal = theme::palette();
        let en = crate::i18n::is_en();

        // 拾取模式：非模态悬浮条，支持切换工作表拖选新数据源区域
        if dlg.picking {
            if self.interaction.grid_press.is_some() {
                dlg.pick_saw_grid_press = true;
            }
            if self.sheet_idx != dlg.pick_last_sheet {
                dlg.pick_last_sheet = self.sheet_idx;
                dlg.pick_last_sel = self.sel;
                dlg.pick_last_sel_end = self.sel_end;
                dlg.pick_saw_grid_press = false;
            }
            let cur_sh_name = self.wb.sheet(self.sheet_idx).name.clone();
            let sr = self.sel_rect();
            let preview_rect = if sr.0 == sr.2 && sr.1 == sr.3 {
                let reg = sheetcore::sort_filter::current_region(
                    self.wb.sheet(self.sheet_idx),
                    sr.0,
                    sr.1,
                );
                if reg.2 > reg.0 { reg } else { sr }
            } else {
                normalize_source_rect(self.wb.sheet(self.sheet_idx), sr)
            };
            let preview_text = format!(
                "{}!{}:{}",
                cur_sh_name,
                cell_name(preview_rect.0, preview_rect.1),
                cell_name(preview_rect.2, preview_rect.3)
            );
            let mut bar_open = true;
            let mut finish_btn = false;
            let mut cancel_pick = false;
            let bar_out = ui_kit::window(
                ctx,
                crate::i18n::pick("拾取新数据源区域", "Select New Data Source Range"),
                if en { 480.0_f32 } else { 450.0_f32 },
            )
                .collapsible(false)
                .resizable(false)
                .block_background(false)
                .anchor(Align2::CENTER_TOP, [0.0, 96.0])
                .open(&mut bar_open)
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(crate::i18n::pick(
                            "请在表格中拖选新数据源区域（支持切换工作表），松开鼠标自动回填",
                            "Drag to select the new data source range (you can switch sheets); release to fill automatically",
                        ))
                        .size(12.0)
                        .color(pal.text_weak),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(&preview_text)
                                .monospace()
                                .strong()
                                .color(pal.accent),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::secondary_button(ui, crate::i18n::pick("取消", "Cancel"))
                                .clicked()
                            {
                                cancel_pick = true;
                            }
                            if ui_kit::primary_button(ui, crate::i18n::pick("完成拾取", "Done"))
                                .clicked()
                            {
                                finish_btn = true;
                            }
                        });
                    });
                });
            let bar_rect = bar_out.map(|r| r.response.rect);
            let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            if cancel_pick || !bar_open || esc {
                dlg.picking = false;
                dlg.pick_saw_grid_press = false;
                if self.sheet_idx != dlg.orig_sheet_idx && dlg.orig_sheet_idx < self.wb.sheets.len() {
                    self.load_sheet_view(dlg.orig_sheet_idx);
                }
                self.sel = dlg.orig_sel;
                self.sel_end = dlg.orig_sel_end;
                if let Some(opt_draft) = dlg.return_to_options.take() {
                    self.pivot_ui.options_pivot_id = Some(opt_draft.pivot_id);
                    self.pivot_ui.options_draft = Some(opt_draft);
                } else {
                    self.pivot_ui.change_source = Some(dlg);
                }
                return;
            }
            let released = ctx.input(|i| i.time) > dlg.pick_time
                && ctx.input(|i| i.pointer.any_released());
            let over_bar = ctx
                .input(|i| i.pointer.latest_pos())
                .is_some_and(|p| bar_rect.is_some_and(|r| r.contains(p)));
            let sel_changed = self.sheet_idx == dlg.pick_last_sheet
                && (self.sel != dlg.pick_last_sel || self.sel_end != dlg.pick_last_sel_end);
            if finish_btn || (released && !over_bar && (dlg.pick_saw_grid_press || sel_changed)) {
                let picked_si = self.sheet_idx;
                let sh = self.wb.sheet(picked_si);
                let rect = if sr.0 == sr.2 && sr.1 == sr.3 {
                    let reg = sheetcore::sort_filter::current_region(sh, sr.0, sr.1);
                    if reg.2 > reg.0 { reg } else { sr }
                } else {
                    normalize_source_rect(sh, sr)
                };
                dlg.source_sheet_idx = picked_si;
                dlg.source_text = picked_source_label(sh, sr, rect);
                dlg.error_msg = None;
                dlg.picking = false;
                dlg.pick_saw_grid_press = false;
                if self.sheet_idx != dlg.orig_sheet_idx && dlg.orig_sheet_idx < self.wb.sheets.len() {
                    self.load_sheet_view(dlg.orig_sheet_idx);
                }
                self.sel = dlg.orig_sel;
                self.sel_end = dlg.orig_sel_end;
                self.status = if en {
                    format!(
                        "Selected new data source {}!{}",
                        self.wb.sheet(picked_si).name,
                        dlg.source_text
                    )
                } else {
                    format!(
                        "已拾取新数据源 {}!{}",
                        self.wb.sheet(picked_si).name,
                        dlg.source_text
                    )
                };
                if let Some(mut opt_draft) = dlg.return_to_options.take() {
                    opt_draft.source_sheet_idx = picked_si;
                    opt_draft.error_msg = None;
                    self.pivot_ui.source_range_edit = dlg.source_text;
                    self.pivot_ui.options_pivot_id = Some(opt_draft.pivot_id);
                    self.pivot_ui.options_draft = Some(opt_draft);
                    return;
                }
            }
            self.pivot_ui.change_source = Some(dlg);
            return;
        }

        let pivot_name = self.wb.pivots[pidx].name.clone();
        let current_src_desc = format!(
            "{}!{}:{}",
            self.wb.pivots[pidx].source_sheet,
            cell_name(self.wb.pivots[pidx].spec.source.0, self.wb.pivots[pidx].spec.source.1),
            cell_name(self.wb.pivots[pidx].spec.source.2, self.wb.pivots[pidx].spec.source.3)
        );
        let sheet_names: Vec<String> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        dlg.source_sheet_idx = dlg.source_sheet_idx.min(sheet_names.len().saturating_sub(1));

        let parsed_preview =
            parse_pivot_source_text(&self.wb, dlg.source_sheet_idx, &dlg.source_text);
        let will_clamp_auto_expand = if dlg.auto_expand
            && let Ok((si, rect)) = parsed_preview
        {
            let sh = &self.wb.sheets[si];
            let excluded = existing_pivot_rects(&self.wb, si);
            let mut ex_fp = 0xcbf29ce484222325u64;
            for r in &excluded {
                for v in [r.0, r.1, r.2, r.3] {
                    ex_fp ^= v as u64;
                    ex_fp = ex_fp.wrapping_mul(0x100000001b3);
                }
            }
            let key = (sh.identity, sh.cell_revision(), rect, ex_fp);
            if let Some((cid, crev, crect, cfp, cached)) = dlg.expand_probe_cache
                && (cid, crev, crect, cfp) == key
            {
                cached
            } else {
                let res = detect_expanded_source_excluding(sh, rect, &excluded).is_some();
                dlg.expand_probe_cache = Some((key.0, key.1, key.2, key.3, res));
                res
            }
        } else {
            false
        };

        let mut open = true;
        let mut confirm = false;
        let mut cancel = false;
        let mut start_pick = false;
        let mut switched_sheet: Option<usize> = None;

        ui_kit::window(
            ctx,
            crate::i18n::pick("更改数据透视表数据源", "Change PivotTable Data Source"),
            if en { 540.0_f32 } else { 490.0_f32 },
        )
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let sub_text = if en {
                        format!("PivotTable \"{pivot_name}\" · Current Source: {current_src_desc}")
                    } else {
                        format!("透视表「{pivot_name}」 · 当前源：{current_src_desc}")
                    };
                    ui.label(
                        egui::RichText::new(sub_text)
                            .size(12.0)
                            .color(pal.text_weak),
                    );
                    ui.add_space(6.0);
                    egui::Grid::new("pivot_change_src_grid")
                        .num_columns(2)
                        .spacing([10.0, 8.0])
                        .show(ui, |ui| {
                            ui.label(crate::i18n::pick("源工作表", "Source Sheet"));
                            let cur_name = sheet_names
                                .get(dlg.source_sheet_idx)
                                .cloned()
                                .unwrap_or_default();
                            ui_kit::combo_box_custom(
                                ui,
                                "pivot_chg_src_sheet",
                                &cur_name,
                                180.0,
                                |ui, close| {
                                    for (si, name) in sheet_names.iter().enumerate() {
                                        if ui_kit::combo_option_row(
                                            ui,
                                            name,
                                            dlg.source_sheet_idx == si,
                                            168.0,
                                        )
                                        .clicked()
                                        {
                                            if dlg.source_sheet_idx != si {
                                                switched_sheet = Some(si);
                                            }
                                            *close = true;
                                        }
                                    }
                                },
                            );
                            ui.end_row();

                            ui.label(crate::i18n::pick("数据区域", "Table/Range"));
                            ui.horizontal(|ui| {
                                let resp = ui_kit::singleline_input(
                                    ui,
                                    &mut dlg.source_text,
                                    if en { 250.0_f32 } else { 210.0_f32 },
                                    crate::i18n::pick(
                                        "如 A1:H19、A:H 或 Sheet2!A1:D10",
                                        "e.g. A1:H19, A:H, or Sheet2!A1:D10",
                                    ),
                                );
                                if resp.changed() {
                                    dlg.error_msg = None;
                                    if let Ok((si, _)) = parse_pivot_source_text(
                                        &self.wb,
                                        dlg.source_sheet_idx,
                                        &dlg.source_text,
                                    ) {
                                        dlg.source_sheet_idx = si;
                                    }
                                }
                                if ui_kit::compact_button(
                                    ui,
                                    crate::i18n::pick("拾取", "Select"),
                                )
                                .on_hover_text(crate::i18n::pick(
                                    "在工作表中拖选新数据源区域（支持切换工作表）",
                                    "Drag to select the new data source range on a worksheet (sheet switching supported)",
                                ))
                                .clicked()
                                {
                                    start_pick = true;
                                }
                            });
                            ui.end_row();

                            ui.label(crate::i18n::pick("新增行扩展", "Auto-Expand"));
                            ui.checkbox(
                                &mut dlg.auto_expand,
                                crate::i18n::pick(
                                    "刷新时自动包含下方新增行",
                                    "Auto-include new rows added below on refresh",
                                ),
                            );
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    match &parsed_preview {
                        Ok((si, rect)) => {
                            let sh_name = sheet_names.get(*si).map(String::as_str).unwrap_or("");
                            let preview_str = if en {
                                format!(
                                    "Preview: \"{sh_name}\"!{}:{} ({} data rows × {} fields)",
                                    cell_name(rect.0, rect.1),
                                    cell_name(rect.2, rect.3),
                                    rect.2.saturating_sub(rect.0),
                                    rect.3.saturating_sub(rect.1) + 1
                                )
                            } else {
                                format!(
                                    "预览：将切换为「{sh_name}」{}:{}（{} 行数据 × {} 列字段）",
                                    cell_name(rect.0, rect.1),
                                    cell_name(rect.2, rect.3),
                                    rect.2.saturating_sub(rect.0),
                                    rect.3.saturating_sub(rect.1) + 1
                                )
                            };
                            ui.label(
                                egui::RichText::new(preview_str)
                                    .size(11.0)
                                    .color(pal.info_fg),
                            );
                            if will_clamp_auto_expand {
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick(
                                        "提示：所选区域下方已有连续数据，保存时将自动关闭「新增行扩展」以锁定当前范围。",
                                        "Note: Contiguous data exists below the selected range; Auto-Expand will be turned off on save to lock this range.",
                                    ))
                                    .size(11.0)
                                    .color(pal.warn_fg),
                                );
                            }
                        }
                        Err(msg) => {
                            ui.label(egui::RichText::new(msg).size(11.0).color(pal.warn_fg));
                        }
                    }
                });

                if let Some(err) = &dlg.error_msg {
                    let w = ui.available_width();
                    egui::Frame::NONE
                        .fill(pal.err_bg)
                        .stroke(Stroke::new(1.0_f32, pal.err_border()))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width((w - 22.0).max(200.0));
                            ui.label(egui::RichText::new(err).size(12.0).color(pal.err_fg));
                        });
                }

                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    crate::i18n::pick("确定并刷新", "OK & Refresh"),
                    true,
                    crate::i18n::pick("取消", "Cancel"),
                );
                if ok_clicked {
                    confirm = true;
                }
                if cancel_clicked {
                    cancel = true;
                }
            });

        if let Some(new_si) = switched_sheet {
            dlg.source_sheet_idx = new_si;
            dlg.error_msg = None;
            let (multi, single) = find_best_data_region_on_sheet(&self.wb, new_si);
            let auto_rect = multi.or_else(|| {
                single.and_then(|r| {
                    let r2 = r.0.saturating_add(1).min(sheetcore::sync::MAX_ROWS - 1);
                    (r2 > r.0).then_some((r.0, r.1, r2, r.3))
                })
            });
            if let Some(r) = auto_rect {
                dlg.source_text = format!("{}:{}", cell_name(r.0, r.1), cell_name(r.2, r.3));
            }
        }

        if start_pick {
            dlg.picking = true;
            dlg.pick_time = ctx.input(|i| i.time);
            dlg.pick_saw_grid_press = false;
            dlg.pick_last_sheet = self.sheet_idx;
            dlg.pick_last_sel = self.sel;
            dlg.pick_last_sel_end = self.sel_end;
            dlg.orig_sheet_idx = self.sheet_idx;
            dlg.orig_sel = self.sel;
            dlg.orig_sel_end = self.sel_end;
            self.status = crate::i18n::pick(
                "请在表格中拖选新数据源区域（支持切换工作表），松开鼠标自动填入",
                "Drag to select the new data source range on a worksheet (you can switch sheets); release to fill",
            )
            .into();
            self.pivot_ui.change_source = Some(dlg);
            return;
        }

        if confirm {
            match self.apply_pivot_source_change(
                dlg.pivot_id,
                dlg.source_sheet_idx,
                &dlg.source_text,
                dlg.auto_expand,
            ) {
                Ok(()) => {}
                Err(reason) => {
                    self.status = reason.clone();
                    dlg.error_msg = Some(reason);
                    self.pivot_ui.change_source = Some(dlg);
                }
            }
        } else if !cancel && open {
            self.pivot_ui.change_source = Some(dlg);
        }
    }

    // `draw_pivot_options_dialog` 已移至 `pivot_ui/options_dialog.rs`（WPS 6 页签完整选项）

    // =========================================================================
    // 5. 网格内透视表覆层：数据条 / 极值高亮 / 折叠按钮 / 筛选箭头 / 源数据变动浮标 / 经典拖放区
    // =========================================================================

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_pivot_grid_overlays<FX, FY>(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        gx: FX,
        gy: FY,
        cols: &sheetcore::layout::Axis,
        rows: &sheetcore::layout::Axis,
        grid_vis: Rect,
        frozen_rows: u32,
        frozen_cols: u32,
        body_start_x: f32,
        body_start_y: f32,
        scale: f32,
        readonly: bool,
    ) where
        FX: Fn(u32) -> f32,
        FY: Fn(u32) -> f32,
    {
        self.pivot_ui.overlay_hit_rects.clear();
        let scale = scale.max(0.1);
        self.pivot_ui.last_grid_origin = Some((gx(0), gy(0), scale, grid_vis));
        let sheet_idx = self.sheet_idx;
        let pivots_on_sheet: Vec<usize> = self
            .wb
            .pivots
            .iter()
            .enumerate()
            .filter_map(|(i, p)| (p.target_sheet == sheet_idx).then_some(i))
            .collect();
        if pivots_on_sheet.is_empty() {
            return;
        }

        // 透视表画布浮层（[+]/[-] 折叠钮、筛选漏斗、数据条、过期胶囊）必须跟随纸面语义：
        // Dark + 白纸网格模式下切换到浅色纸面控件，避免白底上出现黑方块按钮。
        let pal = self.effective_grid_palette().canvas_ui_palette();
        let pass_nr = ui.ctx().cumulative_pass_nr();
        let mut collapse_click: Option<(u64, bool, Vec<String>)> = None;
        let mut filter_click: Option<(u64, PivotFilterTarget, Pos2)> = None;
        let mut overlay_ctx_click = None;
        let mut stale_refresh_id: Option<u64> = None;
        let mut auto_refresh_pending = false;
        let mut expand_cache_updates: Vec<(u64, (u64, u64, (u32, u32, u32, u32), u64, u32))> =
            Vec::new();
        let mut classic_drop: Option<(usize, PivotDragPayload, PivotZone)> = None;
        let mut hit_rects: Vec<Rect> = Vec::new();

        // 按单元格所在冻结/滚动窗格返回精确裁剪区，避免冻结线外滚入的按钮压在冻结表头上
        let pane_clip_for = |r: u32, c: u32| -> Rect {
            let (x_min, x_max) = if frozen_cols > 0 {
                if c < frozen_cols {
                    (grid_vis.left(), body_start_x.min(grid_vis.right()))
                } else {
                    (body_start_x.max(grid_vis.left()), grid_vis.right())
                }
            } else {
                (grid_vis.left(), grid_vis.right())
            };
            let (y_min, y_max) = if frozen_rows > 0 {
                if r < frozen_rows {
                    (grid_vis.top(), body_start_y.min(grid_vis.bottom()))
                } else {
                    (body_start_y.max(grid_vis.top()), grid_vis.bottom())
                }
            } else {
                (grid_vis.top(), grid_vis.bottom())
            };
            if x_max <= x_min || y_max <= y_min {
                Rect::NOTHING
            } else {
                Rect::from_min_max(Pos2::new(x_min, y_min), Pos2::new(x_max, y_max))
            }
        };

        for &pidx in &pivots_on_sheet {
            let model = &self.wb.pivots[pidx];
            let meta = &model.last_meta;
            let (pr1, pc1, pr2, pc2) = model.rect;
            let crosses_freeze = (frozen_rows > 0 && pr1 < frozen_rows && pr2 >= frozen_rows)
                || (frozen_cols > 0 && pc1 < frozen_cols && pc2 >= frozen_cols);
            let p_x0 = gx(pc1);
            let p_y0 = gy(pr1);
            let p_x1 = gx(pc2) + cols.size(pc2) * scale;
            let p_y1 = gy(pr2) + rows.size(pr2) * scale;
            let p_screen = Rect::from_min_max(
                Pos2::new(p_x0.min(p_x1), p_y0.min(p_y1)),
                Pos2::new(p_x0.max(p_x1), p_y0.max(p_y1)),
            );
            if !crosses_freeze && !p_screen.intersects(grid_vis.expand(60.0)) {
                continue;
            }

            // Compute visible frozen + scrolled row ranges once per pivot (O(log R) via binary search
            // on monotonic `gy(r)` for body rows) instead of scanning all 10k-50k pivot rows per frame.
            let frozen_row_range = if frozen_rows > 0 && pr1 < frozen_rows {
                pr1..=pr2.min(frozen_rows - 1)
            } else {
                1..=0
            };
            let body_lo = pr1.max(frozen_rows);
            let body_row_range = if body_lo <= pr2 {
                let body_vis_top = if frozen_rows > 0 {
                    body_start_y.max(grid_vis.top())
                } else {
                    grid_vis.top()
                };
                let body_vis_bot = grid_vis.bottom();
                if body_vis_bot < body_vis_top {
                    1..=0
                } else {
                    // Smallest `r` in `body_lo..=pr2` with `gy(r) >= body_vis_top` (or `pr2 + 1`).
                    let mut lo = body_lo;
                    let mut hi = pr2.saturating_add(1);
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        if gy(mid) < body_vis_top {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    let vis_start = if lo <= pr2 {
                        lo.saturating_sub(1).max(body_lo)
                    } else if gy(pr2) + rows.size(pr2) * scale >= body_vis_top {
                        pr2
                    } else {
                        pr2.saturating_add(1)
                    };
                    if vis_start > pr2 {
                        1..=0
                    } else {
                        // Smallest `r` in `vis_start..=pr2` with `gy(r) > body_vis_bot` (or `pr2 + 1`).
                        let mut lo2 = vis_start;
                        let mut hi2 = pr2.saturating_add(1);
                        while lo2 < hi2 {
                            let mid = lo2 + (hi2 - lo2) / 2;
                            if gy(mid) <= body_vis_bot {
                                lo2 = mid + 1;
                            } else {
                                hi2 = mid;
                            }
                        }
                        if lo2 <= vis_start {
                            1..=0
                        } else {
                            vis_start..=(lo2 - 1)
                        }
                    }
                }
            } else {
                1..=0
            };

            // 1. 格内数据条（Sparkbar）与 Top10%/负值异常微底高亮
            if !meta.value_col_stats.is_empty() {
                let sh = self.wb.sheet(sheet_idx);
                for stats in meta.value_col_stats.chunk_by(|a, b| a.col == b.col) {
                    if stats.iter().all(|st| !st.data_bar && !st.highlight_outliers) {
                        continue;
                    }
                    let c = stats[0].col;
                    let w = cols.size(c) * scale;
                    if w < 1.0 {
                        continue;
                    }
                    let x0 = gx(c);
                    if x0 + w < grid_vis.left() || x0 > grid_vis.right() {
                        continue;
                    }
                    for r in frozen_row_range.clone().chain(body_row_range.clone()) {
                        if meta.row_kind(r) != Some(PivotRowKind::Detail) {
                            continue;
                        }
                        let Some(vi) = meta.value_idx_at((r - meta.anchor.0) as usize, (c - meta.anchor.1) as usize) else { continue };
                        let Ok(i) = stats.binary_search_by_key(&vi, |s| s.value_idx) else { continue };
                        let st = &stats[i];
                        if !st.data_bar && !st.highlight_outliers { continue; }
                        let h = rows.size(r) * scale;
                        if h < 1.0 {
                            continue;
                        }
                        let clip = pane_clip_for(r, c);
                        if clip == Rect::NOTHING {
                            continue;
                        }
                        let y0 = gy(r);
                        let cell_r = Rect::from_min_size(Pos2::new(x0, y0), Vec2::new(w, h));
                        if !clip.intersects(cell_r) {
                            continue;
                        }
                        let Value::Number(val) = sh.value_ref(r, c).as_ref().clone() else {
                            continue;
                        };
                        if !val.is_finite() {
                            continue;
                        }
                        let cp = painter.with_clip_rect(clip);
                        if st.data_bar && st.max_abs > f64::EPSILON {
                            let frac = (val.abs() / st.max_abs).clamp(0.0, 1.0) as f32;
                            let bar_w = ((w - 6.0) * frac).max(2.0);
                            let bar_r = Rect::from_min_size(
                                Pos2::new(cell_r.left() + 3.0, cell_r.top() + 3.0),
                                Vec2::new(bar_w, (h - 6.0).max(4.0)),
                            );
                            let [br, bg, bb] = if val < 0.0 {
                                [pal.err_fg.r(), pal.err_fg.g(), pal.err_fg.b()]
                            } else {
                                st.bar_color
                            };
                            let bar_alpha = if pal.theme == theme::AppTheme::HighContrast {
                                96
                            } else if pal.theme.is_dark() {
                                72
                            } else {
                                44
                            };
                            cp.rect_filled(
                                bar_r,
                                2.0,
                                Color32::from_rgba_unmultiplied(br, bg, bb, bar_alpha),
                            );
                        }
                        if st.highlight_outliers {
                            if val < 0.0 {
                                cp.rect_stroke(
                                    cell_r.shrink(1.0),
                                    2.0,
                                    Stroke::new(
                                        1.2_f32,
                                        if pal.theme == theme::AppTheme::HighContrast {
                                            pal.err_fg
                                        } else {
                                            Color32::from_rgba_unmultiplied(
                                                pal.err_fg.r(),
                                                pal.err_fg.g(),
                                                pal.err_fg.b(),
                                                165,
                                            )
                                        },
                                    ),
                                    egui::StrokeKind::Inside,
                                );
                            } else if val >= st.p90 && st.max > st.min {
                                cp.circle_filled(
                                    Pos2::new(cell_r.left() + 6.0, cell_r.center().y),
                                    2.8,
                                    pal.accent,
                                );
                            }
                        }
                    }
                }
            }

            // 2. 多级展开/折叠 [+]/[-] 交互按钮（collapse_buttons 按 row 非降序生成，二分只遍历可见行）
            let cb_frozen_end = if frozen_rows > 0 {
                meta.collapse_buttons.partition_point(|cb| cb.row < frozen_rows)
            } else {
                0
            };
            let cb_body_range = if !body_row_range.is_empty() {
                let b_lo = *body_row_range.start();
                let b_hi = *body_row_range.end();
                let s = meta.collapse_buttons.partition_point(|cb| cb.row < b_lo).max(cb_frozen_end);
                let e = meta.collapse_buttons.partition_point(|cb| cb.row <= b_hi).max(s);
                s..e
            } else {
                0..0
            };
            for bi in (0..cb_frozen_end).chain(cb_body_range) {
                let cb = &meta.collapse_buttons[bi];
                let w = cols.size(cb.col) * scale;
                let h = rows.size(cb.row) * scale;
                if w < 1.0 || h < 1.0 {
                    continue;
                }
                let clip = pane_clip_for(cb.row, cb.col);
                if clip == Rect::NOTHING {
                    continue;
                }
                let x0 = gx(cb.col);
                let y0 = gy(cb.row);
                let btn_sz = (h * 0.65).clamp(8.0, 12.0);
                let indent_px = if cb.is_row
                    && model.options.report_layout == ReportLayout::Compact
                    && let Some(rel_r) = cb.row.checked_sub(meta.anchor.0)
                {
                    meta.row_indents.get(rel_r as usize).copied().unwrap_or(0) as f32 * 7.5 * scale
                } else {
                    0.0
                };
                let btn = Rect::from_center_size(
                    Pos2::new(x0 + indent_px + (btn_sz * 0.75).max(7.0), y0 + h * 0.5),
                    Vec2::splat(btn_sz),
                );
                if !clip.intersects(btn) {
                    continue;
                }
                let cp = painter.with_clip_rect(clip);
                cp.rect(
                    btn,
                    2.0,
                    pal.card_bg,
                    Stroke::new(1.0_f32, pal.text_weak),
                    egui::StrokeKind::Inside,
                );
                let c_pt = btn.center();
                let arm = (btn_sz * 0.25).max(2.0);
                let st = Stroke::new(1.2_f32, pal.text);
                cp.line_segment(
                    [Pos2::new(c_pt.x - arm, c_pt.y), Pos2::new(c_pt.x + arm, c_pt.y)],
                    st,
                );
                if cb.collapsed {
                    cp.line_segment(
                        [Pos2::new(c_pt.x, c_pt.y - arm), Pos2::new(c_pt.x, c_pt.y + arm)],
                        st,
                    );
                }
                if !readonly {
                    let hit = btn.expand(3.0).intersect(clip);
                    if hit.width() > 1.0 && hit.height() > 1.0 {
                        hit_rects.push(hit);
                        let resp = ui.interact(
                            hit,
                            egui::Id::new(("pivot_collapse", model.id, bi)),
                            Sense::click(),
                        );
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.secondary_clicked() {
                            let pos = resp.interact_pointer_pos().unwrap_or(hit.center());
                            overlay_ctx_click = Some((pidx, model.id, meta.clone(), (cb.row, cb.col), pos));
                        }
                        if resp
                            .on_hover_text(if cb.collapsed { "展开该分组" } else { "折叠该分组" })
                            .clicked()
                        {
                            collapse_click = Some((model.id, cb.is_row, cb.path.clone()));
                        }
                    }
                }
            }

            // 3. 页筛选与行列标题 ▾ 下拉筛选/排序按钮（支持漏斗 + 排序箭头指示与详细悬浮摘要）
            let overlay_val_caps = self
                .source_sheet_index_of(model)
                .map(|si| model.all_value_captions(self.wb.sheet(si)))
                .unwrap_or_default();
            for (fi, fb) in meta.filter_buttons.iter().enumerate() {
                let w = cols.size(fb.col) * scale;
                let h = rows.size(fb.row) * scale;
                if w < 1.0 || h < 1.0 {
                    continue;
                }
                let clip = pane_clip_for(fb.row, fb.col);
                if clip == Rect::NOTHING {
                    continue;
                }
                let x1 = gx(fb.col) + w;
                let y0 = gy(fb.row);
                let btn_sz = (h * 0.72).clamp(9.0, 15.0);
                let btn = Rect::from_center_size(
                    Pos2::new(x1 - btn_sz * 0.68, y0 + h * 0.5),
                    Vec2::splat(btn_sz),
                );
                if !clip.intersects(btn) {
                    continue;
                }
                let axis_ext = match fb.target {
                    PivotFilterTarget::RowField(i) => model.options.row_ext.get(i),
                    PivotFilterTarget::ColField(i) => model.options.col_ext.get(i),
                    PivotFilterTarget::PageFilter(_) => None,
                };
                // 识别显著排序态（降序 / 按值升序 / 按值降序）以便按钮绘制方向小箭头
                let sort_dir: i8 = match axis_ext.map(|e| e.sort) {
                    Some(FieldSortMode::PinyinDesc | FieldSortMode::ValueDesc(_)) => -1,
                    Some(FieldSortMode::ValueAsc(_)) => 1,
                    _ => 0,
                };
                let highlighted = fb.active || sort_dir != 0;
                let cp = painter.with_clip_rect(clip);
                let bg = if highlighted { pal.accent_tint } else { pal.card_bg };
                let bd = if highlighted { pal.accent } else { pal.card_border };
                let fg = if highlighted { pal.accent } else { pal.text_weak };
                cp.rect(btn, 2.5, bg, Stroke::new(1.0_f32, bd), egui::StrokeKind::Inside);
                let cx = btn.center().x;
                let cy = btn.center().y;
                let k = btn_sz / 15.0;
                if fb.active {
                    // 矢量漏斗符号（激活筛选态，无字体缺字风险）
                    let fx = if sort_dir != 0 { cx - 1.6 * k } else { cx };
                    cp.add(egui::Shape::convex_polygon(
                        vec![
                            Pos2::new(fx - 3.6 * k, cy - 3.2 * k),
                            Pos2::new(fx + 3.6 * k, cy - 3.2 * k),
                            Pos2::new(fx + 1.0 * k, cy + 0.5 * k),
                            Pos2::new(fx - 1.0 * k, cy + 0.5 * k),
                        ],
                        fg,
                        Stroke::NONE,
                    ));
                    cp.rect_filled(
                        Rect::from_min_max(
                            Pos2::new(fx - 0.9 * k, cy + 0.5 * k),
                            Pos2::new(fx + 0.9 * k, cy + 3.6 * k),
                        ),
                        0.0,
                        fg,
                    );
                } else {
                    // 矢量下拉实心小三角（高 DPI 锐利，无字体缺字风险）
                    let tx = if sort_dir != 0 { cx - 1.8 * k } else { cx };
                    cp.add(egui::Shape::convex_polygon(
                        vec![
                            Pos2::new(tx - 3.2 * k, cy - 1.4 * k),
                            Pos2::new(tx + 3.2 * k, cy - 1.4 * k),
                            Pos2::new(tx, cy + 2.4 * k),
                        ],
                        fg,
                        Stroke::NONE,
                    ));
                }
                if sort_dir != 0 {
                    let ax = cx + 3.4 * k;
                    let st = Stroke::new((1.2 * k).max(1.0), fg);
                    cp.line_segment([Pos2::new(ax, cy - 3.2 * k), Pos2::new(ax, cy + 3.2 * k)], st);
                    if sort_dir > 0 {
                        cp.line_segment([Pos2::new(ax - 1.8 * k, cy - 1.2 * k), Pos2::new(ax, cy - 3.2 * k)], st);
                        cp.line_segment([Pos2::new(ax + 1.8 * k, cy - 1.2 * k), Pos2::new(ax, cy - 3.2 * k)], st);
                    } else {
                        cp.line_segment([Pos2::new(ax - 1.8 * k, cy + 1.2 * k), Pos2::new(ax, cy + 3.2 * k)], st);
                        cp.line_segment([Pos2::new(ax + 1.8 * k, cy + 1.2 * k), Pos2::new(ax, cy + 3.2 * k)], st);
                    }
                }
                if !readonly {
                    let hit = btn.expand(2.0).intersect(clip);
                    if hit.width() > 1.0 && hit.height() > 1.0 {
                        hit_rects.push(hit);
                        let resp = ui.interact(
                            hit,
                            egui::Id::new(("pivot_flt_btn", model.id, fi)),
                            Sense::click(),
                        );
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let tip = {
                            let mut lines = vec![format!("筛选 / 排序「{}」", fb.label)];
                            if let Some(ext) = axis_ext {
                                let sort_desc = match ext.sort {
                                    FieldSortMode::PinyinAsc => None,
                                    FieldSortMode::PinyinDesc => Some("排序：降序 (Z→A)".to_owned()),
                                    FieldSortMode::ValueDesc(vi) => Some(format!(
                                        "排序：按「{}」降序",
                                        overlay_val_caps.get(vi).map(String::as_str).unwrap_or("值")
                                    )),
                                    FieldSortMode::ValueAsc(vi) => Some(format!(
                                        "排序：按「{}」升序",
                                        overlay_val_caps.get(vi).map(String::as_str).unwrap_or("值")
                                    )),
                                    FieldSortMode::Manual => Some("排序：手动排序".to_owned()),
                                    FieldSortMode::Source => Some("排序：数据源顺序".to_owned()),
                                };
                                if let Some(sd) = sort_desc {
                                    lines.push(sd);
                                }
                                let mut flts: Vec<String> = Vec::new();
                                if !ext.hidden_items.is_empty() {
                                    flts.push(format!("已隐藏 {} 项", ext.hidden_items.len()));
                                }
                                if ext.label_filter.is_some() {
                                    flts.push("标签筛选".to_owned());
                                }
                                if ext.date_filter.is_some() {
                                    flts.push("日期筛选".to_owned());
                                }
                                if let Some((vi, _)) = &ext.value_filter {
                                    flts.push(format!(
                                        "值筛选({})",
                                        overlay_val_caps.get(*vi).map(String::as_str).unwrap_or("值")
                                    ));
                                }
                                if let Some(tn) = ext.top_n {
                                    flts.push(format!(
                                        "{} {}",
                                        if tn.kind == TopNKind::Top { "前" } else { "后" },
                                        tn.threshold
                                    ));
                                }
                                if !flts.is_empty() {
                                    lines.push(format!("筛选：{}", flts.join(" · ")));
                                }
                            } else if fb.active {
                                lines.push("筛选：已应用页筛选".to_owned());
                            }
                            lines.join("\n")
                        };
                        if resp.secondary_clicked() {
                            let pos = resp.interact_pointer_pos().unwrap_or(hit.center());
                            overlay_ctx_click = Some((pidx, model.id, meta.clone(), (fb.row, fb.col), pos));
                        }
                        if resp
                            .on_hover_text(tip)
                            .clicked()
                            && self.pivot_ui.grid_filter_closed_pass != pass_nr
                        {
                            filter_click = Some((
                                model.id,
                                fb.target,
                                Pos2::new(gx(fb.col), y0 + h + 2.0),
                            ));
                        }
                    }
                }
            }

            // 4. P2 源数据变动感知：开启自动刷新时即刻触发静默更新；关闭或冲突需人工介入时显示可点击刷新胶囊
            if !readonly
                && let Some(src_idx) = self.source_sheet_index_of(model)
            {
                let src_sh = &self.wb.sheets[src_idx];
                let rev = src_sh.cell_revision();
                let formats = SourceFormats::capture(src_sh, &self.wb.styles, self.wb.date_system);
                let rev_changed = self.pivot_source_changed(model, src_sh);
                let whole_columns = model.options.source_whole_columns;
                let extra_rows = if model.options.auto_expand_source || whole_columns {
                    let excluded = self.excluded_pivot_rects_on_sheet(src_idx);
                    let mut excl_fp = 0xcbf29ce484222325u64 ^ (excluded.len() as u64);
                    for &(er1, ec1, er2, ec2) in &excluded {
                        for v in [er1, ec1, er2, ec2] {
                            excl_fp ^= u64::from(v);
                            excl_fp = excl_fp.wrapping_mul(0x100000001b3);
                        }
                    }
                    if let Some(&(ci, crev, csrc, cfp, cached_extra)) =
                        self.pivot_ui.source_expand_cache.get(&model.id)
                        && ci == src_sh.identity
                        && crev == rev
                        && csrc == model.spec.source
                        && cfp == excl_fp
                    {
                        cached_extra
                    } else {
                        let expanded = if whole_columns {
                            Some(sheetcore::pivot_source::whole_column_source(src_sh, model.spec.source, &excluded))
                        } else {
                            detect_expanded_source_excluding(src_sh, model.spec.source, &excluded)
                        };
                        let computed = expanded.map(|nr| nr.2.saturating_sub(model.spec.source.2))
                        .unwrap_or(0);
                        expand_cache_updates.push((
                            model.id,
                            (src_sh.identity, rev, model.spec.source, excl_fp, computed),
                        ));
                        computed
                    }
                } else {
                    0
                };
                let can_auto_now = model.options.auto_refresh
                    && rev_changed
                    && self.editing.is_none()
                    && self.pivot_ui.bg_rx.is_none()
                    && !self.pivot_auto_refresh_blocked()
                    && self.wb.document_signature_source.is_none()
                    && !self.is_pivot_sync_deferred_guest()
                    && self.wb.sheet(sheet_idx).protection.is_none()
                    && self.pivot_ui.last_auto_check_rev.get(&model.id) != Some(&AutoRefreshStamp::capture(
                        rev, formats, self.wb.sheets.get(model.target_sheet),
                    ));
                if can_auto_now {
                    // F48: Converge visible auto-refresh onto `tick_pivot_auto_refresh_with_ctx`'s
                    // 200 ms debounce queue instead of bypassing debounce on the first render frame.
                    auto_refresh_pending = true;
                } else if rev_changed || extra_rows > 0 {
                    let bg_busy = self.pivot_ui.bg_rx.is_some();
                    let pill_txt = if bg_busy {
                        "正在刷新透视表…".into()
                    } else if extra_rows > 0 {
                        format!("源表新增 {extra_rows} 行 · 点击刷新")
                    } else {
                        "源数据已更新 · 点击刷新".into()
                    };
                    let pill_galley = painter.layout_no_wrap(
                        pill_txt,
                        FontId::proportional(11.0),
                        Color32::PLACEHOLDER,
                    );
                    let pill_w = (pill_galley.size().x + 34.0).clamp(160.0, 270.0);
                    let pill_h = 22.0;
                    // 透视表位于首行上方无空位时，放到透视表右侧（或底部），避免遮挡第 1 行 ▾ 筛选按钮
                    let room_above = p_screen.top() - pill_h - 4.0 >= grid_vis.top() + 2.0;
                    let (px, py) = if room_above {
                        (
                            (p_screen.right() - pill_w).max(p_screen.left()).clamp(
                                grid_vis.left() + 6.0,
                                (grid_vis.right() - pill_w - 6.0).max(grid_vis.left() + 6.0),
                            ),
                            p_screen.top() - pill_h - 4.0,
                        )
                    } else if p_screen.right() + 6.0 + pill_w <= grid_vis.right() - 4.0 {
                        (
                            p_screen.right() + 6.0,
                            p_screen
                                .top()
                                .clamp(grid_vis.top() + 4.0, (grid_vis.bottom() - pill_h - 4.0).max(grid_vis.top() + 4.0)),
                        )
                    } else {
                        (
                            p_screen.left().clamp(
                                grid_vis.left() + 6.0,
                                (grid_vis.right() - pill_w - 6.0).max(grid_vis.left() + 6.0),
                            ),
                            (p_screen.bottom() + 4.0).clamp(
                                grid_vis.top() + 4.0,
                                (grid_vis.bottom() - pill_h - 4.0).max(grid_vis.top() + 4.0),
                            ),
                        )
                    };
                    let pill = Rect::from_min_size(Pos2::new(px, py), Vec2::new(pill_w, pill_h));
                    hit_rects.push(pill);
                    // 使用 click_and_drag 完整接管点击与轻微抖动拖拽，防止底层网格画布抢占指针事件
                    let resp = ui.interact(
                        pill,
                        egui::Id::new(("pivot_stale_pill", model.id)),
                        Sense::click_and_drag(),
                    );
                    let pill_bg = if resp.hovered() && !bg_busy {
                        pal.warn_fg
                    } else {
                        pal.warn_bg
                    };
                    let pill_fg = if resp.hovered() && !bg_busy {
                        pal.on_warn()
                    } else {
                        pal.warn_fg
                    };
                    painter.rect(
                        pill,
                        11.0,
                        pill_bg,
                        Stroke::new(1.0_f32, pal.warn_border()),
                        egui::StrokeKind::Inside,
                    );
                    let icon_rect = Rect::from_center_size(
                        Pos2::new(pill.left() + 13.0, pill.center().y),
                        Vec2::splat(12.0),
                    );
                    crate::ui_icons::draw_mono(
                        &painter,
                        icon_rect,
                        crate::ui_icons::Icon::Refresh,
                        pill_fg,
                    );
                    let tpos = Align2::LEFT_CENTER
                        .anchor_size(
                            Pos2::new(pill.left() + 23.0, pill.center().y),
                            pill_galley.size(),
                        )
                        .min;
                    painter.galley_with_override_text_color(tpos, pill_galley, pill_fg);
                    if resp.hovered() && !bg_busy {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let activated = !bg_busy
                        && (resp.clicked()
                            || (resp.drag_stopped()
                                && resp
                                    .interact_pointer_pos()
                                    .is_some_and(|p| pill.contains(p))));
                    let _ = resp.on_hover_text(if bg_busy {
                        "正在后台刷新数据透视表…"
                    } else {
                        "点击立即刷新数据透视表"
                    });
                    if activated {
                        stale_refresh_id = Some(model.id);
                    }
                }
            }
        }

        // 4.5 WPS 经典数据透视表布局网格内拖放区（`classic_layout == true`）
        if !readonly {
            let drag_payload = self.pivot_ui.drag.clone();
            let ptr_pos = ui.ctx().input(|i| i.pointer.hover_pos());
            let released = ui.ctx().input(|i| i.pointer.primary_released());
            for &pidx in &pivots_on_sheet {
                let model = &self.wb.pivots[pidx];
                if !model.options.classic_layout
                    || (drag_payload.is_some() && self.pivot_ui.drag_owner != Some(model.id))
                {
                    continue;
                }
                if pivot_has_fields(model) && drag_payload.is_none() {
                    continue;
                }
                let (pr1, pc1, pr2, pc2) = model.rect;
                let x0 = gx(pc1);
                let y0 = gy(pr1);
                let x1 = (gx(pc2) + cols.size(pc2) * scale).max(x0 + 260.0 * scale);
                let y1 = (gy(pr2) + rows.size(pr2) * scale).max(y0 + 140.0 * scale);
                let box_rect = Rect::from_min_max(Pos2::new(x0, y0), Pos2::new(x1, y1));
                if !box_rect.intersects(grid_vis) {
                    continue;
                }
                let p_clip = painter.with_clip_rect(grid_vis);
                let page_h = (26.0 * scale).min(box_rect.height() * 0.22);
                let col_h = (26.0 * scale).min(box_rect.height() * 0.22);
                let row_w = (box_rect.width() * 0.34).clamp(72.0, 150.0);
                let zones = [
                    (
                        PivotZone::Filter,
                        "将页字段拖至此处",
                        Rect::from_min_max(
                            Pos2::new(box_rect.left(), box_rect.top()),
                            Pos2::new(box_rect.right(), box_rect.top() + page_h),
                        ),
                    ),
                    (
                        PivotZone::Col,
                        "将列字段拖至此处",
                        Rect::from_min_max(
                            Pos2::new(box_rect.left() + row_w, box_rect.top() + page_h + 2.0),
                            Pos2::new(box_rect.right(), box_rect.top() + page_h + col_h + 2.0),
                        ),
                    ),
                    (
                        PivotZone::Row,
                        "将行字段拖至此处",
                        Rect::from_min_max(
                            Pos2::new(box_rect.left(), box_rect.top() + page_h + col_h + 2.0),
                            Pos2::new(box_rect.left() + row_w, box_rect.bottom()),
                        ),
                    ),
                    (
                        PivotZone::Value,
                        "将数据项拖至此处",
                        Rect::from_min_max(
                            Pos2::new(box_rect.left() + row_w, box_rect.top() + page_h + col_h + 2.0),
                            Pos2::new(box_rect.right(), box_rect.bottom()),
                        ),
                    ),
                ];
                for (zone, hint, zrect) in zones {
                    let hovered = drag_payload.is_some()
                        && ptr_pos.is_some_and(|p| zrect.contains(p));
                    let fill = if hovered {
                        Color32::from_rgba_unmultiplied(pal.accent.r(), pal.accent.g(), pal.accent.b(), 38)
                    } else {
                        Color32::from_rgba_unmultiplied(pal.accent.r(), pal.accent.g(), pal.accent.b(), 12)
                    };
                    let stroke_col = if hovered { pal.accent } else { pal.card_border };
                    p_clip.rect(
                        zrect.shrink(1.0),
                        3.0,
                        fill,
                        Stroke::new(if hovered { 1.8 } else { 1.0_f32 }, stroke_col),
                        egui::StrokeKind::Inside,
                    );
                    p_clip.text(
                        zrect.center(),
                        Align2::CENTER_CENTER,
                        hint,
                        FontId::proportional((11.0 * scale).clamp(9.0, 13.0)),
                        if hovered { pal.accent } else { pal.text_weak },
                    );
                    if hovered && released && let Some(payload) = &drag_payload {
                        classic_drop = Some((pidx, payload.clone(), zone));
                    }
                }
            }
        }

        if !expand_cache_updates.is_empty() {
            if self.pivot_ui.source_expand_cache.len() > 64 {
                self.pivot_ui.source_expand_cache.clear();
            }
            for (pid, entry) in expand_cache_updates {
                self.pivot_ui.source_expand_cache.insert(pid, entry);
            }
        }

        // 5. WPS 悬停数据格提示（仅在开启 show_tooltips、未拖动且指针未落在覆盖按钮上时展示）
        if self.editing.is_none()
            && self.interaction.ctx_menu.is_none()
            && self.pivot_ui.grid_filter.is_none()
            && !self.chrome.dialog_modal
            && let Some(ptr) = ui.ctx().input(|i| {
                (!i.pointer.any_down()).then_some(i.pointer.hover_pos()).flatten()
            })
            && grid_vis.contains(ptr)
            && !hit_rects.iter().any(|hr| hr.contains(ptr))
        {
            fn find_axis_hit<F: Fn(u32) -> f32>(
                lo: u32,
                hi: u32,
                coord: f32,
                pos_fn: &F,
                axis: &sheetcore::layout::Axis,
                scale: f32,
            ) -> Option<u32> {
                if lo > hi {
                    return None;
                }
                let first_start = pos_fn(lo);
                let last_end = pos_fn(hi) + axis.size(hi) * scale;
                if coord < first_start || coord > last_end {
                    return None;
                }
                let mut a = lo;
                let mut b = hi;
                while a < b {
                    let mid = a + (b - a).div_ceil(2);
                    if pos_fn(mid) <= coord {
                        a = mid;
                    } else {
                        b = mid - 1;
                    }
                }
                let start = pos_fn(a);
                let sz = axis.size(a) * scale;
                (coord >= start && coord <= start + sz).then_some(a)
            }

            for &pidx in &pivots_on_sheet {
                let model = &self.wb.pivots[pidx];
                if !model.options.show_tooltips || !pivot_has_fields(model) {
                    continue;
                }
                let (pr1, pc1, pr2, pc2) = model.rect;
                let data_r0 = pr1 + model.last_meta.page_filter_rows + model.last_meta.header_rows;
                let data_c0 = pc1 + model.last_meta.row_label_cols;
                if data_r0 > pr2 || data_c0 > pc2 {
                    continue;
                }
                let hit_row = if frozen_rows > 0 && ptr.y < body_start_y {
                    (data_r0 < frozen_rows)
                        .then(|| {
                            find_axis_hit(data_r0, pr2.min(frozen_rows - 1), ptr.y, &gy, rows, scale)
                        })
                        .flatten()
                } else {
                    find_axis_hit(data_r0.max(frozen_rows), pr2, ptr.y, &gy, rows, scale)
                };
                let hit_cell = hit_row.and_then(|hr| {
                    let hit_col = if frozen_cols > 0 && ptr.x < body_start_x {
                        (data_c0 < frozen_cols)
                            .then(|| {
                                find_axis_hit(
                                    data_c0,
                                    pc2.min(frozen_cols - 1),
                                    ptr.x,
                                    &gx,
                                    cols,
                                    scale,
                                )
                            })
                            .flatten()
                    } else {
                        find_axis_hit(data_c0.max(frozen_cols), pc2, ptr.x, &gx, cols, scale)
                    };
                    hit_col.map(|hc| (hr, hc))
                });
                if let Some((hr, hc)) = hit_cell
                    && let Some(tip) = self.pivot_hover_tooltip_text(model, hr, hc)
                {
                    egui::Area::new(egui::Id::new(("pivot_cell_tooltip", model.id)))
                        .order(egui::Order::Tooltip)
                        .fixed_pos(ptr + Vec2::new(14.0, 16.0))
                        .interactable(false)
                        .show(ui.ctx(), |ui| {
                            ui_kit::popup_frame(ui.style())
                                .fill(pal.card_bg)
                                .inner_margin(egui::Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    ui.label(egui::RichText::new(tip).size(11.0).color(pal.text));
                                });
                        });
                    break;
                }
            }
        }

        self.pivot_ui.overlay_hit_rects = hit_rects;

        if let Some((pidx, payload, zone)) = classic_drop {
            self.pivot_ui.drag = None;
            let mut edited = self.pivot_field_layout(pidx);
            if let Some(si) = self.source_sheet_index_of(&edited) {
                let changed = sheetcore::formula::with_date_system(self.wb.date_system, || {
                    apply_field_drop(&mut edited, &payload, zone, None, self.wb.sheet(si), &self.wb.styles)
                });
                if changed {
                    let lbl = format!("经典拖放字段「{}」", payload.label);
                    self.apply_pivot_field_layout(pidx, edited, &lbl, false);
                }
            }
        } else if self.pivot_ui.drag.is_some()
            && ui.ctx().input(|i| i.pointer.primary_released() || !i.pointer.primary_down())
        {
            self.pivot_ui.drag = None;
        } else if let Some((pidx, pid, meta, (cr, cc), pos)) = overlay_ctx_click {
            // Even on the same sheet a commit can replace the pivot layout.
            // Match the shared metadata that provided the hit without scanning its buttons.
            if self.finish_edit_for_selection_command()
                && self.wb.pivots.get(pidx).is_some_and(|p| {
                    p.id == pid && p.target_sheet == self.sheet_idx && p.last_meta.ptr_eq(&meta)
                })
            {
                let in_selection = self.selection_index().expanded_contains_cell(cr, cc);
                if !in_selection {
                    let hit = match self.caches.cf_inputs.merges.at(cr, cc) {
                        Some((mr1, mc1, _, _)) => (mr1, mc1),
                        None => (cr, cc),
                    };
                    if !self.select_grid_command_cell(hit) {
                        return;
                    }
                }
                self.pivot_ui.grid_filter = None;
                self.open_grid_context_menu(crate::CtxMenuState {
                    pos,
                    frame: ui.ctx().cumulative_pass_nr(),
                    sub: None,
                    kind: crate::CtxKind::Cell,
                    idx: 0,
                    key: 0,
                    sub_key: 0,
                });
                ui.ctx().request_repaint();
            }
        } else if let Some((pid, is_row, path)) = collapse_click {
            self.toggle_pivot_collapse(pid, is_row, path);
        } else if let Some((pid, target, pos)) = filter_click {
            self.open_pivot_grid_filter(pid, target, pos);
        } else if let Some(pid) = stale_refresh_id {
            if self.editing.is_none() || self.finish_pending_edit() {
                self.pivot_ui.last_auto_check_rev.remove(&pid);
                self.recompute_pivot_by_id(pid, "刷新数据透视表", true);
                ui.ctx().request_repaint();
            }
        }
        if auto_refresh_pending {
            if let Some(rem) = self.pivot_auto_refresh_debounce_remaining() {
                ui.ctx().request_repaint_after(rem);
            } else {
                ui.ctx().request_repaint();
            }
        }
    }

    // =========================================================================
    // 6. 现代化多字段卡片按钮式切片器（即点即刷 + 支持多切片器联动）
    // =========================================================================

    pub(crate) fn draw_pivot_slicer_picker(&mut self, ctx: &egui::Context) {
        let Some(pid) = self.pivot_ui.slicer_picker_pivot_id else {
            return;
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            self.pivot_ui.slicer_picker_pivot_id = None;
            return;
        };
        let en = crate::i18n::is_en();
        let model = self.wb.pivots[pidx].clone();
        let profiles = self.profiles_for_pivot(&model);
        let is_timeline = self.pivot_ui.timeline_picker;
        let win_title = if is_timeline {
            crate::i18n::pick("插入时间线", "Insert Timelines")
        } else {
            crate::i18n::pick("插入切片器", "Insert Slicers")
        };
        let desc_text = if is_timeline {
            crate::i18n::pick(
                "勾选日期字段以创建时间线滑块（仅列出纯日期格式列）：",
                "Select date fields to create timelines (date-formatted columns only):",
            )
        } else {
            crate::i18n::pick(
                "勾选要创建切片器的字段（支持同时插入多个切片器联动筛选）：",
                "Select fields to insert slicers (multiple linked slicers supported):",
            )
        };
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;

        ui_kit::window(ctx, win_title, if en { 380.0_f32 } else { 320.0_f32 })
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(desc_text)
                        .color(theme::palette().text_weak)
                        .size(11.0),
                );
                ui.add_space(4.0);
                let base_widgets = ui.visuals().widgets.clone();
                ui_kit::scroll_list_frame(ui, "pivot_slicer_picker_scroll", 220.0, |ui| {
                        ui.visuals_mut().widgets = base_widgets;
                        let src_sh = self
                            .source_sheet_index_of(&model)
                            .and_then(|si| self.wb.sheets.get(si));
                        let is_pure_date_col = |col: u32| -> bool {
                            let Some(sh) = src_sh else { return false };
                            let (r1, _, r2, _) = model.spec.source;
                            let eff_r2 = sh.used_bounds().map(|b| r2.min(b.2)).unwrap_or(r1);
                            let mut any = false;
                            for r in (r1 + 1)..=eff_r2 {
                                let Some(cell) = sh.get(r, col) else { continue };
                                if matches!(cell.value, sheetcore::model::Value::Empty) {
                                    continue;
                                }
                                any = true;
                                match &cell.value {
                                    sheetcore::model::Value::Number(n) => {
                                        let fmt = &self.wb.styles.get(sh.style_of(r, col)).format;
                                        if !sheetcore::style::is_date_format(fmt)
                                            || sheetcore::formula::functions::serial_to_date_in(
                                                self.wb.date_system,
                                                *n,
                                            )
                                            .is_none()
                                        {
                                            return false;
                                        }
                                    }
                                    sheetcore::model::Value::Text(t) => {
                                        if sheetcore::clipboard_xmlss::iso_to_serial(
                                            self.wb.date_system,
                                            t,
                                        )
                                        .is_none()
                                        {
                                            return false;
                                        }
                                    }
                                    _ => return false,
                                }
                            }
                            any
                        };
                        let mut shown_any = false;
                        for prof in profiles
                            .iter()
                            .filter(|p| !is_timeline || (p.kind == FieldKind::Date && is_pure_date_col(p.col)))
                        {
                            shown_any = true;
                            let mut on = self.pivot_ui.slicer_picker_checked.contains(&prof.col);
                            let item_lbl = if en {
                                format!("{} ({} items)", prof.name, prof.unique_count)
                            } else {
                                format!("{} ({} 项)", prof.name, prof.unique_count)
                            };
                            if ui.checkbox(&mut on, item_lbl).changed() {
                                if on {
                                    self.pivot_ui.slicer_picker_checked.push(prof.col);
                                } else {
                                    self.pivot_ui.slicer_picker_checked.retain(|&c| c != prof.col);
                                }
                            }
                        }
                        if !shown_any {
                            let empty_msg = if is_timeline {
                                crate::i18n::pick(
                                    "当前数据源没有可用的纯日期列，请确认日期列已设为日期格式或标准 YYYY-MM-DD 格式。",
                                    "No date-only columns found in the data source. Ensure date columns use a Date format or standard YYYY-MM-DD text.",
                                )
                            } else {
                                crate::i18n::pick(
                                    "当前数据源没有可用字段。",
                                    "No available fields in the current data source.",
                                )
                            };
                            ui.add(
                                egui::Label::new(egui::RichText::new(empty_msg).weak().size(11.0))
                                    .wrap(),
                            );
                        }
                    });
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    crate::i18n::pick("确定", "OK"),
                    true,
                    crate::i18n::pick("取消", "Cancel"),
                );
                if ok_clicked {
                    apply = true;
                }
                if cancel_clicked {
                    cancel = true;
                }
            });

        if apply {
            if !self.edit_blocked() {
                let target_sheet = self.wb.pivots[pidx].target_sheet;
                let target_rect = self.wb.pivots[pidx].rect;
                if let Err(reason) = self.check_pivot_write(target_sheet, target_rect) {
                    self.status = reason;
                    self.pivot_ui.slicer_picker_pivot_id = None;
                    return;
                }
                if !self.require_committed_pivot(self.wb.pivots[pidx].id) {
                    return;
                }
                let checked = std::mem::take(&mut self.pivot_ui.slicer_picker_checked);
                self.apply_pivot_slicer_picker_selection(pidx, is_timeline, checked, &profiles);
            }
            self.pivot_ui.slicer_picker_pivot_id = None;
        } else if cancel || !open {
            self.pivot_ui.slicer_picker_pivot_id = None;
        }
    }

    pub(crate) fn apply_pivot_slicer_picker_selection(
        &mut self,
        pidx: usize,
        is_timeline: bool,
        checked: Vec<u32>,
        profiles: &[sheetcore::pivot_engine::FieldProfile],
    ) {
        if self.edit_blocked() {
            return;
        }
        let Some((target_sheet, pivot_rect)) = self
            .wb
            .pivots
            .get(pidx)
            .map(|p| (p.target_sheet, p.rect))
        else {
            return;
        };
        if !self.require_committed_pivot(self.wb.pivots[pidx].id) {
            return;
        }
        let op_lbl = if is_timeline {
            "插入日程表"
        } else {
            "插入切片器"
        };
        if !self.write_preflight_on_op(
            target_sheet,
            &[],
            op_lbl,
            Some(sheetcore::protection::ProtOp::EditObjects),
        ) {
            return;
        }
        if let Err(reason) = self.check_pivot_write(target_sheet, pivot_rect) {
            self.status = reason;
            return;
        }
        let mut initial_slicer_keeps: Vec<(u32, Vec<String>)> = Vec::new();
        if !is_timeline {
            let snapshot = self.wb.pivots[pidx].clone_for_compute();
            for &col in &checked {
                let already_has_slicer = snapshot
                    .options
                    .slicers
                    .iter()
                    .any(|s| s.col == col && !s.timeline);
                let has_explicit_keep = snapshot
                    .spec
                    .filters
                    .iter()
                    .any(|f| f.col == col && !f.keep.is_empty())
                    || snapshot
                        .options
                        .slicer_filters
                        .get(&col)
                        .is_some_and(|k| !k.is_empty());
                if already_has_slicer || has_explicit_keep {
                    continue;
                }
                let hidden_set: sheetcore::pivot::MemberSelection<'_> = snapshot
                    .spec
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| f.col == col && f.group == GroupBy::None)
                    .filter_map(|(idx, _)| snapshot.options.row_ext.get(idx))
                    .chain(
                        snapshot
                            .spec
                            .cols
                            .iter()
                            .enumerate()
                            .filter(|(_, f)| f.col == col && f.group == GroupBy::None)
                            .filter_map(|(idx, _)| snapshot.options.col_ext.get(idx)),
                    )
                    .flat_map(|ext| ext.hidden_items.iter().map(String::as_str))
                    .collect();
                if !hidden_set.is_empty() {
                    let all_items = self.distinct_items_for_col(&snapshot, col, &GroupBy::None);
                    let visible: Vec<String> = all_items
                        .iter()
                        .filter(|item| {
                            !hidden_set.contains(&item.key)
                        })
                        .map(|item| item.key.clone())
                        .collect();
                    if !visible.is_empty() && visible.len() < all_items.len() {
                        initial_slicer_keeps.push((col, visible));
                    }
                }
            }
        }
        let pivots_before = self.wb.pivots.clone();
        let removed_before = self.wb.pivots_removed_parts.clone();
        let model_mut = &mut self.wb.pivots[pidx];
        // 保留仍勾选的旧切片器位置，移除取消的，新增勾选的
        let mut dropped_cols = Vec::new();
        model_mut.options.slicers.retain(|s| {
            let keep = s.timeline != is_timeline || checked.contains(&s.col);
            if !keep {
                dropped_cols.push(s.col);
            }
            keep
        });
        // A filter must not outlive the only control that shows it, as when the card is closed.
        let mut filter_cleared = false;
        for col in dropped_cols {
            if !model_mut.options.slicers.iter().any(|s| s.col == col) {
                filter_cleared |= model_mut.options.slicer_filters.remove(&col).is_some();
            }
        }
        let mut offset = model_mut.options.slicers.len() as f32;
        for col in checked {
            if !model_mut
                .options
                .slicers
                .iter()
                .any(|s| s.col == col && s.timeline == is_timeline)
            {
                let title = profiles
                    .iter()
                    .find(|p| p.col == col)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| sheetcore::model::col_label(col));
                let anchor_x = ((model_mut.rect.3 + 2) as f32) * 64.0 + offset * 28.0;
                let anchor_y = (model_mut.anchor.0 as f32) * 20.0 + offset * 24.0;
                model_mut.options.slicers.push(PivotSlicerSpec {
                    id: next_pivot_id(),
                    col,
                    title,
                    pos: [anchor_x, anchor_y],
                    width: if is_timeline { 312.0 } else { 224.0 },
                    height: if is_timeline { 138.0 } else { 196.0 },
                    columns: if is_timeline { 1 } else { 2 },
                    timeline: is_timeline,
                    ..Default::default()
                });
                offset += 1.0;
            }
        }
        for (col, keep) in initial_slicer_keeps {
            model_mut.options.slicer_filters.insert(col, keep);
        }
        if self.wb.pivots != pivots_before {
            self.wb.pivots[pidx].modified = true;
            let lbl = if is_timeline {
                crate::i18n::pick("更新透视表时间线", "Update PivotTable Timelines")
            } else {
                crate::i18n::pick("更新透视表切片器", "Update PivotTable Slicers")
            };
            if filter_cleared {
                let id = self.wb.pivots[pidx].id;
                self.refresh_slicer_changes(pivots_before, &[id], lbl);
                return;
            }
            self.commit_pivot_tx(
                lbl.to_string(),
                (self.sheet_idx, self.sel.0, self.sel.1),
                PivotUndoEdit {
                    relocation: None,
                    target_sheet,
                    inserted_sheets: Vec::new(),
                    linked_charts: Vec::new(),
                    deltas: Vec::new(),
                    col_widths: Vec::new(),
                    pivots_before,
                    pivots_after: self.wb.pivots.clone(),
                    removed_before,
                    removed_after: self.wb.pivots_removed_parts.clone(),
                },
            );
        }
    }

    // `draw_modern_pivot_slicers` 已移至 `pivot_ui/slicer_ui.rs`（网格锚定切片器 + 可视化周期条日程表 + 报表连接）
}

// =========================================================================
// 内部辅助函数：字段拖拽落点与撤销差分捕获
// =========================================================================

type Region = (u32, u32, u32, u32);

fn pivot_has_fields(model: &PivotTableModel) -> bool {
    !model.spec.rows.is_empty() || !model.spec.cols.is_empty() || !model.spec.values.is_empty()
        || !model.spec.filters.is_empty() || !model.options.calc_fields.is_empty()
}

/// Every consumer must check the calculation before inspecting or writing
/// its output. Even an empty pivot has a 4-by-3 placeholder on the sheet.
pub(crate) fn pivot_output_rect(
    model: &PivotTableModel,
    computed: &ComputedPivot,
) -> Result<Region, String> {
    computed.check_capacity().map_err(|reason| reason.to_string())?;
    let rect = if pivot_has_fields(model) {
        computed.meta.rect
    } else {
        let (r, c) = model.anchor;
        (r, c, r.saturating_add(3), c.saturating_add(2))
    };
    if rect.2 >= sheetcore::sync::MAX_ROWS || rect.3 >= sheetcore::sync::MAX_COLS {
        return Err("透视表结果将超出工作表边界".into());
    }
    Ok(rect)
}

fn pivot_source_watch_rect(model: &PivotTableModel) -> Region {
    let (r1, c1, r2, c2) = model.spec.source;
    if model.options.auto_expand_source || model.options.source_whole_columns {
        (
            r1,
            c1,
            r2.saturating_add(1).min(sheetcore::sync::MAX_ROWS - 1),
            c2,
        )
    } else {
        (r1, c1, r2, c2)
    }
}

fn source_formula_digest(sheet: &Sheet, rect: Region) -> u64 {
    use std::hash::{Hash, Hasher};
    if !sheet.has_formulas() {
        return 0;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (pos, view) in sheet.formula_cells() {
        if (rect.0..=rect.2).contains(&pos.row) && (rect.1..=rect.3).contains(&pos.col) {
            pos.row.hash(&mut hasher);
            pos.col.hash(&mut hasher);
            match view.value().as_ref() {
                Value::Empty => 0u8.hash(&mut hasher),
                Value::Number(n) => {
                    1u8.hash(&mut hasher);
                    n.to_bits().hash(&mut hasher);
                }
                Value::Text(s) => {
                    2u8.hash(&mut hasher);
                    s.hash(&mut hasher);
                }
                Value::Bool(b) => {
                    3u8.hash(&mut hasher);
                    b.hash(&mut hasher);
                }
                Value::Error(e) => {
                    4u8.hash(&mut hasher);
                    std::mem::discriminant(e).hash(&mut hasher);
                }
            }
        }
    }
    hasher.finish()
}

pub(crate) fn rect_overlaps(a: Region, b: Region) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

fn rect_contains(rect: Region, r: u32, c: u32) -> bool {
    (rect.0..=rect.2).contains(&r) && (rect.1..=rect.3).contains(&c)
}

fn pivot_chart_location(prefix: &str) -> (&str, &str, bool) {
    let inner = prefix.strip_prefix('\'').and_then(|s| s.strip_suffix('\''));
    let location = inner.unwrap_or(prefix);
    let (book, sheet) = location.split_at(location.rfind(']').map_or(0, |i| i + 1));
    (book, sheet, inner.is_some())
}

fn split_sheet_ref(raw: &str) -> (Option<String>, &str) {
    let trimmed = raw.trim();
    let mut in_quote = false;
    let mut chars = trimmed.char_indices().peekable();
    while let Some((byte_idx, ch)) = chars.next() {
        match ch {
            '\'' => {
                if in_quote && chars.peek().is_some_and(|&(_, next)| next == '\'') {
                    chars.next();
                    continue;
                }
                in_quote = !in_quote;
            }
            '!' if !in_quote => {
                let head = trimmed[..byte_idx].trim();
                let tail = trimmed[byte_idx + 1..].trim();
                let name = if head.len() >= 2 && head.starts_with('\'') && head.ends_with('\'') {
                    head[1..head.len() - 1].replace("''", "'")
                } else {
                    head.to_string()
                };
                return (Some(name), tail);
            }
            _ => {}
        }
    }
    (None, trimmed)
}

fn parse_col_letters(raw: &str) -> Option<u32> {
    let clean = raw.trim().replace('$', "");
    if clean.is_empty() || !clean.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut col: u32 = 0;
    for b in clean.bytes() {
        let v = (b.to_ascii_uppercase() - b'A') as u32 + 1;
        col = col.checked_mul(26)?.checked_add(v)?;
    }
    let idx = col.checked_sub(1)?;
    (idx < sheetcore::sync::MAX_COLS).then_some(idx)
}

fn normalize_source_rect(sh: &Sheet, rect: Region) -> Region {
    let (mut r1, mut c1, mut r2, mut c2) = rect;
    if r1 == 0 && r2 >= sheetcore::sync::MAX_ROWS - 1 {
        let max_r = sh
            .used_bounds()
            .map(|b| b.2)
            .unwrap_or(1)
            .max(1)
            .min(sheetcore::sync::MAX_ROWS - 1);
        r2 = max_r;
    }
    if c1 == 0 && c2 >= sheetcore::sync::MAX_COLS - 1 {
        let max_c = sh
            .used_bounds()
            .map(|b| b.3)
            .unwrap_or(0)
            .min(sheetcore::sync::MAX_COLS - 1);
        c2 = max_c;
    }
    if r1 > r2 {
        std::mem::swap(&mut r1, &mut r2);
    }
    if c1 > c2 {
        std::mem::swap(&mut c1, &mut c2);
    }
    (r1, c1, r2, c2)
}

fn excluded_reports(wb: &sheetcore::Workbook, sheet_idx: usize) -> Vec<Region> {
    let mut rects: Vec<(u32, u32, u32, u32)> = wb
        .pivots
        .iter()
        .filter(|p| p.target_sheet == sheet_idx)
        .map(|p| p.rect)
        .collect();
    if let Some(sh) = wb.sheets.get(sheet_idx) {
        let sid = sh.identity;
        for ep in &wb.external_pivots {
            if ep.sheet_id == sid {
                rects.push(ep.rect);
            }
        }
    }
    rects
}

/// UI and AI previews must resolve exactly the same source, without changing
/// the live definition on a missing name or an invalid field remap.
pub(crate) fn resolved_pivot_source(
    wb: &sheetcore::Workbook, src_idx: usize, model: &PivotTableModel,
) -> Result<Region, String> {
    let source = model.spec.source;
    if let Some(name) = &model.source_name {
        let (si, rect) = sheetcore::pivot_parse::named_pivot_source(wb, Some(src_idx), name)
            .ok_or_else(|| format!("找不到透视表数据源「{name}」，请更改数据源"))?;
        let count = |m: &PivotTableModel| m.spec.rows.len() + m.spec.cols.len()
            + m.spec.values.len() + m.spec.filters.len();
        let valid = si == src_idx && rect.2 > rect.0 && rect.1 == source.1 && {
            let mut moved = model.clone_for_compute();
            moved.spec.source = rect;
            sheetcore::formula::with_date_system(wb.date_system, || {
                sheetcore::pivot_source::settle(&wb.sheets[src_idx], &wb.styles, &mut moved)
            });
            count(&moved) == count(model)
                && moved.spec.rows.iter().chain(&moved.spec.cols).map(|f| f.col)
                    .chain(moved.spec.values.iter().map(|f| f.col))
                    .chain(moved.spec.filters.iter().map(|f| f.col))
                    .all(|col| (rect.1..=rect.3).contains(&col))
        };
        if !valid {
            return Err(format!("数据源「{name}」的位置或字段已改变，请重新选择数据源"));
        }
        return Ok(rect);
    }
    if model.options.source_whole_columns || model.options.auto_expand_source {
        let excluded = excluded_reports(wb, src_idx);
        let sheet = &wb.sheets[src_idx];
        return Ok(if model.options.source_whole_columns {
            sheetcore::pivot_source::whole_column_source(sheet, source, &excluded)
        } else {
            detect_expanded_source_excluding(sheet, source, &excluded).unwrap_or(source)
        });
    }
    Ok(source)
}

fn pivot_source_label(sheet: &Sheet, rect: Region) -> String {
    sheet.tables.iter().find(|table| {
        let (r, c, end, last) = table.range;
        (r, c, end.saturating_sub(u32::from(table.totals_row)), last) == rect
    }).map(|t| t.name.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| {
        format!("{}:{}", cell_name(rect.0, rect.1), cell_name(rect.2, rect.3))
    })
}

/// Label for a range the user dragged. Whole columns stay whole columns (`A:E`).
fn picked_source_label(sheet: &Sheet, picked: Region, rect: Region) -> String {
    if picked.0 == 0 && picked.2 >= sheetcore::sync::MAX_ROWS - 1 {
        format!("{}:{}", sheetcore::model::col_label(rect.1), sheetcore::model::col_label(rect.3))
    } else {
        pivot_source_label(sheet, rect)
    }
}

/// The source of an existing report as the dialogs show it.
fn pivot_model_source_text(model: &PivotTableModel) -> String {
    let (r1, c1, r2, c2) = model.spec.source;
    match &model.source_name {
        Some(name) => name.clone(),
        None if model.options.source_whole_columns => {
            format!("{}:{}", sheetcore::model::col_label(c1), sheetcore::model::col_label(c2))
        }
        None => crate::range_label((r1, c1), (r2, c2)),
    }
}

fn is_whole_column_text(raw: &str) -> bool {
    let (_, range) = split_sheet_ref(raw.trim());
    match parse_a1_range(range) {
        Some(rect) => rect.0 == 0 && rect.2 >= sheetcore::sync::MAX_ROWS - 1,
        None => range.split_once(':')
            .is_some_and(|(a, b)| parse_col_letters(a).is_some() && parse_col_letters(b).is_some()),
    }
}

fn pivot_source_name(raw: &str) -> Option<String> {
    let (_, range) = split_sheet_ref(raw.trim());
    (!range.is_empty() && !range.contains(':') && parse_a1_range(range).is_none())
        .then(|| range.to_owned())
}

fn validate_pivot_headers(sheet: &Sheet, rect: Region) -> Result<(), String> {
    for c in rect.1..=rect.3 {
        let header = sheet.value_ref(rect.0, c);
        if matches!(header.as_ref(), Value::Empty)
            || matches!(header.as_ref(), Value::Text(t) if t.trim().is_empty()) {
            return Err(format!("{} 的字段名为空，请先填写数据源首行的表头", cell_name(rect.0, c)));
        }
    }
    Ok(())
}

fn parse_pivot_source_text(
    wb: &sheetcore::Workbook,
    default_sheet_idx: usize,
    raw: &str,
) -> Result<(usize, Region), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请先输入或点击「拾取」选择数据源区域（例如 A1:D10）".into());
    }
    let (sheet_name_opt, range_part) = split_sheet_ref(trimmed);
    let sheet_idx = if let Some(name) = sheet_name_opt {
        wb.sheets
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(&name))
            .ok_or_else(|| format!("找不到工作表「{name}」"))?
    } else {
        default_sheet_idx.min(wb.sheets.len().saturating_sub(1))
    };
    let sh = wb.sheet(sheet_idx);
    let rect = if let Some(r) = parse_a1_range(range_part) {
        normalize_source_rect(sh, r)
    } else if let Some((a, b)) = range_part.split_once(':')
        && let (Some(c1), Some(c2)) = (parse_col_letters(a), parse_col_letters(b))
    {
        let (lo_c, hi_c) = (c1.min(c2), c1.max(c2));
        let (r1, r2) = if let Some((ur1, _, ur2, _)) = sh.used_bounds() {
            (ur1, ur2.max(ur1.saturating_add(1)).min(sheetcore::sync::MAX_ROWS - 1))
        } else {
            (0, 1)
        };
        (r1, lo_c, r2, hi_c)
    } else if let Some((si, rect)) = sheetcore::pivot_parse::named_pivot_source(wb, Some(sheet_idx), range_part) {
        if rect.2 <= rect.0 {
            return Err("数据源至少需要一行表头和一行数据".into());
        }
        return Ok((si, rect));
    } else {
        return Err("请输入有效的数据区域、表格名称或区域名称".into());
    };
    let rect = if is_whole_column_text(trimmed) {
        sheetcore::pivot_source::whole_column_source(sh, rect, &existing_pivot_rects(wb, sheet_idx))
    } else {
        rect
    };
    if rect.2 <= rect.0 || rect.3 < rect.1 {
        return Err("数据源区域至少需要 2 行（1 行表头 + 1 行数据），例如 A1:D10".into());
    }
    Ok((sheet_idx, rect))
}

fn parse_pivot_dest_cell(
    wb: &sheetcore::Workbook,
    default_sheet_idx: usize,
    raw: &str,
) -> Result<(usize, (u32, u32)), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请填写放置透视表的起始单元格（例如 G1）".into());
    }
    let (sheet_name_opt, cell_part) = split_sheet_ref(trimmed);
    let sheet_idx = if let Some(name) = sheet_name_opt {
        wb.sheets
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(&name))
            .ok_or_else(|| format!("找不到目标工作表「{name}」"))?
    } else {
        default_sheet_idx.min(wb.sheets.len().saturating_sub(1))
    };
    let parsed = parse_a1_range(cell_part)
        .ok_or_else(|| "放置位置格式无效，请填写单元格地址（例如 G1 或 Sheet2!A1）".to_string())?;
    if parsed.0 != parsed.2 || parsed.1 != parsed.3 {
        return Err("放置位置应为一个起始单元格，例如 G1".into());
    }
    Ok((sheet_idx, (parsed.0, parsed.1)))
}

/// 将透视表模型切换到新的 `(new_src_si, new_src_rect)` 数据源：
/// - 校验新区域有效且不与透视表自身输出重叠；
/// - 同表同行头时保留仍在列范围内的字段，列移出或切换表/行头时按表头名称自动重映射，找不到的越界字段安全移除；
/// - 若新区域下方紧邻已有数据，自动关闭 `auto_expand_source` 防止刷新时被还原为旧范围。
/// 返回 `(被移除的越界字段数, 是否自动关闭了新增行扩展)`。
fn prepare_pivot_source_change(
    wb: &sheetcore::Workbook,
    model: &mut PivotTableModel,
    new_src_si: usize,
    new_src_rect: Region,
    desired_auto_expand: bool,
) -> Result<(usize, bool), String> {
    if new_src_si >= wb.sheets.len() {
        return Err("目标源工作表不存在".into());
    }
    if new_src_rect.2 <= new_src_rect.0
        || new_src_rect.3 < new_src_rect.1
        || new_src_rect.2 >= sheetcore::sync::MAX_ROWS
        || new_src_rect.3 >= sheetcore::sync::MAX_COLS
    {
        return Err("数据源区域无效，至少需要 1 行表头和 1 行数据".into());
    }
    if new_src_si == model.target_sheet
        && (rect_overlaps(new_src_rect, model.rect)
            || rect_contains(new_src_rect, model.anchor.0, model.anchor.1))
    {
        return Err("新数据源区域与当前透视表位置重叠，请重新选择区域".into());
    }
    validate_pivot_headers(wb.sheet(new_src_si), new_src_rect)?;

    let old_src_si = model
        .source_sheet_id
        .and_then(|sid| wb.sheets.iter().position(|s| s.identity == sid))
        .or_else(|| {
            wb.sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(&model.source_sheet))
        });
    let old_src_rect = model.spec.source;
    let same_header_context = old_src_si == Some(new_src_si) && old_src_rect.0 == new_src_rect.0;

    let new_headers = source_field_names(wb.sheet(new_src_si), new_src_rect);
    let old_headers = old_src_si.map(|si| source_field_names(wb.sheet(si), old_src_rect));
    let find_by_old_header = |old_col: u32| -> Option<u32> {
        let old_name = old_headers.as_ref()?.get(old_col.checked_sub(old_src_rect.1)? as usize)?;
        let pos = new_headers.iter().position(|n| n.eq_ignore_ascii_case(old_name))?;
        Some(new_src_rect.1 + pos as u32)
    };

    let remap_col = |old_col: u32| -> Option<u32> {
        if same_header_context {
            if (new_src_rect.1..=new_src_rect.3).contains(&old_col) {
                Some(old_col)
            } else {
                find_by_old_header(old_col)
            }
        } else {
            find_by_old_header(old_col)
        }
    };

    let field_count = |m: &PivotTableModel| m.spec.rows.len() + m.spec.cols.len() + m.spec.values.len() + m.spec.filters.len();
    let before = field_count(model);
    if same_header_context {
        model.remap_source_columns_between(old_src_rect, new_src_rect, &remap_col);
    } else {
        model.remap_source_columns(&remap_col);
        model.preserved_formats_xml = None;
        model.preserved_cf_xml = None;
        model.preserved_chart_formats_xml = None;
    }
    model.options.source_fields.clear();
    let pruned = before - field_count(model);

    if !same_header_context || pruned > 0 {
        model.options.collapsed_rows.clear();
        model.options.collapsed_cols.clear();
    }

    let auto_expand_clamped = desired_auto_expand
        && detect_expanded_source_excluding(
            &wb.sheets[new_src_si],
            new_src_rect,
            &existing_pivot_rects(wb, new_src_si),
        )
        .is_some();
    model.options.auto_expand_source = if auto_expand_clamped {
        false
    } else {
        desired_auto_expand
    };
    model.source_sheet = wb.sheets[new_src_si].name.clone();
    model.source_sheet_id = Some(wb.sheets[new_src_si].identity);
    model.source_name = None;
    model.spec.source = new_src_rect;
    model.modified = true;
    model.ensure_ext_synced();
    Ok((pruned, auto_expand_clamped))
}

fn existing_pivot_rects(wb: &sheetcore::Workbook, si: usize) -> Vec<Region> {
    let sh_id = wb.sheet(si).identity;
    wb.pivots
        .iter()
        .filter(|p| p.target_sheet == si)
        .map(|p| p.rect)
        .chain(
            wb.external_pivots
                .iter()
                .filter(|p| p.sheet_id == sh_id)
                .map(|p| p.rect),
        )
        .collect()
}

fn find_best_data_region_on_sheet(
    wb: &sheetcore::Workbook,
    si: usize,
) -> (Option<Region>, Option<Region>) {
    let sh = wb.sheet(si);
    // 优先识别结构化「表格」对象
    let mut best_table: Option<(u64, Region)> = None;
    for t in &sh.tables {
        let r2 = t.range.2.saturating_sub(u32::from(t.totals_row));
        if r2 > t.range.0 && t.range.3 >= t.range.1 {
            let rect = (t.range.0, t.range.1, r2, t.range.3);
            let area = u64::from(rect.2 - rect.0 + 1) * u64::from(rect.3 - rect.1 + 1);
            if best_table.is_none_or(|(best_a, _)| area > best_a) {
                best_table = Some((area, rect));
            }
        }
    }
    if let Some((_, rect)) = best_table {
        return (Some(rect), None);
    }

    let Some(bounds) = sh.used_bounds() else {
        return (None, None);
    };
    let pivot_rects = existing_pivot_rects(wb, si);
    let mut remaining = vec![bounds];
    for &pr in &pivot_rects {
        remaining = sheetcore::cf::subtract_rect(&remaining, pr);
    }

    let mut best_multi: Option<((u8, u64), Region)> = None;
    let mut best_single: Option<(u32, Region)> = None;
    let mut iters = 0usize;
    while !remaining.is_empty() && iters < 32 {
        iters += 1;
        let rem = remaining.remove(0);
        let Some((pos, _)) = sh.iter_rect_views(rem).next() else {
            continue;
        };
        let raw_reg = sheetcore::sort_filter::current_region(sh, pos.row, pos.col);
        remaining = sheetcore::cf::subtract_rect(&remaining, raw_reg);
        remaining.extend(sheetcore::cf::subtract_rect(&[rem], raw_reg));

        let mut clipped = vec![raw_reg];
        for &pr in &pivot_rects {
            if clipped.iter().any(|&c| rect_overlaps(c, pr)) {
                clipped = sheetcore::cf::subtract_rect(&clipped, pr);
            }
        }
        for cand in clipped {
            let rows = u64::from(cand.2.saturating_sub(cand.0) + 1);
            let cols = u64::from(cand.3.saturating_sub(cand.1) + 1);
            if cand.2 > cand.0 {
                let score = (u8::from(cols >= 2), rows.saturating_mul(cols));
                if best_multi.is_none_or(|(s, _)| score > s) {
                    best_multi = Some((score, cand));
                }
            } else if cand.2 == cand.0 {
                let width = cand.3.saturating_sub(cand.1) + 1;
                if best_single.is_none_or(|(w, _)| width > w) {
                    best_single = Some((width, cand));
                }
            }
        }
    }

    (best_multi.map(|(_, r)| r), best_single.map(|(_, r)| r))
}

fn detect_pivot_source(
    wb: &sheetcore::Workbook,
    cur_sheet_idx: usize,
    explicit_rect: Option<Region>,
    sel_rect: Region,
    sel: (u32, u32),
) -> Option<(usize, Region)> {
    let cur_sh = wb.sheet(cur_sheet_idx);
    // Structured table commands and a single selected table cell both bind to the table.
    // Its totals row and neighbouring worksheet cells are outside the pivot cache.
    if let Some(table) = cur_sh.tables.iter().find(|t| {
        explicit_rect == Some(t.range) || (explicit_rect.is_none() && sel_rect == t.range)
            || (explicit_rect.is_none() && sel_rect == (sel.0, sel.1, sel.0, sel.1)
                && rect_contains(t.range, sel.0, sel.1))
    }) {
        let (r, c, end, last) = table.range;
        return Some((cur_sheet_idx, (r, c, end.saturating_sub(u32::from(table.totals_row)), last)));
    }
    if let Some(raw) = explicit_rect {
        let r = normalize_source_rect(cur_sh, raw);
        if r.2 > r.0 && r.3 >= r.1 {
            return Some((cur_sheet_idx, r));
        }
    }

    let pivot_rects = existing_pivot_rects(wb, cur_sheet_idx);
    let overlaps_pivot = |r: Region| pivot_rects.iter().any(|&pr| rect_overlaps(pr, r));

    // 1. 用户显式拖选了多格区域
    if sel_rect.0 != sel_rect.2 || sel_rect.1 != sel_rect.3 {
        let sr = normalize_source_rect(cur_sh, sel_rect);
        if sr.2 > sr.0 && sr.3 >= sr.1 {
            return Some((cur_sheet_idx, sr));
        }
        // 单行拖选（如仅选了表头行）：先尝试扩选连续表，否则补 1 行数据位
        if sr.2 == sr.0 {
            let reg = sheetcore::sort_filter::current_region(cur_sh, sr.0, sr.1);
            if reg.2 > reg.0 && !overlaps_pivot(reg) {
                return Some((cur_sheet_idx, reg));
            }
            if cur_sh.iter_rect_views(sr).next().is_some() {
                let expanded = (
                    sr.0,
                    sr.1,
                    sr.0.saturating_add(1).min(sheetcore::sync::MAX_ROWS - 1),
                    sr.3,
                );
                if expanded.2 > expanded.0 {
                    return Some((cur_sheet_idx, expanded));
                }
            }
        }
    }

    // 2. 用户未框选（单格光标）：若光标在数据表内且不在已有透视表内，优先当前连续区域
    if !pivot_rects.iter().any(|&pr| rect_contains(pr, sel.0, sel.1)) {
        let reg = sheetcore::sort_filter::current_region(cur_sh, sel.0, sel.1);
        if reg.2 > reg.0 && !overlaps_pivot(reg) {
            return Some((cur_sheet_idx, reg));
        }
    }

    // 3. 当前工作表内自动查找最大的数据表（支持空单元格起点、标题空行分隔、或光标在既有透视表内）
    let (cur_multi, cur_single) = find_best_data_region_on_sheet(wb, cur_sheet_idx);
    if let Some(r) = cur_multi {
        return Some((cur_sheet_idx, r));
    }

    // 4. 当前工作表无多行数据（如在空白 Sheet2 中创建）：扫描其它工作表（优先前一张表）
    let mut other_order = Vec::with_capacity(wb.sheets.len());
    if let Some(prev) = cur_sheet_idx.checked_sub(1) {
        other_order.push(prev);
    }
    for si in 0..wb.sheets.len() {
        if si != cur_sheet_idx && !other_order.contains(&si) {
            other_order.push(si);
        }
    }
    let mut fallback_other_single: Option<(usize, Region)> = None;
    for si in other_order {
        let (multi, single) = find_best_data_region_on_sheet(wb, si);
        if let Some(r) = multi {
            return Some((si, r));
        }
        if fallback_other_single.is_none()
            && let Some(r) = single
        {
            fallback_other_single = Some((si, r));
        }
    }

    // 5. 若全簿只有表头单行数据，自动向下预留 1 行数据（配合自动扩展新增行，立即可建空白透视表）
    if let Some(r) = cur_single {
        let r2 = r.0.saturating_add(1).min(sheetcore::sync::MAX_ROWS - 1);
        if r2 > r.0 {
            return Some((cur_sheet_idx, (r.0, r.1, r2, r.3)));
        }
    }
    if let Some((si, r)) = fallback_other_single {
        let r2 = r.0.saturating_add(1).min(sheetcore::sync::MAX_ROWS - 1);
        if r2 > r.0 {
            return Some((si, (r.0, r.1, r2, r.3)));
        }
    }

    None
}

fn estimate_pivot_footprint(
    wb: &sheetcore::Workbook,
    source_si: usize,
    source_rect: Region,
    preset: Option<&PivotPreset>,
) -> (u32, u32) {
    let Some(preset) = preset else {
        return (4, 3);
    };
    if source_rect.2.saturating_sub(source_rect.0) > 2_000 {
        return (24, 6);
    }
    let src_sh = wb.sheet(source_si);
    let mut spec = preset.spec.clone();
    spec.source = source_rect;
    let mut model = PivotTableModel::new(
        "预览".into(),
        src_sh.name.clone(),
        Some(src_sh.identity),
        source_si,
        (0, 0),
        spec,
    );
    model.options = preset.options.clone();
    model.ensure_ext_synced();
    let computed = sheetcore::formula::with_date_system(wb.date_system, || {
        compute_table_with_styles(src_sh, &wb.styles, &model)
    });
    // This is a hint for positioning only, just like the large-source
    // estimate above. Creation checks the actual anchor before any write.
    let Ok(rect) = pivot_output_rect(&model, &computed) else {
        return (24, 6);
    };
    let h = rect.2.saturating_sub(rect.0) + 1;
    let w = rect.3.saturating_sub(rect.1) + 1;
    (h.max(4), w.max(3))
}

fn pick_default_pivot_destination(
    wb: &sheetcore::Workbook,
    dest_si: usize,
    source_si: usize,
    source_rect: Option<Region>,
    sel: (u32, u32),
    est_h: u32,
    est_w: u32,
) -> (u32, u32) {
    let same_sheet_source = (dest_si == source_si).then_some(source_rect).flatten();
    let fits = |r: u32, c: u32| -> bool {
        let Some(r2) = r.checked_add(est_h.saturating_sub(1)) else {
            return false;
        };
        let Some(c2) = c.checked_add(est_w.saturating_sub(1)) else {
            return false;
        };
        if r2 >= sheetcore::sync::MAX_ROWS || c2 >= sheetcore::sync::MAX_COLS {
            return false;
        }
        validate_output(wb, dest_si, (r, c, r2, c2), same_sheet_source, None).is_ok()
    };

    // 1. 若用户光标本身在目标表的空白且无冲突区域（如点在空白处准备放透视表，或在空白 Sheet2 的 A1），直接放光标处
    if fits(sel.0, sel.1) {
        return sel;
    }

    let sh = wb.sheet(dest_si);
    let mut max_col: u32 = same_sheet_source.map(|s| s.3).unwrap_or(0);
    let mut max_row: u32 = same_sheet_source.map(|s| s.2).unwrap_or(0);
    let mut has_any = same_sheet_source.is_some();

    if let Some((_, _, ur2, uc2)) = sh.used_bounds() {
        max_row = if has_any { max_row.max(ur2) } else { ur2 };
        max_col = if has_any { max_col.max(uc2) } else { uc2 };
        has_any = true;
    }
    for pr in existing_pivot_rects(wb, dest_si) {
        max_row = if has_any { max_row.max(pr.2) } else { pr.2 };
        max_col = if has_any { max_col.max(pr.3) } else { pr.3 };
        has_any = true;
    }
    for t in &sh.tables {
        max_row = if has_any { max_row.max(t.range.2) } else { t.range.2 };
        max_col = if has_any { max_col.max(t.range.3) } else { t.range.3 };
        has_any = true;
    }
    for m in &sh.merges {
        max_row = if has_any { max_row.max(m.2) } else { m.2 };
        max_col = if has_any { max_col.max(m.3) } else { m.3 };
        has_any = true;
    }

    // 2. 源表同页时，优先放到源表右侧空一列的位置，并优先就近向右探测空闲位，避免受远端单格/样式干扰跳到极端列
    if let Some(src) = same_sheet_source {
        let start_col = src.3.saturating_add(2);
        if fits(src.0, start_col) {
            return (src.0, start_col);
        }
        let step = est_w.max(3).saturating_add(1);
        let mut c = start_col;
        for _ in 0..16 {
            c = c.saturating_add(step);
            if c >= sheetcore::sync::MAX_COLS {
                break;
            }
            if fits(src.0, c) {
                return (src.0, c);
            }
        }
        let right_of_all = max_col.saturating_add(2);
        if right_of_all != start_col && fits(src.0, right_of_all) {
            return (src.0, right_of_all);
        }
    } else if has_any {
        let right_of_all = max_col.saturating_add(2);
        if fits(0, right_of_all) {
            return (0, right_of_all);
        }
    }

    // 3. 右侧空间受限时，尝试放到现有数据下方空一行处
    let below_row = if has_any {
        max_row.saturating_add(2)
    } else {
        0
    };
    let base_col = same_sheet_source.map(|s| s.1).unwrap_or(0);
    if fits(below_row, base_col) {
        return (below_row, base_col);
    }
    if base_col != 0 && fits(below_row, 0) {
        return (below_row, 0);
    }

    same_sheet_source
        .map(|s| (s.0, s.3.saturating_add(2).min(sheetcore::sync::MAX_COLS - 1)))
        .unwrap_or(sel)
}

fn union_rect(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> (u32, u32, u32, u32) {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

fn capture_rect_cells(
    sh: &Sheet,
    rect: (u32, u32, u32, u32),
) -> sheetcore::pivot_engine::RectCellsSnapshot {
    sheetcore::pivot_engine::capture_rect_cells_fast(sh, rect)
}

fn build_rect_deltas(
    sheet_idx: usize,
    before: &sheetcore::pivot_engine::RectCellsSnapshot,
    after_sh: &Sheet,
    rect: (u32, u32, u32, u32),
) -> Vec<CellDelta> {
    sheetcore::pivot_engine::build_rect_deltas_fast(sheet_idx, before, after_sh, rect)
}

fn col_custom_width(sh: &Sheet, c: u32) -> Option<f32> {
    let sz = sh.cols.size(c);
    let def = sh.cols.default_size();
    ((sz - def).abs() > 0.01).then_some(sz)
}

fn capture_col_widths(sh: &Sheet, c1: u32, c2: u32) -> Vec<(u32, Option<f32>)> {
    (c1..=c2).map(|c| (c, col_custom_width(sh, c))).collect()
}

fn build_col_width_deltas(
    before: &[(u32, Option<f32>)],
    after_sh: &Sheet,
    c1: u32,
    c2: u32,
) -> Vec<(u32, Option<f32>, Option<f32>)> {
    let mut out = Vec::new();
    let bmap: std::collections::HashMap<u32, Option<f32>> = before.iter().copied().collect();
    for c in c1..=c2 {
        let b = bmap.get(&c).copied().flatten();
        let a = col_custom_width(after_sh, c);
        if b != a {
            out.push((c, b, a));
        }
    }
    out
}

impl SheetApp {
    /// 调试/视觉验收用：在当前表写入一份真实财务销售明细分录表，方便立即打开向导或演示透视表。
    pub(crate) fn seed_pivot_demo_data(&mut self) {
        let sh = self.wb.sheet_mut(0);
        sh.name = "销售明细".into();
        let headers = ["区域", "城市", "产品线", "订单日期", "客户", "销售额", "利润", "数量"];
        for (c, h) in headers.iter().enumerate() {
            sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
        }
        let rows: [(&str, &str, &str, &str, &str, f64, f64, f64); 18] = [
            ("华东", "上海", "企业版", "2026-01-15", "星辰科技", 185000.0, 52000.0, 12.0),
            ("华东", "上海", "云服务", "2026-02-18", "远航物流", 96000.0, 28500.0, 8.0),
            ("华东", "杭州", "企业版", "2026-01-22", "青禾电商", 142000.0, 41200.0, 10.0),
            ("华东", "杭州", "专业版", "2026-03-09", "西湖智造", 68000.0, -4500.0, 6.0),
            ("华东", "苏州", "云服务", "2026-04-11", "昆仑精工", 112000.0, 35600.0, 9.0),
            ("华东", "南京", "企业版", "2026-05-03", "金陵医药", 128000.0, 38900.0, 7.0),
            ("华北", "北京", "企业版", "2026-01-28", "北辰金融", 264000.0, 84000.0, 16.0),
            ("华北", "北京", "云服务", "2026-02-14", "燕京数科", 158000.0, 49200.0, 11.0),
            ("华北", "北京", "专业版", "2026-04-20", "长城制造", 82000.0, 19800.0, 5.0),
            ("华北", "天津", "云服务", "2026-03-19", "渤海港务", 74000.0, 18400.0, 6.0),
            ("华北", "青岛", "专业版", "2026-05-12", "海川机电", 59000.0, -2800.0, 4.0),
            ("华南", "深圳", "企业版", "2026-01-11", "鹏城芯片", 238000.0, 76500.0, 15.0),
            ("华南", "深圳", "云服务", "2026-03-25", "前海跨境", 174000.0, 56200.0, 13.0),
            ("华南", "广州", "企业版", "2026-02-09", "岭南商贸", 119000.0, 33400.0, 8.0),
            ("华南", "广州", "专业版", "2026-04-15", "珠江食品", 63000.0, 15200.0, 5.0),
            ("西南", "成都", "企业版", "2026-02-27", "天府生物", 136000.0, 40500.0, 9.0),
            ("西南", "成都", "云服务", "2026-05-08", "蓉城文创", 89000.0, 26100.0, 7.0),
            ("西南", "重庆", "专业版", "2026-03-30", "巴渝汽车", 71000.0, 16800.0, 6.0),
        ];
        for (i, (reg, city, prod, dt, cust, sales, profit, qty)) in rows.iter().enumerate() {
            let r = (i + 1) as u32;
            sh.set(r, 0, Cell { value: Value::Text((*reg).into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text((*city).into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Text((*prod).into()), formula: None });
            sh.set(r, 3, Cell { value: Value::Text((*dt).into()), formula: None });
            sh.set(r, 4, Cell { value: Value::Text((*cust).into()), formula: None });
            sh.set(r, 5, Cell { value: Value::Number(*sales), formula: None });
            sh.set(r, 6, Cell { value: Value::Number(*profit), formula: None });
            sh.set(r, 7, Cell { value: Value::Number(*qty), formula: None });
        }
        self.sheet_idx = 0;
        self.sel = (1, 0);
        self.sel_end = (1, 0);
        self.workspace.has_open_workbook = true;
    }

    /// 调试/视觉验收用：构造完整的现代化透视表场景（多级行、列、数据条、极值高亮、切片器、侧边栏、上下文功能区）。
    pub(crate) fn seed_pivot_demo_workbook(&mut self) {
        self.seed_pivot_demo_data();
        self.open_pivot_create_wizard(None);
        if let Some(mut wiz) = self.pivot_ui.create_wizard.take() {
            wiz.dest_new_sheet = true;
            wiz.selected_preset = Some(0);
            self.create_pivot_from_wizard(wiz);
        }
        if let Some(p) = self.wb.pivots.first_mut() {
            p.spec.rows = vec![AxisField::plain(0), AxisField::plain(1)];
            p.spec.cols = vec![AxisField::plain(2)];
            p.spec.filters = vec![FilterField { col: 3, keep: Vec::new() }];
            p.spec.values = vec![
                ValueField { col: 5, agg: Agg::Sum, label: Some("销售额".into()), show_as: ShowAs::Normal, base: None },
                ValueField { col: 6, agg: Agg::Sum, label: Some("利润".into()), show_as: ShowAs::Normal, base: None },
            ];
            p.ensure_ext_synced();
            p.options.row_ext[0].sort = FieldSortMode::ValueDesc(0);
            p.options.show_data_bars = true;
            p.options.highlight_outliers = true;
            p.options.banded_rows = true;
            p.options.style_theme = PivotStyleTheme::Blue;
            p.options.slicers.push(PivotSlicerSpec {
                id: next_pivot_id(),
                col: 2,
                title: "产品线".into(),
                pos: [760.0, 565.0],
                width: 240.0,
                columns: 3,
                ..Default::default()
            });
            let pid = p.id;
            self.recompute_pivot_by_id(pid, "初始化演示透视表", false);
            if let Some(p2) = self.wb.pivots.first() {
                let (r1, c1, _, _) = p2.rect;
                self.sel = (r1 + 4, c1 + p2.last_meta.row_label_cols);
                self.sel_end = self.sel;
                self.pivot_ui.active_pivot_id = Some(pid);
                self.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::PivotFields);
                self.chrome.ribbon_tab = 103;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    fn new_test_app(ctx: &egui::Context) -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app
    }

    #[test]
    fn pivot_overhaul_wizard_preset_styling_ribbon_and_undo_redo() {
        let _env = TestEnv::new("pivot-wizard-preset-undo");
        let ctx = egui::Context::default();
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();

        // 先做一次普通编辑，确保创建透视表不会清空历史撤销栈
        app.sel = (1, 5);
        app.sel_end = (1, 5);
        app.begin_edit(Some("190000".into()));
        assert!(app.commit_edit(None));
        assert!(app.undo.can_undo(), "普通编辑应进入撤销栈");

        // 通过功能区 InsertPivot 打开智能向导
        app.ribbon_action("InsertPivot", &ctx);
        let wiz = app
            .pivot_ui
            .create_wizard
            .take()
            .expect("InsertPivot 应打开创建数据透视表向导");
        assert!(!wiz.dest_new_sheet);
        assert_eq!(wiz.dest_sheet_idx, 0);
        assert_eq!(wiz.dest_cell_text, "J1");
        assert_eq!(wiz.source_rect, (0, 0, 18, 7));
        assert!(!wiz.presets.is_empty(), "应自动生成智能推荐预设");
        assert_eq!(wiz.profiles[0].kind, FieldKind::Text);
        assert_eq!(wiz.profiles[3].kind, FieldKind::Date);
        assert_eq!(wiz.profiles[5].kind, FieldKind::Numeric);

        // 直接确认，在当前工作表创建报表。
        app.create_pivot_from_wizard(wiz);
        assert_eq!(app.wb.sheets.len(), 1);
        assert_eq!(app.wb.pivots.len(), 1);
        assert_eq!(app.wb.pivots[0].target_sheet, 0);
        assert_eq!(app.wb.pivots[0].anchor, (0, 9));
        assert_eq!(app.chrome.ribbon_tab, 103, "创建后应自动激活「透视表分析」上下文页签");
        assert!(
            app.is_native_pivot_sidebar_open(),
            "右侧字段面板应自动展开"
        );
        assert!(app.active_pivot().is_some());
        assert!(app.ctl_state("PivotFieldList").checked);
        assert!(app.ctl_state("PivotStyleBlue").checked);
        assert!(app.ctl_state("PivotLayoutCompact").checked);

        // 验证透视表右键菜单包含专属命令（含更改数据源）
        let ctx_rows = app.cell_ctx_menu_rows();
        assert!(
            ctx_rows.iter().any(|r| r.label == "刷新透视表")
                && ctx_rows.iter().any(|r| r.label == "更改数据源…")
                && ctx_rows.iter().any(|r| r.label == "查看明细（下钻）"),
            "透视表内右键菜单应前置专属操作"
        );

        // 验证应用了专业样式（非默认 style 0）与自适应列宽
        let p = app.wb.pivots[0].clone();
        let psh = app.wb.sheet(p.target_sheet);
        assert_ne!(psh.style_of(p.rect.0, p.rect.1), 0, "表头应套用透视表主题样式");
        assert!(psh.cols.size(p.rect.1) > 70.0, "应自动调整列宽");

        // 撤销创建透视表：应清除当前工作表中的透视表单元格并保留此前普通编辑的撤销历史
        assert!(app.apply_undo(false), "应支持撤销创建数据透视表");
        assert_eq!(app.wb.sheets.len(), 1);
        assert!(app.wb.pivots.is_empty(), "撤销后透视表列表应恢复为空");
        assert_eq!(app.wb.sheet(0).value(p.rect.0, p.rect.1), Value::Empty, "撤销后透视表单元格应被清除");
        assert!(app.undo.can_undo(), "此前普通编辑的撤销历史不应被清空");

        // 重做创建透视表：应完整恢复透视表模型与输出单元格
        assert!(app.apply_undo(true), "应支持重做创建数据透视表");
        assert_eq!(app.wb.sheets.len(), 1);
        assert_eq!(app.wb.pivots.len(), 1);
        assert_ne!(app.wb.sheet(0).value(p.rect.0, p.rect.1), Value::Empty);

        // 通过设计上下文命令切换为表格形式 + 翡翠绿主题 + 极值高亮，并验证可撤销
        app.ribbon_action("PivotLayoutTabular", &ctx);
        app.ribbon_action("PivotStyleGreen", &ctx);
        app.ribbon_action("PivotToggleOutliers", &ctx);
        assert_eq!(
            app.wb.pivots[0].options.report_layout,
            ReportLayout::Tabular
        );
        assert_eq!(
            app.wb.pivots[0].options.style_theme,
            PivotStyleTheme::Green
        );
        assert!(app.wb.pivots[0].options.highlight_outliers);
        assert!(app.apply_undo(false));
        assert!(!app.wb.pivots[0].options.highlight_outliers);
    }

    #[test]
    fn pivot_overhaul_drilldown_collapse_sort_topn_calc_and_show_as() {
        let _env = TestEnv::new("pivot-drilldown-calc");
        let ctx = egui::Context::default();
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_workbook();
        assert_eq!(app.wb.pivots.len(), 1);
        let pid = app.wb.pivots[0].id;

        // 1) 多级行折叠与展开
        let rows_expanded = app.wb.pivots[0].rect.2 - app.wb.pivots[0].rect.0 + 1;
        let first_collapse = app.wb.pivots[0]
            .last_meta
            .collapse_buttons
            .first()
            .cloned()
            .expect("多级行透视表应生成 [+]/[-] 折叠按钮");
        app.toggle_pivot_collapse(pid, first_collapse.is_row, first_collapse.path.clone());
        let rows_collapsed = app.wb.pivots[0].rect.2 - app.wb.pivots[0].rect.0 + 1;
        assert!(
            rows_collapsed < rows_expanded,
            "折叠分组后透视表行数应减少（{rows_collapsed} < {rows_expanded}）"
        );
        app.ribbon_action("PivotExpandAll", &ctx);
        let rows_after_expand = app.wb.pivots[0].rect.2 - app.wb.pivots[0].rect.0 + 1;
        assert_eq!(rows_after_expand, rows_expanded, "展开全部应恢复所有行");

        // 2) 双击明细下钻（选中总计行数值格 -> 新建带筛选的明细工作表）
        let sheets_before = app.wb.sheets.len();
        let grand_row = app.wb.pivots[0]
            .last_meta
            .row_kinds
            .iter()
            .enumerate()
            .find_map(|(i, k)| (*k == PivotRowKind::GrandTotal).then_some(app.wb.pivots[0].rect.0 + i as u32))
            .expect("应有总计行");
        let val_col = app.wb.pivots[0].rect.1 + app.wb.pivots[0].last_meta.row_label_cols;
        assert!(
            app.try_drill_down_pivot_at(grand_row, val_col),
            "双击总计值格应触发明细下钻"
        );
        assert_eq!(app.wb.sheets.len(), sheets_before + 1, "下钻应新建明细表");
        let drill_sh = app.wb.sheet(app.sheet_idx);
        assert!(drill_sh.name.starts_with("明细"), "下钻工作表名应以明细开头");
        assert!(drill_sh.filter.is_some(), "下钻明细表应自动开启筛选");

        // 切回透视表，验证右键快捷汇总方式（非重复计数 / 中位数）与值显示方式（降序排名）
        let piv_sheet = app.wb.pivots[0].target_sheet;
        app.sheet_idx = piv_sheet;
        app.sel = (app.wb.pivots[0].rect.0 + 4, val_col);
        app.sel_end = app.sel;
        app.pivot_quick_set_agg(Agg::DistinctCount);
        assert_eq!(app.wb.pivots[0].spec.values[0].agg, Agg::DistinctCount);
        app.pivot_quick_set_agg(Agg::Median);
        assert_eq!(app.wb.pivots[0].spec.values[0].agg, Agg::Median);
        app.pivot_quick_set_show_as(ShowAs::RankDesc);
        assert_eq!(app.wb.pivots[0].spec.values[0].show_as, ShowAs::RankDesc);

        // 3) Top N = 2 筛选
        app.wb.pivots[0].options.row_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 2, 0));
        app.recompute_pivot_by_id(pid, "设置 Top 2", true);
        let collapse_after_top2 = app.wb.pivots[0]
            .last_meta
            .collapse_buttons
            .iter()
            .filter(|b| b.is_row)
            .count();
        assert_eq!(collapse_after_top2, 2, "Top 2 后顶层分组数应为 2");
    }

    #[test]
    fn pivot_overhaul_slicer_auto_expand_auto_refresh_and_xlsx_roundtrip() {
        let env = TestEnv::new("pivot_overhaul_roundtrip");
        let ctx = egui::Context::default();
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_workbook();
        let pid = app.wb.pivots[0].id;

        // 1) 记录全部数据的销售额总计
        let sum_all: f64 = (1..=18)
            .filter_map(|r| match app.wb.sheet(0).value(r, 5) {
                Value::Number(v) => Some(v),
                _ => None,
            })
            .sum();

        // 2) 通过切片器 / 报表筛选仅保留「企业版」
        app.wb.pivots[0].spec.filters.push(FilterField {
            col: 2,
            keep: vec!["企业版".into()],
        });
        app.recompute_pivot_by_id(pid, "切片器筛选企业版", true);
        let matched_ent = app.wb.pivots[0].last_meta.matched_row_count;
        assert_eq!(matched_ent, 7, "示例数据中企业版应精确匹配 7 条记录");

        // 清除筛选并开启 auto_refresh + auto_expand_source，向源表末尾追加新行
        app.wb.pivots[0].spec.filters.clear();
        app.wb.pivots[0].options.auto_refresh = true;
        app.wb.pivots[0].options.auto_expand_source = true;
        app.recompute_pivot_by_id(pid, "清除筛选", false);

        {
            let src = app.wb.sheet_mut(0);
            src.set(19, 0, Cell { value: Value::Text("华东".into()), formula: None });
            src.set(19, 1, Cell { value: Value::Text("宁波".into()), formula: None });
            src.set(19, 2, Cell { value: Value::Text("企业版".into()), formula: None });
            src.set(19, 3, Cell { value: Value::Text("2026-06-01".into()), formula: None });
            src.set(19, 4, Cell { value: Value::Text("东海港口".into()), formula: None });
            src.set(19, 5, Cell { value: Value::Number(100000.0), formula: None });
            src.set(19, 6, Cell { value: Value::Number(30000.0), formula: None });
            src.set(19, 7, Cell { value: Value::Number(5.0), formula: None });
        }
        // 自动刷新巡检应自动扩展源区域到第 19 行并重算
        app.tick_pivot_auto_refresh();
        assert_eq!(app.wb.pivots[0].spec.source.2, 19, "应自动扩展源区域包含新增第 19 行");
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 19);
        let _ = sum_all;

        // 3) 保存为 .xlsx 并重新加载，验证透视表以活体模型恢复且可继续刷新
        let out_path = env.path("pivot_overhaul_roundtrip.xlsx");
        sheetcore::xlsx::save(&out_path, &app.wb).expect("保存含现代化透视表的 xlsx 应成功");
        let loaded = sheetcore::xlsx::load(&out_path).expect("重新加载 xlsx 应成功");
        assert_eq!(loaded.pivots.len(), 1, "重新加载后应恢复 1 个活体 PivotTableModel");
        assert_eq!(loaded.pivots[0].source_sheet, "销售明细");
        assert_eq!(loaded.pivots[0].spec.rows.len(), 2);
        assert_eq!(loaded.pivots[0].spec.values.len(), 2);
        assert!(!loaded.pivots[0].modified, "刚加载未修改的透视表 modified 应为 false");
    }

    #[test]
    fn imported_excel_pivot_renders_dynamic_style_and_aligned_filter_buttons() {
        use sheetcore::pivot_engine::{PivotFilterTarget, PivotRowKind};
        use sheetcore::style::BorderSide;

        let _env = TestEnv::new("imported_excel_pivot_dynamic_render");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);

        // 构造一个与真实 Excel/WPS 一致的「无单元格内联样式」导入透视表：
        // A2:B3 页筛选，Row 4 空行，A5:C6 两行表头（C5 为空单元格），A7:C7 数据，A8:C8 总计，样式 PivotStyleLight16
        let sh = app.wb.sheet_mut(0);
        sh.name = "纯翻单查询表".into();
        for (r, c, txt) in [
            (1, 0, "日期"),
            (1, 1, "(多项)"),
            (2, 0, "设计师"),
            (2, 1, "(全部)"),
            (4, 0, "计数项:下单情况"),
            (4, 1, "下单情况"),
            (5, 0, "关联编号"),
            (5, 1, "翻单"),
            (5, 2, "总计"),
            (6, 0, "YF16412"),
            (7, 0, "总计"),
        ] {
            sh.set(r, c, Cell { value: Value::Text(txt.into()), formula: None });
            assert_eq!(sh.style_of(r, c), 0, "导入原表单元格本身无内联样式");
        }
        for (r, c, n) in [(6, 1, 47.0), (6, 2, 47.0), (7, 1, 47.0), (7, 2, 47.0)] {
            sh.set(r, c, Cell { value: Value::Number(n), formula: None });
        }

        let mut model = PivotTableModel::new(
            "数据透视表1".into(),
            "源数据".into(),
            None,
            0,
            (1, 0),
            PivotSpec2 {
                source: (0, 0, 1, 1),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: PivotLayout::default(),
            },
        );
        model.rect = (1, 0, 7, 2);
        model.modified = false;
        model.options.style_name = Some("PivotStyleLight16".into());
        model.options.style_theme = PivotStyleTheme::Blue;
        model.options.banded_rows = false;
        model.options.banded_cols = false;
        model.options.show_row_headers = true;
        model.options.show_col_headers = true;
        model.options.show_last_column = true;
        let theme_pal = [
            [0x00, 0x00, 0x00],
            [0xFF, 0xFF, 0xFF],
            [0x1F, 0x49, 0x7D],
            [0xEE, 0xEC, 0xE1],
            [0x4F, 0x81, 0xBD],
            [0xC0, 0x50, 0x4D],
            [0x9B, 0xBB, 0x59],
            [0x80, 0x64, 0xA2],
            [0x4B, 0xAC, 0xC6],
            [0xF7, 0x96, 0x46],
            [0x00, 0x00, 0xFF],
            [0x80, 0x00, 0x80],
        ];
        model.last_meta.anchor = (1, 0);
        model.last_meta.rect = (1, 0, 7, 2);
        model.last_meta.body_cols = 3;
        model.last_meta.page_filter_rows = 3;
        model.last_meta.page_filter_offsets = vec![(0, 0, 1), (1, 0, 1)];
        model.last_meta.header_rows = 2;
        model.last_meta.row_label_cols = 1;
        model.last_meta.theme_accent_palette = Some(theme_pal);
        model.last_meta.row_kinds = vec![
            PivotRowKind::PageFilter,
            PivotRowKind::PageFilter,
            PivotRowKind::Blank,
            PivotRowKind::Header,
            PivotRowKind::Header,
            PivotRowKind::Detail,
            PivotRowKind::GrandTotal,
        ];
        model.last_meta.filter_buttons = vec![
            sheetcore::pivot_engine::PivotFilterButton {
                row: 1,
                col: 1,
                target: PivotFilterTarget::PageFilter(0),
                active: true,
                label: "日期".into(),
            },
            sheetcore::pivot_engine::PivotFilterButton {
                row: 2,
                col: 1,
                target: PivotFilterTarget::PageFilter(1),
                active: false,
                label: "设计师".into(),
            },
            sheetcore::pivot_engine::PivotFilterButton {
                row: 4,
                col: 1,
                target: PivotFilterTarget::ColField(0),
                active: true,
                label: "下单情况".into(),
            },
            sheetcore::pivot_engine::PivotFilterButton {
                row: 5,
                col: 0,
                target: PivotFilterTarget::RowField(0),
                active: true,
                label: "关联编号".into(),
            },
        ];
        app.wb.pivots.push(model);

        let run_frame = |app: &mut SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };

        run_frame(&mut app);
        let expected_fill_rgb = sheetcore::style_theme::tint_rgb([0x4F, 0x81, 0xBD], 0.8);
        let expected_fill = Color32::from_rgb(
            expected_fill_rgb[0],
            expected_fill_rgb[1],
            expected_fill_rgb[2],
        );
        let expected_border_rgb = sheetcore::style_theme::tint_rgb([0x4F, 0x81, 0xBD], 0.4);

        // 1. 页筛选 A2:B3、表头 A5:C6（含空单元格 C5）、总计 A8:C8 必须在 GPU 保留缓存中带淡蓝底色
        for (r, c) in [
            (1, 0),
            (1, 1),
            (2, 0),
            (2, 1),
            (4, 0),
            (4, 1),
            (4, 2),
            (5, 0),
            (5, 1),
            (5, 2),
            (7, 0),
            (7, 1),
            (7, 2),
        ] {
            let cell = app
                .caches.cf_inputs
                .grid
                .cells
                .get(&(r, c))
                .unwrap_or_else(|| panic!("单元格 ({r},{c}) 应在保留缓存中"));
            assert_eq!(cell.bg_fill, Some(expected_fill), "单元格 ({r},{c}) 应有 PivotStyleLight16 底色");
        }
        // 2. C2/C3、空行 Row 4、明细行 Row 7 必须保持无底色
        for (r, c) in [(1, 2), (2, 2), (3, 0), (3, 1), (3, 2), (6, 0), (6, 1), (6, 2)] {
            let cell = app.caches.cf_inputs.grid.cells.get(&(r, c)).unwrap();
            assert_eq!(cell.bg_fill, None, "单元格 ({r},{c}) 不应被错误着色");
        }
        // 3. 关键分隔边框：A3/B3 底边、A6/B6/C6 底边、A8/B8/C8 顶边
        for (r, c) in [(2, 0), (2, 1), (5, 0), (5, 1), (5, 2)] {
            let b = app.caches.cf_inputs.grid.cells.get(&(r, c)).unwrap().borders[BorderSide::Bottom.idx()];
            assert_eq!((b.style, b.color), (1, expected_border_rgb), "({r},{c}) 应有底边框");
        }
        for (r, c) in [(7, 0), (7, 1), (7, 2)] {
            let b = app.caches.cf_inputs.grid.cells.get(&(r, c)).unwrap().borders[BorderSide::Top.idx()];
            assert_eq!((b.style, b.color), (1, expected_border_rgb), "({r},{c}) 应有顶边框");
        }

        // 4. 修改透视表样式后必须立即使视口缓存键失效并刷新底色
        let key_before = app.caches.cf_inputs.grid.viewport.key.clone().unwrap();
        app.wb.pivots[0].options.style_name = Some("PivotStyleMedium7".into());
        run_frame(&mut app);
        let key_after = app.caches.cf_inputs.grid.viewport.key.clone().unwrap();
        assert!(key_before != key_after, "切换透视表样式名必须触发视口缓存失效");
        let med_fill = app.caches.cf_inputs.grid.cells.get(&(4, 0)).unwrap().bg_fill;
        assert_ne!(med_fill, Some(expected_fill), "切换为 Medium7 后表头底色应立即更新");
        assert!(med_fill.is_some());

        // 5. 单元格显式底色优先级高于透视表动态样式
        let yellow_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([255, 255, 0]),
            ..Default::default()
        });
        app.wb.sheet_mut(0).set_style(4, 0, yellow_sid);
        run_frame(&mut app);
        assert_eq!(
            app.caches.cf_inputs.grid.cells.get(&(4, 0)).unwrap().bg_fill,
            Some(Color32::from_rgb(255, 255, 0)),
            "用户显式单元格底色不应被透视表样式覆盖"
        );
    }

    #[test]
    fn pivot_sidebar_resizes_narrower_without_drifting_or_snapping_back() {
        let _env = TestEnv::new("pivot_sidebar_resize_no_snapback");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_workbook();
        // 加入超长字段名，确保长文本被截断而非撑开侧边栏
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text(
                    "这是一个非常非常非常非常长的中文业务字段名称用于测试窄侧边栏".into(),
                ),
                formula: None,
            },
        );
        app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::PivotFields);
        app.pivot_ui.sidebar_pinned = true;

        let panel_id = egui::Id::new("pivot_field_sidebar");
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));

        let run_step = |app: &mut SheetApp, ppp: f32, events: Vec<egui::Event>| -> f32 {
            ctx.set_pixels_per_point(ppp);
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.draw_pivot_sidebar(ctx);
                egui::CentralPanel::default().show(ctx, |_| {});
            });
            egui::panel::PanelState::load(&ctx, panel_id)
                .map(|s| s.rect.width())
                .expect("pivot_field_sidebar PanelState 应存在")
        };

        // 1. 默认打开运行 15 帧：不得自行向左漂移变宽到 460/520
        let w_init = run_step(&mut app, 1.0, vec![]);
        let mut w_stable = w_init;
        for _ in 0..15 {
            w_stable = run_step(&mut app, 1.0, vec![]);
        }
        assert!(
            (w_stable - w_init).abs() <= 1.0,
            "默认打开后侧边栏不应自行漂移变宽：init={w_init:.1}, after15={w_stable:.1}"
        );

        // 2. 模拟用户按住侧边栏左边缘向右拖拽 +66px 缩小宽度（如 326 -> ~260）
        let edge_x = screen.right() - w_stable;
        let drag_y = 320.0;
        let target_edge_x = edge_x + 66.0;
        let _ = run_step(
            &mut app,
            1.0,
            vec![egui::Event::PointerMoved(egui::pos2(edge_x, drag_y))],
        );
        let _ = run_step(
            &mut app,
            1.0,
            vec![egui::Event::PointerButton {
                pos: egui::pos2(edge_x, drag_y),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        for step in 1..=6 {
            let x = edge_x + (target_edge_x - edge_x) * (step as f32 / 6.0);
            let _ = run_step(
                &mut app,
                1.0,
                vec![egui::Event::PointerMoved(egui::pos2(x, drag_y))],
            );
        }
        let w_after_drag = run_step(
            &mut app,
            1.0,
            vec![egui::Event::PointerButton {
                pos: egui::pos2(target_edge_x, drag_y),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(
            w_after_drag < w_stable - 40.0,
            "向右拖动左边界应明显缩小侧边栏：before={w_stable:.1}, after_drag={w_after_drag:.1}"
        );

        // 3. 松手后连续跑 30 帧（含搜索框输入非空文本触发清除按钮 + 开启延迟布局更新），宽度必须牢牢稳住不得自动左滑回弹
        let mut w_hold = w_after_drag;
        for i in 0..30 {
            if i == 10 {
                app.pivot_ui.field_search = "销售额".into();
            } else if i == 20 {
                app.wb.pivots[0].options.defer_layout_update = true;
            }
            w_hold = run_step(&mut app, 1.0, vec![]);
        }
        assert!(
            (w_hold - w_after_drag).abs() <= 1.0,
            "松手后侧边栏不得自动向左回弹：after_drag={w_after_drag:.1}, after30={w_hold:.1}"
        );

        // 4. 拖到最窄（280px 下限）后松手继续运行 15 帧，不得回弹
        let drag_to = |app: &mut SheetApp, ppp: f32, cur_w: f32, target_w: f32| -> f32 {
            let start_x = screen.right() - cur_w;
            let end_x = screen.right() - target_w;
            let _ = run_step(app, ppp, vec![egui::Event::PointerMoved(egui::pos2(start_x, drag_y))]);
            let _ = run_step(
                app,
                ppp,
                vec![egui::Event::PointerButton {
                    pos: egui::pos2(start_x, drag_y),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            for step in 1..=6 {
                let x = start_x + (end_x - start_x) * (step as f32 / 6.0);
                let _ = run_step(app, ppp, vec![egui::Event::PointerMoved(egui::pos2(x, drag_y))]);
            }
            run_step(
                app,
                ppp,
                vec![egui::Event::PointerButton {
                    pos: egui::pos2(end_x, drag_y),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            )
        };

        let w_min = drag_to(&mut app, 1.0, w_hold, 230.0);
        assert!(
            (w_min - 280.0).abs() <= 2.0,
            "向右拖过下限时应收敛在 280px 附近：w_min={w_min:.1}"
        );
        let mut w_min_hold = w_min;
        for _ in 0..15 {
            w_min_hold = run_step(&mut app, 1.0, vec![]);
        }
        assert!(
            (w_min_hold - w_min).abs() <= 1.0,
            "最窄宽度下松手后不得自动变宽：w_min={w_min:.1}, after15={w_min_hold:.1}"
        );

        // 5. 再向左拉宽到 440px，松手后应稳定在 440px 附近，再缩回 285px 也应稳定
        let w_wide = drag_to(&mut app, 1.0, w_min_hold, 440.0);
        assert!(
            (w_wide - 440.0).abs() <= 4.0,
            "向左拉宽到 440px 应生效：w_wide={w_wide:.1}"
        );
        let mut w_wide_hold = w_wide;
        for _ in 0..10 {
            w_wide_hold = run_step(&mut app, 1.0, vec![]);
        }
        assert!(
            (w_wide_hold - w_wide).abs() <= 1.0,
            "拉宽后松手应稳定：w_wide={w_wide:.1}, after10={w_wide_hold:.1}"
        );

        let w_mid = drag_to(&mut app, 1.0, w_wide_hold, 285.0);
        assert!(
            (w_mid - 285.0).abs() <= 4.0,
            "再次向右缩小到 285px 应生效：w_mid={w_mid:.1}"
        );
        let mut w_mid_hold = w_mid;
        for _ in 0..15 {
            w_mid_hold = run_step(&mut app, 1.0, vec![]);
        }
        assert!(
            (w_mid_hold - w_mid).abs() <= 1.0,
            "再次缩小后松手不得回弹：w_mid={w_mid:.1}, after15={w_mid_hold:.1}"
        );

        // 6. 高 DPI 缩放（125% / 150%）下连续运行 20 帧也不得因亚像素取整累积漂移
        for ppp in [1.25_f32, 1.5_f32] {
            let w0 = run_step(&mut app, ppp, vec![]);
            let mut wn = w0;
            for _ in 0..20 {
                wn = run_step(&mut app, ppp, vec![]);
            }
            assert!(
                (wn - w0).abs() <= 1.0,
                "DPI {ppp}x 下侧边栏不应累积漂移：w0={w0:.2}, after20={wn:.2}"
            );
        }
    }

    #[test]
    fn pivot_grid_filter_popup_shows_formatted_dates_and_scrolls_across_full_width() {
        let _env = TestEnv::new("pivot_filter_date_and_scroll");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);

        // 构造带 yyyy/mm 日期格式（60 个不同日期序列号）的源表与透视表
        let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy/mm".into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.name = "源数据".into();
            sh.set(0, 0, Cell { value: Value::Text("日期".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("编号".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("金额".into()), formula: None });
            for i in 0..60u32 {
                let r = i + 1;
                sh.set(r, 0, Cell { value: Value::Number(44409.0 + f64::from(i)), formula: None });
                sh.set_style(r, 0, date_sid);
                sh.set(r, 1, Cell { value: Value::Text(format!("ID-{i:03}").into()), formula: None });
                sh.set(r, 2, Cell { value: Value::Number(10.0), formula: None });
            }
        }
        app.wb.sheets.push(sheetcore::model::Sheet::new("透视"));
        app.sheet_idx = 1;
        app.load_sheet_view(1);
        let spec = PivotSpec2 {
            source: (0, 0, 60, 2),
            rows: vec![AxisField::plain(1)],
            cols: vec![],
            values: vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![FilterField {
                col: 0,
                keep: vec![],
            }],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "日期透视".into(),
            "源数据".into(),
            Some(app.wb.sheets[0].identity),
            1,
            (1, 0),
            spec,
        );
        let pid = model.id;
        let computed = sheetcore::formula::with_date_system(app.wb.date_system, || {
            compute_table_with_styles(&app.wb.sheets[0], &app.wb.styles, &model)
        });
        model.rect = write_table_styled(&mut app.wb.sheets[1], &mut app.wb.styles, (1, 0), &computed, &model);
        model.last_meta = computed.meta;
        app.wb.pivots.push(model);

        // 1. 打开「日期」页筛选下拉框：展示标签必须为 2021/8/1、2021/8/2… 而非 44409
        app.open_pivot_grid_filter(pid, PivotFilterTarget::PageFilter(0), egui::pos2(120.0, 90.0));
        let st = app.pivot_ui.grid_filter.as_ref().expect("应打开筛选下拉框").active_field();
        assert_eq!(st.items.len(), 60);
        assert_eq!(st.items[0].key, sheetcore::pivot::typed_member_key(&Value::Number(44409.), &GroupBy::None, true));
        assert_eq!(st.items[0].label, "2021/8/1");
        assert_eq!(st.items[31].key, sheetcore::pivot::typed_member_key(&Value::Number(44440.), &GroupBy::None, true));
        assert_eq!(st.items[31].label, "2021/9/1");

        // 2. 在下拉框右侧空白区域滚动滚轮：列表必须真正向下滚动，且底层工作表网格不能被误滚
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let run_frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.draw_grid_pane(ui, ctx, false);
                });
                app.draw_pivot_grid_filter_popup(ctx);
            });
        };
        for _ in 0..3 {
            run_frame(&mut app, vec![]);
        }
        let area_rect = ctx
            .memory(|m| m.area_rect(egui::Id::new("pivot_grid_filter_popup")))
            .expect("筛选弹窗 area_rect 应存在");
        // 指针故意放在弹窗右侧 78% 处（此前因 auto_shrink 导致死区无法滚动的位置）
        let right_half_pos = Pos2::new(
            area_rect.left() + area_rect.width() * 0.78,
            area_rect.top() + area_rect.height() * 0.55,
        );
        run_frame(&mut app, vec![egui::Event::PointerMoved(right_half_pos)]);
        for _ in 0..5 {
            run_frame(
                &mut app,
                vec![
                    egui::Event::PointerMoved(right_half_pos),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: Vec2::new(0.0, -120.0),
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        for _ in 0..6 {
            run_frame(&mut app, vec![]);
        }
        let scroll_y_after = app
            .pivot_ui
            .grid_filter
            .as_ref()
            .expect("滚轮滚动不应关闭筛选弹窗").active_field()
            .last_scroll_y;
        assert!(
            scroll_y_after > 80.0,
            "在筛选下拉框右侧悬停滚动滚轮必须真正向下滚动列表：scroll_y_after={scroll_y_after:.1}"
        );
        assert!(
            app.doc.view.scroll.y.abs() <= 0.1,
            "在透视表筛选下拉框内滚动滚轮不应滚动背后主网格：grid scroll.y={}",
            app.doc.view.scroll.y
        );

        // 3. 仅保留 2021/9/1（序列号 44440）并应用筛选，验证 B2 页筛选格展示 2021/9/1 而非 44440
        app.wb.pivots[0].spec.filters[0].keep = vec!["44440".into()];
        app.recompute_pivot_by_id(pid, "测试日期单选筛选", false);
        assert_eq!(
            app.wb.sheets[1].value(1, 1).display(),
            "2021/9/1",
            "页筛选单选日期时单元格应显示 2021/9/1 而非序列号 44440"
        );
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 1);
    }

    #[test]
    fn pivot_wizard_existing_sheet_and_avoids_existing_pivots() {
        let _env = TestEnv::new("pivot-current-sheet-collision-free");
        let ctx = egui::Context::default();
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();

        // 光标在源数据内，直接确认后报表位于同一张工作表的 J1。
        app.sel = (2, 1);
        app.sel_end = (2, 1);
        app.ribbon_action("InsertPivot", &ctx);
        let wiz1 = app.pivot_ui.create_wizard.take().expect("应打开向导");
        assert!(!wiz1.dest_new_sheet);
        assert_eq!(wiz1.dest_sheet_idx, 0);
        assert_eq!(wiz1.dest_cell_text, "J1");
        app.create_pivot_from_wizard(wiz1);
        assert_eq!(app.wb.sheets.len(), 1);
        assert_eq!(app.wb.pivots.len(), 1);
        let first_rect = app.wb.pivots[0].rect;

        // 2) 光标留在第 1 个透视表内部，未框选数据再次点击 InsertPivot -> 自动跳过透视表找到原数据表，并避开既有透视表放置第 2 个
        app.ribbon_action("InsertPivot", &ctx);
        let wiz2 = app.pivot_ui.create_wizard.take().expect("应再次打开向导");
        assert_eq!(wiz2.source_rect, (0, 0, 18, 7));
        let (_, anc2) = parse_pivot_dest_cell(&app.wb, 0, &wiz2.dest_cell_text).unwrap();
        assert!(
            anc2.1 > first_rect.3,
            "第二个透视表默认位置应自动避开第一个透视表：{anc2:?} vs {first_rect:?}"
        );
        app.create_pivot_from_wizard(wiz2);
        assert_eq!(app.wb.sheets.len(), 1);
        assert_eq!(app.wb.pivots.len(), 2);
        assert!(!rect_overlaps(app.wb.pivots[0].rect, app.wb.pivots[1].rect));

        // 手动选择「新工作表」时，在新页 A3 创建报表。
        app.open_pivot_create_wizard(None);
        let mut wiz3 = app.pivot_ui.create_wizard.take().unwrap();
        wiz3.dest_new_sheet = true;
        app.create_pivot_from_wizard(wiz3);
        assert_eq!(app.wb.sheets.len(), 2);
        assert_eq!(app.wb.pivots.len(), 3);
        assert_eq!(app.wb.pivots[2].target_sheet, 1);
        assert_eq!(app.wb.pivots[2].anchor, (2, 0));
    }

    #[test]
    fn pivot_wizard_works_without_selecting_data_across_layouts_and_sheets() {
        let env = TestEnv::new("pivot-no-selection-ux");
        let ctx = egui::Context::default();

        // 场景 A：光标停在源表外的空白单元格 K5，直接确认后报表位于 K5。
        {
            let mut app = new_test_app(&ctx);
            app.seed_pivot_demo_data();
            app.sel = (4, 10); // K5
            app.sel_end = (4, 10);
            app.ribbon_action("InsertPivot", &ctx);
            let wiz = app.pivot_ui.create_wizard.take().expect("空单元格也应能打开向导");
            assert!(wiz.has_source);
            assert_eq!(wiz.source_rect, (0, 0, 18, 7));
            assert_eq!(wiz.dest_cell_text, "K5");
            app.create_pivot_from_wizard(wiz);
            assert_eq!(app.wb.sheets.len(), 1);
            assert_eq!(app.wb.pivots.len(), 1);
            assert_eq!(app.wb.pivots[0].anchor, (4, 10));
        }

        // 场景 B：首行有报表标题 + 第 2 行为空行 + 第 3 行起才是数据表，光标默认在 A1（打开文件默认态）
        {
            let mut app = new_test_app(&ctx);
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("2026年财务汇总".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("部门".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Text("金额".into()), formula: None });
            sh.set(3, 0, Cell { value: Value::Text("研发".into()), formula: None });
            sh.set(3, 1, Cell { value: Value::Number(1200.0), formula: None });
            sh.set(4, 0, Cell { value: Value::Text("销售".into()), formula: None });
            sh.set(4, 1, Cell { value: Value::Number(2400.0), formula: None });
            app.sel = (0, 0);
            app.sel_end = (0, 0);
            app.ribbon_action("InsertPivot", &ctx);
            let wiz = app.pivot_ui.create_wizard.take().expect("标题行光标也应打开向导");
            assert!(wiz.has_source);
            assert_eq!(wiz.source_rect, (2, 0, 4, 1));
            assert_eq!(wiz.dest_cell_text, "D3");
            app.create_pivot_from_wizard(wiz);
            assert_eq!(app.wb.sheets.len(), 1);
            assert_eq!(app.wb.pivots.len(), 1);
            assert_eq!(app.wb.pivots[0].anchor, (2, 3));
        }

        // 场景 C：当前在空白 Sheet2（B2），数据在 Sheet1 -> 未框选直接点插入，自动识别 Sheet1 数据并在当前 Sheet2 的 B2 创建
        {
            let mut app = new_test_app(&ctx);
            app.seed_pivot_demo_data();
            app.wb.sheets.push(Sheet::new("汇总页"));
            app.sheet_idx = 1;
            app.sel = (1, 1); // B2
            app.sel_end = (1, 1);
            app.ribbon_action("InsertPivot", &ctx);
            let wiz = app.pivot_ui.create_wizard.take().expect("空白页应自动探测其他表数据源");
            assert!(wiz.has_source);
            assert_eq!(wiz.source_sheet_idx, 0);
            assert_eq!(wiz.source_rect, (0, 0, 18, 7));
            assert_eq!(wiz.dest_sheet_idx, 1);
            assert_eq!(wiz.dest_cell_text, "B2");
            app.create_pivot_from_wizard(wiz);
            assert_eq!(app.wb.sheets.len(), 2, "不应新建第 3 个工作表");
            assert_eq!(app.wb.pivots.len(), 1);
            assert_eq!(app.wb.pivots[0].target_sheet, 1);
            assert_eq!(app.wb.pivots[0].anchor, (1, 1));
            assert_eq!(app.wb.pivots[0].source_sheet, "销售明细");

            let out = env.path("cross_sheet_current_pivot.xlsx");
            sheetcore::xlsx::save(&out, &app.wb).expect("跨表透视表保存应成功");
            let loaded = sheetcore::xlsx::load(&out).expect("跨表透视表重开应成功");
            assert_eq!(loaded.pivots.len(), 1);
            assert_eq!(loaded.pivots[0].target_sheet, 1);
        }

        // 场景 D：仅录入 1 行表头、尚未填数据行，光标在 A1 -> 自动预留 1 行数据并立即在当前表创建空白透视表
        {
            let mut app = new_test_app(&ctx);
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("科目".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("借方".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("贷方".into()), formula: None });
            app.sel = (0, 0);
            app.sel_end = (0, 0);
            app.ribbon_action("InsertPivot", &ctx);
            let wiz = app.pivot_ui.create_wizard.take().expect("仅表头行也应打开向导");
            assert!(wiz.has_source);
            assert_eq!(wiz.source_rect, (0, 0, 1, 2));
            assert!(!wiz.auto_expand);
            assert!(wiz.selected_preset.is_none());
            assert_eq!(wiz.dest_cell_text, "E1");
            app.create_pivot_from_wizard(wiz);
            assert_eq!(app.wb.sheets.len(), 1);
            assert_eq!(app.wb.pivots.len(), 1);
            assert_eq!(app.wb.pivots[0].anchor, (0, 4));
        }

        // 场景 E：完全空白的工作簿，啥都没选也必须能打开向导；空数据源提交报错但不丢弃，输入区域后自动避让并成功创建
        {
            let mut app = new_test_app(&ctx);
            app.sel = (0, 0);
            app.sel_end = (0, 0);
            app.ribbon_action("InsertPivot", &ctx);
            let mut wiz = app.pivot_ui.create_wizard.take().expect("完全空白表也应打开向导");
            assert!(!wiz.has_source);
            assert!(wiz.source_text.is_empty());
            assert_eq!(wiz.dest_cell_text, "A1");
            assert!(
                app.try_create_pivot_from_plan(&wiz, None).is_err(),
                "未填数据源时应返回清晰提示"
            );

            // 在向导中手填数据区域 A1:C5 -> 自动同步并把起始位置从 A1 移到 E1 避免重叠，随即成功创建
            wiz.source_text = "A1:C5".into();
            app.sync_pivot_wizard_source(&mut wiz, true);
            assert!(wiz.has_source);
            assert_eq!(wiz.source_rect, (0, 0, 4, 2));
            assert_eq!(wiz.dest_cell_text, "E1");
            let reason = app.try_create_pivot_from_plan(&wiz, None).unwrap_err();
            assert!(reason.contains("A1"));
            for (c, name) in ["日期", "部门", "金额"].iter().enumerate() {
                app.wb.sheet_mut(0).set(0, c as u32, Cell { value: Value::Text((*name).into()), formula: None });
            }
            app.try_create_pivot_from_plan(&wiz, None).expect("输入区域后应创建成功");
            assert_eq!(app.wb.sheets.len(), 1);
            assert_eq!(app.wb.pivots.len(), 1);
            assert_eq!(app.wb.pivots[0].anchor, (0, 4));
        }
    }

    #[test]
    fn pivot_source_parser_supports_sheet_prefix_and_whole_columns() {
        let _env = TestEnv::new("pivot-source-parser");
        let ctx = egui::Context::default();
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();
        app.wb.sheets.push(Sheet::new("销售 明细'26"));
        {
            let s1 = app.wb.sheet_mut(1);
            s1.set(0, 0, Cell { value: Value::Text("项".into()), formula: None });
            s1.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
            s1.set(5, 2, Cell { value: Value::Number(99.0), formula: None });
        }

        assert_eq!(
            parse_pivot_source_text(&app.wb, 0, "A1:H19").unwrap(),
            (0, (0, 0, 18, 7))
        );
        assert_eq!(
            parse_pivot_source_text(&app.wb, 1, "销售明细!$A$1:$H$19").unwrap(),
            (0, (0, 0, 18, 7))
        );
        assert_eq!(
            parse_pivot_source_text(&app.wb, 0, "'销售 明细''26'!A:C").unwrap(),
            (1, (0, 0, 5, 2))
        );
        assert_eq!(
            parse_pivot_source_text(&app.wb, 0, "A:H").unwrap(),
            (0, (0, 0, 18, 7))
        );
        // 整列选中（A1:D1048576）应归一化到已用最大行，避免写出百万空记录
        app.sheet_idx = 0;
        app.sel = (0, 0);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 3);
        app.open_pivot_create_wizard(None);
        let wiz = app.pivot_ui.create_wizard.take().unwrap();
        assert_eq!(wiz.source_rect, (0, 0, 18, 3));
    }

    #[test]
    fn pivot_wizard_ui_blank_sheet_and_non_modal_pick_mode() {
        let _env = TestEnv::new("pivot-wizard-ui-pick");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();
        app.wb.sheets.push(Sheet::new("汇总页"));
        app.sheet_idx = 1;
        app.sel = (2, 2);
        app.sel_end = (2, 2);
        app.open_pivot_create_wizard(None);

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let run_wizard = |app: &mut SheetApp, time: f64, events: Vec<egui::Event>| -> bool {
            let mut blocking = false;
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                crate::ui_kit::reset_dialog_blocking(ctx);
                app.draw_pivot_create_wizard(ctx);
                blocking = crate::ui_kit::is_dialog_blocking(ctx);
            });
            blocking
        };

        // 常规向导模式：模态阻塞背景点击
        assert!(run_wizard(&mut app, 1.0, vec![]), "常规向导打开时应阻塞底层网格");

        // 切换到拾取模式：应放行背景点击，切工作表不提前结束，松开鼠标自动回填区域
        {
            let wiz = app.pivot_ui.create_wizard.as_mut().unwrap();
            wiz.pick_target = Some(PivotWizardPickTarget::Source);
            wiz.pick_time = 1.0;
            wiz.pick_last_sheet = 1;
            wiz.pick_last_sel = (2, 2);
            wiz.pick_last_sel_end = (2, 2);
        }
        assert!(!run_wizard(&mut app, 1.1, vec![]), "拾取模式下应放行底层网格交互");

        // 模拟用户切换到 Sheet 0（数据表）
        app.sheet_idx = 0;
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        let _ = run_wizard(&mut app, 1.2, vec![]);
        assert!(
            app.pivot_ui
                .create_wizard
                .as_ref()
                .unwrap()
                .pick_target
                .is_some(),
            "切换工作表标签不应提前结束拾取"
        );

        // 模拟在 Sheet 0 拖选 A1:F10 并松开鼠标
        app.interaction.grid_press = Some((0, 0));
        app.sel = (0, 0);
        app.sel_end = (9, 5);
        let release = egui::Event::PointerButton {
            pos: Pos2::new(200.0, 400.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = run_wizard(&mut app, 1.3, vec![release]);
        let wiz = app.pivot_ui.create_wizard.as_ref().expect("拾取后向导应保持打开");
        assert!(wiz.pick_target.is_none(), "松手后应退出拾取并回到向导");
        assert_eq!(wiz.source_sheet_idx, 0);
        assert_eq!(wiz.source_rect, (0, 0, 9, 5));
        assert_eq!(wiz.source_text, "A1:F10");
        assert_eq!(app.sheet_idx, 1, "拾取跨表数据源后应自动切回目标当前工作表");
    }

    #[test]
    fn pivot_change_source_supports_ribbon_context_menu_shrink_cross_sheet_prune_and_undo() {
        let env = TestEnv::new("pivot-change-source-full");
        let ctx = egui::Context::default();
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();

        // 在当前工作表创建透视表（位于 J1，源为 销售明细!A1:H19，启用新增行扩展）
        app.ribbon_action("InsertPivot", &ctx);
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.selected_preset = Some(0);
        wiz.auto_expand = true;
        wiz.dest_new_sheet = false;
        app.create_pivot_from_wizard(wiz);
        assert_eq!(app.wb.pivots.len(), 1);
        let pid = app.wb.pivots[0].id;
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 18, 7));
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 18);

        // 1) 上方功能区「更改数据源…」与右键菜单「更改数据源…」均可打开专属改源弹窗
        app.ribbon_action("PivotChangeSource", &ctx);
        let dlg = app
            .pivot_ui
            .change_source
            .take()
            .expect("功能区 PivotChangeSource 应打开更改数据源弹窗");
        assert_eq!(dlg.pivot_id, pid);
        assert_eq!(dlg.source_sheet_idx, 0);
        assert_eq!(dlg.source_text, "A1:H19");

        let rows = app.cell_ctx_menu_rows();
        assert!(
            rows.iter()
                .any(|r| r.label == "更改数据源…" && r.act == Some(crate::CtxAct::PivotChangeSource)),
            "右键菜单必须包含「更改数据源…」"
        );
        app.ctx_menu_run(crate::CtxAct::PivotChangeSource, 0, &ctx);
        assert!(
            app.pivot_ui.change_source.take().is_some(),
            "右键「更改数据源…」应打开更改数据源弹窗"
        );

        // 2) 缩小行范围（A1:H19 -> A1:H7）：即便原本开启 auto_expand_source，也不得被自动扩回 A1:H19
        app.apply_pivot_source_change(pid, 0, "A1:H7", true)
            .expect("缩小行范围应成功");
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 6, 7));
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 6);
        assert!(
            !app.wb.pivots[0].options.auto_expand_source,
            "下方存在连续数据时应自动关闭新增行扩展以锁定用户所选范围"
        );
        // 撤销 / 重做更改数据源（单步即可完整还原旧数据源与计算结果）
        assert!(app.apply_undo(false), "应支持撤销更改数据源");
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 18, 7));
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 18);
        assert!(app.apply_undo(true), "应支持重做更改数据源");
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 6, 7));
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 6);

        // 再次手动刷新仍必须保持 A1:H7，不得被自动扩展回 A1:H19
        app.refresh_pivots_modern(false);
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 6, 7));
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 6);

        // 3) 跨工作表更改数据源，且列顺序互换 -> 按表头名自动重映射行/值字段并刷新字段缓存
        let orig_row_col = app.wb.pivots[0].spec.rows[0].col;
        let orig_row_name = app.wb.display_cell(0, 0, orig_row_col);
        let mut sh2 = Sheet::new("2月销售");
        sh2.set(0, 0, Cell { value: Value::Text("销售额".into()), formula: None });
        sh2.set(0, 1, Cell { value: Value::Text(orig_row_name.as_str().into()), formula: None });
        sh2.set(0, 2, Cell { value: Value::Text("备注".into()), formula: None });
        sh2.set(1, 0, Cell { value: Value::Number(1000.0), formula: None });
        sh2.set(1, 1, Cell { value: Value::Text("企业版".into()), formula: None });
        sh2.set(1, 2, Cell { value: Value::Text("A".into()), formula: None });
        sh2.set(2, 0, Cell { value: Value::Number(2500.0), formula: None });
        sh2.set(2, 1, Cell { value: Value::Text("云服务".into()), formula: None });
        sh2.set(2, 2, Cell { value: Value::Text("B".into()), formula: None });
        sh2.set(3, 0, Cell { value: Value::Number(1500.0), formula: None });
        sh2.set(3, 1, Cell { value: Value::Text("企业版".into()), formula: None });
        sh2.set(3, 2, Cell { value: Value::Text("C".into()), formula: None });
        let sh2_id = sh2.identity;
        app.wb.sheets.push(sh2);

        app.apply_pivot_source_change(pid, 0, "2月销售!A1:C4", true)
            .expect("跨表更改数据源应成功");
        assert_eq!(app.wb.pivots[0].source_sheet, "2月销售");
        assert_eq!(app.wb.pivots[0].source_sheet_id, Some(sh2_id));
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 3, 2));
        assert_eq!(
            app.wb.pivots[0].spec.rows[0].col, 1,
            "行字段「{orig_row_name}」应自动重映射到新表第 2 列"
        );
        assert_eq!(app.wb.pivots[0].spec.values[0].col, 0, "值字段「销售额」应自动重映射到新表第 1 列");
        assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 3);
        let p_clone = app.wb.pivots[0].clone();
        let profs = app.profiles_for_pivot(&p_clone);
        assert_eq!(profs.len(), 3, "字段列表缓存应立即反映新数据源的 3 列");
        assert_eq!(profs[2].name, "备注");

        // 4) 切换到不包含原字段的列子集（销售明细!D1:E19）-> 安全移除越界字段且可无错保存重开
        app.apply_pivot_source_change(pid, 0, "销售明细!D1:E19", true)
            .expect("缩窄列范围应自动清理越界字段并成功");
        assert_eq!(app.wb.pivots[0].spec.source, (0, 3, 18, 4));
        assert!(app.wb.pivots[0].spec.rows.is_empty());
        assert!(app.wb.pivots[0].spec.values.is_empty());
        let saved_path = env.path("pivot_changed_source_pruned.xlsx");
        sheetcore::xlsx::save(&saved_path, &app.wb).expect("更改数据源清理越界字段后保存 xlsx 应成功");
        let reopened = sheetcore::xlsx::load(&saved_path).expect("重开 xlsx 应成功");
        assert_eq!(reopened.pivots.len(), 1);
        assert_eq!(reopened.pivots[0].spec.source, (0, 3, 18, 4));

        // 5) 拒绝将新数据源设为与透视表自身输出重叠的区域
        let overlap_err = app
            .apply_pivot_source_change(pid, 0, "销售明细!A1:L10", true)
            .expect_err("与透视表自身输出重叠的新数据源必须被拒绝");
        assert!(overlap_err.contains("重叠"), "{overlap_err}");
        assert_eq!(app.wb.pivots[0].spec.source, (0, 3, 18, 4));
    }

    #[test]
    fn pivot_change_source_dialog_non_modal_pick_across_sheets() {
        let _env = TestEnv::new("pivot-change-source-pick");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();
        app.wb.sheets.push(Sheet::new("新数据"));
        {
            let sh1 = app.wb.sheet_mut(1);
            sh1.set(0, 0, Cell { value: Value::Text("区域".into()), formula: None });
            sh1.set(0, 1, Cell { value: Value::Text("销售额".into()), formula: None });
            sh1.set(1, 0, Cell { value: Value::Text("华南".into()), formula: None });
            sh1.set(1, 1, Cell { value: Value::Number(888.0), formula: None });
        }

        app.open_pivot_create_wizard(None);
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.dest_new_sheet = false;
        app.create_pivot_from_wizard(wiz);
        let pid = app.wb.pivots[0].id;
        app.open_pivot_change_source_dialog(pid);

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let run_dlg = |app: &mut SheetApp, time: f64, events: Vec<egui::Event>| -> bool {
            let mut blocking = false;
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                crate::ui_kit::reset_dialog_blocking(ctx);
                app.draw_pivot_change_source_dialog(ctx);
                blocking = crate::ui_kit::is_dialog_blocking(ctx);
            });
            blocking
        };

        assert!(run_dlg(&mut app, 1.0, vec![]), "常规改源弹窗应为模态");
        {
            let dlg = app.pivot_ui.change_source.as_mut().unwrap();
            dlg.picking = true;
            dlg.pick_time = 1.0;
            dlg.pick_last_sheet = 0;
            dlg.pick_last_sel = app.sel;
            dlg.pick_last_sel_end = app.sel_end;
        }
        assert!(!run_dlg(&mut app, 1.1, vec![]), "拾取模式下应放行底层表格交互");

        // 切到「新数据」表并拖选 A1:B2 后松开鼠标
        app.sheet_idx = 1;
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        let _ = run_dlg(&mut app, 1.2, vec![]);
        assert!(app.pivot_ui.change_source.as_ref().unwrap().picking);

        app.interaction.grid_press = Some((0, 0));
        app.sel = (0, 0);
        app.sel_end = (1, 1);
        let release = egui::Event::PointerButton {
            pos: Pos2::new(180.0, 360.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = run_dlg(&mut app, 1.3, vec![release]);
        let dlg = app.pivot_ui.change_source.as_ref().unwrap();
        assert!(!dlg.picking);
        assert_eq!(dlg.source_sheet_idx, 1);
        assert_eq!(dlg.source_text, "A1:B2");
        assert_eq!(app.sheet_idx, 0, "拾取结束后应自动回到原透视表所在工作表");
    }

    #[test]
    fn audit_pivot_ux_drag_quick_sort_drilldown_undo_and_shrink_clamp() {
        let _env = TestEnv::new("pivot-audit-ux-flow");
        let ctx = egui::Context::default();
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();
        // 给日期列设置日期格式以验证下钻保留源单元格数字格式，并在区域名里放入单引号验证安全表名清洗
        let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy/mm/dd".into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            for r in 1..=18 {
                sh.set_style(r, 0, date_sid);
            }
            sh.set(1, 1, Cell { value: Value::Text("华东'A".into()), formula: None });
        }

        // 1) 创建透视表并测试文本字段拖入值区默认 Agg::Count + 同区上下精确重排
        app.open_pivot_create_wizard(None);
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.selected_preset = Some(0);
        wiz.dest_new_sheet = false;
        app.create_pivot_from_wizard(wiz);
        let pid = app.wb.pivots[0].id;

        {
            let source = &app.wb.sheets[0];
            let styles = &app.wb.styles;
            let m = &mut app.wb.pivots[0];
            // 把文本列 1（区域）拖入「值」区 -> 必须自动用 Agg::Count，而非 Agg::Sum
            let changed = apply_field_drop(
                m,
                &PivotDragPayload {
                    source: PivotDragSource::FieldList(1),
                    col: 1,
                    label: "区域".into(),
                },
                PivotZone::Value,
                None,
                source,
                styles,
            );
            assert!(changed);
            let added_vf = m.spec.values.last().unwrap();
            assert_eq!(added_vf.col, 1);
            assert_eq!(added_vf.agg, Agg::Count, "文本字段拖入值区应默认计数而非求和");

            // 添加两个行字段，验证同区向上重排（1 -> 0）与原位放下返回 false
            m.spec.rows = vec![AxisField::plain(1), AxisField::plain(2)];
            m.options.row_ext = vec![AxisFieldExt::default(), AxisFieldExt::default()];
            assert!(
                !apply_field_drop(
                    m,
                    &PivotDragPayload {
                        source: PivotDragSource::Zone(PivotZone::Row, 0),
                        col: 1,
                        label: "区域".into(),
                    },
                    PivotZone::Row,
                    Some(0),
                    source,
                    styles,
                ),
                "原地放下不应产生变更或无意义撤销"
            );
            assert!(
                apply_field_drop(
                    m,
                    &PivotDragPayload {
                        source: PivotDragSource::Zone(PivotZone::Row, 1),
                        col: 2,
                        label: "品类".into(),
                    },
                    PivotZone::Row,
                    Some(0),
                    source,
                    styles,
                ),
                "应支持向上拖拽重排行字段"
            );
            assert_eq!(m.spec.rows[0].col, 2);
            assert_eq!(m.spec.rows[1].col, 1);
        }
        app.recompute_pivot_by_id(pid, "更新字段布局", true);

        // 2) 右键快捷排序定位到当前点击的第 2 个值列（vi == 1），且改聚合方式保留自定义标题
        {
            let p = &mut app.wb.pivots[0];
            p.spec.values[1].label = Some("订单笔数".into());
        }
        app.recompute_pivot_by_id(pid, "设置自定义值名称", true);
        let second_val_col = {
            let p = &app.wb.pivots[0];
            let rel_c = p
                .last_meta
                .col_value_idx
                .iter()
                .position(|&v| v == Some(1))
                .expect("应存在第 2 个值列");
            p.anchor.1 + rel_c as u32
        };
        let first_detail_row = {
            let p = &app.wb.pivots[0];
            let rel_r = p
                .last_meta
                .row_kinds
                .iter()
                .position(|k| *k == PivotRowKind::Detail)
                .expect("应存在明细行");
            p.anchor.0 + rel_r as u32
        };
        app.sel = (first_detail_row, second_val_col);
        app.sel_end = app.sel;
        app.pivot_quick_sort(FieldSortMode::ValueDesc(0));
        assert_eq!(
            app.wb.pivots[0].options.row_ext.last().unwrap().sort,
            FieldSortMode::ValueDesc(1),
            "在第 2 个值列上执行右键按值排序应绑定到 value_idx=1"
        );
        app.pivot_quick_set_agg(Agg::DistinctCount);
        assert_eq!(app.wb.pivots[0].spec.values[1].agg, Agg::DistinctCount);
        assert_eq!(
            app.wb.pivots[0].spec.values[1].label.as_deref(),
            Some("订单笔数"),
            "右键改聚合方式应保留用户自定义名称"
        );

        // 3) 筛选使透视表收缩时，停在底行的光标应夹紧到新矩形内，不掉出透视表
        let bottom_r = app.wb.pivots[0].rect.2;
        let anchor_c = app.wb.pivots[0].anchor.1;
        app.sel = (bottom_r, anchor_c);
        app.sel_end = app.sel;
        app.wb.pivots[0].spec.filters.push(FilterField {
            col: 1,
            keep: vec!["华东'A".into()],
        });
        app.recompute_pivot_by_id(pid, "单选华东'A", true);
        assert!(app.wb.pivots[0].rect.2 < bottom_r, "筛选后透视表行数应收缩");
        assert!(
            app.pivot_at_sel().is_some(),
            "透视表收缩后光标应自动夹紧到新矩形内，保持侧边栏与上下文页签在线"
        );

        // 4) 下钻明细：单引号标签不崩溃、保留日期格式、走可撤销事务且单步 Ctrl+Z 删除明细表并回到透视表
        let drill_r = {
            let p = &app.wb.pivots[0];
            let rel_r = p
                .last_meta
                .row_kinds
                .iter()
                .position(|k| *k == PivotRowKind::Detail)
                .unwrap();
            p.anchor.0 + rel_r as u32
        };
        let drill_c = app.wb.pivots[0].anchor.1 + app.wb.pivots[0].last_meta.row_label_cols;
        let sheets_before = app.wb.sheets.len();
        assert!(app.try_drill_down_pivot_at(drill_r, drill_c));
        assert_eq!(app.wb.sheets.len(), sheets_before + 1);
        assert_eq!(app.sheet_idx, 1);
        let drill_fmt = app.wb.styles.get(app.wb.sheet(1).style_of(1, 0)).format.clone();
        assert_eq!(drill_fmt, "yyyy/mm/dd", "下钻明细应保留源表日期格式");
        assert!(!app.wb.sheet(1).name.contains('\''), "下钻工作表名应清洗单引号");

        app.do_undo(false);
        assert_eq!(app.wb.sheets.len(), sheets_before, "单步 Ctrl+Z 应撤销下钻明细表");
        assert_eq!(app.sheet_idx, 0);
    }

    #[test]
    fn audit_pivot_cell_protection_ctrl_a_full_delete_and_ctx_menu() {
        let _env = TestEnv::new("pivot-audit-cell-protection");
        let ctx = egui::Context::default();
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();
        app.open_pivot_create_wizard(None);
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.dest_new_sheet = false;
        app.create_pivot_from_wizard(wiz);
        let p_rect = app.wb.pivots[0].rect;

        // 1) 在透视表内禁止直接编辑单元格
        app.sel = (p_rect.0 + 1, p_rect.1);
        app.sel_end = app.sel;
        app.begin_edit(None);
        assert!(app.editing.is_none(), "透视表单元格禁止直接进入编辑模式");
        assert!(app.status.contains("数据透视表"));

        // 2) 禁止局部清除、剪切、合并、粘贴覆盖与普通排序/筛选
        app.clear_rects(crate::ClearPart::Contents);
        assert_eq!(app.wb.pivots.len(), 1, "局部按 Delete 不得删除或破坏透视表");
        app.clip_copy(true, &ctx);
        assert!(app.clipboard.clip.is_none(), "透视表区域禁止剪切");
        app.sel = (p_rect.0, p_rect.1);
        app.sel_end = (p_rect.0, p_rect.1 + 1);
        let before = (app.doc_gen, app.undo.depth(), app.wb.sheet(0).cell_revision());
        for action in ["MergeCells", "MergeAcross", "MergeContents"] {
            app.status.clear();
            app.ribbon_action(action, &ctx);
            assert!(app.status.contains("数据透视表"), "{action}: {}", app.status);
            assert!(app.wb.sheet(0).merges.is_empty(), "{action}");
            assert!(app.editor.merge_pending.is_none(), "{action}");
            assert_eq!((app.doc_gen, app.undo.depth(), app.wb.sheet(0).cell_revision()), before, "{action}");
        }
        app.sort_region(p_rect, p_rect.1, true);
        assert!(app.status.contains("透视排序"));
        app.sel = (p_rect.0 + 1, p_rect.1);
        app.sel_end = app.sel;
        app.start_filter();
        assert!(app.wb.sheet(0).filter.is_none(), "透视表区域禁止套用普通自动筛选");

        // 粘贴覆盖透视表被拦截
        app.clip_paste(false, Some("999\t888".into()));
        assert!(app.status.contains("不能粘贴覆盖数据透视表"));

        // 3) 右键菜单在透视表内禁用危险常规操作，保留复制与透视表专属动作
        let rows = app.cell_ctx_menu_rows();
        let find_enabled = |act: crate::CtxAct| -> Option<bool> {
            for r in &rows {
                if r.act == Some(act) {
                    return Some(r.enabled);
                }
                for c in &r.children {
                    if c.act == Some(act) {
                        return Some(c.enabled);
                    }
                }
            }
            None
        };
        assert_eq!(find_enabled(crate::CtxAct::Copy), Some(true));
        assert_eq!(find_enabled(crate::CtxAct::PivotRefresh), Some(true));
        assert_ne!(find_enabled(crate::CtxAct::Cut), Some(true));
        assert_ne!(find_enabled(crate::CtxAct::ClearContents), Some(true));
        assert_ne!(find_enabled(crate::CtxAct::MergeCells), Some(true));

        // 4) Ctrl+A 在透视表内精准全选整张透视表，再按 Delete 整表可撤销删除
        app.sel = (p_rect.0 + 1, p_rect.1);
        app.sel_end = app.sel;
        app.select_region_or_all();
        assert_eq!(app.sel_rect(), p_rect, "透视表内首次 Ctrl+A 应精准选中整张透视表矩形");
        app.clear_rects(crate::ClearPart::Contents);
        assert!(app.wb.pivots.is_empty(), "全选透视表按 Delete 应整表干净删除");
        app.do_undo(false);
        assert_eq!(app.wb.pivots.len(), 1, "Ctrl+Z 应完整恢复被删除的透视表");
    }

    #[test]
    fn pivot_sidebar_drag_does_not_select_label_text() {
        let _env = TestEnv::new("pivot-sidebar-drag-no-text-select");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();
        app.open_pivot_create_wizard(None);
        let wiz = app.pivot_ui.create_wizard.take().unwrap();
        app.create_pivot_from_wizard(wiz);
        app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::PivotFields);
        app.pivot_ui.sidebar_pinned = true;

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let run_sidebar = |app: &mut SheetApp, time: f64, events: Vec<egui::Event>| -> egui::FullOutput {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.draw_pivot_sidebar(ctx);
                },
            )
        };

        let find_text_rect = |out: &egui::FullOutput, pred: &dyn Fn(&str) -> bool| -> Option<Rect> {
            fn walk(shape: &egui::Shape, pred: &dyn Fn(&str) -> bool) -> Option<Rect> {
                match shape {
                    egui::Shape::Text(ts) if pred(ts.galley.text()) => {
                        Some(Rect::from_min_size(ts.pos, ts.galley.size()))
                    }
                    egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, pred)),
                    _ => None,
                }
            }
            out.shapes.iter().find_map(|cs| walk(&cs.shape, pred))
        };

        let _ = run_sidebar(&mut app, 1.0, vec![]);
        let out0 = run_sidebar(&mut app, 1.05, vec![]);
        let field_rect = find_text_rect(&out0, &|t| t == "区域")
            .expect("应渲染第一个字段标签「区域」");
        let row_zone_rect = find_text_rect(&out0, &|t| t.trim() == "行")
            .expect("应渲染「行」投放区标题");
        let start = field_rect.center();
        let mid = Pos2::new(start.x, start.y + 42.0);
        let drop_pos = Pos2::new(row_zone_rect.center().x + 20.0, row_zone_rect.bottom() + 26.0);

        let _ = run_sidebar(&mut app, 1.10, vec![egui::Event::PointerMoved(start)]);
        let _ = run_sidebar(
            &mut app,
            1.15,
            vec![egui::Event::PointerButton {
                pos: start,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let _ = run_sidebar(&mut app, 1.20, vec![egui::Event::PointerMoved(mid)]);
        assert!(app.pivot_ui.drag.is_some(), "向下拖动字段标签应进入拖拽态");

        // 拖拽途中触发 Copy：若发生了 Label 文字划选，egui 会输出非空 CopyText 命令
        let copy_out = run_sidebar(&mut app, 1.25, vec![egui::Event::Copy]);
        let copied_any = copy_out.platform_output.commands.iter().any(|cmd| {
            matches!(cmd, egui::OutputCommand::CopyText(s) if !s.is_empty())
        });
        assert!(
            !copied_any,
            "在透视表侧边栏拖动字段时绝不应选中任何标签文字：{:?}",
            copy_out.platform_output.commands
        );

        let _ = run_sidebar(&mut app, 1.30, vec![egui::Event::PointerMoved(drop_pos)]);
        let _ = run_sidebar(
            &mut app,
            1.35,
            vec![egui::Event::PointerButton {
                pos: drop_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(app.pivot_ui.drag.is_none(), "松手后应结束拖拽");
        assert!(
            !app.wb.pivots[0].spec.rows.is_empty(),
            "将字段拖入「行」区域后应成功添加到行字段"
        );

        let click = |app: &mut SheetApp, pos: Pos2, button, time: f64| {
            let pointer = |pressed| egui::Event::PointerButton {
                pos, button, pressed, modifiers: egui::Modifiers::NONE,
            };
            run_sidebar(app, time, vec![egui::Event::PointerMoved(pos), pointer(true)]);
            run_sidebar(app, time + 0.01, vec![pointer(false)])
        };
        let with_row = run_sidebar(&mut app, 1.4, vec![]);
        // The field list above the zones shows the same name, so look below the zone title.
        let mut zones = with_row;
        zones.shapes.retain(|cs| cs.shape.visual_bounding_rect().min.y > row_zone_rect.max.y);
        let chip = find_text_rect(&zones, &|text| text == "区域").expect("行区域字段");
        click(&mut app, chip.center(), egui::PointerButton::Secondary, 1.5);
        let menu = run_sidebar(&mut app, 1.6, vec![]);
        let move_to_column = find_text_rect(&menu, &|text| text == "移动到「列」").expect("右键移动命令");
        click(&mut app, move_to_column.center(), egui::PointerButton::Primary, 1.7);
        assert!(app.wb.pivots[0].spec.rows.is_empty());
        assert_eq!(app.wb.pivots[0].spec.cols, [AxisField::plain(0)]);
        app.do_undo(false);
        assert_eq!(app.wb.pivots[0].spec.rows, [AxisField::plain(0)]);
        let list = run_sidebar(&mut app, 1.8, vec![]);
        let field = find_text_rect(&list, &|text| text == "区域").unwrap();
        click(&mut app, field.center(), egui::PointerButton::Primary, 1.9);
        assert!(app.wb.pivots[0].spec.rows.is_empty(), "单击已勾选的字段名应移除字段");
    }

    #[test]
    fn pivot_wizard_defaults_to_blank_compact_report_and_keeps_presets_available() {
        let _env = TestEnv::new("pivot-wizard-blank-default-top");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();

        app.ribbon_action("InsertPivot", &ctx);
        {
            let mut wiz = app.pivot_ui.create_wizard.take().expect("应打开向导");
            assert!(!wiz.dest_new_sheet);
            assert!(
                wiz.selected_preset.is_none(),
                "插入数据透视表默认应选中空白透视表，而非推荐预设"
            );
            assert!(
                !wiz.presets.is_empty(),
                "仍应保留智能推荐预设供用户按需点选"
            );
            assert!(
                !wiz.auto_refresh,
                "普通区域默认手动刷新"
            );
            wiz.source_text = "A1:H15".into();
            app.sync_pivot_wizard_source(&mut wiz, true);
            assert!(wiz.selected_preset.is_none(), "修改数据源后应保留空白布局");
            app.pivot_ui.create_wizard = Some(wiz);
        }

        // 小窗口也能直接确认空白报表。
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 480.0));
        let mut run_wizard = |time: f64, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.draw_pivot_create_wizard(ctx);
                },
            )
        };
        let _ = run_wizard(1.0, vec![]);
        let out = run_wizard(1.05, vec![]);
        fn collect_texts(shape: &egui::Shape, acc: &mut Vec<(Pos2, String)>) {
            match shape {
                egui::Shape::Text(ts) => acc.push((ts.pos + ts.galley.size() * 0.5, ts.galley.text().to_string())),
                egui::Shape::Vec(v) => {
                    for s in v {
                        collect_texts(s, acc);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_texts(&cs.shape, &mut texts);
        }
        assert!(texts.iter().any(|(_, text)| text == "空白数据透视表"));
        let &(ok, _) = texts.iter().find(|(_, text)| text == "确定").expect("应显示确定按钮");
        assert!(screen.contains(ok));
        let pointer = |pressed| egui::Event::PointerButton {
            pos: ok, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
        };
        let _ = run_wizard(1.1, vec![egui::Event::PointerMoved(ok), pointer(true)]);
        let _ = run_wizard(1.15, vec![pointer(false)]);
        assert!(app.pivot_ui.create_wizard.is_none());
        assert_eq!(app.wb.pivots.len(), 1);
        assert!(app.wb.pivots[0].spec.rows.is_empty());
        assert!(app.wb.pivots[0].spec.cols.is_empty());
        assert!(app.wb.pivots[0].spec.values.is_empty());
        assert!(!app.wb.pivots[0].options.auto_refresh);
        assert_eq!(app.wb.pivots[0].options.report_layout, ReportLayout::Compact);
        assert_eq!(app.wb.sheets.len(), 1);
        assert_eq!(app.wb.pivots[0].anchor, (0, 9));
        assert_eq!(app.wb.pivots[0].target_sheet, 0);
    }

    #[test]
    fn pivot_stale_pill_click_and_same_sheet_auto_refresh() {
        let _env = TestEnv::new("pivot-stale-pill-and-auto-refresh");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();

        // 1) 同表透视表：创建并配置行列值字段后，last_source_rev 必须与源表最新 revision 对齐（不虚假标脏）
        app.open_pivot_create_wizard(None);
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.dest_new_sheet = false;
        wiz.auto_refresh = true;
        wiz.selected_preset = Some(0);
        app.create_pivot_from_wizard(wiz);
        let pid = app.wb.pivots[0].id;
        assert_eq!(app.wb.pivots[0].target_sheet, 0);
        assert_eq!(
            app.wb.sheet(0).cell_revision(),
            app.wb.pivots[0].last_source_rev,
            "同表透视表创建后 last_source_rev 必须与当前源表 revision 同步，不能立即弹出刷新提示"
        );

        // 同表加一个引用透视表的 GETPIVOTDATA 下游公式，再编辑源数据 -> 绘制网格时应自动更新且不死循环
        let p_anchor = app.wb.pivots[0].anchor;
        let p_rect = app.wb.pivots[0].rect;
        let grand_row = p_rect.2;
        let val_col = p_anchor.1 + app.wb.pivots[0].last_meta.row_label_cols;
        let Value::Number(orig_total) = app.wb.sheet(0).value(grand_row, val_col) else {
            panic!("透视表总计格应为数值");
        };
        let formula_col = p_rect.3 + 2;
        app.wb.sheet_mut(0).set(
            0,
            formula_col,
            Cell {
                value: Value::Empty,
                formula: Some(format!("={}", cell_name(grand_row, val_col)).into()),
            },
        );
        app.recalc_all_and_deps_adaptive();
        app.recompute_pivot_by_id(pid, "同步同表公式", false);
        assert_eq!(
            app.wb.sheet(0).cell_revision(),
            app.wb.pivots[0].last_source_rev,
            "含同表下游公式时刷新透视表后 last_source_rev 也必须对齐，避免无限循环刷新"
        );

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0));
        let run_grid = |app: &mut SheetApp, time: f64, events: Vec<egui::Event>| -> egui::FullOutput {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.poll_pivot_model_bg();
                    app.tick_pivot_auto_refresh();
                    egui::CentralPanel::default().show(ctx, |ui| {
                        app.draw_grid(ui, ctx);
                    });
                },
            )
        };

        // 修改源表第 1 条数据销售额 +1000，无需手动点击，直接跑一帧即自动更新
        let Value::Number(old_v) = app.wb.sheet(0).value(1, 5) else {
            panic!("源表 (1,5) 应为数值");
        };
        app.wb.sheet_mut(0).set(
            1,
            5,
            Cell {
                value: Value::Number(old_v + 1000.0),
                formula: None,
            },
        );
        let _ = run_grid(&mut app, 1.0, vec![]);
        assert_eq!(
            app.wb.sheet(0).value(grand_row, val_col),
            Value::Number(orig_total + 1000.0),
            "检测到源数据更新后应自动刷新透视表，无需手动点击"
        );
        assert_eq!(
            app.wb.sheet(0).value(0, formula_col),
            Value::Number(orig_total + 1000.0),
            "同表下游公式应随自动刷新同步更新"
        );
        let rev_after_auto = app.wb.sheet(0).cell_revision();
        assert_eq!(
            rev_after_auto, app.wb.pivots[0].last_source_rev,
            "自动刷新完成后 last_source_rev 应保持最新"
        );
        // 再跑两帧验证不会死循环重复刷新
        let _ = run_grid(&mut app, 1.1, vec![]);
        let _ = run_grid(&mut app, 1.2, vec![]);
        assert_eq!(
            app.wb.sheet(0).cell_revision(),
            rev_after_auto,
            "同表透视表自动刷新后不得进入无限重算循环"
        );

        // 2) 手动模式（关闭 auto_refresh）：源数据更新后出现「↻ 源数据已更新 · 点击刷新」胶囊，
        //    模拟真实鼠标点击（含 7px 轻微手抖）必须立刻刷新且胶囊消失、不误改底层选区！
        app.wb.pivots[0].options.auto_refresh = false;
        // 将透视表下移到第 3 行以测试上方胶囊位置，或先建在当前表下方的空白行
        app.wb.sheet_mut(0).set(
            1,
            5,
            Cell {
                value: Value::Number(old_v + 2500.0),
                formula: None,
            },
        );
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        let _ = run_grid(&mut app, 1.3, vec![]);
        let _ = run_grid(&mut app, 1.35, vec![]);
        let pill_rect = *app
            .pivot_ui
            .overlay_hit_rects
            .last()
            .expect("关闭自动刷新且源数据更新后应出现刷新胶囊命中区");
        assert!(
            pill_rect.width() >= 160.0,
            "最后一个 overlay_hit_rect 应为刷新胶囊：{pill_rect:?}"
        );
        let press_pt = Pos2::new(pill_rect.center().x - 4.0, pill_rect.center().y);
        let release_pt = Pos2::new(pill_rect.center().x + 4.0, pill_rect.center().y);
        let _ = run_grid(&mut app, 1.40, vec![egui::Event::PointerMoved(press_pt)]);
        let _ = run_grid(
            &mut app,
            1.45,
            vec![egui::Event::PointerButton {
                pos: press_pt,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let _ = run_grid(&mut app, 1.50, vec![egui::Event::PointerMoved(release_pt)]);
        let _ = run_grid(
            &mut app,
            1.55,
            vec![egui::Event::PointerButton {
                pos: release_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(
            app.wb.sheet(0).value(grand_row, val_col),
            Value::Number(orig_total + 2500.0),
            "点击「源数据已更新 · 点击刷新」胶囊后应立即刷新透视表"
        );
        assert_eq!(
            app.wb.sheet(0).cell_revision(),
            app.wb.pivots[0].last_source_rev,
            "同表点击刷新胶囊后 last_source_rev 必须对齐，避免胶囊残留"
        );
        assert_eq!(app.sel, (0, 0), "点击刷新胶囊不应穿透改动底层单元格选区");

        // 下一帧不应再显示刷新胶囊
        let _ = run_grid(&mut app, 1.60, vec![]);
        assert!(
            !app.pivot_ui.overlay_hit_rects.iter().any(|r| r.width() >= 160.0),
            "刷新完成后「源数据已更新 · 点击刷新」胶囊必须立即消失"
        );

        // 3) 同表双透视表并存 + 开启自动刷新：源表更新后两个透视表各自自动更新一次且不发生乒乓死循环
        app.wb.pivots[0].options.auto_refresh = true;
        app.sel = (12, 10);
        app.sel_end = (12, 10);
        app.open_pivot_create_wizard(Some((0, 0, 18, 7)));
        let mut wiz2 = app.pivot_ui.create_wizard.take().unwrap();
        wiz2.selected_preset = Some(0);
        wiz2.dest_new_sheet = false;
        wiz2.dest_cell_text = "K14".into();
        wiz2.auto_refresh = true;
        app.create_pivot_from_wizard(wiz2);
        assert_eq!(app.wb.pivots.len(), 2);
        assert_eq!(app.wb.sheet(0).cell_revision(), app.wb.pivots[0].last_source_rev);
        assert_eq!(app.wb.sheet(0).cell_revision(), app.wb.pivots[1].last_source_rev);
        app.wb.sheet_mut(0).set(
            1,
            5,
            Cell {
                value: Value::Number(old_v + 3000.0),
                formula: None,
            },
        );
        let _ = run_grid(&mut app, 1.70, vec![]);
        let _ = run_grid(&mut app, 1.75, vec![]);
        let rev_pair_done = app.wb.sheet(0).cell_revision();
        assert_eq!(app.wb.pivots[0].last_source_rev, rev_pair_done);
        assert_eq!(app.wb.pivots[1].last_source_rev, rev_pair_done);
        let _ = run_grid(&mut app, 1.80, vec![]);
        assert_eq!(
            app.wb.sheet(0).cell_revision(),
            rev_pair_done,
            "同表双透视表均开启自动刷新时不得互相触发乒乓循环"
        );

        // 4) 跨表透视表位于第 4 行（胶囊悬停在透视表正上方，对齐实际截图场景）：
        //    关闭自动刷新时点击上方胶囊必须正常刷新并消失
        app.wb.sheets.push(Sheet::new("纯翻单查询表"));
        app.sheet_idx = 1;
        app.sel = (3, 1); // B4
        app.sel_end = (3, 1);
        app.open_pivot_create_wizard(None);
        let mut wiz3 = app.pivot_ui.create_wizard.take().unwrap();
        assert_eq!(wiz3.source_sheet_idx, 0);
        assert!(!wiz3.presets.is_empty());
        wiz3.selected_preset = Some(0);
        wiz3.dest_new_sheet = false;
        wiz3.dest_sheet_idx = 1;
        wiz3.dest_cell_text = "B4".into();
        wiz3.auto_refresh = false;
        app.create_pivot_from_wizard(wiz3);
        let p3 = app.wb.pivots.last().unwrap().clone();
        let p3_grand_r = p3.rect.2;
        let p3_val_c = p3.anchor.1 + p3.last_meta.row_label_cols;
        let Value::Number(p3_orig) = app.wb.sheet(1).value(p3_grand_r, p3_val_c) else {
            panic!("跨表透视表总计格应为数值");
        };
        app.wb.sheet_mut(0).set(
            1,
            5,
            Cell {
                value: Value::Number(old_v + 4200.0),
                formula: None,
            },
        );
        app.sel = (3, 1);
        app.sel_end = (3, 1);
        let _ = run_grid(&mut app, 1.90, vec![]);
        let _ = run_grid(&mut app, 1.95, vec![]);
        let above_pill = *app
            .pivot_ui
            .overlay_hit_rects
            .last()
            .expect("跨表透视表上方应渲染刷新胶囊");
        assert!(above_pill.width() >= 160.0);
        let click_pt = above_pill.center();
        let _ = run_grid(&mut app, 2.00, vec![egui::Event::PointerMoved(click_pt)]);
        let _ = run_grid(
            &mut app,
            2.05,
            vec![egui::Event::PointerButton {
                pos: click_pt,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let _ = run_grid(
            &mut app,
            2.10,
            vec![egui::Event::PointerButton {
                pos: click_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(
            app.wb.sheet(1).value(p3_grand_r, p3_val_c),
            Value::Number(p3_orig + 1200.0),
            "点击跨表透视表上方刷新胶囊后应立即更新结果"
        );
        let _ = run_grid(&mut app, 2.15, vec![]);
        assert!(
            !app.pivot_ui.overlay_hit_rects.iter().any(|r| r.width() >= 160.0),
            "跨表透视表刷新完成后上方胶囊应消失"
        );
    }

    #[test]
    fn pivot_sidebar_reliably_reopens_on_click_after_dismiss_slot_displacement_chart_edit_and_external() {
        let _env = TestEnv::new("pivot-sidebar-reliable-open");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();

        // 在当前表右侧创建原生透视表，使表内与表外单元格同屏可见，方便真实坐标点击
        app.open_pivot_create_wizard(None);
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.dest_new_sheet = false;
        wiz.selected_preset = Some(0);
        app.create_pivot_from_wizard(wiz);
        let pid = app.wb.pivots[0].id;
        let prect = app.wb.pivots[0].rect;
        assert!(prect.2 > prect.0, "透视表应至少包含两行便于测试表内移动");

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 920.0));
        let mut t = 1.0_f64;
        let mut run_full_frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
            t += 0.05;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    crate::frame_pipeline::run_frame(app, ctx, None);
                },
            );
        };

        // 先跑 2 帧初始化网格坐标系 last_grid_origin
        run_full_frame(&mut app, vec![]);
        run_full_frame(&mut app, vec![]);
        let cell_center = |app: &SheetApp, r: u32, c: u32| -> Pos2 {
            let (gx0, gy0, scale, _) = app
                .pivot_ui
                .last_grid_origin
                .expect("运行完整帧后应记录网格原点");
            let sh = app.wb.sheet(app.sheet_idx);
            let x = gx0 + (sh.cols.pos(c) + sh.cols.size(c) * 0.5) * scale;
            let y = gy0 + (sh.rows.pos(r) + sh.rows.size(r) * 0.5) * scale;
            Pos2::new(x, y)
        };
        let click_cell = |app: &mut SheetApp, run_frame: &mut dyn FnMut(&mut SheetApp, Vec<egui::Event>), r: u32, c: u32, jitter: Vec2| {
            let pt = cell_center(app, r, c);
            run_frame(app, vec![egui::Event::PointerMoved(pt)]);
            run_frame(
                app,
                vec![egui::Event::PointerButton {
                    pos: pt,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            let rel_pt = pt + jitter;
            if jitter.length_sq() > 0.0 {
                run_frame(app, vec![egui::Event::PointerMoved(rel_pt)]);
            }
            run_frame(
                app,
                vec![egui::Event::PointerButton {
                    pos: rel_pt,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        };

        let piv_cell_a = (prect.0 + 1, prect.1);
        let piv_cell_b = (prect.2, prect.1);
        let outside_cell = (prect.2 + 3, 1);

        // 1) 手动关闭侧边栏（等同点击 × / 字段列表开关）：同透视表内点其他格保持收起；
        //    点到表外后清除抑制，再点回透视表（即便 nav_streak >= 2）必须当帧立即重新弹出！
        use crate::app_state::{CanvasFocus, RightSidebarSlot};
        click_cell(&mut app, &mut run_full_frame, piv_cell_a.0, piv_cell_a.1, Vec2::ZERO);
        assert_eq!(app.sel, piv_cell_a);
        assert!(
            app.is_native_pivot_sidebar_open(),
            "点入透视表后侧边栏应打开"
        );
        assert!(app.run_pivot_command("PivotFieldList"));
        assert!(!app.is_non_ai_sidebar_open(RightSidebarSlot::PivotFields));
        assert_eq!(app.pivot_ui.sidebar_dismissed_id, Some(pid));
        run_full_frame(&mut app, vec![]);

        click_cell(&mut app, &mut run_full_frame, piv_cell_b.0, piv_cell_b.1, Vec2::ZERO);
        assert_eq!(app.sel, piv_cell_b);
        assert!(
            !app.is_non_ai_sidebar_open(RightSidebarSlot::PivotFields),
            "手动关闭后停留在同一透视表内切换单元格应尊重用户的关闭意图"
        );

        click_cell(&mut app, &mut run_full_frame, outside_cell.0, outside_cell.1, Vec2::ZERO);
        assert_eq!(app.sel, outside_cell);
        assert!(
            app.pivot_ui.sidebar_dismissed_id.is_none(),
            "离开透视表后必须清空 sidebar_dismissed_id"
        );

        app.app.multipass_nav_streak = 5;
        click_cell(&mut app, &mut run_full_frame, piv_cell_a.0, piv_cell_a.1, Vec2::ZERO);
        assert_eq!(app.sel, piv_cell_a);
        assert!(
            app.is_native_pivot_sidebar_open(),
            "离开透视表后再次点击透视表，侧边栏必须重新弹出"
        );
        assert_eq!(
            app.app.multipass_nav_streak, 0,
            "侧边栏状态切换应走 ImmediateDiscard 零滞后同步并重置 nav_streak"
        );

        // 2) 被其他非 AI 侧边栏（文件树）互斥收起：不写入 dismissed；
        //    直接点击“同一个透视表单元格”即可立刻恢复透视表侧边栏并收起文件树！
        app.open_non_ai_sidebar(RightSidebarSlot::Files);
        run_full_frame(&mut app, vec![]);
        assert!(app.is_non_ai_sidebar_open(RightSidebarSlot::Files));
        assert!(
            !app.is_non_ai_sidebar_open(RightSidebarSlot::PivotFields),
            "打开文件树时透视表侧边栏应让位收起"
        );
        assert_eq!(
            app.pivot_ui.sidebar_dismissed_id, None,
            "侧边栏槽位互斥让位绝不能写入 sidebar_dismissed_id"
        );
        click_cell(&mut app, &mut run_full_frame, piv_cell_a.0, piv_cell_a.1, Vec2::ZERO);
        assert!(
            app.is_native_pivot_sidebar_open(),
            "文件树占槽后直接重点同一透视表单元格应重新弹出透视表侧边栏"
        );
        assert!(
            !app.is_non_ai_sidebar_open(RightSidebarSlot::Files),
            "重新点击透视表单元格时应通过槽位仲裁关闭文件树"
        );

        // 3) 图表设计器（Chart Studio / 透视图）关闭透视表侧边栏后，
        //    带轻微 8px 鼠标抖动（不触发 resp.clicked()）点回透视表单元格仍必须收起 Chart Studio 并重开透视表侧边栏！
        let mut chart = sheetcore::charts::Chart::default();
        chart.anchor = (prect.2 + 5, 8, prect.2 + 12, 12);
        app.wb.sheet_mut(0).charts.push(chart);
        app.set_canvas_focus(CanvasFocus::Chart(0));
        app.open_chart_studio_for_selected();
        run_full_frame(&mut app, vec![]);
        assert!(app.is_non_ai_sidebar_open(RightSidebarSlot::ChartStudio));
        assert!(!app.is_non_ai_sidebar_open(RightSidebarSlot::PivotFields));

        click_cell(
            &mut app,
            &mut run_full_frame,
            piv_cell_b.0,
            piv_cell_b.1,
            Vec2::new(8.0, 2.0),
        );
        assert_eq!(app.sel, piv_cell_b);
        assert!(
            !app.is_non_ai_sidebar_open(RightSidebarSlot::ChartStudio),
            "点回透视表（含轻微抖动）应立即关闭 Chart Studio"
        );
        assert_eq!(app.canvas_focus(), &CanvasFocus::Grid);
        assert!(
            app.is_native_pivot_sidebar_open(),
            "Chart Studio 让位后带轻微抖动点回透视表单元格必须重新弹出透视表侧边栏"
        );

        // 4) 在透视表外普通格处于非公式编辑态时，带轻微 8px 鼠标抖动点击透视表单元格：
        //    应立即提交编辑、选区落到透视表格并打开侧边栏！
        click_cell(&mut app, &mut run_full_frame, outside_cell.0, outside_cell.1, Vec2::ZERO);
        assert!(!app.is_non_ai_sidebar_open(RightSidebarSlot::PivotFields));
        app.begin_edit(Some("hello".into()));
        run_full_frame(&mut app, vec![]);
        assert!(app.editing.is_some());
        click_cell(
            &mut app,
            &mut run_full_frame,
            piv_cell_a.0,
            piv_cell_a.1,
            Vec2::new(8.0, 1.0),
        );
        assert!(app.editing.is_none(), "点按透视表单元格应提交普通格编辑");
        assert_eq!(
            app.wb.sheet(0).value(outside_cell.0, outside_cell.1),
            Value::Text("hello".into())
        );
        assert_eq!(app.sel, piv_cell_a, "提交编辑并带轻微抖动后选区应落到被点透视表格");
        assert!(
            app.is_native_pivot_sidebar_open(),
            "提交普通格编辑并点入透视表后侧边栏应立即弹出"
        );

        // 5) 切换工作表离开再切回：手动关闭的抑制标记被清除，切回透视表工作表时正常弹出侧边栏
        assert!(app.run_pivot_command("PivotFieldList"));
        assert!(!app.is_non_ai_sidebar_open(RightSidebarSlot::PivotFields));
        assert_eq!(app.pivot_ui.sidebar_dismissed_id, Some(pid));
        app.wb.sheets.push(Sheet::new("Sheet2"));
        assert!(app.switch_sheet_view(1));
        run_full_frame(&mut app, vec![]);
        assert_eq!(app.pivot_ui.sidebar_dismissed_id, None);
        assert!(app.switch_sheet_view(0));
        run_full_frame(&mut app, vec![]);
        assert!(
            app.is_native_pivot_sidebar_open(),
            "切表离开再切回光标仍在透视表上的工作表时，侧边栏应可靠恢复打开"
        );

        // 6) 外部数据模型透视表（ExternalPivot）：被其他侧栏互斥后重点同格恢复 + 关闭离开再点入恢复
        let s2_id = app.wb.sheets[1].identity;
        app.wb.external_pivots.push(
            sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
                s2_id,
                "ExtSales".into(),
                "xl/pivotTables/pivotTable99.xml".into(),
                (2, 2, 5, 4),
            ),
        );
        assert!(app.switch_sheet_view(1));
        run_full_frame(&mut app, vec![]);
        click_cell(&mut app, &mut run_full_frame, 3, 3, Vec2::ZERO);
        assert_eq!(app.sel, (3, 3));
        assert!(
            app.is_external_pivot_sidebar_open(),
            "点入外部透视表应展开外部透视侧边栏"
        );

        app.open_non_ai_sidebar(RightSidebarSlot::Files);
        run_full_frame(&mut app, vec![]);
        assert!(app.is_non_ai_sidebar_open(RightSidebarSlot::Files));
        assert!(
            !app.is_external_pivot_sidebar_open(),
            "文件树展开时外部透视侧边栏应让位"
        );

        click_cell(&mut app, &mut run_full_frame, 3, 3, Vec2::ZERO);
        assert!(
            app.is_external_pivot_sidebar_open(),
            "直接重点同一外部透视表单元格应恢复外部透视侧边栏"
        );
        assert!(
            !app.is_non_ai_sidebar_open(RightSidebarSlot::Files),
            "外部透视侧边栏恢复后应关闭文件树"
        );

        assert!(app.run_pivot_command("PivotFieldList"));
        assert!(!app.is_external_pivot_sidebar_open());
        click_cell(&mut app, &mut run_full_frame, 8, 1, Vec2::ZERO);
        run_full_frame(&mut app, vec![]);
        click_cell(&mut app, &mut run_full_frame, 3, 3, Vec2::ZERO);
        assert!(
            app.is_external_pivot_sidebar_open(),
            "关闭外部透视侧边栏并离开区域后，再次点入必须重新打开"
        );
    }

    /// 完整 Headless `egui` 统一焦点与单一非 AI 右侧栏状态机行为契约测试：
    /// 普通格 -> 编辑中(含微抖点击) -> 透视表 -> 图表 -> 形状 -> 空白格 -> 回到透视表 ->
    /// 手动点 × 关闭 -> 离开并重进透视表 -> 切文档。
    /// 每一步均断言焦点唯一、上下文 Ribbon 与命令面板对齐、右侧栏唯一、关闭原因准确且零滞后重绘。
    #[test]
    fn unified_canvas_focus_and_right_sidebar_slot_state_machine_contract() {
        use crate::app_state::{CanvasFocus, RightSidebarSlot};

        let _env = TestEnv::new("unified-focus-sidebar-contract");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();
        app.open_pivot_create_wizard(None);
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.dest_new_sheet = false;
        wiz.selected_preset = Some(0);
        app.create_pivot_from_wizard(wiz);
        assert_eq!(app.wb.pivots.len(), 1);
        let pid = app.wb.pivots[0].id;
        let prect = app.wb.pivots[0].rect;

        // 放置一张普通图表和两个矢量形状在透视表下方互不重叠且在 1440×900 视口内（即便右侧栏展开也完全可见）的区域
        let chart_anchor = (prect.2 + 4, prect.1, prect.2 + 9, prect.1 + 3);
        let mut chart = sheetcore::charts::Chart::default();
        chart.title = "趋势图".into();
        chart.anchor = chart_anchor;
        app.wb.sheet_mut(0).charts.push(chart);

        let (shape0_x, shape0_y) = {
            let sh = app.wb.sheet(0);
            (sh.cols.pos(prect.1) + 4.0, sh.rows.pos(prect.2 + 11) + 4.0)
        };
        app.tb_create_kind(
            shape0_x,
            shape0_y,
            96.0,
            40.0,
            sheetcore::textbox::ShapeKind::Rect,
        );
        app.tb_create_kind(
            shape0_x + 112.0,
            shape0_y,
            96.0,
            40.0,
            sheetcore::textbox::ShapeKind::Ellipse,
        );
        app.clear_canvas_focus();

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0));
        let mut frame = eframe::Frame::_new_kittest();
        let mut t = 0.0_f64;
        let mut run_full_frame = |app: &mut SheetApp,
                                  events: Vec<egui::Event>,
                                  modifiers: egui::Modifiers|
         -> egui::FullOutput {
            t += 0.05;
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t),
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| {
                    eframe::App::update(app, ctx, &mut frame);
                },
            )
        };

        fn collect_texts(shapes: &[eframe::epaint::ClippedShape], out: &mut Vec<(String, Pos2)>) {
            fn walk(s: &egui::Shape, out: &mut Vec<(String, Pos2)>) {
                match s {
                    egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.pos)),
                    egui::Shape::Vec(v) => {
                        for inner in v {
                            walk(inner, out);
                        }
                    }
                    _ => {}
                }
            }
            for cs in shapes {
                walk(&cs.shape, out);
            }
        }

        let all_slots = [
            RightSidebarSlot::Files,
            RightSidebarSlot::Comments,
            RightSidebarSlot::ChartStudio,
            RightSidebarSlot::ShapeStudio,
            RightSidebarSlot::PivotFields,
            RightSidebarSlot::VersionHistory,
            RightSidebarSlot::Recovery,
        ];
        let all_ctx_tabs = [
            "TabSetTableTools",
            "TabSetChartTools",
            "TabSetSparklineTools",
            "TabSetPivotAnalyze",
            "TabSetPivotDesign",
            "TabSetDrawingTools",
        ];

        let assert_invariants = |app: &SheetApp,
                                 step: &str,
                                 expected_focus: &CanvasFocus,
                                 expected_sidebar: Option<RightSidebarSlot>,
                                 expected_tabs: &[&str]| {
            // 1) 单一画布焦点真源 + 互斥不变量
            assert_eq!(app.canvas_focus(), expected_focus, "[{step}] canvas_focus 不匹配");
            let active_obj_kinds = usize::from(app.interaction.selected_chart().is_some())
                + usize::from(app.interaction.selected_picture().is_some())
                + usize::from(app.interaction.selected_shape().is_some());
            assert!(
                active_obj_kinds <= 1,
                "[{step}] 画布对象焦点必须互斥，实际同时激活 {active_obj_kinds} 类"
            );

            // 2) 单一非 AI 侧边栏槽位不变量
            assert_eq!(
                app.active_non_ai_sidebar(),
                expected_sidebar,
                "[{step}] active_non_ai_sidebar 不匹配"
            );
            let open_slots: Vec<RightSidebarSlot> = all_slots
                .iter()
                .copied()
                .filter(|&s| app.is_non_ai_sidebar_open(s))
                .collect();
            assert_eq!(
                open_slots,
                expected_sidebar.into_iter().collect::<Vec<_>>(),
                "[{step}] 全部 7 类侧边栏开关必须与单一槽位 1:1 对齐"
            );

            // 3) CenterChromeKey 完整同步焦点与侧边栏槽位
            let ck = app.center_chrome_key();
            assert_eq!(ck.canvas_focus, expected_focus.key(), "[{step}] CenterChromeKey.canvas_focus 脱节");
            assert_eq!(ck.non_ai_sidebar, expected_sidebar, "[{step}] CenterChromeKey.non_ai_sidebar 脱节");

            // 4) 上下文 Ribbon 可见性与当前激活页签合法性
            let visible_tabs: Vec<&str> = all_ctx_tabs
                .iter()
                .copied()
                .filter(|&id| crate::ribbon::ui::context_tab_visible(app, id))
                .collect();
            assert_eq!(visible_tabs, expected_tabs, "[{step}] 上下文 Ribbon 页签可见性不匹配");
            if app.chrome.ribbon_tab >= 100 {
                let cur_set = match app.chrome.ribbon_tab {
                    100 => "TabSetTableTools",
                    101 => "TabSetChartTools",
                    102 => "TabSetSparklineTools",
                    103 => "TabSetPivotAnalyze",
                    104 => "TabSetPivotDesign",
                    105 => "TabSetDrawingTools",
                    other => panic!("[{step}] 非法上下文页签编号 {other}"),
                };
                assert!(
                    crate::ribbon::ui::context_tab_visible(app, cur_set),
                    "[{step}] 当前激活上下文页签 {cur_set} 不可见"
                );
            }
        };

        let click_pos = |app: &mut SheetApp,
                         run_frame: &mut dyn FnMut(
                             &mut SheetApp,
                             Vec<egui::Event>,
                             egui::Modifiers,
                         ) -> egui::FullOutput,
                         pt: Pos2,
                         jitter: Vec2,
                         modifiers: egui::Modifiers|
         -> egui::FullOutput {
            let _ = run_frame(app, vec![egui::Event::PointerMoved(pt)], modifiers);
            let _ = run_frame(
                app,
                vec![egui::Event::PointerButton {
                    pos: pt,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                }],
                modifiers,
            );
            let rel_pt = pt + jitter;
            if jitter.length_sq() > 0.0 {
                let _ = run_frame(app, vec![egui::Event::PointerMoved(rel_pt)], modifiers);
            }
            run_frame(
                app,
                vec![egui::Event::PointerButton {
                    pos: rel_pt,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers,
                }],
                modifiers,
            )
        };

        let cell_center = |app: &SheetApp, r: u32, c: u32| -> Pos2 {
            let (gx0, gy0, scale, _) = app
                .pivot_ui
                .last_grid_origin
                .expect("运行完整帧后应记录网格原点");
            let sh = app.wb.sheet(app.sheet_idx);
            let x = gx0 + (sh.cols.pos(c) + sh.cols.size(c) * 0.5) * scale;
            let y = gy0 + (sh.rows.pos(r) + sh.rows.size(r) * 0.5) * scale;
            egui::pos2(x, y)
        };

        // 预热帧以稳定网格坐标系
        let _ = run_full_frame(&mut app, vec![], egui::Modifiers::NONE);
        let _ = run_full_frame(&mut app, vec![], egui::Modifiers::NONE);

        let blank_cell = (prect.2 + 2, prect.1);
        let piv_cell_a = (prect.0 + 1, prect.1);
        let piv_cell_b = (prect.2, prect.1);

        // 步骤 1：普通空白格
        let pt = cell_center(&app, blank_cell.0, blank_cell.1);
        let _ = click_pos(
            &mut app,
            &mut run_full_frame,
            pt,
            Vec2::ZERO,
            egui::Modifiers::NONE,
        );
        assert_eq!(app.sel, blank_cell);
        assert_invariants(&app, "普通格", &CanvasFocus::Grid, None, &[]);

        // 步骤 2：普通格编辑中 -> 带 6px 微抖点击透视表单元格（提交编辑 + 进透视表 + 零滞后弹出字段侧栏）
        app.begin_edit(Some("财务核对".into()));
        let _ = run_full_frame(&mut app, vec![], egui::Modifiers::NONE);
        assert!(app.editing.is_some());
        app.app.multipass_nav_streak = 5;
        let pt = cell_center(&app, piv_cell_a.0, piv_cell_a.1);
        let out_pivot = click_pos(
            &mut app,
            &mut run_full_frame,
            pt,
            Vec2::new(6.0, 1.5),
            egui::Modifiers::NONE,
        );
        assert!(app.editing.is_none(), "微抖点击透视表应先提交普通格编辑");
        assert_eq!(
            app.wb.sheet(0).value(blank_cell.0, blank_cell.1),
            Value::Text("财务核对".into())
        );
        assert_eq!(app.sel, piv_cell_a);
        assert_eq!(
            app.app.multipass_nav_streak, 0,
            "进入透视表打开侧边栏必须触发 ImmediateDiscard 零滞后同步"
        );
        assert_eq!(app.pivot_ui.sidebar_dismissed_id, None);
        assert_invariants(
            &app,
            "编辑中微抖进透视表",
            &CanvasFocus::Grid,
            Some(RightSidebarSlot::PivotFields),
            &["TabSetPivotAnalyze", "TabSetPivotDesign"],
        );
        let mut pivot_texts = Vec::new();
        collect_texts(&out_pivot.shapes, &mut pivot_texts);
        assert!(
            pivot_texts.iter().any(|(t, _)| t.contains("透视表字段")),
            "透视表字段侧边栏必须在当帧零滞后渲染出标题"
        );

        // 步骤 3：透视表 -> 点击图表（Preempted 顶掉透视表侧栏且不写 dismissed）-> 打开 Chart Studio
        let chart_pt = {
            let (gx0, gy0, scale, _) = app
                .pivot_ui
                .last_grid_origin
                .expect("运行完整帧后应记录网格原点");
            let sh = app.wb.sheet(0);
            let x0 = gx0 + sh.cols.pos(chart_anchor.1) * scale;
            let x1 = gx0 + sh.cols.pos(chart_anchor.3) * scale;
            let y0 = gy0 + sh.rows.pos(chart_anchor.0) * scale;
            let y1 = gy0 + sh.rows.pos(chart_anchor.2) * scale;
            egui::pos2((x0 + x1) * 0.5, (y0 + y1) * 0.5)
        };
        app.chrome.ribbon_tab = 104; // 停在「透视表设计」时切到图表，应自动跳至 101
        app.app.multipass_nav_streak = 5;
        let _ = click_pos(
            &mut app,
            &mut run_full_frame,
            chart_pt,
            Vec2::ZERO,
            egui::Modifiers::NONE,
        );
        assert_eq!(app.app.multipass_nav_streak, 0, "切入图表焦点必须零滞后重绘");
        assert_eq!(app.chrome.ribbon_tab, 101, "离开透视表设计选中图表应立刻切换至图表工具");
        assert_eq!(
            app.pivot_ui.sidebar_dismissed_id, None,
            "图表对象顶掉透视表侧栏属于 Preempted，绝不能写入 sidebar_dismissed_id"
        );
        assert_invariants(
            &app,
            "透视表->图表",
            &CanvasFocus::Chart(0),
            None,
            &["TabSetChartTools"],
        );
        app.open_chart_studio_for_selected();
        let _ = run_full_frame(&mut app, vec![], egui::Modifiers::NONE);
        assert_invariants(
            &app,
            "图表->ChartStudio",
            &CanvasFocus::Chart(0),
            Some(RightSidebarSlot::ChartStudio),
            &["TabSetChartTools"],
        );

        // 步骤 4：图表 -> 点击形状（Preempted 顶掉 Chart Studio、自动切绘图工具）-> 打开 Shape Studio -> Shift 多选第二个形状
        let shape_center = |app: &SheetApp, idx: usize| -> Pos2 {
            let (gx0, gy0, scale, _) = app
                .pivot_ui
                .last_grid_origin
                .expect("运行完整帧后应记录网格原点");
            let sh = app.wb.sheet(0);
            let (x, y, w, h) = sh.textboxes[idx].rect_px(&sh.cols, &sh.rows);
            egui::pos2(gx0 + (x + w * 0.5) * scale, gy0 + (y + h * 0.5) * scale)
        };
        app.app.multipass_nav_streak = 5;
        let pt = shape_center(&app, 0);
        let _ = click_pos(
            &mut app,
            &mut run_full_frame,
            pt,
            Vec2::ZERO,
            egui::Modifiers::NONE,
        );
        assert_eq!(app.app.multipass_nav_streak, 0, "图表切到形状必须零滞后重绘");
        assert_eq!(app.chrome.ribbon_tab, 105, "图表页签下选中形状应立刻切换至绘图工具");
        assert_invariants(
            &app,
            "图表->形状",
            &CanvasFocus::shape_single(0),
            None,
            &["TabSetDrawingTools"],
        );
        app.tb_toggle_shape_studio();
        let _ = run_full_frame(&mut app, vec![], egui::Modifiers::NONE);
        assert_invariants(
            &app,
            "形状->ShapeStudio",
            &CanvasFocus::shape_single(0),
            Some(RightSidebarSlot::ShapeStudio),
            &["TabSetDrawingTools"],
        );
        // Shift+点击第二个形状：保留 ShapeStudio，单一焦点真源原子记录多选集合
        let pt = shape_center(&app, 1);
        let _ = click_pos(
            &mut app,
            &mut run_full_frame,
            pt,
            Vec2::ZERO,
            egui::Modifiers::SHIFT,
        );
        assert_invariants(
            &app,
            "形状多选",
            &CanvasFocus::Shape {
                primary: 1,
                selected: vec![0, 1],
            },
            Some(RightSidebarSlot::ShapeStudio),
            &["TabSetDrawingTools"],
        );

        // 步骤 5：形状 -> 空白格（含 4px 微抖）：必须清掉多选形状与 ShapeStudio，页签回退开始页
        app.app.multipass_nav_streak = 5;
        let pt = cell_center(&app, blank_cell.0, blank_cell.1);
        let _ = click_pos(
            &mut app,
            &mut run_full_frame,
            pt,
            Vec2::new(4.0, 1.0),
            egui::Modifiers::NONE,
        );
        assert_eq!(app.sel, blank_cell);
        assert_eq!(app.app.multipass_nav_streak, 0, "形状切回空白格必须零滞后重绘");
        assert_eq!(app.chrome.ribbon_tab, 1, "离开形状后绘图工具上下文页签应自动回退至开始");
        assert_invariants(&app, "形状->空白格", &CanvasFocus::Grid, None, &[]);

        // 步骤 6：空白格 -> 回到透视表：侧边栏零滞后重新弹出
        app.app.multipass_nav_streak = 5;
        let pt = cell_center(&app, piv_cell_a.0, piv_cell_a.1);
        let out_reenter = click_pos(
            &mut app,
            &mut run_full_frame,
            pt,
            Vec2::ZERO,
            egui::Modifiers::NONE,
        );
        assert_eq!(app.sel, piv_cell_a);
        assert_eq!(app.app.multipass_nav_streak, 0);
        assert_invariants(
            &app,
            "空白格->回到透视表",
            &CanvasFocus::Grid,
            Some(RightSidebarSlot::PivotFields),
            &["TabSetPivotAnalyze", "TabSetPivotDesign"],
        );

        // 步骤 7：在渲染画面中真实定位并点击透视表侧边栏右上角 `×` 按钮（UserDismiss + 当帧零滞后消失）
        let mut reenter_texts = Vec::new();
        collect_texts(&out_reenter.shapes, &mut reenter_texts);
        let hdr_pos = reenter_texts
            .iter()
            .find(|(t, _)| t.contains("透视表字段"))
            .map(|(_, p)| *p)
            .expect("透视表侧边栏标题应已渲染");
        // 面板贴右侧（outer right=8，header inner_margin.x=12，右侧 24×24 关闭按钮中心在 1440 - 8 - 12 - 12 = 1408）
        let close_x_pt = egui::pos2(1408.0, hdr_pos.y + 8.0);
        let out_close = click_pos(
            &mut app,
            &mut run_full_frame,
            close_x_pt,
            Vec2::ZERO,
            egui::Modifiers::NONE,
        );
        assert_eq!(app.sel, piv_cell_a, "点击侧边栏 × 关闭不得穿透到底层网格改选区");
        assert_eq!(
            app.pivot_ui.sidebar_dismissed_id,
            Some(pid),
            "手动点击透视表侧边栏 × 必须以 UserDismiss 写入单次抑制"
        );
        let mut close_texts = Vec::new();
        collect_texts(&out_close.shapes, &mut close_texts);
        assert!(
            !close_texts.iter().any(|(t, _)| t.contains("透视表字段")),
            "点击透视表侧边栏 × 必须在当帧通过 request_discard 零滞后消失，不得残影 1 帧"
        );
        assert_invariants(
            &app,
            "手动点×关闭透视表侧栏",
            &CanvasFocus::Grid,
            None,
            &["TabSetPivotAnalyze", "TabSetPivotDesign"],
        );
        // 留在同一透视表内点其他格：保持收起（尊重 UserDismiss）
        let pt = cell_center(&app, piv_cell_b.0, piv_cell_b.1);
        let _ = click_pos(
            &mut app,
            &mut run_full_frame,
            pt,
            Vec2::ZERO,
            egui::Modifiers::NONE,
        );
        assert_eq!(app.sel, piv_cell_b);
        assert_eq!(app.pivot_ui.sidebar_dismissed_id, Some(pid));
        assert_invariants(
            &app,
            "同透视表内切格保持抑制",
            &CanvasFocus::Grid,
            None,
            &["TabSetPivotAnalyze", "TabSetPivotDesign"],
        );

        // 步骤 8：离开透视表清除 UserDismiss，再重进透视表自动零滞后重新弹出
        let pt = cell_center(&app, blank_cell.0, blank_cell.1);
        let _ = click_pos(
            &mut app,
            &mut run_full_frame,
            pt,
            Vec2::ZERO,
            egui::Modifiers::NONE,
        );
        assert_eq!(app.pivot_ui.sidebar_dismissed_id, None, "离开透视表必须清除单次抑制");
        assert_invariants(&app, "离开透视表", &CanvasFocus::Grid, None, &[]);

        app.app.multipass_nav_streak = 5;
        let pt = cell_center(&app, piv_cell_a.0, piv_cell_a.1);
        let _ = click_pos(
            &mut app,
            &mut run_full_frame,
            pt,
            Vec2::ZERO,
            egui::Modifiers::NONE,
        );
        assert_eq!(app.app.multipass_nav_streak, 0);
        assert_invariants(
            &app,
            "离开后重进透视表",
            &CanvasFocus::Grid,
            Some(RightSidebarSlot::PivotFields),
            &["TabSetPivotAnalyze", "TabSetPivotDesign"],
        );

        // 步骤 9：切文档（打开新空白标签页）：彻底清空文档绑定侧边栏、焦点、透视抑制与上下文页签，零残留
        app.chrome.ribbon_tab = 103;
        app.open_in_new_tab(std::path::PathBuf::new());
        let _ = run_full_frame(&mut app, vec![], egui::Modifiers::NONE);
        assert_eq!(app.chrome.ribbon_tab, 1, "切到空白文档后上下文页签必须重置为开始");
        assert_eq!(app.pivot_ui.active_pivot_id, None);
        assert_eq!(app.pivot_ui.sidebar_dismissed_id, None);
        assert_invariants(&app, "切到新文档", &CanvasFocus::Grid, None, &[]);

        // 切回文档 0：光标仍在透视表上，应平滑恢复 PivotFields 且零残留旧图表/形状焦点
        app.switch_tab(0);
        let _ = run_full_frame(&mut app, vec![], egui::Modifiers::NONE);
        assert_invariants(
            &app,
            "切回原文档透视表",
            &CanvasFocus::Grid,
            Some(RightSidebarSlot::PivotFields),
            &["TabSetPivotAnalyze", "TabSetPivotDesign"],
        );
    }

    #[test]
    fn pivot_source_expand_cache_and_binary_search_tooltip_hit() {
        let _env = crate::test_env::TestEnv::new("track1-pivot-expand-cache-tooltip");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("区域"), formula: None });
            sh.set(0, 1, Cell { value: Value::text("金额"), formula: None });
            for r in 1..=4u32 {
                sh.set(r, 0, Cell { value: Value::text(format!("R{r}")), formula: None });
                sh.set(r, 1, Cell { value: Value::Number((r * 100) as f64), formula: None });
            }
        }
        let spec = PivotSpec2 {
            source: (0, 0, 4, 1),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new("缓存测试".into(), "Sheet1".into(), None, 0, (0, 4), spec);
        model.id = 77;
        model.options.auto_expand_source = true;
        model.options.auto_refresh = false;
        model.options.show_tooltips = true;
        let comp = compute_table_with_styles(app.wb.sheet(0), &app.wb.styles, &model);
        let rect = write_table_styled(
            &mut app.wb.sheets[0],
            &mut app.wb.styles,
            model.anchor,
            &comp,
            &model,
        );
        model.rect = rect;
        model.last_meta = comp.meta;
        model.last_source_rev = app.wb.sheet(0).cell_revision();
        app.wb.pivots.push(model);

        let run_hover = |app: &mut SheetApp, hover: Option<Pos2>| -> egui::FullOutput {
            let mut events = Vec::new();
            if let Some(p) = hover {
                events.push(egui::Event::PointerMoved(p));
            }
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
                events,
                ..Default::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
        };

        let _ = run_hover(&mut app, None);
        let first_cached = app.pivot_ui.source_expand_cache.get(&77).copied();
        assert!(first_cached.is_some(), "首次绘制应填充源表扩展探测缓存");
        assert_eq!(first_cached.unwrap().4, 0, "未新增行时 extra_rows 应为 0");

        // Append 2 new rows below source range -> rev changes and cache updates to extra_rows = 2
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(5, 0, Cell { value: Value::text("R5"), formula: None });
            sh.set(5, 1, Cell { value: Value::Number(500.0), formula: None });
            sh.set(6, 0, Cell { value: Value::text("R6"), formula: None });
            sh.set(6, 1, Cell { value: Value::Number(600.0), formula: None });
        }
        let _ = run_hover(&mut app, None);
        let updated_cached = app.pivot_ui.source_expand_cache.get(&77).copied().unwrap();
        assert_eq!(updated_cached.4, 2, "源表新增 2 行后扩展缓存必须更新为 2");

        // Hover over data cell (row 1, col 5) of pivot -> verify negative controls first, then hover popup
        let (gx0, gy0, scale, _) = app.pivot_ui.last_grid_origin.expect("last_grid_origin");
        let (cols, rows) = app.view_axes();
        let data_r = app.wb.pivots[0].rect.0
            + app.wb.pivots[0].last_meta.page_filter_rows
            + app.wb.pivots[0].last_meta.header_rows;
        let data_c = app.wb.pivots[0].rect.1 + app.wb.pivots[0].last_meta.row_label_cols;
        let pt = Pos2::new(
            gx0 + (cols.pos(data_c) + cols.size(data_c) * 0.5) * scale,
            gy0 + (rows.pos(data_r) + rows.size(data_r) * 0.5) * scale,
        );
        fn gather_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
            fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                    egui::Shape::Vec(v) => {
                        for inner in v {
                            walk(inner, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for s in shapes {
                walk(&s.shape, &mut out);
            }
            out
        }
        let is_pivot_tooltip_text = |t: &str| {
            t.contains("金额") && t.contains("100") && t.contains("行:") && t.contains("区域") && t.contains("R1")
        };

        // Negative control 1: no hover pointer -> tooltip popup text must be absent
        let out_no_hover = run_hover(&mut app, None);
        let texts_no_hover = gather_texts(&out_no_hover.shapes);
        assert!(
            !texts_no_hover.iter().any(|t| is_pivot_tooltip_text(t) || t.contains("行: 区域")),
            "未悬停时不应渲染透视悬停提示框：{texts_no_hover:?}"
        );

        // Negative control 2: hovering over data cell with show_tooltips=false -> tooltip popup must stay absent
        app.wb.pivots[0].options.show_tooltips = false;
        let _ = run_hover(&mut app, Some(pt));
        let out_disabled = run_hover(&mut app, Some(pt));
        let texts_disabled = gather_texts(&out_disabled.shapes);
        assert!(
            !texts_disabled.iter().any(|t| is_pivot_tooltip_text(t) || t.contains("行: 区域")),
            "关闭 show_tooltips 时即使悬停数据格也不得渲染提示框：{texts_disabled:?}"
        );

        // Positive case: enable show_tooltips and hover until popup renders; assert newly added popup text
        // contains field name, value 100, AND hierarchy path ("行: 区域: R1")
        app.wb.pivots[0].options.show_tooltips = true;
        let mut hover_texts = Vec::new();
        let mut added_popup_texts = Vec::new();
        for _ in 0..4 {
            let out = run_hover(&mut app, Some(pt));
            hover_texts = gather_texts(&out.shapes);
            added_popup_texts = hover_texts
                .iter()
                .filter(|t| !texts_no_hover.contains(t) && !texts_disabled.contains(t))
                .cloned()
                .collect();
            if added_popup_texts.iter().any(|t| is_pivot_tooltip_text(t)) {
                break;
            }
        }
        assert!(
            added_popup_texts.iter().any(|t| is_pivot_tooltip_text(t)),
            "悬停透视数据格后新增提示框文本必须同时包含字段名「金额」、数值「100」与层级路径「行: 区域: R1」，新增文本：{added_popup_texts:?}，全部文本：{hover_texts:?}"
        );
        assert!(
            ctx.memory(|m| m.area_rect(egui::Id::new(("pivot_cell_tooltip", 77u64)))).is_some(),
            "透视悬停提示 Area 必须实际完成渲染"
        );
    }

    #[test]
    fn f48_visible_auto_refresh_respects_200ms_debounce_and_solo_uses_coord_only_diff() {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("Region"), formula: None });
            sh.set(0, 1, Cell { value: Value::text("Sales"), formula: None });
            sh.set(1, 0, Cell { value: Value::text("East"), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(100.0), formula: None });
            sh.set(2, 0, Cell { value: Value::text("West"), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(200.0), formula: None });
        }
        let mut model = PivotTableModel::new(
            "AutoDeb".into(),
            app.wb.sheet(0).name.clone(),
            Some(app.wb.sheet(0).identity),
            0,
            (0, 4),
            PivotSpec2 {
                source: (0, 0, 2, 1),
                rows: vec![AxisField::plain(0)],
                cols: vec![],
                filters: vec![],
                values: vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: Default::default(),
            },
        );
        model.id = 88;
        model.options.auto_refresh = true;
        model.ensure_ext_synced();
        let computed = compute_table(app.wb.sheet(0), &model);
        model.rect = write_table_styled(
            &mut app.wb.sheets[0],
            &mut app.wb.styles,
            model.anchor,
            &computed,
            &model,
        );
        model.last_meta = computed.meta;
        model.last_meta.rect = model.rect;
        model.last_source_rev = app.wb.sheet(0).cell_revision();
        let grand_row = model.rect.2;
        let grand_col = model.rect.3;
        app.wb.pivots.push(model);

        // Formula referencing the pivot grand total cell must recalculate via RecalcScope::Cells.
        let formula_ref = format!("={}*10", sheetcore::cell_name(grand_row, grand_col));
        app.wb.sheet_mut(0).set(
            0,
            8,
            Cell { value: Value::Number(3000.0), formula: Some(formula_ref.into()) },
        );
        app.wb.pivots[0].last_source_rev = app.wb.sheet(0).cell_revision();
        assert_eq!(app.wb.sheet(0).value(grand_row, grand_col), Value::Number(300.0));

        // Edit source cell and mark recent edit activity within the 200ms debounce window.
        app.wb.sheet_mut(0).set(1, 1, Cell { value: Value::Number(400.0), formula: None });
        app.tasks.last_edit = Some(std::time::Instant::now());

        let run_frame = |app: &mut SheetApp| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
                ..Default::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
        };

        // Visible same-sheet auto_refresh pivot MUST NOT bypass the 200ms debounce on first frame.
        let _ = run_frame(&mut app);
        assert_eq!(
            app.wb.sheet(0).value(grand_row, grand_col),
            Value::Number(300.0),
            "draw_pivot_overlays must not bypass 200ms debounce during active typing/editing"
        );

        // Once 200ms debounce has elapsed, the unified tick_pivot_auto_refresh refreshes it using
        // the solo coordinate-only path (0 full CellDelta builds) AND still recalculates dependents.
        app.tasks.last_edit = Some(std::time::Instant::now() - std::time::Duration::from_millis(250));
        let full_before = UI_PIVOT_FULL_DELTAS_BUILT.with(|c| c.get());
        let coord_before = UI_PIVOT_COORD_DIFFS_BUILT.with(|c| c.get());
        let _ = run_frame(&mut app);
        assert_eq!(app.wb.sheet(0).value(grand_row, grand_col), Value::Number(600.0));
        assert_eq!(
            app.wb.sheet(0).value(0, 8),
            Value::Number(6000.0),
            "dependent formula referencing pivot cell must still recalc via RecalcScope::Cells"
        );
        assert_eq!(
            UI_PIVOT_FULL_DELTAS_BUILT.with(|c| c.get()),
            full_before,
            "solo !record_undo auto-refresh must not construct full CellDelta vec"
        );
        assert_eq!(
            UI_PIVOT_COORD_DIFFS_BUILT.with(|c| c.get()),
            coord_before + 1,
            "solo !record_undo auto-refresh must use coordinate-only diff"
        );
    }

    #[test]
    fn f48_background_pivot_refresh_prepares_writeback_and_deltas_off_ui_with_undo_parity() {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(Sheet::new("Report"));
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("Cat"), formula: None });
            sh.set(0, 1, Cell { value: Value::text("Val"), formula: None });
            // Populate > 8,000 row span to force background worker path.
            for r in 1..=8_100u32 {
                let cat = if r % 2 == 0 { "A" } else { "B" };
                sh.set(r, 0, Cell { value: Value::text(cat), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(1.0), formula: None });
            }
        }
        let mut model = PivotTableModel::new(
            "BigBg".into(),
            app.wb.sheet(0).name.clone(),
            Some(app.wb.sheet(0).identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 8_100, 1),
                rows: vec![AxisField::plain(0)],
                cols: vec![],
                filters: vec![],
                values: vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: Default::default(),
            },
        );
        model.id = 99;
        model.ensure_ext_synced();
        let comp0 = compute_table(app.wb.sheet(0), &model);
        model.rect = write_table_styled(
            &mut app.wb.sheets[1],
            &mut app.wb.styles,
            model.anchor,
            &comp0,
            &model,
        );
        model.last_meta = comp0.meta;
        model.last_meta.rect = model.rect;
        model.last_source_rev = app.wb.sheet(0).cell_revision();
        let grand_r = model.rect.2;
        let grand_c = model.rect.3;
        app.wb.pivots.push(model);
        assert_eq!(app.wb.sheet(1).value(grand_r, grand_c), Value::Number(8100.0));

        // Modify source and trigger undoable background refresh.
        app.wb.sheet_mut(0).set(1, 1, Cell { value: Value::Number(101.0), formula: None });
        let adopted_before = BG_PIVOT_PREPARED_ADOPTED.with(|c| c.get());
        let ui_full_before = UI_PIVOT_FULL_DELTAS_BUILT.with(|c| c.get());
        assert!(app.recompute_pivot_by_id_checked(99, "后台刷新", true));
        assert!(app.pivot_ui.bg_rx.is_some(), "row_span > 8000 must run in background");
        app.finish_pivot_refreshes_before_park();

        assert_eq!(app.wb.sheet(1).value(grand_r, grand_c), Value::Number(8200.0));
        assert_eq!(
            BG_PIVOT_PREPARED_ADOPTED.with(|c| c.get()),
            adopted_before + 1,
            "UI must adopt background-prepared writeback + deltas in O(1)"
        );
        assert_eq!(
            UI_PIVOT_FULL_DELTAS_BUILT.with(|c| c.get()),
            ui_full_before,
            "UI must not rebuild deltas when background writeback is adopted"
        );

        // Undo must cleanly restore the prior pivot cell value using the background-built deltas.
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(1).value(grand_r, grand_c), Value::Number(8100.0));
    }

    #[test]
    fn ocr_h11_pivot_chart_quoting_and_multilevel_cat_ref() {
        // Complete Excel sheet quoting in format_pivot_chart_source:
        assert_eq!(format_pivot_chart_source("", "Report", "Pivot1"), "[]Report!Pivot1");
        assert_eq!(format_pivot_chart_source("", "2025Sales", "Pivot1"), "'[]2025Sales'!Pivot1");
        assert_eq!(format_pivot_chart_source("", "Sales-Q1", "Pivot1"), "'[]Sales-Q1'!Pivot1");
        assert_eq!(format_pivot_chart_source("", "A1", "Pivot1"), "'[]A1'!Pivot1");
        assert_eq!(format_pivot_chart_source("", "R1C1", "Pivot1"), "'[]R1C1'!Pivot1");
        assert_eq!(format_pivot_chart_source("", "Q1'25", "Pivot1"), "'[]Q1''25'!Pivot1");

        // Multi-level row_label_cols > 1 emits multi-column cat_ref (triggering <c:multiLvlStrRef> on save).
        let mut sh = Sheet::new("Report");
        sh.set(0, 0, Cell { value: Value::text("Region"), formula: None });
        sh.set(0, 1, Cell { value: Value::text("Item"), formula: None });
        sh.set(0, 2, Cell { value: Value::text("Sales"), formula: None });
        sh.set(1, 0, Cell { value: Value::text("East"), formula: None });
        sh.set(1, 1, Cell { value: Value::text("Apple"), formula: None });
        sh.set(1, 2, Cell { value: Value::Number(10.0), formula: None });
        sh.set(2, 0, Cell { value: Value::text("East"), formula: None });
        sh.set(2, 1, Cell { value: Value::text("Pear"), formula: None });
        sh.set(2, 2, Cell { value: Value::Number(20.0), formula: None });

        let mut model = PivotTableModel::new(
            "MultiLvl".into(),
            "Report".into(),
            None,
            0,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 2, 2),
                rows: vec![AxisField::plain(0), AxisField::plain(1)],
                cols: vec![],
                filters: vec![],
                values: vec![ValueField {
                    col: 2,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: Default::default(),
            },
        );
        model.rect = (0, 0, 2, 2);
        model.last_meta.row_label_cols = 2;
        model.last_meta.row_kinds = vec![
            PivotRowKind::Header,
            PivotRowKind::Detail,
            PivotRowKind::Detail,
        ];
        model.last_meta.col_is_grand_total = vec![false, false, false];
        model.last_meta.col_is_subtotal = vec![false, false, false];
        let styles = sheetcore::Workbook::new_blank().styles;
        let ch = pivot_chart(
            &model,
            &sh,
            &styles,
            sheetcore::model::DateSystem::D1900,
            sheetcore::charts::ChartKind::Column,
        )
        .expect("multi-level pivot_chart");
        assert_eq!(ch.series[0].cats, vec!["East Apple", "East Pear"]);
        assert_eq!(ch.series[0].cat_ref, "'Report'!$A$2:$B$3");
        let xml = sheetcore::chart_write::chart_xml_for_test(&ch);
        assert!(xml.contains("<c:multiLvlStrRef>"), "multi-level pivot chart must emit multiLvlStrRef:\n{xml}");
    }
}

#[cfg(test)]
mod m5p2b_s_view;

#[cfg(test)]
mod m5p2c_q;

#[cfg(test)]
mod m5p3b_tests {
    use super::*;
    use super::refresh_tests::{number, report_app, text};
    use crate::test_env::TestEnv;

    #[test]
    fn m5p3b_1585_slicer_async_refresh_cleans_evicted_keys_from_latest_map() {
        let env = TestEnv::new("m5p3b-1585-slicer-latest-leak");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);

        let mut app = report_app(false);
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.backup_enabled = false;

        for row in 2..=8_001u32 {
            app.wb.sheets[0].set(row, 0, text("North"));
            app.wb.sheets[0].set(row, 1, number(5.0_f64));
        }
        {
            let p = &mut app.wb.pivots[0];
            p.spec.source.2 = 8_001;
            p.options.auto_expand_source = true;
            p.options.slicers.push(PivotSlicerSpec {
                id: next_pivot_id(),
                col: 0,
                title: "Region".into(),
                pos: [100.0_f32, 120.0_f32],
                width: 230.0_f32,
                height: 220.0_f32,
                columns: 2,
                ..Default::default()
            });
            p.ensure_ext_synced();
        }

        let draw_slicer = |a: &mut SheetApp| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(1260.0_f32, 900.0_f32),
                    )),
                    ..Default::default()
                },
                |c| a.draw_modern_pivot_slicers(c),
            );
        };
        let wait_bg = |a: &mut SheetApp| {
            for _ in 0..1_000 {
                a.poll_bg_distinct_items();
                if a.pivot_ui.bg_distinct_in_flight.is_empty() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(
                a.pivot_ui.bg_distinct_in_flight.is_empty(),
                "background distinct-items scan did not settle"
            );
        };
        let latest_len = |a: &SheetApp| -> usize {
            a.pivot_ui
                .bg_distinct_latest
                .as_ref()
                .map_or(0, |m| m.lock().unwrap().len())
        };

        // Drive 67 distinct >8000-row source ranges (exceeding DISTINCT_ITEMS_CACHE_MAX_ENTRIES=64).
        for i in 0..=66u32 {
            if i > 0 {
                let r = 8_001 + i;
                app.wb.sheets[0].set(r, 0, text("North"));
                app.wb.sheets[0].set(r, 1, number(10.0_f64));
            }
            app.refresh_pivots_modern(true);
            app.finish_pivot_refreshes_before_park();
            draw_slicer(&mut app);
            wait_bg(&mut app);
        }

        assert!(
            app.pivot_ui.distinct_items_cache.len() <= DISTINCT_ITEMS_CACHE_MAX_ENTRIES,
            "cache must respect entry cap"
        );
        assert_eq!(
            latest_len(&app),
            0,
            "evicted/completed source keys must not linger in bg_distinct_latest (cache={}, latest={})",
            app.pivot_ui.distinct_items_cache.len(),
            latest_len(&app)
        );

        // Interleaved old/new revisions for the same source key must keep newest items and clean up latest map.
        app.wb.sheets[0].set(2, 0, text("East"));
        draw_slicer(&mut app);
        app.wb.sheets[0].set(3, 0, text("West"));
        draw_slicer(&mut app);
        wait_bg(&mut app);
        assert_eq!(
            latest_len(&app),
            0,
            "interleaved slicer refresh must remove completed key from bg_distinct_latest"
        );
        let src = app.wb.pivots[0].spec.source;
        let items = app.distinct_items_for_slicer(&ctx, Some(0), src, 0, &GroupBy::None);
        assert!(
            items.items.iter().any(|it| it.label == "West")
                && items.items.iter().any(|it| it.label == "East"),
            "latest revision items must be retained after interleaved refresh"
        );

        // Clearing cache on document switch leaves all maps empty.
        app.pivot_ui.clear_distinct_items_cache();
        assert!(app.pivot_ui.distinct_items_cache.is_empty());
        assert!(app.pivot_ui.bg_distinct_in_flight.is_empty());
        assert_eq!(latest_len(&app), 0);
    }
}
