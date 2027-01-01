//! 行列结构、行高列宽、隐藏行列、大纲分组、表格/筛选/排序结构、撤销回放、视图导航与工作表标签结构命令（独立窄接口模块）。
//!
//! 约束：
//! - 本模块生产代码严禁出现 `SheetApp` 标识符，仅依赖窄状态视图 [`StructuralOpsCtx`] 与窄门面
//!   [`StructuralOpsHost`]；
//! - 所有写操作仅接收 `host: &mut impl StructuralOpsHost`，内部短生命周期调用 `host.ctx_mut()`
//!   并在调用事务提交、重算或协作广播钩子前释放借用，避免双 `&mut self` split-borrow 冲突；
//! - 保留原始 `wb` 与 `undo` 字段名，确保既有 `wb.sheet_mut(` 与 `wb.dirty = true` 计数与
//!   `arch_guard_tests` 棘轮 1:1 严格对齐。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use eframe::egui::Vec2;
use sheetcore::row_ranges::RowLayoutBefore;
use sheetcore::layout::{Axis, HiddenIndices};
use sheetcore::model::{cell_name, col_label, Cell, Sheet, Value, Workbook};
use sheetcore::protection::ProtOp;
use sheetcore::sort_filter::Filter;
use sheetcore::structural::Structural;
use sheetcore::sync::{SheetMetaKind, MAX_COLS, MAX_ROWS};
use sheetcore::table::Table;
use sheetcore::tx::{RecalcScope, SheetTabIntent, TxEffects, TxError, TxIntent};
use sheetcore::undo::{CellDelta, MetaEdit, UndoStack};

use crate::doc_session::{DocCalcState, DocCollabState, DocViewState, SheetViewState, TabSlot};
use crate::document_tasks::DocumentTasks;
use crate::{
    data_reorder, grid, native_edit_ui, net, protected_axis, recalc_sched, SortWarnAction,
    SortWarnDlg, HEAD_H, HEAD_W,
};

// ============================================================================
// 1. Outline Groups & Axis / Visible Interval Pure Helpers
// ============================================================================

#[derive(Default)]
pub(crate) struct OutlineGroups {
    pub(crate) rows: Vec<(u32, u32, u8)>,
    pub(crate) cols: Vec<(u32, u32, u8)>,
    row_level_ranges: Vec<(usize, usize)>,
    col_level_ranges: Vec<(usize, usize)>,
    row_buttons_below: HashMap<u32, Vec<(u32, u32, u8)>>,
    row_buttons_above: HashMap<u32, Vec<(u32, u32, u8)>>,
    col_buttons_right: HashMap<u32, Vec<(u32, u32, u8)>>,
    col_buttons_left: HashMap<u32, Vec<(u32, u32, u8)>>,
}

impl OutlineGroups {
    pub(crate) fn from_sheet(sheet: &Sheet) -> Self {
        let rows = Self::axis(&sheet.row_levels);
        let cols = Self::axis(&sheet.col_levels);
        let row_level_ranges = Self::level_ranges(&rows);
        let col_level_ranges = Self::level_ranges(&cols);
        let mut row_buttons_below: HashMap<u32, Vec<(u32, u32, u8)>> = HashMap::new();
        let mut row_buttons_above: HashMap<u32, Vec<(u32, u32, u8)>> = HashMap::new();
        for &(gs, ge, glv) in &rows {
            row_buttons_below
                .entry(ge.saturating_add(1).min(MAX_ROWS - 1))
                .or_default()
                .push((gs, ge, glv));
            row_buttons_above
                .entry(gs.saturating_sub(1))
                .or_default()
                .push((gs, ge, glv));
        }
        let mut col_buttons_right: HashMap<u32, Vec<(u32, u32, u8)>> = HashMap::new();
        let mut col_buttons_left: HashMap<u32, Vec<(u32, u32, u8)>> = HashMap::new();
        for &(gs, ge, glv) in &cols {
            col_buttons_right
                .entry(ge.saturating_add(1).min(MAX_COLS - 1))
                .or_default()
                .push((gs, ge, glv));
            col_buttons_left
                .entry(gs.saturating_sub(1))
                .or_default()
                .push((gs, ge, glv));
        }
        Self {
            rows,
            cols,
            row_level_ranges,
            col_level_ranges,
            row_buttons_below,
            row_buttons_above,
            col_buttons_right,
            col_buttons_left,
        }
    }

    fn level_ranges(groups: &[(u32, u32, u8)]) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        let mut start = 0usize;
        while start < groups.len() {
            let lv = groups[start].2;
            let mut end = start + 1;
            while end < groups.len() && groups[end].2 == lv {
                end += 1;
            }
            ranges.push((start, end));
            start = end;
        }
        ranges
    }

    #[inline]
    fn visible_slice_for_level(
        level_slice: &[(u32, u32, u8)],
        vis_min: u32,
        vis_max: u32,
        summary_after: bool,
        max_idx: u32,
    ) -> &[(u32, u32, u8)] {
        if level_slice.is_empty() || vis_min > vis_max {
            return &[];
        }
        let lo = if summary_after {
            level_slice.partition_point(|&(_, ge, _)| ge.saturating_add(1).min(max_idx) < vis_min)
        } else {
            level_slice.partition_point(|&(_, ge, _)| ge < vis_min)
        };
        if lo >= level_slice.len() {
            return &[];
        }
        let rel_hi = if summary_after {
            level_slice[lo..].partition_point(|&(gs, _, _)| gs <= vis_max)
        } else {
            level_slice[lo..].partition_point(|&(gs, _, _)| gs.saturating_sub(1) <= vis_max)
        };
        &level_slice[lo..lo + rel_hi]
    }

    /// 按层级升序（与 `&self.rows` 顺序严格一致）迭代所有与 `[vis_min, vis_max]` 相交
    /// 或汇总按钮落入其中的行大纲组，复杂度 `O(levels * log(N_level) + 可见组数)`。
    #[inline]
    pub(crate) fn visible_rows(
        &self,
        vis_min: u32,
        vis_max: u32,
        summary_below: bool,
    ) -> impl Iterator<Item = (u32, u32, u8)> + '_ {
        self.row_level_ranges.iter().flat_map(move |&(lo, hi)| {
            Self::visible_slice_for_level(
                &self.rows[lo..hi],
                vis_min,
                vis_max,
                summary_below,
                MAX_ROWS - 1,
            )
            .iter()
            .copied()
        })
    }

    /// 按层级倒序（与 `self.rows.iter().rev()` 顺序严格一致，深层嵌套优先命中）迭代可见行大纲组。
    #[inline]
    pub(crate) fn visible_rows_rev(
        &self,
        vis_min: u32,
        vis_max: u32,
        summary_below: bool,
    ) -> impl Iterator<Item = (u32, u32, u8)> + '_ {
        self.row_level_ranges.iter().rev().flat_map(move |&(lo, hi)| {
            Self::visible_slice_for_level(
                &self.rows[lo..hi],
                vis_min,
                vis_max,
                summary_below,
                MAX_ROWS - 1,
            )
            .iter()
            .rev()
            .copied()
        })
    }

    /// 按层级升序（与 `&self.cols` 顺序严格一致）迭代可见列大纲组。
    #[inline]
    pub(crate) fn visible_cols(
        &self,
        vis_min: u32,
        vis_max: u32,
        summary_right: bool,
    ) -> impl Iterator<Item = (u32, u32, u8)> + '_ {
        self.col_level_ranges.iter().flat_map(move |&(lo, hi)| {
            Self::visible_slice_for_level(
                &self.cols[lo..hi],
                vis_min,
                vis_max,
                summary_right,
                MAX_COLS - 1,
            )
            .iter()
            .copied()
        })
    }

    /// 按层级倒序（与 `self.cols.iter().rev()` 顺序严格一致，深层嵌套优先命中）迭代可见列大纲组。
    #[inline]
    pub(crate) fn visible_cols_rev(
        &self,
        vis_min: u32,
        vis_max: u32,
        summary_right: bool,
    ) -> impl Iterator<Item = (u32, u32, u8)> + '_ {
        self.col_level_ranges.iter().rev().flat_map(move |&(lo, hi)| {
            Self::visible_slice_for_level(
                &self.cols[lo..hi],
                vis_min,
                vis_max,
                summary_right,
                MAX_COLS - 1,
            )
            .iter()
            .rev()
            .copied()
        })
    }

    #[inline]
    pub(crate) fn max_row_level(&self) -> u8 {
        self.rows.last().map_or(0, |g| g.2)
    }

    #[inline]
    pub(crate) fn max_col_level(&self) -> u8 {
        self.cols.last().map_or(0, |g| g.2)
    }

    #[inline]
    pub(crate) fn row_buttons_for(&self, r: u32, summary_below: bool) -> Option<&[(u32, u32, u8)]> {
        let map = if summary_below {
            &self.row_buttons_below
        } else {
            &self.row_buttons_above
        };
        map.get(&r).map(Vec::as_slice)
    }

    #[inline]
    pub(crate) fn col_buttons_for(&self, c: u32, summary_right: bool) -> Option<&[(u32, u32, u8)]> {
        let map = if summary_right {
            &self.col_buttons_right
        } else {
            &self.col_buttons_left
        };
        map.get(&c).map(Vec::as_slice)
    }

    #[inline]
    pub(crate) fn has_row_button_at(&self, r: u32, level: u8, summary_below: bool) -> bool {
        self.row_buttons_for(r, summary_below)
            .is_some_and(|btns| btns.iter().any(|&(_, _, lv)| lv == level))
    }

    #[inline]
    pub(crate) fn has_col_button_at(&self, c: u32, level: u8, summary_right: bool) -> bool {
        self.col_buttons_for(c, summary_right)
            .is_some_and(|btns| btns.iter().any(|&(_, _, lv)| lv == level))
    }

    pub(crate) fn axis(levels: &HashMap<u32, u8>) -> Vec<(u32, u32, u8)> {
        let mut occupied: Vec<_> = levels.iter().map(|(&i, &depth)| (i, depth)).collect();
        occupied.sort_unstable();
        let mut groups: Vec<(u32, u32, u8)> = Vec::new();
        for k in 1..=levels.values().copied().max().unwrap_or(0) {
            for &(i, _) in occupied.iter().filter(|(_, depth)| *depth >= k) {
                if let Some((_, last, depth)) = groups.last_mut() {
                    if *depth == k && last.checked_add(1) == Some(i) {
                        *last = i;
                        continue;
                    }
                }
                groups.push((i, i, k));
            }
        }
        groups
    }
}

pub(crate) fn axis_has_zero_in_range(axis: &Axis, lo: u32, hi: u32) -> bool {
    if lo > hi {
        return false;
    }
    let spans = axis.spans();
    let k = spans.partition_point(|s| s.end < lo);
    if axis.default_size() > 0.0 {
        for s in &spans[k..] {
            if s.start > hi {
                break;
            }
            if s.size <= 0.0 {
                return true;
            }
        }
        false
    } else {
        let mut cur = lo;
        for s in &spans[k..] {
            if s.start > hi {
                break;
            }
            if s.start > cur || s.size <= 0.0 {
                return true;
            }
            if s.end >= hi {
                return false;
            }
            cur = s.end.saturating_add(1);
        }
        cur <= hi
    }
}

/// O(log K + K_hit) 计算 `[r1..=r2]` 内未被自动筛选隐藏的可见行闭区间。
pub(crate) fn visible_row_intervals_in_range(
    hidden: &HiddenIndices,
    r1: u32,
    r2: u32,
) -> Vec<(u32, u32)> {
    if r1 > r2 {
        return Vec::new();
    }
    if hidden.is_empty() || !hidden.intersects_range(r1, r2) {
        return vec![(r1, r2)];
    }
    let ivs = hidden.intervals();
    let start_idx = ivs.partition_point(|&(_, hi)| hi < r1);
    let mut out = Vec::new();
    let mut cur = r1;
    for &(h_lo, h_hi) in &ivs[start_idx..] {
        if h_lo > r2 {
            break;
        }
        if h_lo > cur {
            out.push((cur, h_lo - 1));
        }
        match h_hi.checked_add(1) {
            Some(next) if next <= r2 => cur = next,
            _ => return out,
        }
    }
    if cur <= r2 {
        out.push((cur, r2));
    }
    out
}

// ============================================================================
// 2. Narrow State View & Host Trait
// ============================================================================

/// 结构命令、工作表管理、大纲、表格/筛选/排序、撤销回放与视图导航所需的最小可变状态视图。
///
/// 保留 `wb` 与 `undo` 字段名以便 `arch_guard_tests` 持续追踪存量裸写与撤销栈写入。
pub(crate) struct StructuralOpsCtx<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) undo: &'a mut UndoStack,
    pub(crate) sheet_idx: &'a mut usize,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) doc_gen: &'a mut u64,
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) tasks: &'a mut DocumentTasks,
    pub(crate) net: Option<&'a net::Net>,
    pub(crate) view: &'a mut DocViewState,
    pub(crate) calc: &'a mut DocCalcState,
    pub(crate) collab: &'a mut DocCollabState,
    pub(crate) status: &'a mut String,
    pub(crate) is_editing: bool,
    pub(crate) editing_starts_with_eq: bool,
    pub(crate) wiz_pick_active: bool,
    pub(crate) tabs: &'a mut Vec<TabSlot>,
    pub(crate) active_tab: usize,
    pub(crate) selected_sheets: &'a mut BTreeSet<usize>,
    pub(crate) nav_rect: &'a mut Option<(u32, u32, u32, u32)>,
    pub(crate) dv_open: &'a mut Option<(u32, u32)>,
    pub(crate) last_view: Vec2,
    pub(crate) scroll_target: &'a mut Option<Vec2>,
    pub(crate) cf_stats_gen: &'a mut u64,
    pub(crate) invalid_gen: &'a mut u64,
    pub(crate) outline_cache: &'a mut Option<((u64, u64, u64), Arc<OutlineGroups>)>,
    pub(crate) sort_warn_dlg: &'a mut Option<SortWarnDlg>,
    pub(crate) delete_sheet_confirm: &'a mut Option<crate::app_state::DeleteSheetConfirm>,
}

/// 结构命令与工作表/导航操作对应用宿主的窄回调门面。
pub(crate) trait StructuralOpsHost {
    fn ctx_mut(&mut self) -> StructuralOpsCtx<'_>;

    // 选区、合并与视口轴查询
    fn sel_rect(&self) -> (u32, u32, u32, u32);
    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)>;
    fn view_axes(&self) -> (Arc<Axis>, Arc<Axis>);
    fn cached_page_geometry(&self, _cols: &Axis, _rows: &Axis) -> Option<Arc<crate::PageGeo>> {
        None
    }
    fn cancel_page_setup_pick_before_sheet_switch(&mut self) {}
    fn split_grid_offsets(&self, _doc_uid: u64, _sheet_id: u64) -> Option<(usize, [Vec2; 4])> {
        None
    }
    fn set_split_grid_offsets(&mut self, _doc_uid: u64, _sheet_id: u64, _offsets: [Vec2; 4]) {}
    fn cf_merge_at(&self, r: u32, c: u32) -> Option<(u32, u32, u32, u32)>;
    fn cf_merge_matches(&self, _sh: &Sheet) -> bool {
        false
    }
    fn merge_rect_at(&self, r: u32, c: u32) -> Option<(u32, u32, u32, u32)>;
    fn merge_anchor_at(&self, r: u32, c: u32) -> (u32, u32);
    fn clamp_rect_to_used(&self, rect: (u32, u32, u32, u32)) -> Option<(u32, u32, u32, u32)>;
    fn selected_table_sort_range(&self) -> Option<grid::CellRect>;

    // 编辑门禁、保护、选择限制与透视表重叠检查
    fn edit_blocked(&mut self) -> bool;
    fn waiting_for_shared_snapshot(&mut self) -> bool;
    fn prot_denied(&mut self, op: ProtOp, what: &str) -> bool;
    fn range_edit_allowed(
        &self,
        _sheet_id: u64,
        pr: &sheetcore::protection::ProtectedRange,
    ) -> bool {
        !pr.has_password()
    }
    fn sel_blocked_at(&self, r: u32, c: u32) -> bool;
    fn rect_sel_blocked(&self, a: (u32, u32), b: (u32, u32)) -> bool;
    /// 第二个返回值为真：允许选择的单元格没有全部列出。
    fn filter_selectable_rects(
        &self,
        rects: Vec<(u32, u32, u32, u32)>,
    ) -> (Vec<(u32, u32, u32, u32)>, bool) {
        (rects, false)
    }
    fn local_has_any_locked_on(&self, _sheet: usize, _rect: (u32, u32, u32, u32)) -> bool {
        false
    }
    fn extend_selection_to(&mut self, target: (u32, u32)) -> bool;
    fn block_selection(&mut self);
    fn write_preflight(&mut self, keys: &[(u32, u32)], what: &str) -> bool;
    fn finish_pending_edit(&mut self) -> bool;
    fn flush_before_ordered_change(&mut self) -> bool;
    fn try_external_history(&mut self, _redo: bool) -> Option<bool> { None }
    fn commit_edit(&mut self);
    fn switch_sheet_for_ref(&mut self, idx: usize) -> bool;
    fn drop_merge_confirmation(&mut self);
    fn cancel_layout_drags(&mut self);
    fn clear_canvas_focus_on_sheet_switch(&mut self);
    fn remap_canvas_sheet(&mut self, new_idx: Option<usize>);
    fn capture_local_layers(&self, _redo: bool) -> Option<crate::canvas_objects::CanvasUiRemoteGuard> {
        None
    }
    fn reconcile_local_layers(&mut self, _before: crate::canvas_objects::CanvasUiRemoteGuard) {}
    fn clear_internal_clip(&mut self);
    fn clear_notice_tag(&mut self, tag: &str);
    fn set_notice(&mut self, _banner: crate::NoticeBanner) {}
    fn set_status_level(&mut self, level: crate::app_state::StatusLevel, msg: String);

    fn pivot_at_sel(&self) -> Option<usize>;
    fn cell_in_any_pivot(&self, sheet_idx: usize, r: u32, c: u32) -> bool;
    fn rect_overlaps_any_pivot(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool;
    fn structural_partially_slices_pivot(&self, sheet_idx: usize, op: &Structural) -> bool;
    fn structural_lease_conflict(&self, sheet: usize, op: &Structural)
        -> Option<(String, u32, u32)>;
    fn confirm_native_edit(&mut self, action: native_edit_ui::AxisEdit) -> bool;

    // 协作同步与事务提交钩子
    fn only_shared_cell_edits(&self) -> bool;
    fn is_delegated_collab_client(&self) -> bool;
    fn sheet_layout_is_synced(&self, sh: &Sheet) -> bool;
    fn mark_sheet_layout_synced(&mut self, si: usize, layout_was_clean_or_synced: bool);
    fn mark_table_filter_synced(&mut self, sheet: usize, name: &str, range: (u32, u32, u32, u32));
    fn mark_sheet_filter_synced(&mut self, sheet: usize);
    fn visibility_scope_for_sheet(&self, sheet: usize) -> RecalcScope;
    fn shift_collab_coordinates(&mut self, sheet: usize, op: &Structural);

    fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<CellDelta>;
    fn txn_end(&mut self, label: &str, before: Vec<CellDelta>);
    fn execute_local_tx(
        &mut self,
        intent: TxIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
    ) -> Result<(u64, TxEffects), TxError>;
    fn execute_local_tx_with_recalc(
        &mut self,
        intent: TxIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
        structural_recalc: Option<recalc_sched::StructuralRecalc>,
    ) -> Result<(u64, TxEffects), TxError>;
    fn apply_tx_effects(&mut self, label: &str, effects: &TxEffects);
    fn commit_meta_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        edit: MetaEdit,
        recalc: RecalcScope,
        invalidate_render_caches: bool,
        sync_kinds: Vec<(usize, SheetMetaKind)>,
    ) -> u64;
    fn finish_post_mutation_effects(
        &mut self,
        recalc: &RecalcScope,
        invalidate_deps: bool,
        invalidate_render_caches: bool,
        clear_transient_pivot_ui: bool,
        structural_recalc: Option<recalc_sched::StructuralRecalc>,
    );
    fn execute_table_intent(
        &mut self,
        intent: sheetcore::table_sync::TableIntent,
    ) -> Result<bool, String>;
    fn execute_delete_row_intervals(
        &mut self,
        sheet: usize,
        intervals: Vec<(u32, u32)>,
        label: String,
    ) -> Result<bool, String>;

    fn replay_external_ref_history(&mut self, _source_entry_id: u64, _redo: bool) {}

    // 房间回放、审计、广播与跨工作簿辅助
    fn replay_local_image_in_room(&mut self) -> Option<bool>;
    /// Hand the next step to the room when it gives character formats back to cells.
    fn replay_runs_in_room(&mut self, _redo: bool) -> bool {
        false
    }
    fn request_room_shift_replay(
        &mut self,
        id: u64,
        patch: Arc<sheetcore::cell_shift_patch::CellShiftPatch>,
        redo: bool,
    ) -> bool;
    fn request_room_tx_replay(
        &mut self,
        id: u64,
        patch: Arc<sheetcore::tx::RoomTxPatch>,
        redo: bool,
    ) -> bool;
    fn request_room_axis_permute(
        &mut self,
        sheet: usize,
        axis: sheetcore::refs::Axis,
        from: u32,
        n: u32,
        drop: u32,
    ) -> Result<bool, String>;
    fn broadcast_line_permutation(
        &mut self,
        sheet: usize,
        order: sheetcore::data_tools::LinePermutation,
        cells: Vec<(u32, u32, bool)>,
    ) -> Option<u64>;
    fn broadcast_pivot_sync(
        &mut self,
        patch: sheetcore::pivot_sync::PivotSyncPatch,
        base_sheet_names: Vec<String>,
        was_shared_only: bool,
    );
    fn broadcast_cells(&mut self, keys: &[(usize, u32, u32)]);
    fn broadcast_cell_styles(&mut self, keys: &[(usize, u32, u32)]);
    fn audit_on_undo(&mut self, undone_id: u64);
    fn audit_on_redo(&mut self, redone_id: u64);
    fn project_revision_axis(&mut self, _sheet: usize, _source: (u64,u64), _op: &Structural) {}
    fn audit_note_undo_applied(&mut self, _applied: &sheetcore::undo::Applied) {}
    fn audit_note_structural(
        &mut self,
        site: Option<u32>,
        sheet_idx: usize,
        op: &Structural,
        undo_id: Option<u64>,
    );

    // 重算、排序与工作表复制辅助
    fn structural_updates(&self, sheet: usize, op: &Structural) -> recalc_sched::StructuralRecalc;
    fn recalc_all_and_deps_adaptive(&mut self);
    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]);
    fn recalc_filter_hidden_on(&mut self, sheet_idx: usize);
    fn run_reorder(&mut self, rect: (u32, u32, u32, u32), operation: data_reorder::Operation);
    fn open_data_dlg_with_col(&mut self, tab: u8, preferred_col: Option<u32>);
    fn prepare_cloned_sheet_objects(&self, wb: &Workbook, sheet: &mut Sheet, orig_name: &str);
    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String>;
    fn mark_peer_eq_meta_synced(
        &mut self,
        sheet: usize,
        kind: &sheetcore::sync::SheetMetaKind,
        layout_ok_before: bool,
    );
    fn open_transferred_workbook_in_new_tab(&mut self, new_wb: Workbook);
    fn try_request_room_axis_structural(
        &mut self,
        sheet: usize,
        op: &Structural,
    ) -> Result<bool, String>;
    fn submit_parked_tab_sheet_transfer(
        &mut self,
        target_doc: usize,
        patch: sheetcore::tx::SheetTabPatch,
        pending: crate::doc_session::PendingCrossTabSheetMove,
    ) -> Result<(), String>;
    fn lock_now(&self) -> u64;
}

// ============================================================================
// 3. Structural History Sync (Collab)
// ============================================================================

pub(crate) fn retire_struct_history(host: &mut impl StructuralOpsHost) {
    let ctx = host.ctx_mut();
    ctx.collab.history_planted = ctx.collab.struct_history.len();
    ctx.collab.history_last_epoch = ctx.wb_epoch;
}

pub(crate) fn reset_struct_history(host: &mut impl StructuralOpsHost) {
    let ctx = host.ctx_mut();
    ctx.collab.struct_history.clear();
    ctx.collab.history_planted = 0;
    ctx.collab.history_last_epoch = ctx.wb_epoch;
}

/// 把远端做过的结构改动套到当前工作簿上。
/// 文件每次重新读入（Loaded/Recalced）都会得到「未改结构」的版本，
/// 所以换过一次就要从头再套一遍。
/// 快照接收期间（`collab.in_snapshot`）暂不执行，交由 `SnapshotDone` 统一按权威边界结算。
pub(crate) fn sync_history(host: &mut impl StructuralOpsHost) {
    let ctx = host.ctx_mut();
    if ctx.collab.in_snapshot || ctx.collab.struct_history.is_empty() {
        return;
    }
    if ctx.wb_epoch != ctx.collab.history_last_epoch {
        ctx.collab.history_planted = 0;
        ctx.collab.history_last_epoch = ctx.wb_epoch;
    }
    if ctx.collab.history_planted >= ctx.collab.struct_history.len() {
        return;
    }
    let items: Vec<(usize, Structural)> =
        ctx.collab.struct_history[ctx.collab.history_planted..].to_vec();
    for (sheet, op) in items.iter() {
        if *sheet < ctx.wb.sheets.len() {
            // 格子由快照给（已经是新坐标），这里只搬合并/条件格式等结构
            ctx.wb
                .sheet_mut(*sheet)
                .apply_structural_structure_only(op);
        }
    }
    for sheet in items.iter().map(|(sheet, _)| *sheet).collect::<HashSet<_>>() {
        ctx.wb.refresh_table_filter_rows(sheet);
    }
    ctx.collab.history_planted = ctx.collab.struct_history.len();
    *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
}

// ============================================================================
// 4. Column Width & Row Height Undoable Commands
// ============================================================================

pub(crate) fn apply_col_widths_undoable(
    host: &mut impl StructuralOpsHost,
    updates: Vec<(u32, f32)>,
    status_msg: String,
) {
    if host.prot_denied(ProtOp::FormatColumns, "调整列宽") {
        return;
    }
    if updates.is_empty() {
        return;
    }
    let (idx, changed_updates, meta_diffs, layout_ok_before) = {
        let ctx = host.ctx_mut();
        if ctx.collab.room_lost || ctx.net.as_ref().is_some_and(|n| !n.is_live()) {
            *ctx.status = "协作连接已中断，请重连后再调整行高和列宽".into();
            return;
        }
        let idx = *ctx.sheet_idx;
        let has_net = ctx.net.is_some();
        let mut changed_updates: Vec<(u32, f32)> = Vec::new();
        let mut meta_diffs: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
        let sh = ctx.wb.sheet(idx);
        for (c, w) in updates {
            let before = sh.cols.size(c);
            if (before - w).abs() > 0.01 {
                changed_updates.push((c, w));
                if !has_net {
                    meta_diffs.push((c, Some(before), Some(w)));
                }
            }
        }
        if changed_updates.is_empty() {
            *ctx.status = status_msg;
            return;
        }
        let layout_dirty = sh.layout_dirty;
        (idx, changed_updates, meta_diffs, !layout_dirty)
    };
    let layout_ok_before = layout_ok_before || {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(idx).clone();
        drop(ctx);
        host.sheet_layout_is_synced(&sh)
    };
    let was_shared_only = host.only_shared_cell_edits();
    let delegated = host.is_delegated_collab_client();
    let (sel, net_synced) = {
        let ctx = host.ctx_mut();
        {
            let sh = ctx.wb.sheet_mut(idx);
            sh.cols.set_many(changed_updates.iter().copied());
            sh.layout_dirty = true;
        }
        let sel = *ctx.sel;
        let net_synced = ctx.net.map(|net| {
            ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net, idx, SheetMetaKind::ColWidths(changed_updates))
        });
        (sel, net_synced)
    };
    if let Some(synced) = net_synced {
        host.mark_sheet_layout_synced(idx, synced && layout_ok_before);
        let effects = TxEffects {
            touched_sheets: vec![idx],
            ..Default::default()
        };
        host.apply_tx_effects("自动调整列宽", &effects);
    } else {
        let edit = MetaEdit {
            sheet: idx,
            col_widths: meta_diffs,
            ..Default::default()
        };
        host.commit_meta_tx(
            "自动调整列宽",
            (idx, sel.0, sel.1),
            edit,
            RecalcScope::None,
            false,
            Vec::new(),
        );
    }
    let ctx = host.ctx_mut();
    if was_shared_only && delegated {
        ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
    }
    *ctx.status = status_msg;
}

pub(crate) fn apply_row_heights_undoable(
    host: &mut impl StructuralOpsHost,
    updates: Vec<(u32, f32)>,
    status_msg: String,
) {
    apply_row_heights_undoable_mode(host, updates, status_msg, false);
}

pub(crate) fn apply_row_heights_undoable_auto(
    host: &mut impl StructuralOpsHost,
    updates: Vec<(u32, f32)>,
    status_msg: String,
) {
    apply_row_heights_undoable_mode(host, updates, status_msg, true);
}

fn apply_row_heights_undoable_mode(
    host: &mut impl StructuralOpsHost,
    updates: Vec<(u32, f32)>,
    status_msg: String,
    auto_height: bool,
) {
    if host.prot_denied(ProtOp::FormatRows, "调整行高") {
        return;
    }
    if updates.is_empty() {
        return;
    }
    let (idx, filtered_updates, layout_clean) = {
        let ctx = host.ctx_mut();
        if ctx.collab.room_lost || ctx.net.as_ref().is_some_and(|n| !n.is_live()) {
            *ctx.status = "协作连接已中断，请重连后再调整行高和列宽".into();
            return;
        }
        let idx = *ctx.sheet_idx;
        let has_net = ctx.net.is_some();
        let mut filtered_updates: Vec<(u32, f32)> = Vec::new();
        let sh = ctx.wb.sheet(idx);
        for (r, h) in updates {
            let before = sh.rows.size(r);
            let before_auto = sh.auto_row_heights.contains(&r);
            let target_auto = auto_height && (h - sh.rows.default_size()).abs() >= 0.01;
            if (before - h).abs() > 0.01 || before_auto != target_auto {
                filtered_updates.push((r, h));
            }
        }
        if filtered_updates.is_empty() {
            *ctx.status = status_msg;
            return;
        }
        if has_net && filtered_updates.len() > 100_000 {
            *ctx.status = "协作模式下单次最多调整 100,000 行行高，请缩小选区后分批操作".into();
            return;
        }
        (idx, filtered_updates, !sh.layout_dirty)
    };
    let layout_ok_before = layout_clean || {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(idx).clone();
        drop(ctx);
        host.sheet_layout_is_synced(&sh)
    };
    let was_shared_only = host.only_shared_cell_edits();
    let delegated = host.is_delegated_collab_client();
    let (sel, meta_diffs, auto_diffs, net_synced) = {
        let ctx = host.ctx_mut();
        let def_h = ctx.wb.sheet(idx).rows.default_size();
        let plan: Vec<(u32, f32, bool)> = filtered_updates
            .iter()
            .map(|&(r, h)| (r, h, auto_height))
            .collect();
        let changes = ctx.wb.apply_row_height_changes(idx, &plan);
        let sel = *ctx.sel;
        let has_net = ctx.net.is_some();
        let mut meta_diffs: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
        let mut auto_diffs: Vec<(u32, bool, bool)> = Vec::new();
        let mut wire_updates: Vec<(u32, f32, bool)> = Vec::with_capacity(changes.len());
        for ch in &changes {
            let after_h = ch.after.unwrap_or(def_h);
            let before_h = ch.before.unwrap_or(def_h);
            if (after_h - before_h).abs() > 0.01 || ch.before_auto != ch.after_auto {
                wire_updates.push((ch.row, after_h, ch.after_auto));
            }
            if !has_net {
                if (after_h - before_h).abs() > 0.01 {
                    meta_diffs.push((ch.row, ch.before, ch.after));
                }
                if ch.before_auto != ch.after_auto {
                    auto_diffs.push((ch.row, ch.before_auto, ch.after_auto));
                }
            }
        }
        let net_synced = ctx.net.map(|net| {
            if wire_updates.is_empty() {
                true
            } else {
                ctx.collab.send_ordered_sheet_meta(
                    ctx.doc_uid,
                    net,
                    idx,
                    SheetMetaKind::RowHeightsAuto(wire_updates),
                )
            }
        });
        (sel, meta_diffs, auto_diffs, net_synced)
    };
    if let Some(synced) = net_synced {
        host.mark_sheet_layout_synced(idx, synced && layout_ok_before);
        let effects = TxEffects {
            touched_sheets: vec![idx],
            ..Default::default()
        };
        host.apply_tx_effects("自动调整行高", &effects);
    } else if !meta_diffs.is_empty() || !auto_diffs.is_empty() {
        let edit = MetaEdit {
            sheet: idx,
            row_heights: meta_diffs,
            row_height_auto: auto_diffs,
            ..Default::default()
        };
        host.commit_meta_tx(
            "自动调整行高",
            (idx, sel.0, sel.1),
            edit,
            RecalcScope::None,
            false,
            Vec::new(),
        );
    }
    let ctx = host.ctx_mut();
    if was_shared_only && delegated {
        ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
    }
    *ctx.status = status_msg;
}

// ============================================================================
// 5. Hidden Rows / Columns Undoable Commands
// ============================================================================

/// 可撤销的隐藏 / 取消隐藏行（记录 `MetaEdit`，支持 Ctrl+Z 恢复并实时协同同步）
pub(crate) fn set_rows_hidden_undoable(
    host: &mut impl StructuralOpsHost,
    r1: u32,
    r2: u32,
    hide: bool,
) {
    set_rows_hidden_intervals_undoable(host, &[(r1.min(r2), r1.max(r2))], hide);
}

/// 可撤销的批量（含 Ctrl 不连续多选）隐藏 / 取消隐藏行：单次 `MetaEdit` 与协作同步。
pub(crate) fn set_rows_hidden_intervals_undoable(
    host: &mut impl StructuralOpsHost,
    raw_intervals: &[(u32, u32)],
    hide: bool,
) {
    if raw_intervals.is_empty() {
        return;
    }
    if host.waiting_for_shared_snapshot() {
        return;
    }
    {
        let ctx = host.ctx_mut();
        if ctx.collab.room_lost {
            *ctx.status = "协作连接已中断，请重连后再隐藏或取消隐藏行".into();
            return;
        }
        let si = *ctx.sheet_idx;
        if ctx.net.as_ref().is_some_and(|n| n.sheet_position_pending(si)) {
            *ctx.status = "正在等待宿主确认插删操作".into();
            return;
        }
        if ctx.calc.deps_pending {
            *ctx.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return;
        }
    }
    if host.prot_denied(ProtOp::FormatRows, "隐藏或取消隐藏行") {
        return;
    }
    let mut intervals: Vec<(u32, u32)> = raw_intervals
        .iter()
        .map(|&(a, b)| (a.min(b).min(MAX_ROWS - 1), a.max(b).min(MAX_ROWS - 1)))
        .collect();
    intervals.sort_unstable();
    let mut coalesced: Vec<(u32, u32)> = Vec::with_capacity(intervals.len());
    for (lo, hi) in intervals {
        if let Some(last) = coalesced.last_mut()
            && lo <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(hi);
        } else {
            coalesced.push((lo, hi));
        }
    }
    let was_shared_only = host.only_shared_cell_edits();
    let delegated = host.is_delegated_collab_client();
    if hide {
        let (si, candidate, diffs, total_span, layout_clean) = {
            let ctx = host.ctx_mut();
            let si = *ctx.sheet_idx;
            let total_span: u64 = coalesced
                .iter()
                .map(|&(a, b)| u64::from(b - a) + 1)
                .sum();
            if total_span >= u64::from(MAX_ROWS) {
                *ctx.status = "不能隐藏工作表中的所有行".into();
                return;
            }
            let prev_len = ctx.wb.sheet(si).hidden_rows_user.len();
            let mut candidate = ctx.wb.sheet(si).hidden_rows_user.clone();
            for &(r1, r2) in &coalesced {
                candidate.insert_range(r1, r2);
            }
            if candidate.len() >= MAX_ROWS as usize {
                *ctx.status = "不能隐藏工作表中的所有行".into();
                return;
            }
            if candidate.len() == prev_len {
                *ctx.status = "所选行已处于隐藏状态".into();
                return;
            }
            let mut diffs = Vec::new();
            if total_span <= 200_000 {
                let cur = &ctx.wb.sheet(si).hidden_rows_user;
                for &(r1, r2) in &coalesced {
                    for (a, b) in cur.complement_in(r1, r2) {
                        for r in a..=b {
                            diffs.push((r, false, true));
                        }
                    }
                }
            }
            if ctx.net.is_some() && (diffs.len() > 100_000 || total_span >= 200_000) {
                *ctx.status = "协作模式下单次最多隐藏 100,000 行，请缩小选区后分批操作".into();
                return;
            }
            let layout_clean = !ctx.wb.sheet(si).layout_dirty;
            (si, candidate, diffs, total_span, layout_clean)
        };
        let layout_ok_before = layout_clean || {
            let sh = host.ctx_mut().wb.sheet(si).clone();
            host.sheet_layout_is_synced(&sh)
        };
        let (sel, net_synced, row_ranges) = {
            let ctx = host.ctx_mut();
            let before = diffs.is_empty().then(|| RowLayoutBefore::of(ctx.wb.sheet(si)));
            ctx.wb.apply_hidden_rows_user(si, candidate);
            let row_ranges = before.and_then(|b| b.finish(ctx.wb.sheet(si)));
            let net_synced = ctx.net.and_then(|net| {
                (!diffs.is_empty()).then(|| {
                    ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net,
                        si,
                        SheetMetaKind::HiddenRows(
                            diffs.iter().map(|&(r, _, _)| (r, true)).collect(),
                        ),
                    )
                })
            });
            (*ctx.sel, net_synced, row_ranges)
        };
        if let Some(synced) = net_synced {
            host.mark_sheet_layout_synced(si, synced && layout_ok_before);
        }
        let recalc = host.visibility_scope_for_sheet(si);
        if !diffs.is_empty() || row_ranges.is_some() {
            host.commit_meta_tx(
                "隐藏行",
                (si, sel.0, sel.1),
                MetaEdit {
                    sheet: si,
                    hidden_rows_user: diffs,
                    row_ranges,
                    ..Default::default()
                },
                recalc,
                false,
                Vec::new(),
            );
        } else {
            let invalidate_deps = matches!(recalc, RecalcScope::Full);
            host.apply_tx_effects(
                "隐藏行",
                &TxEffects {
                    recalc,
                    invalidate_deps,
                    invalidate_render_caches: true,
                    touched_sheets: vec![si],
                    ..Default::default()
                },
            );
        }
        let ctx = host.ctx_mut();
        if was_shared_only && delegated {
            ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
        }
        *ctx.status = format!("已隐藏 {total_span} 行");
    } else {
        let (si, layout_clean) = {
            let ctx = host.ctx_mut();
            let si = *ctx.sheet_idx;
            (si, !ctx.wb.sheet(si).layout_dirty)
        };
        let layout_ok_before = layout_clean || {
            let sh = host.ctx_mut().wb.sheet(si).clone();
            host.sheet_layout_is_synced(&sh)
        };
        let (sel, removed_rows, restored_heights, total, net_synced, row_ranges) = {
            let ctx = host.ctx_mut();
            let has_net = ctx.net.is_some();
            let before = RowLayoutBefore::of(ctx.wb.sheet(si));
            let res = match ctx.wb.unhide_row_intervals(si, &coalesced, has_net) {
                Ok(res) => res,
                Err(msg) => {
                    *ctx.status = msg.into();
                    return;
                }
            };
            let removed_rows = res.removed;
            let restored_heights = res.restored_sizes;
            let fallback_h = res.fallback_size;
            let total = res.total;
            let row_ranges = (total > 200_000).then(|| before.finish(ctx.wb.sheet(si))).flatten();
            let net_synced = ctx.net.map(|net| {
                let mut synced = layout_ok_before;
                if !removed_rows.is_empty() {
                    synced &= ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net,
                        si,
                        SheetMetaKind::HiddenRows(removed_rows.iter().map(|&r| (r, false)).collect()),
                    );
                }
                if !restored_heights.is_empty() {
                    synced &= ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net,
                        si,
                        SheetMetaKind::RowHeights(
                            restored_heights
                                .iter()
                                .map(|&(r, _, _)| (r, fallback_h))
                                .collect(),
                        ),
                    );
                }
                synced
            });
            (*ctx.sel, removed_rows, restored_heights, total, net_synced, row_ranges)
        };
        if let Some(synced) = net_synced {
            host.mark_sheet_layout_synced(si, synced);
        }
        let recalc = host.visibility_scope_for_sheet(si);
        if row_ranges.is_some() {
            let edit = MetaEdit { sheet: si, row_ranges, ..Default::default() };
            host.commit_meta_tx("取消隐藏行", (si, sel.0, sel.1), edit, recalc, false, Vec::new());
        } else if total <= 200_000 && (!removed_rows.is_empty() || !restored_heights.is_empty()) {
            host.commit_meta_tx(
                "取消隐藏行",
                (si, sel.0, sel.1),
                MetaEdit {
                    sheet: si,
                    hidden_rows_user: removed_rows.into_iter().map(|r| (r, true, false)).collect(),
                    row_heights: restored_heights,
                    ..Default::default()
                },
                recalc,
                false,
                Vec::new(),
            );
        } else {
            let invalidate_deps = matches!(recalc, RecalcScope::Full);
            host.apply_tx_effects(
                "取消隐藏行",
                &TxEffects {
                    recalc,
                    invalidate_deps,
                    invalidate_render_caches: true,
                    touched_sheets: vec![si],
                    ..Default::default()
                },
            );
        }
        let ctx = host.ctx_mut();
        if was_shared_only && delegated {
            ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
        }
        *ctx.status = format!("已取消隐藏 {total} 行");
    }
}

/// 可撤销的隐藏 / 取消隐藏列（记录 `MetaEdit`，支持 Ctrl+Z 恢复并实时协同同步）
pub(crate) fn set_cols_hidden_undoable(
    host: &mut impl StructuralOpsHost,
    c1: u32,
    c2: u32,
    hide: bool,
) {
    set_cols_hidden_intervals_undoable(host, &[(c1.min(c2), c1.max(c2))], hide);
}

/// 可撤销的批量（含 Ctrl 不连续多选）隐藏 / 取消隐藏列：单次 `MetaEdit` 与协作同步。
pub(crate) fn set_cols_hidden_intervals_undoable(
    host: &mut impl StructuralOpsHost,
    raw_intervals: &[(u32, u32)],
    hide: bool,
) {
    if raw_intervals.is_empty() {
        return;
    }
    if host.waiting_for_shared_snapshot() {
        return;
    }
    {
        let ctx = host.ctx_mut();
        if ctx.collab.room_lost {
            *ctx.status = "协作连接已中断，请重连后再隐藏或取消隐藏列".into();
            return;
        }
        let si = *ctx.sheet_idx;
        if ctx.net.as_ref().is_some_and(|n| n.sheet_position_pending(si)) {
            *ctx.status = "正在等待宿主确认插删操作".into();
            return;
        }
        if ctx.calc.deps_pending {
            *ctx.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return;
        }
    }
    if host.prot_denied(ProtOp::FormatColumns, "隐藏或取消隐藏列") {
        return;
    }
    let mut intervals: Vec<(u32, u32)> = raw_intervals
        .iter()
        .map(|&(a, b)| (a.min(b).min(MAX_COLS - 1), a.max(b).min(MAX_COLS - 1)))
        .collect();
    intervals.sort_unstable();
    let mut coalesced: Vec<(u32, u32)> = Vec::with_capacity(intervals.len());
    for (lo, hi) in intervals {
        if let Some(last) = coalesced.last_mut()
            && lo <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(hi);
        } else {
            coalesced.push((lo, hi));
        }
    }
    let was_shared_only = host.only_shared_cell_edits();
    let delegated = host.is_delegated_collab_client();
    if hide {
        let (si, candidate, diffs, total_span, layout_clean) = {
            let ctx = host.ctx_mut();
            let si = *ctx.sheet_idx;
            let total_span: u64 = coalesced
                .iter()
                .map(|&(a, b)| u64::from(b - a) + 1)
                .sum();
            if total_span >= u64::from(MAX_COLS) {
                *ctx.status = "不能隐藏工作表中的所有列".into();
                return;
            }
            let prev_len = ctx.wb.sheet(si).hidden_cols.len();
            let mut candidate = ctx.wb.sheet(si).hidden_cols.clone();
            for &(c1, c2) in &coalesced {
                candidate.insert_range(c1, c2);
            }
            if candidate.len() >= MAX_COLS as usize {
                *ctx.status = "不能隐藏工作表中的所有列".into();
                return;
            }
            if candidate.len() == prev_len {
                *ctx.status = "所选列已处于隐藏状态".into();
                return;
            }
            let mut diffs = Vec::new();
            {
                let cur = &ctx.wb.sheet(si).hidden_cols;
                for &(c1, c2) in &coalesced {
                    for (a, b) in cur.complement_in(c1, c2) {
                        for c in a..=b {
                            diffs.push((c, false, true));
                        }
                    }
                }
            }
            (si, candidate, diffs, total_span, !ctx.wb.sheet(si).layout_dirty)
        };
        let layout_ok_before = layout_clean || {
            let sh = host.ctx_mut().wb.sheet(si).clone();
            host.sheet_layout_is_synced(&sh)
        };
        let (sel, net_synced) = {
            let ctx = host.ctx_mut();
            ctx.wb.apply_hidden_cols(si, candidate);
            let net_synced = ctx.net.and_then(|net| {
                (!diffs.is_empty()).then(|| {
                    ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net,
                        si,
                        SheetMetaKind::HiddenCols(
                            diffs.iter().map(|&(c, _, _)| (c, true)).collect(),
                        ),
                    )
                })
            });
            (*ctx.sel, net_synced)
        };
        if let Some(synced) = net_synced {
            host.mark_sheet_layout_synced(si, synced && layout_ok_before);
        }
        if !diffs.is_empty() {
            host.commit_meta_tx(
                "隐藏列",
                (si, sel.0, sel.1),
                MetaEdit {
                    sheet: si,
                    hidden_cols: diffs,
                    ..Default::default()
                },
                RecalcScope::None,
                false,
                Vec::new(),
            );
        } else {
            host.apply_tx_effects(
                "隐藏列",
                &TxEffects {
                    invalidate_render_caches: true,
                    touched_sheets: vec![si],
                    ..Default::default()
                },
            );
        }
        let ctx = host.ctx_mut();
        if was_shared_only && delegated {
            ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
        }
        *ctx.status = format!("已隐藏 {total_span} 列");
    } else {
        let (si, layout_clean) = {
            let ctx = host.ctx_mut();
            let si = *ctx.sheet_idx;
            (si, !ctx.wb.sheet(si).layout_dirty)
        };
        let layout_ok_before = layout_clean || {
            let sh = host.ctx_mut().wb.sheet(si).clone();
            host.sheet_layout_is_synced(&sh)
        };
        let (sel, removed_cols, restored_widths, total, net_synced) = {
            let ctx = host.ctx_mut();
            let res = match ctx.wb.unhide_col_intervals(si, &coalesced) {
                Ok(res) => res,
                Err(msg) => {
                    *ctx.status = msg.into();
                    return;
                }
            };
            let removed_cols = res.removed;
            let restored_widths = res.restored_sizes;
            let fallback_w = res.fallback_size;
            let total = res.total;
            let net_synced = ctx.net.map(|net| {
                let mut synced = layout_ok_before;
                if !removed_cols.is_empty() {
                    synced &= ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net,
                        si,
                        SheetMetaKind::HiddenCols(removed_cols.iter().map(|&c| (c, false)).collect()),
                    );
                }
                if !restored_widths.is_empty() {
                    synced &= ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net,
                        si,
                        SheetMetaKind::ColWidths(
                            restored_widths
                                .iter()
                                .map(|&(c, _, _)| (c, fallback_w))
                                .collect(),
                        ),
                    );
                }
                synced
            });
            (*ctx.sel, removed_cols, restored_widths, total, net_synced)
        };
        if let Some(synced) = net_synced {
            host.mark_sheet_layout_synced(si, synced);
        }
        host.commit_meta_tx(
            "取消隐藏列",
            (si, sel.0, sel.1),
            MetaEdit {
                sheet: si,
                hidden_cols: removed_cols.into_iter().map(|c| (c, true, false)).collect(),
                col_widths: restored_widths,
                ..Default::default()
            },
            RecalcScope::None,
            false,
            Vec::new(),
        );
        let ctx = host.ctx_mut();
        if was_shared_only && delegated {
            ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
        }
        *ctx.status = format!("已取消隐藏 {total} 列");
    }
}

/// 双击表头隐藏双线标记：一键展开该隐藏区间内的所有手动隐藏/零尺寸行列（筛选隐藏行保持不变并给出明确提示）。
pub(crate) fn unhide_header_gap(
    host: &mut impl StructuralOpsHost,
    columns: bool,
    start: u32,
    end: u32,
) {
    if start > end {
        return;
    }
    if columns {
        set_cols_hidden_undoable(host, start, end, false);
    } else {
        let should_unhide = {
            let ctx = host.ctx_mut();
            let si = *ctx.sheet_idx;
            let sh = ctx.wb.sheet(si);
            let has_manual_or_zero = sh.hidden_rows_user.intersects_range(start, end)
                || axis_has_zero_in_range(&sh.rows, start, end);
            if !has_manual_or_zero {
                if sh.hidden_rows.intersects_range(start, end) {
                    *ctx.status = "这些行由筛选隐藏，请通过筛选按钮恢复".into();
                }
                false
            } else {
                true
            }
        };
        if should_unhide {
            set_rows_hidden_undoable(host, start, end, false);
        }
    }
}

// ============================================================================
// 6. Row / Column Insert / Delete / Move Structural Commands
// ============================================================================

/// 插入/删除行列：结构 + 撤销 + 协作广播
pub(crate) fn structural(host: &mut impl StructuralOpsHost, op: Structural) {
    {
        let ctx = host.ctx_mut();
        if ctx.calc.deps_pending {
            *ctx.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return;
        }
    }
    {
        let need = match &op {
            Structural::InsertRows { .. } => Some((ProtOp::InsertRows, "插入行")),
            Structural::InsertCols { .. } => Some((ProtOp::InsertColumns, "插入列")),
            Structural::DeleteRows { .. } => Some((ProtOp::DeleteRows, "删除行")),
            Structural::DeleteCols { .. } => Some((ProtOp::DeleteColumns, "删除列")),
            #[allow(unreachable_patterns)]
            _ => None,
        };
        if let Some((perm, label)) = need {
            if host.prot_denied(perm, label) {
                return;
            }
        } else if host.edit_blocked() {
            return;
        }
    }
    if !host.finish_pending_edit() {
        return;
    }
    let idx = *host.ctx_mut().sheet_idx;
    if host.structural_partially_slices_pivot(idx, &op) {
        *host.ctx_mut().status = "不能更改数据透视表的该部分（请整体移动或删除透视表）".into();
        return;
    }
    let bounds_reject = {
        let ctx = host.ctx_mut();
        match crate::doc_io::xls_bounds_guard::check_structural_bounds(ctx.wb, idx, &op) {
            Err(msg) => Some((ctx.doc_uid, msg)),
            Ok(()) => {
                if let Err(err) =
                    sheetcore::tx::WorkbookTx::preflight(ctx.wb, &TxIntent::from_structural(idx, &op))
                {
                    *ctx.status = err.message().into();
                    return;
                }
                None
            }
        }
    };
    if let Some((doc_uid, msg)) = bounds_reject {
        host.set_notice(crate::doc_io::xls_bounds_guard::bounds_exceeded_notice(
            doc_uid,
            msg.clone(),
        ));
        *host.ctx_mut().status = msg;
        return;
    }
    if let Some((holder, r, c)) = host.structural_lease_conflict(idx, &op) {
        *host.ctx_mut().status = format!(
            "{holder} 正在编辑受影响区域的 {}，请待其完成后再{}",
            cell_name(r, c),
            op.label()
        );
        return;
    }
    if host.confirm_native_edit(native_edit_ui::AxisEdit::Structural(op.clone())) {
        return;
    }
    if !host.flush_before_ordered_change() {
        return;
    }
    match host.try_request_room_axis_structural(idx, &op) {
        Ok(true) => return,
        Ok(false) => {}
        Err(message) => {
            *host.ctx_mut().status = message;
            return;
        }
    }
    let proceed_local = {
        let ctx = host.ctx_mut();
        if let Some(net) = ctx.net {
            if let Err(message) = net.broadcast_structural(idx, &op) {
                *ctx.status = message;
                return;
            }
            if !net.hosting {
                *ctx.status = format!("等待宿主确认{}", op.label());
                return;
            }
        }
        true
    };
    if proceed_local {
        apply_local_structural(host, idx, op);
    }
}

pub(crate) fn apply_local_structural(
    host: &mut impl StructuralOpsHost,
    idx: usize,
    op: Structural,
) {
    let start_axis = host.ctx_mut().wb.sheets.get(idx).map(|s| (s.identity,s.coordinate_revision()));
    let updates = host.structural_updates(idx, &op);
    let (pivots_before, sel) = {
        let ctx = host.ctx_mut();
        (ctx.wb.pivots.len(), *ctx.sel)
    };
    let label = op.label();
    // A legacy Structural message carries coordinates alone. All participants must
    // replay that message identically, including the host applying its local echo.
    let intent = if host.ctx_mut().net.is_some() {
        TxIntent::from_structural(idx, &op)
    } else {
        TxIntent::from_structural_with_inserted_borders(idx, &op)
    };
    let (entry_id, effects) = match host.execute_local_tx_with_recalc(
        intent,
        Some(label.clone()),
        (idx, sel.0, sel.1),
        Some(updates),
    ) {
        Ok(ok) => ok,
        Err(TxError::NoOp) => return,
        Err(err) => {
            *host.ctx_mut().status = err.message().into();
            return;
        }
    };
    let removed_pivots = pivots_before.saturating_sub(host.ctx_mut().wb.pivots.len());
    host.shift_collab_coordinates(idx, &op);
    {
        let ctx = host.ctx_mut();
        if let Some(net) = ctx.net {
            ctx.collab.shift_intro.sync_struct_rev(net.structure_seen());
        }
    }
    if let Some(source) = start_axis { host.project_revision_axis(idx, source, &op); }
    host.audit_note_structural(None, idx, &op, (entry_id != 0).then_some(entry_id));
    match op {
        Structural::DeleteCols { .. } => reclaim_after_axis_delete(host, idx, true),
        Structural::DeleteRows { .. } => reclaim_after_axis_delete(host, idx, false),
        _ => {}
    }
    let ctx = host.ctx_mut();
    *ctx.status = if ctx.net.is_some() {
        format!("{label}（已提交协作队列）")
    } else {
        format!("{label}（可 Ctrl+Z 撤销）")
    };
    if removed_pivots > 0 {
        ctx.status
            .push_str(&format!("；已移除 {removed_pivots} 个源字段或区域被删除的透视表定义"));
    }
    if effects.detached_sources {
        ctx.status
            .push_str("；部分数据源的绑定区域已失效，请重新选择区域并导入");
    }
}

/// 删除工作表行区间 `[r1..=r2]`：当存在自动筛选隐藏行（`!sh.hidden_rows.is_empty()`）且与选区相交时，
/// 仅删除可见行闭区间并保留中间被筛选隐藏的行，在单人模式下合并为单条 Undo 记录。
pub(crate) fn delete_rows_range(host: &mut impl StructuralOpsHost, r1: u32, r2: u32) {
    if r1 > r2 {
        return;
    }
    let (idx, has_filter_hidden, intervals) = {
        let ctx = host.ctx_mut();
        let idx = *ctx.sheet_idx;
        let sh = ctx.wb.sheet(idx);
        let has_filter_hidden =
            !sh.hidden_rows.is_empty() && sh.hidden_rows.intersects_range(r1, r2);
        let intervals = if has_filter_hidden {
            visible_row_intervals_in_range(&sh.hidden_rows, r1, r2)
        } else {
            Vec::new()
        };
        (idx, has_filter_hidden, intervals)
    };
    if !has_filter_hidden {
        structural(
            host,
            Structural::DeleteRows {
                at: r1,
                n: r2 - r1 + 1,
            },
        );
        return;
    }
    if intervals.is_empty() {
        *host.ctx_mut().status = "选区内没有可删除的可见行（筛选隐藏行已保留）".into();
        return;
    }
    if intervals.len() == 1 {
        let (lo, hi) = intervals[0];
        structural(
            host,
            Structural::DeleteRows {
                at: lo,
                n: hi - lo + 1,
            },
        );
        return;
    }
    if host.ctx_mut().calc.deps_pending {
        *host.ctx_mut().status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
        return;
    }
    if host.prot_denied(ProtOp::DeleteRows, "删除行") {
        return;
    }
    if !host.finish_pending_edit() {
        return;
    }
    {
        let ctx = host.ctx_mut();
        if let Err(msg) = sheetcore::room_tx::validate_delete_row_intervals_on_workbook(
            ctx.wb,
            idx,
            &intervals,
        ) {
            *ctx.status = msg;
            return;
        }
    }
    for &(lo, hi) in &intervals {
        let op = Structural::DeleteRows {
            at: lo,
            n: hi - lo + 1,
        };
        if let Some((holder, r, c)) = host.structural_lease_conflict(idx, &op) {
            *host.ctx_mut().status = format!(
                "{holder} 正在编辑受影响区域的 {}，请待其完成后再删除行",
                cell_name(r, c)
            );
            return;
        }
    }
    if host.confirm_native_edit(native_edit_ui::AxisEdit::DeleteVisibleRows(r1, r2)) {
        return;
    }
    let first_lo = intervals[0].0;
    let total_deleted: u32 = intervals.iter().map(|&(lo, hi)| hi - lo + 1).sum();
    let label = Structural::DeleteRows {
        at: first_lo,
        n: total_deleted,
    }
    .label();
    let pivots_before = host.ctx_mut().wb.pivots.len();
    match host.execute_delete_row_intervals(idx, intervals, label.clone()) {
        Ok(true) => {
            reclaim_after_axis_delete(host, idx, false);
            let ctx = host.ctx_mut();
            let removed_pivots = pivots_before.saturating_sub(ctx.wb.pivots.len());
            *ctx.status = format!("{label}（已保留筛选隐藏行，可 Ctrl+Z 撤销）");
            if removed_pivots > 0 {
                ctx.status.push_str(&format!(
                    "；已移除 {removed_pivots} 个源字段或区域被删除的透视表定义"
                ));
            }
        }
        Ok(false) => {}
        Err(msg) => {
            *host.ctx_mut().status = msg;
        }
    }
}

/// 删除多段不连续行/列区间（支持 Ctrl 多选整行/整列与删除空列）：
/// - 行轴：保留自动筛选隐藏行，经由 `execute_delete_row_intervals` 走统一原子事务（离线/协作均生效）；
/// - 列轴：单区间走 `structural(DeleteCols)`，多区间在离线模式走 `TxIntent::DeleteColIntervals` 单步撤销，协作会话安全拒绝不产生半提交。
pub(crate) fn delete_axis_intervals(
    host: &mut impl StructuralOpsHost,
    is_col: bool,
    raw_intervals: Vec<(u32, u32)>,
) {
    if raw_intervals.is_empty() {
        return;
    }
    let limit = if is_col { MAX_COLS } else { MAX_ROWS };
    let mut intervals: Vec<(u32, u32)> = raw_intervals
        .into_iter()
        .filter(|&(a, b)| a <= b && b < limit)
        .collect();
    intervals.sort_unstable();
    let mut coalesced: Vec<(u32, u32)> = Vec::with_capacity(intervals.len());
    for (lo, hi) in intervals {
        if let Some(last) = coalesced.last_mut()
            && lo <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(hi);
        } else {
            coalesced.push((lo, hi));
        }
    }
    if coalesced.is_empty() {
        return;
    }
    if !is_col {
        let (idx, vis_intervals, had_filter_hidden) = {
            let ctx = host.ctx_mut();
            let idx = *ctx.sheet_idx;
            let sh = ctx.wb.sheet(idx);
            let mut out = Vec::new();
            let mut filtered_any = false;
            for &(lo, hi) in &coalesced {
                if !sh.hidden_rows.is_empty() && sh.hidden_rows.intersects_range(lo, hi) {
                    filtered_any = true;
                    out.extend(visible_row_intervals_in_range(&sh.hidden_rows, lo, hi));
                } else {
                    out.push((lo, hi));
                }
            }
            (idx, out, filtered_any)
        };
        if vis_intervals.is_empty() {
            *host.ctx_mut().status = "选区内没有可删除的可见行（筛选隐藏行已保留）".into();
            return;
        }
        if vis_intervals.len() == 1 {
            let (lo, hi) = vis_intervals[0];
            structural(
                host,
                Structural::DeleteRows {
                    at: lo,
                    n: hi - lo + 1,
                },
            );
            return;
        }
        if host.ctx_mut().calc.deps_pending {
            *host.ctx_mut().status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return;
        }
        if host.prot_denied(ProtOp::DeleteRows, "删除行") {
            return;
        }
        if !host.finish_pending_edit() {
            return;
        }
        {
            let ctx = host.ctx_mut();
            if let Err(msg) = sheetcore::room_tx::validate_delete_row_intervals_on_workbook(
                ctx.wb,
                idx,
                &vis_intervals,
            ) {
                *ctx.status = msg;
                return;
            }
        }
        for &(lo, hi) in &vis_intervals {
            let op = Structural::DeleteRows {
                at: lo,
                n: hi - lo + 1,
            };
            if let Some((holder, r, c)) = host.structural_lease_conflict(idx, &op) {
                *host.ctx_mut().status = format!(
                    "{holder} 正在编辑受影响区域的 {}，请待其完成后再删除行",
                    cell_name(r, c)
                );
                return;
            }
        }
        if has_preserved_native_parts(host)
            && host.confirm_native_edit(native_edit_ui::AxisEdit::DeleteIntervals {
                is_col: false,
                intervals: vis_intervals.clone(),
            })
        {
            return;
        }
        let total: u32 = vis_intervals.iter().map(|&(lo, hi)| hi - lo + 1).sum();
        let label = format!("批量删除 {total} 行");
        let pivots_before = host.ctx_mut().wb.pivots.len();
        match host.execute_delete_row_intervals(idx, vis_intervals, label.clone()) {
            Ok(true) => {
                reclaim_after_axis_delete(host, idx, false);
                let ctx = host.ctx_mut();
                let removed_pivots = pivots_before.saturating_sub(ctx.wb.pivots.len());
                *ctx.status = if had_filter_hidden {
                    format!("{label}（已保留筛选隐藏行，可 Ctrl+Z 撤销）")
                } else {
                    format!("{label}（可 Ctrl+Z 撤销）")
                };
                if removed_pivots > 0 {
                    ctx.status.push_str(&format!(
                        "；已移除 {removed_pivots} 个源字段或区域被删除的透视表定义"
                    ));
                }
            }
            Ok(false) => {}
            Err(msg) => {
                *host.ctx_mut().status = msg;
            }
        }
        return;
    }

    if coalesced.len() == 1 {
        let (lo, hi) = coalesced[0];
        structural(
            host,
            Structural::DeleteCols {
                at: lo,
                n: hi - lo + 1,
            },
        );
        return;
    }
    if host.ctx_mut().calc.deps_pending {
        *host.ctx_mut().status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
        return;
    }
    if host.prot_denied(ProtOp::DeleteColumns, "删除列") {
        return;
    }
    if !host.finish_pending_edit() {
        return;
    }
    {
        let ctx = host.ctx_mut();
        if ctx.net.is_some() || ctx.collab.room_lost {
            *ctx.status = "当前协作会话暂不支持一次删除多段不连续列，请分次删除".into();
            return;
        }
        let idx = *ctx.sheet_idx;
        if let Err(msg) =
            sheetcore::structural::validate_delete_col_intervals_on_workbook(ctx.wb, idx, &coalesced)
        {
            *ctx.status = msg;
            return;
        }
    }
    if has_preserved_native_parts(host)
        && host.confirm_native_edit(native_edit_ui::AxisEdit::DeleteIntervals {
            is_col: true,
            intervals: coalesced.clone(),
        })
    {
        return;
    }
    let (idx, sel, pivots_before) = {
        let ctx = host.ctx_mut();
        (*ctx.sheet_idx, *ctx.sel, ctx.wb.pivots.len())
    };
    let total: u32 = coalesced.iter().map(|&(lo, hi)| hi - lo + 1).sum();
    let label = format!("批量删除 {total} 列");
    match host.execute_local_tx(
        TxIntent::from_delete_col_intervals(idx, coalesced),
        Some(label.clone()),
        (idx, sel.0, sel.1),
    ) {
        Ok((_entry_id, effects)) => {
            reclaim_after_axis_delete(host, idx, true);
            let ctx = host.ctx_mut();
            let removed_pivots = pivots_before.saturating_sub(ctx.wb.pivots.len());
            *ctx.status = format!("{label}（可 Ctrl+Z 撤销）");
            if removed_pivots > 0 {
                ctx.status.push_str(&format!(
                    "；已移除 {removed_pivots} 个源字段或区域被删除的透视表定义"
                ));
            }
            if effects.detached_sources {
                ctx.status
                    .push_str("；部分数据源的绑定区域已失效，请重新选择区域并导入");
            }
        }
        Err(TxError::NoOp) => {}
        Err(err) => {
            *host.ctx_mut().status = err.message().into();
        }
    }
}

/// 删除行/列成功后立即回收滚动边界与悬空选区：
/// - 若选区（如选中 `K:Z`、`K:XFD`、`500:1048576` 删尾部空白列/行）超出删除后的有效视觉内容边界，
///   收敛选区至有效边界末端，防止选区继续撑大滚动条；
/// - 若当前滚动位置滞留在新的内容最大滚动范围之外，立即收回并清空平滑滚动目标。
fn reclaim_after_axis_delete(host: &mut impl StructuralOpsHost, idx: usize, is_col: bool) {
    let (cols, rows) = host.view_axes();
    let ctx = host.ctx_mut();
    if *ctx.sheet_idx != idx {
        return;
    }
    let bounds = crate::grid::scroll_bounds::compute_sheet_visual_bounds(ctx.wb, idx, None);
    let sh = ctx.wb.sheet(idx);
    let (fy, fx) = effective_freeze_panes(ctx.view.view_mode, sh.freeze);
    if is_col {
        let new_c2 = if bounds.has_content { bounds.max_col } else { 0 };
        if ctx.sel.1 > new_c2 || ctx.sel_end.1 > new_c2 {
            let was_whole_cols = (ctx.sel.0 == 0 && ctx.sel_end.0 >= MAX_ROWS - 1)
                || (ctx.sel_end.0 == 0 && ctx.sel.0 >= MAX_ROWS - 1);
            ctx.sel.1 = ctx.sel.1.min(new_c2);
            ctx.sel_end.1 = ctx.sel_end.1.min(new_c2);
            if was_whole_cols {
                ctx.sel.0 = 0;
                ctx.sel_end.0 = 0;
            }
        }
        if ctx
            .view
            .extra_sel
            .iter()
            .any(|&(_, c1, _, c2)| c1 > new_c2 || c2 > new_c2)
        {
            ctx.view.extra_sel.clear();
            ctx.view.bump_extra_sel_rev();
        }
        if ctx.view.view_mode == 0 {
            let view_w = (ctx.last_view.x - crate::HEAD_W).max(1.0);
            let hb = crate::grid::scroll_bounds::compute_horizontal_scroll_bounds(
                &cols,
                bounds,
                *ctx.sel,
                *ctx.sel_end,
                view_w,
                cols.pos(fx),
                ctx.view.scroll.x,
            );
            let max_x = if bounds.has_content { hb.content_max_scroll } else { 0.0 };
            if ctx.view.scroll.x > max_x {
                ctx.view.scroll.x = max_x;
                *ctx.scroll_target = None;
            }
        }
    } else {
        let new_r2 = if bounds.has_content { bounds.max_row } else { 0 };
        if ctx.sel.0 > new_r2 || ctx.sel_end.0 > new_r2 {
            let was_whole_rows = (ctx.sel.1 == 0 && ctx.sel_end.1 >= MAX_COLS - 1)
                || (ctx.sel_end.1 == 0 && ctx.sel.1 >= MAX_COLS - 1);
            ctx.sel.0 = ctx.sel.0.min(new_r2);
            ctx.sel_end.0 = ctx.sel_end.0.min(new_r2);
            if was_whole_rows {
                ctx.sel.1 = 0;
                ctx.sel_end.1 = 0;
            }
        }
        if ctx
            .view
            .extra_sel
            .iter()
            .any(|&(r1, _, r2, _)| r1 > new_r2 || r2 > new_r2)
        {
            ctx.view.extra_sel.clear();
            ctx.view.bump_extra_sel_rev();
        }
        if ctx.view.view_mode == 0 {
            let view_h = (ctx.last_view.y - crate::HEAD_H).max(1.0);
            let vb = crate::grid::scroll_bounds::compute_vertical_scroll_bounds(
                &rows,
                bounds,
                *ctx.sel,
                *ctx.sel_end,
                view_h,
                rows.pos(fy),
                ctx.view.scroll.y,
            );
            let max_y = if bounds.has_content { vb.content_max_scroll } else { 0.0 };
            if ctx.view.scroll.y > max_y {
                ctx.view.scroll.y = max_y;
                *ctx.scroll_target = None;
            }
        }
    }
}

/// 执行批量多位置插行/插列，离线作为一次可撤销的结构编辑。
// 避免无须确认的普通簿复制多段坐标。原确认入口仍核本次文档的同意记录。
fn has_preserved_native_parts(host: &mut impl StructuralOpsHost) -> bool {
    host.ctx_mut()
        .wb
        .office_source
        .as_ref()
        .is_some_and(|s| s.has_private_parts())
}

pub(crate) fn execute_multi_insert_axis(
    host: &mut impl StructuralOpsHost,
    is_col: bool,
    positions: Vec<u32>,
    label: String,
) {
    if positions.is_empty() {
        return;
    }
    if host.ctx_mut().calc.deps_pending {
        *host.ctx_mut().status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
        return;
    }
    let (perm, perm_lbl) = if is_col {
        (ProtOp::InsertColumns, "插入列")
    } else {
        (ProtOp::InsertRows, "插入行")
    };
    if host.prot_denied(perm, perm_lbl) {
        return;
    }
    if !host.finish_pending_edit() {
        return;
    }
    let (idx, sel, in_room) = {
        let ctx = host.ctx_mut();
        (*ctx.sheet_idx, *ctx.sel, ctx.net.is_some() || ctx.collab.room_lost)
    };
    if in_room {
        *host.ctx_mut().status =
            "当前协作会话暂不支持一次在多处同时插入行列，请分次操作或先在本地编辑".into();
        return;
    }
    let axis = if is_col {
        sheetcore::refs::Axis::Col
    } else {
        sheetcore::refs::Axis::Row
    };
    let pending =
        has_preserved_native_parts(host).then(|| native_edit_ui::AxisEdit::InsertPositions {
            is_col,
            positions: positions.clone(),
            label: label.clone(),
        });
    let intent = TxIntent::from_multi_insert_with_inserted_borders(idx, axis, positions);
    {
        let ctx = host.ctx_mut();
        if let Err(err) = sheetcore::tx::WorkbookTx::preflight(ctx.wb, &intent) {
            *ctx.status = err.message().into();
            return;
        }
    }
    if pending.is_some_and(|action| host.confirm_native_edit(action)) {
        return;
    }
    match host.execute_local_tx(intent, Some(label.clone()), (idx, sel.0, sel.1)) {
        Ok((_entry_id, effects)) => {
            let ctx = host.ctx_mut();
            *ctx.status = format!("{label}（可 Ctrl+Z 撤销）");
            if effects.detached_sources {
                ctx.status
                    .push_str("；部分数据源的绑定区域已失效，请重新选择区域并导入");
            }
        }
        Err(TxError::NoOp) => {}
        Err(err) => {
            *host.ctx_mut().status = err.message().into();
        }
    }
}

/// 在多选区（含 Ctrl 不连续多选）的每个区间上方/下方（或左侧/右侧）批量插入行或列。
pub(crate) fn insert_axis_multi(
    host: &mut impl StructuralOpsHost,
    is_col: bool,
    after: bool,
    count: Option<u32>,
) {
    let rects = host.sel_rects();
    let intervals = crate::ctx_menu_ops::selected_axis_intervals(&rects, is_col);
    if intervals.is_empty() {
        return;
    }
    let limit = if is_col { MAX_COLS } else { MAX_ROWS };
    let cap: usize = if is_col { 16_000 } else { 50_000 };
    if intervals.len() == 1 {
        let (lo, hi) = intervals[0];
        let n = count.unwrap_or(hi - lo + 1).clamp(1, limit);
        let at = if after {
            let Some(next) = hi.checked_add(1).filter(|&v| v < limit) else {
                *host.ctx_mut().status = if is_col {
                    "已到达工作表右侧边界，无法在右侧插入列".into()
                } else {
                    "已到达工作表底部边界，无法在下方插入行".into()
                };
                return;
            };
            next
        } else {
            lo
        };
        let op = if is_col {
            Structural::InsertCols { at, n }
        } else {
            Structural::InsertRows { at, n }
        };
        structural(host, op);
        return;
    }
    let mut positions = Vec::new();
    for &(lo, hi) in &intervals {
        let n = count.unwrap_or(hi - lo + 1).max(1) as usize;
        if positions.len().saturating_add(n) > cap {
            *host.ctx_mut().status = if is_col {
                "单次多选插入列数超出上限（16,000 列），请缩小范围".into()
            } else {
                "单次多选插入行数超出上限（50,000 行），请缩小范围".into()
            };
            return;
        }
        let at = if after {
            let Some(next) = hi.checked_add(1).filter(|&v| v < limit) else {
                *host.ctx_mut().status = if is_col {
                    "所选列包含末列，无法在右侧插入列".into()
                } else {
                    "所选行包含末行，无法在下方插入行".into()
                };
                return;
            };
            next
        } else {
            lo
        };
        positions.extend(std::iter::repeat_n(at, n));
    }
    let total = positions.len();
    let label = if is_col {
        if after {
            format!("在 {} 处右侧共插入 {total} 列", intervals.len())
        } else {
            format!("在 {} 处左侧共插入 {total} 列", intervals.len())
        }
    } else if after {
        format!("在 {} 处下方共插入 {total} 行", intervals.len())
    } else {
        format!("在 {} 处上方共插入 {total} 行", intervals.len())
    };
    execute_multi_insert_axis(host, is_col, positions, label);
}

/// 隔行插入空行 / 隔列插入空列：在相邻选中行（或列）之间各插入 1 条空白行（或列）；
/// 若全部为 Ctrl 离散单行/单列，则在每条选中行下方（或选中列右侧）各插入 1 条。
pub(crate) fn insert_interleaved_axis(host: &mut impl StructuralOpsHost, is_col: bool) {
    let rects = host.sel_rects();
    let intervals = crate::ctx_menu_ops::selected_axis_intervals(&rects, is_col);
    let limit = if is_col { MAX_COLS } else { MAX_ROWS };
    let cap: u64 = if is_col { 16_000 } else { 50_000 };
    let total_sel: u64 = intervals
        .iter()
        .map(|&(lo, hi)| u64::from(hi - lo) + 1)
        .sum();
    if total_sel < 2 {
        *host.ctx_mut().status = if is_col {
            "请先选中至少 2 列再执行隔列插入".into()
        } else {
            "请先选中至少 2 行再执行隔行插入".into()
        };
        return;
    }
    if total_sel > cap {
        *host.ctx_mut().status = if is_col {
            "隔列插入范围过大（上限 16,000 列），请缩小选区".into()
        } else {
            "隔行插入范围过大（上限 50,000 行），请缩小选区".into()
        };
        return;
    }
    let has_multi_span = intervals.iter().any(|&(lo, hi)| hi > lo);
    let mut positions = Vec::new();
    if has_multi_span {
        for &(lo, hi) in &intervals {
            for pos in (lo + 1)..=hi {
                positions.push(pos);
            }
        }
    } else {
        for &(lo, _) in &intervals {
            if let Some(next) = lo.checked_add(1).filter(|&v| v < limit) {
                positions.push(next);
            }
        }
    }
    if positions.is_empty() {
        return;
    }
    let label = if is_col {
        format!("隔列插入 {} 个空列", positions.len())
    } else {
        format!("隔行插入 {} 个空行", positions.len())
    };
    execute_multi_insert_axis(host, is_col, positions, label);
}

/// 冻结至指定行（含该行）或指定列（含该列），保留另一轴已有冻结设置，与拆分互斥。
pub(crate) fn freeze_to_axis(host: &mut impl StructuralOpsHost, is_col: bool, idx: u32) {
    let limit = if is_col { MAX_COLS } else { MAX_ROWS };
    let Some(target) = idx.checked_add(1).filter(|&v| v < limit) else {
        *host.ctx_mut().status = if is_col {
            "无法冻结至最后一列".into()
        } else {
            "无法冻结至最后一行".into()
        };
        return;
    };
    let max_freeze = if is_col {
        MAX_FREEZE_COLS
    } else {
        MAX_FREEZE_ROWS
    };
    if target > max_freeze {
        *host.ctx_mut().status = if is_col {
            format!("最多支持冻结左侧 {MAX_FREEZE_COLS} 列")
        } else {
            format!("最多支持冻结上方 {MAX_FREEZE_ROWS} 行")
        };
        return;
    }
    let (si, new_freeze, label, status) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let cur = ctx.wb.sheet(si).freeze;
        let new_freeze = match (is_col, cur) {
            (false, Some((_, fc))) => Some((target, fc.min(MAX_FREEZE_COLS))),
            (false, None) => Some((target, 0)),
            (true, Some((fr, _))) => Some((fr.min(MAX_FREEZE_ROWS), target)),
            (true, None) => Some((0, target)),
        };
        let label = if is_col {
            format!("冻结至 {} 列", col_label(idx))
        } else {
            format!("冻结至第 {target} 行")
        };
        let status = if is_col {
            format!("已冻结至 {} 列（共冻结左侧 {} 列）", col_label(idx), target)
        } else {
            format!("已冻结至第 {target} 行（共冻结上方 {target} 行）")
        };
        (si, new_freeze, label, status)
    };
    if host
        .commit_peer_eq_meta(si, &label, SheetMetaKind::Freeze(new_freeze))
        .is_ok()
    {
        let ctx = host.ctx_mut();
        ctx.view.split_panes = None;
        ctx.view.split_scroll = Vec2::ZERO;
        *ctx.status = status;
    }
}

/// 取消冻结窗格（同步协作与撤销）。
pub(crate) fn unfreeze_panes(host: &mut impl StructuralOpsHost) {
    let si = *host.ctx_mut().sheet_idx;
    if host
        .commit_peer_eq_meta(si, "取消冻结窗格", SheetMetaKind::Freeze(None))
        .is_ok()
    {
        let ctx = host.ctx_mut();
        ctx.view.split_panes = None;
        ctx.view.split_scroll = Vec2::ZERO;
        *ctx.status = "已取消冻结窗格".into();
    }
}

/// 整行/整列拖拽移动（统一走结构快照、全簿重算与渲染/验证缓存失效）。
pub(crate) fn move_axis_headers(
    host: &mut impl StructuralOpsHost,
    is_rows: bool,
    from: u32,
    n: u32,
    drop: u32,
) -> bool {
    if host.edit_blocked() {
        return false;
    }
    if host.ctx_mut().calc.deps_pending {
        *host.ctx_mut().status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
        return false;
    }
    if !host.finish_pending_edit() {
        return false;
    }
    let (idx, has_net, pivots_before, sel) = {
        let ctx = host.ctx_mut();
        (*ctx.sheet_idx, ctx.net.is_some(), ctx.wb.pivots.len(), *ctx.sel)
    };
    let axis = if is_rows {
        sheetcore::refs::Axis::Row
    } else {
        sheetcore::refs::Axis::Col
    };
    let Some(intent) = TxIntent::from_axis_move(idx, axis, from, n, drop) else {
        return false;
    };
    if let TxIntent::Transform(sheetcore::transform::CoordTransform::AxisPermute {
        axis: mv_axis,
        from: mv_from,
        n: mv_n,
        at: mv_at,
        ..
    }) = &intent
    {
        let prot_active = host
            .ctx_mut()
            .wb
            .sheet(idx)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        if prot_active {
            let (ins_op, del_op, perm_msg, lock_msg) = match mv_axis {
                sheetcore::refs::Axis::Row => (
                    ProtOp::InsertRows,
                    ProtOp::DeleteRows,
                    "工作表受保护：移动行需要同时授予「插入行」和「删除行」权限",
                    "工作表受保护：移动范围包含锁定单元格，不能移动行",
                ),
                sheetcore::refs::Axis::Col => (
                    ProtOp::InsertColumns,
                    ProtOp::DeleteColumns,
                    "工作表受保护：移动列需要同时授予「插入列」和「删除列」权限",
                    "工作表受保护：移动范围包含锁定单元格，不能移动列",
                ),
            };
            let perms_ok = host
                .ctx_mut()
                .wb
                .sheet(idx)
                .protection
                .as_ref()
                .is_none_or(|p| p.can(ins_op) && p.can(del_op));
            if !perms_ok {
                *host.ctx_mut().status = perm_msg.into();
                return false;
            }
            let lo = (*mv_from).min(*mv_at);
            let hi = mv_from
                .saturating_add(*mv_n)
                .max(mv_at.saturating_add(*mv_n))
                .saturating_sub(1);
            let span_rect = match mv_axis {
                sheetcore::refs::Axis::Row => (lo, 0, hi, sheetcore::sync::MAX_COLS - 1),
                sheetcore::refs::Axis::Col => (0, lo, sheetcore::sync::MAX_ROWS - 1, hi),
            };
            if host.local_has_any_locked_on(idx, span_rect) {
                *host.ctx_mut().status = lock_msg.into();
                return false;
            }
        }
    }
    if is_rows && n > 0 {
        let lo = from.min(drop);
        let hi = from.saturating_add(n).max(drop);
        if hi > lo && host.ctx_mut().wb.sheet(idx).hidden_rows.intersects_range(lo, hi - 1) {
            *host.ctx_mut().status =
                "筛选状态下无法移动包含隐藏行的行区域，请先清除筛选后再移动".into();
            return false;
        }
    }
    if has_net {
        match host.request_room_axis_permute(idx, axis, from, n, drop) {
            Ok(submitted) => return submitted,
            Err(reason) => {
                *host.ctx_mut().status = reason;
                return false;
            }
        }
    }
    let label = if is_rows { "移动行" } else { "移动列" };
    let (_entry_id, effects) =
        match host.execute_local_tx(intent, Some(label.to_string()), (idx, sel.0, sel.1)) {
            Ok(ok) => ok,
            Err(TxError::NoOp) => return false,
            Err(err) => {
                *host.ctx_mut().status = err.message().into();
                return false;
            }
        };
    let ctx = host.ctx_mut();
    let removed_pivots = pivots_before.saturating_sub(ctx.wb.pivots.len());
    *ctx.status = if is_rows {
        format!("已把第 {}–{} 行移动到第 {} 行前", from + 1, from + n, drop + 1)
    } else {
        format!(
            "已把 {}–{} 列移动到 {} 列前",
            col_label(from),
            col_label(from + n - 1),
            col_label(drop)
        )
    };
    if removed_pivots > 0 {
        ctx.status.push_str(&format!(
            "；已移除 {removed_pivots} 个源字段或区域被破坏的透视表定义"
        ));
    }
    if effects.detached_sources {
        ctx.status
            .push_str("；部分数据源的绑定区域已失效，请重新选择区域并导入");
    }
    true
}

// ============================================================================
// 7. Outline Grouping & Detail Collapse / Expand Commands
// ============================================================================

pub(crate) fn outline_groups(host: &mut impl StructuralOpsHost) -> Arc<OutlineGroups> {
    let ctx = host.ctx_mut();
    let sheet = ctx.wb.sheet(*ctx.sheet_idx);
    let key = (sheet.identity, ctx.wb_epoch, sheet.outline_revision());
    if let Some((_, groups)) = ctx.outline_cache.as_ref().filter(|(k, _)| *k == key) {
        return groups.clone();
    }
    let groups = Arc::new(OutlineGroups::from_sheet(sheet));
    *ctx.outline_cache = Some((key, groups.clone()));
    groups
}

/// 选区是不是「整列」（点列标选出来的：从第 1 行贯穿到末行且非全表）
pub(crate) fn selection_is_columns(host: &impl StructuralOpsHost) -> bool {
    let (r1, c1, r2, c2) = host.sel_rect();
    r1 == 0 && r2 >= 1_048_000 && !(c1 == 0 && c2 >= 16_380)
}

fn contiguous_runs(mut indices: Vec<u32>) -> Vec<(u32, u32)> {
    indices.sort_unstable();
    indices.dedup();
    let mut out = Vec::new();
    for idx in indices {
        if let Some((_, hi)) = out.last_mut()
            && idx == *hi + 1
        {
            *hi = idx;
        } else {
            out.push((idx, idx));
        }
    }
    out
}

#[inline]
fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

#[inline]
fn formula_has_sum_or_subtotal(formula: &str) -> bool {
    let bytes = formula.as_bytes();
    contains_ascii_ignore_case(bytes, b"SUM(") || contains_ascii_ignore_case(bytes, b"SUBTOTAL(")
}

/// 自动分级显示：扫描当前区域内的 SUBTOTAL/SUM 汇总行与汇总列，自动建立行/列分级大纲。
pub(crate) fn auto_outline(host: &mut impl StructuralOpsHost) {
    if host.edit_blocked() {
        return;
    }
    let (si, before, after, groups_added) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let Some(before) = ctx.wb.capture_outline_state(si) else {
            return;
        };
        let Some((r1, c1, r2, c2)) = ctx.wb.sheet(si).used_bounds() else {
            *ctx.status = "当前工作表没有可分级的数据".into();
            return;
        };
        if !ctx.wb.sheet(si).has_formulas() {
            *ctx.status = "未检测到包含 SUM / SUBTOTAL 的汇总行或汇总列，无法自动分级".into();
            return;
        }
        let r2 = r2.min(r1 + 50_000);
        let c2 = c2.min(c1 + 500);
        let mut new_rows = ctx.wb.sheet(si).row_levels.clone();
        let mut new_cols = ctx.wb.sheet(si).col_levels.clone();
        let mut groups_added = 0usize;
        {
            const FLAG_NON_EMPTY: u8 = 1;
            const FLAG_SUM: u8 = 2;
            let sh = ctx.wb.sheet(si);
            let mut row_flags = vec![0u8; (r2 - r1 + 1) as usize];
            let mut col_flags = vec![0u8; (c2 - c1 + 1) as usize];
            let mut any_sum = false;
            // 单趟稀疏遍历 `[r1..=r2, c1..=c2]` 内实际存储的单元格，避免 50,001 × 501 密集逐格探测
            for (k, cell) in sh.iter_rect_views((r1, c1, r2, c2)) {
                let mut f = 0u8;
                if let Some(formula) = cell.formula()
                    && formula_has_sum_or_subtotal(formula)
                {
                    f |= FLAG_SUM;
                    any_sum = true;
                }
                if !matches!(cell.value().as_ref(), Value::Empty) {
                    f |= FLAG_NON_EMPTY;
                }
                if f != 0 {
                    row_flags[(k.row - r1) as usize] |= f;
                    col_flags[(k.col - c1) as usize] |= f;
                }
            }
            if any_sum {
                let mut detail_start: Option<u32> = None;
                for (offset, &flags) in row_flags.iter().enumerate() {
                    let r = r1 + offset as u32;
                    if (flags & FLAG_SUM) != 0 {
                        if let Some(s) = detail_start.take()
                            && r > s
                        {
                            for rr in s..r {
                                let lv = new_rows
                                    .get(&rr)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_add(1)
                                    .min(7);
                                new_rows.insert(rr, lv);
                            }
                            groups_added += 1;
                        }
                    } else if detail_start.is_none() && (flags & FLAG_NON_EMPTY) != 0 {
                        detail_start = Some(r);
                    }
                }
                let mut col_start: Option<u32> = None;
                for (offset, &flags) in col_flags.iter().enumerate() {
                    let c = c1 + offset as u32;
                    if (flags & FLAG_SUM) != 0 {
                        if let Some(s) = col_start.take()
                            && c > s
                        {
                            for cc in s..c {
                                let lv = new_cols
                                    .get(&cc)
                                    .copied()
                                    .unwrap_or(0)
                                    .saturating_add(1)
                                    .min(7);
                                new_cols.insert(cc, lv);
                            }
                            groups_added += 1;
                        }
                    } else if col_start.is_none() && (flags & FLAG_NON_EMPTY) != 0 {
                        col_start = Some(c);
                    }
                }
            }
        }
        if groups_added == 0 {
            *ctx.status = "未检测到包含 SUM / SUBTOTAL 的汇总行或汇总列，无法自动分级".into();
            return;
        }
        let mut after = before.clone();
        after.row_levels = new_rows.into_iter().collect();
        after.col_levels = new_cols.into_iter().collect();
        (si, before, after.canonical(), groups_added)
    };
    if host
        .commit_peer_eq_meta(
            si,
            "自动分级显示",
            SheetMetaKind::Outline {
                before: Box::new(before),
                after: Box::new(after),
            },
        )
        .is_ok()
    {
        *host.ctx_mut().status = format!("已自动建立 {groups_added} 组分级显示");
    }
}

/// 清除工作表全部分级显示（支持 Ctrl+Z 撤销）
pub(crate) fn clear_outline(host: &mut impl StructuralOpsHost) {
    if host.edit_blocked() {
        return;
    }
    let (si, before, after, unhide_rows, unhide_cols) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let Some(before) = ctx.wb.capture_outline_state(si) else {
            return;
        };
        if before.row_levels.is_empty() && before.col_levels.is_empty() {
            *ctx.status = "当前工作表没有分级显示".into();
            return;
        }
        let sh = ctx.wb.sheet(si);
        let unhide_rows: Vec<u32> = before
            .row_levels
            .iter()
            .filter_map(|&(r, _)| sh.hidden_rows_user.contains(&r).then_some(r))
            .collect();
        let unhide_cols: Vec<u32> = before
            .col_levels
            .iter()
            .filter_map(|&(c, _)| sh.hidden_cols.contains(&c).then_some(c))
            .collect();
        let mut after = before.clone();
        after.row_levels.clear();
        after.col_levels.clear();
        (si, before, after, unhide_rows, unhide_cols)
    };
    if (!unhide_rows.is_empty() && host.prot_denied(ProtOp::FormatRows, "清除分级显示"))
        || (!unhide_cols.is_empty() && host.prot_denied(ProtOp::FormatColumns, "清除分级显示"))
    {
        return;
    }
    let prior = host.ctx_mut().undo.top_undo_id();
    if host
        .commit_peer_eq_meta(
            si,
            "清除分级显示",
            SheetMetaKind::Outline {
                before: Box::new(before),
                after: Box::new(after),
            },
        )
        .is_ok()
    {
        set_rows_hidden_intervals_undoable(host, &contiguous_runs(unhide_rows), false);
        set_cols_hidden_intervals_undoable(host, &contiguous_runs(unhide_cols), false);
        let ctx = host.ctx_mut();
        ctx.undo.join_layout_steps_since(prior);
        *ctx.status = "已清除全部分级显示".into();
    }
}

/// 组合：整列选区组合列，其余组合行
pub(crate) fn group_selection(host: &mut impl StructuralOpsHost) {
    if selection_is_columns(host) {
        group_cols(host);
    } else {
        group_rows(host);
    }
}

pub(crate) fn ungroup_selection(host: &mut impl StructuralOpsHost) {
    if selection_is_columns(host) {
        ungroup_cols(host);
    } else {
        ungroup_rows(host);
    }
}

pub(crate) fn group_cols(host: &mut impl StructuralOpsHost) {
    if host.edit_blocked() {
        return;
    }
    let intervals = crate::ctx_menu_ops::selected_axis_intervals(&host.sel_rects(), true);
    if intervals.is_empty() {
        return;
    }
    let (si, before, after) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let Some(before) = ctx.wb.capture_outline_state(si) else {
            return;
        };
        let mut cols: HashMap<u32, u8> = before.col_levels.iter().copied().collect();
        for &(c1, c2) in &intervals {
            for c in c1..=c2 {
                let next = cols.get(&c).copied().unwrap_or(0).saturating_add(1).min(7);
                cols.insert(c, next);
            }
        }
        let mut after = before.clone();
        after.col_levels = cols.into_iter().collect();
        (si, before, after.canonical())
    };
    if host
        .commit_peer_eq_meta(
            si,
            "组合列",
            SheetMetaKind::Outline {
                before: Box::new(before),
                after: Box::new(after),
            },
        )
        .is_ok()
    {
        let (first, last) = (intervals[0].0, intervals.last().unwrap().1);
        *host.ctx_mut().status = if intervals.len() == 1 {
            format!("已组合 {}~{} 列", col_label(first), col_label(last))
        } else {
            let total: u32 = intervals.iter().map(|&(a, b)| b - a + 1).sum();
            format!("已组合 {} 处共 {total} 列", intervals.len())
        };
    }
}

pub(crate) fn ungroup_cols(host: &mut impl StructuralOpsHost) {
    if host.edit_blocked() {
        return;
    }
    let intervals = crate::ctx_menu_ops::selected_axis_intervals(&host.sel_rects(), true);
    if intervals.is_empty() {
        return;
    }
    let (si, before, after) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let Some(before) = ctx.wb.capture_outline_state(si) else {
            return;
        };
        let mut after = before.clone();
        if !after.col_levels.is_empty() {
            after.col_levels.retain_mut(|(c, lv)| {
                let pos = intervals.partition_point(|&(_, hi)| hi < *c);
                if intervals.get(pos).is_some_and(|&(lo, hi)| *c >= lo && *c <= hi) {
                    if *lv <= 1 {
                        return false;
                    }
                    *lv -= 1;
                }
                true
            });
        }
        (si, before, after)
    };
    if host
        .commit_peer_eq_meta(
            si,
            "取消组合列",
            SheetMetaKind::Outline {
                before: Box::new(before),
                after: Box::new(after),
            },
        )
        .is_ok()
    {
        let (first, last) = (intervals[0].0, intervals.last().unwrap().1);
        *host.ctx_mut().status = if intervals.len() == 1 {
            format!("已取消组合 {}~{} 列", col_label(first), col_label(last))
        } else {
            let total: u32 = intervals.iter().map(|&(a, b)| b - a + 1).sum();
            format!("已取消组合 {} 处共 {total} 列", intervals.len())
        };
    }
}

/// 组合：把选区（含 Ctrl 不连续多选）整体升一级（Excel / WPS「组合」）
pub(crate) fn group_rows(host: &mut impl StructuralOpsHost) {
    if host.edit_blocked() {
        return;
    }
    let intervals = crate::ctx_menu_ops::selected_axis_intervals(&host.sel_rects(), false);
    if intervals.is_empty() {
        return;
    }
    let total: u64 = intervals.iter().map(|&(a, b)| u64::from(b - a) + 1).sum();
    if total > 100_000 {
        *host.ctx_mut().status = "单次组合行数上限为 10 万行，请缩小选区范围".into();
        return;
    }
    let (si, before, after) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let Some(before) = ctx.wb.capture_outline_state(si) else {
            return;
        };
        let mut rows: HashMap<u32, u8> = before.row_levels.iter().copied().collect();
        for &(r1, r2) in &intervals {
            for r in r1..=r2 {
                let next = rows.get(&r).copied().unwrap_or(0).saturating_add(1).min(7);
                rows.insert(r, next);
            }
        }
        if rows.len() > 100_000 {
            *ctx.status = "工作表分级行数上限为 10 万行，请缩小选区范围".into();
            return;
        }
        let mut after = before.clone();
        after.row_levels = rows.into_iter().collect();
        (si, before, after.canonical())
    };
    if host
        .commit_peer_eq_meta(
            si,
            "组合行",
            SheetMetaKind::Outline {
                before: Box::new(before),
                after: Box::new(after),
            },
        )
        .is_ok()
    {
        let (first, last) = (intervals[0].0, intervals.last().unwrap().1);
        *host.ctx_mut().status = if intervals.len() == 1 {
            format!("已组合第 {}~{} 行", first + 1, last + 1)
        } else {
            format!("已组合 {} 处共 {total} 行", intervals.len())
        };
    }
}

/// 取消组合：选区（含 Ctrl 不连续多选）降一级，级别归零就从表里删掉
pub(crate) fn ungroup_rows(host: &mut impl StructuralOpsHost) {
    if host.edit_blocked() {
        return;
    }
    let intervals = crate::ctx_menu_ops::selected_axis_intervals(&host.sel_rects(), false);
    if intervals.is_empty() {
        return;
    }
    let (si, before, after) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let Some(before) = ctx.wb.capture_outline_state(si) else {
            return;
        };
        let mut after = before.clone();
        if !after.row_levels.is_empty() {
            // `before.row_levels` 已去重排序且上限 <= 100_000，仅遍历现有分组集合 O(|row_levels| * log(K))
            // （空表 O(1)），避免 Ctrl+A / 整列选区循环 104 万次。
            after.row_levels.retain_mut(|(r, lv)| {
                let pos = intervals.partition_point(|&(_, hi)| hi < *r);
                if intervals.get(pos).is_some_and(|&(lo, hi)| *r >= lo && *r <= hi) {
                    if *lv <= 1 {
                        return false;
                    }
                    *lv -= 1;
                }
                true
            });
        }
        (si, before, after)
    };
    if host
        .commit_peer_eq_meta(
            si,
            "取消组合行",
            SheetMetaKind::Outline {
                before: Box::new(before),
                after: Box::new(after),
            },
        )
        .is_ok()
    {
        let (first, last) = (intervals[0].0, intervals.last().unwrap().1);
        *host.ctx_mut().status = if intervals.len() == 1 {
            format!("已取消组合第 {}~{} 行", first + 1, last + 1)
        } else {
            let total: u64 = intervals.iter().map(|&(a, b)| u64::from(b - a) + 1).sum();
            format!("已取消组合 {} 处共 {total} 行", intervals.len())
        };
    }
}

/// 隐藏/显示明细：选区落在哪个分级区域里，就收起/展开那个区域的明细行
pub(crate) fn toggle_detail(host: &mut impl StructuralOpsHost, hide: bool) {
    if host.edit_blocked() {
        return;
    }
    // 整列选区走列的分级
    if selection_is_columns(host) {
        if host.prot_denied(ProtOp::FormatColumns, "分级显示") {
            return;
        }
        let (_r1, c1, _r2, c2) = host.sel_rect();
        let groups: Vec<(u32, u32, u8)> = outline_groups(host)
            .cols
            .iter()
            .copied()
            .filter(|(a, b, _)| !(*b < c1 || *a > c2))
            .collect();
        let (si, changes, layout_clean) = {
            let ctx = host.ctx_mut();
            if groups.is_empty() {
                *ctx.status = "选区不在任何列分级区域里".into();
                return;
            }
            let si = *ctx.sheet_idx;
            let sh = ctx.wb.sheet(si);
            let mut seen = std::collections::BTreeSet::new();
            let mut out = Vec::new();
            for &(a, b, _lv) in &groups {
                for c in a..=b {
                    if seen.insert(c) && sh.hidden_cols.contains(&c) != hide {
                        out.push((c, hide));
                    }
                }
            }
            if hide
                && !out.is_empty()
                && sh.hidden_cols.len().saturating_add(out.len()) >= MAX_COLS as usize
            {
                *ctx.status = "工作表至少要保留一列可见".into();
                return;
            }
            if ctx.net.is_some() && out.len() > 100_000 {
                *ctx.status = "协作模式下单次最多更改 100,000 项，请分组收展".into();
                return;
            }
            (si, out, !sh.layout_dirty)
        };
        let was_shared_only = host.only_shared_cell_edits();
        let delegated = host.is_delegated_collab_client();
        let layout_ok_before = layout_clean || {
            let sh = host.ctx_mut().wb.sheet(si).clone();
            host.sheet_layout_is_synced(&sh)
        };
        let (sel, net_synced) = {
            let ctx = host.ctx_mut();
            if changes.is_empty() {
                *ctx.status = if hide {
                    "已隐藏列的明细".to_string()
                } else {
                    "已显示列的明细".to_string()
                };
                return;
            }
            {
                let mut next_hidden = ctx.wb.sheet(si).hidden_cols.clone();
                for &(c, after) in &changes {
                    if after {
                        next_hidden.insert(c);
                    } else {
                        next_hidden.remove(&c);
                    }
                }
                ctx.wb.apply_hidden_cols(si, next_hidden);
            }
            let net_synced = ctx.net.map(|net| {
                ctx.collab.send_ordered_sheet_meta(
                    ctx.doc_uid,
                    net,
                    si,
                    SheetMetaKind::HiddenCols(changes.clone()),
                )
            });
            (*ctx.sel, net_synced)
        };
        if let Some(synced) = net_synced {
            host.mark_sheet_layout_synced(si, synced && layout_ok_before);
        }
        let diffs: Vec<(u32, bool, bool)> = changes
            .into_iter()
            .map(|(c, after)| (c, !after, after))
            .collect();
        host.commit_meta_tx(
            if hide { "隐藏列明细" } else { "显示列明细" },
            (si, sel.0, sel.1),
            MetaEdit {
                sheet: si,
                hidden_cols: diffs,
                ..Default::default()
            },
            RecalcScope::None,
            false,
            Vec::new(),
        );
        let ctx = host.ctx_mut();
        if was_shared_only && delegated && net_synced == Some(true) {
            ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
        }
        *ctx.status = if hide {
            "已隐藏列的明细".to_string()
        } else {
            "已显示列的明细".to_string()
        };
        return;
    }
    if host.prot_denied(ProtOp::FormatRows, "分级显示") {
        return;
    }
    let (r1, _c1, r2, _c2) = host.sel_rect();
    let groups: Vec<(u32, u32, u8)> = outline_groups(host)
        .rows
        .iter()
        .copied()
        .filter(|(a, b, _)| !(*b < r1 || *a > r2))
        .collect();
    let (si, changes, layout_clean) = {
        let ctx = host.ctx_mut();
        if groups.is_empty() {
            *ctx.status = "选区不在任何分级区域里".into();
            return;
        }
        let si = *ctx.sheet_idx;
        let sh = ctx.wb.sheet(si);
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for &(a, b, _lv) in &groups {
            for r in a..=b {
                if seen.insert(r) && sh.hidden_rows_user.contains(&r) != hide {
                    out.push((r, hide));
                }
            }
        }
        if ctx.net.is_some() && out.len() > 100_000 {
            *ctx.status = "协作模式下单次最多更改 100,000 项，请分组收展".into();
            return;
        }
        (si, out, !sh.layout_dirty)
    };
    let was_shared_only = host.only_shared_cell_edits();
    let delegated = host.is_delegated_collab_client();
    let layout_ok_before = layout_clean || {
        let sh = host.ctx_mut().wb.sheet(si).clone();
        host.sheet_layout_is_synced(&sh)
    };
    let (sel, net_synced) = {
        let ctx = host.ctx_mut();
        if changes.is_empty() {
            *ctx.status = if hide {
                "已隐藏明细".to_string()
            } else {
                "已显示明细".to_string()
            };
            return;
        }
        if hide && ctx.wb.sheet(si).hidden_rows_user.len() + changes.len() >= MAX_ROWS as usize {
            *ctx.status = "工作表须保留可见的行与列".into();
            return;
        }
        {
            let mut next_hidden = ctx.wb.sheet(si).hidden_rows_user.clone();
            for &(r, after) in &changes {
                if after {
                    next_hidden.insert(r);
                } else {
                    next_hidden.remove(&r);
                }
            }
            ctx.wb.apply_hidden_rows_user(si, next_hidden);
        }
        let net_synced = ctx.net.map(|net| {
            ctx.collab.send_ordered_sheet_meta(
                ctx.doc_uid,
                net,
                si,
                SheetMetaKind::HiddenRows(changes.clone()),
            )
        });
        (*ctx.sel, net_synced)
    };
    if let Some(synced) = net_synced {
        host.mark_sheet_layout_synced(si, synced && layout_ok_before);
    }
    let diffs: Vec<(u32, bool, bool)> = changes
        .into_iter()
        .map(|(r, after)| (r, !after, after))
        .collect();
    let recalc = host.visibility_scope_for_sheet(si);
    host.commit_meta_tx(
        if hide { "隐藏明细" } else { "显示明细" },
        (si, sel.0, sel.1),
        MetaEdit {
            sheet: si,
            hidden_rows_user: diffs,
            ..Default::default()
        },
        recalc,
        false,
        Vec::new(),
    );
    let ctx = host.ctx_mut();
    if was_shared_only && delegated && net_synced == Some(true) {
        ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
    }
    *ctx.status = if hide {
        "已隐藏明细".to_string()
    } else {
        "已显示明细".to_string()
    };
}

// ============================================================================
// 8. Sheet Tab Structural Commands
// ============================================================================

pub(crate) fn sheet_structure_unavailable_reason(
    wb: &Workbook,
    room_lost: bool,
    sheet_tab_tx_supported: bool,
    open_rx_active: bool,
) -> Option<&'static str> {
    if wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
        Some("工作簿结构已受保护，无法增删、改名、移动或隐藏工作表")
    } else if room_lost {
        Some("协作连接中断，重连后再调整工作表")
    } else if !sheet_tab_tx_supported {
        Some("协作宿主或房间成员版本较旧，请升级后再增删、改名或移动工作表")
    } else if open_rx_active {
        Some("正在加载或重算，完成后再调整工作表")
    } else {
        None
    }
}

pub(crate) fn pivot_new_sheet_unavailable_reason(
    wb: &Workbook,
    open_rx_active: bool,
) -> Option<&'static str> {
    if wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
        Some("工作簿结构已受保护，无法新建透视报表工作表")
    } else if open_rx_active {
        Some("正在加载或重算，完成后再新建工作表")
    } else {
        None
    }
}

pub(crate) fn sheet_visibility_unavailable_reason(
    wb: &Workbook,
    room_lost: bool,
    sheet_tab_tx_supported: bool,
    open_rx_active: bool,
) -> Option<&'static str> {
    if wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
        Some("工作簿结构已受保护，无法隐藏或取消隐藏工作表")
    } else if room_lost {
        Some("协作连接中断，重连后再调整工作表可见性")
    } else if !sheet_tab_tx_supported {
        Some("协作宿主或房间成员版本较旧，请升级后再隐藏或取消隐藏工作表")
    } else if open_rx_active {
        Some("正在加载或重算，完成后再调整工作表")
    } else {
        None
    }
}

pub(crate) fn can_change_sheet_visibility(host: &mut impl StructuralOpsHost) -> bool {
    {
        let ctx = host.ctx_mut();
        let supported = ctx.net.is_none_or(|n| n.supports_sheet_tab_tx());
        if let Some(reason) = sheet_visibility_unavailable_reason(
            ctx.wb,
            ctx.collab.room_lost,
            supported,
            ctx.tasks.open_rx.is_some(),
        ) {
            *ctx.status = reason.into();
            return false;
        }
    }
    host.finish_pending_edit()
}

pub(crate) fn can_change_sheets(host: &mut impl StructuralOpsHost) -> bool {
    {
        let ctx = host.ctx_mut();
        let supported = ctx.net.is_none_or(|n| n.supports_sheet_tab_tx());
        if let Some(reason) = sheet_structure_unavailable_reason(
            ctx.wb,
            ctx.collab.room_lost,
            supported,
            ctx.tasks.open_rx.is_some(),
        ) {
            *ctx.status = reason.into();
            return false;
        }
    }
    host.finish_pending_edit()
}

pub(crate) fn finish_sheet_change(host: &mut impl StructuralOpsHost) {
    {
        let ctx = host.ctx_mut();
        // Operations without an inverse can invalidate indices and old formula qualifiers.
        ctx.selected_sheets.clear();
        *ctx.undo = UndoStack::new();
    }
    refresh_after_sheet_change(host);
}

pub(crate) fn refresh_after_sheet_change(host: &mut impl StructuralOpsHost) {
    {
        let ctx = host.ctx_mut();
        ctx.wb.dirty = true;
        *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
        ctx.tasks.last_edit = Some(Instant::now());
    }
    host.clear_internal_clip();
    host.recalc_all_and_deps_adaptive();
    let ctx = host.ctx_mut();
    *ctx.cf_stats_gen = u64::MAX;
    *ctx.invalid_gen = u64::MAX;
}

pub(crate) fn set_sheet_name(host: &mut impl StructuralOpsHost, idx: usize, name: &str) -> bool {
    if !can_change_sheets(host) {
        return false;
    }
    let trimmed = name.trim();
    let (focus, was_collab) = {
        let ctx = host.ctx_mut();
        if ctx.wb.sheets.get(idx).is_some_and(|sheet| sheet.name == trimmed) {
            return true;
        }
        ((*ctx.sheet_idx, ctx.sel.0, ctx.sel.1), ctx.net.is_some())
    };
    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Rename {
        index: idx,
        name: name.to_string(),
    });
    match host.execute_local_tx(intent, None, focus) {
        Ok(_) => {
            if !was_collab {
                *host.ctx_mut().status = format!("已重命名为 {trimmed}");
            }
            true
        }
        Err(TxError::NoOp) => true,
        Err(TxError::CollabRejected) => false,
        Err(_) => {
            *host.ctx_mut().status = "工作表名称无效或已存在".into();
            false
        }
    }
}

fn next_default_sheet_name(wb: &Workbook) -> String {
    let n = wb.sheets.len() + 1;
    let mut name = format!("Sheet{n}");
    let mut k = n;
    while wb.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
        k += 1;
        name = format!("Sheet{k}");
    }
    name
}

pub(crate) fn add_sheet(host: &mut impl StructuralOpsHost) {
    if !can_change_sheets(host) {
        return;
    }
    let (prev_focus, name, was_collab) = {
        let ctx = host.ctx_mut();
        let prev_focus = (*ctx.sheet_idx, ctx.sel.0, ctx.sel.1);
        let name = next_default_sheet_name(ctx.wb);
        (prev_focus, name, ctx.net.is_some())
    };
    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Append {
        sheet: Box::new(Sheet::new_blank(&name)),
    });
    match host.execute_local_tx(intent, None, prev_focus) {
        Ok(_) => {
            if !was_collab {
                *host.ctx_mut().status = format!("已新建 {name}");
            }
        }
        Err(TxError::CollabRejected) => {}
        Err(_) => {
            *host.ctx_mut().status = "无法创建工作表：名称无效或已存在".into();
        }
    }
}

/// 在指定工作表之后插入空白工作表（插入到 `after_idx + 1`，支持撤销/重做与局域网协作）。
pub(crate) fn insert_sheet_after(host: &mut impl StructuralOpsHost, after_idx: usize) {
    if after_idx >= host.ctx_mut().wb.sheets.len() || !can_change_sheets(host) {
        return;
    }
    let (prev_focus, name, insert_at, was_collab) = {
        let ctx = host.ctx_mut();
        if after_idx >= ctx.wb.sheets.len() {
            return;
        }
        let prev_focus = (*ctx.sheet_idx, ctx.sel.0, ctx.sel.1);
        let name = next_default_sheet_name(ctx.wb);
        (prev_focus, name, after_idx + 1, ctx.net.is_some())
    };
    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Insert {
        index: insert_at,
        sheet: Box::new(Sheet::new_blank(&name)),
    });
    match host.execute_local_tx(intent, Some("插入工作表".into()), prev_focus) {
        Ok(_) => {
            if !was_collab {
                *host.ctx_mut().status = format!("已插入 {name}");
            }
        }
        Err(TxError::CollabRejected) => {}
        Err(_) => {
            *host.ctx_mut().status = "无法创建工作表：名称无效或已存在".into();
        }
    }
}

/// 统计待删除工作表的非空内容（单元格、图表、透视表、批注、图片、文本框）。
pub(crate) fn inspect_sheet_for_delete(
    wb: &Workbook,
    wb_epoch: u64,
    idx: usize,
) -> Option<crate::app_state::DeleteSheetConfirm> {
    let sh = wb.sheets.get(idx)?;
    let has_cells = !sh.is_empty() && sh.iter().any(|(_, cell)| !cell.is_blank());
    let chart_count = sh.charts.len();
    let pivot_count = wb
        .pivots
        .iter()
        .filter(|p| p.target_sheet == idx)
        .count()
        + wb.external_pivots
            .iter()
            .filter(|ep| ep.sheet_id == sh.identity)
            .count();
    let mut comment_keys: std::collections::HashSet<sheetcore::model::CellRef> =
        sh.notes.keys().copied().collect();
    comment_keys.extend(sh.threads.keys().copied());
    let comment_count = comment_keys.len();
    let image_count = sh.pictures.len();
    let textbox_count = sh.textboxes.len();
    Some(crate::app_state::DeleteSheetConfirm {
        wb_epoch,
        sheet_idx: idx,
        sheet_identity: sh.identity,
        sheet_name: sh.name.clone(),
        has_cells,
        chart_count,
        pivot_count,
        comment_count,
        image_count,
        textbox_count,
    })
}

pub(crate) fn delete_sheet(host: &mut impl StructuralOpsHost, idx: usize) {
    if idx >= host.ctx_mut().wb.sheets.len() || !can_change_sheets(host) {
        return;
    }
    let confirm = {
        let ctx = host.ctx_mut();
        if ctx.wb.sheets.len() <= 1 {
            *ctx.status = "至少保留一张工作表".into();
            return;
        }
        inspect_sheet_for_delete(ctx.wb, ctx.wb_epoch, idx)
    };
    if let Some(info) = confirm
        && info.is_non_empty()
    {
        let name = info.sheet_name.clone();
        *host.ctx_mut().delete_sheet_confirm = Some(info);
        host.set_status_level(
            crate::app_state::StatusLevel::Warn,
            format!("工作表「{name}」包含内容，请在弹窗中确认删除"),
        );
        return;
    }
    delete_sheet_immediate(host, idx);
}

/// 跳过二次确认直接执行工作表删除（空白表、弹窗确认后、以及跨工作簿移出工作表共用）。
pub(crate) fn delete_sheet_immediate(host: &mut impl StructuralOpsHost, idx: usize) {
    if idx >= host.ctx_mut().wb.sheets.len() || !can_change_sheets(host) {
        return;
    }
    let (name, prev_focus, was_collab) = {
        let ctx = host.ctx_mut();
        if ctx.wb.sheets.len() <= 1 {
            *ctx.status = "至少保留一张工作表".into();
            return;
        }
        let has_other_visible = ctx
            .wb
            .sheets
            .iter()
            .enumerate()
            .any(|(k, s)| k != idx && !s.is_hidden());
        if !has_other_visible {
            *ctx.status = "至少要留一张可见的工作表".into();
            return;
        }
        (
            ctx.wb.sheets[idx].name.clone(),
            (*ctx.sheet_idx, ctx.sel.0, ctx.sel.1),
            ctx.net.is_some(),
        )
    };
    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Delete { index: idx });
    if host.execute_local_tx(intent, None, prev_focus).is_err() {
        return;
    }
    if !was_collab {
        *host.ctx_mut().status = format!("已删除 {name}（可 Ctrl+Z 撤销）");
    }
}

/// 确认删除工作表确认框中的待删工作表（按 `sheet_identity` 与 `wb_epoch` 复核防误删）。
pub(crate) fn confirm_delete_sheet(host: &mut impl StructuralOpsHost) -> bool {
    let pending = host.ctx_mut().delete_sheet_confirm.take();
    let Some(info) = pending else {
        return false;
    };
    let target_idx = {
        let ctx = host.ctx_mut();
        if ctx.wb_epoch != info.wb_epoch {
            return false;
        }
        ctx.wb
            .sheets
            .iter()
            .position(|s| s.identity == info.sheet_identity)
    };
    let Some(actual_idx) = target_idx else {
        host.set_status_level(
            crate::app_state::StatusLevel::Warn,
            "目标工作表已不存在，已取消删除".into(),
        );
        return false;
    };
    let len_before = host.ctx_mut().wb.sheets.len();
    delete_sheet_immediate(host, actual_idx);
    host.ctx_mut().wb.sheets.len() < len_before
}

/// 取消工作表删除确认框。
pub(crate) fn cancel_delete_sheet(host: &mut impl StructuralOpsHost) {
    if host.ctx_mut().delete_sheet_confirm.take().is_some() {
        *host.ctx_mut().status = "已取消删除工作表".into();
    }
}

pub(crate) fn move_sheet(host: &mut impl StructuralOpsHost, idx: usize, delta: i32) {
    let (to, was_collab) = {
        let ctx = host.ctx_mut();
        let to = idx as i32 + delta;
        if to < 0 || to as usize >= ctx.wb.sheets.len() {
            return;
        }
        (to as usize, ctx.net.is_some())
    };
    if swap_sheet_positions(host, idx, to) && !was_collab {
        *host.ctx_mut().sheet_idx = to;
    }
}

pub(crate) fn swap_sheet_positions(
    host: &mut impl StructuralOpsHost,
    from: usize,
    to: usize,
) -> bool {
    let len = host.ctx_mut().wb.sheets.len();
    if from == to || from >= len || to >= len || !can_change_sheets(host) {
        return false;
    }
    let prev_focus = {
        let ctx = host.ctx_mut();
        (*ctx.sheet_idx, ctx.sel.0, ctx.sel.1)
    };
    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Move { from, to });
    host.execute_local_tx(intent, None, prev_focus).is_ok()
}

/// 复制工作表：插到原表后面，名字自动去重
pub(crate) fn duplicate_sheet(host: &mut impl StructuralOpsHost, i: usize) {
    if i >= host.ctx_mut().wb.sheets.len() || !can_change_sheets(host) {
        return;
    }
    let (prev_focus, name, was_collab) = {
        let ctx = host.ctx_mut();
        let prev_focus = (*ctx.sheet_idx, ctx.sel.0, ctx.sel.1);
        let base = ctx.wb.sheets[i].name.clone();
        let copy_name = |n| {
            let suffix = format!(" ({n})");
            let prefix: String = base
                .chars()
                .take(31usize.saturating_sub(suffix.chars().count()))
                .collect();
            format!("{prefix}{suffix}")
        };
        let mut n = 2;
        let mut name = copy_name(n);
        while ctx.wb.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
            n += 1;
            name = copy_name(n);
        }
        (prev_focus, name, ctx.net.is_some())
    };
    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Duplicate {
        from: i,
        to: i + 1,
        name: name.clone(),
    });
    match host.execute_local_tx(intent, Some("复制工作表".into()), prev_focus) {
        Ok(_) => {
            if !was_collab {
                *host.ctx_mut().status = format!("已复制为「{name}」（可 Ctrl+Z 撤销）");
            }
        }
        Err(TxError::CollabRejected) => {}
        Err(_) => {
            *host.ctx_mut().status = "复制工作表失败：名称无效或已存在".into();
        }
    }
}

/// UI-16：把工作表移到指定插入位置（0..=len，len 为末尾），可 Ctrl+Z 撤销。
pub(crate) fn move_sheet_to(
    host: &mut impl StructuralOpsHost,
    from: usize,
    target: usize,
) -> bool {
    let len = host.ctx_mut().wb.sheets.len();
    if from >= len || target > len || from == target || from + 1 == target {
        return false;
    }
    if !can_change_sheets(host) {
        return false;
    }
    let (prev_focus, was_collab) = {
        let ctx = host.ctx_mut();
        ((*ctx.sheet_idx, ctx.sel.0, ctx.sel.1), ctx.net.is_some())
    };
    let mut dest = if target > from { target - 1 } else { target };
    dest = dest.min(len - 1);
    if dest == from {
        return false;
    }
    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Move { from, to: dest });
    if host.execute_local_tx(intent, None, prev_focus).is_err() {
        return false;
    }
    if !was_collab {
        let ctx = host.ctx_mut();
        *ctx.status = format!(
            "已移动「{}」到第 {} 位（可 Ctrl+Z 撤销）",
            ctx.wb.sheet(dest).name,
            dest + 1
        );
    }
    true
}

/// UI-16：复制工作表到指定插入位置（0..=len，len 为末尾），可 Ctrl+Z 撤销。
pub(crate) fn copy_sheet_to(
    host: &mut impl StructuralOpsHost,
    from: usize,
    target: usize,
) -> bool {
    let len = host.ctx_mut().wb.sheets.len();
    if from >= len {
        return false;
    }
    if !can_change_sheets(host) {
        return false;
    }
    let (prev_focus, name, at, was_collab) = {
        let ctx = host.ctx_mut();
        let prev_focus = (*ctx.sheet_idx, ctx.sel.0, ctx.sel.1);
        let base = ctx.wb.sheets[from].name.clone();
        let mut n = 2;
        let suffix = format!(" ({n})");
        let mut name = format!(
            "{}{suffix}",
            base.chars()
                .take(31usize.saturating_sub(suffix.chars().count()))
                .collect::<String>()
        );
        while ctx.wb.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
            n += 1;
            let suffix = format!(" ({n})");
            name = format!(
                "{}{suffix}",
                base.chars()
                    .take(31usize.saturating_sub(suffix.chars().count()))
                    .collect::<String>()
            );
        }
        let at = target.min(ctx.wb.sheets.len());
        (prev_focus, name, at, ctx.net.is_some())
    };
    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Duplicate {
        from,
        to: at,
        name: name.clone(),
    });
    match host.execute_local_tx(intent, Some("复制工作表".into()), prev_focus) {
        Ok(_) => {
            if !was_collab {
                *host.ctx_mut().status = format!("已复制为「{name}」（可 Ctrl+Z 撤销）");
            }
            true
        }
        Err(TxError::CollabRejected) => false,
        Err(_) => {
            *host.ctx_mut().status = "复制工作表失败：名称无效或已存在".into();
            false
        }
    }
}

/// 跨工作簿移动或复制工作表（目标可为另一个已打开标签或新建工作簿；完整重映射样式并克隆图表/表格）
pub(crate) fn transfer_sheet_to_workbook(
    host: &mut impl StructuralOpsHost,
    from: usize,
    target_doc: usize,
    copy: bool,
) -> bool {
    let sheet_len = host.ctx_mut().wb.sheets.len();
    if from >= sheet_len {
        return false;
    }
    if !copy {
        if sheet_len <= 1 {
            *host.ctx_mut().status =
                "无法移出最后一张工作表（至少保留一张，或勾选「建立副本」）".into();
            return false;
        }
        if !can_change_sheets(host) {
            return false;
        }
    }
    let (
        src_sheet,
        src_styles,
        src_doc_uid,
        src_wb_for_collab,
        src_img_ids,
        src_cell_images,
        src_has_pivots,
    ) = {
        let ctx = host.ctx_mut();
        let target_is_collab = target_doc != usize::MAX
            && target_doc < ctx.tabs.len()
            && target_doc != ctx.active_tab
            && matches!(&ctx.tabs[target_doc], TabSlot::Parked(doc) if doc.core.net.is_some());
        let src_has_pivots = ctx.wb.pivots.iter().any(|p| p.target_sheet == from)
            || ctx
                .wb
                .external_pivots
                .iter()
                .any(|p| p.sheet_id == ctx.wb.sheets[from].identity);
        if !target_is_collab && src_has_pivots {
            *ctx.status = "跨簿转移暂不能保留数据透视表的定义，原工作表已保留".into();
            return false;
        }
        if !ctx.wb.sheets[from].rich_vm.is_empty() {
            *ctx.status = "跨簿转移暂不能保留原生格内图片及富值，原工作表已保留".into();
            return false;
        }
        let (src_img_ids, computed_images) = sheetcore::cell_images::sheet_image_dependencies(ctx.wb,from);
        let src_cell_images: sheetcore::cell_images::Assets = src_img_ids
            .iter()
            .filter_map(|id| {
                ctx.wb
                    .cell_images
                    .get(id)
                    .cloned()
                    .map(|img| (id.clone(), img))
            })
            .collect();
        if src_img_ids.len() != src_cell_images.len() {
            *ctx.status = "无法取得来源中的格内图片，原工作表已保留".into();
            return false;
        }
        if computed_images && let Some(TabSlot::Parked(doc)) = ctx.tabs.get(target_doc)
            && (sheetcore::cell_images::conflicting_assets(&doc.core.wb.cell_images,&src_cell_images)
                || doc.state.collab.media.awaits_other_cell_image(&src_cell_images)
                // A listed picture whose content has not arrived yet cannot be compared.
                || src_cell_images.keys().any(|id| doc.core.wb.cell_image_catalog.contains(id)
                    && !doc.core.wb.cell_images.contains_key(id)))
        {
            *ctx.status = "计算取得的格内图片编号与目标冲突，原工作表已保留。请先在来源中更改编号".into();
            return false;
        }
        let mut cloned = ctx.wb.sheets[from].clone();
        let unsupported = cloned
            .charts
            .iter()
            .filter(|ch| matches!(ch.kind, sheetcore::charts::ChartKind::Unknown))
            .count();
        if !copy && unsupported > 0 {
            // Such charts cannot be rebuilt in another package; a move would delete them.
            *ctx.status = format!(
                "工作表含 {unsupported} 个暂不支持跨工作簿移动的图表，移动会丢失这些图表。请勾选「建立副本」"
            );
            return false;
        }
        if cloned
            .pictures
            .iter()
            .any(|p| p.data.is_none() && !p.part.is_empty())
            && let Some(mut zip_src) = ctx.wb.open_media_zip_source()
        {
            const HYDRATE_CAP: usize = 64 * 1024 * 1024;
            for pic in &mut cloned.pictures {
                if pic.data.is_none()
                    && !pic.part.is_empty()
                    && let Some(bytes) = zip_src.read_part(&pic.part, HYDRATE_CAP)
                {
                    pic.data = Some(std::sync::Arc::new(bytes));
                }
            }
        }
        if cloned.pictures.iter().any(|pic| pic.data.as_ref().is_none_or(|bytes| bytes.is_empty())) {
            *ctx.status = "无法从来源工作簿读取全部图片，未转移，原工作表已保留".into();
            return false;
        }
        (
            cloned,
            ctx.wb.styles.clone(),
            ctx.doc_uid,
            target_is_collab.then(|| ctx.wb.clone()),
            src_img_ids,
            src_cell_images,
            src_has_pivots,
        )
    };
    let orig_name = src_sheet.name.clone();
    let src_sheet_identity = src_sheet.identity;
    let build_remapped_sheet = |dst_wb: &mut Workbook| -> (Sheet, String) {
        let mut sh = src_sheet.clone();
        if !src_cell_images.is_empty() {
            let (img_remap, _) = sheetcore::cell_images::import_cell_images_into_workbook(
                dst_wb,
                &src_cell_images,
                &src_img_ids,
            );
            if !img_remap.is_empty() {
                sheetcore::cell_images::rewrite_sheet_image_ids(&mut sh, &img_remap);
            }
        }
        let mut style_map: HashMap<u16, u16> = HashMap::new();
        let mut map_sid = |styles: &mut sheetcore::style::StyleTable, sid: u16| -> u16 {
            if sid == 0 {
                return 0;
            }
            *style_map
                .entry(sid)
                .or_insert_with(|| styles.copy_from(&src_styles, sid))
        };
        sh.styles.remap_ids(|sid| map_sid(&mut dst_wb.styles, sid));
        sh.row_styles = sheetcore::AxisStyles::from_spans(
            sh.row_styles.spans().iter().filter_map(|s| {
                let sid = map_sid(&mut dst_wb.styles, s.style_id);
                (sid != 0).then_some(sheetcore::StyleSpan::new(s.start, s.end, sid))
            }),
        );
        sh.col_styles = sheetcore::AxisStyles::from_spans(
            sh.col_styles.spans().iter().filter_map(|s| {
                let sid = map_sid(&mut dst_wb.styles, s.style_id);
                (sid != 0).then_some(sheetcore::StyleSpan::new(s.start, s.end, sid))
            }),
        );
        let mut name = orig_name.clone();
        let mut n = 2usize;
        while dst_wb.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
            let suffix = format!(" ({n})");
            name = format!(
                "{}{suffix}",
                orig_name
                    .chars()
                    .take(31usize.saturating_sub(suffix.chars().count()))
                    .collect::<String>()
            );
            n += 1;
        }
        sh.name = name.clone();
        sh.hidden = false;
        sh.very_hidden = false;
        (sh, name)
    };

    if target_doc == usize::MAX {
        // 移入新工作簿
        let mut new_wb = Workbook::new_blank();
        new_wb.sheets.clear();
        let (mut sh, placed) = build_remapped_sheet(&mut new_wb);
        // Source workbook `xl/metadata.xml` vm indices cannot alias into a brand-new workbook.
        sh.rich_vm.clear();
        host.prepare_cloned_sheet_objects(&new_wb, &mut sh, &orig_name);
        let idx = new_wb.sheets.len();
        sheetcore::sheet_ops::insert_sheet(&mut new_wb, idx, sh);
        new_wb.dirty = true;
        if !copy {
            delete_sheet_immediate(host, from);
        }
        host.open_transferred_workbook_in_new_tab(new_wb);
        *host.ctx_mut().status = format!(
            "已将「{placed}」{}到新工作簿",
            if copy { "复制" } else { "移动" }
        );
        return true;
    }

    let lock_now_ms = host.lock_now();
    let collab_transfer = {
        let ctx = host.ctx_mut();
        if target_doc >= ctx.tabs.len() || target_doc == ctx.active_tab {
            return false;
        }
        match &ctx.tabs[target_doc] {
            TabSlot::Parked(doc) if doc.core.net.is_some() => {
                if doc.core.wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                    *ctx.status = format!("目标工作簿「{}」结构已受保护，无法写入工作表", doc.title);
                    return false;
                }
                let net = doc.core.net.as_ref().unwrap();
                if doc.state.collab.room_lost
                    || !net.is_live()
                    || (!net.hosting && !doc.state.collab.joined_doc)
                    || doc.state.collab.in_snapshot
                {
                    *ctx.status = format!(
                        "目标工作簿「{}」协作连接尚未就绪或已断开，请稍后重试",
                        doc.title
                    );
                    return false;
                }
                if doc.state.calc.deps_pending || net.pending_structure() {
                    *ctx.status = format!(
                        "目标工作簿「{}」正在处理其他协作结构操作，请稍后重试",
                        doc.title
                    );
                    return false;
                }
                if doc.state.collab.pending_transfer_move.is_some() {
                    *ctx.status = format!(
                        "目标工作簿「{}」已有待确认的工作表转入操作，请稍候",
                        doc.title
                    );
                    return false;
                }
                if !net.supports_sheet_tab_tx() {
                    *ctx.status = format!(
                        "目标工作簿「{}」的协作房间存在旧版本客户端，请所有成员升级后再移入工作表",
                        doc.title
                    );
                    return false;
                }
                if !copy && let Some(src_net) = ctx.net {
                    if ctx.collab.room_lost
                        || !src_net.is_live()
                        || (!src_net.hosting && !ctx.collab.joined_doc)
                        || ctx.collab.in_snapshot
                        || src_net.pending_structure()
                    {
                        *ctx.status = "当前工作簿协作连接尚未就绪或有待确认结构操作，无法移出工作表".into();
                        return false;
                    }
                    if !src_net.supports_sheet_tab_tx() {
                        *ctx.status = "当前协作房间存在旧版本客户端，无法移出工作表".into();
                        return false;
                    }
                    let my_site = src_net.site;
                    let now = ctx
                        .collab
                        .locks
                        .conflicts_sheet(from, my_site, lock_now_ms)
                        .map(|((r, c), h)| (h.name.clone(), r, c));
                    if let Some((holder, r, c)) = now {
                        *ctx.status = format!(
                            "{holder} 正在编辑「{orig_name}」的 {}，请待其完成后再移出",
                            cell_name(r, c)
                        );
                        return false;
                    }
                }
                let mut placed = orig_name.clone();
                let mut n = 2usize;
                while doc
                    .core
                    .wb
                    .sheets
                    .iter()
                    .any(|s| s.name.eq_ignore_ascii_case(&placed))
                {
                    let suffix = format!(" ({n})");
                    placed = format!(
                        "{}{suffix}",
                        orig_name
                            .chars()
                            .take(31usize.saturating_sub(suffix.chars().count()))
                            .collect::<String>()
                    );
                    n += 1;
                }
                Some((
                    placed,
                    doc.title.clone(),
                    doc.core.wb.clone(),
                    doc.core.wb.sheets.len(),
                ))
            }
            _ => None,
        }
    };
    if let Some((placed, dst_title, dst_snapshot, insert_idx)) = collab_transfer {
        let Some(src_wb) = src_wb_for_collab else {
            return false;
        };
        let mut unmodeled = sheetcore::tx::PortableNewSheet::unmodeled_collab_objects(&src_sheet);
        if src_has_pivots {
            unmodeled.push("数据透视表");
        }
        if !unmodeled.is_empty() {
            *host.ctx_mut().status = format!(
                "无法将「{orig_name}」{}到协作工作簿「{dst_title}」：包含协作插入暂不支持的{}，原工作表已保留",
                if copy { "复制" } else { "移动" },
                unmodeled.join("、")
            );
            return false;
        }
        let mut sh = src_sheet;
        sh.name = placed.clone();
        sh.hidden = false;
        sh.very_hidden = false;
        sh.rich_vm.clear();
        host.prepare_cloned_sheet_objects(&dst_snapshot, &mut sh, &orig_name);
        let Some(patch) = sheetcore::tx::SheetTabPatch::prepare_insert_with_images(
            &dst_snapshot,
            &src_wb,
            &sh,
            insert_idx,
            src_img_ids,
        ) else {
            *host.ctx_mut().status = format!("无法为目标工作簿「{dst_title}」构造工作表写入事务");
            return false;
        };
        let pending = crate::doc_session::PendingCrossTabSheetMove {
            tx_id: 0,
            src_doc_uid,
            src_sheet_identity,
            src_doc_gen: *host.ctx_mut().doc_gen,
            src_cells: src_wb.sheet(from).cell_version().clone(),
            placed_name: placed.clone(),
            dst_title: dst_title.clone(),
            copy,
        };
        return match host.submit_parked_tab_sheet_transfer(target_doc, patch, pending) {
            Ok(()) => {
                *host.ctx_mut().status = format!(
                    "正在等待目标工作簿「{dst_title}」主持人确认{}「{placed}」…",
                    if copy { "复制" } else { "移动" }
                );
                true
            }
            Err(reason) => {
                *host.ctx_mut().status = format!("无法写入目标工作簿「{dst_title}」：{reason}");
                false
            }
        };
    }

    let prepared = {
        let ctx = host.ctx_mut();
        if target_doc >= ctx.tabs.len() || target_doc == ctx.active_tab {
            return false;
        }
        match &mut ctx.tabs[target_doc] {
            TabSlot::Parked(doc) => {
                if doc.core.wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                    *ctx.status = format!("目标工作簿「{}」结构已受保护，无法写入工作表", doc.title);
                    return false;
                }
                if doc.core.net.is_some() {
                    *ctx.status = format!(
                        "目标工作簿「{}」正在协作中，请先切换到该标签页或复制到新工作簿",
                        doc.title
                    );
                    return false;
                }
                let (sh, placed) = build_remapped_sheet(&mut doc.core.wb);
                let dst_snapshot = doc.core.wb.clone();
                Some((sh, placed, dst_snapshot))
            }
            TabSlot::Active => None,
        }
    };
    let Some((mut sh, placed, dst_snapshot)) = prepared else {
        return false;
    };
    sh.rich_vm.clear();
    host.prepare_cloned_sheet_objects(&dst_snapshot, &mut sh, &orig_name);
    let dst_title = {
        let ctx = host.ctx_mut();
        let TabSlot::Parked(doc) = &mut ctx.tabs[target_doc] else {
            return false;
        };
        let idx = doc.core.wb.sheets.len();
        sheetcore::sheet_ops::insert_sheet(&mut doc.core.wb, idx, sh);
        doc.core.wb.dirty = true;
        doc.state.calc.deps_built = false;
        doc.core.doc_gen = doc.core.doc_gen.wrapping_add(1);
        doc.title.clone()
    };
    if !copy {
        delete_sheet_immediate(host, from);
    }
    *host.ctx_mut().status = format!(
        "已将「{placed}」{}到「{dst_title}」",
        if copy { "复制" } else { "移动" }
    );
    true
}

/// 标签栏和列表共用的单选行为。公式编辑与向导拾取保留原位置以便跨表取引用。
pub(crate) fn activate_sheet_tab(host: &mut impl StructuralOpsHost, idx: usize) -> bool {
    let (wiz_pick_active, editing_starts_with_eq, cur_sheet_idx) = {
        let ctx = host.ctx_mut();
        if ctx.wb.sheets.get(idx).is_none_or(|sheet| sheet.hidden) {
            return false;
        }
        (ctx.wiz_pick_active, ctx.editing_starts_with_eq, *ctx.sheet_idx)
    };
    if wiz_pick_active {
        if idx != cur_sheet_idx {
            remember_sheet_view(host);
            load_sheet_view(host, idx);
        }
        return true;
    }
    if editing_starts_with_eq {
        return host.switch_sheet_for_ref(idx);
    }
    if !host.finish_pending_edit() || !switch_sheet_view(host, idx) {
        return false;
    }
    leave_other_sheet_group(host);
    true
}

/// A sheet group only lasts while its own sheets are shown. However the user gets to another
/// sheet, the next input belongs to that sheet alone.
fn leave_other_sheet_group(host: &mut impl StructuralOpsHost) {
    let ctx = host.ctx_mut();
    if !ctx.selected_sheets.contains(&*ctx.sheet_idx) {
        ctx.selected_sheets.clear();
    }
}

/// UI-16：工作表列表的搜索过滤（隐藏表不参与）。
pub(crate) fn sheet_list_matches(wb: &Workbook, query: &str) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    wb.sheets
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden)
        .filter(|(_, s)| q.is_empty() || s.name.to_lowercase().contains(&q))
        .map(|(i, _)| i)
        .collect()
}

/// 隐藏当前工作表（至少留一张可见）
pub(crate) fn hide_current_sheet(host: &mut impl StructuralOpsHost) {
    if !can_change_sheet_visibility(host) {
        return;
    }
    let (i, name, prev_focus, was_collab) = {
        let ctx = host.ctx_mut();
        let visible = ctx.wb.sheets.iter().filter(|s| !s.is_hidden()).count();
        if visible <= 1 {
            *ctx.status = "至少要留一张可见的工作表".into();
            return;
        }
        let i = *ctx.sheet_idx;
        let name = ctx.wb.sheet(i).name.clone();
        (i, name, (i, ctx.sel.0, ctx.sel.1), ctx.net.is_some())
    };
    remember_sheet_view(host);
    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Visibility {
        index: i,
        visibility: sheetcore::model::SheetVisibility::Hidden,
    });
    match host.execute_local_tx(intent, Some("隐藏工作表".into()), prev_focus) {
        Ok(_) => {
            if !was_collab {
                *host.ctx_mut().status = format!("已隐藏「{name}」；视图 → 取消隐藏 可以恢复");
            }
        }
        Err(TxError::CollabRejected) | Err(TxError::NoOp) => {}
        Err(err) => {
            *host.ctx_mut().status = err.message().into();
        }
    }
}

/// 取消隐藏指定工作表（通过统一工作表事务提交，单机与协作共用）。
pub(crate) fn unhide_sheet(host: &mut impl StructuralOpsHost, idx: usize) -> bool {
    if !can_change_sheet_visibility(host) {
        return false;
    }
    let (name, prev_focus, was_collab) = {
        let ctx = host.ctx_mut();
        let Some(sh) = ctx.wb.sheets.get(idx) else {
            return false;
        };
        if !sh.is_hidden() {
            return true;
        }
        (
            sh.name.clone(),
            (*ctx.sheet_idx, ctx.sel.0, ctx.sel.1),
            ctx.net.is_some(),
        )
    };
    let intent = TxIntent::from_sheet_tab(SheetTabIntent::Visibility {
        index: idx,
        visibility: sheetcore::model::SheetVisibility::Visible,
    });
    match host.execute_local_tx(intent, Some("取消隐藏工作表".into()), prev_focus) {
        Ok(_) => {
            if !was_collab {
                let en = crate::i18n::is_en();
                *host.ctx_mut().status = if en {
                    format!("Unhid sheet \"{name}\"")
                } else {
                    format!("已取消隐藏「{name}」")
                };
            }
            true
        }
        Err(TxError::NoOp) => true,
        Err(TxError::CollabRejected) => false,
        Err(err) => {
            *host.ctx_mut().status = err.message().into();
            false
        }
    }
}

// ============================================================================
// 9. Table Structure Commands
// ============================================================================

/// 把选区转成 Excel 表格对象（ListObject），首行当列名
pub(crate) fn make_table(host: &mut impl StructuralOpsHost) {
    if host.waiting_for_shared_snapshot() || host.prot_denied(ProtOp::FormatCells, "创建表格") {
        return;
    }
    let raw = host.sel_rect();
    let (r1, c1, r2, c2) = host
        .clamp_rect_to_used(raw)
        .unwrap_or((raw.0, raw.1, raw.2.min(raw.0 + 1), raw.3.min(raw.1 + 1)));
    let si = *host.ctx_mut().sheet_idx;
    if let Ok(true) = host.execute_table_intent(sheetcore::table_sync::TableIntent::MakeTable {
        sheet: si,
        range: (r1, c1, r2, c2),
        style_name: None,
        paint_cells: false,
    }) {
        let ctx = host.ctx_mut();
        let name = ctx
            .wb
            .sheet(si)
            .tables
            .last()
            .map(|t| t.name.clone())
            .unwrap_or_default();
        *ctx.status = format!(
            "已创建表格 {}（{}）",
            name,
            sheetcore::table::a1((r1, c1, r2, c2))
        );
    }
}

/// 当前选区所在的表格（用于上下文“表设计”页签）
pub(crate) fn table_at_sel(wb: &Workbook, sheet_idx: usize, sel: (u32, u32)) -> Option<Table> {
    table_at_anchor(wb.sheet(sheet_idx), sel).cloned()
}

/// The active cell, not the normalized upper-left corner, picks an existing table.
pub(crate) fn table_at_anchor(sh: &sheetcore::Sheet, (r, c): (u32, u32)) -> Option<&Table> {
    sh.tables
        .iter()
        .find(|t| r >= t.range.0 && r <= t.range.2 && c >= t.range.1 && c <= t.range.3)
}

/// 表格汇总行：加一行 SUBTOTAL(109,…)，再点一次去掉
pub(crate) fn toggle_totals_row(host: &mut impl StructuralOpsHost, table_name: &str) {
    if host.waiting_for_shared_snapshot() {
        return;
    }
    let (si, had_totals) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let Some(t) = ctx
            .wb
            .sheet(si)
            .tables
            .iter()
            .find(|t| t.name == table_name)
        else {
            return;
        };
        (si, t.totals_row)
    };
    if let Ok(true) =
        host.execute_table_intent(sheetcore::table_sync::TableIntent::ToggleTotalsRow {
            sheet: si,
            table_name: table_name.to_string(),
        })
    {
        *host.ctx_mut().status = if had_totals {
            "已去掉汇总行".into()
        } else {
            "已加汇总行（SUBTOTAL 109，忽略筛选掉的行）".into()
        };
    }
}

/// 切换表格汇总行当前列的 SUBTOTAL 聚合函数（sum / average / count / countNums / max / min / stdDev / var / none）
pub(crate) fn set_table_totals_fn(host: &mut impl StructuralOpsHost, fn_name: &str) {
    if host.waiting_for_shared_snapshot() {
        return;
    }
    let (si, sel, t) = {
        let ctx = host.ctx_mut();
        let Some(t) = table_at_sel(ctx.wb, *ctx.sheet_idx, *ctx.sel) else {
            *ctx.status = "请先将光标放在表格内".into();
            return;
        };
        (*ctx.sheet_idx, *ctx.sel, t)
    };
    let col = sel.1.clamp(t.range.1, t.range.3);
    if !sheetcore::table::TOTALS_FN_OPTIONS
        .iter()
        .any(|(id, _)| *id == fn_name)
    {
        return;
    }
    if let Ok(true) = host.execute_table_intent(sheetcore::table_sync::TableIntent::SetTotalsFn {
        sheet: si,
        table_name: t.name,
        col,
        fn_name: fn_name.to_string(),
    }) {
        let lbl = sheetcore::table::TOTALS_FN_OPTIONS
            .iter()
            .find(|(k, _)| *k == fn_name)
            .map(|(_, l)| *l)
            .unwrap_or(fn_name);
        *host.ctx_mut().status = format!("{} 列汇总行已切换为「{lbl}」", col_label(col));
    }
}

/// 表设计页的“填充计算列”：把当前选区所在列已有的计算列公式
/// 填到该表其余数据行。是明确的生产入口，不是只有测试调用。
pub(crate) fn fill_table_calculated_column(host: &mut impl StructuralOpsHost) {
    host.commit_edit();
    let (si, sel, t) = {
        let ctx = host.ctx_mut();
        let Some(t) = table_at_sel(ctx.wb, *ctx.sheet_idx, *ctx.sel) else {
            *ctx.status = "先把光标放在表格里".into();
            return;
        };
        (*ctx.sheet_idx, *ctx.sel, t)
    };
    let Some(ci) = sel.1.checked_sub(t.range.1).map(|c| c as usize) else {
        *host.ctx_mut().status = "当前列不在表格中".into();
        return;
    };
    let Some(col_name) = t.columns.get(ci).cloned() else {
        *host.ctx_mut().status = "当前列不在表格中".into();
        return;
    };
    let data_start = if t.header_row { t.range.0 + 1 } else { t.range.0 };
    let data_end = if t.totals_row {
        t.range.2.saturating_sub(1)
    } else {
        t.range.2
    };
    if data_start > data_end {
        *host.ctx_mut().status = "表格没有数据行".into();
        return;
    }
    let keys: Vec<(u32, u32)> = (data_start..=data_end)
        .map(|r| (r, t.range.1 + ci as u32))
        .collect();
    if !host.write_preflight(&keys, "填充计算列") {
        return;
    }
    let txn = host.txn_begin(&keys);
    let n = {
        let ctx = host.ctx_mut();
        sheetcore::table::fill_calculated_column(
            ctx.wb.sheet_mut(*ctx.sheet_idx),
            &t.name,
            &col_name,
        )
    };
    if n == 0 {
        host.txn_end("填充计算列", txn);
        *host.ctx_mut().status = format!("列 {col_name} 没有可复制的公式");
        return;
    }
    let _delegated_scope = crate::collab_session::scoped_delegated_post_commit_sync();
    host.txn_end("填充计算列", txn);
    {
        let ctx = host.ctx_mut();
        *ctx.status = format!("已填充 {n} 个计算列单元格");
    }
    let keys: Vec<(usize, u32, u32)> = keys.into_iter().map(|(r, c)| (si, r, c)).collect();
    host.recalc_and_broadcast(&keys);
}

// ============================================================================
// 10. Sort & AutoFilter Structure Commands
// ============================================================================

pub(crate) fn sort_expand_candidate(
    wb: &Workbook,
    sheet_idx: usize,
    current_rect: (u32, u32, u32, u32),
    seed_cell: (u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    let sheet = wb.sheet(sheet_idx);
    let (r1, c1, r2, c2) = current_rect;
    let is_nonempty = |rr: u32, cc: u32| {
        sheet.get_view(rr, cc).is_some_and(|v| {
            v.formula().is_some()
                || match v.value().as_ref() {
                    Value::Empty => false,
                    Value::Text(s) => !s.trim().is_empty(),
                    _ => true,
                }
        })
    };
    let seed = if is_nonempty(seed_cell.0, seed_cell.1) {
        seed_cell
    } else {
        let seed_r =
            sheetcore::sort_filter::first_nonempty_row_in_cols(sheet, r1, r2, c1, c2).unwrap_or(r1);
        (seed_r, c1)
    };
    let reg = sheetcore::sort_filter::current_region(sheet, seed.0, seed.1);
    let expanded = (
        reg.0.min(r1),
        reg.1.min(c1),
        reg.2.max(r2),
        reg.3.max(c2),
    );
    (expanded.1 < c1 || expanded.3 > c2).then_some(expanded)
}

pub(crate) fn sort_warn_candidates(
    wb: &Workbook,
    sheet_idx: usize,
    sel: (u32, u32),
    raw: (u32, u32, u32, u32),
) -> Option<((u32, u32, u32, u32), (u32, u32, u32, u32))> {
    let sheet = wb.sheet(sheet_idx);
    let single_merged = sheet
        .merges
        .iter()
        .any(|&(mr1, mc1, mr2, mc2)| mr1 == raw.0 && mc1 == raw.1 && mr2 == raw.2 && mc2 == raw.3);
    if (raw.0 == raw.2 && raw.1 == raw.3) || single_merged {
        return None;
    }
    let current_rect = sheetcore::data_tools::record_move_bounds(sheet, raw)?;
    let expanded_rect = sort_expand_candidate(wb, sheet_idx, current_rect, sel)?;
    Some((current_rect, expanded_rect))
}

pub(crate) fn apply_sort_warn(host: &mut impl StructuralOpsHost, dlg: SortWarnDlg) {
    let target = if dlg.expand {
        dlg.expanded_rect
    } else {
        dlg.current_rect
    };
    if dlg.expand && !host.rect_sel_blocked((target.0, target.1), (target.2, target.3)) {
        let ctx = host.ctx_mut();
        *ctx.sel = (target.0, target.1);
        *ctx.sel_end = (target.2, target.3);
    }
    match dlg.action {
        SortWarnAction::Quick { col, asc } => {
            sort_region(host, target, col, asc);
        }
        SortWarnAction::Multi { orig_col } => {
            host.open_data_dlg_with_col(0, Some(orig_col));
        }
        SortWarnAction::FilterDrop {
            header_row,
            col,
            asc,
        } => {
            if dlg.expand {
                let data_top = {
                    let ctx = host.ctx_mut();
                    let sheet = ctx.wb.sheet(*ctx.sheet_idx);
                    let auto_top = target
                        .0
                        .saturating_add(sheetcore::sort_filter::sort_header_rows(sheet, target));
                    (header_row + 1).max(auto_top)
                };
                sort_region_data_only(host, (data_top, target.1, target.2, target.3), col, asc);
            } else {
                sort_region_data_only(
                    host,
                    (header_row + 1, target.1, target.2, target.3),
                    col,
                    asc,
                );
            }
        }
    }
}

pub(crate) fn check_sort_outside_pivots(
    host: &mut impl StructuralOpsHost,
    sheet: usize,
    rect: (u32, u32, u32, u32),
) -> bool {
    if host.rect_overlaps_any_pivot(sheet, rect) {
        *host.ctx_mut().status = "数据透视表请使用表内下拉筛选箭头或右键「透视排序」进行排序".into();
        return false;
    }
    true
}

/// UI 入口（功能区/右键菜单）：局部列周围有相邻数据时按 WPS 弹出「排序提醒」，否则直接排序。
pub(crate) fn request_sort(host: &mut impl StructuralOpsHost, col: u32, asc: bool) {
    if host.selected_table_sort_range().is_some() {
        do_sort(host, col, asc);
        return;
    }
    let raw = host.sel_rect();
    let cand = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        sort_warn_candidates(ctx.wb, si, *ctx.sel, raw).map(|(c, e)| (si, c, e))
    };
    if let Some((si, current_rect, expanded_rect)) = cand {
        if !check_sort_outside_pivots(host, si, current_rect) {
            return;
        }
        let ctx = host.ctx_mut();
        *ctx.sort_warn_dlg = Some(SortWarnDlg {
            owner: (ctx.doc_uid, ctx.wb.sheet(si).identity),
            current_rect,
            expanded_rect,
            action: SortWarnAction::Quick { col, asc },
            expand: true,
        });
        return;
    }
    do_sort(host, col, asc);
}

/// UI 入口（功能区/右键菜单「自定义排序…」）：局部列周围有相邻数据时先弹 WPS「排序提醒」。
pub(crate) fn request_multi_sort(host: &mut impl StructuralOpsHost) {
    let orig_col = host.ctx_mut().sel.1;
    if host.selected_table_sort_range().is_some() {
        host.open_data_dlg_with_col(0, Some(orig_col));
        return;
    }
    let raw = host.sel_rect();
    let cand = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        sort_warn_candidates(ctx.wb, si, *ctx.sel, raw).map(|(c, e)| (si, c, e))
    };
    if let Some((si, current_rect, expanded_rect)) = cand {
        if !check_sort_outside_pivots(host, si, current_rect) {
            return;
        }
        let ctx = host.ctx_mut();
        *ctx.sort_warn_dlg = Some(SortWarnDlg {
            owner: (ctx.doc_uid, ctx.wb.sheet(si).identity),
            current_rect,
            expanded_rect,
            action: SortWarnAction::Multi { orig_col },
            expand: true,
        });
        return;
    }
    host.open_data_dlg_with_col(0, Some(orig_col));
}

pub(crate) fn do_sort(host: &mut impl StructuralOpsHost, col: u32, asc: bool) {
    if let Some((top, left, bottom, right)) = host.selected_table_sort_range() {
        if (left..=right).contains(&col) {
            sort_region_data_only(host, (top + 1, left, bottom, right), col, asc);
        }
        return;
    }
    let raw = host.sel_rect();
    let region = {
        let ctx = host.ctx_mut();
        let (r, c) = *ctx.sel;
        let sheet = ctx.wb.sheet(*ctx.sheet_idx);
        let bounded = (*ctx.sel != *ctx.sel_end)
            .then(|| sheetcore::data_tools::record_move_bounds(sheet, raw))
            .flatten();
        let (seed_r, seed_c) = if sheet.get_view(r, c).is_some_and(|v| {
            v.formula().is_some()
                || match v.value().as_ref() {
                    Value::Empty => false,
                    Value::Text(s) => !s.trim().is_empty(),
                    _ => true,
                }
        }) {
            (r, c)
        } else if let Some((br1, bc1, br2, bc2)) = bounded {
            let sr = sheetcore::sort_filter::first_nonempty_row_in_cols(sheet, br1, br2, bc1, bc2)
                .unwrap_or(r);
            (sr, c.clamp(bc1, bc2))
        } else {
            (r, c)
        };
        let mut region = sheetcore::sort_filter::current_region(sheet, seed_r, seed_c);
        if let Some((r1, c1, r2, c2)) = bounded {
            region = (
                region.0.min(r1),
                region.1.min(c1),
                region.2.max(r2),
                region.3.max(c2),
            );
        }
        region
    };
    sort_region(host, region, col, asc);
}

pub(crate) fn sort_region(
    host: &mut impl StructuralOpsHost,
    region: (u32, u32, u32, u32),
    col: u32,
    asc: bool,
) {
    host.run_reorder(
        region,
        data_reorder::Operation::Rows {
            col,
            asc,
            detect_header: true,
        },
    );
}

pub(crate) fn sort_region_data_only(
    host: &mut impl StructuralOpsHost,
    data_region: (u32, u32, u32, u32),
    col: u32,
    asc: bool,
) {
    host.run_reorder(
        data_region,
        data_reorder::Operation::Rows {
            col,
            asc,
            detect_header: false,
        },
    );
}

pub(crate) fn selected_filter(wb: &Workbook, sheet_idx: usize, sel: (u32, u32)) -> Option<&Filter> {
    let sh = wb.sheet(sheet_idx);
    sh.filter_at(sel.0, sel.1)
        .or_else(|| {
            let table = sh
                .tables
                .iter()
                .find(|t| grid::rect_contains_cell(t.range, sel))?;
            sh.filter_for_range(table.filter_range()?)
        })
        .or_else(|| {
            // Keep worksheet commands available outside a regular range. Never
            // clear an unrelated ListObject just because it occupies the legacy slot.
            sh.filter.as_ref().filter(|f| {
                !sh.tables.iter().any(|t| {
                    t.filter_range() == Some(f.range) || grid::rect_contains_cell(t.range, sel)
                })
            })
        })
}

pub(crate) fn table_filter_sync_unavailable(host: &mut impl StructuralOpsHost) -> bool {
    let ctx = host.ctx_mut();
    if ctx.collab.room_lost
        || ctx.collab.in_snapshot
        || ctx.net.is_some_and(|n| !n.is_live())
    {
        *ctx.status = "请等待协作连接和快照同步完成后再修改表格筛选".into();
        return true;
    }
    if ctx.net.is_some_and(|n| !n.supports_table_filters()) {
        host.set_status_level(
            crate::app_state::StatusLevel::Warn,
            "当前协作会话版本不支持同步表格筛选，请升级后再试".into(),
        );
        return true;
    }
    false
}

pub(crate) fn sheet_filter_sync_unavailable(host: &mut impl StructuralOpsHost) -> bool {
    let ctx = host.ctx_mut();
    if ctx.collab.room_lost
        || ctx.collab.in_snapshot
        || ctx.net.is_some_and(|n| !n.is_live())
    {
        *ctx.status = "请等待协作连接和快照同步完成后再修改筛选".into();
        return true;
    }
    if ctx.net.is_some_and(|n| !n.supports_sheet_filter_sync()) {
        host.set_status_level(
            crate::app_state::StatusLevel::Warn,
            "当前协作会话存在旧版本成员或宿主不支持同步工作表筛选，请升级后再试".into(),
        );
        return true;
    }
    false
}

pub(crate) fn block_unsynced_filter_edit(
    host: &mut impl StructuralOpsHost,
    range: grid::CellRect,
    _label: &str,
) -> bool {
    let is_table_filter = {
        let ctx = host.ctx_mut();
        ctx.wb
            .sheet(*ctx.sheet_idx)
            .tables
            .iter()
            .any(|t| t.filter_range() == Some(range))
    };
    if is_table_filter {
        return table_filter_sync_unavailable(host);
    }
    sheet_filter_sync_unavailable(host)
}

pub(crate) fn clear_filter_criteria(host: &mut impl StructuralOpsHost) -> bool {
    if host.prot_denied(ProtOp::AutoFilter, "使用自动筛选") {
        return false;
    }
    let (si, target_range, has_adv) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        if let Some(f) = selected_filter(ctx.wb, si, *ctx.sel) {
            if !f.has_any_active() {
                *ctx.status = "当前没有活动的筛选条件".into();
                return false;
            }
            (si, Some(f.range), false)
        } else if ctx.wb.has_in_place_advanced_filter(si) {
            (si, None, true)
        } else {
            *ctx.status = "请选择需要清除筛选条件的区域".into();
            return false;
        }
    };
    if has_adv {
        if sheet_filter_sync_unavailable(host) {
            return false;
        }
        let anchor = capture_filter_viewport_anchor(host, None);
        let (before_filter, before_hidden, before_filter_dirty, before_adv) = {
            let ctx = host.ctx_mut();
            let sh = ctx.wb.sheet(si);
            let before = (
                sh.ordinary_filter().cloned(),
                sh.hidden_rows.clone(),
                sh.filter_dirty,
                sh.in_place_advanced_filter,
            );
            if ctx.wb.clear_in_place_advanced_filter(si).is_none() {
                return false;
            }
            before
        };
        if !record_sheet_filter_undo_with_adv(
            host,
            "清除高级筛选",
            before_filter,
            before_hidden,
            before_filter_dirty,
            true,
            before_adv,
        ) {
            return false;
        }
        reanchor_viewport_after_filter_change(host, anchor, None);
        *host.ctx_mut().status = "已清除高级筛选".into();
        return true;
    }
    let range = target_range.expect("checked above");
    if block_unsynced_filter_edit(host, range, "清除筛选条件") {
        return false;
    }
    let anchor = capture_filter_viewport_anchor(host, Some(range));
    let (before_filter_dirty, before_adv) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        (sh.filter_dirty, sh.in_place_advanced_filter)
    };
    let Some((before_filter, before_hidden, _)) =
        host.ctx_mut().wb.clear_filter_criteria_for_range(si, range)
    else {
        return false;
    };
    if !record_filter_undo_for_range_with_adv(
        host,
        "清除筛选条件",
        Some(before_filter),
        before_hidden,
        before_filter_dirty,
        false,
        before_adv,
        range,
    ) {
        return false;
    }
    reanchor_viewport_after_filter_change(host, anchor, Some(range));
    *host.ctx_mut().status = "已清除筛选条件（筛选箭头保留）".into();
    true
}

pub(crate) fn record_filter_undo_for_range(
    host: &mut impl StructuralOpsHost,
    label: &str,
    before: Option<Filter>,
    before_hidden: HiddenIndices,
    before_filter_dirty: bool,
    explicit_hidden: bool,
    range: grid::CellRect,
) -> bool {
    record_filter_undo_for_range_inner(
        host,
        label,
        before,
        before_hidden,
        before_filter_dirty,
        explicit_hidden,
        None,
        range,
    )
}

pub(crate) fn record_filter_undo_for_range_with_adv(
    host: &mut impl StructuralOpsHost,
    label: &str,
    before: Option<Filter>,
    before_hidden: HiddenIndices,
    before_filter_dirty: bool,
    explicit_hidden: bool,
    before_adv: bool,
    range: grid::CellRect,
) -> bool {
    record_filter_undo_for_range_inner(
        host,
        label,
        before,
        before_hidden,
        before_filter_dirty,
        explicit_hidden,
        Some(before_adv),
        range,
    )
}

fn record_filter_undo_for_range_inner(
    host: &mut impl StructuralOpsHost,
    label: &str,
    before: Option<Filter>,
    before_hidden: HiddenIndices,
    before_filter_dirty: bool,
    explicit_hidden: bool,
    before_adv: Option<bool>,
    range: grid::CellRect,
) -> bool {
    let table_info = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let sh = ctx.wb.sheet(si);
        sh.tables
            .iter()
            .find(|t| t.filter_range() == Some(range))
            .map(|table| {
                (
                    si,
                    table.name.clone(),
                    sh.filter_for_range(range).cloned(),
                    sh.hidden_rows.clone(),
                )
            })
    };
    let Some((si, name, after, after_hidden)) = table_info else {
        return record_sheet_filter_undo_inner(
            host,
            label,
            before,
            before_hidden,
            before_filter_dirty,
            explicit_hidden,
            before_adv,
        );
    };
    let after_adv = host.ctx_mut().wb.sheet(si).in_place_advanced_filter;
    let was_adv = before_adv.unwrap_or(explicit_hidden);
    if before == after {
        if before_hidden == after_hidden && was_adv == after_adv {
            return true;
        }
        // The table criteria are unchanged, but the advanced mask or its
        // ownership changed. Use the sheet visibility transaction for this.
        let ordinary = host.ctx_mut().wb.sheet(si).ordinary_filter().cloned();
        return record_sheet_filter_undo_inner(
            host, label, ordinary, before_hidden, before_filter_dirty, true, Some(was_adv),
        );
    }
    let shared = host.only_shared_cell_edits();
    let delegated = host.is_delegated_collab_client();
    // Queue the operation before adding it to history. A failed queue (for
    // example an oversized list) must not create an unsynced guest edit.
    let broadcast_failed = {
        let ctx = host.ctx_mut();
        if let Some(net) = ctx.net {
            let change = SheetMetaKind::table_filter(&name, range, before.as_ref(), after.as_ref())
                .with_table_visibility(was_adv, &before_hidden, after_adv, &after_hidden);
            if !ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net, si, change) {
                ctx.wb.restore_table_filter_with_visibility(
                    si,
                    &name,
                    range,
                    before.clone(),
                    before_hidden.clone(),
                    before_filter_dirty,
                    was_adv,
                );
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if broadcast_failed {
        let ctx = host.ctx_mut();
        *ctx.status = if before.iter().chain(&after).any(Filter::uses_filter_time)
            && ctx.net.is_some_and(|net| !net.supports_filter_time())
        {
            "时分秒筛选未能同步，已保留原条件。请所有成员升级后重试".into()
        } else {
            "表格筛选未能同步，已保留原条件。请检查连接或缩小筛选列表".into()
        };
        return false;
    }
    let recalc = if before_hidden != after_hidden {
        host.visibility_scope_for_sheet(si)
    } else {
        RecalcScope::None
    };
    host.commit_meta_tx(
        label,
        (si, range.0, range.1),
        MetaEdit {
            sheet: si,
            filter_table: Some((name.clone(), range)),
            filter_adv_flags: Some((was_adv, after_adv)),
            filter: Some((before, after, before_hidden, after_hidden)),
            ..Default::default()
        },
        recalc,
        true,
        Vec::new(),
    );
    let has_net = host.ctx_mut().net.is_some();
    if has_net {
        host.mark_table_filter_synced(si, &name, range);
        if shared && delegated {
            let ctx = host.ctx_mut();
            ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
        }
    }
    true
}

/// 统一可撤销工作表筛选事务：同步普通自动筛选或原地高级筛选、失败时原子回滚并记录 `MetaEdit::filter`。
pub(crate) fn record_sheet_filter_undo(
    host: &mut impl StructuralOpsHost,
    label: &str,
    before_filter: Option<Filter>,
    before_hidden: HiddenIndices,
    before_filter_dirty: bool,
    explicit_hidden: bool,
) -> bool {
    record_sheet_filter_undo_inner(
        host,
        label,
        before_filter,
        before_hidden,
        before_filter_dirty,
        explicit_hidden,
        None,
    )
}

/// 带显式 `before_adv`（原地高级筛选标记）的工作表筛选撤销记录入口，
/// 避免撤回普通筛选/重新应用筛选时把过期表格筛选误判为原地高级筛选。
pub(crate) fn record_sheet_filter_undo_with_adv(
    host: &mut impl StructuralOpsHost,
    label: &str,
    before_filter: Option<Filter>,
    before_hidden: HiddenIndices,
    before_filter_dirty: bool,
    explicit_hidden: bool,
    before_adv: bool,
) -> bool {
    record_sheet_filter_undo_inner(
        host,
        label,
        before_filter,
        before_hidden,
        before_filter_dirty,
        explicit_hidden,
        Some(before_adv),
    )
}

fn record_sheet_filter_undo_inner(
    host: &mut impl StructuralOpsHost,
    label: &str,
    before_filter: Option<Filter>,
    before_hidden: HiddenIndices,
    before_filter_dirty: bool,
    explicit_hidden: bool,
    before_adv: Option<bool>,
) -> bool {
    let (si, sel, after_filter, after_hidden, after_adv) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let sh = ctx.wb.sheet(si);
        (
            si,
            *ctx.sel,
            sh.ordinary_filter().cloned(),
            sh.hidden_rows.clone(),
            sh.in_place_advanced_filter,
        )
    };
    let vis_changed = before_hidden != after_hidden;
    let adv_changed = before_adv.is_some_and(|b| b != after_adv);
    if before_filter == after_filter && !vis_changed && !adv_changed {
        return true;
    }
    let shared = host.only_shared_cell_edits();
    let delegated = host.is_delegated_collab_client();
    let send_failed = {
        let ctx = host.ctx_mut();
        if let Some(net) = ctx.net {
            let change = if explicit_hidden {
                SheetMetaKind::sheet_filter_with_hidden(
                    before_filter.as_ref(),
                    after_filter.as_ref(),
                    Some(&before_hidden),
                    Some(&after_hidden),
                )
                .with_after_adv(Some(after_adv))
            } else {
                SheetMetaKind::sheet_filter(before_filter.as_ref(), after_filter.as_ref())
            };
            if !ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net, si, change) {
                if let Some(b_adv) = before_adv {
                    ctx.wb.restore_sheet_filter_with_adv(
                        si,
                        before_filter.clone(),
                        before_hidden.clone(),
                        before_filter_dirty,
                        b_adv,
                    );
                } else {
                    ctx.wb.restore_sheet_filter(
                        si,
                        before_filter.clone(),
                        before_hidden.clone(),
                        before_filter_dirty,
                    );
                }
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if send_failed {
        let ctx = host.ctx_mut();
        *ctx.status = if before_filter
            .iter()
            .chain(&after_filter)
            .any(Filter::uses_filter_time)
            && ctx.net.is_some_and(|net| !net.supports_filter_time())
        {
            "时分秒筛选未能同步，已保留原条件。请所有成员升级后重试".into()
        } else {
            "工作表筛选未能同步，已保留原状态。请检查连接或缩小筛选范围".into()
        };
        return false;
    }
    let recalc = if vis_changed {
        host.visibility_scope_for_sheet(si)
    } else {
        RecalcScope::None
    };
    host.commit_meta_tx(
        label,
        (si, sel.0, sel.1),
        MetaEdit {
            sheet: si,
            filter: Some((before_filter, after_filter, before_hidden, after_hidden)),
            filter_hidden_explicit: explicit_hidden,
            filter_adv_flags: before_adv.map(|b| (b, after_adv)),
            ..Default::default()
        },
        recalc,
        true,
        Vec::new(),
    );
    let has_net = host.ctx_mut().net.is_some();
    if has_net {
        host.mark_sheet_filter_synced(si);
        if shared && delegated {
            let ctx = host.ctx_mut();
            ctx.collab.shared_cell_generation = Some((ctx.doc_uid, *ctx.doc_gen));
        }
    }
    true
}

/// 格式化当前筛选统计：「已筛选：找到 X / Y 条记录」
pub(crate) fn filter_match_summary_for_range(
    wb: &Workbook,
    sheet_idx: usize,
    range: grid::CellRect,
) -> Option<String> {
    let sh = wb.sheet(sheet_idx);
    let f = sh.filter_for_range(range)?;
    let (shown, total) = filter_match_counts(sh, f)?;
    Some(format!("已筛选：找到 {shown} / {total} 条记录"))
}

/// 筛选结果与瞬时提示共用同一口径。手动隐藏只影响选区统计，不减少匹配记录。
pub(crate) fn filter_match_counts(
    sh: &sheetcore::Sheet,
    f: &sheetcore::sort_filter::Filter,
) -> Option<(usize, usize)> {
    if !f.has_any_active() {
        return None;
    }
    let (r1, _, r2, _) = f.range;
    let mut used_r2 = sh.used_bounds().map(|(_, _, ur2, _)| ur2).unwrap_or(r1);
    // 与筛选引擎的 effective_filter_last_row 同步合并区域的尾行。
    // 引擎额外检查的第一行空白用于判断筛选边界，不是数据记录。
    if r2 > used_r2.saturating_add(64) {
        for &(top, _, bottom, _) in &sh.merges {
            if top > r1 && top <= r2 {
                used_r2 = used_r2.max(bottom.min(r2));
            }
        }
    }
    let eff_r2 = if r2 > used_r2.saturating_add(64) {
        used_r2.min(r2)
    } else {
        r2
    };
    if eff_r2 <= r1 {
        return None;
    }
    let total = (eff_r2 - r1) as usize;
    let hidden = count_hidden_in(&sh.hidden_rows, r1 + 1, eff_r2);
    let shown = total.saturating_sub(hidden);
    Some((shown, total))
}

/// 仅走相交的压缩区间，整列选区可直接复用已维护的总数。
pub(crate) fn count_hidden_in(
    hidden: &sheetcore::layout::HiddenIndices,
    first: u32,
    last: u32,
) -> usize {
    let spans = hidden.intervals();
    if spans.is_empty() || first > last {
        return 0;
    }
    if first <= spans[0].0 && last >= spans[spans.len() - 1].1 {
        return hidden.len();
    }
    let start = spans.partition_point(|&(_, end)| end < first);
    spans[start..]
        .iter()
        .take_while(|&&(begin, _)| begin <= last)
        .map(|&(begin, end)| (last.min(end) - first.max(begin)) as usize + 1)
        .sum()
}

/// 关闭筛选：移除筛选器和箭头，只恢复筛选隐藏行，不动手动隐藏行。
pub(crate) fn disable_filter(host: &mut impl StructuralOpsHost) -> bool {
    if host.prot_denied(ProtOp::AutoFilter, "使用自动筛选") {
        return false;
    }
    let (si, target_range, has_adv) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        if let Some(f) = selected_filter(ctx.wb, si, *ctx.sel) {
            (si, Some(f.range), false)
        } else if ctx.wb.has_in_place_advanced_filter(si) {
            (si, None, true)
        } else {
            *ctx.status = "请选择需要关闭筛选的区域".into();
            return false;
        }
    };
    if has_adv {
        if sheet_filter_sync_unavailable(host) {
            return false;
        }
        let anchor = capture_filter_viewport_anchor(host, None);
        let (before_filter, before_hidden, before_filter_dirty, before_adv) = {
            let ctx = host.ctx_mut();
            let sh = ctx.wb.sheet(si);
            let before = (
                sh.ordinary_filter().cloned(),
                sh.hidden_rows.clone(),
                sh.filter_dirty,
                sh.in_place_advanced_filter,
            );
            if ctx.wb.clear_in_place_advanced_filter(si).is_none() {
                return false;
            }
            before
        };
        if !record_sheet_filter_undo_with_adv(
            host,
            "关闭高级筛选",
            before_filter,
            before_hidden,
            before_filter_dirty,
            true,
            before_adv,
        ) {
            return false;
        }
        reanchor_viewport_after_filter_change(host, anchor, None);
        *host.ctx_mut().status = "已清除高级筛选".into();
        return true;
    }
    disable_filter_range(host, si, target_range.expect("checked above"))
}

fn disable_filter_range(host: &mut impl StructuralOpsHost, si: usize, range: grid::CellRect) -> bool {
    if block_unsynced_filter_edit(host, range, "关闭筛选") {
        return false;
    }
    let anchor = capture_filter_viewport_anchor(host, Some(range));
    let (before_filter_dirty, before_adv) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        (sh.filter_dirty, sh.in_place_advanced_filter)
    };
    let Some((before, before_hidden, _)) = host.ctx_mut().wb.disable_filter_for_range(si, range)
    else {
        return false;
    };
    if !record_filter_undo_for_range_with_adv(
        host,
        "关闭筛选",
        Some(before),
        before_hidden,
        before_filter_dirty,
        false,
        before_adv,
        range,
    ) {
        return false;
    }
    reanchor_viewport_after_filter_change(host, anchor, Some(range));
    *host.ctx_mut().status = "已关闭筛选（箭头已移除）".into();
    true
}

/// 按当前条件重新计算筛选隐藏行，不动手动隐藏行。
pub(crate) fn reapply_filter(host: &mut impl StructuralOpsHost) -> bool {
    if host.prot_denied(ProtOp::AutoFilter, "使用自动筛选") {
        return false;
    }
    let (si, target_range) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let sh = ctx.wb.sheet(si);
        if sh.filters().next().is_none() {
            *ctx.status = "当前工作表没有筛选".into();
            return false;
        }
        let target_range = selected_filter(ctx.wb, si, *ctx.sel)
            .or_else(|| sh.filters().find(|f| f.has_any_active()))
            .or_else(|| sh.filters().next())
            .map(|f| f.range);
        (si, target_range)
    };
    if sheet_filter_sync_unavailable(host) {
        return false;
    }
    let anchor = capture_filter_viewport_anchor(host, target_range);
    let (before_filter, before_hidden, before_filter_dirty, before_adv, n, changed, after_range) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let before_filter = sh.ordinary_filter().cloned();
        let before_hidden = sh.hidden_rows.clone();
        let before_filter_dirty = sh.filter_dirty;
        let before_adv = sh.in_place_advanced_filter;
        let Some((n, changed)) = ctx.wb.reapply_sheet_filters(si) else {
            return false;
        };
        let after_range = match target_range {
            Some(old) if before_filter.as_ref().is_some_and(|f| f.range == old) => ctx
                .wb
                .sheet(si)
                .ordinary_filter()
                .map(|f| f.range)
                .or(target_range),
            other => other,
        };
        (
            before_filter,
            before_hidden,
            before_filter_dirty,
            before_adv,
            n,
            changed,
            after_range,
        )
    };
    if changed {
        if !record_sheet_filter_undo_with_adv(
            host,
            "重新应用筛选",
            before_filter,
            before_hidden,
            before_filter_dirty,
            true,
            before_adv,
        ) {
            return false;
        }
        if let Some(range) = after_range {
            position_viewport_after_filter_apply(host, anchor, range);
        } else {
            reanchor_viewport_after_filter_change(host, anchor, None);
        }
    }
    *host.ctx_mut().status = format!("已重新应用筛选：隐藏 {n} 行");
    true
}

pub(crate) enum FilterToggleTarget {
    Disable(grid::CellRect),
    EnableTable(usize, grid::CellRect),
    EnableSheet,
    Ambiguous,
}

pub(crate) fn filter_toggle_target(
    sheet: &Sheet,
    anchor: (u32, u32),
    (top, left, bottom, right): grid::CellRect,
) -> FilterToggleTarget {
    // Clicking a row number anchors in column A. When several headers share
    // that row, the anchor alone must not silently pick the left-hand filter.
    if top == bottom && left < right {
        let mut headers = sheet.filters().filter(|f| {
            let (header, first, _, last) = f.range;
            header == top && left <= last && first <= right
        });
        if let Some(first) = headers.next() {
            return if headers.next().is_some() {
                FilterToggleTarget::Ambiguous
            } else {
                FilterToggleTarget::Disable(first.range)
            };
        }
    }
    if let Some(filter) = sheet.filter_at(anchor.0, anchor.1) {
        return FilterToggleTarget::Disable(filter.range);
    }
    if let Some((index, table)) = sheet.tables.iter().enumerate().find(|(_, t)| grid::rect_contains_cell(t.range, anchor)) {
        if let Some(range) = table.filter_range() {
            return if sheet.filter_for_range(range).is_some() {
                FilterToggleTarget::Disable(range)
            } else {
                FilterToggleTarget::EnableTable(index, range)
            };
        }
    }
    if let Some(filter) = sheet.ordinary_filter() {
        let (r1, c1, r2, c2) = filter.range;
        if top <= r2 && r1 <= bottom && left <= c2 && c1 <= right {
            return FilterToggleTarget::Disable(filter.range);
        }
    }
    FilterToggleTarget::EnableSheet
}

pub(crate) fn start_filter(host: &mut impl StructuralOpsHost) {
    if host.prot_denied(ProtOp::AutoFilter, "使用自动筛选") {
        return;
    }
    let selection = host.sel_rect();
    let (si, sel, sel_end, target) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        (si, *ctx.sel, *ctx.sel_end, filter_toggle_target(ctx.wb.sheet(si), *ctx.sel, selection))
    };
    match target {
        FilterToggleTarget::Ambiguous => {
            *host.ctx_mut().status = crate::i18n::pick("选区包含多个筛选器，请选择其中一个表头", "Select a single filter header").into();
        }
        FilterToggleTarget::Disable(range) => {
            disable_filter_range(host, si, range);
        }
        FilterToggleTarget::EnableTable(index, range) => {
            let name = host.ctx_mut().wb.sheet(si).tables[index].name.clone();
            if block_unsynced_filter_edit(host, range, "启用表格筛选") {
                return;
            }
            let (before_filter_dirty, before_adv, before_hidden) = {
                let ctx = host.ctx_mut();
                let si = *ctx.sheet_idx;
                let dirty = ctx.wb.sheet(si).filter_dirty;
                let adv = ctx.wb.sheet(si).in_place_advanced_filter;
                let Some(bh) = ctx.wb.start_table_filter(si, &name, range) else {
                    return;
                };
                (dirty, adv, bh)
            };
            if !record_filter_undo_for_range_with_adv(
                host,
                "启用表格筛选",
                None,
                before_hidden,
                before_filter_dirty,
                false,
                before_adv,
                range,
            ) {
                return;
            }
            *host.ctx_mut().status = format!("已启用表格 {name} 的筛选");
        }
        FilterToggleTarget::EnableSheet => {
            if sheet_filter_sync_unavailable(host) {
                return;
            }
            if host.cell_in_any_pivot(si, sel.0, sel.1) {
                *host.ctx_mut().status = "数据透视表自带表内下拉筛选箭头，无需再启用普通自动筛选".into();
                return;
            }
            let inferred = {
                let ctx = host.ctx_mut();
                sheetcore::sort_filter::infer_autofilter_range(ctx.wb.sheet(si), sel, sel_end)
            };
            let Some((r1, c1, r2, c2)) = inferred else {
                *host.ctx_mut().status = "区域太小，无法筛选".into();
                return;
            };
            if host.rect_overlaps_any_pivot(si, (r1, c1, r2, c2)) {
                *host.ctx_mut().status = "数据透视表自带表内下拉筛选箭头，无需再启用普通自动筛选".into();
                return;
            }
            if r2 <= r1 {
                *host.ctx_mut().status = "区域太小，无法筛选".into();
                return;
            }
            let anchor = capture_filter_viewport_anchor(host, Some((r1, c1, r2, c2)));
            let (before_filter, before_hidden, before_filter_dirty, was_adv, before_adv) = {
                let ctx = host.ctx_mut();
                if ctx.wb.sheet(si).overlaps_any_table((r1, c1, r2, c2)) {
                    *ctx.status = "普通筛选区域不能与已有表格重叠".into();
                    return;
                }
                let before_filter_dirty = ctx.wb.sheet(si).filter_dirty;
                let before_adv = ctx.wb.sheet(si).in_place_advanced_filter;
                let was_adv = ctx.wb.has_in_place_advanced_filter(si);
                let Some((before_filter, before_hidden, _)) =
                    ctx.wb.start_ordinary_filter(si, (r1, c1, r2, c2))
                else {
                    return;
                };
                (before_filter, before_hidden, before_filter_dirty, was_adv, before_adv)
            };
            if !record_sheet_filter_undo_with_adv(
                host,
                "启用自动筛选",
                before_filter,
                before_hidden,
                before_filter_dirty,
                was_adv,
                before_adv,
            ) {
                return;
            }
            if was_adv {
                reanchor_viewport_after_filter_change(host, anchor, Some((r1, c1, r2, c2)));
            }
            host.clear_notice_tag("filter_err");
            *host.ctx_mut().status = "已启用筛选：点表头的箭头选择要显示的值".into();
        }
    }
}

// ============================================================================
// 10b. Filter Viewport Positioning & Logical-Row Re-anchoring
// ============================================================================

#[derive(Clone, Copy, Debug)]
struct PaneScrollAnchor {
    row: u32,
    rel_y: f32,
    in_void: bool,
}

/// Pre-mutation vertical viewport snapshot captured before any filter visibility change.
#[derive(Clone, Debug)]
pub(crate) struct FilterViewportAnchor {
    sheet_idx: usize,
    sheet_id: u64,
    view_mode: u8,
    anchor_r: u32,
    rel_y: f32,
    anchor_was_on_screen: bool,
    in_void: bool,
    view_h: f32,
    old_scroll_y: f32,
    old_content_bottom: u32,
    old_hidden_rev: u64,
    old_hidden_empty: bool,
    split_scroll_anchor: Option<PaneScrollAnchor>,
    split_quadrants: Option<(usize, [Vec2; 4], [PaneScrollAnchor; 4])>,
}

fn capture_pane_scroll_anchor(
    old_rows: &Axis,
    scroll_y: f32,
    content_bottom: u32,
    old_max_hidden: Option<u32>,
) -> PaneScrollAnchor {
    let scroll_y = scroll_y.max(0.0);
    let raw_top = old_rows.index_at(scroll_y);
    let row = old_rows.next_visible(raw_top).unwrap_or(raw_top);
    let rel_y = old_rows.pos(row) - scroll_y;
    let in_void = row > content_bottom && old_max_hidden.is_some_and(|h| h < row);
    PaneScrollAnchor {
        row,
        rel_y,
        in_void,
    }
}

/// Find the closest visible row to `anchor_r` within `[min_row, max_row]` (inclusive).
fn nearest_visible_content_row(
    rows: &Axis,
    anchor_r: u32,
    min_row: u32,
    max_row: u32,
) -> Option<u32> {
    if min_row > max_row {
        return None;
    }
    let clamped = anchor_r.clamp(min_row, max_row);
    if rows.size(clamped) > 0.0 {
        return Some(clamped);
    }
    let prev = clamped
        .checked_sub(1)
        .and_then(|p| rows.prev_visible(p))
        .filter(|&r| r >= min_row);
    let next = clamped
        .checked_add(1)
        .and_then(|n| rows.next_visible(n))
        .filter(|&r| r <= max_row);
    match (prev, next) {
        (Some(p), Some(n)) => {
            if anchor_r.abs_diff(p) <= anchor_r.abs_diff(n) {
                Some(p)
            } else {
                Some(n)
            }
        }
        (Some(p), None) => Some(p),
        (None, Some(n)) => Some(n),
        (None, None) => None,
    }
}

fn clamp_hidden_fallback_scroll(
    candidate: f32,
    new_rows: &Axis,
    new_frozen_h: f32,
    view_h: f32,
    content_bottom: u32,
    floor_scroll_y: f32,
) -> f32 {
    let Some(last_vis) = new_rows.prev_visible(content_bottom) else {
        return floor_scroll_y;
    };
    let last_end = new_rows.pos(last_vis) + new_rows.size(last_vis);
    if last_end <= new_frozen_h {
        return floor_scroll_y;
    }
    let max_useful = (last_end - view_h).max(floor_scroll_y);
    candidate.min(max_useful).max(0.0)
}

fn reanchor_pane_scroll_y(
    anchor: PaneScrollAnchor,
    new_rows: &Axis,
    pane_view_h: f32,
    content_bottom: u32,
    filter_range: Option<grid::CellRect>,
    jump_to_filter_if_hidden: bool,
) -> f32 {
    let fallback_y = filter_range.map_or(0.0, |(r1, _, _, _)| new_rows.pos(r1).max(0.0));
    if anchor.in_void {
        return fallback_y;
    }
    if new_rows.size(anchor.row) > 0.0 {
        return (new_rows.pos(anchor.row) - anchor.rel_y).max(0.0);
    }
    if jump_to_filter_if_hidden
        && let Some((r1, _, r2, _)) = filter_range
        && anchor.row > r1
        && anchor.row <= r2
    {
        return fallback_y;
    }
    let search_max = filter_range
        .filter(|r| anchor.row <= r.2)
        .map_or(content_bottom, |r| r.2);
    let search_min = filter_range
        .filter(|r| anchor.row >= r.0 && anchor.row <= r.2)
        .map_or(0, |r| r.0);
    match nearest_visible_content_row(new_rows, anchor.row, search_min, search_max) {
        Some(target_r) => {
            let candidate = (new_rows.pos(target_r) - anchor.rel_y).max(0.0);
            clamp_hidden_fallback_scroll(
                candidate,
                new_rows,
                0.0,
                pane_view_h,
                search_max,
                fallback_y,
            )
        }
        None => fallback_y,
    }
}

fn filter_top_scroll_y(
    rows: &Axis,
    fy: u32,
    frozen_h: f32,
    range: grid::CellRect,
) -> f32 {
    let (r1, _, r2, _) = range;
    if fy > 0 && r1 < fy {
        let first_vis_body = (r1 < r2)
            .then(|| rows.next_visible(fy.max(r1 + 1)).filter(|&r| r <= r2))
            .flatten();
        first_vis_body.map_or(0.0, |r| (rows.pos(r) - frozen_h).max(0.0))
    } else {
        (rows.pos(r1) - frozen_h).max(0.0)
    }
}

fn capture_filter_anchor_inner(
    host: &mut impl StructuralOpsHost,
    explicit_anchor_r: Option<u32>,
    filter_range_hint: Option<grid::CellRect>,
) -> FilterViewportAnchor {
    let (_, old_rows) = host.view_axes();
    let outline = outline_groups(host);
    let (
        sheet_idx,
        sheet_id,
        doc_uid,
        view_mode,
        fy,
        head_h,
        last_view_y,
        old_scroll_y,
        sel,
        old_content_bottom,
        old_max_hidden,
        old_hidden_rev,
        old_hidden_empty,
        is_split,
        split_scroll_y,
        frozen_filter_r2,
    ) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let sh = ctx.wb.sheet(si);
        let view_mode = ctx.view.view_mode;
        let (fy, _) = effective_freeze_panes(view_mode, sh.freeze);
        let om =
            grid::OutlineMetrics::from_sheet(ctx.view.show_headings, sh.outline_symbols, &outline);
        let head_h = effective_header_height(ctx.view.show_headings, om.col_gutter_h);
        let used_r2 = sh.used_bounds().map(|(_, _, r2, _)| r2).unwrap_or(0);
        let filter_max_r2 = filter_range_hint
            .map_or(0, |r| r.2)
            .max(sh.filters().map(|f| f.range.2).max().unwrap_or(0));
        let old_max_hidden = sh.hidden_rows.intervals().last().map(|&(_, hi)| hi);
        let is_split =
            view_mode == 0 && sh.freeze.is_none() && ctx.view.split_panes.is_some();
        // Record the data bottom `r2` of a frozen-header filter (`r1 < fy <= r2`) so a 0-match
        // filter with a footer/totals row or second table below `r2` is recognized as viewing
        // collapsed 0-match body at scroll.y == 0 rather than intentionally scrolled to row `r2 + 1`.
        let frozen_filter_r2 = if fy > 0 {
            filter_range_hint
                .filter(|&(r1, _, r2, _)| r1 < fy && r2 >= fy)
                .map(|(_, _, r2, _)| r2)
                .or_else(|| {
                    sh.filters()
                        .filter(|f| f.has_any_active() && f.range.0 < fy && f.range.2 >= fy)
                        .map(|f| f.range.2)
                        .max()
                })
        } else {
            None
        };
        (
            si,
            sh.identity,
            ctx.doc_uid,
            view_mode,
            fy,
            head_h,
            ctx.last_view.y,
            ctx.view.scroll.y.max(0.0),
            *ctx.sel,
            used_r2.max(filter_max_r2),
            old_max_hidden,
            sh.hidden_rows.revision(),
            sh.hidden_rows.is_empty(),
            is_split,
            ctx.view.split_scroll.y,
            frozen_filter_r2,
        )
    };
    let has_viewport = last_view_y > head_h;
    let view_h = if has_viewport {
        (last_view_y - head_h).max(1.0)
    } else {
        600.0
    };
    let old_frozen_h = old_rows.pos(fy);
    let body_h = (view_h - old_frozen_h).max(0.0);

    let (anchor_r, rel_y, anchor_was_on_screen, in_void) = if view_mode != 0 {
        (0, 0.0, false, false)
    } else if let Some(ar) = explicit_anchor_r {
        let rel = old_rows.pos(ar) - old_frozen_h - old_scroll_y;
        let on_screen = ar >= fy
            && old_rows.size(ar) > 0.0
            && rel + old_rows.size(ar) > 0.0
            && (body_h <= 0.0 || rel < body_h);
        (ar, rel, on_screen, false)
    } else {
        let (sel_r, _) = host.merge_anchor_at(sel.0, sel.1);
        let sel_rel_y = old_rows.pos(sel_r) - old_frozen_h - old_scroll_y;
        let sel_in_body = sel_r >= fy
            && old_rows.size(sel_r) > 0.0
            && body_h > 0.0
            && sel_rel_y + old_rows.size(sel_r) > 0.0
            && sel_rel_y < body_h;
        if sel_in_body {
            let in_void =
                sel_r > old_content_bottom && old_max_hidden.is_some_and(|h| h < sel_r);
            (sel_r, sel_rel_y, true, in_void)
        } else {
            let raw_top = old_rows.index_at(old_frozen_h + old_scroll_y).max(fy);
            let top_r = old_rows.next_visible(raw_top).unwrap_or(raw_top);
            let top_rel_y = old_rows.pos(top_r) - old_frozen_h - old_scroll_y;
            let frozen_zero_match =
                old_scroll_y <= 0.5 && frozen_filter_r2.is_some_and(|r2| top_r > r2);
            let in_void = frozen_zero_match
                || (top_r > old_content_bottom && old_max_hidden.is_some_and(|h| h < top_r));
            (top_r, top_rel_y, true, in_void)
        }
    };

    let split_scroll_anchor = is_split.then(|| {
        capture_pane_scroll_anchor(&old_rows, split_scroll_y, old_content_bottom, old_max_hidden)
    });
    let split_quadrants = is_split
        .then(|| {
            host.split_grid_offsets(doc_uid, sheet_id)
                .map(|(active, offsets)| {
                    let anchors = offsets.map(|o| {
                        capture_pane_scroll_anchor(
                            &old_rows,
                            o.y,
                            old_content_bottom,
                            old_max_hidden,
                        )
                    });
                    (active, offsets, anchors)
                })
        })
        .flatten();

    FilterViewportAnchor {
        sheet_idx,
        sheet_id,
        view_mode,
        anchor_r,
        rel_y,
        anchor_was_on_screen,
        in_void,
        view_h,
        old_scroll_y,
        old_content_bottom,
        old_hidden_rev,
        old_hidden_empty,
        split_scroll_anchor,
        split_quadrants,
    }
}

/// Capture the active sheet's vertical viewport anchor before a filter visibility change.
pub(crate) fn capture_filter_viewport_anchor(
    host: &mut impl StructuralOpsHost,
    filter_range_hint: Option<grid::CellRect>,
) -> FilterViewportAnchor {
    capture_filter_anchor_inner(host, None, filter_range_hint)
}

/// Capture a specific cell row (`anchor_r`, already merge-resolved) and its vertical screen
/// offset before applying a right-click cell filter (by value / fill color / font color).
pub(crate) fn capture_cell_filter_anchor(
    host: &mut impl StructuralOpsHost,
    anchor_r: u32,
    filter_range_hint: Option<grid::CellRect>,
) -> FilterViewportAnchor {
    capture_filter_anchor_inner(host, Some(anchor_r), filter_range_hint)
}

fn apply_split_pane_reanchor(
    host: &mut impl StructuralOpsHost,
    anchor: &FilterViewportAnchor,
    new_rows: &Axis,
    new_scroll_y: f32,
    content_bottom: u32,
    filter_range: Option<grid::CellRect>,
    jump_to_filter_if_hidden: bool,
) {
    let Some(split_anchor) = anchor.split_scroll_anchor else {
        return;
    };
    let pane_view_h = (anchor.view_h * 0.5).max(44.0);
    if let Some((active, mut offsets, quad_anchors)) = anchor.split_quadrants {
        for i in 0..4 {
            if i == active {
                offsets[i].y = new_scroll_y;
            } else {
                offsets[i].y = reanchor_pane_scroll_y(
                    quad_anchors[i],
                    new_rows,
                    pane_view_h,
                    content_bottom,
                    filter_range,
                    jump_to_filter_if_hidden,
                );
            }
        }
        let doc_uid = host.ctx_mut().doc_uid;
        host.set_split_grid_offsets(doc_uid, anchor.sheet_id, offsets);
        host.ctx_mut().view.split_scroll.y = offsets[0].y;
    } else {
        let next_split_y = reanchor_pane_scroll_y(
            split_anchor,
            new_rows,
            pane_view_h,
            content_bottom,
            filter_range,
            jump_to_filter_if_hidden,
        );
        host.ctx_mut().view.split_scroll.y = next_split_y;
    }
}

/// Scenario 1: After applying / tightening / changing a filter (popup, advanced filter,
/// reapply, table filter), jump vertically to the first screen of filtered results while
/// preserving `scroll.x`, clearing `scroll_target`, and preserving the user's active selection
/// (Excel/WPS behavior: even when the active cell is hidden by the filter, keep `sel` intact
/// so clearing the filter and pressing Enter returns to the original working position).
pub(crate) fn position_viewport_after_filter_apply(
    host: &mut impl StructuralOpsHost,
    anchor: FilterViewportAnchor,
    range: grid::CellRect,
) {
    let (_, new_rows) = host.view_axes();
    let (view_mode, fy, content_bottom) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(*ctx.sheet_idx);
        if *ctx.sheet_idx != anchor.sheet_idx || sh.identity != anchor.sheet_id {
            return;
        }
        let view_mode = ctx.view.view_mode;
        let (fy, _) = effective_freeze_panes(view_mode, sh.freeze);
        let used_r2 = sh.used_bounds().map(|(_, _, r2, _)| r2).unwrap_or(0);
        (view_mode, fy, anchor.old_content_bottom.max(used_r2).max(range.2))
    };
    // Page Layout / Page Break Preview uses `PageGeo` canvas pixels rather than `rows.pos(r)`.
    if view_mode != 0 {
        let ctx = host.ctx_mut();
        ctx.view.scroll.y = 0.0;
        *ctx.scroll_target = None;
        return;
    }
    let frozen_h = new_rows.pos(fy);
    let target_y = filter_top_scroll_y(&new_rows, fy, frozen_h, range);
    {
        let ctx = host.ctx_mut();
        ctx.view.scroll.y = target_y;
        *ctx.scroll_target = None;
    }
    apply_split_pane_reanchor(
        host,
        &anchor,
        &new_rows,
        target_y,
        content_bottom,
        Some(range),
        true,
    );
}

/// Scenario 2: After a right-click cell filter (by value / fill color / font color),
/// anchor the right-clicked row at the exact same vertical spot on screen while keeping
/// `scroll.x` unchanged and clearing `scroll_target`.
pub(crate) fn position_viewport_after_cell_filter(
    host: &mut impl StructuralOpsHost,
    anchor: FilterViewportAnchor,
    range: grid::CellRect,
) {
    let (_, new_rows) = host.view_axes();
    let (view_mode, fy, content_bottom) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(*ctx.sheet_idx);
        if *ctx.sheet_idx != anchor.sheet_idx || sh.identity != anchor.sheet_id {
            return;
        }
        let view_mode = ctx.view.view_mode;
        let (fy, _) = effective_freeze_panes(view_mode, sh.freeze);
        let used_r2 = sh.used_bounds().map(|(_, _, r2, _)| r2).unwrap_or(0);
        (view_mode, fy, anchor.old_content_bottom.max(used_r2).max(range.2))
    };
    if view_mode != 0 || anchor.view_mode != 0 {
        *host.ctx_mut().scroll_target = None;
        return;
    }
    let new_frozen_h = new_rows.pos(fy);
    if anchor.anchor_r >= fy && new_rows.size(anchor.anchor_r) > 0.0 {
        let target_y = if anchor.anchor_was_on_screen {
            (new_rows.pos(anchor.anchor_r) - new_frozen_h - anchor.rel_y).max(0.0)
        } else {
            (new_rows.pos(anchor.anchor_r) - new_frozen_h).max(0.0)
        };
        {
            let ctx = host.ctx_mut();
            ctx.view.scroll.y = target_y;
            *ctx.scroll_target = None;
        }
        apply_split_pane_reanchor(
            host,
            &anchor,
            &new_rows,
            target_y,
            content_bottom,
            Some(range),
            false,
        );
    } else if fy > 0 && anchor.anchor_r < fy {
        let last_end = new_rows
            .prev_visible(range.2)
            .filter(|&r| r >= fy)
            .map_or(new_frozen_h, |r| new_rows.pos(r) + new_rows.size(r));
        let target_y = if new_frozen_h + anchor.old_scroll_y >= last_end {
            0.0
        } else {
            anchor.old_scroll_y
        };
        let ctx = host.ctx_mut();
        ctx.view.scroll.y = target_y;
        *ctx.scroll_target = None;
    } else {
        position_viewport_after_filter_apply(host, anchor, range);
    }
}

/// Scenarios 3 & 4: Logical-row re-anchoring after clearing / disabling / undoing / redoing
/// a filter or receiving a remote collaboration filter update on the active sheet, always
/// preserving the user's active selection without stealing or relocating `sel`.
pub(crate) fn reanchor_viewport_after_filter_change(
    host: &mut impl StructuralOpsHost,
    anchor: FilterViewportAnchor,
    filter_range: Option<grid::CellRect>,
) {
    let (view_mode, fy, content_bottom, should_run) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(*ctx.sheet_idx);
        if *ctx.sheet_idx != anchor.sheet_idx || sh.identity != anchor.sheet_id {
            return;
        }
        let unchanged = sh.hidden_rows.revision() == anchor.old_hidden_rev
            || (anchor.old_hidden_empty && sh.hidden_rows.is_empty());
        if unchanged {
            (0, 0, 0, false)
        } else {
            let view_mode = ctx.view.view_mode;
            let (fy, _) = effective_freeze_panes(view_mode, sh.freeze);
            let used_r2 = sh.used_bounds().map(|(_, _, r2, _)| r2).unwrap_or(0);
            let filter_max_r2 = filter_range
                .map_or(0, |r| r.2)
                .max(sh.filters().map(|f| f.range.2).max().unwrap_or(0));
            (
                view_mode,
                fy,
                anchor.old_content_bottom.max(used_r2).max(filter_max_r2),
                true,
            )
        }
    };
    if !should_run {
        return;
    }
    let (_, new_rows) = host.view_axes();
    if view_mode != 0 || anchor.view_mode != 0 {
        *host.ctx_mut().scroll_target = None;
        return;
    }
    let new_frozen_h = new_rows.pos(fy);
    let floor_scroll_y = filter_range.map_or(0.0, |range| {
        filter_top_scroll_y(&new_rows, fy, new_frozen_h, range)
    });

    let target_y = if anchor.in_void {
        floor_scroll_y
    } else if anchor.anchor_r >= fy && new_rows.size(anchor.anchor_r) > 0.0 {
        (new_rows.pos(anchor.anchor_r) - new_frozen_h - anchor.rel_y).max(0.0)
    } else if fy > 0 && anchor.anchor_r < fy {
        let last_end = new_rows
            .prev_visible(content_bottom)
            .filter(|&r| r >= fy)
            .map_or(new_frozen_h, |r| new_rows.pos(r) + new_rows.size(r));
        if new_frozen_h + anchor.old_scroll_y >= last_end {
            0.0
        } else {
            anchor.old_scroll_y
        }
    } else {
        let in_range = filter_range.filter(|r| anchor.anchor_r <= r.2);
        let search_min = in_range.map_or(fy, |r| fy.max(r.0));
        let search_max = in_range.map_or(content_bottom, |r| r.2);
        match nearest_visible_content_row(&new_rows, anchor.anchor_r, search_min, search_max) {
            Some(target_r) => {
                let candidate = (new_rows.pos(target_r) - new_frozen_h - anchor.rel_y).max(0.0);
                clamp_hidden_fallback_scroll(
                    candidate,
                    &new_rows,
                    new_frozen_h,
                    anchor.view_h,
                    search_max,
                    floor_scroll_y,
                )
            }
            None => floor_scroll_y,
        }
    };

    {
        let ctx = host.ctx_mut();
        ctx.view.scroll.y = target_y;
        *ctx.scroll_target = None;
    }

    apply_split_pane_reanchor(
        host,
        &anchor,
        &new_rows,
        target_y,
        content_bottom,
        filter_range,
        false,
    );
}

/// Guard a sheet we just switched to during cross-sheet filter undo/redo so its restored
/// viewport cannot stay stranded in blank void while keeping the active cell intact.
fn guard_switched_sheet_after_filter_undo(
    host: &mut impl StructuralOpsHost,
    filter_range: Option<grid::CellRect>,
) {
    let (_, rows) = host.view_axes();
    let outline = outline_groups(host);
    let (view_mode, fy, view_h, scroll_y, content_bottom, range) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(*ctx.sheet_idx);
        let view_mode = ctx.view.view_mode;
        let (fy, _) = effective_freeze_panes(view_mode, sh.freeze);
        let om =
            grid::OutlineMetrics::from_sheet(ctx.view.show_headings, sh.outline_symbols, &outline);
        let head_h = effective_header_height(ctx.view.show_headings, om.col_gutter_h);
        let view_h = if ctx.last_view.y > head_h {
            (ctx.last_view.y - head_h).max(1.0)
        } else {
            600.0
        };
        let used_r2 = sh.used_bounds().map(|(_, _, r2, _)| r2).unwrap_or(0);
        let range = filter_range.or_else(|| sh.filters().next().map(|f| f.range));
        let content_bottom = used_r2.max(range.map_or(0, |r| r.2));
        (
            view_mode,
            fy,
            view_h,
            ctx.view.scroll.y.max(0.0),
            content_bottom,
            range,
        )
    };
    if view_mode != 0 {
        *host.ctx_mut().scroll_target = None;
        return;
    }
    let frozen_h = rows.pos(fy);
    let floor_scroll_y = range.map_or(0.0, |r| filter_top_scroll_y(&rows, fy, frozen_h, r));
    let clamped = clamp_hidden_fallback_scroll(
        scroll_y,
        &rows,
        frozen_h,
        view_h,
        content_bottom,
        floor_scroll_y,
    );
    if clamped < scroll_y - 0.5 {
        let ctx = host.ctx_mut();
        ctx.view.scroll.y = clamped;
        *ctx.scroll_target = None;
    } else {
        ensure_visible(host);
    }
}

// ============================================================================
// 11. Undo / Redo Transaction Replay
// ============================================================================

pub(crate) fn do_undo(host: &mut impl StructuralOpsHost, redo: bool) {
    {
        let ctx = host.ctx_mut();
        if ctx.tasks.open_rx.is_some() {
            ctx.calc.open_edited_keys_overflow = true;
        }
    }
    apply_undo_atomic(host, redo);
}

/// Apply one undo/redo step, or an entire offline atomic undo group sharing a non-zero
/// `group_id` (rolling back partial progress on conflict).
pub(crate) fn apply_undo_atomic(host: &mut impl StructuralOpsHost, redo: bool) -> bool {
    let offline_group = {
        let ctx = host.ctx_mut();
        (ctx.net.is_none() && !ctx.collab.room_lost)
            .then(|| ctx.undo.next_group_id(redo))
            .flatten()
    };
    let Some(gid) = offline_group else {
        return apply_undo(host, redo);
    };
    if host.ctx_mut().is_editing || host.waiting_for_shared_snapshot()
        || !host.flush_before_ordered_change()
    {
        return false;
    }
    let tagged = sheetcore::undo::GroupSelection::Tagged(gid);
    if let Err(message) = preview_undo_group(host, redo, tagged) {
        *host.ctx_mut().status = message;
        return false;
    }
    let start = undo_entries_left(host, redo);
    if !apply_undo(host, redo) {
        return false;
    }
    while host.ctx_mut().undo.next_group_id(redo) == Some(gid) {
        if !apply_undo(host, redo) {
            let failure_status = host.ctx_mut().status.clone();
            // A conflicting entry can be partly applied and already popped, so restore by
            // stack depth rather than by the number of successful steps.
            while undo_entries_left(host, redo) < start {
                let left = undo_entries_left(host, redo);
                if !apply_undo(host, !redo) || undo_entries_left(host, redo) <= left {
                    break;
                }
            }
            *host.ctx_mut().status = failure_status;
            return false;
        }
    }
    true
}

fn undo_entries_left(host: &mut impl StructuralOpsHost, redo: bool) -> usize {
    let (done, undone) = host.ctx_mut().undo.depth();
    if redo { undone } else { done }
}

/// 连续撤销或重做指定步数（供 QAT 历史下拉菜单一键回退多步）。
/// 下拉菜单逐条列出历史，因此按实际消耗的条目计数：一组 AI 编辑占多条但一次撤完，
/// 不会再多撤用户没有选中的更早操作。
pub(crate) fn apply_undo_steps(
    host: &mut impl StructuralOpsHost,
    redo: bool,
    count: usize,
) -> usize {
    let mut done = 0usize;
    while done < count {
        let before = undo_entries_left(host, redo);
        if !apply_undo_atomic(host, redo) {
            break;
        }
        // A request waiting for a room receipt has not consumed its entry.
        let confirmed = before.saturating_sub(undo_entries_left(host, redo));
        if confirmed == 0 {
            let action = if redo { "重做" } else { "撤销" };
            *host.ctx_mut().status = format!("已{action} {done} 步，另 1 步正在等待主持人确认");
            return done;
        }
        done += confirmed;
    }
    if done > 1 {
        *host.ctx_mut().status = if redo {
            format!("已重做 {done} 步操作")
        } else {
            format!("已撤销 {done} 步操作")
        };
    }
    done
}

fn undo_grants(host: &mut impl StructuralOpsHost) -> Vec<(u64, sheetcore::protection::ProtectedRange)> {
    let password_ranges: Vec<(u64, sheetcore::protection::ProtectedRange)> = {
        let ctx = host.ctx_mut();
        ctx.wb
            .sheets
            .iter()
            .filter(|sh| sh.protection.as_ref().is_some_and(|p| p.sheet))
            .flat_map(|sh| {
                sh.protected_ranges
                    .iter()
                    .filter(|pr| pr.has_password())
                    .map(move |pr| (sh.identity, pr.clone()))
            })
            .collect()
    };
    password_ranges.into_iter().filter(|(sid, pr)| host.range_edit_allowed(*sid, pr)).collect()
}

pub(crate) fn preview_ai_undo(host: &mut impl StructuralOpsHost, ids: &[u64]) -> Result<(), String> {
    {
        let ctx = host.ctx_mut();
        if ids.len() < 2 || ctx.net.is_some() || ctx.collab.room_lost {
            return Ok(());
        }
    }
    preview_undo_group(host, false, sheetcore::undo::GroupSelection::Selected(ids))
}

/// Try every step of an offline group on a copy, before the first one changes the workbook.
fn preview_undo_group(
    host: &mut impl StructuralOpsHost,
    redo: bool,
    selection: sheetcore::undo::GroupSelection<'_>,
) -> Result<(), String> {
    let granted_ranges = undo_grants(host);
    let ctx = host.ctx_mut();
    ctx.undo.preview_offline_group(ctx.wb, redo, selection, |sid, pr| {
        !pr.has_password() || granted_ranges.iter().any(|(s, p)| *s == sid && p == pr)
    })
}

/// True when the complete entry was applied without a conflict.
pub(crate) fn apply_undo(host: &mut impl StructuralOpsHost, redo: bool) -> bool {
    if host.ctx_mut().is_editing || host.waiting_for_shared_snapshot() {
        return false;
    }
    if !host.flush_before_ordered_change() {
        return false;
    }
    if let Some(result) = host.try_external_history(redo) {
        return result;
    }
    let next_needs_filter_recalc = host.ctx_mut().undo.next_needs_filter_recalc(redo);
    let next_changes_table_filter = host.ctx_mut().undo.next_changes_table_filter(redo);
    if next_changes_table_filter && table_filter_sync_unavailable(host) {
        return false;
    }
    let next_changes_sheet_filter = host.ctx_mut().undo.next_changes_sheet_filter(redo);
    if next_changes_sheet_filter && sheet_filter_sync_unavailable(host) {
        return false;
    }
    if (next_changes_table_filter || next_changes_sheet_filter)
        && let Some(target_si) = host.ctx_mut().undo.next_filter_target_sheet(redo)
    {
        let denied = {
            let ctx = host.ctx_mut();
            ctx.wb.sheets.get(target_si).and_then(|sh| {
                sh.protection
                    .as_ref()
                    .filter(|p| p.sheet && !p.can(ProtOp::AutoFilter))
                    .map(|_| sh.name.clone())
            })
        };
        if let Some(sheet_name) = denied {
            *host.ctx_mut().status = format!("工作表「{sheet_name}」受保护，不能使用自动筛选");
            return false;
        }
    }
    if redo {
        let in_collab_or_lost = {
            let ctx = host.ctx_mut();
            ctx.net.is_some() || ctx.collab.room_lost
        };
        if in_collab_or_lost {
            if let Some(submitted) = host.replay_local_image_in_room() {
                return submitted;
            }
        }
    }
    let room_patch = {
        let ctx = host.ctx_mut();
        let next_label = if redo {
            ctx.undo.redo_label()
        } else {
            ctx.undo.undo_label()
        };
        if (ctx.net.is_some() || ctx.collab.room_lost)
            && next_label == Some(protected_axis::UNDO_LABEL)
        {
            *ctx.status = "协作期间无法同步撤销或重做受保护行生成的交点格式，请先退出共享".into();
            return false;
        }
        if let Some(net) = ctx.net
            && let Some(reason) = ctx
                .undo
                .next_thread_sync_error(redo, net.supports_thread_changes())
        {
            *ctx.status = reason.into();
            return false;
        }
        if ctx.net.is_some_and(net::Net::pending_structure) {
            *ctx.status = "正在等待宿主确认上一项插删操作".into();
            return false;
        }
        if (ctx.net.is_some() || ctx.collab.room_lost)
            && ctx.undo.next_break_link_changes_rules(redo)
        {
            *ctx.status = "该步骤涉及定义名称、条件格式或数据验证中的外部链接，协作期间无法同步，请退出共享后再撤销或重做".into();
            return false;
        }
        if ctx.undo.next_changes_gen6_meta(redo) {
            if ctx.collab.room_lost {
                *ctx.status = "协作连接中断，重连后再撤销或重做该工作表设置".into();
                return false;
            }
            if let Some(net) = ctx.net
                && !net.supports_peer_eq_meta()
            {
                *ctx.status = "当前协作房间存在旧版客户端，暂不支持撤销或重做新版工作表设置，请升级客户端后再试".into();
                return false;
            }
        }
        ctx.undo.next_room_tx_patch(redo)
    };
    if let Some((id, patch)) = room_patch {
        return match patch.as_ref() {
            sheetcore::tx::TxPatch::CellShift(cs) => {
                host.request_room_shift_replay(id, Arc::new((**cs).clone()), redo)
            }
            other => host.request_room_tx_replay(
                id,
                Arc::new(sheetcore::tx::RoomTxPatch::from(other.clone())),
                redo,
            ),
        };
    }

    let canvas_before = host.capture_local_layers(redo);
    let is_filter_meta = next_changes_table_filter || next_changes_sheet_filter;
    let filter_undo_anchor = is_filter_meta.then(|| capture_filter_viewport_anchor(host, None));
    let was_shared_only = host.only_shared_cell_edits();
    let delegated = host.is_delegated_collab_client();
    let granted_ranges = undo_grants(host);
    let range_allowed = |sid: u64, pr: &sheetcore::protection::ProtectedRange| -> bool {
        !pr.has_password()
            || granted_ranges
                .iter()
                .any(|(g_sid, g_pr)| *g_sid == sid && g_pr == pr)
    };

    let (
        applied,
        undo_entry_id,
        adv_before_by_sheet,
        prev_sheet_id,
        was_shared_or_outbox,
        layout_ok_before_by_sheet,
        record_meta_before_by_sheet,
        meta_sync,
        mut meta_recalc,
        permutation,
        style_only,
        pivot_undo_snapshot,
    ) = {
        let ctx = host.ctx_mut();
        let was_shared_or_outbox = was_shared_only
            || crate::collab_session::doc_only_shared_or_pending_outbox_edits(
                ctx.doc_uid,
                *ctx.doc_gen,
                ctx.wb,
                ctx.net,
                ctx.collab,
            );
        let changes_dv = ctx.undo.next_changes_pasted_validation(redo);
        if changes_dv && (ctx.net.is_some() || ctx.collab.room_lost) {
            drop(ctx);
            host.set_status_level(
                crate::app_state::StatusLevel::Warn,
                "协作会话暂不支持同步数据验证，请在本地副本中撤销或重做".into(),
            );
            return false;
        }
        let changes_cf = ctx.undo.next_changes_conditional_formats(redo);
        if changes_cf && (ctx.net.is_some() || ctx.collab.room_lost) {
            *ctx.status =
                "此条条件格式历史来自本地编辑，尚无主持人事务记录，请在本地副本中撤销或重做".into();
            return false;
        }
        let moves_references = ctx.undo.next_moves_references(redo);
        if moves_references && ctx.net.is_some() {
            *ctx.status =
                "此条名称或图表引用历史来自本地剪切，尚无主持人事务记录，请在本地副本中撤销或重做"
                    .into();
            return false;
        }
        let structural_flag = if redo {
            ctx.undo.redo_is_structure()
        } else {
            ctx.undo.undo_is_structure()
        };
        let cell_shift = ctx.undo.next_is_cell_shift(redo);
        let is_pivot = ctx.undo.next_is_pivot(redo);
        if ctx.net.is_some() && structural_flag && !is_pivot {
            drop(ctx);
            host.set_status_level(
                crate::app_state::StatusLevel::Warn,
                "协作期间不能撤销或重做整表结构，请先断开协作".into(),
            );
            return false;
        }
        // Atomic sheet/workbook protection check BEFORE mutating or popping ANY history entry
        // (covers offline & collab across all variants, including PivotUndoEdit, Meta, Structure, SheetTab).
        if let Err(msg) = ctx.undo.check_next_protection(ctx.wb, redo, &range_allowed) {
            *ctx.status = msg;
            return false;
        }
        let pivot_undo_snapshot = (is_pivot && (ctx.net.is_some() || ctx.collab.room_lost))
            .then(|| {
                let (lbl, edit) = ctx.undo.peek_pivot_undo(redo)?;
                let base_sheets: Vec<String> =
                    ctx.wb.sheets.iter().map(|s| s.name.clone()).collect();
                Some((lbl.to_string(), edit.clone(), base_sheets))
            })
            .flatten();
        // Multi-peer / offline safety: `PivotUndoEdit::apply` replaces the whole `wb.pivots`
        // list and removes/inserts sheets by index.
        // Pre-validate that current workbook pivot state & sheet layout still match the
        // undo/redo precondition before mutating `wb` or popping undo history.
        if let Some((_, ref edit, _)) = pivot_undo_snapshot {
            let expected_models = if redo {
                &edit.pivots_before
            } else {
                &edit.pivots_after
            };
            // A save in between only re-homes package parts; that is not a peer's change.
            if !edit.rewritten_formulas_match(ctx.wb, redo) {
                *ctx.status = "引用透视表的公式已被其他成员修改，已保留当前内容和历史记录".into();
                return false;
            }
            let pivots_ok = sheetcore::pivot_sync::pivot_definitions_match(
                expected_models,
                ctx.wb,
                &edit.inserted_sheets,
            );
            let sheets_ok = if !edit.inserted_sheets.is_empty() {
                let structure_locked = ctx
                    .wb
                    .protection
                    .as_ref()
                    .is_some_and(|p| p.lock_structure);
                if structure_locked {
                    false
                } else if !redo {
                    edit.inserted_sheets.len() < ctx.wb.sheets.len()
                        && edit.inserted_sheets.iter().all(|(idx, sh)| {
                            ctx.wb.sheets.get(*idx).is_some_and(|cur| {
                                use sheetcore::pivot_sync::pivot_sheet_removal_digest;
                                cur.identity == sh.identity
                                    && pivot_sheet_removal_digest(ctx.wb, *idx, sh).is_some_and(
                                        |expected| {
                                            pivot_sheet_removal_digest(ctx.wb, *idx, cur)
                                                == Some(expected)
                                        },
                                    )
                            })
                        })
                        && !edit.undo_strands_readers(ctx.wb)
                } else {
                    let mut sim: Vec<String> = ctx
                        .wb
                        .sheets
                        .iter()
                        .map(|s| s.name.to_ascii_lowercase())
                        .collect();
                    let mut ok = true;
                    for (idx, sh) in &edit.inserted_sheets {
                        let lower = sh.name.to_ascii_lowercase();
                        if *idx > sim.len() || sim.contains(&lower) {
                            ok = false;
                            break;
                        }
                        sim.insert(*idx, lower);
                    }
                    ok
                }
            } else {
                edit.target_sheet < ctx.wb.sheets.len()
                    && edit.deltas.iter().all(|d| d.sheet < ctx.wb.sheets.len())
            };
            let prot_ok = if edit.inserted_sheets.is_empty() {
                let mut touched_sheets = BTreeSet::new();
                touched_sheets.insert(edit.target_sheet);
                for d in &edit.deltas {
                    touched_sheets.insert(d.sheet);
                }
                touched_sheets.into_iter().all(|si| {
                    ctx.wb.sheets.get(si).is_none_or(|sh| {
                        sh.protection
                            .as_ref()
                            .is_none_or(|p| p.can(ProtOp::PivotTables))
                    })
                })
            } else {
                true
            };
            // Replaying writes the recorded rules, so a peer's change to them must not be lost.
            let rules = edit
                .relocation
                .as_ref()
                .map_or_else(Vec::new, |m| m.references.portable_rules(ctx.wb, redo));
            let rules_ok = rules
                .iter()
                .all(|r| ctx.wb.sheets.get(r.sheet).is_some_and(|sh| r.matches(sh)));
            if (edit
                .deltas
                .iter()
                .any(|d| d.dynamic.is_some_and(|(a, b)| a || b))
                || edit
                    .inserted_sheets
                    .iter()
                    .any(|(_, sh)| !sh.dynamic_formula_declarations().is_empty()))
                && crate::collab_session::drops_pivot_dynamic(ctx.net, ctx.collab.room_lost)
            {
                *ctx.status = crate::net::PIVOT_DYNAMIC_NEEDS_UPGRADE.into();
                return false;
            }
            if !rules.is_empty()
                && crate::collab_session::drops_moved_rules(ctx.net, ctx.collab.room_lost)
            {
                *ctx.status = crate::net::MOVED_RULES_NEED_UPGRADE.into();
                return false;
            }
            if !pivots_ok || !sheets_ok || !prot_ok || !rules_ok {
                *ctx.status = format!(
                    "无法{}透视表操作：工作表或透视表已由其他成员更新，已保留当前内容和历史记录",
                    if redo { "重做" } else { "撤销" }
                );
                return false;
            }
        }
        // Transient collaborative edit-lock pre-check BEFORE popping or stripping any history entry:
        // if another peer temporarily holds an edit lock on an affected cell, refuse cleanly and
        // leave the entry intact on its original stack so the user can retry once the lock clears.
        let site = ctx.net.map(|n| n.site);
        let my_site = site.unwrap_or(0);
        if let Some(net_ref) = ctx.net {
            let locks = &ctx.collab.locks;
            let lock_hit = ctx.undo.next_transient_lock_conflict_in(
                ctx.wb,
                redo,
                |sheet, row, col| {
                    locks.is_locked_by_other(sheet, row, col, my_site)
                        || net_ref.host_lock_conflict_cells(sheet, &[(row, col)]).is_some()
                },
                |sheet, rect| {
                    if let Some((_, _, r, c)) = net_ref.host_lock_conflict_rect(sheet, rect) {
                        return Some((r, c));
                    }
                    locks.iter().find_map(|((si, r, c), _)| {
                        (si == sheet
                            && (rect.0..=rect.2).contains(&r)
                            && (rect.1..=rect.3).contains(&c)
                            && locks.is_locked_by_other(si, r, c, my_site))
                        .then_some((r, c))
                    })
                },
            );
            if let Some((si, r, c)) = lock_hit {
                let verb = if redo { "重做" } else { "撤销" };
                *ctx.status = if let Some((holder_site, holder_name, lr, lc)) =
                    net_ref.host_lock_conflict_cells(si, &[(r, c)])
                {
                    if holder_site == 0 {
                        format!("{holder_name}，无法{verb}，已保留历史记录")
                    } else {
                        format!(
                            "{holder_name} 正在编辑 {}，无法{verb}，已保留历史记录",
                            sheetcore::cell_name(lr, lc)
                        )
                    }
                } else {
                    format!(
                        "其他成员正在编辑 {}，无法{verb}，已保留历史记录",
                        sheetcore::cell_name(r, c)
                    )
                };
                return false;
            }
        }
        // Keep the normal protection and lease checks above. A plain cell broadcast would
        // restore the text on all peers but its character formatting on just one of them.
        if (ctx.net.is_some() || ctx.collab.room_lost) && ctx.undo.next_gives_runs(redo) {
            drop(ctx);
            return host.replay_runs_in_room(redo);
        }
        // 协作时：只回退仍然是我改成的样子的格子（永久 LWW 归属冲突；临时编辑锁已在上方原子拦截）
        let owner = ctx.collab.peer.as_ref();
        let permutation = site.and_then(|_| ctx.undo.next_sort_permutation(redo));
        // CellDelta still checks expected style and sheet identity. A style-only
        // replay must respect leases but neither claim nor rebroadcast the value.
        let style_only = site.map(|_| ctx.undo.next_style_only_cells(redo)).unwrap_or_default();
        let guard = |sheet: usize, row: u32, col: u32, _cur: &Cell| {
            site.is_none()
                || owner.is_some_and(|p| {
                    style_only.contains(&(sheet, row, col))
                        || p.cells
                            .get(&(sheet, row, col))
                            .is_none_or(|op| op.site == my_site)
                })
        };
        let undo_entry_id = if redo {
            ctx.undo.top_redo_id()
        } else {
            ctx.undo.top_undo_id()
        };
        let layout_ok_before_by_sheet: Vec<(u64, bool)> = ctx
            .wb
            .sheets
            .iter()
            .map(|sh| {
                let ok = !sh.layout_dirty
                    || ctx
                        .collab
                        .synced_layout_revs
                        .get(&(ctx.doc_uid, sh.identity))
                        .is_some_and(|&rev| rev == crate::collab_session::sheet_layout_revs(sh));
                (sh.identity, ok)
            })
            .collect();
        let record_meta_before_by_sheet: Vec<(u64, bool, bool, bool)> = ctx
            .wb
            .sheets
            .iter()
            .map(|sh| {
                let (notes_ok, rich_ok, links_ok) =
                    crate::collab_session::sheet_record_metadata_covered(
                        ctx.doc_uid,
                        sh,
                        ctx.collab,
                    );
                (sh.identity, notes_ok, rich_ok, links_ok)
            })
            .collect();
        let adv_before_by_sheet: Vec<(u64, bool)> = (0..ctx.wb.sheets.len())
            .map(|i| (ctx.wb.sheets[i].identity, ctx.wb.has_in_place_advanced_filter(i)))
            .collect();
        let prev_sheet_id = ctx.wb.sheets.get(*ctx.sheet_idx).map(|s| s.identity);
        let applied = if redo {
            ctx.undo.redo_workbook_with_access(ctx.wb, &range_allowed, guard)
        } else {
            ctx.undo.undo_workbook_with_access(ctx.wb, &range_allowed, guard)
        };
        let Some(applied) = applied else {
            *ctx.status = if changes_dv {
                "粘贴涉及的单元格或数据验证已变更，已保留历史记录".into()
            } else if changes_cf {
                "粘贴涉及的单元格或条件格式已变更，已保留历史记录".into()
            } else if moves_references {
                "剪切涉及的单元格、名称或图表引用已变更，已保留历史记录".into()
            } else if structural_flag {
                format!(
                    "无法{}结构操作：工作表或相关引用已变更，已保留当前内容和历史记录",
                    if redo { "重做" } else { "撤销" }
                )
            } else if undo_entry_id.is_some() {
                "操作涉及的内容已变更或被锁定，已保留历史记录".into()
            } else if redo {
                "没有可重做的操作".into()
            } else {
                "没有可撤销的操作".into()
            };
            return false;
        };
        if applied.merge_conflict {
            *ctx.status = format!(
                "{}：合并结构与当前表冲突或区域内有他人改动，已整体放弃（结构、内容和广播均未改动）",
                if redo { "重做" } else { "撤销" }
            );
            return false;
        }
        let atomic_refused = ctx.undo.take_atomic_refused();
        if applied.skipped > 0
            && applied.touched_count() == 0
            && applied.refresh_sizes.is_none()
            && !ctx.undo.has_pending_meta_sync()
        {
            *ctx.status = if cell_shift || atomic_refused {
                format!(
                    "关联单元格已更改或被锁定，无法整体{}，已保留历史记录",
                    if redo { "重做" } else { "撤销" }
                )
            } else {
                format!("{}：{} 格已被其他用户修改，已跳过", applied.label, applied.skipped)
            };
            return false;
        }
        // 刷新类动作撤销/重做时把外源源尺寸一起还原
        if let Some(sizes) = &applied.refresh_sizes {
            for (name, rows, cols) in sizes {
                if let Some(src) = ctx.wb.sources.iter_mut().find(|s| &s.name == name) {
                    src.rows = *rows;
                    src.cols = *cols;
                }
            }
        }
        let filter_adv_explicit = ctx.undo.take_filter_adv_explicit();
        let meta_sync = ctx.undo.take_meta_sync();
        if !filter_adv_explicit {
            for (si, kind) in &meta_sync {
                if matches!(
                    kind,
                    SheetMetaKind::SheetFilter { .. }
                        | SheetMetaKind::TableFilter { .. }
                        | SheetMetaKind::AutoFilter { .. }
                ) {
                    ctx.wb.sync_in_place_advanced_filter_flag(*si);
                }
            }
        }
        let meta_recalc = ctx.undo.take_needs_recalc();
        (
            applied,
            undo_entry_id,
            adv_before_by_sheet,
            prev_sheet_id,
            was_shared_or_outbox,
            layout_ok_before_by_sheet,
            record_meta_before_by_sheet,
            meta_sync,
            meta_recalc,
            permutation,
            style_only,
            pivot_undo_snapshot,
        )
    };

    if let Some(eid) = undo_entry_id {
        if redo {
            host.audit_on_redo(eid);
        } else {
            host.audit_on_undo(eid);
        }
    }
    if let Some(before) = canvas_before {
        host.reconcile_local_layers(before);
    }
    host.audit_note_undo_applied(&applied);

    // 回到出事的格（先恢复工作表索引与选区，再由共享后处理统一刷新透视侧栏与缓存）
    let (sheet, row, col) = applied.focus;
    enum FocusSwitch {
        Switch(usize),
        SameIdentity(usize),
        Reload {
            target: usize,
            save_prev_id: Option<u64>,
        },
        None,
    }
    let switch = {
        let ctx = host.ctx_mut();
        let target = sheet.min(ctx.wb.sheets.len().saturating_sub(1));
        let cur_sheet_id = ctx.wb.sheets.get(target).map(|s| s.identity);
        let idx_still_prev = prev_sheet_id.is_some()
            && ctx.wb.sheets.get(*ctx.sheet_idx).map(|s| s.identity) == prev_sheet_id;
        if idx_still_prev {
            if target != *ctx.sheet_idx {
                FocusSwitch::Switch(target)
            } else {
                FocusSwitch::None
            }
        } else if prev_sheet_id.is_some() && cur_sheet_id == prev_sheet_id {
            FocusSwitch::SameIdentity(target)
        } else {
            let save_prev_id = prev_sheet_id
                .filter(|&prev_id| ctx.wb.sheets.iter().any(|s| s.identity == prev_id));
            FocusSwitch::Reload {
                target,
                save_prev_id,
            }
        }
    };
    match switch {
        FocusSwitch::Switch(target) => {
            switch_sheet_view(host, target);
        }
        FocusSwitch::SameIdentity(target) => {
            host.remap_canvas_sheet(Some(target));
            *host.ctx_mut().sheet_idx = target;
        }
        FocusSwitch::Reload {
            target,
            save_prev_id,
        } => {
            if let Some(prev_id) = save_prev_id {
                remember_sheet_view_for(host, prev_id);
            }
            host.drop_merge_confirmation();
            load_replaced_sheet_view(host, target);
        }
        FocusSwitch::None => {}
    }

    let filter_undo_range = is_filter_meta
        .then(|| {
            meta_sync.iter().find_map(|(_, kind)| match kind {
                SheetMetaKind::TableFilter { range, .. } => Some(*range),
                SheetMetaKind::SheetFilter { before, after, .. } => {
                    after.as_deref().or(before.as_deref()).map(|f| f.range())
                }
                SheetMetaKind::AutoFilter { range } => *range,
                _ => None,
            })
        })
        .flatten();
    let keep_sel_for_filter_undo = is_filter_meta && matches!(switch, FocusSwitch::None);

    let need_filter_recalc = {
        let ctx = host.ctx_mut();
        if !keep_sel_for_filter_undo {
            // 目标表自己的多选区不能带进这次撤销的落点；否则后续清除/格式会误伤远端区域。
            ctx.view.extra_sel.clear();
            ctx.view.bump_extra_sel_rev();
            *ctx.sel = (row, col);
            *ctx.sel_end = (row, col);
            *ctx.nav_rect = None;
        }
        let had_adv_before = ctx
            .wb
            .sheets
            .get(sheet)
            .is_some_and(|sh| {
                adv_before_by_sheet
                    .iter()
                    .any(|&(id, had)| id == sh.identity && had)
            });
        let need = applied.touched_count() > 0
            && !had_adv_before
            && ctx.wb.sheets.get(sheet).is_some_and(|sh| {
                !sh.has_active_in_place_advanced_filter()
                    && (next_needs_filter_recalc || !sh.tables.is_empty())
                    && sh.filters().any(|f| f.has_any_active())
                    // 结构快照已恢复高级筛选与表格筛选的并集，单独重算表格会丢失前者。
                    && !(applied.structural && applied.coord_changed && ctx.wb.has_in_place_advanced_filter(sheet))
            });
        if need && !had_adv_before {
            meta_recalc |= ctx.wb.refresh_table_filter_rows_for_undo(sheet);
        }
        need
    };
    if need_filter_recalc {
        host.recalc_filter_hidden_on(sheet);
    }

    // 重算受影响格子（纯行高/列宽调整或纯样式撤销无公式与数值变化，无需重算整簿）并走统一后处理
    let pure_size_undo = applied.structural
        && applied.touched_count() == 0
        && !meta_recalc
        && (applied.label == "自动调整列宽" || applied.label == "自动调整行高");
    let pure_style_undo = applied.style_only && !applied.structural && !meta_recalc;
    let (recalc_scope, invalidate_deps) = if pure_size_undo {
        (RecalcScope::None, false)
    } else if applied.structural || meta_recalc {
        (RecalcScope::Full, true)
    } else if pure_style_undo {
        if host.ctx_mut().wb.precision_as_displayed {
            (RecalcScope::Full, true)
        } else {
            (RecalcScope::None, false)
        }
    } else if let Some((sh, journal)) = &applied.recalc_journal {
        if journal.is_empty() {
            if host.ctx_mut().wb.precision_as_displayed {
                (RecalcScope::Full, true)
            } else {
                (RecalcScope::None, false)
            }
        } else if journal.len() <= crate::recalc_sched::INCREMENTAL_RECALC_MAX_KEYS {
            let keys: Vec<_> = journal.iter().map(|k| (*sh, k.row, k.col)).collect();
            (RecalcScope::Cells(keys), false)
        } else {
            (RecalcScope::Full, true)
        }
    } else if applied.touched.len() == applied.touched_count()
        && applied.touched.len() <= crate::recalc_sched::INCREMENTAL_RECALC_MAX_KEYS
    {
        let mut keys = applied.touched.clone();
        keys.sort_unstable();
        keys.dedup();
        (RecalcScope::Cells(keys), false)
    } else {
        (RecalcScope::Full, true)
    };
    let recalc_scope = if !applied.merge_changes.is_empty() && {
        let ctx = host.ctx_mut();
        crate::tx_exec::merge_needs_calculation(
            ctx.wb,
            ctx.calc,
            applied
                .merge_changes
                .iter()
                .map(|&(si, rect, _)| (si, rect)),
        )
    } {
        RecalcScope::Full
    } else if applied.style_only
        || !applied.style_changes.is_empty()
        || applied.recalc_journal.is_some()
    {
        let ctx = host.ctx_mut();
        crate::tx_exec::with_style_readers(ctx.wb, ctx.calc, recalc_scope)
    } else {
        recalc_scope
    };
    let invalidate_deps = invalidate_deps || matches!(recalc_scope, RecalcScope::Full);
    host.finish_post_mutation_effects(&recalc_scope, invalidate_deps, true, true, None);
    if let Some(eid) = undo_entry_id {
        host.replay_external_ref_history(eid, redo);
    }

    // 协作广播
    if let Some((pivot_label, pivot_edit, base_sheets)) = pivot_undo_snapshot {
        let patch = {
            let ctx = host.ctx_mut();
            sheetcore::pivot_sync::PivotSyncPatch::from_undo_edit(
                &pivot_label,
                &pivot_edit,
                ctx.wb,
                redo,
            )
        };
        host.broadcast_pivot_sync(patch, base_sheets, was_shared_only);
        let ctx = host.ctx_mut();
        crate::collab_session::mark_sent_pivot_widths(ctx.doc_uid, ctx.wb, ctx.collab, |id| {
            layout_ok_before_by_sheet
                .iter()
                .find(|&&(sheet, _)| sheet == id)
                .is_none_or(|&(_, ok)| ok)
        });
    } else {
        let peer_clock_before = host
            .ctx_mut()
            .collab
            .peer
            .as_ref()
            .map_or(0, |p| p.clock);
        let mut all_meta_sent = true;
        let mut any_meta_sent = false;
        // No additions here. A removed CSE must leave the receiver's registry
        // before either an ordinary formula or a literal can occupy its range.
        let (retired, meta_sync): (Vec<_>, Vec<_>) = meta_sync.into_iter()
            .partition(|(_, kind)| kind.retires_arrays_before_cells());
        for (sheet, kind) in retired {
            let ctx = host.ctx_mut();
            if ctx.net.is_some_and(|net| {
                ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net, sheet, kind.clone())
            }) {
                any_meta_sent = true;
                host.mark_peer_eq_meta_synced(sheet, &kind, true);
            } else {
                all_meta_sent = false;
            }
        }
        let mut used_sort_perm = false;
        let had_direct_broadcast = !applied.touched.is_empty()
            || !applied.style_changes.is_empty()
            || !applied.merge_changes.is_empty();
        if applied.skipped == 0
            && let Some(order) = permutation
        {
            let sheet = applied.focus.0;
            let styles: HashSet<_> = applied.style_changes.iter().copied().collect();
            let mut keys = applied.touched.clone();
            if order.1 {
                keys.sort_unstable_by_key(|&(_, r, c)| (c, r));
            } else {
                keys.sort_unstable();
            }
            let cells: Vec<(u32, u32, bool)> = keys
                .iter()
                .map(|k| (k.1, k.2, styles.contains(k)))
                .collect();
            if let Some(ts) = host.broadcast_line_permutation(sheet, order, cells) {
                used_sort_perm = true;
                host.ctx_mut().undo.track_sort(ts, Some(redo));
            }
        } else {
            if style_only.is_empty() {
                host.broadcast_cells(&applied.touched);
            } else {
                let inputs: Vec<_> = applied.touched.iter().copied()
                    .filter(|key| !style_only.contains(key)).collect();
                host.broadcast_cells(&inputs);
            }
            let changed_styles = if applied.structural {
                &applied.touched
            } else {
                &applied.style_changes
            };
            host.broadcast_cell_styles(changed_styles);
        }
        {
            let ctx = host.ctx_mut();
            if let Some(net) = ctx.net {
                // 合并结构与工作表元数据撤销也要同步；避免对端留下旧轮廓或旧列宽/批注/筛选。
                for (sheet, rect, on) in applied.merge_changes.iter() {
                    net.broadcast_merge(*sheet, *rect, *on);
                }
            }
        }
        let mut any_layout_meta_sent = false;
        for (sheet, kind) in meta_sync {
            if matches!(&kind, SheetMetaKind::CalcSettings { .. }) {
                let ctx = host.ctx_mut();
                ctx.calc.manual_calc = ctx.wb.calc_manual;
            }
            let is_sheet_filter = matches!(&kind, SheetMetaKind::SheetFilter { .. });
            let is_peer_eq = kind.is_peer_eq_meta() || matches!(&kind, SheetMetaKind::Freeze(_));
            let is_layout_meta = matches!(
                &kind,
                SheetMetaKind::ColWidths(_)
                    | SheetMetaKind::RowHeights(_)
                    | SheetMetaKind::RowHeightsAuto(_)
                    | SheetMetaKind::HiddenRows(_)
                    | SheetMetaKind::HiddenCols(_)
            );
            let is_note_meta = matches!(
                &kind,
                SheetMetaKind::Note { .. }
                    | SheetMetaKind::Thread { .. }
                    | SheetMetaKind::ThreadChange { .. }
                    | SheetMetaKind::ThreadReply { .. }
                    | SheetMetaKind::ThreadResolve { .. }
            );
            let is_hyperlink_meta = matches!(&kind, SheetMetaKind::Hyperlink { .. });
            let table = match &kind {
                SheetMetaKind::TableFilter { name, range, .. } => Some((name.clone(), *range)),
                _ => None,
            };
            let kind_for_mark = is_peer_eq.then(|| kind.clone());
            let ctx = host.ctx_mut();
            let kind = match kind {
                SheetMetaKind::RowHeights(items) => {
                    if let Some(sh) = ctx.wb.sheets.get(sheet) {
                        SheetMetaKind::RowHeightsAuto(
                            items
                                .into_iter()
                                .map(|(r, h)| (r, h, sh.auto_row_heights.contains(&r)))
                                .collect(),
                        )
                    } else {
                        SheetMetaKind::RowHeights(items)
                    }
                }
                other => other,
            };
            let sent = ctx.net.is_some_and(|net| {
                ctx.collab.send_ordered_sheet_meta(ctx.doc_uid, net, sheet, kind)
            });
            if sent {
                any_meta_sent = true;
                if let Some((name, range)) = table {
                    host.mark_table_filter_synced(sheet, &name, range);
                } else {
                    if is_sheet_filter {
                        host.mark_sheet_filter_synced(sheet);
                    }
                    if is_layout_meta {
                        any_layout_meta_sent = true;
                        let ctx = host.ctx_mut();
                        if let Some(sh) = ctx.wb.sheets.get(sheet) {
                            let layout_ok_before = layout_ok_before_by_sheet
                                .iter()
                                .find(|&&(id, _)| id == sh.identity)
                                .is_none_or(|&(_, ok)| ok);
                            if layout_ok_before {
                                ctx.collab.synced_layout_revs.insert(
                                    (ctx.doc_uid, sh.identity),
                                    crate::collab_session::sheet_layout_revs(sh),
                                );
                            }
                        }
                    }
                    if is_note_meta || is_hyperlink_meta {
                        let ctx = host.ctx_mut();
                        if let Some(sh) = ctx.wb.sheets.get(sheet) {
                            let (notes_ok_before, links_ok_before) = record_meta_before_by_sheet
                                .iter()
                                .find(|&&(id, _, _, _)| id == sh.identity)
                                .map_or((true, true), |&(_, n, _, l)| (n, l));
                            if is_note_meta {
                                crate::collab_session::mark_sheet_notes_synced(
                                    ctx.doc_uid,
                                    sh,
                                    ctx.collab,
                                    notes_ok_before,
                                );
                            }
                            if is_hyperlink_meta {
                                crate::collab_session::mark_sheet_hyperlinks_synced(
                                    ctx.doc_uid,
                                    sh,
                                    ctx.collab,
                                    links_ok_before,
                                );
                            }
                        }
                    }
                    if let Some(ref k) = kind_for_mark {
                        let layout_ok_before = {
                            let ctx = host.ctx_mut();
                            ctx.wb.sheets.get(sheet).is_some_and(|sh| {
                                layout_ok_before_by_sheet
                                    .iter()
                                    .find(|&&(id, _)| id == sh.identity)
                                    .is_none_or(|&(_, ok)| ok)
                            })
                        };
                        host.mark_peer_eq_meta_synced(sheet, k, layout_ok_before);
                    }
                }
            } else {
                all_meta_sent = false;
            }
        }
        {
            let ctx = host.ctx_mut();
            let peer_clock_after = ctx.collab.peer.as_ref().map_or(0, |p| p.clock);
            let sent_cell_ops = !used_sort_perm && peer_clock_after > peer_clock_before;
            let structural_ok = !applied.structural || (pure_size_undo && any_layout_meta_sent);
            if was_shared_or_outbox
                && all_meta_sent
                && structural_ok
                && applied.refresh_sizes.is_none()
                && (had_direct_broadcast || any_meta_sent)
                && ctx.tasks.saving.is_none()
                && (delegated || ctx.wb.path.is_none())
            {
                let _ = crate::collab_session::certify_delegated_edit(
                    ctx.doc_uid,
                    *ctx.doc_gen,
                    ctx.net,
                    ctx.collab,
                    sent_cell_ops,
                );
            }
        }
    }
    if let Some(anchor) = filter_undo_anchor {
        if keep_sel_for_filter_undo {
            reanchor_viewport_after_filter_change(host, anchor, filter_undo_range);
        } else {
            guard_switched_sheet_after_filter_undo(host, filter_undo_range);
        }
    } else {
        ensure_visible(host);
    }
    let ctx = host.ctx_mut();
    *ctx.status = if redo {
        format!("重做：{}", applied.label)
    } else {
        format!("撤销：{}", applied.label)
    };
    if applied.skipped > 0 {
        ctx.status.push_str(&format!(
            "（{} 格已被其他用户修改，已跳过）",
            applied.skipped
        ));
    }
    applied.skipped == 0
}

// ============================================================================
// 12. Sheet View Switching, Axis/Header Selection & Grid Navigation
// ============================================================================

/// 已用区域的右下角
pub(crate) fn used_end(wb: &Workbook, sheet_idx: usize) -> (u32, u32) {
    wb.sheet(sheet_idx)
        .used_bounds()
        .map_or((0, 0), |(_, _, last_row, last_col)| (last_row, last_col))
}

/// 从任意起点 `(r, c)` 执行 Ctrl+方向跳边（支持 Ctrl+Shift+方向从 `sel_end` 扩选）。
pub(crate) fn jump_edge_from(
    wb: &Workbook,
    sheet_idx: usize,
    cols: &Axis,
    rows: &Axis,
    from: (u32, u32),
    dr: i64,
    dc: i64,
) -> (u32, u32) {
    let sheet = wb.sheet(sheet_idx);
    let (mut r, mut c) = from;
    let occupied =
        |rr: u32, cc: u32| -> bool { sheet.get_view(rr, cc).is_some_and(|x| !x.is_blank()) };

    if dr != 0 {
        let down = dr > 0;
        let next1 = if down {
            (r < 1_048_575)
                .then(|| rows.next_visible(r + 1).filter(|&i| i <= 1_048_575))
                .flatten()
        } else {
            axis_prev_visible(rows, r)
        };
        if let Some(n1) = next1 {
            if occupied(r, c) && occupied(n1, c) {
                if down {
                    let mut cells = sheet
                        .iter_rect_views((n1, c, 1_048_575, c))
                        .filter(|(_, cell)| !cell.is_blank())
                        .peekable();
                    let mut last = n1;
                    for vr in rows.visible_indices(n1..1_048_576) {
                        while cells.peek().is_some_and(|(k, _)| k.row < vr) {
                            cells.next();
                        }
                        if cells.peek().is_some_and(|(k, _)| k.row == vr) {
                            last = vr;
                            cells.next();
                        } else {
                            break;
                        }
                    }
                    r = last;
                } else {
                    let mut cur = n1;
                    while let Some(prev) = axis_prev_visible(rows, cur) {
                        if occupied(prev, c) {
                            cur = prev;
                        } else {
                            break;
                        }
                    }
                    r = cur;
                }
            } else if down {
                r = sheet
                    .iter_rect_views((n1, c, 1_048_575, c))
                    .find(|(k, cell)| !cell.is_blank() && rows.size(k.row) > 0.0)
                    .map(|(k, _)| k.row)
                    .unwrap_or_else(|| axis_prev_visible(rows, 1_048_576).unwrap_or(r));
            } else {
                let mut found = None;
                let mut hi = n1;
                let mut span = 256u32;
                loop {
                    let lo = hi.saturating_sub(span - 1);
                    for (k, cell) in sheet.iter_rect_views((lo, c, hi, c)) {
                        if !cell.is_blank() && rows.size(k.row) > 0.0 {
                            found = Some(k.row);
                        }
                    }
                    if found.is_some() || lo == 0 {
                        break;
                    }
                    hi = lo - 1;
                    span = span.saturating_mul(8);
                }
                r = found.unwrap_or_else(|| {
                    rows.next_visible(0)
                        .filter(|&i| i <= 1_048_575)
                        .unwrap_or(r)
                });
            }
        } else {
            r = axis_step_visible(rows, r, 1_048_575, down);
        }
    }

    if dc != 0 {
        let right = dc > 0;
        let next1 = if right {
            (c < 16_383)
                .then(|| cols.next_visible(c + 1).filter(|&i| i <= 16_383))
                .flatten()
        } else {
            axis_prev_visible(cols, c)
        };
        if let Some(n1) = next1 {
            if occupied(r, c) && occupied(r, n1) {
                if right {
                    let mut cells = sheet
                        .iter_rect_views((r, n1, r, 16_383))
                        .filter(|(_, cell)| !cell.is_blank())
                        .peekable();
                    let mut last = n1;
                    for vc in cols.visible_indices(n1..16_384) {
                        while cells.peek().is_some_and(|(k, _)| k.col < vc) {
                            cells.next();
                        }
                        if cells.peek().is_some_and(|(k, _)| k.col == vc) {
                            last = vc;
                            cells.next();
                        } else {
                            break;
                        }
                    }
                    c = last;
                } else {
                    let mut cur = n1;
                    while let Some(prev) = axis_prev_visible(cols, cur) {
                        if occupied(r, prev) {
                            cur = prev;
                        } else {
                            break;
                        }
                    }
                    c = cur;
                }
            } else if right {
                c = sheet
                    .iter_rect_views((r, n1, r, 16_383))
                    .find(|(k, cell)| !cell.is_blank() && cols.size(k.col) > 0.0)
                    .map(|(k, _)| k.col)
                    .unwrap_or_else(|| axis_prev_visible(cols, 16_384).unwrap_or(c));
            } else {
                let mut found = None;
                for (k, cell) in sheet.iter_rect_views((r, 0, r, n1)) {
                    if !cell.is_blank() && cols.size(k.col) > 0.0 {
                        found = Some(k.col);
                    }
                }
                c = found.unwrap_or_else(|| {
                    cols.next_visible(0)
                        .filter(|&i| i <= 16_383)
                        .unwrap_or(c)
                });
            }
        } else {
            c = axis_step_visible(cols, c, 16_383, right);
        }
    }

    (r, c)
}

/// O(log spans) 查找 `< from` 的最近可见行/列（直接调用区间段表 `Axis::prev_visible`）。
#[inline]
pub(crate) fn axis_prev_visible(axis: &Axis, from: u32) -> Option<u32> {
    if from == 0 {
        None
    } else {
        axis.prev_visible(from - 1)
    }
}

#[inline]
pub(crate) fn axis_step_visible(axis: &Axis, from: u32, max_idx: u32, forward: bool) -> u32 {
    let clamped = from.min(max_idx);
    if forward {
        if clamped < max_idx {
            if let Some(n) = axis.next_visible(clamped + 1).filter(|&i| i <= max_idx) {
                return n;
            }
        }
        if axis.size(clamped) > 0.0 {
            return clamped;
        }
        if let Some(p) = axis_prev_visible(axis, clamped) {
            return p;
        }
    } else {
        if let Some(p) = axis_prev_visible(axis, clamped) {
            return p;
        }
        if axis.size(clamped) > 0.0 {
            return clamped;
        }
        if clamped < max_idx {
            if let Some(n) = axis.next_visible(clamped + 1).filter(|&i| i <= max_idx) {
                return n;
            }
        }
    }
    from
}

/// Shift+方向键回缩时，移动边界上任一行/列的合并块都不能切开。
/// 沿回缩方向按投影排序，一次跳过交错的合并块，避免每缩一格都重算整个闭包。
pub(crate) fn shrink_selection_edge(
    sheet: &Sheet,
    (r1, c1, r2, c2): grid::CellRect,
    axis: &Axis,
    vertical: bool,
    anchor: u32,
    origin: u32,
    mut target: u32,
) -> u32 {
    let forward = target > origin;
    if target == origin || (forward && origin >= anchor) || (!forward && origin <= anchor) {
        return target;
    }
    let (top, left, bottom, right) = if vertical {
        (target, c1, target, c2)
    } else {
        (r1, target, r2, target)
    };
    if !sheet.merges.any_overlapping_rect(top, left, bottom, right) {
        return target;
    }
    let max = if vertical { MAX_ROWS - 1 } else { MAX_COLS - 1 };
    let mut merges = sheet.merges.overlapping_rect(r1, c1, r2, c2);
    let project = |(top, left, bottom, right)| if vertical { (top, bottom) } else { (left, right) };
    merges.sort_unstable_by_key(|&rect| {
        let (lo, hi) = project(rect);
        if forward { lo } else { !hi }
    });
    for rect in merges {
        let (lo, hi) = project(rect);
        if forward && lo < target && target <= hi {
            target = axis_step_visible(axis, hi, max, true).min(anchor);
        } else if !forward && lo <= target && target < hi {
            target = axis_step_visible(axis, lo, max, false).max(anchor);
        }
        if target == anchor {
            break;
        }
    }
    target
}

pub(crate) const MAX_FREEZE_ROWS: u32 = 200;
pub(crate) const MAX_FREEZE_COLS: u32 = 50;

/// 当前视图生效的冻结行列数（页面视图下冻结关闭，与 `grid::draw_grid_contents` 保持同一真源）。
#[inline]
pub(crate) fn effective_freeze_panes(view_mode: u8, freeze: Option<(u32, u32)>) -> (u32, u32) {
    if view_mode != 0 {
        (0, 0)
    } else {
        let (fy, fx) = freeze.unwrap_or((0, 0));
        (fy.min(MAX_FREEZE_ROWS), fx.min(MAX_FREEZE_COLS))
    }
}

/// 按与 `grid::draw_grid_contents` 相同的规则计算列标总高（含列大纲轨道）。
#[inline]
pub(crate) fn effective_header_height(show_headings: bool, col_gutter_h: f32) -> f32 {
    if show_headings {
        col_gutter_h + HEAD_H
    } else {
        0.0
    }
}

/// 按与 `grid::draw_grid_contents` 相同的规则计算行号列总宽（含大行号自适应与行大纲轨道）。
#[inline]
pub(crate) fn effective_header_width(
    show_headings: bool,
    row_gutter_w: f32,
    last_vis_row: u32,
) -> f32 {
    if show_headings {
        ((last_vis_row.to_string().len() as f32) * 6.5 + 10.0).max(HEAD_W) + row_gutter_w
    } else {
        0.0
    }
}

/// 计算让正文区间 `[span_start, span_end]` 完整落在扣除冻结区后的正文视口
/// `[frozen_extent + scroll, view_extent + scroll]` 内的新滚动偏移。
///
/// 关键不变量：
/// - 只要 `span_start < frozen_extent + scroll`（目标被冻结区遮挡或在冻结区之上/左），立即对齐到冻结线后沿
///   `(span_start - frozen_extent).max(0.0)`；
/// - 当目标在视口底/右之外，若正文剩余可视区装不下目标（例如大冻结区 + 宽列/高行/合并格），
///   优先对齐目标起点到冻结线后沿，确保目标左上角绝不被冻结单元格挡住；
/// - 目标能装下时贴齐底/右沿，同时以 `align_start` 上限防御浮点舍入越过冻结线。
#[inline]
pub(crate) fn scroll_offset_for_span(
    scroll: f32,
    view_extent: f32,
    frozen_extent: f32,
    span_start: f32,
    span_end: f32,
) -> f32 {
    let scroll = scroll.max(0.0);
    let vis_start = frozen_extent + scroll;
    let vis_end = view_extent + scroll;
    let body_extent = view_extent - frozen_extent;
    let span_size = (span_end - span_start).max(0.0);
    let align_start = (span_start - frozen_extent).max(0.0);
    if span_start < vis_start {
        align_start
    } else if span_end > vis_end {
        if body_extent <= 0.0 || span_size > body_extent {
            align_start
        } else {
            (span_end - view_extent).max(0.0).min(align_start)
        }
    } else {
        scroll
    }
}

#[inline]
fn effective_data_extent(avail_extent: f32, head_extent: f32, fallback: f32) -> f32 {
    if avail_extent > head_extent {
        (avail_extent - head_extent).max(1.0)
    } else {
        fallback
    }
}

/// 让活动格留在可视范围内（列宽行高不统一，只能按实际位置算；单格选中合并单元格时按合并范围整体展示并避开冻结区）。
pub(crate) fn ensure_visible(host: &mut impl StructuralOpsHost) {
    let (sel, sel_end) = {
        let ctx = host.ctx_mut();
        (*ctx.sel, *ctx.sel_end)
    };
    if sel == sel_end
        && let Some((mr1, mc1, mr2, mc2)) = host.merge_rect_at(sel.0, sel.1)
    {
        ensure_row_span_visible(host, mr1, mr2);
        ensure_col_span_visible(host, mc1, mc2);
        return;
    }
    ensure_cell_visible(host, sel.0, sel.1);
}

/// 让指定单元格 `(r, c)` 留在可视范围内（Shift+方向扩选时追踪 `sel_end`）。
pub(crate) fn ensure_cell_visible(host: &mut impl StructuralOpsHost, r: u32, c: u32) {
    ensure_row_visible(host, r);
    ensure_col_visible(host, c);
}

/// 仅在纵向滚动使第 `r` 行留在可视范围内（整行 Shift 扩选时不碰水平滚动，防止跳到 XFD 列）。
pub(crate) fn ensure_row_visible(host: &mut impl StructuralOpsHost, r: u32) {
    ensure_row_span_visible(host, r, r);
}

fn page_geo_for_view(
    host: &mut impl StructuralOpsHost,
    cols: &Axis,
    rows: &Axis,
) -> Option<Arc<crate::PageGeo>> {
    let view_mode = host.ctx_mut().view.view_mode;
    if view_mode == 0 {
        return None;
    }
    if let Some(cached) = host.cached_page_geometry(cols, rows) {
        return Some(cached);
    }
    let ctx = host.ctx_mut();
    let sh = ctx.wb.sheet(*ctx.sheet_idx);
    crate::PageGeo::compute(sh, cols, rows, ctx.view.view_mode, ctx.view.zoom).map(Arc::new)
}

fn ensure_row_span_visible(host: &mut impl StructuralOpsHost, r1: u32, r2: u32) {
    let (cols, rows) = host.view_axes();
    let outline = outline_groups(host);
    let page = page_geo_for_view(host, &cols, &rows);
    let ctx = host.ctx_mut();
    *ctx.scroll_target = None;
    let sh = ctx.wb.sheet(*ctx.sheet_idx);
    let (fy, _) = effective_freeze_panes(ctx.view.view_mode, sh.freeze);
    if fy > 0 && r1 < fy {
        return;
    }
    let om = grid::OutlineMetrics::from_sheet(ctx.view.show_headings, sh.outline_symbols, &outline);
    let head_h = effective_header_height(ctx.view.show_headings, om.col_gutter_h);
    let view_h = effective_data_extent(ctx.last_view.y, head_h, 44.0);
    let (frozen_h, top, bot) = if let Some(g) = page.as_deref() {
        (
            0.0,
            g.to_page_y(rows.pos(r1)),
            g.to_page_y(rows.pos(r2)) + rows.size(r2) * g.scale,
        )
    } else {
        (rows.pos(fy), rows.pos(r1), rows.pos(r2) + rows.size(r2))
    };
    ctx.view.scroll.y = scroll_offset_for_span(ctx.view.scroll.y, view_h, frozen_h, top, bot);
}

/// 仅在横向滚动使第 `c` 列留在可视范围内（整列 Shift 扩选时不碰纵向滚动，防止跳到 1048576 行）。
pub(crate) fn ensure_col_visible(host: &mut impl StructuralOpsHost, c: u32) {
    ensure_col_span_visible(host, c, c);
}

fn ensure_col_span_visible(host: &mut impl StructuralOpsHost, c1: u32, c2: u32) {
    let (cols, rows) = host.view_axes();
    let outline = outline_groups(host);
    let page = page_geo_for_view(host, &cols, &rows);
    let ctx = host.ctx_mut();
    *ctx.scroll_target = None;
    let sh = ctx.wb.sheet(*ctx.sheet_idx);
    let (_, fx) = effective_freeze_panes(ctx.view.view_mode, sh.freeze);
    if fx > 0 && c1 < fx {
        return;
    }
    let om = grid::OutlineMetrics::from_sheet(ctx.view.show_headings, sh.outline_symbols, &outline);
    let head_h = effective_header_height(ctx.view.show_headings, om.col_gutter_h);
    let last_vis_row = if let Some(g) = page.as_deref() {
        g.row_index_at(&rows, (ctx.view.scroll.y + ctx.last_view.y - head_h).max(0.0)) + 1
    } else {
        rows.index_at((ctx.view.scroll.y + ctx.last_view.y - head_h).max(0.0)) + 1
    };
    let head_w = effective_header_width(ctx.view.show_headings, om.row_gutter_w, last_vis_row);
    let view_w = effective_data_extent(ctx.last_view.x, head_w, 64.0);
    let (frozen_w, left, right) = if let Some(g) = page.as_deref() {
        (
            0.0,
            g.to_page_x(cols.pos(c1)),
            g.to_page_x(cols.pos(c2)) + cols.size(c2) * g.scale,
        )
    } else {
        (cols.pos(fx), cols.pos(c1), cols.pos(c2) + cols.size(c2))
    };
    ctx.view.scroll.x = scroll_offset_for_span(ctx.view.scroll.x, view_w, frozen_w, left, right);
}

fn visible_body_page_rows_and_first_in_page(
    rows: &Axis,
    g: &crate::PageGeo,
    last_view_y: f32,
    head_h: f32,
    scroll_y: f32,
    fallback_row: u32,
) -> (u32, u32) {
    let view_h = effective_data_extent(last_view_y, head_h, 44.0);
    let vis_end = scroll_y + view_h;
    let start = g.row_index_at(rows, scroll_y);
    let mut first = None;
    let mut count = 0u32;
    for r in rows
        .visible_indices(start..1_048_576)
        .skip_while(|&r| g.to_page_y(rows.pos(r)) + rows.size(r) * g.scale <= scroll_y)
        .take_while(|&r| g.to_page_y(rows.pos(r)) < vis_end)
        .take(8192)
    {
        first.get_or_insert(r);
        count += 1;
    }
    (count.max(1), first.unwrap_or(fallback_row))
}

/// 当前视口实际可见的正文数据行数（扣除表头与冻结行并跳过隐藏行；含底部部分可见行）。
pub(crate) fn visible_body_page_rows(
    rows: &Axis,
    last_view_y: f32,
    head_h: f32,
    frozen_h: f32,
    fy: u32,
    scroll_y: f32,
) -> u32 {
    let view_h = effective_data_extent(last_view_y, head_h, 44.0);
    let vis_end = scroll_y + view_h;
    if frozen_h + scroll_y >= vis_end {
        return 1;
    }
    let start = rows.index_at(frozen_h + scroll_y).max(fy);
    let n = rows
        .visible_indices(start..1_048_576)
        .take_while(|&r| rows.pos(r) < vis_end)
        .take(8192)
        .count() as u32;
    n.max(1)
}

/// 当前视口首/末可见正文数据行；和活动格无关，用来按原视口边界翻页。
pub(crate) fn visible_body_page_bounds(
    rows: &Axis,
    last_view_y: f32,
    head_h: f32,
    frozen_h: f32,
    fy: u32,
    scroll_y: f32,
    fallback_row: u32,
) -> (u32, u32) {
    let view_h = effective_data_extent(last_view_y, head_h, 44.0);
    let vis_end = scroll_y + view_h;
    let start = rows.index_at(frozen_h + scroll_y).max(fy);
    let mut first = None;
    let mut last = fallback_row;
    for r in rows
        .visible_indices(start..1_048_576)
        .take_while(|&r| rows.pos(r) < vis_end)
        .take(8192)
    {
        first.get_or_insert(r);
        last = r;
    }
    (first.unwrap_or(fallback_row), last)
}

/// PageUp/PageDown：按原视口边界翻页（保留一行重叠），同时保持活动格
/// 在页内的相对位置；按住 Shift 时从 `sel_end` 沿纵向扩选（支持整行选区）。
pub(crate) fn page_move(host: &mut impl StructuralOpsHost, down: bool, extend: bool) {
    let (cols, rows) = host.view_axes();
    let outline = outline_groups(host);
    let page = page_geo_for_view(host, &cols, &rows);
    let (sel, sel_end, last_view_y, scroll_y, fy, head_h) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(*ctx.sheet_idx);
        let (fy, _) = effective_freeze_panes(ctx.view.view_mode, sh.freeze);
        let om =
            grid::OutlineMetrics::from_sheet(ctx.view.show_headings, sh.outline_symbols, &outline);
        let head_h = effective_header_height(ctx.view.show_headings, om.col_gutter_h);
        (*ctx.sel, *ctx.sel_end, ctx.last_view.y, ctx.view.scroll.y, fy, head_h)
    };
    let frozen_h = rows.pos(fy);
    let whole_cols = extend && sel.0 == 0 && sel_end.0 == MAX_ROWS - 1;
    if whole_cols {
        return;
    }
    let whole_rows = extend && sel.1 == 0 && sel_end.1 == MAX_COLS - 1;
    let (vis_rows, first) = if let Some(g) = page.as_deref() {
        visible_body_page_rows_and_first_in_page(&rows, g, last_view_y, head_h, scroll_y, sel.0)
    } else {
        let n = visible_body_page_rows(&rows, last_view_y, head_h, frozen_h, fy, scroll_y);
        let (f, _) =
            visible_body_page_bounds(&rows, last_view_y, head_h, frozen_h, fy, scroll_y, sel.0);
        (n, f)
    };
    let step = vis_rows.saturating_sub(1).max(1);
    let (mut r, c) = if extend { sel_end } else { sel };
    let mut moved = 0u32;
    for _ in 0..step {
        let nr = axis_step_visible(&rows, r, 1_048_575, down);
        if nr == r {
            break;
        }
        r = nr;
        moved += 1;
    }
    // A merge taller than the viewport can contain both the start and the
    // nominal page destination. Avoid snapping back to its anchor forever.
    if down && !extend && moved > 0
        && let Some((_, _, bottom, _)) = host.merge_rect_at(sel.0, sel.1)
        && r <= bottom
    {
        r = axis_step_visible(&rows, bottom, MAX_ROWS - 1, true);
    }
    let (r, c) = if extend { (r, c) } else { host.merge_anchor_at(r, c) };
    if extend {
        // The same closure and protection checks as Shift+Arrow, before scrolling.
        if !host.extend_selection_to((r, c)) {
            return;
        }
    } else {
        if host.sel_blocked_at(r, c) {
            host.block_selection();
            return;
        }
        let ctx = host.ctx_mut();
        *ctx.nav_rect = None;
        *ctx.sel = (r, c);
        *ctx.sel_end = (r, c);
        ctx.view.extra_sel.clear();
        ctx.view.bump_extra_sel_rev();
    }
    {
        let ctx = host.ctx_mut();
        if moved > 0 {
            // 视口首行跟着移动同样的可见行数，而不是贴着新活动格。
            let mut top = first;
            for _ in 0..moved {
                let nt = axis_step_visible(&rows, top, 1_048_575, down);
                if nt == top || (!down && nt < fy) {
                    break;
                }
                top = nt;
            }
            if let Some(g) = page.as_deref() {
                ctx.view.scroll.y = if !down && top <= g.area_r1 {
                    0.0
                } else {
                    g.to_page_y(rows.pos(top)).max(0.0)
                };
            } else {
                ctx.view.scroll.y = (rows.pos(top.max(fy)) - frozen_h).max(0.0);
            }
        }
    }
    if extend {
        if whole_rows {
            ensure_row_visible(host, r);
        } else {
            ensure_cell_visible(host, r, c);
        }
    } else {
        ensure_visible(host);
    }
}

/// UI-16：把当前表的选区/滚动/缩放存到该表的 identity 下。
pub(crate) fn remember_sheet_view(host: &mut impl StructuralOpsHost) {
    let id = {
        let ctx = host.ctx_mut();
        ctx.wb.sheets.get(*ctx.sheet_idx).map(|sh| sh.identity)
    };
    if let Some(id) = id {
        remember_sheet_view_for(host, id);
    }
}

pub(crate) fn remember_sheet_view_for(host: &mut impl StructuralOpsHost, id: u64) {
    let bounds = host.sel_rect();
    let ctx = host.ctx_mut();
    ctx.view.sheet_views.insert(
        id,
        SheetViewState {
            sel: *ctx.sel,
            sel_end: *ctx.sel_end,
            selection_bounds: (bounds != grid::normalize_cell_rect(*ctx.sel, *ctx.sel_end))
                .then_some(bounds),
            extra_sel: ctx.view.extra_sel.clone(),
            scroll: ctx.view.scroll,
            zoom: ctx.view.zoom,
            view_mode: ctx.view.view_mode,
            split_panes: ctx.view.split_panes,
            split_scroll: ctx.view.split_scroll,
        },
    );
}

/// UI-16：切到 idx 前先保存当前表视图；目标表没有记录时用新表默认视图。
pub(crate) fn switch_sheet_view(host: &mut impl StructuralOpsHost, idx: usize) -> bool {
    {
        let ctx = host.ctx_mut();
        if ctx.wb.sheets.get(idx).is_none_or(|sh| sh.hidden) {
            return false;
        }
        if idx == *ctx.sheet_idx {
            return true;
        }
    }
    if !host.finish_pending_edit() {
        return false;
    }
    host.cancel_page_setup_pick_before_sheet_switch();
    remember_sheet_view(host);
    host.drop_merge_confirmation();
    // 保留跨表格式刷（同工作簿内切换页签不应取消格式刷；切换文档时由 wb_epoch 自动失效）
    load_sheet_view(host, idx);
    leave_other_sheet_group(host);
    true
}

/// 把目标表自己的视图装回活动字段；调用方负责 sheet_idx 边界。
pub(crate) fn load_sheet_view(host: &mut impl StructuralOpsHost, idx: usize) {
    if idx != *host.ctx_mut().sheet_idx {
        host.cancel_layout_drags();
        host.clear_canvas_focus_on_sheet_switch();
    }
    restore_sheet_view(host, idx);
}

/// 删除、插入或历史回放已让原槽位指向另一张表（或越界）。先装回有效视图，
/// 再丢弃旧对象草稿；不能按普通切表路径把旧草稿提交给占用该索引的新表。
pub(crate) fn load_replaced_sheet_view(host: &mut impl StructuralOpsHost, idx: usize) {
    host.cancel_layout_drags();
    restore_sheet_view(host, idx);
    host.remap_canvas_sheet(None);
}

fn restore_sheet_view(host: &mut impl StructuralOpsHost, idx: usize) {
    let ctx = host.ctx_mut();
    *ctx.sheet_idx = idx;
    let (id, persisted_zoom, persisted_grid, persisted_head) = {
        let sh = ctx.wb.sheet(idx);
        (
            sh.identity,
            (sh.zoom_scale.clamp(10, 400) as f32) / 100.0,
            sh.show_gridlines,
            sh.show_headings,
        )
    };
    let view = ctx
        .view
        .sheet_views
        .get(&id)
        .cloned()
        .unwrap_or_else(|| SheetViewState {
            zoom: persisted_zoom,
            ..Default::default()
        });
    *ctx.sel = view.sel;
    *ctx.sel_end = view.sel_end;
    ctx.view.extra_sel = view.extra_sel;
    ctx.view.bump_extra_sel_rev();
    ctx.view.scroll = view.scroll;
    // 上一张表未走完的平滑滚动不能带到这张表继续。
    *ctx.scroll_target = None;
    ctx.view.zoom = view.zoom.clamp(0.1, 4.0);
    ctx.view.view_mode = view.view_mode;
    ctx.view.split_panes = view.split_panes;
    ctx.view.split_scroll = view.split_scroll;
    ctx.view.show_gridlines = persisted_grid;
    ctx.view.show_headings = persisted_head;
    *ctx.nav_rect = view.selection_bounds;
    *ctx.dv_open = None;
}

/// Ctrl+PageUp/PageDown：在当前文档内切换可见工作表，跳过隐藏表。
pub(crate) fn switch_sheet_relative(host: &mut impl StructuralOpsHost, delta: i32) {
    let n = host.ctx_mut().wb.sheets.len();
    if n < 2 {
        return;
    }
    host.commit_edit();
    let target = {
        let ctx = host.ctx_mut();
        let mut i = *ctx.sheet_idx as i32;
        let mut found = None;
        for _ in 0..n {
            i = (i + delta).rem_euclid(n as i32);
            if !ctx.wb.sheets[i as usize].hidden {
                found = Some(i as usize);
                break;
            }
        }
        found
    };
    if let Some(target_idx) = target
        && switch_sheet_view(host, target_idx)
    {
        let ctx = host.ctx_mut();
        *ctx.status = format!("当前工作表：{}", ctx.wb.sheet(*ctx.sheet_idx).name);
    }
}

/// 开始区域的 Tab/Enter 循环：多格选区记下原始矩形，单格不启用。
pub(crate) fn begin_nav_rect(host: &mut impl StructuralOpsHost) {
    let rect = host.sel_rect();
    let ctx = host.ctx_mut();
    if let Some((r1, c1, r2, c2)) = *ctx.nav_rect {
        if ctx.sel.0 < r1 || ctx.sel.0 > r2 || ctx.sel.1 < c1 || ctx.sel.1 > c2 {
            *ctx.nav_rect = None;
        }
    }
    if ctx.nav_rect.is_none() && (rect.0 < rect.2 || rect.1 < rect.3) {
        *ctx.nav_rect = Some(rect);
    }
}

/// Enter/Tab 的活动格推进：多格选区在区域内循环，单格跳到下一个可见行/列。
pub(crate) fn advance_active(host: &mut impl StructuralOpsHost, dr: i32, dc: i32) {
    begin_nav_rect(host);
    let nav_rect = *host.ctx_mut().nav_rect;
    if let Some((r1, c1, r2, c2)) = nav_rect {
        if dr == 0 && dc == 0 {
            return;
        }
        let (cols, rows) = host.view_axes();
        let Some(first_vis_r) = rows.next_visible(r1).filter(|&r| r <= r2) else {
            return;
        };
        let Some(first_vis_c) = cols.next_visible(c1).filter(|&c| c <= c2) else {
            return;
        };
        let last_vis_r = axis_prev_visible(&rows, r2 + 1)
            .filter(|&r| r >= r1)
            .unwrap_or(first_vis_r);
        let last_vis_c = axis_prev_visible(&cols, c2 + 1)
            .filter(|&c| c >= c1)
            .unwrap_or(first_vis_c);
        let (mut r, mut c) = *host.ctx_mut().sel;
        if r < r1 || r > r2 || c < c1 || c > c2 {
            r = r1;
            c = c1;
        }
        let start = (r, c);
        for guard in 0..20_000usize {
            if dc > 0 {
                if rows.size(r) <= 0.0 {
                    r = rows
                        .next_visible(r)
                        .filter(|&nr| nr <= r2)
                        .unwrap_or(first_vis_r);
                    c = first_vis_c;
                } else if let Some(nc) = (c < c2)
                    .then(|| cols.next_visible(c + 1).filter(|&nc| nc <= c2))
                    .flatten()
                {
                    c = nc;
                } else {
                    r = (r < r2)
                        .then(|| rows.next_visible(r + 1).filter(|&nr| nr <= r2))
                        .flatten()
                        .unwrap_or(first_vis_r);
                    c = first_vis_c;
                }
            } else if dc < 0 {
                if rows.size(r) <= 0.0 {
                    r = axis_prev_visible(&rows, r)
                        .filter(|&nr| nr >= r1)
                        .unwrap_or(last_vis_r);
                    c = last_vis_c;
                } else if let Some(nc) = axis_prev_visible(&cols, c).filter(|&nc| nc >= c1) {
                    c = nc;
                } else {
                    r = axis_prev_visible(&rows, r)
                        .filter(|&nr| nr >= r1)
                        .unwrap_or(last_vis_r);
                    c = last_vis_c;
                }
            } else if dr > 0 {
                if cols.size(c) <= 0.0 {
                    c = cols
                        .next_visible(c)
                        .filter(|&nc| nc <= c2)
                        .unwrap_or(first_vis_c);
                    r = first_vis_r;
                } else if let Some(nr) = (r < r2)
                    .then(|| rows.next_visible(r + 1).filter(|&nr| nr <= r2))
                    .flatten()
                {
                    r = nr;
                } else {
                    c = (c < c2)
                        .then(|| cols.next_visible(c + 1).filter(|&nc| nc <= c2))
                        .flatten()
                        .unwrap_or(first_vis_c);
                    r = first_vis_r;
                }
            } else if cols.size(c) <= 0.0 {
                c = axis_prev_visible(&cols, c)
                    .filter(|&nc| nc >= c1)
                    .unwrap_or(last_vis_c);
                r = last_vis_r;
            } else if let Some(nr) = axis_prev_visible(&rows, r).filter(|&nr| nr >= r1) {
                r = nr;
            } else {
                c = axis_prev_visible(&cols, c)
                    .filter(|&nc| nc >= c1)
                    .unwrap_or(last_vis_c);
                r = last_vis_r;
            }
            if !host.sel_blocked_at(r, c) && host.merge_anchor_at(r, c) == (r, c) {
                *host.ctx_mut().sel = (r, c);
                ensure_visible(host);
                return;
            }
            if guard > 0 && (r, c) == start {
                return;
            }
        }
        return;
    }
    let (cols, rows) = host.view_axes();
    let sel = *host.ctx_mut().sel;
    let cur_merge = host.merge_rect_at(sel.0, sel.1);
    let (mut nr, mut nc) = if dr != 0 {
        let base_r = match (cur_merge, dr > 0) {
            (Some((_, _, mr2, _)), true) => mr2,
            (Some((mr1, _, _, _)), false) => mr1,
            (None, _) => sel.0,
        };
        (axis_step_visible(&rows, base_r, 1_048_575, dr > 0), sel.1)
    } else if dc != 0 {
        let base_c = match (cur_merge, dc > 0) {
            (Some((_, _, _, mc2)), true) => mc2,
            (Some((_, mc1, _, _)), false) => mc1,
            (None, _) => sel.1,
        };
        (sel.0, axis_step_visible(&cols, base_c, 16_383, dc > 0))
    } else {
        return;
    };
    (nr, nc) = host.merge_anchor_at(nr, nc);
    let start = sel;
    let mut guard = 0;
    while host.sel_blocked_at(nr, nc) {
        let m = host.merge_rect_at(nr, nc);
        let next = if dr != 0 {
            let br = match (m, dr > 0) {
                (Some((_, _, mr2, _)), true) => mr2,
                (Some((mr1, _, _, _)), false) => mr1,
                (None, _) => nr,
            };
            (axis_step_visible(&rows, br, 1_048_575, dr > 0), nc)
        } else {
            let bc = match (m, dc > 0) {
                (Some((_, _, _, mc2)), true) => mc2,
                (Some((_, mc1, _, _)), false) => mc1,
                (None, _) => nc,
            };
            (nr, axis_step_visible(&cols, bc, 16_383, dc > 0))
        };
        let next = host.merge_anchor_at(next.0, next.1);
        if next == (nr, nc) || next == start || guard > 20_000 {
            host.block_selection();
            return;
        }
        nr = next.0;
        nc = next.1;
        guard += 1;
    }
    {
        let ctx = host.ctx_mut();
        *ctx.sel = (nr, nc);
        *ctx.sel_end = (nr, nc);
        ctx.view.extra_sel.clear();
        ctx.view.bump_extra_sel_rev();
    }
    ensure_visible(host);
}

/// 选区被拆得太碎、只能列出一部分时的提示，避免后续删除或复制漏掉单元格却没人知道。
pub(crate) const PARTIAL_SELECTION_MSG: &str =
    "允许选择的单元格过于分散，只选中了其中一部分，后续操作不会作用于其余单元格";

/// Ctrl+A：第一次选当前数据区域（落在透视表内时精准选中该透视表完整区域），第二次在已选整块时选全表（Excel 的两段行为）。
pub(crate) fn select_region_or_all(host: &mut impl StructuralOpsHost) {
    host.commit_edit();
    let pivot_idx = host.pivot_at_sel();
    let cur = host.sel_rect();
    let cur_extra = host.ctx_mut().view.extra_sel.clone();
    let (region, is_pivot) = {
        let ctx = host.ctx_mut();
        let pivot_rect = pivot_idx
            .map(|pi| ctx.wb.pivots[pi].rect)
            .or_else(|| {
                let sid = ctx.wb.sheet(*ctx.sheet_idx).identity;
                let (r, c) = *ctx.sel;
                ctx.wb
                    .external_pivots
                    .iter()
                    .find(|ep| {
                        ep.sheet_id == sid
                            && r >= ep.rect.0
                            && r <= ep.rect.2
                            && c >= ep.rect.1
                            && c <= ep.rect.3
                    })
                    .map(|ep| ep.rect)
            });
        let r = pivot_rect.unwrap_or_else(|| {
            sheetcore::sort_filter::current_region(
                ctx.wb.sheet(*ctx.sheet_idx),
                ctx.sel.0,
                ctx.sel.1,
            )
        });
        (r, pivot_rect.is_some())
    };
    let (r1, c1, r2, c2) = region;
    let region_blocked = host.rect_sel_blocked((r1, c1), (r2, c2));
    let (filtered_region, region_partial) = if region_blocked {
        host.filter_selectable_rects(vec![region])
    } else {
        (vec![region], false)
    };
    let already_region = if !region_blocked {
        cur == region
    } else if let Some((&first, rest)) = filtered_region.split_first() {
        cur == first && cur_extra == rest
    } else {
        true
    };
    let whole_sheet = (0, 0, 1_048_575, 16_383);
    if already_region {
        if !host.rect_sel_blocked((whole_sheet.0, whole_sheet.1), (whole_sheet.2, whole_sheet.3)) {
            let ctx = host.ctx_mut();
            ctx.view.extra_sel.clear();
            ctx.view.bump_extra_sel_rev();
            *ctx.nav_rect = None;
            *ctx.sel = (0, 0);
            *ctx.sel_end = (1_048_575, 16_383);
            ctx.view.scroll = Vec2::ZERO;
            *ctx.status = "已选择整个工作表".into();
        } else {
            let (filtered_sheet, partial) = host.filter_selectable_rects(vec![whole_sheet]);
            if let Some((&first, rest)) = filtered_sheet.split_first() {
                let ctx = host.ctx_mut();
                *ctx.sel = (first.0, first.1);
                *ctx.sel_end = (first.2, first.3);
                ctx.view.extra_sel = rest.to_vec();
                ctx.view.bump_extra_sel_rev();
                *ctx.nav_rect = None;
                *ctx.status = if partial {
                    PARTIAL_SELECTION_MSG.into()
                } else {
                    "已选择工作表中允许选择的单元格".into()
                };
                ensure_visible(host);
            } else {
                host.block_selection();
            }
        }
        return;
    }
    if let Some((&first, rest)) = filtered_region.split_first() {
        {
            let ctx = host.ctx_mut();
            *ctx.sel = (first.0, first.1);
            *ctx.sel_end = (first.2, first.3);
            ctx.view.extra_sel = rest.to_vec();
            ctx.view.bump_extra_sel_rev();
            *ctx.nav_rect = None;
            *ctx.status = if region_partial {
                PARTIAL_SELECTION_MSG.into()
            } else if region_blocked {
                "已选择当前区域中允许选择的单元格".into()
            } else if is_pivot {
                format!("已选择整个透视表 {}:{}", cell_name(r1, c1), cell_name(r2, c2))
            } else {
                format!("已选择当前区域 {}:{}", cell_name(r1, c1), cell_name(r2, c2))
            };
        }
        ensure_visible(host);
    } else {
        host.block_selection();
    }
}

pub(crate) fn select_whole_row(host: &mut impl StructuralOpsHost) {
    let (r1, _, r2, _) = host.sel_rect();
    if host.rect_sel_blocked((r1, 0), (r2, 16_383)) {
        host.block_selection();
        return;
    }
    {
        let ctx = host.ctx_mut();
        ctx.view.extra_sel.clear();
        ctx.view.bump_extra_sel_rev();
        *ctx.nav_rect = None;
        *ctx.sel = (r1, 0);
        *ctx.sel_end = (r2, 16_383);
        *ctx.status = if r1 == r2 {
            format!("已选择第 {} 行", r1 + 1)
        } else {
            format!("已选择第 {}–{} 行", r1 + 1, r2 + 1)
        };
    }
    ensure_visible(host);
}

pub(crate) fn select_whole_col(host: &mut impl StructuralOpsHost) {
    let (_, c1, _, c2) = host.sel_rect();
    if host.rect_sel_blocked((0, c1), (1_048_575, c2)) {
        host.block_selection();
        return;
    }
    {
        let ctx = host.ctx_mut();
        ctx.view.extra_sel.clear();
        ctx.view.bump_extra_sel_rev();
        *ctx.nav_rect = None;
        *ctx.sel = (0, c1);
        *ctx.sel_end = (1_048_575, c2);
        *ctx.status = if c1 == c2 {
            format!("已选择 {} 列", col_label(c1))
        } else {
            format!("已选择 {}–{} 列", col_label(c1), col_label(c2))
        };
    }
    ensure_visible(host);
}

pub(crate) fn expand_single_merge_rect(
    host: &impl StructuralOpsHost,
    wb: &Workbook,
    sheet_idx: usize,
    rect: grid::CellRect,
) -> grid::CellRect {
    if rect.0 != rect.2 || rect.1 != rect.3 {
        return rect;
    }
    let sh = wb.sheet(sheet_idx);
    if sh.merges.is_empty() {
        return rect;
    }
    if host.cf_merge_matches(sh) {
        host.cf_merge_at(rect.0, rect.1).unwrap_or(rect)
    } else {
        sh.merge_at(rect.0, rect.1).unwrap_or(rect)
    }
}

pub(crate) fn expanded_sel_rects(
    host: &impl StructuralOpsHost,
    wb: &Workbook,
    sheet_idx: usize,
) -> Vec<grid::CellRect> {
    host.sel_rects()
        .into_iter()
        .map(|r| expand_single_merge_rect(host, wb, sheet_idx, r))
        .collect()
}

/// 从多选区快照中扣除 `cut`；若扣除后为空则保持原选区不变，确保选区永不为空。
pub(crate) fn apply_deselect_from_snapshot(
    host: &mut impl StructuralOpsHost,
    before_rects: &[grid::CellRect],
    cut: grid::CellRect,
    before_sel: (u32, u32),
    before_sel_end: (u32, u32),
    before_nav_rect: Option<grid::CellRect>,
    before_extra: &[grid::CellRect],
) {
    let ctx = host.ctx_mut();
    let mut remaining = grid::subtract_rect_from_all(before_rects, cut);
    if remaining.is_empty() {
        *ctx.nav_rect = before_nav_rect;
        *ctx.sel = before_sel;
        *ctx.sel_end = before_sel_end;
        ctx.view.extra_sel = before_extra.to_vec();
        ctx.view.bump_extra_sel_rev();
        return;
    }
    if remaining.len() <= 64 {
        let mut pruned = Vec::with_capacity(remaining.len());
        for (i, &r) in remaining.iter().enumerate() {
            let redundant = remaining.iter().enumerate().any(|(j, &o)| {
                if i == j {
                    return false;
                }
                let contained = o.0 <= r.0 && o.1 <= r.1 && o.2 >= r.2 && o.3 >= r.3;
                contained && (o != r || j < i)
            });
            if !redundant {
                pruned.push(r);
            }
        }
        if !pruned.is_empty() {
            remaining = pruned;
        }
    }
    let active_idx = remaining
        .iter()
        .rposition(|&(r1, c1, r2, c2)| before_sel == (r1, c1) || before_sel == (r2, c2))
        .unwrap_or(remaining.len() - 1);
    let (r1, c1, r2, c2) = remaining.remove(active_idx);
    *ctx.nav_rect = None;
    if before_sel == (r2, c2) {
        *ctx.sel = (r2, c2);
        *ctx.sel_end = (r1, c1);
    } else {
        *ctx.sel = (r1, c1);
        *ctx.sel_end = (r2, c2);
    }
    ctx.view.extra_sel = remaining;
    ctx.view.bump_extra_sel_rev();
    if !ctx.view.extra_sel.is_empty() {
        *ctx.status = format!("已选 {} 块区域", ctx.view.extra_sel.len() + 1);
    }
}

/// 表头整行/整列选择：支持普通点击、Shift 连续扩选、Ctrl 追加与反选扣除。
pub(crate) fn select_axis_header(
    host: &mut impl StructuralOpsHost,
    index: u32,
    columns: bool,
    add: bool,
    extend: bool,
) -> bool {
    let cur_sel = *host.ctx_mut().sel;
    let (new_sel, new_end) = if extend {
        if columns {
            ((0, cur_sel.1), (MAX_ROWS - 1, index))
        } else {
            ((cur_sel.0, 0), (index, MAX_COLS - 1))
        }
    } else if columns {
        ((0, index), (MAX_ROWS - 1, index))
    } else {
        ((index, 0), (index, MAX_COLS - 1))
    };
    if host.rect_sel_blocked(new_sel, new_end) {
        host.block_selection();
        return false;
    }
    if add && !extend {
        let target = grid::normalize_cell_rect(new_sel, new_end);
        let sel_rects = host.sel_rects();
        let sel_rect = host.sel_rect();
        let (before_rects, before_sel, before_sel_end, before_nav, before_extra, previous) = {
            let ctx = host.ctx_mut();
            let si = *ctx.sheet_idx;
            let sh = ctx.wb.sheet(si);
            let expand = |rect: grid::CellRect| -> grid::CellRect {
                if rect.0 == rect.2 && rect.1 == rect.3 {
                    sh.merge_at(rect.0, rect.1).unwrap_or(rect)
                } else {
                    rect
                }
            };
            let mut before_rects = Vec::with_capacity(sel_rects.len());
            for r in sel_rects {
                before_rects.push(expand(r));
            }
            (
                before_rects,
                *ctx.sel,
                *ctx.sel_end,
                *ctx.nav_rect,
                ctx.view.extra_sel.clone(),
                expand(sel_rect),
            )
        };
        // Check cf_merge_at fallback for single-cell rects if sheet had merge cached.
        let before_rects: Vec<grid::CellRect> = before_rects
            .into_iter()
            .map(|r| {
                if r.0 == r.2 && r.1 == r.3 {
                    host.cf_merge_at(r.0, r.1).unwrap_or(r)
                } else {
                    r
                }
            })
            .collect();
        let previous = if previous.0 == previous.2 && previous.1 == previous.3 {
            host.cf_merge_at(previous.0, previous.1).unwrap_or(previous)
        } else {
            previous
        };
        if grid::rect_fully_covered_by(target, &before_rects) {
            apply_deselect_from_snapshot(
                host,
                &before_rects,
                target,
                before_sel,
                before_sel_end,
                before_nav,
                &before_extra,
            );
            return true;
        }
        let ctx = host.ctx_mut();
        if !ctx.view.extra_sel.contains(&previous) {
            ctx.view.extra_sel.push(previous);
            ctx.view.bump_extra_sel_rev();
        }
    } else if !add {
        let view = &mut host.ctx_mut().view;
        view.extra_sel.clear();
        view.bump_extra_sel_rev();
    }
    let ctx = host.ctx_mut();
    *ctx.nav_rect = None;
    *ctx.sel = new_sel;
    *ctx.sel_end = new_end;
    *ctx.status = if columns {
        let (c1, c2) = (new_sel.1.min(new_end.1), new_sel.1.max(new_end.1));
        if c1 == c2 {
            format!("已选中 {} 列", col_label(c1))
        } else {
            format!("已选中 {}–{} 列", col_label(c1), col_label(c2))
        }
    } else {
        let (r1, r2) = (new_sel.0.min(new_end.0), new_sel.0.max(new_end.0));
        if r1 == r2 {
            format!("已选中第 {} 行", r1 + 1)
        } else {
            format!("已选中第 {}–{} 行", r1 + 1, r2 + 1)
        }
    };
    true
}

pub(crate) fn axis_drag_targets(
    host: &mut impl StructuralOpsHost,
    anchor: u32,
    columns: bool,
) -> Option<HiddenIndices> {
    let (op, label) = if columns {
        (ProtOp::FormatColumns, "调整列宽")
    } else {
        (ProtOp::FormatRows, "调整行高")
    };
    if host.prot_denied(op, label) {
        return None;
    }
    let mut intervals = HiddenIndices::from_intervals(
        host.sel_rects()
            .into_iter()
            .filter_map(|(r1, c1, r2, c2)| {
                if columns && r1 == 0 && r2 == MAX_ROWS - 1 {
                    Some((c1, c2))
                } else if !columns && c1 == 0 && c2 == MAX_COLS - 1 {
                    Some((r1, r2))
                } else {
                    None
                }
            }),
    );
    if !intervals.contains(&anchor) {
        if !select_axis_header(host, anchor, columns, false, false) {
            return None;
        }
        intervals = Default::default();
        intervals.insert_range(anchor, anchor);
    }
    let ctx = host.ctx_mut();
    if ctx.net.is_some() && intervals.len() > 100_000 {
        *ctx.status = "协作模式下单次最多调整 100,000 行，请缩小选区后分批操作".into();
        return None;
    }
    Some(intervals)
}

// ============================================================================
// 13. Standalone Unit Tests (MockHost, Zero SheetApp Dependency)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::tx::WorkbookTx;

    struct MockStructuralHost {
        wb: Workbook,
        undo: UndoStack,
        sheet_idx: usize,
        sel: (u32, u32),
        sel_end: (u32, u32),
        doc_gen: u64,
        doc_uid: u64,
        wb_epoch: u64,
        tasks: DocumentTasks,
        view: DocViewState,
        calc: DocCalcState,
        collab: DocCollabState,
        status: String,
        tabs: Vec<TabSlot>,
        active_tab: usize,
        selected_sheets: BTreeSet<usize>,
        nav_rect: Option<(u32, u32, u32, u32)>,
        dv_open: Option<(u32, u32)>,
        last_view: Vec2,
        scroll_target: Option<Vec2>,
        cf_stats_gen: u64,
        invalid_gen: u64,
        outline_cache: Option<((u64, u64, u64), Arc<OutlineGroups>)>,
        sort_warn_dlg: Option<SortWarnDlg>,
        delete_sheet_confirm: Option<crate::app_state::DeleteSheetConfirm>,
        status_level: crate::app_state::StatusLevel,
        denied_ops: Vec<ProtOp>,
        meta_commits: Vec<String>,
        structure_commits: Vec<String>,
        recalc_all_count: usize,
        transferred_wbs: Vec<Workbook>,
    }

    impl MockStructuralHost {
        fn new() -> Self {
            let mut wb = Workbook::new_blank();
            wb.sheets.push(Sheet::new("Sheet2"));
            Self {
                wb,
                undo: UndoStack::new(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                doc_gen: 1,
                doc_uid: 11,
                wb_epoch: 1,
                tasks: DocumentTasks::default(),
                view: DocViewState::new_blank(),
                calc: DocCalcState::new_blank(),
                collab: DocCollabState::new_blank(),
                status: String::new(),
                tabs: vec![TabSlot::Active],
                active_tab: 0,
                selected_sheets: BTreeSet::new(),
                nav_rect: None,
                dv_open: None,
                last_view: Vec2::new(800.0, 600.0),
                scroll_target: None,
                cf_stats_gen: 0,
                invalid_gen: 0,
                outline_cache: None,
                sort_warn_dlg: None,
                delete_sheet_confirm: None,
                status_level: crate::app_state::StatusLevel::Info,
                denied_ops: Vec::new(),
                meta_commits: Vec::new(),
                structure_commits: Vec::new(),
                recalc_all_count: 0,
                transferred_wbs: Vec::new(),
            }
        }
    }

    impl StructuralOpsHost for MockStructuralHost {
        fn flush_before_ordered_change(&mut self) -> bool { true }

        fn ctx_mut(&mut self) -> StructuralOpsCtx<'_> {
            StructuralOpsCtx {
                wb: &mut self.wb,
                undo: &mut self.undo,
                sheet_idx: &mut self.sheet_idx,
                sel: &mut self.sel,
                sel_end: &mut self.sel_end,
                doc_gen: &mut self.doc_gen,
                doc_uid: self.doc_uid,
                wb_epoch: self.wb_epoch,
                tasks: &mut self.tasks,
                net: None,
                view: &mut self.view,
                calc: &mut self.calc,
                collab: &mut self.collab,
                status: &mut self.status,
                is_editing: false,
                editing_starts_with_eq: false,
                wiz_pick_active: false,
                tabs: &mut self.tabs,
                active_tab: self.active_tab,
                selected_sheets: &mut self.selected_sheets,
                nav_rect: &mut self.nav_rect,
                dv_open: &mut self.dv_open,
                last_view: self.last_view,
                scroll_target: &mut self.scroll_target,
                cf_stats_gen: &mut self.cf_stats_gen,
                invalid_gen: &mut self.invalid_gen,
                outline_cache: &mut self.outline_cache,
                sort_warn_dlg: &mut self.sort_warn_dlg,
                delete_sheet_confirm: &mut self.delete_sheet_confirm,
            }
        }

        fn sel_rect(&self) -> (u32, u32, u32, u32) {
            (
                self.sel.0.min(self.sel_end.0),
                self.sel.1.min(self.sel_end.1),
                self.sel.0.max(self.sel_end.0),
                self.sel.1.max(self.sel_end.1),
            )
        }

        fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
            let mut v = self.view.extra_sel.clone();
            v.push(self.sel_rect());
            v
        }

        fn view_axes(&self) -> (Arc<Axis>, Arc<Axis>) {
            let sh = self.wb.sheet(self.sheet_idx);
            let mut cols = sh.cols.clone();
            for &(lo, hi) in sh.hidden_cols.intervals() {
                cols.set_many((lo..=hi).map(|i| (i, 0.0)));
            }
            let mut rows = sh.rows.clone();
            for &(lo, hi) in sh.hidden_rows.intervals() {
                rows.set_many((lo..=hi).map(|i| (i, 0.0)));
            }
            for &(lo, hi) in sh.hidden_rows_user.intervals() {
                rows.set_many((lo..=hi).map(|i| (i, 0.0)));
            }
            (Arc::new(cols), Arc::new(rows))
        }

        fn cf_merge_at(&self, _r: u32, _c: u32) -> Option<(u32, u32, u32, u32)> {
            None
        }

        fn merge_rect_at(&self, r: u32, c: u32) -> Option<(u32, u32, u32, u32)> {
            self.wb.sheet(self.sheet_idx).merge_at(r, c)
        }

        fn merge_anchor_at(&self, r: u32, c: u32) -> (u32, u32) {
            self.merge_rect_at(r, c).map_or((r, c), |(r1, c1, _, _)| (r1, c1))
        }

        fn clamp_rect_to_used(&self, rect: (u32, u32, u32, u32)) -> Option<(u32, u32, u32, u32)> {
            Some(rect)
        }

        fn selected_table_sort_range(&self) -> Option<grid::CellRect> {
            None
        }

        fn edit_blocked(&mut self) -> bool {
            false
        }

        fn waiting_for_shared_snapshot(&mut self) -> bool {
            false
        }

        fn prot_denied(&mut self, op: ProtOp, what: &str) -> bool {
            if self.denied_ops.contains(&op) {
                self.status = format!("拒绝：{what}");
                true
            } else {
                false
            }
        }

        fn sel_blocked_at(&self, _r: u32, _c: u32) -> bool {
            false
        }

        fn rect_sel_blocked(&self, _a: (u32, u32), _b: (u32, u32)) -> bool {
            false
        }

        fn extend_selection_to(&mut self, target: (u32, u32)) -> bool {
            self.sel_end = target;
            self.nav_rect = None;
            true
        }

        fn block_selection(&mut self) {}

        fn write_preflight(&mut self, _keys: &[(u32, u32)], _what: &str) -> bool {
            true
        }

        fn finish_pending_edit(&mut self) -> bool {
            true
        }

        fn commit_edit(&mut self) {}

        fn switch_sheet_for_ref(&mut self, idx: usize) -> bool {
            self.sheet_idx = idx;
            true
        }

        fn drop_merge_confirmation(&mut self) {}
        fn cancel_layout_drags(&mut self) {}
        fn clear_canvas_focus_on_sheet_switch(&mut self) {}
        fn remap_canvas_sheet(&mut self, _new_idx: Option<usize>) {}
        fn clear_internal_clip(&mut self) {}
        fn clear_notice_tag(&mut self, _tag: &str) {}
        fn set_status_level(&mut self, level: crate::app_state::StatusLevel, msg: String) {
            self.status_level = level;
            self.status = msg;
        }

        fn pivot_at_sel(&self) -> Option<usize> {
            None
        }

        fn cell_in_any_pivot(&self, _sheet_idx: usize, _r: u32, _c: u32) -> bool {
            false
        }

        fn rect_overlaps_any_pivot(&self, _sheet_idx: usize, _rect: (u32, u32, u32, u32)) -> bool {
            false
        }

        fn structural_partially_slices_pivot(&self, _sheet_idx: usize, _op: &Structural) -> bool {
            false
        }

        fn structural_lease_conflict(
            &self,
            _sheet: usize,
            _op: &Structural,
        ) -> Option<(String, u32, u32)> {
            None
        }

        fn confirm_native_edit(&mut self, _action: native_edit_ui::AxisEdit) -> bool {
            false
        }

        fn only_shared_cell_edits(&self) -> bool {
            false
        }

        fn is_delegated_collab_client(&self) -> bool {
            false
        }

        fn sheet_layout_is_synced(&self, _sh: &Sheet) -> bool {
            true
        }

        fn mark_sheet_layout_synced(&mut self, _si: usize, _ok: bool) {}
        fn mark_table_filter_synced(&mut self, _sheet: usize, _name: &str, _range: (u32, u32, u32, u32)) {}
        fn mark_sheet_filter_synced(&mut self, _sheet: usize) {}
        fn visibility_scope_for_sheet(&self, _sheet: usize) -> RecalcScope {
            RecalcScope::None
        }
        fn shift_collab_coordinates(&mut self, _sheet: usize, _op: &Structural) {}

        fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<CellDelta> {
            sheetcore::undo::capture(self.wb.sheet(self.sheet_idx), self.sheet_idx, keys)
        }

        fn txn_end(&mut self, label: &str, before: Vec<CellDelta>) {
            let deltas = sheetcore::undo::finish(before, self.wb.sheet(self.sheet_idx));
            if !deltas.is_empty() {
                self.wb.dirty = true;
                self.doc_gen = self.doc_gen.wrapping_add(1);
                self.undo.push(sheetcore::undo::Action {
                    label: label.to_string(),
                    merges: None,
                    deltas,
                    focus: (self.sheet_idx, self.sel.0, self.sel.1),
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    pictures: None,
                    shapes: None,
                    refresh_sizes: None,
                });
            }
        }

        fn execute_local_tx(
            &mut self,
            intent: TxIntent,
            label: Option<String>,
            focus: (usize, u32, u32),
        ) -> Result<(u64, TxEffects), TxError> {
            self.execute_local_tx_with_recalc(intent, label, focus, None)
        }

        fn execute_local_tx_with_recalc(
            &mut self,
            intent: TxIntent,
            label: Option<String>,
            focus: (usize, u32, u32),
            _structural_recalc: Option<recalc_sched::StructuralRecalc>,
        ) -> Result<(u64, TxEffects), TxError> {
            let commit = WorkbookTx::execute_with_label(&mut self.wb, intent, label, focus)?;
            let effects = commit.effects.clone();
            let entry_id = self.undo.push_tx(commit);
            if let Some((sh, r, c)) = effects.new_focus {
                self.sheet_idx = sh.min(self.wb.sheets.len().saturating_sub(1));
                self.sel = (r, c);
                self.sel_end = (r, c);
            }
            if effects.recalc != RecalcScope::None {
                self.recalc_all_and_deps_adaptive();
            }
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            Ok((entry_id, effects))
        }

        fn apply_tx_effects(&mut self, _label: &str, _effects: &TxEffects) {
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
        }

        fn commit_meta_tx(
            &mut self,
            label: &str,
            focus: (usize, u32, u32),
            edit: MetaEdit,
            _recalc: RecalcScope,
            _invalidate_render_caches: bool,
            _sync_kinds: Vec<(usize, SheetMetaKind)>,
        ) -> u64 {
            self.meta_commits.push(label.to_string());
            self.undo.push_meta(label, focus, edit);
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.doc_gen
        }

        fn finish_post_mutation_effects(
            &mut self,
            _recalc: &RecalcScope,
            _invalidate_deps: bool,
            _invalidate_render_caches: bool,
            _clear_transient_pivot_ui: bool,
            _structural_recalc: Option<recalc_sched::StructuralRecalc>,
        ) {
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
        }

        fn execute_table_intent(
            &mut self,
            intent: sheetcore::table_sync::TableIntent,
        ) -> Result<bool, String> {
            if let Err(err) = sheetcore::table_sync::TablePatch::prepare(&self.wb, &intent) {
                if matches!(err, sheetcore::table_sync::TablePatchError::NoChange) {
                    return Ok(false);
                }
                let msg = err.message();
                self.status = msg.clone();
                return Err(msg);
            }
            let focus = (self.sheet_idx, self.sel.0, self.sel.1);
            match self.execute_local_tx(TxIntent::from_table(intent), None, focus) {
                Ok(_) => Ok(true),
                Err(TxError::NoOp) => Ok(false),
                Err(err) => {
                    let msg = err.message().to_string();
                    self.status = msg.clone();
                    Err(msg)
                }
            }
        }

        fn execute_delete_row_intervals(
            &mut self,
            sheet: usize,
            intervals: Vec<(u32, u32)>,
            label: String,
        ) -> Result<bool, String> {
            sheetcore::room_tx::DeleteRowIntervalsPatch::prepare(
                &self.wb,
                sheet,
                intervals.clone(),
                Some(label.clone()),
            )?;
            let focus = (sheet, self.sel.0, self.sel.1);
            self.execute_local_tx(
                TxIntent::from_delete_row_intervals(sheet, intervals),
                Some(label.clone()),
                focus,
            )
            .map_err(|e| e.message().to_string())?;
            self.structure_commits.push(label);
            Ok(true)
        }

        fn replay_local_image_in_room(&mut self) -> Option<bool> {
            None
        }

        fn request_room_shift_replay(
            &mut self,
            _id: u64,
            _patch: Arc<sheetcore::cell_shift_patch::CellShiftPatch>,
            _redo: bool,
        ) -> bool {
            false
        }

        fn request_room_tx_replay(
            &mut self,
            _id: u64,
            _patch: Arc<sheetcore::tx::RoomTxPatch>,
            _redo: bool,
        ) -> bool {
            false
        }

        fn request_room_axis_permute(
            &mut self,
            _sheet: usize,
            _axis: sheetcore::refs::Axis,
            _from: u32,
            _n: u32,
            _drop: u32,
        ) -> Result<bool, String> {
            Ok(false)
        }

        fn broadcast_line_permutation(
            &mut self,
            _sheet: usize,
            _order: sheetcore::data_tools::LinePermutation,
            _cells: Vec<(u32, u32, bool)>,
        ) -> Option<u64> {
            None
        }

        fn broadcast_pivot_sync(
            &mut self,
            _patch: sheetcore::pivot_sync::PivotSyncPatch,
            _base_sheet_names: Vec<String>,
            _was_shared_only: bool,
        ) {
        }

        fn broadcast_cells(&mut self, _keys: &[(usize, u32, u32)]) {}
        fn broadcast_cell_styles(&mut self, _keys: &[(usize, u32, u32)]) {}
        fn audit_on_undo(&mut self, _undone_id: u64) {}
        fn audit_on_redo(&mut self, _redone_id: u64) {}
        fn audit_note_structural(
            &mut self,
            _site: Option<u32>,
            _sheet_idx: usize,
            _op: &Structural,
            _undo_id: Option<u64>,
        ) {
        }

        fn structural_updates(
            &self,
            _sheet: usize,
            _op: &Structural,
        ) -> recalc_sched::StructuralRecalc {
            recalc_sched::StructuralRecalc::Full
        }

        fn recalc_all_and_deps_adaptive(&mut self) {
            self.recalc_all_count += 1;
            sheetcore::formula::recalc_all(&mut self.wb);
        }

        fn recalc_and_broadcast(&mut self, _keys: &[(usize, u32, u32)]) {
            sheetcore::formula::recalc_all(&mut self.wb);
        }

        fn recalc_filter_hidden_on(&mut self, _sheet_idx: usize) {}
        fn run_reorder(&mut self, _rect: (u32, u32, u32, u32), _op: data_reorder::Operation) {}
        fn open_data_dlg_with_col(&mut self, _tab: u8, _preferred_col: Option<u32>) {}

        fn prepare_cloned_sheet_objects(&self, _wb: &Workbook, sheet: &mut Sheet, _orig_name: &str) {
            sheet.renew_identity();
            sheet.edited = true;
        }

        fn commit_peer_eq_meta(
            &mut self,
            sheet: usize,
            label: &str,
            kind: sheetcore::sync::SheetMetaKind,
        ) -> Result<bool, String> {
            self.wb
                .sheet_meta_admission(sheet, &kind)
                .map_err(|e| e.to_owned())?;
            let Some(edit) = self.wb.apply_local_sheet_meta(sheet, &kind) else {
                return Ok(false);
            };
            self.meta_commits.push(label.to_string());
            if !edit.is_empty() {
                let commit = sheetcore::tx::TxCommit::from_meta(label, (sheet, 0, 0), edit);
                self.undo.push_tx(commit);
            }
            self.doc_gen = self.doc_gen.wrapping_add(1);
            Ok(true)
        }

        fn mark_peer_eq_meta_synced(
            &mut self,
            _sheet: usize,
            _kind: &sheetcore::sync::SheetMetaKind,
            _layout_ok_before: bool,
        ) {}

        fn open_transferred_workbook_in_new_tab(&mut self, new_wb: Workbook) {
            self.transferred_wbs.push(new_wb);
        }

        fn try_request_room_axis_structural(
            &mut self,
            _sheet: usize,
            _op: &Structural,
        ) -> Result<bool, String> {
            Ok(false)
        }

        fn submit_parked_tab_sheet_transfer(
            &mut self,
            _target_doc: usize,
            _patch: sheetcore::tx::SheetTabPatch,
            _pending: crate::doc_session::PendingCrossTabSheetMove,
        ) -> Result<(), String> {
            Err("mock host does not support parked collab transfer".into())
        }

        fn lock_now(&self) -> u64 {
            0
        }
    }

    #[test]
    fn hide_unhide_rows_and_cols_support_undo_and_filter_gap_guard() {
        let mut host = MockStructuralHost::new();
        set_rows_hidden_undoable(&mut host, 2, 4, true);
        assert!(host.wb.sheet(0).hidden_rows_user.contains(&3));
        assert!(host.meta_commits.contains(&"隐藏行".to_string()));

        // Undo hides
        assert!(apply_undo(&mut host, false));
        assert!(!host.wb.sheet(0).hidden_rows_user.contains(&3));

        // Redo hides, then unhide via header gap
        assert!(apply_undo(&mut host, true));
        assert!(host.wb.sheet(0).hidden_rows_user.contains(&3));
        unhide_header_gap(&mut host, false, 2, 4);
        assert!(!host.wb.sheet(0).hidden_rows_user.contains(&3));

        // Filter-hidden gap refuses manual unhide and gives clear message
        host.wb.sheet_mut(0).hidden_rows.insert_range(6, 7);
        unhide_header_gap(&mut host, false, 6, 7);
        assert!(host.wb.sheet(0).hidden_rows.contains(&6));
        assert!(host.status.contains("筛选隐藏"));

        // Column hide & unhide
        set_cols_hidden_undoable(&mut host, 1, 2, true);
        assert!(host.wb.sheet(0).hidden_cols.contains(&1));
        set_cols_hidden_undoable(&mut host, 1, 2, false);
        assert!(!host.wb.sheet(0).hidden_cols.contains(&1));
    }

    #[test]
    fn col_widths_and_row_heights_respect_protection_and_commit_meta() {
        let mut host = MockStructuralHost::new();
        apply_col_widths_undoable(&mut host, vec![(0, 140.0), (2, 200.0)], "列宽已更新".into());
        assert!((host.wb.sheet(0).cols.size(0) - 140.0).abs() < 0.01);
        assert!((host.wb.sheet(0).cols.size(2) - 200.0).abs() < 0.01);
        assert_eq!(host.status, "列宽已更新");

        host.denied_ops.push(ProtOp::FormatRows);
        apply_row_heights_undoable(&mut host, vec![(0, 48.0)], "行高已更新".into());
        assert!(host.status.contains("拒绝"));
        assert!((host.wb.sheet(0).rows.size(0) - 48.0).abs() > 1.0);
    }

    #[test]
    fn outline_group_ungroup_auto_and_toggle_detail_work_without_sheet_app() {
        let mut host = MockStructuralHost::new();
        host.sel = (1, 0);
        host.sel_end = (3, 0);
        group_selection(&mut host);
        assert_eq!(host.wb.sheet(0).row_levels.get(&2), Some(&1));
        assert_eq!(outline_groups(&mut host).max_row_level(), 1);

        toggle_detail(&mut host, true);
        assert!(host.wb.sheet(0).hidden_rows_user.contains(&2));
        toggle_detail(&mut host, false);
        assert!(!host.wb.sheet(0).hidden_rows_user.contains(&2));

        ungroup_selection(&mut host);
        assert!(host.wb.sheet(0).row_levels.is_empty());

        // Auto-outline on SUM row
        {
            let sh = host.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(2.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(3.0), formula: Some("=SUM(A1:A2)".into()) });
        }
        auto_outline(&mut host);
        assert_eq!(host.wb.sheet(0).row_levels.get(&0), Some(&1));
        assert_eq!(host.wb.sheet(0).row_levels.get(&1), Some(&1));
        clear_outline(&mut host);
        assert!(host.wb.sheet(0).row_levels.is_empty());
    }

    #[test]
    fn sheet_tab_crud_hide_move_copy_and_undo_work_end_to_end() {
        let mut host = MockStructuralHost::new();
        assert_eq!(host.wb.sheets.len(), 2);

        add_sheet(&mut host);
        assert_eq!(host.wb.sheets.len(), 3);
        assert_eq!(host.wb.sheets[2].name, "Sheet3");

        assert!(set_sheet_name(&mut host, 2, "Summary"));
        assert_eq!(host.wb.sheets[2].name, "Summary");

        assert!(move_sheet_to(&mut host, 2, 0));
        assert_eq!(host.wb.sheets[0].name, "Summary");

        assert!(copy_sheet_to(&mut host, 0, 1));
        assert_eq!(host.wb.sheets.len(), 4);
        assert_eq!(host.wb.sheets[1].name, "Summary (2)");

        // Hide active sheet switches to next visible sheet
        host.sheet_idx = 0;
        hide_current_sheet(&mut host);
        assert!(host.wb.sheets[0].is_hidden());
        assert_ne!(host.sheet_idx, 0);
        assert_eq!(sheet_list_matches(&host.wb, "Summary"), vec![1]);

        delete_sheet(&mut host, 1);
        assert_eq!(host.wb.sheets.len(), 3);
        assert!(apply_undo(&mut host, false));
        assert_eq!(host.wb.sheets.len(), 4);
    }

    #[test]
    fn insert_sheet_after_inserts_immediately_after_target_with_undo_and_guards() {
        let mut host = MockStructuralHost::new();
        host.wb.sheets[0].name = "Alpha".into();
        host.wb.sheets[1].name = "Beta".into();
        host.wb.sheets.push(Sheet::new("Gamma"));
        host.sheet_idx = 2;
        host.sel = (4, 2);
        host.sel_end = (4, 2);

        // Insert after sheet 0 (Alpha) while active sheet is Gamma (2) -> inserts at index 1.
        insert_sheet_after(&mut host, 0);
        let names = |h: &MockStructuralHost| -> Vec<String> {
            h.wb.sheets.iter().map(|s| s.name.clone()).collect()
        };
        assert_eq!(names(&host), vec!["Alpha", "Sheet4", "Beta", "Gamma"]);
        assert_eq!(host.sheet_idx, 1);
        assert_eq!(host.status, "已插入 Sheet4");

        // Undo removes index 1 and restores previous focus on Gamma (index 2, cell (4, 2)).
        assert!(apply_undo(&mut host, false));
        assert_eq!(names(&host), vec!["Alpha", "Beta", "Gamma"]);
        assert_eq!(host.sheet_idx, 2);
        assert_eq!(host.sel, (4, 2));

        // Redo re-inserts Sheet4 at index 1 and activates it.
        assert!(apply_undo(&mut host, true));
        assert_eq!(names(&host), vec!["Alpha", "Sheet4", "Beta", "Gamma"]);
        assert_eq!(host.sheet_idx, 1);

        // Insert after the last sheet appends at len.
        insert_sheet_after(&mut host, 3);
        assert_eq!(names(&host), vec!["Alpha", "Sheet4", "Beta", "Gamma", "Sheet5"]);
        assert_eq!(host.sheet_idx, 4);

        // Out-of-range target index is a clean no-op.
        let depth_before = host.undo.depth();
        insert_sheet_after(&mut host, 99);
        assert_eq!(host.wb.sheets.len(), 5);
        assert_eq!(host.undo.depth(), depth_before);

        // Workbook structure protection rejects cleanly without mutating workbook or history.
        host.wb.protection = Some(sheetcore::protection::WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        insert_sheet_after(&mut host, 0);
        assert_eq!(host.wb.sheets.len(), 5);
        assert_eq!(host.undo.depth(), depth_before);
    }

    #[test]
    fn structural_insert_delete_and_filtered_row_deletion_preserve_hidden_rows() {
        let mut host = MockStructuralHost::new();
        {
            let sh = host.wb.sheet_mut(0);
            for r in 0..5u32 {
                sh.set(r, 0, Cell { value: Value::Number(f64::from(r + 1)), formula: None });
            }
            sh.hidden_rows.insert(1);
            sh.hidden_rows.insert(3);
        }
        delete_rows_range(&mut host, 0, 4);
        // Visible rows 0, 2, 4 were deleted; hidden rows 1 (val 2) and 3 (val 4) remain!
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(2.0));
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(4.0));
        assert_eq!(host.structure_commits.len(), 1);

        // Undo restores all 5 rows in a single step
        assert!(apply_undo(&mut host, false));
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(host.wb.sheet(0).value(4, 0), Value::Number(5.0));
    }

    #[test]
    fn sheet_view_switching_and_axis_navigation_skip_hidden_rows() {
        let mut host = MockStructuralHost::new();
        host.sel = (5, 2);
        host.sel_end = (5, 2);
        host.view.zoom = 1.25;
        assert!(switch_sheet_view(&mut host, 1));
        assert_eq!(host.sheet_idx, 1);
        assert_eq!(host.sel, (0, 0));

        assert!(switch_sheet_view(&mut host, 0));
        assert_eq!(host.sel, (5, 2));
        assert!((host.view.zoom - 1.25).abs() < 0.001);

        // Hide row 6, advance_active down from (5, 2) should land on (7, 2)
        host.wb.sheet_mut(0).hidden_rows_user.insert(6);
        advance_active(&mut host, 1, 0);
        assert_eq!(host.sel, (7, 2));
    }

    #[test]
    fn make_table_and_toggle_totals_row_update_sheet_structure() {
        let mut host = MockStructuralHost::new();
        {
            let sh = host.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Item".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Amt".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("B".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(25.0), formula: None });
        }
        host.sel = (0, 0);
        host.sel_end = (2, 1);
        make_table(&mut host);
        assert_eq!(host.wb.sheet(0).tables.len(), 1);
        assert_eq!(host.wb.sheet(0).tables[0].name, "Table1");

        toggle_totals_row(&mut host, "Table1");
        assert!(host.wb.sheet(0).tables[0].totals_row);
        assert_eq!(host.wb.sheet(0).value(3, 1), Value::Number(35.0));
    }

    #[test]
    fn delete_sheet_prompts_for_non_empty_and_deletes_blank_immediately() {
        let mut host = MockStructuralHost::new();
        host.wb.sheets.push(Sheet::new("BlankSheet"));
        host.wb.sheets.push(Sheet::new("CommentSheet"));
        host.wb.sheets.push(Sheet::new("ChartSheet"));
        host.wb.sheets.push(Sheet::new("PicSheet"));

        // 1. Blank sheet deletes immediately without confirmation dialog (2 initial + 4 pushed = 6 -> 5)
        delete_sheet(&mut host, 2);
        assert!(host.delete_sheet_confirm.is_none());
        assert_eq!(host.wb.sheets.len(), 5);

        // 2. Non-empty sheet (cell data) opens confirmation dialog; cancel preserves it, confirm deletes & supports undo
        host.wb.sheet_mut(1).set(0, 0, Cell { value: Value::Number(123.0), formula: None });
        delete_sheet(&mut host, 1);
        assert_eq!(host.wb.sheets.len(), 5, "非空表未确认前不得删除");
        let dlg = host.delete_sheet_confirm.as_ref().expect("应弹出确认框");
        assert_eq!(dlg.sheet_name, "Sheet2");
        assert!(dlg.has_cells);
        assert_eq!(host.status_level, crate::app_state::StatusLevel::Warn);

        cancel_delete_sheet(&mut host);
        assert!(host.delete_sheet_confirm.is_none());
        assert_eq!(host.wb.sheets.len(), 5);

        delete_sheet(&mut host, 1);
        assert!(confirm_delete_sheet(&mut host));
        assert!(host.delete_sheet_confirm.is_none());
        assert_eq!(host.wb.sheets.len(), 4);
        assert!(apply_undo(&mut host, false), "单机模式下确认删除后应可 Ctrl+Z 撤销");
        assert_eq!(host.wb.sheets.len(), 5);

        // 3. Sheet containing only a comment requires confirmation
        host.wb.sheet_mut(2).notes.insert(
            sheetcore::model::CellRef::new(0, 0),
            sheetcore::notes::Note { r: 0, c: 0, text: "核对".into(), author: "审计".into() },
        );
        delete_sheet(&mut host, 2);
        assert!(host.delete_sheet_confirm.as_ref().is_some_and(|d| d.comment_count == 1));
        cancel_delete_sheet(&mut host);

        // 4. Sheet containing only a chart requires confirmation
        host.wb.sheet_mut(3).charts.push(sheetcore::charts::Chart::default());
        delete_sheet(&mut host, 3);
        assert!(host.delete_sheet_confirm.as_ref().is_some_and(|d| d.chart_count == 1));
        cancel_delete_sheet(&mut host);
    }

    #[test]
    fn ensure_visible_and_page_move_respect_large_frozen_panes_merges_and_headers() {
        // 1. Pure formula invariants across all branches
        // Blind spot [scroll, scroll + frozen): previously ignored, now aligns to freeze seam
        assert_eq!(scroll_offset_for_span(200.0, 600.0, 300.0, 390.0, 420.0), 90.0);
        // Scrolling back past freeze seam: previously set scroll = span_start (buried under freeze)
        assert_eq!(scroll_offset_for_span(1000.0, 600.0, 300.0, 360.0, 390.0), 60.0);
        // Partially clipped by freeze seam
        assert_eq!(scroll_offset_for_span(120.0, 600.0, 300.0, 400.0, 460.0), 100.0);
        // Normal downward scroll fits inside body (body = 300 >= 30)
        assert_eq!(scroll_offset_for_span(0.0, 600.0, 300.0, 1200.0, 1230.0), 630.0);
        // Oversized target taller than remaining body (350 > 200): align leading edge to freeze seam
        assert_eq!(scroll_offset_for_span(0.0, 600.0, 400.0, 1000.0, 1350.0), 600.0);
        // Degenerate viewport where frozen >= view: still aligns leading edge safely (non-negative)
        assert_eq!(scroll_offset_for_span(50.0, 300.0, 400.0, 500.0, 520.0), 100.0);
        // Already fully visible in body: idempotent
        assert_eq!(scroll_offset_for_span(200.0, 600.0, 300.0, 520.0, 560.0), 200.0);

        // 2. Host integration: large frozen rows & columns, merges, outline headers, headings off, page mode
        let mut host = MockStructuralHost::new();
        host.last_view = Vec2::new(800.0, 600.0);
        {
            let sh = host.wb.sheet_mut(0);
            sh.rows.set_default(20.0);
            sh.cols.set_default(80.0);
            // Large frozen header block: 10 rows (~340px tall) + 5 cols (~460px wide)
            sh.freeze = Some((10, 5));
            for r in 0..10 {
                sh.rows.set(r, 34.0);
            }
            for c in 0..5 {
                sh.cols.set(c, 92.0);
            }
            // Oversized body row & col larger than remaining body viewport
            sh.rows.set(40, 300.0);
            sh.cols.set(18, 400.0);
            // Body merge block (rows 20..=23 = 80px, cols 8..=10 = 240px)
            sh.merges.push((20, 8, 23, 10));
            // Oversized body merge block (rows 50..=64 = 300px, cols 20..=24 = 400px)
            sh.merges.push((50, 20, 64, 24));
        }

        let (cols, rows) = host.view_axes();
        let frozen_h = rows.pos(10); // 340.0
        let frozen_w = cols.pos(5); // 460.0
        assert!((frozen_h - 340.0).abs() < 0.01);
        assert!((frozen_w - 460.0).abs() < 0.01);

        // 2a. Target in frozen blind spot [scroll, scroll + frozen)
        host.view.scroll = Vec2::new(200.0, 200.0);
        host.sel = (12, 6);
        host.sel_end = (12, 6);
        ensure_visible(&mut host);
        assert!(
            (host.view.scroll.y - (rows.pos(12) - frozen_h)).abs() < 0.01,
            "row 12 in blind spot must scroll out from under frozen rows: scroll.y={}",
            host.view.scroll.y
        );
        assert!(
            (host.view.scroll.x - (cols.pos(6) - frozen_w)).abs() < 0.01,
            "col 6 in blind spot must scroll out from under frozen cols: scroll.x={}",
            host.view.scroll.x
        );

        // 2b. Scrolling back from far away to right after freeze seam must NOT bury cell under freeze
        host.view.scroll = Vec2::new(1500.0, 1500.0);
        host.sel = (10, 5);
        host.sel_end = (10, 5);
        ensure_visible(&mut host);
        assert_eq!(host.view.scroll.y, 0.0);
        assert_eq!(host.view.scroll.x, 0.0);

        // 2c. Target inside frozen pane must leave body scroll untouched on the frozen axis
        host.view.scroll = Vec2::new(600.0, 700.0);
        host.sel = (3, 2);
        host.sel_end = (3, 2);
        ensure_visible(&mut host);
        assert_eq!(host.view.scroll, Vec2::new(600.0, 700.0));

        // Mixed: row frozen (3 < 10), col in body blind spot (6 >= 5)
        host.view.scroll = Vec2::new(200.0, 700.0);
        host.sel = (3, 6);
        host.sel_end = (3, 6);
        ensure_visible(&mut host);
        assert_eq!(host.view.scroll.y, 700.0, "frozen row must not disturb vertical scroll");
        assert!((host.view.scroll.x - (cols.pos(6) - frozen_w)).abs() < 0.01);

        // 2d. Oversized cell (row 40 = 300px > body_h = 241px, col 18 = 400px > body_w = 311px)
        // must align leading edge to freeze seam instead of hiding top/left behind frozen pane
        host.view.scroll = Vec2::ZERO;
        host.sel = (40, 18);
        host.sel_end = (40, 18);
        ensure_visible(&mut host);
        assert!((host.view.scroll.y - (rows.pos(40) - frozen_h)).abs() < 0.01);
        assert!((host.view.scroll.x - (cols.pos(18) - frozen_w)).abs() < 0.01);

        // 2e. Merged cell that fits inside body (20..=23, 8..=10) becomes completely visible
        host.view.scroll = Vec2::ZERO;
        host.sel = (20, 8);
        host.sel_end = (20, 8);
        ensure_visible(&mut host);
        let view_h = 600.0 - HEAD_H;
        let view_w = 800.0 - HEAD_W;
        assert!(rows.pos(20) >= frozen_h + host.view.scroll.y - 0.01);
        assert!(rows.pos(24) <= view_h + host.view.scroll.y + 0.01);
        assert!(cols.pos(8) >= frozen_w + host.view.scroll.x - 0.01);
        assert!(cols.pos(11) <= view_w + host.view.scroll.x + 0.01);

        // Oversized merge (50..=64, 20..=24) aligns top-left anchor to freeze seam
        host.view.scroll = Vec2::ZERO;
        host.sel = (50, 20);
        host.sel_end = (50, 20);
        ensure_visible(&mut host);
        assert!((host.view.scroll.y - (rows.pos(50) - frozen_h)).abs() < 0.01);
        assert!((host.view.scroll.x - (cols.pos(20) - frozen_w)).abs() < 0.01);

        // 2f. PageDown/PageUp with large frozen rows pages by visible body rows and keeps target unoccluded
        host.view.scroll = Vec2::ZERO;
        host.sel = (10, 5);
        host.sel_end = (10, 5);
        page_move(&mut host, true, false);
        let after_pgdn_row = host.sel.0;
        assert!(after_pgdn_row > 10 && after_pgdn_row < 30, "step should match body height, got {after_pgdn_row}");
        assert!(
            rows.pos(after_pgdn_row) >= frozen_h + host.view.scroll.y - 0.01,
            "PageDown destination must not be covered by frozen rows"
        );
        page_move(&mut host, false, false);
        assert_eq!(host.sel.0, 10, "PageUp must return to first body row cleanly");
        assert_eq!(host.view.scroll.y, 0.0);

        // 2g. Page mode disables freeze panes (matching grid::draw_grid_contents)
        host.view.view_mode = 1;
        host.view.scroll = Vec2::new(1000.0, 1000.0);
        host.sel = (10, 5);
        host.sel_end = (10, 5);
        ensure_visible(&mut host);
        assert!((host.view.scroll.y - rows.pos(10)).abs() < 0.01);
        assert!((host.view.scroll.x - cols.pos(5)).abs() < 0.01);
    }

    #[test]
    fn auto_outline_sparse_matches_dense_and_handles_wide_span_and_case_insensitive_formulas() {
        // 1. Mixed-case SUM/SUBTOTAL, uncalculated SUM (Empty value), non-SUM formula with Empty value,
        //    multiple row groups + column groups + wide 50,000-row x 500-col sparse span.
        let mut host = MockStructuralHost::new();
        {
            let sh = host.wb.sheet_mut(0);
            // Row group 1: rows 0..=1 -> summary at row 2 (`=sum(...)` lowercase, Empty cached value)
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Empty, formula: Some("=sum(A1:A2)".into()) });
            // Row 3 has only a non-SUM formula whose cached value is Empty -> must NOT start a detail group!
            sh.set(3, 0, Cell { value: Value::Empty, formula: Some("=A1*2".into()) });
            // Row group 2: rows 4..=5 -> summary at row 6 (`=SubTotal(9,...)` mixed case)
            sh.set(4, 0, Cell { value: Value::Number(30.0), formula: None });
            sh.set(6, 0, Cell { value: Value::Number(30.0), formula: Some("=SubTotal(9,A5:A6)".into()) });
            // Column group: cols 1..=2 have detail values; col 3 has `=SUM(B7:C7)` on row 6 (already a SUM row!)
            sh.set(0, 1, Cell { value: Value::Number(1.0), formula: None });
            sh.set(0, 2, Cell { value: Value::Number(2.0), formula: None });
            sh.set(6, 3, Cell { value: Value::Number(3.0), formula: Some("=SUM(B7:C7)".into()) });
            // Wide sparse anchor at (49_999, 499) -> 50,000 x 500 bounding box with only ~10 cells!
            sh.set(49_999, 499, Cell { value: Value::Number(99.0), formula: None });
        }
        auto_outline(&mut host);
        let sh = host.wb.sheet(0);
        // Row group 1: rows 0..=1; row 3 was Empty-value non-SUM so detail_start started at row 4 -> rows 4..=5
        assert_eq!(sh.row_levels.get(&0), Some(&1));
        assert_eq!(sh.row_levels.get(&1), Some(&1));
        assert_eq!(sh.row_levels.get(&2), None);
        assert_eq!(sh.row_levels.get(&3), None, "Empty-value non-SUM formula must not start a row group");
        assert_eq!(sh.row_levels.get(&4), Some(&1));
        assert_eq!(sh.row_levels.get(&5), Some(&1));
        assert_eq!(sh.row_levels.get(&6), None);
        // Col group: col 0 is a SUM col (row 2), cols 1..=2 are detail cols, col 3 is SUM col (row 6)
        assert_eq!(sh.col_levels.get(&0), None);
        assert_eq!(sh.col_levels.get(&1), Some(&1));
        assert_eq!(sh.col_levels.get(&2), Some(&1));
        assert_eq!(sh.col_levels.get(&3), None);
        assert!(host.status.contains("3 组"), "status={}", host.status);

        // 2. Exact equivalence against reference dense scan on mixed rows/cols/formulas/blanks
        let mut dense_host = MockStructuralHost::new();
        {
            let sh = dense_host.wb.sheet_mut(0);
            sh.set(1, 1, Cell { value: Value::Number(5.0), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(7.0), formula: None });
            sh.set(3, 1, Cell { value: Value::Number(12.0), formula: Some("=SUM(B2:B3)".into()) });
            sh.set(1, 2, Cell { value: Value::Number(8.0), formula: None });
            sh.set(1, 3, Cell { value: Value::Number(13.0), formula: Some("=sum(B2:C2)".into()) });
            sh.set(5, 2, Cell { value: Value::Text("x".into()), formula: None });
            sh.set(7, 2, Cell { value: Value::Number(1.0), formula: Some("=SUBTOTAL(9,C6:C7)".into()) });
        }
        // Compute reference dense oracle
        let (r1, c1, r2, c2) = dense_host.wb.sheet(0).used_bounds().unwrap();
        let mut ref_rows: HashMap<u32, u8> = HashMap::new();
        let mut ref_cols: HashMap<u32, u8> = HashMap::new();
        {
            let sh = dense_host.wb.sheet(0);
            let mut ds = None;
            for r in r1..=r2 {
                if (c1..=c2).any(|c| sh.formula_of(r, c).is_some_and(|f| {
                    let u = f.to_ascii_uppercase();
                    u.contains("SUBTOTAL(") || u.contains("SUM(")
                })) {
                    if let Some(s) = ds.take() && r > s {
                        for rr in s..r {
                            *ref_rows.entry(rr).or_insert(0) += 1;
                        }
                    }
                } else if ds.is_none() && (c1..=c2).any(|c| !matches!(sh.value(r, c), Value::Empty)) {
                    ds = Some(r);
                }
            }
            let mut cs = None;
            for c in c1..=c2 {
                if (r1..=r2).any(|r| sh.formula_of(r, c).is_some_and(|f| {
                    let u = f.to_ascii_uppercase();
                    u.contains("SUBTOTAL(") || u.contains("SUM(")
                })) {
                    if let Some(s) = cs.take() && c > s {
                        for cc in s..c {
                            *ref_cols.entry(cc).or_insert(0) += 1;
                        }
                    }
                } else if cs.is_none() && (r1..=r2).any(|r| !matches!(sh.value(r, c), Value::Empty)) {
                    cs = Some(c);
                }
            }
        }
        auto_outline(&mut dense_host);
        assert_eq!(dense_host.wb.sheet(0).row_levels, ref_rows);
        assert_eq!(dense_host.wb.sheet(0).col_levels, ref_cols);

        // 3. Formula-free wide sparse sheet exits immediately without scanning
        let mut no_formula = MockStructuralHost::new();
        no_formula.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        no_formula.wb.sheet_mut(0).set(50_000, 500, Cell { value: Value::Number(2.0), formula: None });
        auto_outline(&mut no_formula);
        assert!(no_formula.status.contains("未检测到"), "status={}", no_formula.status);
        assert!(no_formula.wb.sheet(0).row_levels.is_empty());
    }

    #[test]
    fn ungroup_rows_full_sheet_selection_is_sparse_and_group_rows_enforces_100k_boundary() {
        let mut host = MockStructuralHost::new();

        // 1. Ctrl+A ungroup on empty row_levels completes in O(1) without mutating
        host.sel = (0, 0);
        host.sel_end = (1_048_575, 16_383);
        let gen_before = host.doc_gen;
        ungroup_rows(&mut host);
        assert_eq!(host.doc_gen, gen_before, "no-op ungroup on empty sheet must not bump doc_gen");
        assert!(host.wb.sheet(0).row_levels.is_empty());

        // 2. group_rows off-by-one boundary: 100,001 rows (0..=100_000) rejected right at entry
        host.sel = (0, 0);
        host.sel_end = (100_000, 0);
        group_rows(&mut host);
        assert!(host.status.contains("10 万行"), "status={}", host.status);
        assert!(host.wb.sheet(0).row_levels.is_empty());
        assert_eq!(host.doc_gen, gen_before);

        // 3. group_rows exact cap: 100,000 rows (0..=99_999) succeeds and produces a valid OutlineState
        host.sel = (0, 0);
        host.sel_end = (99_999, 0);
        group_rows(&mut host);
        assert_eq!(host.wb.sheet(0).row_levels.len(), 100_000);
        assert!(host.wb.capture_outline_state(0).unwrap().valid());

        // 4. ungroup_rows on a partial range + full-sheet selection updates levels cleanly in O(|row_levels|)
        host.wb.sheet_mut(0).row_levels.clear();
        host.wb.sheet_mut(0).row_levels.insert(2, 1);
        host.wb.sheet_mut(0).row_levels.insert(5, 2);
        host.wb.sheet_mut(0).row_levels.insert(1_048_570, 1);
        // Partial selection 0..=10 decrements row 5 (2->1), removes row 2 (1->0), keeps row 1_048_570
        host.sel = (0, 0);
        host.sel_end = (10, 0);
        ungroup_rows(&mut host);
        assert_eq!(host.wb.sheet(0).row_levels.get(&2), None);
        assert_eq!(host.wb.sheet(0).row_levels.get(&5), Some(&1));
        assert_eq!(host.wb.sheet(0).row_levels.get(&1_048_570), Some(&1));
        // Full-sheet selection 0..=1_048_575 clears both remaining level-1 rows
        host.sel = (0, 0);
        host.sel_end = (1_048_575, 16_383);
        ungroup_rows(&mut host);
        assert!(host.wb.sheet(0).row_levels.is_empty());
    }

    #[test]
    fn c1_apply_undo_checks_autofilter_on_entry_target_sheet_and_enforces_offline_pivot_protection() {
        use sheetcore::protection::{SheetProtection, WorkbookProtection};
        use sheetcore::sort_filter::Filter;

        // 1) Filter undo targets Sheet1 (protected, AutoFilter denied) while active tab is Sheet0 (unprotected).
        let mut host = MockStructuralHost::new();
        host.wb.sheets.push(Sheet::new("Sheet2"));
        host.wb.sheet_mut(1).set(0, 0, Cell { value: Value::Text("H".into()), formula: None });
        host.wb.sheet_mut(1).set(1, 0, Cell { value: Value::Number(1.0), formula: None });
        let f_after = Filter::new(0, 0, 1, 0);
        host.wb.sheet_mut(1).filter = Some(f_after.clone());
        host.undo.push_meta(
            "启用自动筛选",
            (1, 0, 0),
            MetaEdit {
                sheet: 1,
                filter: Some((None, Some(f_after), HiddenIndices::default(), HiddenIndices::default())),
                ..Default::default()
            },
        );
        host.wb.sheet_mut(1).protection = Some(SheetProtection::default());
        host.sheet_idx = 0; // Unprotected active tab!
        assert!(!apply_undo(&mut host, false), "must deny AutoFilter undo targeting protected Sheet2");
        assert!(host.wb.sheet(1).filter.is_some(), "Sheet2 filter must remain untouched");
        assert_eq!(host.undo.depth(), (1, 0), "denied filter undo must remain on done stack");

        // 2) Offline PivotUndoEdit denied by ProtOp::PivotTables and by wb.protection.lock_structure.
        let mut host2 = MockStructuralHost::new();
        let piv_idx = host2.wb.sheets.len();
        host2.wb.sheets.push(Sheet::new("PivSheet"));
        let expected_sheets = host2.wb.sheets.len();
        let inserted = host2.wb.sheet(piv_idx).clone();
        host2.undo.push_pivot_edit(
            "新建透视表",
            (0, 0, 0),
            sheetcore::undo::PivotUndoEdit {
                relocation: None,
                target_sheet: piv_idx,
                inserted_sheets: vec![(piv_idx, inserted)],
                deltas: Vec::new(),
                col_widths: Vec::new(),
                linked_charts: Vec::new(),
                pivots_before: Vec::new(),
                pivots_after: Vec::new(),
                removed_before: Vec::new(),
                removed_after: Vec::new(),
            },
        );
        host2.wb.protection = Some(WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        assert!(!apply_undo(&mut host2, false), "offline PivotUndoEdit inserting sheet must respect lock_structure");
        assert_eq!(host2.wb.sheets.len(), expected_sheets);
        assert_eq!(host2.undo.depth(), (1, 0));

        host2.wb.protection = None;
        host2.undo.clear();
        host2.undo.push_pivot_edit(
            "刷新透视表",
            (0, 0, 0),
            sheetcore::undo::PivotUndoEdit {
                relocation: None,
                target_sheet: 0,
                inserted_sheets: Vec::new(),
                deltas: Vec::new(),
                col_widths: Vec::new(),
                linked_charts: Vec::new(),
                pivots_before: Vec::new(),
                pivots_after: Vec::new(),
                removed_before: Vec::new(),
                removed_after: Vec::new(),
            },
        );
        host2.wb.sheet_mut(0).protection = Some(SheetProtection::default());
        assert!(!apply_undo(&mut host2, false), "offline PivotUndoEdit must respect ProtOp::PivotTables");
        assert_eq!(host2.undo.depth(), (1, 0));
    }

    #[test]
    fn c2_reapply_filter_undo_restores_explicit_adv_flag_without_misclassifying_stale_table_filter() {
        let mut host = MockStructuralHost::new();
        {
            let sh = host.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("B".into()), formula: None });
            let mut tf = sheetcore::sort_filter::Filter::new(0, 0, 2, 0);
            tf.allows.insert(0, ["A".to_string()].into_iter().collect());
            let tbl = sheetcore::table::Table {
                name: "Table1".into(),
                display: "Table1".into(),
                range: (0, 0, 2, 0),
                columns: vec!["Name".into()],
                column_ids: vec![1],
                filter: Some(Box::new(tf)),
                ..Default::default()
            };
            sh.tables.push(tbl);
            // Stale hidden row 2 (before edit row 2 was "B", now edited to "A" so reapply unhides row 2).
            sh.hidden_rows.insert(2);
            sh.set(2, 0, Cell { value: Value::Text("A".into()), formula: None });
            sh.in_place_advanced_filter = false;
        }
        assert!(reapply_filter(&mut host));
        assert!(host.wb.sheet(0).hidden_rows.is_empty());
        assert!(!host.wb.sheet(0).in_place_advanced_filter);
        assert!(apply_undo(&mut host, false), "undo reapply_filter must succeed");
        assert!(host.wb.sheet(0).hidden_rows.contains(&2));
        assert!(
            !host.wb.sheet(0).in_place_advanced_filter,
            "undoing reapply_filter on stale table filter must keep in_place_advanced_filter = false"
        );
    }

    #[test]
    fn moving_a_sheet_refuses_to_drop_charts_it_cannot_rebuild() {
        use sheetcore::charts::{Chart, ChartKind};
        let _env = crate::test_env::TestEnv::new("transfer-unknown-chart");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheets.push(Sheet::new("Charts"));
        app.wb.sheet_mut(1).charts.push(Chart { kind: ChartKind::Unknown, ..Chart::default() });
        assert!(!transfer_sheet_to_workbook(&mut *app, 1, usize::MAX, false));
        assert_eq!(app.wb.sheets.len(), 2);
        assert_eq!(app.wb.sheet(1).charts.len(), 1);
        assert!(app.status.contains("建立副本"), "{}", app.status);
        assert!(transfer_sheet_to_workbook(&mut *app, 1, usize::MAX, true));
    }

    #[test]
    fn c2_transfer_sheet_offline_copies_cell_images_with_collision_remap_to_new_and_parked_workbooks()
    {
        let _env = crate::test_env::TestEnv::new("c2-transfer-offline-cell-images");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        // Build target parked tab with a colliding ID_DUP and retired ID_REVIVE.
        let dst_img = sheetcore::cell_images::CellImage {
            data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', 0x10, 0x10, 0x10, 0x10]),
            ext: "png".into(),
            alt: "target-orig".into(),
            width: 8,
            height: 8,
        };
        app.wb.cell_images.insert("ID_DUP".into(), dst_img.clone());
        app.wb.cell_image_catalog.insert("ID_DUP".into());
        app.wb.retired_cell_images.insert("ID_REVIVE".into());
        let parked_target = app.park_current();

        // Build active source workbook with 2 sheets: Keep + ImgSheet.
        let mut src_app = crate::SheetApp::new_with_context(&ctx, None);
        src_app.workspace.show_start = false;
        src_app.workspace.has_open_workbook = true;
        src_app.wb.sheets[0].name = "Keep".into();
        src_app.wb.sheets.push(Sheet::new("ImgSheet"));
        src_app.wb.cell_images.insert(
            "ID_DUP".into(),
            sheetcore::cell_images::CellImage {
                data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', 0x20, 0x20, 0x20, 0x20]),
                ext: "png".into(),
                alt: "source-diff".into(),
                width: 8,
                height: 8,
            },
        );
        src_app.wb.cell_image_catalog.insert("ID_DUP".into());
        src_app.wb.cell_images.insert(
            "ID_REVIVE".into(),
            sheetcore::cell_images::CellImage {
                data: std::sync::Arc::new(vec![0x89, b'P', b'N', b'G', 0x30, 0x30, 0x30, 0x30]),
                ext: "png".into(),
                alt: "source-revive".into(),
                width: 8,
                height: 8,
            },
        );
        src_app.wb.cell_image_catalog.insert("ID_REVIVE".into());
        src_app.wb.sheet_mut(1).set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(r#"=DISPIMG("ID_DUP",1)"#.into()),
            },
        );
        src_app.wb.sheet_mut(1).set(
            1,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(r#"=_xlfn.DISPIMG("ID_REVIVE",1)"#.into()),
            },
        );
        src_app
            .workspace
            .tabs
            .push(crate::doc_session::TabSlot::Parked(parked_target));
        let parked_idx = src_app.workspace.tabs.len() - 1;

        // 1) Copy to parked offline workbook -> imports + remaps ID_DUP -> ID_DUP_2, clears retired ID_REVIVE.
        assert!(transfer_sheet_to_workbook(&mut *src_app, 1, parked_idx, true));
        let crate::doc_session::TabSlot::Parked(doc) = &src_app.workspace.tabs[parked_idx] else {
            panic!("expected parked target tab");
        };
        assert_eq!(doc.core.wb.cell_images.get("ID_DUP"), Some(&dst_img));
        assert_eq!(
            doc.core.wb.cell_images.get("ID_DUP_2").map(|i| i.alt.as_str()),
            Some("source-diff")
        );
        assert!(doc.core.wb.cell_image_catalog.contains("ID_DUP_2"));
        assert!(!doc.core.wb.retired_cell_images.contains("ID_REVIVE"));
        assert!(doc.core.wb.cell_images.contains_key("ID_REVIVE"));
        let transferred = doc
            .core
            .wb
            .sheets
            .iter()
            .find(|s| s.name == "ImgSheet")
            .expect("transferred sheet present");
        assert_eq!(
            transferred.formula_of(0, 0),
            Some(r#"=DISPIMG("ID_DUP_2",1)"#)
        );

        // 2) Copy to brand-new workbook (target_doc == usize::MAX) -> carries cell_images cleanly.
        assert!(transfer_sheet_to_workbook(&mut *src_app, 1, usize::MAX, true));
        assert!(src_app.wb.cell_images.contains_key("ID_DUP"));
        assert!(src_app.wb.cell_images.contains_key("ID_REVIVE"));
        assert!(src_app.wb.cell_image_catalog.contains("ID_DUP"));
        assert!(src_app.wb.cell_image_catalog.contains("ID_REVIVE"));
    }

    #[test]
    fn c2_transfer_sheet_collab_rejects_unmodeled_objects_and_preserves_source_sheet_on_move() {
        let env = crate::test_env::TestEnv::new("c2-transfer-collab-reject");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = eframe::egui::Context::default();

        // Start a real Gen 9 room as target collab workbook, park it in workspace.
        let mut target_host = crate::SheetApp::new_with_context(&ctx, None);
        target_host.workspace.show_start = false;
        target_host.workspace.has_open_workbook = true;
        target_host.start_host();
        target_host.poll_net();
        let (addr, secret) = target_host.active_share_addr_and_secret();
        let invite = crate::session_lock::format_share_invite_message(
            "target.xlsx",
            &addr.unwrap(),
            &secret,
        );
        let mut target_guest = crate::SheetApp::new_with_context(&ctx, None);
        target_guest.dialogs.collab_chart_app.join_addr = invite;
        target_guest.join_shared();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !(target_guest.doc.collab.joined_doc && !target_guest.doc.collab.in_snapshot) {
            target_host.poll_net();
            target_guest.poll_net();
            assert!(std::time::Instant::now() < deadline, "guest join timed out");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let parked_collab = target_guest.park_current();
        let mut src_app = crate::SheetApp::new_with_context(&ctx, None);
        src_app.workspace.show_start = false;
        src_app.workspace.has_open_workbook = true;
        src_app.wb.sheets[0].name = "Keep".into();
        src_app.wb.sheets.push(Sheet::new("HasPic"));
        src_app.wb.sheet_mut(1).pictures.push(sheetcore::pic::Picture {
            rect: (0, 0, 2, 2),
            part: "xl/media/p1.png".into(),
            data: Some(std::sync::Arc::new(vec![1, 2, 3, 4])),
            ext: "png".into(),
            name: "Pic1".into(),
            ..Default::default()
        });
        src_app
            .workspace
            .tabs
            .push(crate::doc_session::TabSlot::Parked(parked_collab));
        let collab_tab_idx = src_app.workspace.tabs.len() - 1;

        // MOVE must reject cleanly and NEVER delete the source sheet!
        assert!(!transfer_sheet_to_workbook(
            &mut *src_app,
            1,
            collab_tab_idx,
            false
        ));
        assert!(
            src_app.status.contains("原工作表已保留") && src_app.status.contains("图片"),
            "unexpected status: {}",
            src_app.status
        );
        assert_eq!(src_app.wb.sheets.len(), 2, "source sheet must survive rejected Move");
        assert_eq!(src_app.wb.sheets[1].name, "HasPic");
        assert_eq!(target_host.wb.sheets.len(), 1);

        if let crate::doc_session::TabSlot::Parked(mut doc) = src_app.workspace.tabs.pop().unwrap() {
            if let Some(net) = doc.core.net.take() {
                drop(net);
            }
        }
        target_host.leave_session();
    }
}

#[cfg(test)]
mod transfer_sources {
    use super::*;
    use crate::test_env::{FixtureSheets,TestEnv};
    use crate::doc_session::TabSlot;
    use sheetcore::cell_images::{CellImage,resolve};

    fn asset(tag: &str, c:u8) -> CellImage {
        CellImage { alt:tag.into(),data:std::sync::Arc::new(vec![c;12]),ext:"png".into(),width:1,height:1 }
    }

    #[test]
    fn transfer_resolves_wrapped_ids_and_fails_before_deleting_unportable_sources() {
        let env=TestEnv::new("m3-asset-transfer");
        env.sc("SC_AUTO_SHARE","0");
        let ctx=eframe::egui::Context::default();
        for copy in [true,false] {
            for kind in ["wrapped","dynamic","vm","missing-media","pivot"] {
                let mut app=crate::SheetApp::new_with_context(&ctx,None);
                app.workspace.show_start=false;
                app.workspace.has_open_workbook=true;
                app.app.autosave=false;
                app.doc.collab.auto_share=false;
                app.wb.cell_images.insert("ID_A".into(),asset("dest",93));
                app.wb.cell_image_catalog.insert("ID_A".into());
                let dest=app.workspace.active_tab;
                let uid=app.doc_uid;
                app.open_new_tab_right_of(uid);
                assert_ne!(uid,app.doc_uid);
                app.wb.sheets.push(Sheet::new("From"));
                app.wb.cell_images.insert("ID_A".into(),asset("source",13));
                app.wb.cell_image_catalog.insert("ID_A".into());
                let sh=app.wb.fixture_sheet_mut(1);
                sh.set(0,0,Cell { value:Value::text("ID_A"),formula:None });
                match kind {
                    "wrapped"|"dynamic" => {
                        let f=if kind=="wrapped" { r#"=DISPIMG( ( ("ID_A") ),1)"# } else { "=DISPIMG(A1,1)" };
                        sh.set(0,1,Cell { value:Value::Empty,formula:Some(f.into()) });
                        sh.set(0,2,Cell { value:Value::Empty,formula:Some(r#"=DISPIMG("ID_A",1)"#.into()) });
                    },
                    "vm" => {
                        sh.set(1,0,Cell {value:Value::Error(sheetcore::formula::ErrKind::Value),formula:None});
                        sh.rich_vm.insert(sheetcore::CellRef::new(1,0),1);
                    },
                    "pivot" => {
                        let wb = &mut app.wb;
                        let model = sheetcore::pivot_engine::PivotTableModel::new(
                "PivotTable1".into(),
                "From".into(),
                Some(wb.sheet(1).identity()),
                1,
                (0, 0),
                sheetcore::pivot_multi::PivotSpec2 {
                    source: (0, 0, 5, 2),
                    rows: vec![sheetcore::pivot_multi::AxisField::plain(0)],
                    cols: Vec::new(),
                    values: vec![sheetcore::pivot_multi::ValueField {
                        col: 1,
                        agg: sheetcore::pivot::Agg::Sum,
                        label: None,
                        show_as: sheetcore::pivot_multi::ShowAs::Normal,
                        base: None,
                    }],
                    filters: Vec::new(),
                    layout: sheetcore::pivot_multi::PivotLayout::default(),
                },
            );
                        wb.pivots.push(model);
                    },
                    _ => sh.pictures.push(sheetcore::pic::Picture {
                        rect:(2,0,4,2),part:"xl/media/image1.png".into(),ext:"png".into(),name:"source".into(),..Default::default()
                    }),
                }
                let history=app.undo.depth();
                sheetcore::formula::recalc_all_force(&mut app.wb);
                let ok=transfer_sheet_to_workbook(&mut *app,1,dest,copy);
                assert_eq!(ok,kind=="wrapped","{copy}/{kind}: {}",app.status);
                let TabSlot::Parked(doc)=&app.workspace.tabs[dest] else { panic!("parked target") };
                if !ok {
                    assert_eq!(app.wb.sheets.len(),2);
                    assert_eq!(doc.core.wb.sheets.len(),1);
                    assert_eq!(doc.core.wb.cell_images.len(),1);
                    assert_eq!(app.undo.depth(),history);
                    if kind=="pivot" { assert_eq!(app.wb.pivots.len(),1); }
                    continue;
                }
                assert_eq!(app.wb.sheets.len(),1 + usize::from(copy));
                let mut wb=doc.core.wb.clone();
                sheetcore::formula::recalc_all_force(&mut wb);
                for c in [1,2] {
                    let f=wb.sheet(1).formula_of(0,c).unwrap();
                    let image=resolve(&wb,1,0,c,f).unwrap();
                    assert_eq!(wb.cell_images[&image.source].alt,"source","{f}");
                }
                assert_eq!(wb.cell_images["ID_A"].alt,"dest");
            }
        }
    }
}
