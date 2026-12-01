//! 现代化数据透视表 UI 引擎：
//! - 创建向导（智能推荐预设 + 无需预选自动探测数据源 + 默认当前工作表放置 + 表格拾取 + 跨表支持）
//! - 右侧可停靠「数据透视表字段」侧边栏（字段搜索、类型徽标、悬停统计画像、真实鼠标拖拽四宫格、实时刷新）
//! - 格内数据条（Sparkbar）、异常高亮、展开/折叠 `[+]/[-]`、格内 `▾` 筛选排序弹窗、源数据变动浮标提示
//! - 双击任意数据/小计/总计格下钻明细生成新表
//! - 现代卡片式多字段多列按钮切片器（即点即刷）
//! - 全流程可撤销/重做（不清空历史撤销栈）

#[path = "pivot_desktop.rs"]
mod desktop;
mod output;
#[cfg(test)]
mod refresh_tests;
pub(crate) use output::validate_output;
use crate::{cell_name, theme, ui_kit, SheetApp};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::model::{Cell, Sheet, Value};
use sheetcore::pivot::{Agg, GroupBy};
use sheetcore::pivot_engine::{
    compute_table, compute_table_with_styles, detect_expanded_source_excluding,
    distinct_field_items_with_styles, distinct_field_values, drill_down_row_indices, next_pivot_id,
    pivot_item_matches_query, profile_source_fields, suggest_presets, write_table_styled,
    AxisFieldExt, ComputedPivot, DistinctFieldItem, FieldKind, FieldProfile, FieldSortMode,
    PivotFilterTarget, PivotGridMeta, PivotPreset, PivotRowKind, PivotSlicerSpec, PivotStyleTheme,
    PivotTableModel, ReportLayout, SubtotalPos, TopNFilter, TopNKind, ValueFieldExt,
};
use sheetcore::pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::pivot_parse::parse_a1_range;
use sheetcore::undo::{CellDelta, PivotUndoEdit};

fn pivot_chart(
    model: &PivotTableModel,
    sheet: &sheetcore::model::Sheet,
    kind: sheetcore::charts::ChartKind,
) -> Option<sheetcore::charts::Chart> {
    let meta = &model.last_meta;
    let header = meta
        .row_kinds
        .iter()
        .position(|k| {
            matches!(
                k,
                PivotRowKind::Detail | PivotRowKind::Subtotal(_) | PivotRowKind::GrandTotal
            )
        })?
        .checked_sub(1)?;
    let rect = (
        model.rect.0 + header as u32,
        model.rect.1 + meta.row_label_cols.saturating_sub(1),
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
    (rect.2 > rect.0 && rect.3 > rect.1).then(|| {
        sheetcore::chart_write::chart_from_selection(sheet, &sheet.name, rect, &model.name, kind)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PivotZone {
    Filter,
    Col,
    Row,
    Value,
}

#[derive(Clone, Debug)]
pub(crate) enum PivotDragSource {
    FieldList(u32),
    Zone(PivotZone, usize),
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
    pub source_sheet_idx: usize,
    pub source_sheet_name: String,
    pub source_rect: (u32, u32, u32, u32),
    pub source_text: String,
    pub has_source: bool,
    pub dest_new_sheet: bool,
    pub dest_sheet_idx: usize,
    pub dest_cell_text: String,
    pub dest_cell_manual: bool,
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
}

#[derive(Clone, Debug)]
pub(crate) struct PivotFilterPopupState {
    pub pivot_id: u64,
    pub target: PivotFilterTarget,
    pub anchor_pos: Pos2,
    pub search: String,
    pub items: Vec<DistinctFieldItem>,
    pub selected: std::collections::HashSet<String>,
    pub top_n_draft: Option<TopNFilter>,
    pub top_n_input: String,
    pub last_scroll_y: f32,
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
        distinct_items: Vec<DistinctFieldItem>,
    },
    Filter {
        pivot_id: u64,
        filter_idx: usize,
        selected: std::collections::HashSet<String>,
        search: String,
        distinct_items: Vec<DistinctFieldItem>,
    },
}

pub(crate) struct BgModelPivotDone {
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
    pub pivots_before: Vec<PivotTableModel>,
}

struct QueuedPivotRefresh {
    document: u64,
    id: u64,
    label: String,
    record_undo: bool,
    before: Option<PivotTableModel>,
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
}

#[derive(Clone, Debug)]
pub(crate) struct PivotOptionsDraft {
    pub pivot_id: u64,
    pub model: PivotTableModel,
    pub source_sheet_idx: usize,
    pub err_enabled: bool,
    pub err_txt: String,
    pub error_msg: Option<String>,
}

#[derive(Default)]
pub(crate) struct PivotUiState {
    desktop: desktop::DesktopState,
    pub sidebar_open: bool,
    pub sidebar_pinned: bool,
    pub sidebar_dismissed_id: Option<u64>,
    pub active_pivot_id: Option<u64>,
    pub create_wizard: Option<PivotCreateWizard>,
    pub change_source: Option<PivotChangeSourceDialog>,
    pub field_search: String,
    pub drag: Option<PivotDragPayload>,
    pub field_settings: Option<FieldSettingsPopup>,
    pub grid_filter: Option<PivotFilterPopupState>,
    pub options_pivot_id: Option<u64>,
    pub options_draft: Option<PivotOptionsDraft>,
    pub new_calc_field_name: String,
    pub new_calc_field_formula: String,
    pub new_calc_item_name: String,
    pub new_calc_item_expr: String,
    pub source_range_edit: String,
    pub slicer_picker_pivot_id: Option<u64>,
    pub slicer_picker_checked: Vec<u32>,
    pub timeline_picker: bool,
    pub profiles_cache: Option<(u64, u64, u64, (u32, u32, u32, u32), Vec<FieldProfile>)>,
    /// 去重字段项缓存（切片器与值字段设置共用，避免每帧 60fps 全表重扫）
    pub distinct_items_cache: std::collections::HashMap<
        (u64, u64, u64, (u32, u32, u32, u32), u32, String),
        Vec<DistinctFieldItem>,
    >,
    /// 本帧表内透视表交互覆盖层（[+]/[-]、▾、刷新浮标）命中矩形，用于阻止网格点击穿透与公式取引用
    pub overlay_hit_rects: Vec<Rect>,
    /// 记录网格筛选弹窗因点击外部关闭时的帧号，防止同一点击松手时立即重新打开
    pub grid_filter_closed_pass: u64,
    /// 时间线滑块拖动草稿：(pivot_id, slicer_id) -> (lo, hi)
    pub timeline_drag_draft: std::collections::HashMap<(u64, u64), (usize, usize)>,
    pub bg_rx: Option<std::sync::mpsc::Receiver<BgModelPivotDone>>,
    queued_refreshes: std::collections::VecDeque<QueuedPivotRefresh>,
    pub(super) save_after_refresh: Option<(u64, bool, Option<crate::document_sign_ui::SignatureChoice>)>,
    pub last_auto_check_rev: std::collections::HashMap<u64, u64>,
    /// 修改透视表规格前捕获的 `wb.pivots` 快照，保证 `Ctrl+Z` 精确还原所有选项/字段改动
    pub pending_undo_pivots_before: Option<Vec<PivotTableModel>>,
}

impl PivotUiState {
    /// 切换工作簿标签页或打开新文档时清理所有跨文档临时透视表弹窗、草稿与缓存。
    pub(crate) fn clear_transient_on_doc_switch(&mut self) {
        self.sidebar_open = false;
        self.sidebar_pinned = false;
        self.sidebar_dismissed_id = None;
        self.active_pivot_id = None;
        self.create_wizard = None;
        self.change_source = None;
        self.field_search.clear();
        self.drag = None;
        self.field_settings = None;
        self.grid_filter = None;
        self.options_pivot_id = None;
        self.options_draft = None;
        self.slicer_picker_pivot_id = None;
        self.slicer_picker_checked.clear();
        self.profiles_cache = None;
        self.distinct_items_cache.clear();
        self.overlay_hit_rects.clear();
        self.timeline_drag_draft.clear();
        self.pending_undo_pivots_before = None;
    }
}

const NUMBER_FORMAT_PRESETS: &[(&str, &str)] = &[
    ("自动（推荐）", ""),
    ("整数千分位 (1,234)", "#,##0"),
    ("两位小数 (1,234.56)", "#,##0.00"),
    ("人民币 (¥1,234.56)", "¥#,##0.00"),
    ("百分比 (12.3%)", "0.0%"),
    ("两位百分比 (12.34%)", "0.00%"),
    ("万元显示", "0.00\"万\""),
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

    pub(crate) fn active_pivot_index(&self) -> Option<usize> {
        if let Some(i) = self.pivot_at_sel() {
            return Some(i);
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
        let mut rects: Vec<(u32, u32, u32, u32)> = self
            .wb
            .pivots
            .iter()
            .filter(|p| p.target_sheet == sheet_idx)
            .map(|p| p.rect)
            .collect();
        if let Some(sh) = self.wb.sheets.get(sheet_idx) {
            let sid = sh.identity;
            for ep in &self.wb.external_pivots {
                if ep.sheet_id == sid {
                    rects.push(ep.rect);
                }
            }
        }
        rects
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

    fn profiles_for_pivot(&mut self, model: &PivotTableModel) -> Vec<FieldProfile> {
        let Some(si) = self.source_sheet_index_of(model) else {
            return Vec::new();
        };
        let sheet_id = self.wb.sheets[si].identity;
        let rev = self.wb.sheets[si].cell_revision();
        let src = model.spec.source;
        if let Some((uid, cached_sid, cached_rev, cached_src, profs)) = &self.pivot_ui.profiles_cache
            && *uid == self.doc_uid
            && *cached_sid == sheet_id
            && *cached_rev == rev
            && *cached_src == src
        {
            return profs.clone();
        }
        let profs = profile_source_fields(&self.wb.sheets[si], &self.wb.styles, src);
        self.pivot_ui.profiles_cache = Some((self.doc_uid, sheet_id, rev, src, profs.clone()));
        profs
    }

    fn field_header_name(&self, model: &PivotTableModel, col: u32) -> String {
        if let Some(si) = self.source_sheet_index_of(model) {
            let s = self.wb.display_cell(si, model.spec.source.0, col);
            if !s.is_empty() {
                return s;
            }
        }
        sheetcore::model::col_label(col)
    }

    /// 打开现代化「创建数据透视表」向导（无需预选自动识别数据源、默认放置在当前工作表、支持表格拾取与跨表）。
    pub(crate) fn open_pivot_create_wizard(&mut self, explicit_rect: Option<(u32, u32, u32, u32)>) {
        if self.edit_blocked() {
            return;
        }
        let cur_sheet_idx = self.sheet_idx;
        let sel_rect = self.sel_rect();
        let detected = detect_pivot_source(&self.wb, cur_sheet_idx, explicit_rect, sel_rect, self.sel);

        let (source_sheet_idx, source_rect, source_text, has_source, profiles, presets) =
            if let Some((si, rect)) = detected {
                let sh = self.wb.sheet(si);
                let profiles = profile_source_fields(sh, &self.wb.styles, rect);
                let presets = suggest_presets(rect, &profiles);
                let source_text = format!(
                    "{}:{}",
                    cell_name(rect.0, rect.1),
                    cell_name(rect.2, rect.3)
                );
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
        let (est_h, est_w) = if has_source {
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
            source_sheet_idx,
            source_sheet_name,
            source_rect,
            source_text,
            has_source,
            dest_new_sheet: false,
            dest_sheet_idx: cur_sheet_idx,
            dest_cell_text,
            dest_cell_manual: false,
            profiles,
            presets,
            selected_preset: default_preset,
            auto_expand: true,
            auto_refresh: true,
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
        });
    }

    fn sync_pivot_wizard_source(&self, wiz: &mut PivotCreateWizard, keep_preset_if_selected: bool) {
        wiz.error_msg = None;
        match parse_pivot_source_text(&self.wb, wiz.source_sheet_idx, &wiz.source_text) {
            Ok((si, rect)) => {
                let sheet_changed = wiz.source_sheet_idx != si;
                let changed = !wiz.has_source || sheet_changed || wiz.source_rect != rect;
                wiz.source_sheet_idx = si;
                wiz.source_sheet_name = self.wb.sheet(si).name.clone();
                wiz.source_rect = rect;
                wiz.has_source = true;
                if changed {
                    let sh = self.wb.sheet(si);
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
        let (est_h, est_w) = if wiz.has_source {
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
            let exists_p = self.wb.pivots.iter().any(|p| p.name == cand);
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
        let (src_idx, src_rect) =
            parse_pivot_source_text(&self.wb, wiz.source_sheet_idx, &wiz.source_text)?;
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
                Default::default(),
            )
        };
        opts.auto_expand_source = wiz.auto_expand;
        opts.auto_refresh = wiz.auto_refresh;
        spec.source = src_rect;

        let pivots_before = self.wb.pivots.clone();
        let removed_before = self.wb.pivots_removed_parts.clone();
        let focus_before = (self.sheet_idx, self.sel.0, self.sel.1);
        let pivot_name = self.next_unique_pivot_name("数据透视表");

        let dest_base_idx = wiz.dest_sheet_idx.min(self.wb.sheets.len().saturating_sub(1));
        let (target_sheet_idx, anchor, inserted_sheet_idx) = if wiz.dest_new_sheet {
            let new_idx = dest_base_idx + 1;
            let mut new_sh = Sheet::new(&pivot_name);
            new_sh.edited = true;
            sheetcore::sheet_ops::insert_sheet(&mut self.wb, new_idx, new_sh);
            (new_idx, (1u32, 0u32), Some(new_idx))
        } else {
            let (target_si, anc) = parse_pivot_dest_cell(&self.wb, dest_base_idx, &wiz.dest_cell_text)?;
            (target_si, anc, None)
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
        model.ensure_ext_synced();
        model.last_source_rev = src_rev;

        // 计算并写入样式化网格
        let resolved_src_idx = self.source_sheet_index_of(&model).unwrap_or(src_idx);
        let computed = computed.unwrap_or_else(|| {
            let src = &self.wb.sheets[resolved_src_idx];
            sheetcore::formula::with_date_system(self.wb.date_system, || {
                compute_table_with_styles(src, &self.wb.styles, &model)
            })
        });

        let mut deltas = Vec::new();
        let mut col_widths = Vec::new();
        let rev_before_write = self.wb.sheets[target_sheet_idx].cell_revision();
        let rect = if inserted_sheet_idx.is_some() {
            let target_sh = &mut self.wb.sheets[target_sheet_idx];
            if model.spec.rows.is_empty()
                && model.spec.cols.is_empty()
                && model.spec.values.is_empty()
            {
                // 空白透视表占位提示框（仿 Excel 空白透视表）
                Self::write_empty_pivot_placeholder(target_sh, &mut self.wb.styles, anchor, &model.name)
            } else {
                write_table_styled(target_sh, &mut self.wb.styles, anchor, &computed, &model)
            }
        } else {
            let est_rect = if model.spec.rows.is_empty()
                && model.spec.cols.is_empty()
                && model.spec.values.is_empty()
            {
                (
                    anchor.0,
                    anchor.1,
                    anchor.0.saturating_add(3),
                    anchor.1.saturating_add(2),
                )
            } else {
                computed.meta.rect
            };
            let same_sheet_source = (target_sheet_idx == resolved_src_idx).then_some(src_rect);
            validate_output(&self.wb, target_sheet_idx, est_rect, same_sheet_source, None)?;
            let before_cells = capture_rect_cells(&self.wb.sheets[target_sheet_idx], est_rect);
            let before_widths = capture_col_widths(&self.wb.sheets[target_sheet_idx], est_rect.1, est_rect.3);
            let out_r = if model.spec.rows.is_empty()
                && model.spec.cols.is_empty()
                && model.spec.values.is_empty()
            {
                Self::write_empty_pivot_placeholder(
                    &mut self.wb.sheets[target_sheet_idx],
                    &mut self.wb.styles,
                    anchor,
                    &model.name,
                )
            } else {
                write_table_styled(
                    &mut self.wb.sheets[target_sheet_idx],
                    &mut self.wb.styles,
                    anchor,
                    &computed,
                    &model,
                )
            };
            let full_r = union_rect(est_rect, out_r);
            deltas = build_rect_deltas(
                target_sheet_idx,
                &before_cells,
                &self.wb.sheets[target_sheet_idx],
                full_r,
            );
            col_widths = build_col_width_deltas(
                &before_widths,
                &self.wb.sheets[target_sheet_idx],
                full_r.1,
                full_r.3,
            );
            out_r
        };

        let rev_after_write = self.wb.sheets[target_sheet_idx].cell_revision();
        model.rect = rect;
        model.last_source_rev = if target_sheet_idx == resolved_src_idx {
            rev_after_write
        } else {
            src_rev
        };
        model.last_meta = computed.meta;
        model.last_meta.rect = rect;
        let new_id = model.id;
        self.wb.pivots.push(model);
        self.sync_same_sheet_pivot_revs_after_write(
            new_id,
            target_sheet_idx,
            rect,
            rev_before_write,
            rev_after_write,
        );
        let post_write_digests =
            self.capture_same_sheet_source_digests(target_sheet_idx, rev_after_write);

        let inserted_sheet = inserted_sheet_idx.map(|idx| (idx, self.wb.sheets[idx].clone()));
        self.commit_pivot_tx(
            format!("创建数据透视表「{pivot_name}」"),
            focus_before,
            PivotUndoEdit {
                target_sheet: target_sheet_idx,
                inserted_sheet,
                linked_charts: Vec::new(),
                deltas,
                col_widths,
                pivots_before,
                pivots_after: self.wb.pivots.clone(),
                removed_before,
                removed_after: self.wb.pivots_removed_parts.clone(),
            },
        );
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
        self.extra_sel.clear();
        self.ensure_visible();
        self.pivot_ui.active_pivot_id = Some(new_id);
        self.pivot_ui.sidebar_open = true;
        self.pivot_ui.sidebar_dismissed_id = None;
        self.ribbon_tab = 103; // 自动切到「透视表分析」上下文页签
        self.status = format!(
            "已创建数据透视表「{pivot_name}」（可在右侧拖拽字段实时调整，支持 Ctrl+Z 撤销）"
        );
        Ok(())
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
        sheet.cols.set(c0, 220.0);
        sheet.layout_dirty = true;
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

    pub(crate) fn recompute_pivot_by_id_checked(
        &mut self,
        pivot_id: u64,
        label: &str,
        record_undo: bool,
    ) -> bool {
        if self.pivot_ui.bg_rx.is_some() {
            let before = self.pivot_ui.pending_undo_pivots_before.take()
                .and_then(|models| models.into_iter().find(|p| p.id == pivot_id));
            self.pivot_ui.queued_refreshes.push_back(QueuedPivotRefresh {
                document: self.doc_uid, id: pivot_id, label: label.to_owned(), record_undo, before,
            });
            return true;
        }
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            return false;
        };
        self.wb.pivots[pidx].ensure_ext_synced();
        let Some(src_idx) = self.source_sheet_index_of(&self.wb.pivots[pidx]) else {
            self.status = format!("找不到透视表源工作表「{}」", self.wb.pivots[pidx].source_sheet);
            return false;
        };
        let pivots_before = self
            .pivot_ui
            .pending_undo_pivots_before
            .take()
            .unwrap_or_else(|| self.wb.pivots.clone());
        let mut model_snap = self.wb.pivots[pidx].clone();
        if model_snap.options.auto_expand_source {
            let excluded = self.excluded_pivot_rects_on_sheet(src_idx);
            if let Some(expanded) = detect_expanded_source_excluding(
                &self.wb.sheets[src_idx],
                model_snap.spec.source,
                &excluded,
            ) {
                model_snap.spec.source = expanded;
            }
        }
        let src_rev = self.wb.sheets[src_idx].cell_revision();
        let src_rect = model_snap.spec.source;
        let row_span = src_rect.2.saturating_sub(src_rect.0);

        if row_span > 8_000 {
            let doc_uid = self.doc_uid;
            let coord_epoch = self.wb.coord_epoch();
            let source_id = self.wb.sheets[src_idx].identity;
            let target_id = self.wb.sheets[model_snap.target_sheet].identity;
            let ds = self.wb.date_system;
            let src_snap = self.wb.sheets[src_idx].clone();
            let styles_snap = self.wb.styles.clone();
            let lbl = label.to_string();
            let (tx, rx) = std::sync::mpsc::channel();
            self.pivot_ui.bg_rx = Some(rx);
            self.status = format!("正在后台刷新透视表「{}」…", model_snap.name);
            std::thread::spawn(move || {
                let computed = sheetcore::formula::with_date_system(ds, || {
                    compute_table_with_styles(&src_snap, &styles_snap, &model_snap)
                });
                let _ = tx.send(BgModelPivotDone {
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
                    pivots_before,
                });
            });
            return true;
        }

        let computed = sheetcore::formula::with_date_system(self.wb.date_system, || {
            compute_table_with_styles(&self.wb.sheets[src_idx], &self.wb.styles, &model_snap)
        });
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
        let source_text = format!(
            "{}:{}",
            cell_name(p.spec.source.0, p.spec.source.1),
            cell_name(p.spec.source.2, p.spec.source.3)
        );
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
        self.pivot_ui.source_range_edit = format!(
            "{}:{}",
            cell_name(p.spec.source.0, p.spec.source.1),
            cell_name(p.spec.source.2, p.spec.source.3)
        );
        self.pivot_ui.change_source = None;
        self.pivot_ui.options_pivot_id = Some(pid);
        self.pivot_ui.options_draft = Some(PivotOptionsDraft {
            pivot_id: pid,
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
        self.pivot_ui.sidebar_open = true;
        self.pivot_ui.sidebar_dismissed_id = None;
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
        self.advance_pivot_refreshes(false);
    }

    // A document being parked must carry a completed report (and its save request)
    // with it. Normal GUI frames only poll the running worker.
    pub(crate) fn finish_pivot_refreshes_before_park(&mut self) {
        while self.pivot_ui.bg_rx.is_some() { self.advance_pivot_refreshes(true); }
    }

    fn advance_pivot_refreshes(&mut self, wait: bool) {
        self.poll_running_pivot(wait);
        while self.pivot_ui.bg_rx.is_none() {
            let Some(request) = self.pivot_ui.queued_refreshes.pop_front() else {
                if let Some((document, dialog, cert)) = self.pivot_ui.save_after_refresh.take()
                    && document == self.doc_uid {
                    self.save_with_certificate(dialog, cert);
                }
                break;
            };
            if request.document != self.doc_uid { continue; }
            if let Some(before) = request.before {
                let mut models = self.wb.pivots.clone();
                if let Some(model) = models.iter_mut().find(|p| p.id == request.id) {
                    *model = before;
                    self.pivot_ui.pending_undo_pivots_before = Some(models);
                }
            }
            self.recompute_pivot_by_id(request.id, &request.label, request.record_undo);
        }
    }

    fn poll_running_pivot(&mut self, wait: bool) {
        let Some(rx) = &self.pivot_ui.bg_rx else {
            return;
        };
        let result = if wait {
            rx.recv().map_err(|_| std::sync::mpsc::TryRecvError::Disconnected)
        } else { rx.try_recv() };
        match result {
            Ok(done) => {
                self.pivot_ui.bg_rx = None;
                if done.doc_uid != self.doc_uid {
                    return;
                }
                let Some(p) = self.wb.pivots.iter().find(|p| p.id == done.pivot_id) else {
                    return;
                };
                let same_location = self.wb.coord_epoch() == done.coord_epoch
                    && p.anchor == done.computed.meta.anchor
                    && self.wb.sheets.get(p.target_sheet).is_some_and(|s| s.identity == done.target_id);
                let same_source = self.source_sheet_index_of(p).is_some_and(|si| {
                    let sh = &self.wb.sheets[si];
                    sh.identity == done.source_id && sh.cell_revision() == done.source_rev
                });
                if !same_location || !same_source {
                    // Recompute against today's sheet coordinates and contents. An old
                    // snapshot's undo coordinates must not outlive a structural change.
                    if same_location {
                        self.pivot_ui.pending_undo_pivots_before = Some(done.pivots_before);
                    }
                    self.recompute_pivot_by_id(done.pivot_id, &done.label, done.record_undo);
                    return;
                }
                self.commit_computed_pivot(
                    done.pivot_id,
                    done.source_rev,
                    done.source_rect,
                    done.computed,
                    &done.label,
                    done.record_undo,
                    done.pivots_before,
                );
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pivot_ui.bg_rx = None;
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
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            return false;
        };
        let target_sheet = self.wb.pivots[pidx].target_sheet;
        if target_sheet >= self.wb.sheets.len() {
            return false;
        }
        let anchor = self.wb.pivots[pidx].anchor;
        let old_rect = self.wb.pivots[pidx].rect;
        let removed_before = self.wb.pivots_removed_parts.clone();

        let is_empty = self.wb.pivots[pidx].spec.rows.is_empty()
            && self.wb.pivots[pidx].spec.cols.is_empty()
            && self.wb.pivots[pidx].spec.values.is_empty();
        let est_new = if is_empty {
            (
                anchor.0,
                anchor.1,
                anchor.0.saturating_add(3),
                anchor.1.saturating_add(2),
            )
        } else {
            computed.meta.rect
        };
        let model = &self.wb.pivots[pidx];
        let same_sheet_source = (self.source_sheet_index_of(model) == Some(target_sheet)).then_some(src_rect);
        if same_sheet_source.is_some_and(|src| rect_overlaps(src, est_new)) {
            self.status = format!("透视表「{}」刷新已停止：透视表输出覆盖了源数据", model.name);
            if let Some(previous) = pivots_before.into_iter().find(|p| p.id == pivot_id) {
                self.wb.pivots[pidx] = previous;
            }
            return false;
        }
        for added in sheetcore::cf::subtract_rect(&[est_new], old_rect) {
            if let Err(reason) = validate_output(&self.wb, target_sheet, added, same_sheet_source, Some(model)) {
                self.status = format!("透视表「{}」刷新已停止：{reason}", model.name);
                if let Some(previous) = pivots_before.into_iter().find(|p| p.id == pivot_id) {
                    self.wb.pivots[pidx] = previous;
                }
                return false;
            }
        }
        let dirty_rect = union_rect(old_rect, est_new);
        let before_cells = capture_rect_cells(&self.wb.sheets[target_sheet], dirty_rect);
        let before_widths =
            capture_col_widths(&self.wb.sheets[target_sheet], dirty_rect.1, dirty_rect.3);
        let rev_before_write = self.wb.sheets[target_sheet].cell_revision();

        // 清除旧透视表占用的单元格与样式
        {
            let sh = &mut self.wb.sheets[target_sheet];
            for r in old_rect.0..=old_rect.2 {
                for c in old_rect.1..=old_rect.3 {
                    sh.remove(r, c);
                    sh.set_style(r, c, 0);
                }
            }
        }

        let model_clone = self.wb.pivots[pidx].clone();
        let new_rect = if is_empty {
            Self::write_empty_pivot_placeholder(
                &mut self.wb.sheets[target_sheet],
                &mut self.wb.styles,
                anchor,
                &model_clone.name,
            )
        } else {
            write_table_styled(
                &mut self.wb.sheets[target_sheet],
                &mut self.wb.styles,
                anchor,
                &computed,
                &model_clone,
            )
        };
        let rev_after_write = self.wb.sheets[target_sheet].cell_revision();
        let src_is_target = self.source_sheet_index_of(&self.wb.pivots[pidx]) == Some(target_sheet);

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
        if model.last_meta.theme_accent_palette.is_none() {
            model.last_meta.theme_accent_palette = prev_theme_palette;
        }
        let name = model.name.clone();
        let full_r = union_rect(dirty_rect, new_rect);
        self.sync_same_sheet_pivot_revs_after_write(
            pivot_id,
            target_sheet,
            full_r,
            rev_before_write,
            rev_after_write,
        );
        let linked: Vec<_> = self
            .wb
            .sheets
            .iter()
            .enumerate()
            .flat_map(|(si, sh)| {
                sh.charts
                    .iter()
                    .enumerate()
                    .filter(|(_, ch)| {
                        ch.pivot_source
                            .rsplit_once('!')
                            .is_some_and(|(_, p)| p.eq_ignore_ascii_case(&name))
                    })
                    .map(move |(i, ch)| (si, i, ch.kind))
            })
            .collect();
        let mut linked_charts = Vec::new();
        for (si, i, kind) in linked {
            // An empty pivot has no data range. Its linked charts should clear
            // the previous report while retaining the pivot link for the next refresh.
            let (range, series) = pivot_chart(&self.wb.pivots[pidx], self.wb.sheet(target_sheet), kind)
                .map(|c| (c.source_range, c.series)).unwrap_or_default();
            let target = &mut self.wb.sheets[si];
            let ch = &mut target.charts[i];
            if ch.source_range == range && ch.series == series {
                continue;
            }
            let before = (
                std::mem::replace(&mut ch.source_range, range),
                std::mem::replace(&mut ch.series, series),
            );
            if record_undo {
                linked_charts.push(sheetcore::undo::PivotChartData {
                    sheet_id: target.identity,
                    chart_id: ch.uid.raw(),
                    before,
                    after: (ch.source_range.clone(), ch.series.clone()),
                });
            }
            ch.content_dirty = true;
            target.charts_dirty = true;
        }

        let deltas = build_rect_deltas(
            target_sheet,
            &before_cells,
            &self.wb.sheets[target_sheet],
            full_r,
        );
        let post_write_digests =
            self.capture_same_sheet_source_digests(target_sheet, rev_after_write);
        if record_undo {
            let col_widths = build_col_width_deltas(
                &before_widths,
                &self.wb.sheets[target_sheet],
                full_r.1,
                full_r.3,
            );
            self.commit_pivot_tx(
                label.to_string(),
                (self.sheet_idx, self.sel.0, self.sel.1),
                PivotUndoEdit {
                    target_sheet,
                    inserted_sheet: None,
                    linked_charts,
                    deltas,
                    col_widths,
                    pivots_before,
                    pivots_after: self.wb.pivots.clone(),
                    removed_before,
                    removed_after: self.wb.pivots_removed_parts.clone(),
                },
            );
        } else {
            let mut changed: Vec<_> = deltas.iter().map(|d| (d.sheet, d.row, d.col)).collect();
            changed.push((target_sheet, anchor.0, anchor.1));
            let effects = sheetcore::tx::TxEffects {
                recalc: sheetcore::tx::RecalcScope::Cells(changed),
                invalidate_render_caches: true,
                touched_sheets: vec![target_sheet],
                ..Default::default()
            };
            self.apply_tx_effects(label, &effects);
        }
        self.sync_same_sheet_pivot_revs_after_recalc(
            target_sheet,
            rev_after_write,
            &post_write_digests,
        );
        self.pivot_ui.last_auto_check_rev.remove(&pivot_id);

        self.pivot_ui.profiles_cache = None;
        self.pivot_ui.distinct_items_cache.clear();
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
            self.extra_sel.clear();
        }
        self.status = format!(
            "透视表「{name}」已更新：{} 行 × {} 列",
            new_rect.2 - new_rect.0 + 1,
            new_rect.3 - new_rect.1 + 1
        );
        true
    }

    /// 删除指定透视表（清除单元格 + 标记移除导入部件 + 支持 Ctrl+Z 撤销）。
    pub(crate) fn delete_pivot_by_id(&mut self, pivot_id: u64) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            return;
        };
        let target_sheet = self.wb.pivots[pidx].target_sheet;
        let rect = self.wb.pivots[pidx].rect;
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
        if let Some(part) = removed.imported_part {
            self.wb.pivots_removed_parts.push(part);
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
                target_sheet,
                inserted_sheet: None,
                linked_charts: Vec::new(),
                deltas,
                col_widths: Vec::new(),
                pivots_before,
                pivots_after: self.wb.pivots.clone(),
                removed_before,
                removed_after: self.wb.pivots_removed_parts.clone(),
            },
        );
        if self.pivot_ui.active_pivot_id == Some(pivot_id) {
            self.pivot_ui.active_pivot_id = None;
            self.pivot_ui.sidebar_open = false;
            self.pivot_ui.sidebar_pinned = false;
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
        self.pivot_ui.field_settings = None;
        self.pivot_ui.grid_filter = None;
        self.pivot_ui.drag = None;
        self.pivot_ui.profiles_cache = None;
        self.pivot_ui.distinct_items_cache.clear();
        self.status = format!("已删除透视表「{name}」（可 Ctrl+Z 撤销）");
    }

    /// 刷新当前透视表（或整簿全部透视表），兼顾新对象模型与旧兼容路径。
    pub(crate) fn refresh_pivots_modern(&mut self, all: bool) {
        if self.edit_blocked() {
            return;
        }
        if all {
            let ids: Vec<u64> = self.wb.pivots.iter().map(|p| p.id).collect();
            if ids.is_empty() {
                self.status = "当前工作簿中没有数据透视表".into();
                return;
            }
            for id in ids {
                self.recompute_pivot_by_id(id, "刷新全部透视表", true);
            }
            if self.pivot_ui.bg_rx.is_some() {
                self.status = format!("正在刷新全部 {} 个数据透视表…", self.wb.pivots.len());
            }
            return;
        }
        if let Some(idx) = self.active_pivot_index() {
            let id = self.wb.pivots[idx].id;
            self.recompute_pivot_by_id(id, "刷新数据透视表", true);
        } else if let Some(first) = self
            .wb
            .pivots
            .iter()
            .find(|p| p.target_sheet == self.sheet_idx)
        {
            let id = first.id;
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
        rev_before_write: u64,
        rev_after_write: u64,
    ) {
        if rev_after_write == rev_before_write {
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

    fn pivot_auto_refresh_blocked(&self) -> bool {
        (self.is_collab_guest() && !self.joined_doc && !self.room_lost)
            || self.net.as_ref().is_some_and(crate::net::Net::pending_structure)
            || self.deps_pending
    }

    /// P2：自动检测源表修改，若透视表开启了「自动刷新」则静默重算。
    pub(crate) fn tick_pivot_auto_refresh(&mut self) {
        if self.editing.is_some()
            || self.pivot_ui.bg_rx.is_some()
            || self.pivot_auto_refresh_blocked()
        {
            return;
        }
        let mut to_refresh = Vec::new();
        for p in &self.wb.pivots {
            if p.target_sheet != self.sheet_idx || !p.options.auto_refresh {
                continue;
            }
            if self.wb.sheet(p.target_sheet).protection.is_some() {
                continue;
            }
            if let Some(si) = self.source_sheet_index_of(p) {
                let rev = self.wb.sheets[si].cell_revision();
                if rev != p.last_source_rev
                    && self.pivot_ui.last_auto_check_rev.get(&p.id) != Some(&rev)
                {
                    to_refresh.push((p.id, rev));
                }
            }
        }
        for (id, rev) in to_refresh {
            self.pivot_ui.last_auto_check_rev.insert(id, rev);
            self.recompute_pivot_by_id(id, "源数据变动自动刷新透视表", false);
        }
    }

    /// 双击透视表数据/小计/总计格 → 自动新建明细工作表展示构成该数字的全部源记录。
    pub(crate) fn try_drill_down_pivot_at(&mut self, r: u32, c: u32) -> bool {
        if self.external_pivot_at((r,c)).is_some() {
            self.sel=(r,c);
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
        let Some(drill) = self.wb.pivots[pidx].last_meta.drill_filter_at(r, c) else {
            return false;
        };
        if self.edit_blocked() {
            return true;
        }
        if let Some(reason) = self.sheet_structure_unavailable_reason() {
            self.status = reason.into();
            return true;
        }
        let model = self.wb.pivots[pidx].clone();
        let Some(src_idx) = self.source_sheet_index_of(&model) else {
            self.status = format!("找不到源工作表「{}」，无法下钻明细", model.source_sheet);
            return true;
        };
        let (r1, c1, _, c2) = model.spec.source;
        let width = (c2.saturating_sub(c1) + 1) as usize;
        let matched_rows = sheetcore::formula::with_date_system(self.wb.date_system, || {
            drill_down_row_indices(&self.wb.sheets[src_idx], &model, &drill)
        });
        let data_rows = matched_rows.len();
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
        let mut detail_sh = Sheet::new(&sh_name);
        detail_sh.edited = true;
        let pal = model.options.style_theme.palette();
        let thin_b = sheetcore::style::Border {
            style: 1,
            color: pal.border,
        };
        let hdr_st = self.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            color: pal.header_fg,
            fill: Some(pal.header_bg),
            halign: 1,
            valign: 2,
            border: [thin_b, thin_b, thin_b, thin_b],
            ..sheetcore::style::CellStyle::default_dark()
        });
        let band_st = self.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some(pal.banded_bg),
            ..sheetcore::style::CellStyle::default_dark()
        });
        let ds = self.wb.date_system;
        let mut col_w: Vec<f32> = vec![76.0; width];
        let mut fmt_style_cache: std::collections::HashMap<(String, bool), u16> =
            std::collections::HashMap::new();

        // 表头行
        for ci in 0..width {
            let col = c1 + ci as u32;
            let hdr_txt = self.field_header_name(&model, col);
            let px: f32 = hdr_txt
                .chars()
                .map(|ch| if ch.is_ascii() { 7.5 } else { 13.5 })
                .sum::<f32>()
                + 28.0;
            col_w[ci] = col_w[ci].max(px.clamp(72.0, 260.0));
            detail_sh.set(
                0,
                ci as u32,
                Cell {
                    value: Value::Text(hdr_txt.into()),
                    formula: None,
                },
            );
            detail_sh.set_style(0, ci as u32, hdr_st);
        }

        // 数据明细行：保留源单元格的日期/货币/百分比数字格式
        for (idx, &src_r) in matched_rows.iter().enumerate() {
            let dst_r = (idx + 1) as u32;
            let is_banded = dst_r % 2 == 0;
            for ci in 0..width {
                let src_c = c1 + ci as u32;
                let (val, src_fmt) = {
                    let src_sh = &self.wb.sheets[src_idx];
                    let v = src_sh.value_ref(src_r, src_c).into_owned();
                    let sid = src_sh.style_of(src_r, src_c);
                    let fmt = self.wb.styles.get(sid).format.clone();
                    (v, fmt)
                };
                if !matches!(val, Value::Empty) {
                    let disp = self.wb.display_cell(src_idx, src_r, src_c);
                    let px: f32 = disp
                        .chars()
                        .map(|ch| if ch.is_ascii() { 7.5 } else { 13.5 })
                        .sum::<f32>()
                        + 26.0;
                    col_w[ci] = col_w[ci].max(px.clamp(72.0, 260.0));
                    detail_sh.set(
                        dst_r,
                        ci as u32,
                        Cell {
                            value: val,
                            formula: None,
                        },
                    );
                }
                if !src_fmt.is_empty() {
                    let st_id = *fmt_style_cache
                        .entry((src_fmt.clone(), is_banded))
                        .or_insert_with(|| {
                            let mut cs = sheetcore::style::CellStyle::default_dark();
                            cs.format = src_fmt;
                            if is_banded {
                                cs.fill = Some(pal.banded_bg);
                            }
                            self.wb.styles.intern(cs)
                        });
                    detail_sh.set_style(dst_r, ci as u32, st_id);
                } else if is_banded {
                    detail_sh.set_style(dst_r, ci as u32, band_st);
                }
            }
        }
        let _ = (r1, ds);
        for (ci, w) in col_w.iter().enumerate() {
            detail_sh.cols.set(ci as u32, *w);
        }
        if !col_w.is_empty() && data_rows > 0 {
            detail_sh.filter = Some(sheetcore::sort_filter::Filter::new(
                0,
                0,
                data_rows as u32,
                col_w.len() as u32 - 1,
            ));
            detail_sh.filter_dirty = true;
        }
        detail_sh.layout_dirty = true;
        detail_sh.styles_dirty = true;

        let prev_focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Insert {
                index: ins_idx,
                sheet: detail_sh,
            },
        );
        if self
            .execute_local_tx(intent, Some(format!("下钻明细「{sh_name}」")), prev_focus)
            .is_err()
        {
            self.status = format!("下钻明细失败：无法创建工作表「{sh_name}」");
            return true;
        }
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
        self.capture_pivot_undo_before();
        let list = if is_row {
            &mut self.wb.pivots[pidx].options.collapsed_rows
        } else {
            &mut self.wb.pivots[pidx].options.collapsed_cols
        };
        let collapsing;
        if let Some(pos) = list.iter().position(|p| *p == path) {
            list.remove(pos);
            collapsing = false;
        } else {
            list.push(path);
            collapsing = true;
        }
        self.recompute_pivot_by_id(
            pivot_id,
            if collapsing { "折叠透视表分组" } else { "展开透视表分组" },
            true,
        );
    }

    /// 展开或折叠当前透视表的全部一级分组。
    pub(crate) fn pivot_expand_or_collapse_all(&mut self, collapse: bool) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        let pid = self.wb.pivots[pidx].id;
        if !collapse {
            if self.wb.pivots[pidx].options.collapsed_rows.is_empty()
                && self.wb.pivots[pidx].options.collapsed_cols.is_empty()
            {
                self.status = "当前透视表所有分组均已展开".into();
                return;
            }
            self.capture_pivot_undo_before();
            self.wb.pivots[pidx].options.collapsed_rows.clear();
            self.wb.pivots[pidx].options.collapsed_cols.clear();
            self.recompute_pivot_by_id(pid, "展开透视表全部分组", true);
            return;
        }
        if self.wb.pivots[pidx].spec.rows.len() < 2 && self.wb.pivots[pidx].spec.cols.len() < 2 {
            self.status = "当前透视表为单级字段，无需折叠分组".into();
            return;
        }
        let Some(src_idx) = self.source_sheet_index_of(&self.wb.pivots[pidx]) else {
            return;
        };
        self.capture_pivot_undo_before();
        let src = self.wb.pivots[pidx].spec.source;
        let ds = self.wb.date_system;
        if self.wb.pivots[pidx].spec.rows.len() >= 2 {
            let rf = self.wb.pivots[pidx].spec.rows[0].clone();
            let vals = sheetcore::formula::with_date_system(ds, || {
                distinct_field_values(&self.wb.sheets[src_idx], src, rf.col, &rf.group)
            });
            self.wb.pivots[pidx].options.collapsed_rows =
                vals.into_iter().map(|v| vec![v]).collect();
        }
        if self.wb.pivots[pidx].spec.cols.len() >= 2 {
            let cf = self.wb.pivots[pidx].spec.cols[0].clone();
            let vals = sheetcore::formula::with_date_system(ds, || {
                distinct_field_values(&self.wb.sheets[src_idx], src, cf.col, &cf.group)
            });
            self.wb.pivots[pidx].options.collapsed_cols =
                vals.into_iter().map(|v| vec![v]).collect();
        }
        self.recompute_pivot_by_id(pid, "折叠透视表全部分组", true);
    }

    /// 供「透视表分析 / 透视表设计」与右键菜单调用的快捷命令执行。
    pub(crate) fn run_pivot_command(&mut self, action: &str) -> bool {
        if self.external_pivot_command(action) {return true}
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
                if let Some(pid) = pid_opt {
                    self.pivot_ui.active_pivot_id = Some(pid);
                    self.pivot_ui.sidebar_open = !self.pivot_ui.sidebar_open;
                    self.pivot_ui.sidebar_dismissed_id = if self.pivot_ui.sidebar_open {
                        None
                    } else {
                        Some(pid)
                    };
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
            "PivotOptionsDialog" | "PivotCalcField" => {
                if let Some(p) = self.active_pivot().cloned() {
                    self.open_pivot_options_dialog(p.id);
                } else {
                    self.status = "请先选中一个数据透视表".into();
                }
                true
            }
            "PivotChart" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(pivot) = self.active_pivot().cloned() {
                    let sheet = self.wb.sheet(pivot.target_sheet);
                    let Some(mut chart) =
                        pivot_chart(&pivot, sheet, sheetcore::charts::ChartKind::Column)
                    else {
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
                    chart.pivot_source = format!("[{book}]{}!{}", sheet.name, pivot.name);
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
            "PivotDelete" => {
                if let Some(pid) = pid_opt {
                    self.delete_pivot_by_id(pid);
                }
                true
            }
            "PivotToggleAutoRefresh" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    let pid = self.wb.pivots[idx].id;
                    let next = !self.wb.pivots[idx].options.auto_refresh;
                    self.wb.pivots[idx].options.auto_refresh = next;
                    self.wb.pivots[idx].modified = true;
                    self.wb.dirty = true;
                    self.status = if next {
                        "已开启自动刷新：源数据改动后透视表自动更新".into()
                    } else {
                        "已关闭自动刷新（源数据变动时仍会显示刷新角标提示）".into()
                    };
                    if next {
                        self.recompute_pivot_by_id(pid, "开启透视表自动刷新", false);
                    }
                }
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
            "PivotRepeatLabels" => {
                if self.edit_blocked() {
                    return true;
                }
                if let Some(idx) = self.active_pivot_index() {
                    self.capture_pivot_undo_before();
                    let pid = self.wb.pivots[idx].id;
                    let next = !self.wb.pivots[idx].options.repeat_labels;
                    self.wb.pivots[idx].options.repeat_labels = next;
                    self.recompute_pivot_by_id(pid, "切换重复项目标签", true);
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
        let pid = self.wb.pivots[pidx].id;
        let rel_c = self.sel.1.saturating_sub(self.wb.pivots[pidx].anchor.1) as usize;
        let raw_vi = self.wb.pivots[pidx]
            .last_meta
            .col_value_idx
            .get(rel_c)
            .copied()
            .flatten();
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
        let pid = self.wb.pivots[pidx].id;
        let rel_c = self.sel.1.saturating_sub(self.wb.pivots[pidx].anchor.1) as usize;
        let raw_vi = self.wb.pivots[pidx]
            .last_meta
            .col_value_idx
            .get(rel_c)
            .copied()
            .flatten();
        if let Some(vi) = raw_vi
            && vi >= self.wb.pivots[pidx].spec.values.len()
        {
            self.status = "计算字段不支持直接更改值显示方式".into();
            return;
        }
        let vi = raw_vi.unwrap_or(0);
        if vi < self.wb.pivots[pidx].spec.values.len() {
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
        let pid = self.wb.pivots[pidx].id;
        self.wb.pivots[pidx].ensure_ext_synced();
        let meta = &self.wb.pivots[pidx].last_meta;
        let rel_r = self.sel.0.saturating_sub(self.wb.pivots[pidx].anchor.0);
        let rel_c = self.sel.1.saturating_sub(self.wb.pivots[pidx].anchor.1) as usize;
        let n_vals = self.wb.pivots[pidx].spec.values.len();
        let clicked_vi = meta
            .col_value_idx
            .get(rel_c)
            .copied()
            .flatten()
            .filter(|&vi| vi < n_vals);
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
        // 按光标所在位置自动定位排序目标字段：列标题区排对应列字段，行标签列排对应行字段，其余排首级行/列字段
        let on_col_header = rel_r >= meta.page_filter_rows
            && rel_r < meta.page_filter_rows + meta.header_rows
            && rel_c >= meta.row_label_cols as usize;
        let target: Option<(bool, usize)> = if on_col_header && !self.wb.pivots[pidx].options.col_ext.is_empty() {
            let depth = (rel_r - meta.page_filter_rows) as usize;
            Some((false, depth.min(self.wb.pivots[pidx].options.col_ext.len() - 1)))
        } else if !self.wb.pivots[pidx].options.row_ext.is_empty() {
            let fi = if rel_c < meta.row_label_cols as usize {
                rel_c.min(self.wb.pivots[pidx].options.row_ext.len() - 1)
            } else {
                0
            };
            Some((true, fi))
        } else if !self.wb.pivots[pidx].options.col_ext.is_empty() {
            Some((false, 0))
        } else {
            None
        };
        let Some((is_row, fi)) = target else {
            self.status = "当前透视表没有可排序的行或列字段".into();
            return;
        };
        self.capture_pivot_undo_before();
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

        // 拾取模式：收起为非模态悬浮条，放行工作表拖选与切换工作表标签
        if let Some(target) = wiz.pick_target {
            if self.grid_press.is_some() {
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
                PivotWizardPickTarget::Source => "拾取透视表数据源",
                PivotWizardPickTarget::Dest => "拾取透视表放置位置",
            };
            let mut bar_open = true;
            let mut finish_btn = false;
            let mut cancel_pick = false;
            let bar_out = ui_kit::window(ctx, title, 450.0)
                .collapsible(false)
                .resizable(false)
                .block_background(false)
                .anchor(Align2::CENTER_TOP, [0.0, 96.0])
                .open(&mut bar_open)
                .show(ctx, |ui| {
                    let tip = match target {
                        PivotWizardPickTarget::Source => {
                            "在表格中拖选数据源区域（支持切换工作表），松开鼠标自动填入"
                        }
                        PivotWizardPickTarget::Dest => {
                            "在表格中点选透视表起始单元格（支持切换工作表），松开鼠标自动填入"
                        }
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
                            if ui_kit::secondary_button(ui, "取消").clicked() {
                                cancel_pick = true;
                            }
                            if ui_kit::primary_button(ui, "完成拾取").clicked() {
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
                        wiz.source_text = format!(
                            "{}:{}",
                            cell_name(rect.0, rect.1),
                            cell_name(rect.2, rect.3)
                        );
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
                        self.status = format!(
                            "已拾取数据源 {}!{}",
                            wiz.source_sheet_name, wiz.source_text
                        );
                    }
                    PivotWizardPickTarget::Dest => {
                        let picked_si = self.sheet_idx;
                        let (r, c) = self.sel;
                        wiz.dest_sheet_idx = picked_si;
                        wiz.dest_new_sheet = false;
                        wiz.dest_cell_text = cell_name(r, c);
                        wiz.dest_cell_manual = true;
                        wiz.error_msg = None;
                        self.status = format!(
                            "已拾取放置位置 {}!{}",
                            self.wb.sheet(picked_si).name,
                            wiz.dest_cell_text
                        );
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

        ui_kit::window(ctx, "创建数据透视表", 540.0)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("1. 数据源与放置位置")
                        .strong()
                        .size(13.0)
                        .color(pal.text),
                );
                ui.add_space(4.0);
                egui::Grid::new("pivot_wiz_grid")
                    .num_columns(2)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("源工作表");
                        ui.horizontal(|ui| {
                            let cur_src_name = sheet_names
                                .get(wiz.source_sheet_idx)
                                .cloned()
                                .unwrap_or_else(|| wiz.source_sheet_name.clone());
                            egui::ComboBox::from_id_salt("pivot_wiz_src_sheet")
                                .selected_text(&cur_src_name)
                                .width(136.0)
                                .show_ui(ui, |ui| {
                                    for (si, name) in sheet_names.iter().enumerate() {
                                        if ui
                                            .selectable_label(wiz.source_sheet_idx == si, name)
                                            .clicked()
                                            && wiz.source_sheet_idx != si
                                        {
                                            source_sheet_switched = Some(si);
                                        }
                                    }
                                });
                            if wiz.has_source {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "（共 {} 行 × {} 列）",
                                        wiz.source_rect.2.saturating_sub(wiz.source_rect.0),
                                        wiz.source_rect.3.saturating_sub(wiz.source_rect.1) + 1
                                    ))
                                    .color(pal.text_weak),
                                );
                            } else {
                                ui.label(
                                    egui::RichText::new("（未检测到数据表，请输入或拾取区域）")
                                        .size(11.5)
                                        .color(pal.warn_fg),
                                );
                            }
                        });
                        ui.end_row();

                        ui.label("数据区域");
                        ui.horizontal(|ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut wiz.source_text)
                                    .desired_width(155.0)
                                    .hint_text("如 A1:F20"),
                            );
                            if resp.changed() {
                                source_text_changed = true;
                            }
                            if ui
                                .small_button("拾取")
                                .on_hover_text("在工作表中拖选数据源区域（支持切换工作表）")
                                .clicked()
                            {
                                start_pick = Some(PivotWizardPickTarget::Source);
                            }
                            ui.checkbox(&mut wiz.auto_expand, "刷新时自动包含新增行");
                        });
                        ui.end_row();

                        ui.label("放置位置");
                        ui.horizontal(|ui| {
                            let prev_new = wiz.dest_new_sheet;
                            ui.radio_value(&mut wiz.dest_new_sheet, false, "当前工作表（推荐）");
                            ui.radio_value(&mut wiz.dest_new_sheet, true, "新工作表");
                            if wiz.dest_new_sheet != prev_new {
                                wiz.error_msg = None;
                                if !wiz.dest_new_sheet {
                                    preset_changed = true;
                                }
                            }
                        });
                        ui.end_row();

                        if !wiz.dest_new_sheet {
                            ui.label("起始位置");
                            ui.horizontal(|ui| {
                                if !wiz.dest_cell_text.contains('!') {
                                    ui.label(
                                        egui::RichText::new(format!("{dest_sheet_name}!"))
                                            .color(pal.text_weak),
                                    );
                                }
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut wiz.dest_cell_text)
                                        .desired_width(86.0)
                                        .hint_text("如 G1"),
                                );
                                if resp.changed() {
                                    wiz.dest_cell_manual = true;
                                    wiz.error_msg = None;
                                }
                                if ui
                                    .small_button("拾取")
                                    .on_hover_text("在工作表中点选放置透视表的起始单元格")
                                    .clicked()
                                {
                                    start_pick = Some(PivotWizardPickTarget::Dest);
                                }
                            });
                            ui.end_row();
                        }

                        ui.label("实时联动");
                        ui.checkbox(
                            &mut wiz.auto_refresh,
                            "源数据改动时自动刷新透视表（关闭时显示角标一键刷新）",
                        );
                        ui.end_row();
                    });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("2. 初始布局（默认空白透视表，也可直接选智能推荐）")
                            .strong()
                            .size(13.0)
                            .color(pal.text),
                    );
                });
                ui.add_space(6.0);

                if !wiz.has_source {
                    ui.label(
                        egui::RichText::new(
                            "提示：输入或点击「拾取」框选数据区域后，将自动生成推荐汇总视图。",
                        )
                        .size(11.5)
                        .color(pal.text_weak),
                    );
                    ui.add_space(4.0);
                }

                // 空白透视表卡片置顶并默认选中，智能推荐卡片排列在下方
                ui.scope(|ui| {
                    ui.style_mut().interaction.selectable_labels = false;
                    let card_w = ui.available_width();

                    let blank_sel = wiz.selected_preset.is_none();
                    let blank_resp = egui::Frame::NONE
                        .fill(if blank_sel { pal.accent_tint } else { pal.card_bg })
                        .stroke(if blank_sel {
                            Stroke::new(1.5, pal.accent)
                        } else {
                            Stroke::new(1.0, pal.card_border)
                        })
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_width((card_w - 22.0).max(200.0));
                            ui.horizontal(|ui| {
                                egui::Frame::NONE
                                    .fill(if blank_sel { pal.accent } else { pal.accent_tint })
                                    .corner_radius(3.0)
                                    .inner_margin(egui::Margin::symmetric(5, 1))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new("默认")
                                                .color(if blank_sel {
                                                    pal.on_accent()
                                                } else {
                                                    pal.accent
                                                })
                                                .strong()
                                                .size(11.0),
                                        );
                                    });
                                ui.vertical(|ui| {
                                    ui.label(
                                        egui::RichText::new("空白数据透视表")
                                            .strong()
                                            .size(13.0)
                                            .color(pal.text),
                                    );
                                    ui.label(
                                        egui::RichText::new("打开右侧字段面板自行拖拽布局")
                                            .size(11.0)
                                            .color(pal.text_weak),
                                    );
                                });
                            });
                        })
                        .response
                        .interact(Sense::click());
                    if blank_resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if blank_resp.clicked() {
                        wiz.selected_preset = None;
                        wiz.error_msg = None;
                        preset_changed = true;
                    }
                    if blank_resp.double_clicked() {
                        wiz.selected_preset = None;
                        wiz.error_msg = None;
                        confirm = true;
                    }

                    for (i, preset) in wiz.presets.iter().enumerate() {
                        ui.add_space(4.0);
                        let selected = wiz.selected_preset == Some(i);
                        let fill = if selected {
                            pal.accent_tint
                        } else {
                            pal.card_bg
                        };
                        let stroke = if selected {
                            Stroke::new(1.5, pal.accent)
                        } else {
                            Stroke::new(1.0, pal.card_border)
                        };
                        let resp = egui::Frame::NONE
                            .fill(fill)
                            .stroke(stroke)
                            .corner_radius(6.0)
                            .inner_margin(egui::Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                ui.set_width((card_w - 22.0).max(200.0));
                                ui.horizontal(|ui| {
                                    egui::Frame::NONE
                                        .fill(if selected { pal.accent } else { pal.accent_tint })
                                        .corner_radius(3.0)
                                        .inner_margin(egui::Margin::symmetric(5, 1))
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new("推荐")
                                                    .color(if selected {
                                                        pal.on_accent()
                                                    } else {
                                                        pal.accent
                                                    })
                                                    .strong()
                                                    .size(11.0),
                                            );
                                        });
                                    ui.vertical(|ui| {
                                        ui.label(
                                            egui::RichText::new(&preset.title)
                                                .strong()
                                                .size(13.0)
                                                .color(pal.text),
                                        );
                                        ui.label(
                                            egui::RichText::new(&preset.subtitle)
                                                .size(11.0)
                                                .color(pal.text_weak),
                                        );
                                    });
                                });
                            })
                            .response
                            .interact(Sense::click());
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() {
                            wiz.selected_preset = Some(i);
                            wiz.error_msg = None;
                            preset_changed = true;
                        }
                        if resp.double_clicked() {
                            wiz.selected_preset = Some(i);
                            wiz.error_msg = None;
                            confirm = true;
                        }
                    }
                });
                let card_w = ui.available_width();

                if let Some(err) = &wiz.error_msg {
                    ui.add_space(6.0);
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(
                            pal.err_fg.r(),
                            pal.err_fg.g(),
                            pal.err_fg.b(),
                            22,
                        ))
                        .stroke(Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(
                                pal.err_fg.r(),
                                pal.err_fg.g(),
                                pal.err_fg.b(),
                                110,
                            ),
                        ))
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::symmetric(8, 5))
                        .show(ui, |ui| {
                            ui.set_width((card_w - 18.0).max(200.0));
                            ui.label(egui::RichText::new(err).size(12.0).color(pal.err_fg));
                        });
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::secondary_button(ui, "取消").clicked() {
                            cancel = true;
                        }
                        if ui_kit::primary_button(ui, "确定创建").clicked() {
                            confirm = true;
                        }
                    });
                });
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
                wiz.source_text = format!("{}:{}", cell_name(r.0, r.1), cell_name(r.2, r.3));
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
                PivotWizardPickTarget::Source => {
                    "请在表格中拖选数据源区域（支持切换工作表），松开鼠标自动填入".into()
                }
                PivotWizardPickTarget::Dest => {
                    "请在表格中点选放置透视表的起始单元格".into()
                }
            };
            self.pivot_ui.create_wizard = Some(wiz);
            return;
        }

        if confirm {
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
        if let Some(pidx) = self.pivot_at_sel() {
            let pid = self.wb.pivots[pidx].id;
            if self.pivot_ui.active_pivot_id != Some(pid) {
                self.pivot_ui.active_pivot_id = Some(pid);
                self.pivot_ui.field_search.clear();
                if self.pivot_ui.sidebar_dismissed_id != Some(pid) {
                    self.pivot_ui.sidebar_open = true;
                }
            }
        } else if !self.pivot_ui.sidebar_pinned {
            if self.pivot_ui.active_pivot_id.is_some() {
                self.pivot_ui.field_search.clear();
            }
            self.pivot_ui.sidebar_open = false;
            self.pivot_ui.active_pivot_id = None;
        }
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
            last_meta: light_meta,
        }
    }

    pub(crate) fn draw_pivot_sidebar(&mut self, ctx: &egui::Context) {
        if self.draw_external_pivot(ctx) { return }
        self.sync_pivot_sidebar_selection();
        if !self.pivot_ui.sidebar_open {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        let mut edit_model = Self::clone_pivot_light(&self.wb.pivots[pidx]);
        let pid = edit_model.id;
        let profiles = self.profiles_for_pivot(&edit_model);
        let pal = theme::palette();

        let mut close_clicked = false;
        let mut dirty_label: Option<String> = None;
        let mut manual_refresh = false;
        let mut open_change_source = false;
        let mut open_options = false;
        let mut open_slicers = false;
        let mut create_chart = false;
        let mut open_timeline = false;
        let mut defer_toggled: Option<bool> = None;
        let mut auto_refresh_toggled: Option<bool> = None;

        // 拖拽落点收集：记录四宫格屏幕矩形与各区芯片纵坐标中心，支持上下任意位置重排
        let mut zone_rects: [(PivotZone, Rect); 4] = [
            (PivotZone::Filter, Rect::NOTHING),
            (PivotZone::Col, Rect::NOTHING),
            (PivotZone::Row, Rect::NOTHING),
            (PivotZone::Value, Rect::NOTHING),
        ];
        let mut chip_mid_ys: [Vec<f32>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];

        ui_kit::side_panel_card("pivot_field_sidebar", 326.0, 240.0..=520.0).show(
            ctx,
            |ui, inner_w| {
                        // 侧边栏支持拖拽字段到四宫格，禁用 Label 文字划选防止拖动时误选整片字段名（搜索框 TextEdit 不受影响）
                        ui.style_mut().interaction.selectable_labels = false;
                        let mut changed_label: Option<String> = None;

                        // ---- 顶部标题栏 ----
                        ui.horizontal(|ui| {
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .small_button("×")
                                    .on_hover_text("关闭字段列表")
                                    .clicked()
                                {
                                    close_clicked = true;
                                }
                                if ui
                                    .selectable_label(
                                        self.pivot_ui.sidebar_pinned,
                                        egui::RichText::new(if self.pivot_ui.sidebar_pinned { "已固定" } else { "固定" })
                                            .size(11.0),
                                    )
                                    .on_hover_text("固定侧边栏（点选透视表外时不自动收起）")
                                    .clicked()
                                {
                                    self.pivot_ui.sidebar_pinned = !self.pivot_ui.sidebar_pinned;
                                }
                                if ui
                                    .small_button("⚙")
                                    .on_hover_text("透视表选项、数据源与计算字段")
                                    .clicked()
                                {
                                    open_options = true;
                                }
                                if ui
                                    .small_button("↻")
                                    .on_hover_text("立即刷新数据透视表")
                                    .clicked()
                                {
                                    manual_refresh = true;
                                }
                                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new("数据透视表字段")
                                                .strong()
                                                .size(14.0)
                                                .color(pal.text),
                                        )
                                        .truncate(),
                                    );
                                });
                            });
                        });
                        let subtitle = format!(
                            "{} · 源 {}!{}:{}（{} 条匹配）",
                            edit_model.name,
                            edit_model.source_sheet,
                            cell_name(edit_model.spec.source.0, edit_model.spec.source.1),
                            cell_name(edit_model.spec.source.2, edit_model.spec.source.3),
                            edit_model.last_meta.matched_row_count
                        );
                        ui.horizontal(|ui| {
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .small_button("改源")
                                    .on_hover_text("更改数据透视表的数据源区域或工作表")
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

                        // ---- 字段搜索框 ----
                        ui.horizontal(|ui| {
                            ui.set_width(inner_w);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if !self.pivot_ui.field_search.is_empty() && ui.small_button("×").clicked() {
                                    self.pivot_ui.field_search.clear();
                                }
                                let edit_w = ui.available_width().max(60.0);
                                ui.add_sized(
                                    [edit_w, 24.0],
                                    egui::TextEdit::singleline(&mut self.pivot_ui.field_search)
                                        .desired_width(edit_w)
                                        .hint_text("搜索字段（勾选或拖入下方区域）…"),
                                );
                            });
                        });
                        ui.add_space(6.0);

                        // ---- 上半区：字段勾选清单（带类型徽标 + 悬停画像 + 拖拽手柄）----
                        let list_h = (ui.available_height() * 0.27).clamp(96.0, 175.0);
                        egui::Frame::NONE
                            .fill(pal.page_bg)
                            .stroke(Stroke::new(1.0, pal.card_border))
                            .corner_radius(5.0)
                            .inner_margin(egui::Margin::same(6))
                            .show(ui, |ui| {
                                // 同样直接取 Frame::begin 扣除 margin(12)+stroke(2) 后的可用宽度
                                let list_w = ui.available_width().max(80.0);
                                ui.set_min_width(list_w);
                                ui.set_max_width(list_w);
                                egui::ScrollArea::vertical()
                                    .id_salt("pivot_field_list_scroll")
                                    .max_height(list_h)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        let q = self.pivot_ui.field_search.trim().to_lowercase();
                                        for prof in &profiles {
                                            if !q.is_empty() && !prof.name.to_lowercase().contains(&q) {
                                                continue;
                                            }
                                            let in_row = edit_model.spec.rows.iter().any(|f| f.col == prof.col);
                                            let in_col = edit_model.spec.cols.iter().any(|f| f.col == prof.col);
                                            let in_val = edit_model.spec.values.iter().any(|f| f.col == prof.col);
                                            let in_flt = edit_model.spec.filters.iter().any(|f| f.col == prof.col);
                                            let mut checked = in_row || in_col || in_val || in_flt;

                                            let row_resp = ui.horizontal(|ui| {
                                                if ui.checkbox(&mut checked, "").changed() {
                                                    if checked {
                                                        // 智能分配：数值进「值」，文本/日期进「行」
                                                        if prof.kind == FieldKind::Numeric {
                                                            edit_model.spec.values.push(ValueField {
                                                                col: prof.col,
                                                                agg: Agg::Sum,
                                                                label: None,
                                                                show_as: ShowAs::Normal,
                                                                base: None,
                                                            });
                                                            edit_model.options.val_ext.push(ValueFieldExt::default());
                                                            changed_label = Some(format!("添加值字段「{}」", prof.name));
                                                        } else {
                                                            edit_model.spec.rows.push(AxisField::plain(prof.col));
                                                            edit_model.options.row_ext.push(AxisFieldExt::default());
                                                            changed_label = Some(format!("添加行字段「{}」", prof.name));
                                                        }
                                                    } else {
                                                        remove_col_everywhere(&mut edit_model, prof.col);
                                                        changed_label = Some(format!("移除字段「{}」", prof.name));
                                                    }
                                                }
                                                let badge_col = match prof.kind {
                                                    FieldKind::Numeric => pal.accent,
                                                    FieldKind::Date => pal.info_fg,
                                                    FieldKind::Text => pal.text_weak,
                                                };
                                                let drag_lbl = ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(format!(
                                                            "[{}] {}",
                                                            prof.kind.badge(),
                                                            prof.name
                                                        ))
                                                        .size(12.0)
                                                        .color(if checked { pal.text } else { pal.text_weak })
                                                        .strong(),
                                                    )
                                                    .truncate()
                                                    .selectable(false)
                                                    .sense(Sense::drag()),
                                                );
                                                if drag_lbl.hovered() {
                                                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                                                }
                                                if drag_lbl.drag_started() {
                                                    self.pivot_ui.drag = Some(PivotDragPayload {
                                                        source: PivotDragSource::FieldList(prof.col),
                                                        col: prof.col,
                                                        label: prof.name.clone(),
                                                    });
                                                }
                                                // P2：悬停字段即刻展示画像统计（唯一值数/非空率/范围/样例）
                                                drag_lbl.on_hover_ui(|ui| {
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "{}（{}）",
                                                            prof.name,
                                                            prof.kind.badge()
                                                        ))
                                                        .strong()
                                                        .color(badge_col),
                                                    );
                                                    ui.label(format!(
                                                        "非空：{}/{} · 唯一值：{}{}",
                                                        prof.non_empty,
                                                        prof.total_rows,
                                                        prof.unique_count,
                                                        if prof.unique_count >= 1000 { "+" } else { "" }
                                                    ));
                                                    if let (Some(lo), Some(hi)) = (prof.min_num, prof.max_num) {
                                                        ui.label(format!(
                                                            "范围：{} ~ {}",
                                                            sheetcore::model::format_number(lo),
                                                            sheetcore::model::format_number(hi)
                                                        ));
                                                    }
                                                    if !prof.samples.is_empty() {
                                                        ui.label(
                                                            egui::RichText::new(format!(
                                                                "示例：{}",
                                                                prof.samples.join("、")
                                                            ))
                                                            .weak()
                                                            .size(11.0),
                                                        );
                                                    }
                                                    ui.label(
                                                        egui::RichText::new("拖动可放入下方 筛选 / 列 / 行 / 值")
                                                            .weak()
                                                            .size(11.0),
                                                    );
                                                });
                                            });
                                            let _ = row_resp;
                                        }
                                    });
                            });

                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("在以下区域间拖动字段（点击芯片可设汇总/排序/分组/筛选）：")
                                    .size(11.0)
                                    .color(pal.text_weak),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);

                        // ---- 中间：2×2 Excel 经典四宫格拖拽区（筛选 / 列 / 行 / 值）----
                        // 必须按实际水平间距 `zone_gap` 平分且不再额外 add_space，避免总宽超过 inner_w
                        // 触发 egui::SidePanel 每帧 +6px 自动向左回弹直至顶到最大宽度。
                        let zone_gap = 6.0;
                        let half_w = ((inner_w - zone_gap) * 0.5).floor().max(80.0);
                        let zone_h = ((ui.available_height() - 124.0) * 0.5).clamp(84.0, 180.0);
                        let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
                        let is_dragging = self.pivot_ui.drag.is_some();

                        let mut open_settings_req: Option<FieldSettingsPopup> = None;

                        // 第一排：筛选 | 列
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = zone_gap;
                            zone_rects[0].1 = Self::draw_drop_zone_card(
                                ui,
                                "筛选",
                                PivotZone::Filter,
                                half_w,
                                zone_h,
                                is_dragging,
                                pointer_pos,
                                |ui| {
                                    let n = edit_model.spec.filters.len();
                                    for i in 0..n {
                                        let col = edit_model.spec.filters[i].col;
                                        let fname = self.field_header_name(&edit_model, col);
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
                                            PivotDragSource::Zone(PivotZone::Filter, i),
                                            col,
                                            &fname,
                                        );
                                        chip_mid_ys[0].push(mid_y);
                                        match act {
                                            ChipAct::Click => {
                                                let items = self.distinct_items_for_col(&edit_model, col, &GroupBy::None);
                                                let keep = &edit_model.spec.filters[i].keep;
                                                let selected: std::collections::HashSet<String> = if keep.is_empty() {
                                                    items.iter().map(|it| it.key.clone()).collect()
                                                } else {
                                                    let ks: std::collections::HashSet<&str> =
                                                        keep.iter().map(String::as_str).collect();
                                                    items
                                                        .iter()
                                                        .filter(|it| ks.contains(it.key.as_str()))
                                                        .map(|it| it.key.clone())
                                                        .collect()
                                                };
                                                open_settings_req = Some(FieldSettingsPopup::Filter {
                                                    pivot_id: pid,
                                                    filter_idx: i,
                                                    selected,
                                                    search: String::new(),
                                                    distinct_items: items,
                                                });
                                            }
                                            ChipAct::Remove => {
                                                edit_model.spec.filters.remove(i);
                                                changed_label = Some(format!("移除筛选字段「{fname}」"));
                                                break;
                                            }
                                            ChipAct::None => {}
                                        }
                                    }
                                },
                            );
                            zone_rects[1].1 = Self::draw_drop_zone_card(
                                ui,
                                "列",
                                PivotZone::Col,
                                half_w,
                                zone_h,
                                is_dragging,
                                pointer_pos,
                                |ui| {
                                    let n = edit_model.spec.cols.len();
                                    for i in 0..n {
                                        let col = edit_model.spec.cols[i].col;
                                        let grp = edit_model.spec.cols[i].group.clone();
                                        let fname = self.field_header_name(&edit_model, col);
                                        let ext = edit_model.options.col_ext.get(i).cloned().unwrap_or_default();
                                        let filtered = !ext.hidden_items.is_empty() || ext.top_n.is_some();
                                        let chip_txt = if grp == GroupBy::None {
                                            fname.clone()
                                        } else {
                                            format!("{fname} ({})", grp.label())
                                        };
                                        let (act, mid_y) = draw_zone_chip(
                                            ui,
                                            &chip_txt,
                                            filtered,
                                            &mut self.pivot_ui.drag,
                                            PivotDragSource::Zone(PivotZone::Col, i),
                                            col,
                                            &fname,
                                        );
                                        chip_mid_ys[1].push(mid_y);
                                        match act {
                                            ChipAct::Click => {
                                                let items = self.distinct_items_for_col(&edit_model, col, &grp);
                                                let step = match grp {
                                                    GroupBy::Bucket(w) => format!("{w}"),
                                                    _ => "100".into(),
                                                };
                                                let tn = ext
                                                    .top_n
                                                    .map(|t| t.count.to_string())
                                                    .unwrap_or_else(|| "10".into());
                                                let fkind = profiles
                                                    .iter()
                                                    .find(|p| p.col == col)
                                                    .map(|p| p.kind)
                                                    .unwrap_or(FieldKind::Text);
                                                open_settings_req = Some(FieldSettingsPopup::Axis {
                                                    pivot_id: pid,
                                                    is_row: false,
                                                    field_idx: i,
                                                    field: edit_model.spec.cols[i].clone(),
                                                    ext,
                                                    field_kind: fkind,
                                                    bucket_step: step,
                                                    top_n_count: tn,
                                                    search: String::new(),
                                                    distinct_items: items,
                                                });
                                            }
                                            ChipAct::Remove => {
                                                edit_model.spec.cols.remove(i);
                                                if i < edit_model.options.col_ext.len() {
                                                    edit_model.options.col_ext.remove(i);
                                                }
                                                changed_label = Some(format!("移除列字段「{fname}」"));
                                                break;
                                            }
                                            ChipAct::None => {}
                                        }
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);
                        // 第二排：行 | 值
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = zone_gap;
                            zone_rects[2].1 = Self::draw_drop_zone_card(
                                ui,
                                "行",
                                PivotZone::Row,
                                half_w,
                                zone_h,
                                is_dragging,
                                pointer_pos,
                                |ui| {
                                    let n = edit_model.spec.rows.len();
                                    for i in 0..n {
                                        let col = edit_model.spec.rows[i].col;
                                        let grp = edit_model.spec.rows[i].group.clone();
                                        let fname = self.field_header_name(&edit_model, col);
                                        let ext = edit_model.options.row_ext.get(i).cloned().unwrap_or_default();
                                        let filtered = !ext.hidden_items.is_empty() || ext.top_n.is_some();
                                        let chip_txt = if grp == GroupBy::None {
                                            fname.clone()
                                        } else {
                                            format!("{fname} ({})", grp.label())
                                        };
                                        let (act, mid_y) = draw_zone_chip(
                                            ui,
                                            &chip_txt,
                                            filtered,
                                            &mut self.pivot_ui.drag,
                                            PivotDragSource::Zone(PivotZone::Row, i),
                                            col,
                                            &fname,
                                        );
                                        chip_mid_ys[2].push(mid_y);
                                        match act {
                                            ChipAct::Click => {
                                                let items = self.distinct_items_for_col(&edit_model, col, &grp);
                                                let step = match grp {
                                                    GroupBy::Bucket(w) => format!("{w}"),
                                                    _ => "100".into(),
                                                };
                                                let tn = ext
                                                    .top_n
                                                    .map(|t| t.count.to_string())
                                                    .unwrap_or_else(|| "10".into());
                                                let fkind = profiles
                                                    .iter()
                                                    .find(|p| p.col == col)
                                                    .map(|p| p.kind)
                                                    .unwrap_or(FieldKind::Text);
                                                open_settings_req = Some(FieldSettingsPopup::Axis {
                                                    pivot_id: pid,
                                                    is_row: true,
                                                    field_idx: i,
                                                    field: edit_model.spec.rows[i].clone(),
                                                    ext,
                                                    field_kind: fkind,
                                                    bucket_step: step,
                                                    top_n_count: tn,
                                                    search: String::new(),
                                                    distinct_items: items,
                                                });
                                            }
                                            ChipAct::Remove => {
                                                edit_model.spec.rows.remove(i);
                                                if i < edit_model.options.row_ext.len() {
                                                    edit_model.options.row_ext.remove(i);
                                                }
                                                changed_label = Some(format!("移除行字段「{fname}」"));
                                                break;
                                            }
                                            ChipAct::None => {}
                                        }
                                    }
                                },
                            );
                            zone_rects[3].1 = Self::draw_drop_zone_card(
                                ui,
                                "值",
                                PivotZone::Value,
                                half_w,
                                zone_h,
                                is_dragging,
                                pointer_pos,
                                |ui| {
                                    let n = edit_model.spec.values.len();
                                    for i in 0..n {
                                        let vf = &edit_model.spec.values[i];
                                        let col = vf.col;
                                        let fname = self.field_header_name(&edit_model, col);
                                        let caption = vf
                                            .label
                                            .clone()
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or_else(|| format!("{}:{}", vf.agg.label(), fname));
                                        let has_bar = edit_model
                                            .options
                                            .val_ext
                                            .get(i)
                                            .is_some_and(|e| e.data_bar);
                                        let chip_txt = if vf.show_as != ShowAs::Normal {
                                            format!("{caption} [{}]", vf.show_as.label())
                                        } else {
                                            caption
                                        };
                                        let (act, mid_y) = draw_zone_chip(
                                            ui,
                                            &chip_txt,
                                            has_bar || vf.show_as != ShowAs::Normal,
                                            &mut self.pivot_ui.drag,
                                            PivotDragSource::Zone(PivotZone::Value, i),
                                            col,
                                            &fname,
                                        );
                                        chip_mid_ys[3].push(mid_y);
                                        match act {
                                            ChipAct::Click => {
                                                let fmt = edit_model
                                                    .options
                                                    .val_ext
                                                    .get(i)
                                                    .and_then(|e| e.num_format.clone())
                                                    .unwrap_or_default();
                                                open_settings_req = Some(FieldSettingsPopup::Value {
                                                    pivot_id: pid,
                                                    val_idx: i,
                                                    name_draft: vf.label.clone().unwrap_or_default(),
                                                    fmt_draft: fmt,
                                                    field: vf.clone(),
                                                    extra: edit_model.options.val_ext.get(i).cloned().unwrap_or_default(),
                                                });
                                            }
                                            ChipAct::Remove => {
                                                edit_model.spec.values.remove(i);
                                                if i < edit_model.options.val_ext.len() {
                                                    edit_model.options.val_ext.remove(i);
                                                }
                                                changed_label = Some(format!("移除值字段「{fname}」"));
                                                break;
                                            }
                                            ChipAct::None => {}
                                        }
                                    }
                                },
                            );
                        });

                        if let Some(req) = open_settings_req {
                            self.pivot_ui.field_settings = Some(req);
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
                                if ctx.input(|i| i.pointer.any_released()) {
                                    let hit_zone = pointer_pos.and_then(|p| {
                                        zone_rects
                                            .iter()
                                            .enumerate()
                                            .find(|(_, (_, r))| r.contains(p))
                                            .map(|(zi, (z, _))| (zi, *z, p.y))
                                    });
                                    if let Some((zi, tz, py)) = hit_zone {
                                        let insert_at = chip_mid_ys[zi]
                                            .iter()
                                            .take_while(|&&my| py > my)
                                            .count();
                                        let fkind = profiles
                                            .iter()
                                            .find(|p| p.col == payload.col)
                                            .map(|p| p.kind)
                                            .unwrap_or(FieldKind::Text);
                                        if apply_field_drop(
                                            &mut edit_model,
                                            &payload,
                                            tz,
                                            Some(insert_at),
                                            fkind,
                                        ) {
                                            changed_label =
                                                Some(format!("拖动字段「{}」", payload.label));
                                        }
                                    } else if let PivotDragSource::Zone(src_z, src_i) = payload.source {
                                        // 拖到四宫格外部即移除该字段（经典 Excel 拖出移除手感）
                                        remove_from_zone(&mut edit_model, src_z, src_i);
                                        changed_label = Some(format!("拖出移除字段「{}」", payload.label));
                                    }
                                    self.pivot_ui.drag = None;
                                }
                            }
                        }

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);

                        // ---- 底部快捷栏：样式主题条 / 关联控件 / 数据条 / 延迟更新 ----
                        // 使用换行容器避免窄侧边栏下横向溢出顶宽面板
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                            ui.label(egui::RichText::new("配色").size(11.0).color(pal.text_weak));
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
                                        if active { 2.0 } else { 1.0 },
                                        if active { pal.accent } else { pal.card_border },
                                    ),
                                    egui::StrokeKind::Inside,
                                );
                                if resp.on_hover_text(th.label()).clicked() {
                                    edit_model.options.style_theme = *th;
                                    edit_model.options.style_name = None;
                                    changed_label = Some(format!("切换主题：{}", th.label()));
                                }
                            }
                        });
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            if ui.small_button("切片器…").clicked() {
                                open_slicers = true;
                            }
                            if ui.small_button("透视图").clicked() {
                                create_chart = true;
                            }
                            if ui.small_button("日程表").clicked() {
                                open_timeline = true;
                            }
                        });

                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .checkbox(&mut edit_model.options.show_data_bars, "数据条")
                                .on_hover_text("在数值列中绘制直观占比条")
                                .changed()
                            {
                                changed_label = Some("切换内置数据条".into());
                            }
                            if ui
                                .checkbox(&mut edit_model.options.row_grand_totals, "行总计")
                                .changed()
                            {
                                changed_label = Some("切换行总计".into());
                            }
                            if ui
                                .checkbox(&mut edit_model.options.col_grand_totals, "列总计")
                                .changed()
                            {
                                changed_label = Some("切换列总计".into());
                            }
                        });

                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .checkbox(
                                    &mut edit_model.options.defer_layout_update,
                                    "延迟布局更新",
                                )
                                .on_hover_text("开启后拖放多个字段时暂不重算，点「更新」后一次性刷新")
                                .changed()
                            {
                                defer_toggled = Some(edit_model.options.defer_layout_update);
                            }
                            if edit_model.options.defer_layout_update {
                                if ui_kit::primary_button(ui, "更新").clicked() {
                                    manual_refresh = true;
                                }
                            } else if ui
                                .checkbox(&mut edit_model.options.auto_refresh, "源改自动刷")
                                .changed()
                            {
                                auto_refresh_toggled = Some(edit_model.options.auto_refresh);
                            }
                        });

                        if let Some(lbl) = changed_label {
                            dirty_label = Some(lbl);
                        }
            },
        );
        let dirty_spec = dirty_label.map(|lbl| (edit_model, lbl));

        if close_clicked {
            self.pivot_ui.sidebar_open = false;
            self.pivot_ui.sidebar_pinned = false;
            self.pivot_ui.sidebar_dismissed_id = Some(pid);
        }
        if let Some(defer) = defer_toggled {
            if !self.edit_blocked()
                && let Some(slot) = self.wb.pivots.iter_mut().find(|p| p.id == pid)
            {
                slot.options.defer_layout_update = defer;
                slot.modified = true;
                self.wb.dirty = true;
                if !defer && self.pivot_ui.pending_undo_pivots_before.is_some() {
                    manual_refresh = true;
                }
            }
        }
        if let Some(ar) = auto_refresh_toggled {
            if !self.edit_blocked()
                && let Some(slot) = self.wb.pivots.iter_mut().find(|p| p.id == pid)
            {
                slot.options.auto_refresh = ar;
                slot.modified = true;
                self.wb.dirty = true;
                if ar {
                    let stale = self
                        .source_sheet_index_of(&self.wb.pivots[pidx])
                        .is_some_and(|si| {
                            self.wb.sheets[si].cell_revision()
                                != self.wb.pivots[pidx].last_source_rev
                        });
                    if stale {
                        self.recompute_pivot_by_id(pid, "开启透视表自动刷新", false);
                    }
                }
            }
        }
        if open_change_source {
            self.run_pivot_command("PivotChangeSource");
        }
        if open_options {
            self.run_pivot_command("PivotOptionsDialog");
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
        if let Some((mut updated, lbl)) = dirty_spec {
            if !self.edit_blocked() {
                self.capture_pivot_undo_before();
                updated.ensure_ext_synced();
                let defer = updated.options.defer_layout_update;
                if let Some(slot) = self.wb.pivots.iter_mut().find(|p| p.id == pid) {
                    // Preserve full `last_meta` without cloning it every frame (needed when `defer` is on).
                    updated.last_meta = std::mem::take(&mut slot.last_meta);
                    *slot = updated;
                }
                if !defer {
                    self.recompute_pivot_by_id(pid, &lbl, true);
                } else {
                    self.status = format!("已暂存「{lbl}」，点击侧边栏「更新」以应用全部布局变更");
                }
            }
        } else if manual_refresh && !self.edit_blocked() {
            self.recompute_pivot_by_id(pid, "更新透视表布局", true);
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
            Stroke::new(1.8, pal.accent)
        } else if is_dragging {
            Stroke::new(1.2, pal.accent.gamma_multiply(0.55))
        } else {
            Stroke::new(1.0, pal.card_border)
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
        egui::ScrollArea::vertical()
            .id_salt(("pivot_zone_scroll", zone as u8))
            .max_height((inner.height() - 18.0).max(32.0))
            .auto_shrink([false, false])
            .show(&mut child, content);
        rect
    }

    fn distinct_items_for_col(
        &mut self,
        model: &PivotTableModel,
        col: u32,
        group: &GroupBy,
    ) -> Vec<DistinctFieldItem> {
        let Some(si) = self.source_sheet_index_of(model) else {
            return Vec::new();
        };
        let sheet_id = self.wb.sheets[si].identity;
        let rev = self.wb.sheets[si].cell_revision();
        let src = model.spec.source;
        let grp_key = format!("{group:?}");
        let key = (self.doc_uid, sheet_id, rev, src, col, grp_key);
        if let Some(cached) = self.pivot_ui.distinct_items_cache.get(&key) {
            return cached.clone();
        }
        let items = sheetcore::formula::with_date_system(self.wb.date_system, || {
            distinct_field_items_with_styles(
                &self.wb.sheets[si],
                Some(&self.wb.styles),
                src,
                col,
                group,
            )
        });
        if self.pivot_ui.distinct_items_cache.len() >= 64 {
            self.pivot_ui.distinct_items_cache.clear();
        }
        self.pivot_ui.distinct_items_cache.insert(key, items.clone());
        items
    }

    // =========================================================================
    // 3. 字段设置弹窗（值设置 / 行列分组排序TopN筛选 / 页筛选）
    // =========================================================================

    pub(crate) fn draw_pivot_field_settings_popup(&mut self, ctx: &egui::Context) {
        let Some(mut popup) = self.pivot_ui.field_settings.take() else {
            return;
        };
        let snap_before = self.wb.pivots.clone();
        let mut open = true;
        let mut apply_id: Option<(u64, String)> = None;
        let mut keep_open = true;

        match &mut popup {
            FieldSettingsPopup::Value {
                pivot_id,
                val_idx,
                name_draft,
                fmt_draft,
                field: vf,
                extra: vext,
            } => {
                let pid = *pivot_id;
                let vi = *val_idx;
                let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
                    return;
                };
                if vi >= self.wb.pivots[pidx].spec.values.len() {
                    return;
                }
                self.wb.pivots[pidx].ensure_ext_synced();
                let model = self.wb.pivots[pidx].clone();
                let model = &model;
                let fname = self.field_header_name(&self.wb.pivots[pidx], vf.col);

                ui_kit::window(ctx, &format!("值字段设置 · {fname}"), 420.0)
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        egui::Grid::new("pivot_val_set_grid")
                            .num_columns(2)
                            .spacing([10.0, 6.0])
                            .show(ui, |ui| {
                                ui.label("自定义名称");
                                ui.add(
                                    egui::TextEdit::singleline(name_draft)
                                        .desired_width(240.0)
                                        .hint_text(format!("{}:{}", vf.agg.label(), fname)),
                                );
                                ui.end_row();

                                ui.label("汇总方式");
                                egui::ComboBox::from_id_salt("pvs_agg")
                                    .selected_text(vf.agg.label())
                                    .width(240.0)
                                    .show_ui(ui, |ui| {
                                        for &a in Agg::ALL {
                                            if ui.selectable_label(vf.agg == a, a.label()).clicked() {
                                                vf.agg = a;
                                            }
                                        }
                                    });
                                ui.end_row();

                                ui.label("值显示方式");
                                egui::ComboBox::from_id_salt("pvs_showas")
                                    .selected_text(vf.show_as.label())
                                    .width(240.0)
                                    .show_ui(ui, |ui| {
                                        for &sa in ShowAs::ALL {
                                            if ui.selectable_label(vf.show_as == sa, sa.label()).clicked() {
                                                vf.show_as = sa;
                                            }
                                        }
                                    });
                                ui.end_row();

                                if matches!(
                                    vf.show_as,
                                    ShowAs::PercentOfItem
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
                                    } else {
                                        axes.rows.last().or_else(|| axes.cols.last())
                                    }
                                    .map(|f| f.col);
                                    let selected = vf.base.as_ref().map(|(f, _)| *f).or(default);
                                    ui.label("基准字段");
                                    egui::ComboBox::from_id_salt("pivot_base_field")
                                        .selected_text(
                                            selected
                                                .map(|f| self.field_header_name(model, f))
                                                .unwrap_or_default(),
                                        )
                                        .show_ui(ui, |ui| {
                                            for axis in axes.rows.iter().chain(&axes.cols) {
                                                if ui
                                                    .selectable_label(
                                                        selected == Some(axis.col),
                                                        self.field_header_name(model, axis.col),
                                                    )
                                                    .clicked()
                                                {
                                                    vf.base =
                                                        Some((axis.col, PREVIOUS_ITEM.to_owned()));
                                                }
                                            }
                                        });
                                    ui.end_row();
                                    if difference && let Some(col) = selected {
                                        ui.label("基准项");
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
                                        let base_items = self.distinct_items_for_col(model, col, &grp);
                                        let display = |item: &str| match item {
                                            PREVIOUS_ITEM => "（上一项）".to_owned(),
                                            NEXT_ITEM => "（下一项）".to_owned(),
                                            _ => base_items
                                                .iter()
                                                .find(|it| it.key == item)
                                                .map(|it| it.label.clone())
                                                .unwrap_or_else(|| item.to_owned()),
                                        };
                                        egui::ComboBox::from_id_salt("pivot_base_item")
                                            .selected_text(display(&item))
                                            .show_ui(ui, |ui| {
                                                for (choice_key, choice_label) in [
                                                    (PREVIOUS_ITEM.to_owned(), "（上一项）".to_owned()),
                                                    (NEXT_ITEM.to_owned(), "（下一项）".to_owned()),
                                                ]
                                                .into_iter()
                                                .chain(
                                                    base_items
                                                        .iter()
                                                        .map(|it| (it.key.clone(), it.label.clone())),
                                                ) {
                                                    if ui
                                                        .selectable_label(
                                                            item == choice_key,
                                                            &choice_label,
                                                        )
                                                        .clicked()
                                                    {
                                                        vf.base = Some((col, choice_key));
                                                    }
                                                }
                                            });
                                        ui.end_row();
                                    }
                                }
                                ui.label("数字格式");
                                egui::ComboBox::from_id_salt("pvs_fmt")
                                    .selected_text(if fmt_draft.is_empty() {
                                        "自动（推荐）"
                                    } else {
                                        fmt_draft.as_str()
                                    })
                                    .width(240.0)
                                    .show_ui(ui, |ui| {
                                        for &(lbl, code) in NUMBER_FORMAT_PRESETS {
                                            if ui.selectable_label(fmt_draft == code, lbl).clicked() {
                                                *fmt_draft = code.to_string();
                                            }
                                        }
                                    });
                                ui.end_row();

                                ui.label("自定义格式码");
                                ui.add(
                                    egui::TextEdit::singleline(fmt_draft)
                                        .desired_width(240.0)
                                        .hint_text("留空按汇总/百分比自动匹配"),
                                );
                                ui.end_row();

                                ui.label("可视化增强");
                                ui.checkbox(&mut vext.data_bar, "在此值列显示格内数据条");
                                ui.end_row();
                            });

                        ui.add_space(6.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui_kit::secondary_button(ui, "取消").clicked() {
                                    keep_open = false;
                                }
                                if ui_kit::primary_button(ui, "应用").clicked() {
                                    if !self.edit_blocked() {
                                        vf.label = (!name_draft.trim().is_empty())
                                            .then(|| name_draft.trim().to_string());
                                        vext.num_format = (!fmt_draft.trim().is_empty())
                                            .then(|| fmt_draft.trim().to_string());
                                        self.wb.pivots[pidx].spec.values[vi] = vf.clone();
                                        self.wb.pivots[pidx].options.val_ext[vi] = vext.clone();
                                        apply_id = Some((pid, format!("修改值字段「{fname}」设置")));
                                    }
                                    keep_open = false;
                                }
                            });
                        });
                    });
            }
            FieldSettingsPopup::Axis {
                pivot_id,
                is_row,
                field_idx,
                field,
                ext,
                field_kind,
                bucket_step,
                top_n_count,
                search,
                distinct_items,
            } => {
                let pid = *pivot_id;
                let fi = *field_idx;
                let row_flag = *is_row;
                let fkind = *field_kind;
                let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
                    return;
                };
                self.wb.pivots[pidx].ensure_ext_synced();
                let axis_len = if row_flag {
                    self.wb.pivots[pidx].spec.rows.len()
                } else {
                    self.wb.pivots[pidx].spec.cols.len()
                };
                if fi >= axis_len {
                    return;
                }
                let model_snap = self.wb.pivots[pidx].clone();
                let fname = self.field_header_name(&model_snap, field.col);
                let val_names: Vec<String> = model_snap
                    .spec
                    .values
                    .iter()
                    .map(|v| {
                        v.label
                            .clone()
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| {
                                format!("{}:{}", v.agg.label(), self.field_header_name(&model_snap, v.col))
                            })
                    })
                    .collect();
                let mut group_changed = false;
                let mut quick_ym = false;

                ui_kit::window(ctx, &format!("字段设置 · {fname}"), 420.0)
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        egui::Grid::new("pivot_axis_set_grid")
                            .num_columns(2)
                            .spacing([10.0, 6.0])
                            .show(ui, |ui| {
                                ui.label("分组方式");
                                ui.horizontal(|ui| {
                                    egui::ComboBox::from_id_salt("pas_grp")
                                        .selected_text(field.group.label())
                                        .width(135.0)
                                        .show_ui(ui, |ui| {
                                            for g in [
                                                GroupBy::None,
                                                GroupBy::Year,
                                                GroupBy::Quarter,
                                                GroupBy::Month,
                                                GroupBy::Week,
                                                GroupBy::Day,
                                            ] {
                                                if ui.selectable_label(field.group == g, g.label()).clicked() {
                                                    field.group = g;
                                                    group_changed = true;
                                                }
                                            }
                                            let is_b = matches!(field.group, GroupBy::Bucket(_));
                                            if ui.selectable_label(is_b, "按数值区间").clicked() && !is_b {
                                                let w = bucket_step.trim().parse::<f64>().unwrap_or(100.0).max(0.01);
                                                field.group = GroupBy::Bucket(w);
                                                group_changed = true;
                                            }
                                        });
                                    if matches!(field.group, GroupBy::Bucket(_)) {
                                        ui.label("步长");
                                        if ui
                                            .add(egui::TextEdit::singleline(bucket_step).desired_width(60.0))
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
                                        && ui
                                            .small_button("年+月组合")
                                            .on_hover_text("一键展开为「按年 → 按月」两级层次")
                                            .clicked()
                                    {
                                        quick_ym = true;
                                    }
                                });
                                ui.end_row();

                                ui.label("排序方式");
                                egui::ComboBox::from_id_salt("pas_sort")
                                    .selected_text(ext.sort.label())
                                    .width(230.0)
                                    .show_ui(ui, |ui| {
                                        if ui.selectable_label(ext.sort == FieldSortMode::PinyinAsc, "标签升序 (A→Z)").clicked() {
                                            ext.sort = FieldSortMode::PinyinAsc;
                                        }
                                        if ui.selectable_label(ext.sort == FieldSortMode::PinyinDesc, "标签降序 (Z→A)").clicked() {
                                            ext.sort = FieldSortMode::PinyinDesc;
                                        }
                                        for (vi, vn) in val_names.iter().enumerate() {
                                            if ui.selectable_label(ext.sort == FieldSortMode::ValueDesc(vi), format!("按「{vn}」降序")).clicked() {
                                                ext.sort = FieldSortMode::ValueDesc(vi);
                                            }
                                            if ui.selectable_label(ext.sort == FieldSortMode::ValueAsc(vi), format!("按「{vn}」升序")).clicked() {
                                                ext.sort = FieldSortMode::ValueAsc(vi);
                                            }
                                        }
                                        if ui.selectable_label(ext.sort == FieldSortMode::Source, "数据源顺序").clicked() {
                                            ext.sort = FieldSortMode::Source;
                                        }
                                    });
                                ui.end_row();

                                ui.label("Top N 筛选");
                                ui.horizontal(|ui| {
                                    let mut on = ext.top_n.is_some();
                                    if ui.checkbox(&mut on, "").changed() {
                                        if on {
                                            let cnt = top_n_count.trim().parse::<usize>().unwrap_or(10).max(1);
                                            ext.top_n = Some(TopNFilter {
                                                kind: TopNKind::Top,
                                                count: cnt,
                                                value_idx: 0,
                                            });
                                        } else {
                                            ext.top_n = None;
                                        }
                                    }
                                    if let Some(tn) = ext.top_n.as_mut() {
                                        egui::ComboBox::from_id_salt("pas_tn_kind")
                                            .selected_text(if tn.kind == TopNKind::Top { "前" } else { "后" })
                                            .width(46.0)
                                            .show_ui(ui, |ui| {
                                                ui.selectable_value(&mut tn.kind, TopNKind::Top, "前");
                                                ui.selectable_value(&mut tn.kind, TopNKind::Bottom, "后");
                                            });
                                        if ui
                                            .add(egui::TextEdit::singleline(top_n_count).desired_width(42.0))
                                            .changed()
                                            && let Ok(c) = top_n_count.trim().parse::<usize>()
                                            && c > 0
                                        {
                                            tn.count = c;
                                        }
                                        ui.label("项");
                                        if val_names.len() > 1 {
                                            let cur_vi = tn.value_idx.min(val_names.len() - 1);
                                            tn.value_idx = cur_vi;
                                            egui::ComboBox::from_id_salt("pas_tn_val")
                                                .selected_text(&val_names[cur_vi])
                                                .width(108.0)
                                                .show_ui(ui, |ui| {
                                                    for (vi, vn) in val_names.iter().enumerate() {
                                                        ui.selectable_value(&mut tn.value_idx, vi, vn);
                                                    }
                                                });
                                        }
                                    } else {
                                        ui.label(egui::RichText::new("关闭（显示全部）").weak());
                                    }
                                });
                                ui.end_row();

                                ui.label("分类汇总");
                                ui.checkbox(&mut ext.show_subtotal, "为此字段显示分类汇总");
                                ui.end_row();
                            });

                        ui.add_space(6.0);
                        ui.separator();
                        ui.label(egui::RichText::new("筛选项目").strong().size(12.0));
                        ui.add_space(2.0);
                        let mut sel_set: std::collections::HashSet<String> = distinct_items
                            .iter()
                            .filter(|it| !ext.hidden_items.iter().any(|h| h == &it.key))
                            .map(|it| it.key.clone())
                            .collect();
                        let flt_w = ui.available_width().max(200.0);
                        let flt_out = ui_kit::filter_list_box(
                            ui,
                            ui_kit::FilterListConfig {
                                scroll_salt: "pas_items_scroll",
                                width: flt_w,
                                list_height: 150.0,
                                search_hint: "搜索项目…",
                                empty_text: "无匹配项",
                                row_height: 22.0,
                            },
                            search,
                            distinct_items,
                            |it| it.key.as_str(),
                            |it| it.label.as_str(),
                            pivot_item_matches_query,
                            &mut sel_set,
                        );
                        if flt_out.changed {
                            ext.hidden_items = distinct_items
                                .iter()
                                .filter(|it| !sel_set.contains(&it.key))
                                .map(|it| it.key.clone())
                                .collect();
                        }

                        ui.add_space(6.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui_kit::secondary_button(ui, "取消").clicked() {
                                    keep_open = false;
                                }
                                if ui_kit::primary_button(ui, "应用").clicked() {
                                    if !self.edit_blocked() {
                                        if row_flag {
                                            self.wb.pivots[pidx].spec.rows[fi] = field.clone();
                                            self.wb.pivots[pidx].options.row_ext[fi] = ext.clone();
                                        } else {
                                            self.wb.pivots[pidx].spec.cols[fi] = field.clone();
                                            self.wb.pivots[pidx].options.col_ext[fi] = ext.clone();
                                        }
                                        apply_id = Some((pid, format!("修改字段「{fname}」设置")));
                                    }
                                    keep_open = false;
                                }
                            });
                        });
                    });

                if quick_ym {
                    if !self.edit_blocked() {
                        let col = field.col;
                        if row_flag {
                            let has_sibling_month = self.wb.pivots[pidx]
                                .spec
                                .rows
                                .iter()
                                .any(|f| f.col == col && f.group == GroupBy::Month);
                            self.wb.pivots[pidx].spec.rows[fi].group = GroupBy::Year;
                            self.wb.pivots[pidx].options.row_ext[fi].hidden_items.clear();
                            if !has_sibling_month {
                                self.wb.pivots[pidx].spec.rows.insert(
                                    fi + 1,
                                    AxisField {
                                        col,
                                        group: GroupBy::Month,
                                    },
                                );
                                self.wb.pivots[pidx]
                                    .options
                                    .row_ext
                                    .insert(fi + 1, AxisFieldExt::default());
                            }
                        } else {
                            let has_sibling_month = self.wb.pivots[pidx]
                                .spec
                                .cols
                                .iter()
                                .any(|f| f.col == col && f.group == GroupBy::Month);
                            self.wb.pivots[pidx].spec.cols[fi].group = GroupBy::Year;
                            self.wb.pivots[pidx].options.col_ext[fi].hidden_items.clear();
                            if !has_sibling_month {
                                self.wb.pivots[pidx].spec.cols.insert(
                                    fi + 1,
                                    AxisField {
                                        col,
                                        group: GroupBy::Month,
                                    },
                                );
                                self.wb.pivots[pidx]
                                    .options
                                    .col_ext
                                    .insert(fi + 1, AxisFieldExt::default());
                            }
                        }
                        apply_id = Some((pid, format!("「{fname}」按年+月层次组合")));
                    }
                    keep_open = false;
                } else if group_changed {
                    let new_items = self.distinct_items_for_col(&model_snap, field.col, &field.group);
                    *distinct_items = new_items;
                    ext.hidden_items.clear();
                }
            }
            FieldSettingsPopup::Filter {
                pivot_id,
                filter_idx,
                selected,
                search,
                distinct_items,
            } => {
                let pid = *pivot_id;
                let fi = *filter_idx;
                let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
                    return;
                };
                if fi >= self.wb.pivots[pidx].spec.filters.len() {
                    return;
                }
                let col = self.wb.pivots[pidx].spec.filters[fi].col;
                let fname = self.field_header_name(&self.wb.pivots[pidx], col);
                let pal = theme::palette();

                ui_kit::window(ctx, &format!("报表筛选 · {fname}"), 340.0)
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        let flt_w = ui.available_width().max(220.0);
                        let _ = ui_kit::filter_list_box(
                            ui,
                            ui_kit::FilterListConfig {
                                scroll_salt: "pfs_scroll",
                                width: flt_w,
                                list_height: 210.0,
                                search_hint: "搜索筛选值…",
                                empty_text: "无匹配项",
                                row_height: 22.0,
                            },
                            search,
                            distinct_items,
                            |it| it.key.as_str(),
                            |it| it.label.as_str(),
                            pivot_item_matches_query,
                            selected,
                        );
                        ui.add_space(4.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui_kit::secondary_button(ui, "取消").clicked() {
                                    keep_open = false;
                                }
                                let can_confirm = !selected.is_empty() || distinct_items.is_empty();
                                let ok_resp = ui.add_enabled(
                                    can_confirm,
                                    egui::Button::new(
                                        egui::RichText::new("确定")
                                            .size(12.0)
                                            .color(if can_confirm {
                                                pal.on_accent()
                                            } else {
                                                pal.text_muted
                                            }),
                                    )
                                    .fill(if can_confirm { pal.accent } else { pal.page_bg })
                                    .corner_radius(4.0)
                                    .min_size(Vec2::new(56.0, 24.0)),
                                );
                                if !can_confirm {
                                    ok_resp.on_disabled_hover_text("请至少勾选一项");
                                } else if ok_resp.clicked() {
                                    if !self.edit_blocked() {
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
                                        self.wb.pivots[pidx].spec.filters[fi].keep = new_keep;
                                        apply_id = Some((pid, format!("报表筛选「{fname}」")));
                                    }
                                    keep_open = false;
                                }
                            });
                        });
                    });
            }
        }

        if let Some((pid, lbl)) = apply_id {
            self.pivot_ui.pending_undo_pivots_before = Some(snap_before);
            self.recompute_pivot_by_id(pid, &lbl, true);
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

        // 拾取模式：非模态悬浮条，支持切换工作表拖选新数据源区域
        if dlg.picking {
            if self.grid_press.is_some() {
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
            let bar_out = ui_kit::window(ctx, "拾取新数据源区域", 450.0)
                .collapsible(false)
                .resizable(false)
                .block_background(false)
                .anchor(Align2::CENTER_TOP, [0.0, 96.0])
                .open(&mut bar_open)
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(
                            "请在表格中拖选新数据源区域（支持切换工作表），松开鼠标自动回填",
                        )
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
                            if ui_kit::secondary_button(ui, "取消").clicked() {
                                cancel_pick = true;
                            }
                            if ui_kit::primary_button(ui, "完成拾取").clicked() {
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
                self.pivot_ui.change_source = Some(dlg);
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
                dlg.source_text = format!(
                    "{}:{}",
                    cell_name(rect.0, rect.1),
                    cell_name(rect.2, rect.3)
                );
                dlg.error_msg = None;
                dlg.picking = false;
                dlg.pick_saw_grid_press = false;
                if self.sheet_idx != dlg.orig_sheet_idx && dlg.orig_sheet_idx < self.wb.sheets.len() {
                    self.load_sheet_view(dlg.orig_sheet_idx);
                }
                self.sel = dlg.orig_sel;
                self.sel_end = dlg.orig_sel_end;
                self.status = format!(
                    "已拾取新数据源 {}!{}",
                    self.wb.sheet(picked_si).name,
                    dlg.source_text
                );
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
        let will_clamp_auto_expand = parsed_preview.as_ref().ok().is_some_and(|&(si, rect)| {
            dlg.auto_expand
                && detect_expanded_source_excluding(
                    &self.wb.sheets[si],
                    rect,
                    &existing_pivot_rects(&self.wb, si),
                )
                .is_some()
        });

        let mut open = true;
        let mut confirm = false;
        let mut cancel = false;
        let mut start_pick = false;
        let mut switched_sheet: Option<usize> = None;

        ui_kit::window(ctx, "更改数据透视表数据源", 490.0)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(format!("透视表「{pivot_name}」 · 当前源：{current_src_desc}"))
                        .size(12.0)
                        .color(pal.text_weak),
                );
                ui.add_space(6.0);
                egui::Grid::new("pivot_change_src_grid")
                    .num_columns(2)
                    .spacing([10.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("源工作表");
                        let cur_name = sheet_names
                            .get(dlg.source_sheet_idx)
                            .cloned()
                            .unwrap_or_default();
                        egui::ComboBox::from_id_salt("pivot_chg_src_sheet")
                            .selected_text(&cur_name)
                            .width(180.0)
                            .show_ui(ui, |ui| {
                                for (si, name) in sheet_names.iter().enumerate() {
                                    if ui
                                        .selectable_label(dlg.source_sheet_idx == si, name)
                                        .clicked()
                                        && dlg.source_sheet_idx != si
                                    {
                                        switched_sheet = Some(si);
                                    }
                                }
                            });
                        ui.end_row();

                        ui.label("数据区域");
                        ui.horizontal(|ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut dlg.source_text)
                                    .desired_width(210.0)
                                    .hint_text("如 A1:H19、A:H 或 Sheet2!A1:D10"),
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
                            if ui
                                .small_button("拾取")
                                .on_hover_text("在工作表中拖选新数据源区域（支持切换工作表）")
                                .clicked()
                            {
                                start_pick = true;
                            }
                        });
                        ui.end_row();

                        ui.label("新增行扩展");
                        ui.checkbox(&mut dlg.auto_expand, "刷新时自动包含下方新增行");
                        ui.end_row();
                    });

                ui.add_space(6.0);
                match &parsed_preview {
                    Ok((si, rect)) => {
                        let sh_name = sheet_names.get(*si).map(String::as_str).unwrap_or("");
                        ui.label(
                            egui::RichText::new(format!(
                                "预览：将切换为「{sh_name}」{}:{}（{} 行数据 × {} 列字段）",
                                cell_name(rect.0, rect.1),
                                cell_name(rect.2, rect.3),
                                rect.2.saturating_sub(rect.0),
                                rect.3.saturating_sub(rect.1) + 1
                            ))
                            .size(11.5)
                            .color(pal.info_fg),
                        );
                        if will_clamp_auto_expand {
                            ui.label(
                                egui::RichText::new(
                                    "提示：所选区域下方已有连续数据，保存时将自动关闭「新增行扩展」以锁定当前范围。",
                                )
                                .size(11.5)
                                .color(pal.warn_fg),
                            );
                        }
                    }
                    Err(msg) => {
                        ui.label(egui::RichText::new(msg).size(11.5).color(pal.warn_fg));
                    }
                }

                if let Some(err) = &dlg.error_msg {
                    ui.add_space(6.0);
                    let w = ui.available_width();
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(
                            pal.err_fg.r(),
                            pal.err_fg.g(),
                            pal.err_fg.b(),
                            22,
                        ))
                        .stroke(Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(
                                pal.err_fg.r(),
                                pal.err_fg.g(),
                                pal.err_fg.b(),
                                110,
                            ),
                        ))
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::symmetric(8, 5))
                        .show(ui, |ui| {
                            ui.set_width((w - 18.0).max(200.0));
                            ui.label(egui::RichText::new(err).size(12.0).color(pal.err_fg));
                        });
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::secondary_button(ui, "取消").clicked() {
                            cancel = true;
                        }
                        if ui_kit::primary_button(ui, "确定并刷新").clicked() {
                            confirm = true;
                        }
                    });
                });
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
            self.status = "请在表格中拖选新数据源区域（支持切换工作表），松开鼠标自动填入".into();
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

    pub(crate) fn draw_pivot_options_dialog(&mut self, ctx: &egui::Context) {
        let Some(pid) = self.pivot_ui.options_pivot_id else {
            self.pivot_ui.options_draft = None;
            return;
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            self.pivot_ui.options_pivot_id = None;
            self.pivot_ui.options_draft = None;
            return;
        };
        if self
            .pivot_ui
            .options_draft
            .as_ref()
            .is_none_or(|d| d.pivot_id != pid)
        {
            let p = self.wb.pivots[pidx].clone();
            let src_si = self
                .source_sheet_index_of(&p)
                .unwrap_or_else(|| self.sheet_idx.min(self.wb.sheets.len().saturating_sub(1)));
            if self.pivot_ui.source_range_edit.trim().is_empty() {
                self.pivot_ui.source_range_edit = format!(
                    "{}:{}",
                    cell_name(p.spec.source.0, p.spec.source.1),
                    cell_name(p.spec.source.2, p.spec.source.3)
                );
            }
            self.pivot_ui.options_draft = Some(PivotOptionsDraft {
                pivot_id: pid,
                err_enabled: p.options.error_cell_text.is_some(),
                err_txt: p.options.error_cell_text.clone().unwrap_or_default(),
                source_sheet_idx: src_si,
                model: p,
                error_msg: None,
            });
        }
        let Some(mut draft) = self.pivot_ui.options_draft.take() else {
            return;
        };
        let sheet_names: Vec<String> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        draft.source_sheet_idx = draft
            .source_sheet_idx
            .min(sheet_names.len().saturating_sub(1));

        let mut open = true;
        let mut apply = false;
        let mut close_now = false;
        let mut jump_pick_source = false;
        let pal = theme::palette();

        ui_kit::window(ctx, "透视表选项", 520.0)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                egui::Grid::new("pivot_opts_grid")
                    .num_columns(2)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("透视表名称");
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.model.name).desired_width(240.0),
                        );
                        ui.end_row();

                        ui.label("数据源区域");
                        ui.horizontal(|ui| {
                            let cur_src_name = sheet_names
                                .get(draft.source_sheet_idx)
                                .cloned()
                                .unwrap_or_else(|| draft.model.source_sheet.clone());
                            egui::ComboBox::from_id_salt("pivot_opts_src_sheet")
                                .selected_text(&cur_src_name)
                                .width(108.0)
                                .show_ui(ui, |ui| {
                                    for (si, name) in sheet_names.iter().enumerate() {
                                        if ui
                                            .selectable_label(draft.source_sheet_idx == si, name)
                                            .clicked()
                                        {
                                            draft.source_sheet_idx = si;
                                            draft.error_msg = None;
                                        }
                                    }
                                });
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.pivot_ui.source_range_edit)
                                    .desired_width(140.0)
                                    .hint_text("如 A1:H19"),
                            );
                            if resp.changed() {
                                draft.error_msg = None;
                            }
                            if ui
                                .small_button("拾取…")
                                .on_hover_text("在工作表中直接拖选新数据源区域")
                                .clicked()
                            {
                                jump_pick_source = true;
                            }
                        });
                        ui.end_row();

                        ui.label("报表布局");
                        ui.horizontal(|ui| {
                            for l in [
                                ReportLayout::Tabular,
                                ReportLayout::Compact,
                                ReportLayout::Outline,
                            ] {
                                ui.radio_value(
                                    &mut draft.model.options.report_layout,
                                    l,
                                    l.label(),
                                );
                            }
                        });
                        ui.end_row();

                        ui.label("分类汇总");
                        ui.horizontal(|ui| {
                            for s in [SubtotalPos::Bottom, SubtotalPos::Top, SubtotalPos::Off] {
                                ui.radio_value(
                                    &mut draft.model.options.subtotal_pos,
                                    s,
                                    s.label(),
                                );
                            }
                        });
                        ui.end_row();

                        ui.label("空单元格显示");
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.model.options.empty_cell_text)
                                .desired_width(120.0)
                                .hint_text("留空或填 0 / -"),
                        );
                        ui.end_row();

                        ui.label("错误值显示");
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut draft.err_enabled, "替换为");
                            ui.add_enabled(
                                draft.err_enabled,
                                egui::TextEdit::singleline(&mut draft.err_txt)
                                    .desired_width(100.0)
                                    .hint_text("如 - 或 N/A"),
                            );
                        });
                        ui.end_row();

                        ui.label("样式与行为");
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut draft.model.options.banded_rows, "镶边行");
                                ui.checkbox(&mut draft.model.options.banded_cols, "镶边列");
                                ui.checkbox(&mut draft.model.options.repeat_labels, "重复标签");
                                ui.checkbox(&mut draft.model.options.autofit_cols, "自动列宽");
                            });
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut draft.model.options.auto_expand_source,
                                    "自动扩展新增行",
                                );
                                ui.checkbox(&mut draft.model.options.auto_refresh, "源改自动刷新");
                                ui.checkbox(
                                    &mut draft.model.options.highlight_outliers,
                                    "Top10%/负值高亮",
                                );
                            });
                        });
                        ui.end_row();
                    });

                ui.add_space(6.0);
                ui.separator();
                ui.label(
                    egui::RichText::new("计算字段（基于分组汇总值计算，如 毛利 = 收入 - 成本）")
                        .strong()
                        .size(12.0),
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.pivot_ui.new_calc_field_name)
                            .desired_width(100.0)
                            .hint_text("字段名"),
                    );
                    ui.label("=");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.pivot_ui.new_calc_field_formula)
                            .desired_width(210.0)
                            .hint_text("公式，如 金额/数量"),
                    );
                    if ui.button("添加").clicked() {
                        let n = self.pivot_ui.new_calc_field_name.trim().to_string();
                        let f = self.pivot_ui.new_calc_field_formula.trim().to_string();
                        if !n.is_empty() && !f.is_empty() {
                            draft.model.options.calc_fields.retain(|(en, _)| en != &n);
                            draft.model.options.calc_fields.push((n, f));
                            self.pivot_ui.new_calc_field_name.clear();
                            self.pivot_ui.new_calc_field_formula.clear();
                        }
                    }
                });
                let mut rm_cf = None;
                for (i, (n, f)) in draft.model.options.calc_fields.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(format!("• {n} = {f}"));
                        if ui.small_button("删除").clicked() {
                            rm_cf = Some(i);
                        }
                    });
                }
                if let Some(i) = rm_cf {
                    draft.model.options.calc_fields.remove(i);
                }

                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("计算项（行项组合，如 华东华北 = 华东 + 华北）")
                        .strong()
                        .size(12.0),
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.pivot_ui.new_calc_item_name)
                            .desired_width(100.0)
                            .hint_text("项名称"),
                    );
                    ui.label("=");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.pivot_ui.new_calc_item_expr)
                            .desired_width(210.0)
                            .hint_text("表达式，如 华东+华北"),
                    );
                    if ui.button("添加").clicked() {
                        let n = self.pivot_ui.new_calc_item_name.trim().to_string();
                        let f = self.pivot_ui.new_calc_item_expr.trim().to_string();
                        if !n.is_empty() && !f.is_empty() {
                            draft.model.options.calc_items.retain(|(en, _)| en != &n);
                            draft.model.options.calc_items.push((n, f));
                            self.pivot_ui.new_calc_item_name.clear();
                            self.pivot_ui.new_calc_item_expr.clear();
                        }
                    }
                });
                let mut rm_ci = None;
                for (i, (n, f)) in draft.model.options.calc_items.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(format!("• {n} = {f}"));
                        if ui.small_button("删除").clicked() {
                            rm_ci = Some(i);
                        }
                    });
                }
                if let Some(i) = rm_ci {
                    draft.model.options.calc_items.remove(i);
                }

                if let Some(err) = &draft.error_msg {
                    ui.add_space(6.0);
                    let w = ui.available_width();
                    egui::Frame::NONE
                        .fill(Color32::from_rgba_unmultiplied(
                            pal.err_fg.r(),
                            pal.err_fg.g(),
                            pal.err_fg.b(),
                            22,
                        ))
                        .stroke(Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(
                                pal.err_fg.r(),
                                pal.err_fg.g(),
                                pal.err_fg.b(),
                                110,
                            ),
                        ))
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::symmetric(8, 5))
                        .show(ui, |ui| {
                            ui.set_width((w - 18.0).max(200.0));
                            ui.label(egui::RichText::new(err).size(12.0).color(pal.err_fg));
                        });
                }

                ui.add_space(6.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::secondary_button(ui, "取消").clicked() {
                            close_now = true;
                        }
                        if ui_kit::primary_button(ui, "保存并刷新").clicked() {
                            apply = true;
                        }
                    });
                });
            });

        if jump_pick_source {
            self.open_pivot_change_source_dialog(pid);
            if let Some(dlg) = self.pivot_ui.change_source.as_mut() {
                dlg.source_sheet_idx = draft.source_sheet_idx;
                dlg.source_text = self.pivot_ui.source_range_edit.clone();
                dlg.auto_expand = draft.model.options.auto_expand_source;
                dlg.picking = true;
                dlg.pick_time = ctx.input(|i| i.time);
            }
            return;
        }

        draft.model.options.error_cell_text = draft.err_enabled.then_some(draft.err_txt.clone());
        if apply {
            if self.edit_blocked() {
                self.pivot_ui.options_pivot_id = None;
                self.pivot_ui.options_draft = None;
                return;
            }
            let trimmed_name = draft.model.name.trim().to_string();
            if trimmed_name.is_empty() {
                draft.error_msg = Some("透视表名称不能为空".into());
                self.pivot_ui.options_draft = Some(draft);
                return;
            }
            let target_sh = self.wb.pivots[pidx].target_sheet;
            if self.wb.pivots.iter().any(|p| {
                p.id != pid
                    && p.target_sheet == target_sh
                    && p.name.eq_ignore_ascii_case(&trimmed_name)
            }) {
                draft.error_msg = Some(format!("当前工作表已存在名为「{trimmed_name}」的透视表"));
                self.pivot_ui.options_draft = Some(draft);
                return;
            }
            let old_name = self.wb.pivots[pidx].name.clone();
            let mut next_model = draft.model.clone();
            next_model.name = trimmed_name.clone();
            let old_src_si = self.source_sheet_index_of(&self.wb.pivots[pidx]);
            let old_src_rect = self.wb.pivots[pidx].spec.source;
            match parse_pivot_source_text(
                &self.wb,
                draft.source_sheet_idx,
                &self.pivot_ui.source_range_edit,
            ) {
                Ok((new_src_si, new_src_rect)) => {
                    let source_changed =
                        old_src_si != Some(new_src_si) || old_src_rect != new_src_rect;
                    let desired_expand = next_model.options.auto_expand_source;
                    let prep_res = if source_changed {
                        prepare_pivot_source_change(
                            &self.wb,
                            &mut next_model,
                            new_src_si,
                            new_src_rect,
                            desired_expand,
                        )
                        .map(|_| ())
                    } else {
                        Ok(())
                    };
                    match prep_res {
                        Ok(()) => {
                            self.capture_pivot_undo_before();
                            self.wb.pivots[pidx] = next_model;
                            self.pivot_ui.profiles_cache = None;
                            self.pivot_ui.distinct_items_cache.clear();
                            if self.recompute_pivot_by_id_checked(pid, "修改透视表选项", true) {
                                // 透视表改名时同步更新关联透视图的 pivot_source，防止刷新后断链
                                if !old_name.eq_ignore_ascii_case(&trimmed_name) {
                                    for sh in &mut self.wb.sheets {
                                        for ch in &mut sh.charts {
                                            if let Some((prefix, pname)) =
                                                ch.pivot_source.rsplit_once('!')
                                                && pname.eq_ignore_ascii_case(&old_name)
                                            {
                                                ch.pivot_source = format!("{prefix}!{trimmed_name}");
                                                sh.charts_dirty = true;
                                            }
                                        }
                                    }
                                }
                                self.pivot_ui.options_pivot_id = None;
                                self.pivot_ui.options_draft = None;
                            } else {
                                draft.error_msg = Some(self.status.clone());
                                self.pivot_ui.options_draft = Some(draft);
                            }
                        }
                        Err(reason) => {
                            self.status = reason.clone();
                            draft.error_msg = Some(reason);
                            self.pivot_ui.options_draft = Some(draft);
                        }
                    }
                }
                Err(reason) => {
                    self.status = reason.clone();
                    draft.error_msg = Some(reason);
                    self.pivot_ui.options_draft = Some(draft);
                }
            }
        } else if close_now || !open {
            self.pivot_ui.options_pivot_id = None;
            self.pivot_ui.options_draft = None;
        } else {
            self.pivot_ui.options_draft = Some(draft);
        }
    }

    // =========================================================================
    // 5. 网格内透视表覆层：数据条 / 极值高亮 / 折叠按钮 / 筛选箭头 / 源数据变动浮标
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

        let pal = theme::palette();
        let scale = scale.max(0.1);
        let pass_nr = ui.ctx().cumulative_pass_nr();
        let mut collapse_click: Option<(u64, bool, Vec<String>)> = None;
        let mut filter_click: Option<(u64, PivotFilterTarget, Pos2)> = None;
        let mut stale_refresh_id: Option<u64> = None;
        let mut auto_refresh_ids: Vec<(u64, u64)> = Vec::new();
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
                for st in &meta.value_col_stats {
                    if !st.data_bar && !st.highlight_outliers {
                        continue;
                    }
                    let c = st.col;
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
                                [220, 38, 38]
                            } else {
                                st.bar_color
                            };
                            cp.rect_filled(
                                bar_r,
                                2.0,
                                Color32::from_rgba_unmultiplied(br, bg, bb, 44),
                            );
                        }
                        if st.highlight_outliers {
                            if val < 0.0 {
                                cp.rect_stroke(
                                    cell_r.shrink(1.0),
                                    2.0,
                                    Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(220, 38, 38, 150)),
                                    egui::StrokeKind::Inside,
                                );
                            } else if val >= st.p90 && st.max > st.min {
                                cp.circle_filled(
                                    Pos2::new(cell_r.left() + 6.0, cell_r.center().y),
                                    2.8,
                                    Color32::from_rgb(16, 185, 129),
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
                let btn = Rect::from_center_size(
                    Pos2::new(x0 + (btn_sz * 0.75).max(7.0), y0 + h * 0.5),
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
                        if resp
                            .on_hover_text(if cb.collapsed { "展开该分组" } else { "折叠该分组" })
                            .clicked()
                        {
                            collapse_click = Some((model.id, cb.is_row, cb.path.clone()));
                        }
                    }
                }
            }

            // 3. 页筛选与行列标题 ▾ 下拉筛选/排序按钮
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
                let cp = painter.with_clip_rect(clip);
                let bg = if fb.active { pal.accent_tint } else { pal.card_bg };
                let bd = if fb.active { pal.accent } else { pal.card_border };
                let fg = if fb.active { pal.accent } else { pal.text_weak };
                cp.rect(btn, 2.5, bg, Stroke::new(1.0_f32, bd), egui::StrokeKind::Inside);
                let cx = btn.center().x;
                let cy = btn.center().y;
                let k = btn_sz / 15.0;
                if fb.active {
                    // 矢量漏斗符号（激活筛选态，无字体缺字风险）
                    cp.add(egui::Shape::convex_polygon(
                        vec![
                            Pos2::new(cx - 4.0 * k, cy - 3.2 * k),
                            Pos2::new(cx + 4.0 * k, cy - 3.2 * k),
                            Pos2::new(cx + 1.2 * k, cy + 0.5 * k),
                            Pos2::new(cx - 1.2 * k, cy + 0.5 * k),
                        ],
                        fg,
                        Stroke::NONE,
                    ));
                    cp.rect_filled(
                        Rect::from_min_max(
                            Pos2::new(cx - 1.0 * k, cy + 0.5 * k),
                            Pos2::new(cx + 1.0 * k, cy + 3.8 * k),
                        ),
                        0.0,
                        fg,
                    );
                } else {
                    // 矢量下拉实心小三角（高 DPI 锐利，无字体缺字风险）
                    cp.add(egui::Shape::convex_polygon(
                        vec![
                            Pos2::new(cx - 3.6 * k, cy - 1.6 * k),
                            Pos2::new(cx + 3.6 * k, cy - 1.6 * k),
                            Pos2::new(cx, cy + 2.6 * k),
                        ],
                        fg,
                        Stroke::NONE,
                    ));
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
                        if resp
                            .on_hover_text(format!("筛选 / 排序「{}」", fb.label))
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
                let rev_changed = rev != model.last_source_rev;
                let extra_rows = if model.options.auto_expand_source {
                    let excluded = self.excluded_pivot_rects_on_sheet(src_idx);
                    detect_expanded_source_excluding(src_sh, model.spec.source, &excluded)
                        .map(|nr| nr.2.saturating_sub(model.spec.source.2))
                        .unwrap_or(0)
                } else {
                    0
                };
                let can_auto_now = model.options.auto_refresh
                    && rev_changed
                    && self.editing.is_none()
                    && self.pivot_ui.bg_rx.is_none()
                    && !self.pivot_auto_refresh_blocked()
                    && self.wb.sheet(sheet_idx).protection.is_none()
                    && self.pivot_ui.last_auto_check_rev.get(&model.id) != Some(&rev);
                if can_auto_now {
                    auto_refresh_ids.push((model.id, rev));
                } else if rev_changed || extra_rows > 0 {
                    let bg_busy = self.pivot_ui.bg_rx.is_some();
                    let pill_txt = if bg_busy {
                        "↻ 正在刷新透视表…".into()
                    } else if extra_rows > 0 {
                        format!("↻ 源表新增 {extra_rows} 行 · 点击刷新")
                    } else {
                        "↻ 源数据已更新 · 点击刷新".into()
                    };
                    let est_w: f32 = pill_txt
                        .chars()
                        .map(|ch| if ch.is_ascii() { 6.5 } else { 11.2 })
                        .sum::<f32>()
                        + 22.0;
                    let pill_w = est_w.clamp(168.0, 260.0);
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
                        if pal.theme.is_dark() {
                            Color32::BLACK
                        } else {
                            Color32::WHITE
                        }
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
                    painter.text(
                        pill.center(),
                        Align2::CENTER_CENTER,
                        &pill_txt,
                        FontId::proportional(11.0),
                        pill_fg,
                    );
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

        self.pivot_ui.overlay_hit_rects = hit_rects;

        if let Some((pid, is_row, path)) = collapse_click {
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
        if !auto_refresh_ids.is_empty() {
            for (pid, rev) in auto_refresh_ids {
                self.pivot_ui.last_auto_check_rev.insert(pid, rev);
                self.recompute_pivot_by_id(pid, "源数据变动自动刷新透视表", false);
            }
            ui.ctx().request_repaint();
        }
    }

    pub(crate) fn open_pivot_grid_filter(
        &mut self,
        pivot_id: u64,
        target: PivotFilterTarget,
        pos: Pos2,
    ) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            return;
        };
        let model = self.wb.pivots[pidx].clone();
        let (col, grp, top_n_draft, tn) = match target {
            PivotFilterTarget::PageFilter(fi) => {
                let Some(f) = model.spec.filters.get(fi) else { return };
                (f.col, GroupBy::None, None, "10".to_string())
            }
            PivotFilterTarget::RowField(fi) => {
                let Some(f) = model.spec.rows.get(fi) else { return };
                let top_n = model.options.row_ext.get(fi).and_then(|e| e.top_n);
                let tn = top_n
                    .map(|t| t.count.to_string())
                    .unwrap_or_else(|| "10".into());
                (f.col, f.group.clone(), top_n, tn)
            }
            PivotFilterTarget::ColField(fi) => {
                let Some(f) = model.spec.cols.get(fi) else { return };
                let top_n = model.options.col_ext.get(fi).and_then(|e| e.top_n);
                let tn = top_n
                    .map(|t| t.count.to_string())
                    .unwrap_or_else(|| "10".into());
                (f.col, f.group.clone(), top_n, tn)
            }
        };
        let items = self.distinct_items_for_col(&model, col, &grp);
        let selected: std::collections::HashSet<String> = match target {
            PivotFilterTarget::PageFilter(fi) => {
                let keep = &model.spec.filters[fi].keep;
                if keep.is_empty() {
                    items.iter().map(|it| it.key.clone()).collect()
                } else {
                    let keep_set: std::collections::HashSet<&str> =
                        keep.iter().map(String::as_str).collect();
                    items
                        .iter()
                        .filter(|it| keep_set.contains(it.key.as_str()))
                        .map(|it| it.key.clone())
                        .collect()
                }
            }
            PivotFilterTarget::RowField(fi) => {
                let hidden: std::collections::HashSet<&str> = model
                    .options
                    .row_ext
                    .get(fi)
                    .map(|e| e.hidden_items.iter().map(String::as_str).collect())
                    .unwrap_or_default();
                items
                    .iter()
                    .filter(|it| !hidden.contains(it.key.as_str()))
                    .map(|it| it.key.clone())
                    .collect()
            }
            PivotFilterTarget::ColField(fi) => {
                let hidden: std::collections::HashSet<&str> = model
                    .options
                    .col_ext
                    .get(fi)
                    .map(|e| e.hidden_items.iter().map(String::as_str).collect())
                    .unwrap_or_default();
                items
                    .iter()
                    .filter(|it| !hidden.contains(it.key.as_str()))
                    .map(|it| it.key.clone())
                    .collect()
            }
        };
        self.pivot_ui.grid_filter = Some(PivotFilterPopupState {
            pivot_id,
            target,
            anchor_pos: pos,
            search: String::new(),
            items,
            selected,
            top_n_draft,
            top_n_input: tn,
            last_scroll_y: 0.0,
        });
    }

    /// 网格内弹出的 Excel 风格透视表筛选与排序下拉菜单。
    pub(crate) fn draw_pivot_grid_filter_popup(&mut self, ctx: &egui::Context) {
        let Some(mut st) = self.pivot_ui.grid_filter.take() else {
            return;
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == st.pivot_id) else {
            return;
        };
        if self.wb.pivots[pidx].target_sheet != self.sheet_idx {
            return;
        }
        let snap_before = self.wb.pivots.clone();
        self.wb.pivots[pidx].ensure_ext_synced();
        let pal = theme::palette();
        let mut keep_open = true;
        let mut apply_label: Option<String> = None;
        let mut commit_selection = false;
        let mut commit_top_n = false;

        let is_page_filter = matches!(st.target, PivotFilterTarget::PageFilter(_));
        let screen_h = ctx.screen_rect().height();
        let list_h = if is_page_filter {
            (screen_h - 170.0).clamp(110.0, 236.0)
        } else {
            (screen_h - 240.0).clamp(100.0, 204.0)
        };
        let scroll_salt = match st.target {
            PivotFilterTarget::PageFilter(fi) => ("pgf_page_scroll", st.pivot_id, fi),
            PivotFilterTarget::RowField(fi) => ("pgf_row_scroll", st.pivot_id, fi),
            PivotFilterTarget::ColField(fi) => ("pgf_col_scroll", st.pivot_id, fi),
        };
        let val_names: Vec<String> = self.wb.pivots[pidx]
            .spec
            .values
            .iter()
            .map(|v| {
                v.label
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        format!(
                            "{}:{}",
                            v.agg.label(),
                            self.field_header_name(&self.wb.pivots[pidx], v.col)
                        )
                    })
            })
            .collect();

        let area = egui::Area::new(egui::Id::new("pivot_grid_filter_popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(st.anchor_pos)
            .constrain(true)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .fill(pal.card_bg)
                    .stroke(Stroke::new(1.0_f32, pal.card_border))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        let popup_w = 264.0;
                        ui.set_width(popup_w);
                        if let PivotFilterTarget::RowField(fi) | PivotFilterTarget::ColField(fi) =
                            st.target
                        {
                            let is_row = matches!(st.target, PivotFilterTarget::RowField(_));
                            let ext_opt = if is_row {
                                self.wb.pivots[pidx].options.row_ext.get_mut(fi)
                            } else {
                                self.wb.pivots[pidx].options.col_ext.get_mut(fi)
                            };
                            if let Some(ext) = ext_opt {
                                let sort_vi = st
                                    .top_n_draft
                                    .map(|t| t.value_idx)
                                    .unwrap_or(0)
                                    .min(val_names.len().saturating_sub(1));
                                // 快捷排序按钮行
                                ui.horizontal(|ui| {
                                    if ui
                                        .selectable_label(ext.sort == FieldSortMode::PinyinAsc, "A→Z")
                                        .clicked()
                                    {
                                        ext.sort = FieldSortMode::PinyinAsc;
                                        apply_label = Some("按标签升序排列".into());
                                    }
                                    if ui
                                        .selectable_label(ext.sort == FieldSortMode::PinyinDesc, "Z→A")
                                        .clicked()
                                    {
                                        ext.sort = FieldSortMode::PinyinDesc;
                                        apply_label = Some("按标签降序排列".into());
                                    }
                                    if !val_names.is_empty() {
                                        if ui
                                            .selectable_label(
                                                matches!(ext.sort, FieldSortMode::ValueDesc(_)),
                                                "按值↓",
                                            )
                                            .clicked()
                                        {
                                            ext.sort = FieldSortMode::ValueDesc(sort_vi);
                                            apply_label = Some("按汇总值降序排列".into());
                                        }
                                        if ui
                                            .selectable_label(
                                                matches!(ext.sort, FieldSortMode::ValueAsc(_)),
                                                "按值↑",
                                            )
                                            .clicked()
                                        {
                                            ext.sort = FieldSortMode::ValueAsc(sort_vi);
                                            apply_label = Some("按汇总值升序排列".into());
                                        }
                                    }
                                });
                                // Top N 快捷行（改为草稿，按 Enter 或点「确定」提交，避免逐键刷屏撤销栈）
                                ui.horizontal(|ui| {
                                    let mut tn_on = st.top_n_draft.is_some();
                                    if ui.checkbox(&mut tn_on, "Top").changed() {
                                        if tn_on {
                                            let c = st
                                                .top_n_input
                                                .trim()
                                                .parse::<usize>()
                                                .unwrap_or(10)
                                                .max(1);
                                            st.top_n_draft = Some(TopNFilter {
                                                kind: TopNKind::Top,
                                                count: c,
                                                value_idx: sort_vi,
                                            });
                                        } else {
                                            st.top_n_draft = None;
                                        }
                                    }
                                    let tn_resp = ui.add(
                                        egui::TextEdit::singleline(&mut st.top_n_input)
                                            .desired_width(36.0),
                                    );
                                    if tn_resp.changed()
                                        && let Some(tn) = st.top_n_draft.as_mut()
                                        && let Ok(c) = st.top_n_input.trim().parse::<usize>()
                                        && c > 0
                                    {
                                        tn.count = c;
                                    }
                                    if tn_resp.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                    {
                                        if let Ok(c) = st.top_n_input.trim().parse::<usize>()
                                            && c > 0
                                        {
                                            let tn = st.top_n_draft.get_or_insert(TopNFilter {
                                                kind: TopNKind::Top,
                                                count: c,
                                                value_idx: sort_vi,
                                            });
                                            tn.count = c;
                                        }
                                        commit_top_n = true;
                                    }
                                    if let Some(tn) = st.top_n_draft.as_mut()
                                        && val_names.len() > 1
                                    {
                                        let cur_vi = tn.value_idx.min(val_names.len() - 1);
                                        tn.value_idx = cur_vi;
                                        egui::ComboBox::from_id_salt("pgf_tn_val")
                                            .selected_text(&val_names[cur_vi])
                                            .width(88.0)
                                            .show_ui(ui, |ui| {
                                                for (vi, vn) in val_names.iter().enumerate() {
                                                    ui.selectable_value(&mut tn.value_idx, vi, vn);
                                                }
                                            });
                                    }
                                    if st.top_n_draft.is_some() && ui.small_button("清除").clicked() {
                                        st.top_n_draft = None;
                                        commit_top_n = true;
                                    }
                                });
                                ui.separator();
                            }
                        }

                        // 统一标准筛选列表框（搜索 + 三态全选 + 一键仅选搜索结果 + 虚拟化全宽滚动列表）
                        let flt_out = ui_kit::filter_list_box(
                            ui,
                            ui_kit::FilterListConfig {
                                scroll_salt,
                                width: popup_w,
                                list_height: list_h,
                                search_hint: "搜索筛选值…",
                                empty_text: "无匹配项",
                                row_height: 22.0,
                            },
                            &mut st.search,
                            &st.items,
                            |it| it.key.as_str(),
                            |it| it.label.as_str(),
                            pivot_item_matches_query,
                            &mut st.selected,
                        );
                        st.last_scroll_y = flt_out.scroll_y;

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            ui.set_width(popup_w);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui_kit::secondary_button(ui, "取消").clicked() {
                                    keep_open = false;
                                }
                                let can_confirm = !is_page_filter || !st.selected.is_empty();
                                let ok_resp = ui.add_enabled(
                                    can_confirm,
                                    egui::Button::new(
                                        egui::RichText::new("确定")
                                            .size(12.0)
                                            .color(if can_confirm {
                                                pal.on_accent()
                                            } else {
                                                pal.text_muted
                                            }),
                                    )
                                    .fill(if can_confirm {
                                        pal.accent
                                    } else {
                                        pal.page_bg
                                    })
                                    .corner_radius(4.0)
                                    .min_size(Vec2::new(56.0, 24.0)),
                                );
                                if !can_confirm {
                                    ok_resp.on_disabled_hover_text("请至少勾选一项");
                                } else if ok_resp.clicked() {
                                    commit_selection = true;
                                    commit_top_n = true;
                                    keep_open = false;
                                }
                            });
                        });
                    });
            });

        // 点到外部或按 Esc 关闭（不提交未确认勾选）
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            keep_open = false;
        } else if ctx.input(|i| i.pointer.primary_pressed())
            && let Some(p) = ctx.input(|i| i.pointer.interact_pos())
            && !area.response.rect.contains(p)
        {
            self.pivot_ui.grid_filter_closed_pass = ctx.cumulative_pass_nr();
            keep_open = false;
        }

        if commit_top_n {
            match st.target {
                PivotFilterTarget::RowField(fi) => {
                    if let Some(ext) = self.wb.pivots[pidx].options.row_ext.get_mut(fi)
                        && ext.top_n != st.top_n_draft
                    {
                        ext.top_n = st.top_n_draft;
                        if apply_label.is_none() {
                            apply_label = Some(match st.top_n_draft {
                                Some(tn) => format!("筛选前 {} 项", tn.count),
                                None => "清除 Top N 筛选".into(),
                            });
                        }
                    }
                }
                PivotFilterTarget::ColField(fi) => {
                    if let Some(ext) = self.wb.pivots[pidx].options.col_ext.get_mut(fi)
                        && ext.top_n != st.top_n_draft
                    {
                        ext.top_n = st.top_n_draft;
                        if apply_label.is_none() {
                            apply_label = Some(match st.top_n_draft {
                                Some(tn) => format!("筛选前 {} 项", tn.count),
                                None => "清除 Top N 筛选".into(),
                            });
                        }
                    }
                }
                PivotFilterTarget::PageFilter(_) => {}
            }
        }

        if commit_selection {
            match st.target {
                PivotFilterTarget::PageFilter(fi) => {
                    if let Some(f) = self.wb.pivots[pidx].spec.filters.get_mut(fi) {
                        let all_selected =
                            !st.items.is_empty() && st.items.iter().all(|it| st.selected.contains(&it.key));
                        if all_selected {
                            f.keep.clear();
                        } else {
                            f.keep = st
                                .items
                                .iter()
                                .filter(|it| st.selected.contains(&it.key))
                                .map(|it| it.key.clone())
                                .collect();
                        }
                        apply_label = Some("更新报表筛选".into());
                    }
                }
                PivotFilterTarget::RowField(fi) => {
                    if let Some(ext) = self.wb.pivots[pidx].options.row_ext.get_mut(fi) {
                        ext.hidden_items = st
                            .items
                            .iter()
                            .filter(|it| !st.selected.contains(&it.key))
                            .map(|it| it.key.clone())
                            .collect();
                        apply_label = Some("筛选透视表项目".into());
                    }
                }
                PivotFilterTarget::ColField(fi) => {
                    if let Some(ext) = self.wb.pivots[pidx].options.col_ext.get_mut(fi) {
                        ext.hidden_items = st
                            .items
                            .iter()
                            .filter(|it| !st.selected.contains(&it.key))
                            .map(|it| it.key.clone())
                            .collect();
                        apply_label = Some("筛选透视表项目".into());
                    }
                }
            }
        }

        if let Some(lbl) = apply_label {
            if !self.edit_blocked() {
                self.pivot_ui.pending_undo_pivots_before = Some(snap_before);
                self.recompute_pivot_by_id(st.pivot_id, &lbl, true);
            } else {
                self.wb.pivots = snap_before;
            }
        }
        if keep_open {
            self.pivot_ui.grid_filter = Some(st);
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
        let model = self.wb.pivots[pidx].clone();
        let profiles = self.profiles_for_pivot(&model);
        let is_timeline = self.pivot_ui.timeline_picker;
        let win_title = if is_timeline { "插入时间线" } else { "插入切片器" };
        let desc_text = if is_timeline {
            "勾选日期字段以创建时间线滑块（仅列出纯日期格式列）："
        } else {
            "勾选要创建切片器的字段（支持同时插入多个切片器联动筛选）："
        };
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;

        ui_kit::window(ctx, win_title, 320.0)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(egui::RichText::new(desc_text).weak().size(11.0));
                ui.add_space(4.0);
                ui_kit::scroll_list_frame(ui, "pivot_slicer_picker_scroll", 220.0, |ui| {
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
                            if ui
                                .checkbox(&mut on, format!("{} ({} 项)", prof.name, prof.unique_count))
                                .changed()
                            {
                                if on {
                                    self.pivot_ui.slicer_picker_checked.push(prof.col);
                                } else {
                                    self.pivot_ui.slicer_picker_checked.retain(|&c| c != prof.col);
                                }
                            }
                        }
                        if !shown_any {
                            let empty_msg = if is_timeline {
                                "当前数据源没有可用的纯日期列，请确认日期列已设为日期格式或标准 YYYY-MM-DD 格式。"
                            } else {
                                "当前数据源没有可用字段。"
                            };
                            ui.add(egui::Label::new(egui::RichText::new(empty_msg).weak().size(11.5)).wrap());
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::secondary_button(ui, "取消").clicked() {
                            cancel = true;
                        }
                        if ui_kit::primary_button(ui, "确定").clicked() {
                            apply = true;
                        }
                    });
                });
            });

        if apply {
            if !self.edit_blocked() {
                let checked = std::mem::take(&mut self.pivot_ui.slicer_picker_checked);
                let pivots_before = self.wb.pivots.clone();
                let removed_before = self.wb.pivots_removed_parts.clone();
                let target_sheet = self.wb.pivots[pidx].target_sheet;
                let model_mut = &mut self.wb.pivots[pidx];
                // 保留仍勾选的旧切片器位置，移除取消的，新增勾选的
                model_mut.options.slicers.retain(|s| {
                    s.timeline != is_timeline || checked.contains(&s.col)
                });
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
                        model_mut.options.slicers.push(PivotSlicerSpec {
                            id: next_pivot_id(),
                            col,
                            title,
                            pos: [520.0 + offset * 28.0, 210.0 + offset * 24.0],
                            width: 224.0,
                            columns: 2,
                            native_name: String::new(),
                            cache_name: String::new(),
                            timeline: is_timeline,
                            display_sheet: None,
                        });
                        offset += 1.0;
                    }
                }
                if self.wb.pivots != pivots_before {
                    self.wb.pivots[pidx].modified = true;
                    let lbl = if is_timeline { "更新透视表时间线" } else { "更新透视表切片器" };
                    self.commit_pivot_tx(
                        lbl.to_string(),
                        (self.sheet_idx, self.sel.0, self.sel.1),
                        PivotUndoEdit {
                            target_sheet,
                            inserted_sheet: None,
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
            self.pivot_ui.slicer_picker_pivot_id = None;
        } else if cancel || !open {
            self.pivot_ui.slicer_picker_pivot_id = None;
        }
    }

    pub(crate) fn draw_modern_pivot_slicers(&mut self, ctx: &egui::Context) {
        let sheet_idx = self.sheet_idx;
        let pal = theme::palette();
        let blocked = self.is_edit_blocked();
        let mut to_refresh = Vec::new();
        let mut drawn = std::collections::HashSet::new();
        let mut remove_slicer: Option<(u64, u64)> = None;

        for pidx in 0..self.wb.pivots.len() {
            if self.wb.pivots[pidx].options.slicers.is_empty() {
                continue;
            }
            let pid = self.wb.pivots[pidx].id;
            let model_snap = Self::clone_pivot_light(&self.wb.pivots[pidx]);
            let slicers_snap = model_snap.options.slicers.clone();

            for (si, mut sl) in slicers_snap.into_iter().enumerate() {
                if !sl
                    .display_sheet
                    .map_or(model_snap.target_sheet == sheet_idx, |id| {
                        id == self.wb.sheet(sheet_idx).identity
                    })
                {
                    continue;
                }
                if !sl.cache_name.is_empty()
                    && !drawn.insert((sl.native_name.clone(), sl.cache_name.clone()))
                {
                    continue;
                }
                let items = self.distinct_items_for_col(&model_snap, sl.col, &GroupBy::None);
                // 读取当前筛选保留集（若已在 filters 里则联动 filters，否则自动挂入 filters）
                let existing_keep: Vec<String> = self.wb.pivots[pidx]
                    .spec
                    .filters
                    .iter()
                    .find(|f| f.col == sl.col)
                    .map(|f| f.keep.clone())
                    .unwrap_or_default();
                let is_filtered = !existing_keep.is_empty();
                let area_id = egui::Id::new(("modern_slicer", pid, sl.id));
                let mut pos = Pos2::new(sl.pos[0], sl.pos[1]);
                let mut new_keep: Option<Vec<String>> = None;

                egui::Area::new(area_id)
                    .order(egui::Order::Middle)
                    .fixed_pos(pos)
                    .constrain(true)
                    .show(ctx, |ui| {
                        egui::Frame::NONE
                            .fill(pal.card_bg)
                            .stroke(Stroke::new(1.0_f32, pal.card_border))
                            .corner_radius(8.0)
                            .shadow(egui::epaint::Shadow {
                                offset: [0, 2],
                                blur: 8,
                                spread: 0,
                                color: pal.shadow_color(),
                            })
                            .inner_margin(egui::Margin::same(0))
                            .show(ui, |ui| {
                                ui.set_width(sl.width);
                                // 拖拽标题条
                                let (trect, tresp) = ui.allocate_exact_size(
                                    Vec2::new(sl.width, 28.0),
                                    Sense::click_and_drag(),
                                );
                                ui.painter().rect_filled(
                                    trect,
                                    egui::CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 },
                                    pal.ribbon_bg,
                                );
                                let title_right_pad = if is_filtered { 62.0 } else { 28.0 };
                                let title_clip = Rect::from_min_max(
                                    Pos2::new(trect.left() + 8.0, trect.top()),
                                    Pos2::new((trect.right() - title_right_pad).max(trect.left() + 24.0), trect.bottom()),
                                );
                                ui.painter().with_clip_rect(title_clip).text(
                                    Pos2::new(trect.left() + 10.0, trect.center().y),
                                    Align2::LEFT_CENTER,
                                    &sl.title,
                                    FontId::proportional(12.0),
                                    pal.text,
                                );
                                if tresp.dragged() {
                                    pos += tresp.drag_delta();
                                    sl.pos = [pos.x, pos.y];
                                }
                                // 右上角清除筛选 & 关闭按钮
                                let x_rect = Rect::from_center_size(
                                    Pos2::new(trect.right() - 14.0, trect.center().y),
                                    Vec2::splat(18.0),
                                );
                                if !blocked
                                    && ui.interact(x_rect, area_id.with("x"), Sense::click()).clicked()
                                {
                                    remove_slicer = Some((pid, sl.id));
                                }
                                ui.painter().text(
                                    x_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "×",
                                    FontId::proportional(13.0),
                                    pal.text_weak,
                                );
                                if is_filtered {
                                    let clr_rect = Rect::from_center_size(
                                        Pos2::new(trect.right() - 42.0, trect.center().y),
                                        Vec2::new(30.0, 18.0),
                                    );
                                    if !blocked
                                        && ui
                                            .interact(clr_rect, area_id.with("clr"), Sense::click())
                                            .on_hover_text("清除此切片器筛选")
                                            .clicked()
                                    {
                                        new_keep = Some(Vec::new());
                                    }
                                    ui.painter().text(
                                        clr_rect.center(),
                                        Align2::CENTER_CENTER,
                                        "清除",
                                        FontId::proportional(11.0),
                                        pal.accent,
                                    );
                                }

                                // 现代多列按钮网格（点选即刻联动刷新；Ctrl+点击多选）
                                egui::Frame::NONE
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        if sl.timeline {
                                            let mut dates: Vec<_> =
                                                sheetcore::formula::with_date_system(
                                                    self.wb.date_system,
                                                    || {
                                                        items
                                                            .iter()
                                                            .filter_map(|it| {
                                                                let v = &it.key;
                                                                let value = v
                                                                    .parse::<f64>()
                                                                    .ok()
                                                                    .map(Value::Number)
                                                                    .unwrap_or_else(|| {
                                                                        Value::Text(
                                                                            v.as_str().into(),
                                                                        )
                                                                    });
                                                                sheetcore::pivot::parse_date_ymd(
                                                                    &value,
                                                                )
                                                                .map(|date| (date, v))
                                                            })
                                                            .collect()
                                                    },
                                                );
                                            dates.sort_by_key(|(d, _)| *d);
                                            if !dates.is_empty() {
                                                let max_i = dates.len() - 1;
                                                let first = dates
                                                    .iter()
                                                    .position(|(_, v)| existing_keep.contains(v))
                                                    .unwrap_or(0);
                                                let last = dates
                                                    .iter()
                                                    .rposition(|(_, v)| existing_keep.contains(v))
                                                    .unwrap_or(max_i);
                                                let key = (pid, sl.id);
                                                let (mut lo, mut hi) = self
                                                    .pivot_ui
                                                    .timeline_drag_draft
                                                    .get(&key)
                                                    .copied()
                                                    .map(|(a, b)| (a.min(max_i), b.min(max_i).max(a.min(max_i))))
                                                    .unwrap_or((first, last));
                                                let date = |i: usize| {
                                                    let (y, m, d) = dates[i].0;
                                                    format!("{y:04}-{m:02}-{d:02}")
                                                };
                                                ui.label(format!("{} 至 {}", date(lo), date(hi)));
                                                let r_lo = ui.add_enabled(
                                                    !blocked,
                                                    egui::Slider::new(&mut lo, 0..=hi)
                                                        .text("起始日期")
                                                        .show_value(false),
                                                );
                                                let r_hi = ui.add_enabled(
                                                    !blocked,
                                                    egui::Slider::new(&mut hi, lo..=max_i)
                                                        .text("结束日期")
                                                        .show_value(false),
                                                );
                                                let dragging = r_lo.dragged() || r_hi.dragged();
                                                let stopped = r_lo.drag_stopped() || r_hi.drag_stopped();
                                                let clicked_change = (r_lo.changed() || r_hi.changed()) && !dragging;
                                                if dragging {
                                                    self.pivot_ui.timeline_drag_draft.insert(key, (lo, hi));
                                                } else if stopped || clicked_change {
                                                    self.pivot_ui.timeline_drag_draft.remove(&key);
                                                    if lo == 0 && hi == max_i {
                                                        new_keep = Some(Vec::new());
                                                    } else {
                                                        new_keep = Some(
                                                            dates[lo..=hi]
                                                                .iter()
                                                                .map(|(_, v)| (*v).clone())
                                                                .collect(),
                                                        );
                                                    }
                                                }
                                            }
                                            return;
                                        }
                                        let cols_n = (sl.columns as usize).clamp(1, 3);
                                        let btn_w = ((sl.width - 16.0 - (cols_n as f32 - 1.0) * 5.0)
                                            / cols_n as f32)
                                            .max(60.0);
                                        let ctrl = ui.input(|i| i.modifiers.command);
                                        egui::ScrollArea::vertical()
                                            .id_salt(area_id.with("sc"))
                                            .max_height(196.0)
                                            .auto_shrink([false, false])
                                            .show(ui, |ui| {
                                                for chunk in items.chunks(cols_n) {
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 5.0;
                                                        for it in chunk {
                                                            let active = existing_keep.is_empty()
                                                                || existing_keep.iter().any(|k| k == &it.key);
                                                            let fill = if active {
                                                                pal.accent_tint
                                                            } else {
                                                                pal.page_bg
                                                            };
                                                            let stroke = if active {
                                                                Stroke::new(1.0_f32, pal.accent)
                                                            } else {
                                                                Stroke::new(1.0_f32, pal.card_border)
                                                            };
                                                            let fg = if active {
                                                                pal.accent
                                                            } else {
                                                                pal.text_weak
                                                            };
                                                            let btn = egui::Button::new(
                                                                egui::RichText::new(&it.label)
                                                                    .size(12.0)
                                                                    .color(fg),
                                                            )
                                                            .truncate()
                                                            .fill(fill)
                                                            .stroke(stroke)
                                                            .corner_radius(4.0);
                                                            let btn_resp = ui
                                                                .add_enabled_ui(!blocked, |ui| {
                                                                    ui.add_sized([btn_w, 24.0], btn)
                                                                })
                                                                .inner;
                                                            if btn_resp
                                                                .on_hover_text(format!("{}（单击筛选；Ctrl+单击多选）", it.label))
                                                                .clicked()
                                                            {
                                                                let mut next = existing_keep.clone();
                                                                if ctrl {
                                                                    if next.is_empty() {
                                                                        next = items
                                                                            .iter()
                                                                            .filter(|x| x.key != it.key)
                                                                            .map(|x| x.key.clone())
                                                                            .collect();
                                                                    } else if active {
                                                                        next.retain(|k| k != &it.key);
                                                                    } else {
                                                                        next.push(it.key.clone());
                                                                        if next.len() >= items.len() {
                                                                            next.clear();
                                                                        }
                                                                    }
                                                                } else if next.len() == 1 && next[0] == it.key {
                                                                    // 再次单击唯一选中项 → 恢复全部
                                                                    next.clear();
                                                                } else {
                                                                    next = vec![it.key.clone()];
                                                                }
                                                                new_keep = Some(next);
                                                            }
                                                        }
                                                    });
                                                    ui.add_space(4.0);
                                                }
                                            });
                                    });
                            });
                    });

                let sl_col = sl.col;
                let cache_name = sl.cache_name.clone();
                if !blocked && self.wb.pivots[pidx].options.slicers[si] != sl {
                    self.wb.pivots[pidx].modified = true;
                    self.wb.dirty = true;
                    self.wb.pivots[pidx].options.slicers[si] = sl;
                }
                if let Some(keep) = new_keep
                    && !self.edit_blocked()
                {
                    self.capture_pivot_undo_before();
                    for model in &mut self.wb.pivots {
                        let col = if model.id == pid {
                            Some(sl_col)
                        } else if !cache_name.is_empty() {
                            model
                                .options
                                .slicers
                                .iter()
                                .find(|s| s.cache_name == cache_name)
                                .map(|s| s.col)
                        } else {
                            None
                        };
                        let Some(col) = col else { continue };
                        if let Some(f) = model.spec.filters.iter_mut().find(|f| f.col == col) {
                            f.keep = keep.clone();
                        } else if !keep.is_empty() {
                            model.spec.filters.push(FilterField {
                                col,
                                keep: keep.clone(),
                            });
                        }
                        model.modified = true;
                        to_refresh.push(model.id);
                    }
                }
            }
        }

        if let Some((pid, sid)) = remove_slicer
            && !self.edit_blocked()
            && let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid)
        {
            let pivots_before = self.wb.pivots.clone();
            let removed_before = self.wb.pivots_removed_parts.clone();
            let target_sheet = self.wb.pivots[pidx].target_sheet;
            self.wb.pivots[pidx].options.slicers.retain(|s| s.id != sid);
            self.wb.pivots[pidx].modified = true;
            self.pivot_ui.timeline_drag_draft.remove(&(pid, sid));
            self.commit_pivot_tx(
                "删除透视表切片器".to_string(),
                (self.sheet_idx, self.sel.0, self.sel.1),
                PivotUndoEdit {
                    target_sheet,
                    inserted_sheet: None,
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
        for pid in to_refresh {
            self.recompute_pivot_by_id(pid, "切片器筛选透视表", true);
        }
    }
}

// =========================================================================
// 内部辅助函数：字段拖拽落点与撤销差分捕获
// =========================================================================

enum ChipAct {
    None,
    Click,
    Remove,
}

fn draw_zone_chip(
    ui: &mut egui::Ui,
    text: &str,
    accent_highlight: bool,
    drag_slot: &mut Option<PivotDragPayload>,
    source: PivotDragSource,
    col: u32,
    raw_name: &str,
) -> (ChipAct, f32) {
    let pal = theme::palette();
    let mut out = ChipAct::None;
    let fill = if accent_highlight {
        pal.accent_tint
    } else {
        pal.card_bg
    };
    let stroke = Stroke::new(
        1.0_f32,
        if accent_highlight {
            pal.accent
        } else {
            pal.card_border
        },
    );
    let resp = egui::Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(24.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new("×").size(11.0).color(pal.text_weak),
                        )
                        .frame(false),
                    )
                    .clicked()
                {
                    out = ChipAct::Remove;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let lbl = ui.add(
                        egui::Label::new(
                            egui::RichText::new(text)
                                .size(11.0)
                                .color(if accent_highlight { pal.accent } else { pal.text }),
                        )
                        .truncate()
                        .selectable(false)
                        .sense(Sense::click_and_drag()),
                    );
                    if lbl.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if lbl.drag_started() {
                        *drag_slot = Some(PivotDragPayload {
                            source,
                            col,
                            label: raw_name.to_string(),
                        });
                    } else if lbl.clicked() {
                        out = ChipAct::Click;
                    }
                });
            });
        });
    ui.add_space(3.0);
    (out, resp.response.rect.center().y)
}

fn remove_col_everywhere(model: &mut PivotTableModel, col: u32) {
    let mut keep_r = Vec::new();
    let mut keep_re = Vec::new();
    for (i, f) in std::mem::take(&mut model.spec.rows).into_iter().enumerate() {
        if f.col != col {
            keep_r.push(f);
            if let Some(e) = model.options.row_ext.get(i).cloned() {
                keep_re.push(e);
            }
        }
    }
    model.spec.rows = keep_r;
    model.options.row_ext = keep_re;

    let mut keep_c = Vec::new();
    let mut keep_ce = Vec::new();
    for (i, f) in std::mem::take(&mut model.spec.cols).into_iter().enumerate() {
        if f.col != col {
            keep_c.push(f);
            if let Some(e) = model.options.col_ext.get(i).cloned() {
                keep_ce.push(e);
            }
        }
    }
    model.spec.cols = keep_c;
    model.options.col_ext = keep_ce;

    let mut keep_v = Vec::new();
    let mut keep_ve = Vec::new();
    for (i, f) in std::mem::take(&mut model.spec.values).into_iter().enumerate() {
        if f.col != col {
            keep_v.push(f);
            if let Some(e) = model.options.val_ext.get(i).cloned() {
                keep_ve.push(e);
            }
        }
    }
    model.spec.values = keep_v;
    model.options.val_ext = keep_ve;

    model.spec.filters.retain(|f| f.col != col);
}

fn remove_from_zone(model: &mut PivotTableModel, zone: PivotZone, idx: usize) {
    match zone {
        PivotZone::Filter => {
            if idx < model.spec.filters.len() {
                model.spec.filters.remove(idx);
            }
        }
        PivotZone::Col => {
            if idx < model.spec.cols.len() {
                model.spec.cols.remove(idx);
                if idx < model.options.col_ext.len() {
                    model.options.col_ext.remove(idx);
                }
            }
        }
        PivotZone::Row => {
            if idx < model.spec.rows.len() {
                model.spec.rows.remove(idx);
                if idx < model.options.row_ext.len() {
                    model.options.row_ext.remove(idx);
                }
            }
        }
        PivotZone::Value => {
            if idx < model.spec.values.len() {
                model.spec.values.remove(idx);
                if idx < model.options.val_ext.len() {
                    model.options.val_ext.remove(idx);
                }
            }
        }
    }
}

fn reorder_vec_pair<A, B>(items: &mut Vec<A>, exts: &mut Vec<B>, from: usize, raw_to: usize) -> bool {
    let len = items.len();
    if from >= len || len <= 1 {
        return false;
    }
    let clamped = raw_to.min(len);
    let dest = if clamped > from {
        clamped.saturating_sub(1)
    } else {
        clamped
    }
    .min(len - 1);
    if dest == from {
        return false;
    }
    let item = items.remove(from);
    items.insert(dest, item);
    if from < exts.len() {
        let ext = exts.remove(from);
        let ext_dest = dest.min(exts.len());
        exts.insert(ext_dest, ext);
    }
    true
}

fn apply_field_drop(
    model: &mut PivotTableModel,
    payload: &PivotDragPayload,
    target: PivotZone,
    insert_at: Option<usize>,
    field_kind: FieldKind,
) -> bool {
    let col = payload.col;
    let mut preserved_group = GroupBy::None;
    let mut preserved_ext = AxisFieldExt::default();
    if let PivotDragSource::Zone(src_z, src_i) = payload.source {
        if src_z == target {
            // 同区拖动：按指针纵坐标精确重排（支持向上/向下任意插入），位置未变则不触发无意义撤销
            return match target {
                PivotZone::Row => {
                    let to = insert_at.unwrap_or(model.spec.rows.len());
                    reorder_vec_pair(&mut model.spec.rows, &mut model.options.row_ext, src_i, to)
                }
                PivotZone::Col => {
                    let to = insert_at.unwrap_or(model.spec.cols.len());
                    reorder_vec_pair(&mut model.spec.cols, &mut model.options.col_ext, src_i, to)
                }
                PivotZone::Value => {
                    let to = insert_at.unwrap_or(model.spec.values.len());
                    reorder_vec_pair(&mut model.spec.values, &mut model.options.val_ext, src_i, to)
                }
                PivotZone::Filter => {
                    let len = model.spec.filters.len();
                    if src_i >= len || len <= 1 {
                        return false;
                    }
                    let clamped = insert_at.unwrap_or(len).min(len);
                    let dest = if clamped > src_i {
                        clamped.saturating_sub(1)
                    } else {
                        clamped
                    }
                    .min(len - 1);
                    if dest == src_i {
                        return false;
                    }
                    let f = model.spec.filters.remove(src_i);
                    model.spec.filters.insert(dest, f);
                    true
                }
            };
        }
        match src_z {
            PivotZone::Row if src_i < model.spec.rows.len() => {
                preserved_group = model.spec.rows[src_i].group.clone();
                if let Some(e) = model.options.row_ext.get(src_i) {
                    preserved_ext = e.clone();
                }
            }
            PivotZone::Col if src_i < model.spec.cols.len() => {
                preserved_group = model.spec.cols[src_i].group.clone();
                if let Some(e) = model.options.col_ext.get(src_i) {
                    preserved_ext = e.clone();
                }
            }
            _ => {}
        }
        remove_from_zone(model, src_z, src_i);
    }

    match target {
        PivotZone::Filter => {
            if model.spec.filters.iter().any(|f| f.col == col) {
                return false;
            }
            let pos = insert_at
                .unwrap_or(model.spec.filters.len())
                .min(model.spec.filters.len());
            model.spec.filters.insert(
                pos,
                FilterField {
                    col,
                    keep: Vec::new(),
                },
            );
            true
        }
        PivotZone::Col => {
            let pos = insert_at
                .unwrap_or(model.spec.cols.len())
                .min(model.spec.cols.len());
            model.spec.cols.insert(
                pos,
                AxisField {
                    col,
                    group: preserved_group,
                },
            );
            let epos = pos.min(model.options.col_ext.len());
            model.options.col_ext.insert(epos, preserved_ext);
            true
        }
        PivotZone::Row => {
            let pos = insert_at
                .unwrap_or(model.spec.rows.len())
                .min(model.spec.rows.len());
            model.spec.rows.insert(
                pos,
                AxisField {
                    col,
                    group: preserved_group,
                },
            );
            let epos = pos.min(model.options.row_ext.len());
            model.options.row_ext.insert(epos, preserved_ext);
            true
        }
        PivotZone::Value => {
            // 智能默认汇总：数值列默认「求和」，文本/日期列默认「计数」（与 Excel 一致，不再拖入文本变空白列）
            let default_agg = match field_kind {
                FieldKind::Numeric => Agg::Sum,
                FieldKind::Text | FieldKind::Date => Agg::Count,
            };
            let pos = insert_at
                .unwrap_or(model.spec.values.len())
                .min(model.spec.values.len());
            model.spec.values.insert(
                pos,
                ValueField {
                    col,
                    agg: default_agg,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                },
            );
            let epos = pos.min(model.options.val_ext.len());
            model.options.val_ext.insert(epos, ValueFieldExt::default());
            true
        }
    }
}

type Region = (u32, u32, u32, u32);

fn pivot_source_watch_rect(model: &PivotTableModel) -> Region {
    let (r1, c1, r2, c2) = model.spec.source;
    if model.options.auto_expand_source {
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
    for (pos, view) in sheet.iter_rect_views(rect) {
        if view.has_formula() {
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

fn rect_overlaps(a: Region, b: Region) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

fn rect_contains(rect: Region, r: u32, c: u32) -> bool {
    (rect.0..=rect.2).contains(&r) && (rect.1..=rect.3).contains(&c)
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
    } else {
        return Err("数据源区域格式无效，请填写如 A1:F20、A:F 或 Sheet1!A1:F20".into());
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

    let new_headers: Vec<(u32, String)> = (new_src_rect.1..=new_src_rect.3)
        .map(|c| {
            let name = wb
                .display_cell(new_src_si, new_src_rect.0, c)
                .trim()
                .to_string();
            (c, name)
        })
        .collect();

    let find_by_old_header = |old_col: u32| -> Option<u32> {
        let old_si = old_src_si?;
        let old_name = wb.display_cell(old_si, old_src_rect.0, old_col);
        let trimmed = old_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        new_headers
            .iter()
            .find(|(_, n)| !n.is_empty() && n.eq_ignore_ascii_case(trimmed))
            .map(|(c, _)| *c)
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

    model.ensure_ext_synced();
    let mut pruned = 0usize;

    let mut new_rows = Vec::with_capacity(model.spec.rows.len());
    let mut new_row_ext = Vec::with_capacity(model.options.row_ext.len());
    for (i, mut f) in std::mem::take(&mut model.spec.rows).into_iter().enumerate() {
        let ext = model.options.row_ext.get(i).cloned().unwrap_or_default();
        if let Some(nc) = remap_col(f.col) {
            f.col = nc;
            new_rows.push(f);
            new_row_ext.push(ext);
        } else {
            pruned += 1;
        }
    }
    model.spec.rows = new_rows;
    model.options.row_ext = new_row_ext;

    let mut new_cols = Vec::with_capacity(model.spec.cols.len());
    let mut new_col_ext = Vec::with_capacity(model.options.col_ext.len());
    for (i, mut f) in std::mem::take(&mut model.spec.cols).into_iter().enumerate() {
        let ext = model.options.col_ext.get(i).cloned().unwrap_or_default();
        if let Some(nc) = remap_col(f.col) {
            f.col = nc;
            new_cols.push(f);
            new_col_ext.push(ext);
        } else {
            pruned += 1;
        }
    }
    model.spec.cols = new_cols;
    model.options.col_ext = new_col_ext;

    let mut new_vals = Vec::with_capacity(model.spec.values.len());
    let mut new_val_ext = Vec::with_capacity(model.options.val_ext.len());
    for (i, mut f) in std::mem::take(&mut model.spec.values).into_iter().enumerate() {
        let ext = model.options.val_ext.get(i).cloned().unwrap_or_default();
        if let Some(nc) = remap_col(f.col) {
            f.col = nc;
            if let Some((base_col, item)) = f.base.take()
                && let Some(new_base) = remap_col(base_col)
            {
                f.base = Some((new_base, item));
            }
            new_vals.push(f);
            new_val_ext.push(ext);
        } else {
            pruned += 1;
        }
    }
    model.spec.values = new_vals;
    model.options.val_ext = new_val_ext;

    let val_len = model.spec.values.len();
    for ext in model
        .options
        .row_ext
        .iter_mut()
        .chain(model.options.col_ext.iter_mut())
    {
        if let Some(ref mut tn) = ext.top_n {
            if val_len == 0 {
                ext.top_n = None;
            } else if tn.value_idx >= val_len {
                tn.value_idx = val_len - 1;
            }
        }
        match ext.sort {
            FieldSortMode::ValueAsc(vi) | FieldSortMode::ValueDesc(vi) if vi >= val_len => {
                ext.sort = FieldSortMode::Source;
            }
            _ => {}
        }
    }

    let mut new_filters = Vec::with_capacity(model.spec.filters.len());
    for mut f in std::mem::take(&mut model.spec.filters) {
        if let Some(nc) = remap_col(f.col) {
            f.col = nc;
            new_filters.push(f);
        } else {
            pruned += 1;
        }
    }
    model.spec.filters = new_filters;

    let mut new_slicers = Vec::with_capacity(model.options.slicers.len());
    for mut s in std::mem::take(&mut model.options.slicers) {
        if let Some(nc) = remap_col(s.col) {
            s.col = nc;
            new_slicers.push(s);
        }
    }
    model.options.slicers = new_slicers;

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
    let h = computed.meta.rect.2.saturating_sub(computed.meta.rect.0) + 1;
    let w = computed.meta.rect.3.saturating_sub(computed.meta.rect.1) + 1;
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
    if let Some((sr, sc)) = sh.styles.max_coords() {
        if sc.saturating_add(est_w).saturating_add(2) < sheetcore::sync::MAX_COLS {
            max_col = if has_any { max_col.max(sc) } else { sc };
            has_any = true;
        }
        if sr.saturating_add(est_h).saturating_add(2) < sheetcore::sync::MAX_ROWS {
            max_row = if has_any { max_row.max(sr) } else { sr };
            has_any = true;
        }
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

    // 2. 源表同页时，优先放到源表右侧空一列的位置，并避开既有内容/透视表/样式
    if let Some(src) = same_sheet_source {
        let start_col = src.3.saturating_add(2);
        if fits(src.0, start_col) {
            return (src.0, start_col);
        }
        let right_of_all = max_col.saturating_add(2);
        if right_of_all != start_col && fits(src.0, right_of_all) {
            return (src.0, right_of_all);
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
) -> std::collections::HashMap<(u32, u32), (Cell, u16)> {
    let mut out = std::collections::HashMap::new();
    for r in rect.0..=rect.2 {
        for c in rect.1..=rect.3 {
            let cell = sh.get(r, c).map(|v| v.into_owned()).unwrap_or_default();
            let st = sh.style_of(r, c);
            if !cell.is_blank() || st != 0 {
                out.insert((r, c), (cell, st));
            }
        }
    }
    out
}

fn build_rect_deltas(
    sheet_idx: usize,
    before: &std::collections::HashMap<(u32, u32), (Cell, u16)>,
    after_sh: &Sheet,
    rect: (u32, u32, u32, u32),
) -> Vec<CellDelta> {
    let mut deltas = Vec::new();
    for r in rect.0..=rect.2 {
        for c in rect.1..=rect.3 {
            let (b_cell, b_st) = before
                .get(&(r, c))
                .cloned()
                .unwrap_or_else(|| (Cell::default(), 0));
            let a_cell = after_sh.get(r, c).map(|v| v.into_owned()).unwrap_or_default();
            let a_st = after_sh.style_of(r, c);
            if !b_cell.same_input(&a_cell) || b_st != a_st {
                deltas.push(CellDelta {
                    dynamic: None,
                    sheet: sheet_idx,
                    row: r,
                    col: c,
                    before: b_cell,
                    after: a_cell,
                    before_style: b_st,
                    after_style: a_st,
                });
            }
        }
    }
    deltas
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
        self.has_open_workbook = true;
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
                native_name: String::new(),
                cache_name: String::new(),
                timeline: false,
                display_sheet: None,
            });
            let pid = p.id;
            self.recompute_pivot_by_id(pid, "初始化演示透视表", false);
            if let Some(p2) = self.wb.pivots.first() {
                let (r1, c1, _, _) = p2.rect;
                self.sel = (r1 + 4, c1 + p2.last_meta.row_label_cols);
                self.sel_end = self.sel;
                self.pivot_ui.active_pivot_id = Some(pid);
                self.pivot_ui.sidebar_open = true;
                self.ribbon_tab = 103;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    fn new_test_app(ctx: &egui::Context) -> SheetApp {
        let mut app = SheetApp::new_with_context(ctx, None);
        app.show_start = false;
        app.has_open_workbook = true;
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
        assert!(!wiz.dest_new_sheet, "默认应在当前工作表创建");
        assert_eq!(wiz.dest_sheet_idx, 0);
        assert_eq!(wiz.dest_cell_text, "J1");
        assert_eq!(wiz.source_rect, (0, 0, 18, 7));
        assert!(!wiz.presets.is_empty(), "应自动生成智能推荐预设");
        assert_eq!(wiz.profiles[0].kind, FieldKind::Text);
        assert_eq!(wiz.profiles[3].kind, FieldKind::Date);
        assert_eq!(wiz.profiles[5].kind, FieldKind::Numeric);

        // 确认创建（默认落在当前工作表，不新建工作表）
        app.create_pivot_from_wizard(wiz);
        assert_eq!(app.wb.sheets.len(), 1, "默认在当前工作表创建不应新建工作表");
        assert_eq!(app.wb.pivots.len(), 1);
        assert_eq!(app.wb.pivots[0].target_sheet, 0);
        assert_eq!(app.wb.pivots[0].anchor, (0, 9));
        assert_eq!(app.ribbon_tab, 103, "创建后应自动激活「透视表分析」上下文页签");
        assert!(app.pivot_ui.sidebar_open, "右侧字段面板应自动展开");
        assert!(app.active_pivot().is_some());
        assert!(app.ctl_state("PivotFieldList").checked);
        assert!(app.ctl_state("PivotStyleBlue").checked);
        assert!(app.ctl_state("PivotLayoutTabular").checked);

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

        // 通过设计上下文命令切换为压缩形式 + 翡翠绿主题 + 极值高亮，并验证可撤销
        app.ribbon_action("PivotLayoutCompact", &ctx);
        app.ribbon_action("PivotStyleGreen", &ctx);
        app.ribbon_action("PivotToggleOutliers", &ctx);
        assert_eq!(
            app.wb.pivots[0].options.report_layout,
            ReportLayout::Compact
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
        app.wb.pivots[0].options.row_ext[0].top_n = Some(TopNFilter {
            kind: TopNKind::Top,
            count: 2,
            value_idx: 0,
        });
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
                .cf_inputs
                .grid
                .cells
                .get(&(r, c))
                .unwrap_or_else(|| panic!("单元格 ({r},{c}) 应在保留缓存中"));
            assert_eq!(cell.bg_fill, Some(expected_fill), "单元格 ({r},{c}) 应有 PivotStyleLight16 底色");
        }
        // 2. C2/C3、空行 Row 4、明细行 Row 7 必须保持无底色
        for (r, c) in [(1, 2), (2, 2), (3, 0), (3, 1), (3, 2), (6, 0), (6, 1), (6, 2)] {
            let cell = app.cf_inputs.grid.cells.get(&(r, c)).unwrap();
            assert_eq!(cell.bg_fill, None, "单元格 ({r},{c}) 不应被错误着色");
        }
        // 3. 关键分隔边框：A3/B3 底边、A6/B6/C6 底边、A8/B8/C8 顶边
        for (r, c) in [(2, 0), (2, 1), (5, 0), (5, 1), (5, 2)] {
            let b = app.cf_inputs.grid.cells.get(&(r, c)).unwrap().borders[BorderSide::Bottom.idx()];
            assert_eq!((b.style, b.color), (1, expected_border_rgb), "({r},{c}) 应有底边框");
        }
        for (r, c) in [(7, 0), (7, 1), (7, 2)] {
            let b = app.cf_inputs.grid.cells.get(&(r, c)).unwrap().borders[BorderSide::Top.idx()];
            assert_eq!((b.style, b.color), (1, expected_border_rgb), "({r},{c}) 应有顶边框");
        }

        // 4. 修改透视表样式后必须立即使视口缓存键失效并刷新底色
        let key_before = app.cf_inputs.grid.viewport.key.clone().unwrap();
        app.wb.pivots[0].options.style_name = Some("PivotStyleMedium7".into());
        run_frame(&mut app);
        let key_after = app.cf_inputs.grid.viewport.key.clone().unwrap();
        assert!(key_before != key_after, "切换透视表样式名必须触发视口缓存失效");
        let med_fill = app.cf_inputs.grid.cells.get(&(4, 0)).unwrap().bg_fill;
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
            app.cf_inputs.grid.cells.get(&(4, 0)).unwrap().bg_fill,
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
        app.pivot_ui.sidebar_open = true;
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

        // 4. 拖到最窄（240px 下限）后松手继续运行 15 帧，不得回弹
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
            (w_min - 240.0).abs() <= 2.0,
            "向右拖过下限时应收敛在 240px 附近：w_min={w_min:.1}"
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
        let st = app.pivot_ui.grid_filter.as_ref().expect("应打开筛选下拉框");
        assert_eq!(st.items.len(), 60);
        assert_eq!(st.items[0].key, "44409");
        assert_eq!(st.items[0].label, "2021/8/1");
        assert_eq!(st.items[31].key, "44440");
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
            .expect("滚轮滚动不应关闭筛选弹窗")
            .last_scroll_y;
        assert!(
            scroll_y_after > 80.0,
            "在筛选下拉框右侧悬停滚动滚轮必须真正向下滚动列表：scroll_y_after={scroll_y_after:.1}"
        );
        assert!(
            app.scroll.y.abs() <= 0.1,
            "在透视表筛选下拉框内滚动滚轮不应滚动背后主网格：grid scroll.y={}",
            app.scroll.y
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
    fn pivot_wizard_defaults_to_current_sheet_and_avoids_existing_pivots() {
        let _env = TestEnv::new("pivot-current-sheet-collision-free");
        let ctx = egui::Context::default();
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();

        // 1) 光标在源表内，直接创建第 1 个透视表 -> 默认落在当前工作表 J1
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
        assert!(!wiz2.dest_new_sheet);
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

        // 3) 显式切换为「新工作表」仍可新建工作表
        app.open_pivot_create_wizard(None);
        let mut wiz3 = app.pivot_ui.create_wizard.take().unwrap();
        wiz3.dest_new_sheet = true;
        app.create_pivot_from_wizard(wiz3);
        assert_eq!(app.wb.sheets.len(), 2);
        assert_eq!(app.wb.pivots.len(), 3);
    }

    #[test]
    fn pivot_wizard_works_without_selecting_data_across_layouts_and_sheets() {
        let env = TestEnv::new("pivot-no-selection-ux");
        let ctx = egui::Context::default();

        // 场景 A：光标停在源表外的空白单元格 K5（未框选数据）-> 自动识别数据表，且默认直接放在光标 K5
        {
            let mut app = new_test_app(&ctx);
            app.seed_pivot_demo_data();
            app.sel = (4, 10); // K5
            app.sel_end = (4, 10);
            app.ribbon_action("InsertPivot", &ctx);
            let wiz = app.pivot_ui.create_wizard.take().expect("空单元格也应能打开向导");
            assert!(wiz.has_source);
            assert_eq!(wiz.source_rect, (0, 0, 18, 7));
            assert!(!wiz.dest_new_sheet);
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
            assert!(!wiz.dest_new_sheet);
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
            assert!(!wiz.dest_new_sheet);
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
            assert!(wiz.auto_expand);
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
            assert!(!wiz.dest_new_sheet);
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
        app.grid_press = Some((0, 0));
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

        // 在当前工作表创建透视表（位于 J1，源为 销售明细!A1:H19，默认 auto_expand_source = true）
        app.ribbon_action("InsertPivot", &ctx);
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.selected_preset = Some(0);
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
        let wiz = app.pivot_ui.create_wizard.take().unwrap();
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

        app.grid_press = Some((0, 0));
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
        app.create_pivot_from_wizard(wiz);
        let pid = app.wb.pivots[0].id;

        {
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
                FieldKind::Text,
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
                    FieldKind::Text,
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
                    FieldKind::Text,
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
            app.wb.pivots[0].options.row_ext[0].sort,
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
        let wiz = app.pivot_ui.create_wizard.take().unwrap();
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
        assert!(app.clip.is_none(), "透视表区域禁止剪切");
        app.sel = (p_rect.0, p_rect.1);
        app.sel_end = (p_rect.0, p_rect.1 + 1);
        app.toggle_merge(true);
        assert!(app.wb.sheet(0).merges.is_empty(), "透视表区域禁止合并单元格");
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
        assert_eq!(find_enabled(crate::CtxAct::Cut), Some(false));
        assert_eq!(find_enabled(crate::CtxAct::ClearContents), Some(false));
        assert_eq!(find_enabled(crate::CtxAct::MergeCells), Some(false));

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
        app.pivot_ui.sidebar_open = true;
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
        let field_rect = find_text_rect(&out0, &|t| t.contains("[Abc] 区域"))
            .expect("应渲染第一个字段标签「[Abc] 区域」");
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
    }

    #[test]
    fn pivot_wizard_defaults_to_blank_and_places_blank_card_at_top() {
        let _env = TestEnv::new("pivot-wizard-blank-default-top");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        app.seed_pivot_demo_data();

        app.ribbon_action("InsertPivot", &ctx);
        {
            let wiz = app.pivot_ui.create_wizard.as_ref().expect("应打开向导");
            assert!(
                wiz.selected_preset.is_none(),
                "插入数据透视表默认应选中空白透视表，而非推荐预设"
            );
            assert!(
                !wiz.presets.is_empty(),
                "仍应保留智能推荐预设供用户按需点选"
            );
            assert!(
                wiz.auto_refresh,
                "插入数据透视表默认应开启源数据改动自动刷新"
            );
        }

        // 渲染向导并验证「空白数据透视表」卡片严格位于所有「推荐」卡片上方
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let mut run_wizard = |time: f64| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    ..Default::default()
                },
                |ctx| {
                    app.draw_pivot_create_wizard(ctx);
                },
            )
        };
        let _ = run_wizard(1.0);
        let out = run_wizard(1.05);
        fn collect_texts(shape: &egui::Shape, acc: &mut Vec<(f32, String)>) {
            match shape {
                egui::Shape::Text(ts) => acc.push((ts.pos.y, ts.galley.text().to_string())),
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
        let blank_y = texts
            .iter()
            .find(|(_, t)| t.contains("空白数据透视表"))
            .map(|(y, _)| *y)
            .expect("向导应渲染「空白数据透视表」选项");
        let first_preset_title = app
            .pivot_ui
            .create_wizard
            .as_ref()
            .unwrap()
            .presets[0]
            .title
            .clone();
        let rec_y = texts
            .iter()
            .find(|(_, t)| t.contains(&first_preset_title))
            .map(|(y, _)| *y)
            .expect("向导应渲染首条智能推荐卡片");
        assert!(
            blank_y < rec_y,
            "「空白数据透视表」(y={blank_y}) 应位于智能推荐卡片(y={rec_y})最上方"
        );

        // 重新同步数据源区域后仍应保持默认空白，不被强行跳回推荐预设
        {
            let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
            wiz.source_text = "A1:H15".into();
            app.sync_pivot_wizard_source(&mut wiz, true);
            assert!(
                wiz.selected_preset.is_none(),
                "修改数据源区域后默认空白选择不应被推荐预设覆盖"
            );
            app.create_pivot_from_wizard(wiz);
        }
        assert_eq!(app.wb.pivots.len(), 1);
        assert!(app.wb.pivots[0].spec.rows.is_empty());
        assert!(app.wb.pivots[0].spec.cols.is_empty());
        assert!(app.wb.pivots[0].spec.values.is_empty());
        assert!(app.wb.pivots[0].options.auto_refresh);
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
        assert!(wiz.auto_refresh, "默认开启自动刷新");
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
}
