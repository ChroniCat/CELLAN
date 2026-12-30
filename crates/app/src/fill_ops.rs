//! 填充、清除、样式预设与选区拖拽移动/插入/复制核心操作（独立窄接口模块）。
//!
//! 本模块仅依赖窄状态视图 [`FillOpCtx`] 与窄宿主门面 [`FillOpHost`]，严禁耦合应用外壳类型。
//! 写入前统一通过轻量 [`AccessRequirements`] 与 `host.preflight_access` 完成权限/锁预检，
//! 写入后统一通过宿主事务提交出口（`commit_fill_move_references_tx` / `commit_fill_notes_tx` /
//! `commit_fill_cow_batch_tx` / `commit_structure_tx`）完成
//! 撤销记录、脏标记、重算、缓存失效与协作广播，模块内不直接操作撤销栈或 `wb.dirty`。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sheetcore::model::{Cell, CellRef, Workbook, cell_name, col_label};
use sheetcore::transfer::{
    CellTransferPlan, CellTransferPolicy, MappedRows, RowFilterMode, SourceAxis, TransferOpKind,
};

use crate::tx_exec::AccessRequirements;
use crate::{ClearPart, RepeatAction, clipboard, fill_seq};

/// 最近一次拖拽智能填充的撤销/重应用上下文（供浮动填充选项条切换模式）。
#[derive(Clone)]
pub(crate) struct LastFillState {
    pub(crate) src_rect: (u32, u32, u32, u32),
    pub(crate) fill_rect: (u32, u32, u32, u32),
    pub(crate) target: u32,
    pub(crate) vertical: bool,
    pub(crate) mode: fill_seq::FillMode,
    pub(crate) sheet_idx: usize,
    pub(crate) before: Vec<(u32, u32, Option<Cell>, u16)>,
    pub(crate) before_runs: clipboard::PasteRunHistory,
    pub(crate) before_declarations: sheetcore::model::CellSet<sheetcore::model::CellRef>,
    pub(crate) before_dv: Option<std::sync::Arc<Vec<sheetcore::dv::DataValidation>>>,
    pub(crate) expected_dv: Option<std::sync::Arc<Vec<sheetcore::dv::DataValidation>>>,
    pub(crate) stamp: crate::wps_tools::drag_flash::DragStamp,
    pub(crate) flash_guard: Option<crate::wps_tools::drag_flash::DragFlashGuard>,
    pub(crate) popup_open: bool,
}

/// 填充/清除/拖拽移动所需的最小可变状态视图。
pub(crate) struct FillOpCtx<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) status: &'a mut String,
    pub(crate) extra_sel: &'a [(u32, u32, u32, u32)],
    pub(crate) selected_sheets: &'a BTreeSet<usize>,
    pub(crate) last_fill: &'a mut Option<LastFillState>,
    pub(crate) manual_calc: bool,
    pub(crate) has_deps: bool,
}

pub(crate) type GroupedClearCommit<H> = fn(
    &mut H,
    &str,
    &[(usize, sheetcore::Sheet)],
    (usize, u32, u32),
    bool,
) -> Option<(u64, Vec<usize>)>;

/// 填充/清除/拖拽移动对应用宿主的窄回调门面。
pub(crate) trait FillOpHost {
    fn ctx_mut(&mut self) -> FillOpCtx<'_>;

    fn sel_rect(&self) -> (u32, u32, u32, u32);
    fn has_net(&self) -> bool;
    fn in_room(&self) -> bool;
    fn collab_blocks_validation_sync(&self) -> bool;
    /// Whether rules on protected sheets may follow moved cells.
    fn follows_moves_on_protected_sheets(&self) -> bool {
        true
    }

    fn edit_blocked(&mut self) -> bool;
    fn finish_edit_for_selection_command(&mut self) -> bool;
    fn propagate_external_ref_changes(
        &mut self,
        _changes: &[sheetcore::xlinks::ExternalRefChange],
        _source_entry_id: Option<u64>,
    ) {}

    fn rect_overlaps_any_pivot(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool;
    fn structural_partially_slices_pivot(
        &self,
        sheet_idx: usize,
        op: &sheetcore::structural::Structural,
    ) -> bool;
    fn delete_pivot_by_id(&mut self, pivot_id: u64);

    fn thread_rects_allowed(&mut self, sheet: usize, rects: &[(u32, u32, u32, u32)]) -> bool;
    fn preflight_access(&mut self, req: &AccessRequirements, label: &str) -> bool;
    fn can_paste_validations(&mut self, carry: bool) -> bool;
    fn shift_insert_collab_lock_conflict(
        &self,
        sheet: usize,
        rects: &[(u32, u32, u32, u32)],
    ) -> Option<String>;

    fn room_paste_original(&self, carry: bool) -> Option<Workbook>;
    fn submit_room_paste(
        &mut self,
        original: Workbook,
        include_merges: bool,
        clear_cut: bool,
    ) -> bool;
    fn submit_room_drag(
        &mut self,
        original: Workbook,
        keys: Vec<(u32, u32)>,
        move_range: Option<sheetcore::cell_shift_patch::PortableMoveRange>,
    ) -> bool;

    fn broadcast_style_if_connected(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    );
    fn queue_or_broadcast_style(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    );

    fn record_revision_sample(
        &mut self,
        label: &str,
        deltas: &[sheetcore::undo::CellDelta],
        total: usize,
    );
    fn record_cow_batch_revision_and_audit(
        &mut self,
        _label: &str,
        _sheet_idx: usize,
        _before: &sheetcore::Sheet,
        _sample: &[sheetcore::undo::CellDelta],
        _total: usize,
    ) {}
    #[allow(clippy::too_many_arguments)]
    fn commit_fill_move_references_tx(
        &mut self,
        action: sheetcore::undo::Action,
        notes: Option<sheetcore::undo::NoteUndoEdit>,
        refs: sheetcore::undo::MoveReferences,
        record_revision: bool,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        broadcast_cells: &[(usize, u32, u32)],
        broadcast_notes: bool,
    ) -> Option<u64>;
    #[allow(clippy::too_many_arguments)]
    fn commit_fill_notes_tx(
        &mut self,
        action: sheetcore::undo::Action,
        notes: Option<sheetcore::undo::NoteUndoEdit>,
        record_revision: bool,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        broadcast_cells: &[(usize, u32, u32)],
        broadcast_notes: bool,
    ) -> Option<u64>;
    /// Offline groups use a single history entry after all sheet checks pass.
    fn grouped_clear_commit(&self) -> Option<GroupedClearCommit<Self>>
    where
        Self: Sized,
    {
        None
    }
    fn commit_fill_cow_batch_tx(
        &mut self,
        label: &str,
        sheet_idx: usize,
        before_sheet: &sheetcore::Sheet,
        focus: (usize, u32, u32),
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64>;
    fn commit_structure_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        before: sheetcore::undo::StructureSnapshot,
        after: sheetcore::undo::StructureSnapshot,
        effects: sheetcore::tx::TxEffects,
    );

    fn audit_note_style_rects(
        &mut self,
        label: &str,
        sheet_idx: usize,
        rects: &[(u32, u32, u32, u32)],
        undo_id: Option<u64>,
    );
    fn set_repeat_action(&mut self, act: RepeatAction);
    fn apply_style_with(&mut self, f: fn(&mut sheetcore::style::CellStyle));
    fn smart_fill_to_mode_checked(
        &mut self,
        target_row: u32,
        vertical: bool,
        mode: fill_seq::FillMode,
        record_last_fill: bool,
    ) -> bool;
}

// ============================================================================
// Internal Helpers (Transfer / Filter / Permission / Annotation Building Blocks)
// ============================================================================

fn capture_sheet_txn(
    wb: &Workbook,
    si: usize,
    keys: &[(u32, u32)],
) -> Vec<sheetcore::undo::CellDelta> {
    sheetcore::undo::capture(wb.sheet(si), si, keys)
}

/// The COW map also covers destinations that acquire their first rich run.
/// Borrow the existing target list so a plain million-cell batch allocates nothing.
pub(crate) struct RichBeforeCoords<'a> {
    coords: &'a [(u32, u32)],
    runs: sheetcore::model::CellMetadata<(u32, u32), Vec<sheetcore::richtext::RichRun>>,
    native: sheetcore::model::CellMetadata<sheetcore::CellRef, u32>,
}

pub(crate) fn capture_rich_before_coords<'a>(
    sh: &sheetcore::Sheet,
    coords: &'a [(u32, u32)],
) -> RichBeforeCoords<'a> {
    RichBeforeCoords { coords, runs: sh.rich.clone(), native: sh.rich_vm.clone() }
}

pub(crate) fn finish_rich_note_edit(
    si: usize,
    sh: &sheetcore::Sheet,
    before: RichBeforeCoords<'_>,
) -> Option<sheetcore::undo::NoteUndoEdit> {
    let bindings_changed = !before.native.ptr_eq(&sh.rich_vm);
    if !bindings_changed && before.runs.is_empty() && sh.rich.is_empty() {
        return None;
    }
    let mut edit = sheetcore::undo::NoteUndoEdit::default();
    for &pos in before.coords {
        if bindings_changed {
            let key = sheetcore::CellRef::new(pos.0, pos.1);
            let (old, new) = (before.native.get(&key), sh.rich_vm.get(&key));
            if old != new {
                edit.vm.push((si, pos, old.copied(), new.copied()));
            }
        }
        let (old, new) = (before.runs.get(&pos), sh.rich.get(&pos));
        if old != new {
            edit.rich.push((si, pos, old.cloned(), new.cloned()));
        }
    }
    (!edit.is_empty()).then_some(edit)
}

/// Check a repeated source row or column without expanding blank target cells.
pub(crate) fn fill_runs_change(
    sh: &sheetcore::Sheet,
    rows: &[(u32, u32)],
    left: u32,
    right: u32,
    source: u32,
    vertical: bool,
) -> bool {
    if sh.rich.is_empty() { return false; }
    let visible = |r| rows.get(rows.partition_point(|&(_, b)| b < r)).is_some_and(|&(a, _)| a <= r);
    let copies = if vertical { visible_row_count(rows) } else { u64::from(right - left + 1) };
    let mut expected = 0u64;
    let mut existing = 0u64;
    for (&(r, c), runs) in &sh.rich {
        let in_cols = (left..=right).contains(&c);
        if (vertical && r == source && in_cols) || (!vertical && c == source && visible(r)) {
            expected += copies;
        }
        if in_cols && visible(r) {
            let src = if vertical { (source, c) } else { (r, source) };
            if sh.rich.get(&src) != Some(runs) { return true; }
            existing += 1;
        }
    }
    expected != existing
}

fn fill_metadata_same(sh: &sheetcore::Sheet, src: (u32, u32), dst: (u32, u32)) -> bool {
    (sh.rich.is_empty() || sh.rich.get(&src) == sh.rich.get(&dst))
        && (sh.dynamic_formula_declarations().is_empty()
            || sh.is_declared_dynamic_formula(src.0, src.1) == sh.is_declared_dynamic_formula(dst.0, dst.1))
}

/// Transfer cell-local metadata only when the result still represents the
/// source literal. Generated series entries must never inherit unrelated text.
pub(crate) fn copy_fill_metadata(
    sh: &mut sheetcore::Sheet,
    source: (u32, u32),
    target: (u32, u32),
    copy_runs: bool,
) {
    if !sh.dynamic_formula_declarations().is_empty() {
        let declared = sh.is_declared_dynamic_formula(source.0, source.1);
        sh.set_dynamic_formula_declaration(target.0, target.1, declared);
    }
    if !copy_runs || sh.rich.is_empty() {
        return;
    }
    let runs = sh.rich.get(&source).filter(|_| {
        sh.formula_of(target.0, target.1).is_none()
            && sh.value(source.0, source.1) == sh.value(target.0, target.1)
    });
    if sh.rich.get(&target) != runs {
        if let Some(runs) = runs.cloned() {
            sh.rich.insert(target, runs);
        } else {
            sh.rich.remove(&target);
        }
        sh.rich_dirty = true;
        sh.bump_display_style_revision();
    }
}

/// A filled formula starts out with the result its source shows. A target whose formula stays
/// the same keeps its own result, and one that no calculation follows shows its formula, as a
/// typed one does.
pub(crate) fn settle_fill(before: Option<&Cell>, after: &mut Cell, manual: bool) {
    let Some(formula) = &after.formula else { return };
    if let Some(cell) = before.filter(|cell| cell.formula.as_ref() == Some(formula)) {
        after.value = cell.value.clone();
    } else if manual {
        after.value = sheetcore::Value::Text(formula.clone().into());
    }
}

fn make_fill_action(
    label: &str,
    deltas: Vec<sheetcore::undo::CellDelta>,
    focus: (usize, u32, u32),
) -> sheetcore::undo::Action {
    sheetcore::undo::Action {
        label: label.to_string(),
        deltas,
        focus,
        merges: None,
        snap_before: None,
        snap_after: None,
        by_site: 0,
        pictures: None,
        shapes: None,
        refresh_sizes: None,
    }
}

#[inline]
fn delta_changes_cell(d: &sheetcore::undo::CellDelta) -> bool {
    d.before != d.after || d.dynamic.is_some_and(|(before, after)| before != after)
}

fn delta_cell_keys(deltas: &[sheetcore::undo::CellDelta]) -> Vec<(usize, u32, u32)> {
    deltas
        .iter()
        .filter(|d| delta_changes_cell(d))
        .map(|d| (d.sheet, d.row, d.col))
        .collect()
}

fn preflight_fill(
    host: &mut impl FillOpHost,
    req: &AccessRequirements,
    label: &str,
) -> Result<Option<sheetcore::undo::ArrayEdit>, ()> {
    if !host.preflight_access(req, label) {
        return Err(());
    }
    let ctx = host.ctx_mut();
    sheetcore::undo::ArrayEdit::plan_overwrite(
        req.sheet, ctx.wb.sheet(req.sheet), &req.content_cells, &req.content_rects,
    ).map_err(|msg| *ctx.status = format!("{msg}，不能{label}"))
}

fn commit_fill_changes(
    host: &mut impl FillOpHost,
    action: sheetcore::undo::Action,
    notes: Option<sheetcore::undo::NoteUndoEdit>,
    validation: Option<Vec<sheetcore::dv::DataValidation>>,
    arrays: Option<sheetcore::undo::ArrayEdit>,
    recalc: sheetcore::tx::RecalcScope,
    keys: &[(usize, u32, u32)],
) -> Option<u64> {
    if validation.is_none() && arrays.is_none() {
        return host.commit_fill_notes_tx(action, notes, true, recalc, false, keys, false);
    }
    let mut refs = sheetcore::undo::MoveReferences::default();
    if let Some(old) = validation {
        refs.record_pasted_dv(host.ctx_mut().wb.sheet(action.focus.0), old);
    }
    refs.record_arrays(arrays);
    host.commit_fill_move_references_tx(action, notes, refs, true, recalc, true, keys, false)
}

fn visible_row_count(vis_rows: &[(u32, u32)]) -> u64 {
    vis_rows
        .iter()
        .map(|&(a, b)| u64::from(b - a) + 1)
        .fold(0u64, u64::saturating_add)
}

/// Rows compared at a time when two columns are matched run by run, so the first
/// difference ends the scan instead of listing a whole column first.
const STYLE_COMPARE_ROWS: u32 = 4096;

#[cfg(test)]
thread_local! {
    /// Style runs looked at by the fill preflight. A test holds this to the number
    /// of visible intervals plus style spans.
    static FILL_STYLE_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Walk the styles `style_of` gives for one column over `lo..=hi` as contiguous
/// runs in row order: the cell's own style, else the row's, else the column's.
/// Costs the overlapping runs and spans, never the row count.
fn visit_column_styles(
    sh: &sheetcore::Sheet,
    col: u32,
    lo: u32,
    hi: u32,
    visit: &mut impl FnMut(u32, u32, u16) -> std::ops::ControlFlow<()>,
) -> std::ops::ControlFlow<()> {
    use std::ops::ControlFlow::{Break, Continue};
    let col_st = sh.col_styles.get(&col).copied().unwrap_or(0);
    let inherited = |a: u32, b: u32, visit: &mut dyn FnMut(u32, u32, u16) -> std::ops::ControlFlow<()>| {
        let mut next = a;
        for span in sh.row_styles.spans_in_range(a, b) {
            if next < span.start {
                visit(next, span.start - 1, col_st)?;
            }
            visit(span.start, span.end, span.style_id)?;
            next = span.end + 1;
        }
        if next <= b { visit(next, b, col_st) } else { Continue(()) }
    };
    let mut visit = |a: u32, b: u32, st: u16| {
        #[cfg(test)]
        FILL_STYLE_RUNS.with(|n| n.set(n.get() + 1));
        visit(a, b, st)
    };
    let mut next = lo;
    let mut stopped = false;
    sh.styles.visit_rect_style_runs((lo, col, hi, col), |_, a, b, st| {
        let gap = if next < a { inherited(next, a - 1, &mut visit) } else { Continue(()) };
        next = b + 1;
        if gap.is_break() || visit(a, b, st).is_break() {
            stopped = true;
            return Break(());
        }
        Continue(())
    });
    if stopped {
        return Break(());
    }
    if next <= hi { inherited(next, hi, &mut visit) } else { Continue(()) }
}

/// `same_except_protection` compares whole formats. A table with many row styles
/// asks about the same few pairs again and again, so the answers are kept.
struct SameLook<'a> {
    styles: &'a sheetcore::style::StyleTable,
    known: HashMap<(u16, u16), bool>,
}

impl<'a> SameLook<'a> {
    fn new(styles: &'a sheetcore::style::StyleTable) -> Self {
        Self { styles, known: HashMap::new() }
    }

    fn same(&mut self, a: u16, b: u16) -> bool {
        a == b
            || *self
                .known
                .entry((a, b))
                .or_insert_with(|| self.styles.same_except_protection(a, b))
    }
}

/// 稀疏判断单列向右填充是否会改变任意目标格（或整列默认）样式，零百万行展开。
fn col_fill_right_styles_change(
    styles: &sheetcore::style::StyleTable,
    sh: &sheetcore::Sheet,
    src_col: u32,
    dst_col: u32,
    vis_rows: &[(u32, u32)],
    whole_col_copy: bool,
) -> bool {
    let mut look = SameLook::new(styles);
    let src_col_st = sh.col_styles.get(&src_col).copied().unwrap_or(0);
    let dst_col_st = sh.col_styles.get(&dst_col).copied().unwrap_or(0);
    let same_default = look.same(src_col_st, dst_col_st);
    if whole_col_copy && !same_default {
        return true;
    }
    let (Some(&(first, _)), Some(&(_, last))) = (vis_rows.first(), vis_rows.last()) else {
        return false;
    };
    // Rows without a style of their own on either cell share the row's style or the
    // two column defaults, so only cell styles can then make a difference.
    if same_default
        && !sh.styles.has_any_in_col_range(first, last, src_col)
        && !sh.styles.has_any_in_col_range(first, last, dst_col)
    {
        return false;
    }
    let (mut src, mut dst) = (Vec::new(), Vec::new());
    for &(vr1, vr2) in vis_rows {
        let mut lo = vr1;
        loop {
            let hi = vr2.min(lo.saturating_add(STYLE_COMPARE_ROWS - 1));
            for (col, runs) in [(src_col, &mut src), (dst_col, &mut dst)] {
                runs.clear();
                let _ = visit_column_styles(sh, col, lo, hi, &mut |_, end, st| {
                    runs.push((end, st));
                    std::ops::ControlFlow::Continue(())
                });
            }
            // Both lists cover lo..=hi without gaps.
            let (mut i, mut j) = (0, 0);
            while let (Some(&(src_end, a)), Some(&(dst_end, b))) = (src.get(i), dst.get(j)) {
                if !look.same(a, b) {
                    return true;
                }
                i += usize::from(src_end <= dst_end);
                j += usize::from(dst_end <= src_end);
            }
            if hi == vr2 {
                break;
            }
            lo = hi + 1;
        }
    }
    false
}

/// 稀疏判断多列向下填充是否会改变任意目标格样式，零百万行展开。
pub(crate) fn fill_down_rect_styles_change(
    styles: &sheetcore::style::StyleTable,
    sh: &sheetcore::Sheet,
    src_row: u32,
    c1: u32,
    c2: u32,
    vis_rows: &[(u32, u32)],
) -> bool {
    let mut look = SameLook::new(styles);
    (c1..=c2).any(|col| {
        let src_sid = sh.style_of(src_row, col);
        vis_rows.iter().any(|&(vr1, vr2)| {
            visit_column_styles(sh, col, vr1, vr2, &mut |_, _, st| {
                if look.same(st, src_sid) {
                    std::ops::ControlFlow::Continue(())
                } else {
                    std::ops::ControlFlow::Break(())
                }
            })
            .is_break()
        })
    })
}

/// 稀疏判断多列向右填充是否会改变任意目标格样式，零百万行展开。
pub(crate) fn multi_col_fill_right_styles_change(
    styles: &sheetcore::style::StyleTable,
    sh: &sheetcore::Sheet,
    src_col: u32,
    dst_c1: u32,
    dst_c2: u32,
    vis_rows: &[(u32, u32)],
) -> bool {
    (dst_c1..=dst_c2).any(|col| col_fill_right_styles_change(styles, sh, src_col, col, vis_rows, false))
}

/// Generate each lane in drag order. Both format preflight and the writer
/// must advance the sample index only when a destination is actually written.
pub(crate) fn smart_fill_steps(
    sh: &sheetcore::Sheet,
    (r1, c1, r2, c2): sheetcore::transfer::Rect,
    vertical: bool,
    forward: bool,
    lane: u32,
) -> impl Iterator<Item = u32> + '_ {
    let (first, last) = if vertical { (r1, r2) } else { (c1, c2) };
    let filtered = !sh.hidden_rows.is_empty();
    let merged = !sh.merges.is_empty();
    (0..=last - first)
        .map(move |i| if forward { first + i } else { last - i })
        .filter(move |&n| {
            let (r, c) = if vertical { (n, lane) } else { (lane, n) };
            (!filtered || !sh.hidden_rows.contains(&r)) && (!merged || fill_anchor(sh, r, c))
        })
}

/// 判断 4 向智能拖拽填充是否会改变任意目标单元格样式（与智能填充采样窗口和可见行映射一致）。
pub(crate) fn smart_fill_styles_change(
    styles: &sheetcore::style::StyleTable,
    sh: &sheetcore::Sheet,
    src_rect: (u32, u32, u32, u32),
    fill_rect: (u32, u32, u32, u32),
    target: u32,
    vertical: bool,
) -> bool {
    if sh.styles.is_empty() && sh.row_styles.is_empty() && sh.col_styles.is_empty() {
        return false;
    }
    if vertical && sh.styles.is_empty() && sh.row_styles.is_empty() {
        // Only column defaults exist: every row in the same column shares an identical style.
        return false;
    }
    if !vertical && sh.styles.is_empty() && sh.col_styles.is_empty() {
        // Only row defaults exist: every column in the same row shares an identical style.
        return false;
    }
    let (r1, c1, r2, c2) = src_rect;
    let (fr1, fc1, fr2, fc2) = fill_rect;
    let has_hidden = !sh.hidden_rows.is_empty();
    if vertical {
        let down = target > r2;
        let win_r1 = if down && r2 - r1 >= 1024 { r2 - 1023 } else { r1 };
        let win_r2 = if !down && r2 - r1 >= 1024 { r1 + 1023 } else { r2 };
        let mut src_rows: Vec<u32> = (win_r1..=win_r2)
            .filter(|r| !has_hidden || !sh.hidden_rows.contains(r))
            .collect();
        if src_rows.is_empty() {
            return false;
        }
        if !down {
            src_rows.reverse();
        }
        let mut src_styles = Vec::with_capacity(src_rows.len());
        for col in fc1..=fc2 {
            src_styles.clear();
            for &sr in &src_rows {
                src_styles.push(sh.style_of(sr, col));
            }
            let first_sid = src_styles[0];
            if src_styles.iter().all(|&s| s == first_sid)
                && sh.row_styles.is_empty()
                && sh.col_styles.get(&col).copied().unwrap_or(0) == first_sid
                && !sh.styles.has_any_in_col_range(fr1, fr2, col)
            {
                continue;
            }
            for (idx, tr) in smart_fill_steps(sh, fill_rect, true, down, col).enumerate() {
                if !styles.same_except_protection(sh.style_of(tr, col), src_styles[idx % src_styles.len()]) {
                    return true;
                }
            }
        }
        false
    } else {
        let right = target > c2;
        let win_c1 = if right && c2 - c1 >= 1024 { c2 - 1023 } else { c1 };
        let win_c2 = if !right && c2 - c1 >= 1024 { c1 + 1023 } else { c2 };
        let mut src_cols: Vec<u32> = (win_c1..=win_c2).collect();
        if src_cols.is_empty() {
            return false;
        }
        if !right {
            src_cols.reverse();
        }
        let mut src_styles = Vec::with_capacity(src_cols.len());
        for row in fr1..=fr2 {
            if has_hidden && sh.hidden_rows.contains(&row) {
                continue;
            }
            src_styles.clear();
            for &sc in &src_cols {
                src_styles.push(sh.style_of(row, sc));
            }
            for (idx, tc) in smart_fill_steps(sh, fill_rect, false, right, row).enumerate() {
                if !styles.same_except_protection(sh.style_of(row, tc), src_styles[idx % src_styles.len()]) {
                    return true;
                }
            }
        }
        false
    }
}

pub(crate) const HIDDEN_FORMULA_COPY_MSG: &str =
    "源单元格的公式已隐藏，写到其他单元格后会显示出来。请先撤销工作表保护";

fn hidden_formula_copy_blocked(
    host: &mut impl FillOpHost,
    src: (u32, u32, u32, u32),
    dst: (u32, u32, u32, u32),
) -> bool {
    let ctx = host.ctx_mut();
    let blocked =
        ctx.wb.sheet(ctx.sheet_idx).copy_reveals_hidden_formula(&ctx.wb.styles, src, dst);
    if blocked {
        *ctx.status = HIDDEN_FORMULA_COPY_MSG.into();
    }
    blocked
}

pub(crate) fn fill_access_requirements(
    sheet: usize,
    vis_rows: &[(u32, u32)],
    c1: u32,
    c2: u32,
    writes_cells: bool,
    writes_styles: bool,
) -> AccessRequirements {
    let mut req = AccessRequirements::for_sheet(sheet);
    for &(vr1, vr2) in vis_rows {
        let rect = (vr1, c1, vr2, c2);
        if writes_cells {
            req = req.with_content_rect(rect);
        }
        if writes_styles {
            req = req.with_format_rect(rect);
        }
    }
    req
}

fn visible_rects_for_filter(
    sh: &sheetcore::Sheet,
    rects: &[(u32, u32, u32, u32)],
) -> Vec<(u32, u32, u32, u32)> {
    if sh.hidden_rows.is_empty() {
        return rects.to_vec();
    }
    let mut out = Vec::with_capacity(rects.len());
    for &(r1, c1, r2, c2) in rects {
        let mapped = MappedRows::visible_in_range(sh, r1, r2, RowFilterMode::FilterHiddenOnly);
        out.extend(mapped.rects(c1, c2));
    }
    out
}

/// Read-only bbox + two-tier row-interval binary-search index over selection rects for O(log K) clear preflights.
/// Splits short (`<= 64` rows) and tall (`> 64` rows) rects so combining a whole-column selection
/// with thousands of single-row selections never saturates the short tier's `prefix_max_r2`.
pub(crate) struct ClearRectIndex {
    bbox: (u32, u32, u32, u32),
    short: Vec<(u32, u32, u32, u32)>,
    short_prefix_max_r2: Vec<u32>,
    tall: Vec<(u32, u32, u32, u32)>,
    tall_prefix_max_r2: Vec<u32>,
}

impl ClearRectIndex {
    const SHORT_MAX_SPAN: u32 = 64;

    fn build_tier(rects: &mut [(u32, u32, u32, u32)]) -> Vec<u32> {
        rects.sort_unstable_by_key(|&(r1, c1, r2, c2)| (r1, c1, r2, c2));
        let mut prefix_max_r2 = Vec::with_capacity(rects.len());
        let mut cur_max_r2 = 0u32;
        for &(_, _, r2, _) in rects.iter() {
            cur_max_r2 = cur_max_r2.max(r2);
            prefix_max_r2.push(cur_max_r2);
        }
        prefix_max_r2
    }

    #[inline]
    fn tier_any<F: FnMut((u32, u32, u32, u32)) -> bool>(
        sorted: &[(u32, u32, u32, u32)],
        prefix_max_r2: &[u32],
        ar1: u32,
        ar2: u32,
        mut pred: F,
    ) -> bool {
        if sorted.is_empty() {
            return false;
        }
        let start = prefix_max_r2.partition_point(|&end| end < ar1);
        let end = sorted.partition_point(|r| r.0 <= ar2);
        if start >= end {
            return false;
        }
        sorted[start..end].iter().copied().any(&mut pred)
    }

    pub(crate) fn new(rects: &[(u32, u32, u32, u32)]) -> Option<Self> {
        if rects.is_empty() {
            return None;
        }
        let mut min_r = u32::MAX;
        let mut min_c = u32::MAX;
        let mut max_r = 0u32;
        let mut max_c = 0u32;
        let mut short = Vec::new();
        let mut tall = Vec::new();
        for &(a, b, c, d) in rects {
            let (r1, r2) = (a.min(c), a.max(c));
            let (c1, c2) = (b.min(d), b.max(d));
            min_r = min_r.min(r1);
            min_c = min_c.min(c1);
            max_r = max_r.max(r2);
            max_c = max_c.max(c2);
            if r2 - r1 <= Self::SHORT_MAX_SPAN {
                short.push((r1, c1, r2, c2));
            } else {
                tall.push((r1, c1, r2, c2));
            }
        }
        let short_prefix_max_r2 = Self::build_tier(&mut short);
        let tall_prefix_max_r2 = Self::build_tier(&mut tall);
        Some(Self {
            bbox: (min_r, min_c, max_r, max_c),
            short,
            short_prefix_max_r2,
            tall,
            tall_prefix_max_r2,
        })
    }

    #[inline]
    fn overlaps_rect(&self, ar1: u32, ac1: u32, ar2: u32, ac2: u32) -> bool {
        let (ar1, ar2) = (ar1.min(ar2), ar1.max(ar2));
        let (ac1, ac2) = (ac1.min(ac2), ac1.max(ac2));
        if ar1 > self.bbox.2 || ar2 < self.bbox.0 || ac1 > self.bbox.3 || ac2 < self.bbox.1 {
            return false;
        }
        let hits = |(br1, bc1, br2, bc2)| ar1 <= br2 && br1 <= ar2 && ac1 <= bc2 && bc1 <= ac2;
        Self::tier_any(&self.short, &self.short_prefix_max_r2, ar1, ar2, hits)
            || Self::tier_any(&self.tall, &self.tall_prefix_max_r2, ar1, ar2, hits)
    }

    #[inline]
    pub(crate) fn contains_point(&self, r: u32, c: u32) -> bool {
        self.overlaps_rect(r, c, r, c)
    }

    fn array_edit(
        &self, si: usize, sh: &sheetcore::Sheet,
    ) -> Result<Option<sheetcore::undo::ArrayEdit>, &'static str> {
        if sh.arrays.is_empty() {
            return Ok(None);
        }
        let rects: Vec<_> = self.short.iter().chain(&self.tall).copied().collect();
        sheetcore::undo::ArrayEdit::plan_overwrite(si, sh, &[], &rects)
    }
}

fn dv_intersects_rects(sh: &sheetcore::Sheet, rects: &[(u32, u32, u32, u32)]) -> bool {
    if sh.dv.is_empty() {
        return false;
    }
    let Some(idx) = ClearRectIndex::new(rects) else {
        return false;
    };
    sh.dv.iter().any(|rule| {
        rule.ranges
            .iter()
            .any(|&(ar1, ac1, ar2, ac2)| idx.overlaps_rect(ar1, ac1, ar2, ac2))
    })
}

fn cell_ref_hits_clear_index(
    sh: &sheetcore::Sheet,
    idx: &ClearRectIndex,
    k: &CellRef,
) -> bool {
    if idx.contains_point(k.row, k.col) {
        return true;
    }
    sh.merge_at(k.row, k.col).is_some_and(|(mr1, mc1, mr2, mc2)| {
        (k.row, k.col) == (mr1, mc1)
            && !sh.hidden_rows.contains(&mr1)
            && idx.overlaps_rect(mr1, mc1, mr2, mc2)
    })
}

fn rects_overlap_any_pivot_indexed(
    host: &mut impl FillOpHost,
    si: usize,
    idx: &ClearRectIndex,
) -> bool {
    let ctx = host.ctx_mut();
    let sid = ctx.wb.sheet(si).identity;
    ctx.wb
        .pivots
        .iter()
        .any(|p| p.target_sheet == si && idx.overlaps_rect(p.rect.0, p.rect.1, p.rect.2, p.rect.3))
        || ctx.wb.external_pivots.iter().any(|ep| {
            ep.sheet_id == sid && idx.overlaps_rect(ep.rect.0, ep.rect.1, ep.rect.2, ep.rect.3)
        })
}

/// 选区附属批注/评论快照（为 M3a `CellTransferPolicy` 统一载荷迁移做准备）。
struct TransferredAnnotations {
    notes: Vec<((u32, u32), sheetcore::notes::Note)>,
    threads: Vec<((u32, u32), sheetcore::notes::ThreadedComment)>,
    note_before: BTreeMap<(u32, u32), Option<sheetcore::notes::Note>>,
    thread_before: BTreeMap<(u32, u32), Option<sheetcore::notes::ThreadedComment>>,
}

impl TransferredAnnotations {
    fn capture(
        sh: &sheetcore::Sheet,
        src: (u32, u32, u32, u32),
        dst: (u32, u32, u32, u32),
        clear_source: bool,
    ) -> Self {
        let (r1, c1, r2, c2) = src;
        let (nr1, nc1, nr2, nc2) = dst;
        let notes: Vec<_> = sh
            .notes
            .iter()
            .filter(|(k, _)| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
            .map(|(k, v)| ((k.row - r1, k.col - c1), v.clone()))
            .collect();
        let threads: Vec<_> = sh
            .threads
            .iter()
            .filter(|(k, _)| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
            .map(|(k, v)| ((k.row - r1, k.col - c1), v.clone()))
            .collect();
        let mut note_before = BTreeMap::new();
        let mut thread_before = BTreeMap::new();
        let in_affected = |r: u32, c: u32| {
            let in_dst = r >= nr1 && r <= nr2 && c >= nc1 && c <= nc2;
            let in_src = clear_source && r >= r1 && r <= r2 && c >= c1 && c <= c2;
            in_dst || in_src
        };
        for (&k, n) in &sh.notes {
            if in_affected(k.row, k.col) {
                note_before.insert((k.row, k.col), Some(n.clone()));
            }
        }
        for &((dr0, dc0), _) in &notes {
            note_before.entry((nr1 + dr0, nc1 + dc0)).or_insert(None);
        }
        for (&k, tc) in &sh.threads {
            if in_affected(k.row, k.col) {
                thread_before.insert((k.row, k.col), Some(tc.clone()));
            }
        }
        for &((dr0, dc0), _) in &threads {
            thread_before.entry((nr1 + dr0, nc1 + dc0)).or_insert(None);
        }
        Self {
            notes,
            threads,
            note_before,
            thread_before,
        }
    }

    fn apply_to_sheet(
        &mut self,
        sh: &mut sheetcore::Sheet,
        dst_origin: (u32, u32),
    ) {
        let (nr1, nc1) = dst_origin;
        let mut notes_changed = false;
        let mut threads_changed = false;
        for &(r, c) in self.note_before.keys() {
            if sh.notes.remove(&CellRef::new(r, c)).is_some() {
                notes_changed = true;
            }
        }
        for &(r, c) in self.thread_before.keys() {
            if sh.threads.remove(&CellRef::new(r, c)).is_some() {
                threads_changed = true;
            }
        }
        for ((r, c), mut n) in std::mem::take(&mut self.notes) {
            n.r = nr1 + r;
            n.c = nc1 + c;
            sh.notes.insert(CellRef::new(nr1 + r, nc1 + c), n);
            notes_changed = true;
        }
        for ((r, c), mut tc) in std::mem::take(&mut self.threads) {
            tc.r = nr1 + r;
            tc.c = nc1 + c;
            sh.threads.insert(CellRef::new(nr1 + r, nc1 + c), tc);
            threads_changed = true;
        }
        if notes_changed {
            sh.notes_dirty = true;
        }
        if threads_changed {
            sh.threads_dirty = true;
        }
    }

    fn finish_undo_edit(
        self,
        sh: &sheetcore::Sheet,
        si: usize,
        links: Vec<(usize, (u32, u32), Option<sheetcore::hyperlinks::Hyperlink>, Option<sheetcore::hyperlinks::Hyperlink>)>,
    ) -> sheetcore::undo::NoteUndoEdit {
        let mut edit = sheetcore::undo::NoteUndoEdit {
            links,
            ..Default::default()
        };
        for ((r, c), before_n) in self.note_before {
            let after_n = sh.notes.get(&CellRef::new(r, c)).cloned();
            if before_n != after_n {
                edit.notes.push((si, (r, c), before_n, after_n));
            }
        }
        for ((r, c), before_tc) in self.thread_before {
            let after_tc = sh.threads.get(&CellRef::new(r, c)).cloned();
            if before_tc != after_tc {
                edit.threads.push((si, (r, c), before_tc, after_tc));
            }
        }
        edit.retain_unchanged_note_baselines(|_, k| sh.notes.get(&k));
        edit
    }
}

// ============================================================================
// 1. Fill Handle & Ctrl+D / Ctrl+R Operations
// ============================================================================

/// 双击填充柄时的终点：看左右相邻列谁有连续数据（解析合并主格并自动跳过筛选与手动隐藏行；
/// 左右相邻列均为空时，回退扫描选区列下方连续非空区域）。
pub(crate) fn fill_down_limit(sh: &sheetcore::Sheet, r2: u32, c1: u32, c2: u32) -> u32 {
    let is_hidden = |r: u32| sh.hidden_rows.contains(&r) || sh.hidden_rows_user.contains(&r);
    let has_merges = !sh.merges.is_empty();
    let cell_non_blank = |r: u32, c: u32| -> bool {
        let (ar, ac) = if has_merges {
            sh.merge_at(r, c).map_or((r, c), |(mr1, mc1, _, _)| (mr1, mc1))
        } else {
            (r, c)
        };
        sh.get(ar, ac).is_some_and(|cell| !cell.is_blank())
    };
    let mut first_vis = r2 + 1;
    while first_vis < 1_048_576 && is_hidden(first_vis) {
        first_vis += 1;
    }
    if first_vis >= 1_048_576 {
        return r2;
    }
    let neighbour = if c1 > 0 && cell_non_blank(first_vis, c1 - 1) {
        Some(c1 - 1)
    } else if c2 + 1 < sheetcore::sync::MAX_COLS && cell_non_blank(first_vis, c2 + 1) {
        Some(c2 + 1)
    } else {
        None
    };
    let mut r = first_vis;
    let mut last_non_empty = r2;
    if let Some(nc) = neighbour {
        while r < 1_048_576 {
            if is_hidden(r) {
                r += 1;
                continue;
            }
            if cell_non_blank(r, nc) {
                last_non_empty = r;
                r += 1;
            } else {
                break;
            }
        }
        return last_non_empty;
    }
    if !(c1..=c2).any(|col| cell_non_blank(first_vis, col)) {
        return r2;
    }
    while r < 1_048_576 {
        if is_hidden(r) {
            r += 1;
            continue;
        }
        if (c1..=c2).any(|col| cell_non_blank(r, col)) {
            last_non_empty = r;
            r += 1;
        } else {
            break;
        }
    }
    last_non_empty
}

/// A directional fill has one independent source per column (down) or row
/// (right). A merge across those lanes would combine different source inputs.
/// An aligned merge consumes one destination, at its top-left cell only.
pub(crate) fn check_fill_merges(
    sh: &sheetcore::Sheet,
    (r1, c1, r2, c2): sheetcore::transfer::Rect,
    vertical: bool,
) -> Result<bool, &'static str> {
    let merges = sh.merges_overlapping_rect(r1, c1, r2, c2);
    for &(top, left, bottom, right) in &merges {
        if top < r1 || left < c1 || bottom > r2 || right > c2
            || (vertical && left != right) || (!vertical && top != bottom)
        {
            return Err("填充范围只覆盖部分合并单元格或包含多个填充源，请调整选区");
        }
    }
    Ok(!merges.is_empty())
}

#[inline]
pub(crate) fn fill_anchor(sh: &sheetcore::Sheet, row: u32, col: u32) -> bool {
    sh.merge_at(row, col).is_none_or(|(r, c, _, _)| (row, col) == (r, c))
}

/// A one-line shortcut reads its neighbour outside the selection. In particular
/// the row above a target may be the hidden end of a vertical merge.
fn fill_line_uses_anchors(sh: &sheetcore::Sheet, (r1, c1, r2, c2): sheetcore::transfer::Rect) -> bool {
    sh.merges_overlapping_rect(r1, c1, r2, c2).into_iter().all(|(top, left, bottom, right)| {
        top >= r1 && left >= c1 && bottom.min(r2) == top && right.min(c2) == left
    })
}

/// Validation also follows the actual write set. Keep the ordinary path and
/// workbooks without validation free of mask allocations.
pub(crate) fn fill_validation_mask(
    sh: &sheetcore::Sheet,
    (r1, c1, r2, c2): sheetcore::transfer::Rect,
    (sr1, sc1, sr2, sc2): sheetcore::transfer::Rect,
    intervals: &[(u32, u32)],
    vertical: bool,
) -> Option<Vec<sheetcore::transfer::Rect>> {
    if sh.merges.is_empty() || sh.arrays.is_empty() && !sh.dv.iter().flat_map(|rule| &rule.ranges).any(|&(a, b, z, d)| {
        a <= r2.max(sr2) && z >= r1.min(sr1) && b <= c2.max(sc2) && d >= c1.min(sc1)
    }) {
        return None;
    }
    let mut cuts = sh.merges_overlapping_rect(r1, c1, r2, c2);
    if cuts.is_empty() {
        return None;
    }
    // The anchor may be in the source row/column itself. Remove the tail
    // relative to that original anchor, before clipping to the destination.
    for rect in &mut cuts {
        if vertical { rect.0 += 1; } else { rect.1 += 1; }
    }
    if !vertical || c1 == c2 {
        // Horizontal cuts are single-row bands. In one column the vertical
        // cuts are also disjoint and can be subtracted directly.
        cuts.sort_unstable();
        let targets: Vec<_> = intervals.iter().map(|&(a, b)| (a, c1, b, c2)).collect();
        return Some(sheetcore::transfer::remaining_ranges(&targets, &cuts));
    }

    // Vertical merges in different columns may be staggered. Maintain the
    // writable column spans as rows enter/leave a merge or a filter band.
    // Every event costs O(log width), plus the number of output rectangles.
    let mut events = Vec::with_capacity((cuts.len() + intervals.len()) * 2);
    for (top, col, bottom, _) in cuts {
        events.push((top, true, Some(col)));
        events.push((bottom + 1, false, Some(col)));
    }
    for &(a, b) in intervals {
        events.push((a, true, None));
        events.push((b + 1, false, None));
    }
    events.sort_unstable();
    let mut spans = BTreeMap::from([(c1, c2)]);
    let mut visible = false;
    let mut start = r1;
    let mut mask = Vec::new();
    for (row, entering, col) in events {
        if visible && row > start {
            mask.extend(spans.iter().map(|(&left, &right)| (start, left, row - 1, right)));
        }
        start = row;
        let Some(col) = col else {
            visible = entering;
            continue;
        };
        if entering {
            if let Some((&left, &right)) = spans.range(..=col).next_back()
                && col <= right
            {
                spans.remove(&left);
                if left < col { spans.insert(left, col - 1); }
                if right > col { spans.insert(col + 1, right); }
            }
        } else {
            let mut left = col;
            if let Some((&a, &b)) = spans.range(..col).next_back()
                && b + 1 == col
            {
                spans.remove(&a);
                left = a;
            }
            let right = spans.remove(&(col + 1)).unwrap_or(col);
            spans.insert(left, right);
        }
    }
    Some(mask)
}

/// Ctrl+D / Ctrl+R：用选区首行（首列）填满整个选区，公式按位移调整（自动跳过筛选隐藏行）；
/// 单行按 Ctrl+D 时从上方最近可见行复制到当前行，单列按 Ctrl+R 时从左侧一列复制到当前列（Excel 同款）。
pub(crate) fn fill_cmd(host: &mut impl FillOpHost, down: bool) {
    if host.edit_blocked() || !host.finish_edit_for_selection_command() {
        return;
    }
    let (r1, c1, r2, c2) = host.sel_rect();
    let label = if down { "向下填充" } else { "向右填充" };
    let policy = CellTransferPolicy::for_op(TransferOpKind::Fill);
    let (si, manual) = {
        let ctx = host.ctx_mut();
        (ctx.sheet_idx, ctx.manual_calc || ctx.wb.calc_manual)
    };
    // 单行 Ctrl+D（复制上一可见行）或单列 Ctrl+R（复制左侧一列）
    if (down && r2 == r1) || (!down && c2 == c1) {
        if down {
            if r1 == 0 {
                return;
            }
            if host.ctx_mut().wb.sheet(si).hidden_rows.contains(&r1) {
                *host.ctx_mut().status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
                return;
            }
            let src_row = {
                let ctx = host.ctx_mut();
                let sh = ctx.wb.sheet(si);
                (0..r1).rev().find(|r| !sh.hidden_rows.contains(r))
            };
            let Some(src_row) = src_row else {
                return;
            };
            let sh = host.ctx_mut().wb.sheet(si);
            if !fill_line_uses_anchors(sh, (src_row, c1, src_row, c2))
                || !fill_line_uses_anchors(sh, (r1, c1, r1, c2))
            {
                *host.ctx_mut().status = "填充源或目标包含合并单元格的非首格，请调整选区".into();
                return;
            }
            let gate = sheetcore::undo::rect_keys(r1, c1, r1, c2);
            if host.rect_overlaps_any_pivot(si, (r1, c1, r1, c2)) {
                *host.ctx_mut().status = "不能在数据透视表区域内填充".into();
                return;
            }
            if hidden_formula_copy_blocked(host, (src_row, c1, src_row, c2), (r1, c1, r1, c2)) {
                return;
            }
            let ctx = host.ctx_mut();
            let (styles, sh) = (&ctx.wb.styles, ctx.wb.sheet(si));
            let runs_change = fill_runs_change(sh, &[(r1, r1)], c1, c2, src_row, true);
            let styles_change = runs_change || (policy.writes_styles()
                && (c1..=c2).any(|col| {
                    !styles.same_except_protection(sh.style_of(r1, col), sh.style_of(src_row, col))
                }));
            let req = fill_access_requirements(
                si,
                &[(r1, r1)],
                c1,
                c2,
                policy.writes_cells(),
                styles_change,
            );
            let Ok(array_edit) = preflight_fill(host, &req, label) else { return };
            let w = c2 - c1 + 1;
            let Some(dv_plan) = CellTransferPlan::for_fill(
                policy,
                si,
                SourceAxis::Contiguous {
                    start: src_row,
                    len: 1,
                },
                SourceAxis::Contiguous { start: c1, len: w },
                MappedRows::contiguous(r1, 1).unwrap(),
                c1,
                w,
            ) else {
                return;
            };
            let (dv_clip, carry_dv) = {
                let ctx = host.ctx_mut();
                let sh = ctx.wb.sheet(si);
                let clip = clipboard::CopiedValidations::capture(
                    sh,
                    (src_row, c1, src_row, c2),
                    None,
                    None,
                );
                let carry = policy.writes_data_validation() && clip.touches_plan(sh, &dv_plan);
                (clip, carry)
            };
            if !host.can_paste_validations(carry_dv) {
                return;
            }
            let room_original = host.room_paste_original(carry_dv || runs_change || array_edit.is_some());
            let (before_dv, before_rich, txn) = {
                let ctx = host.ctx_mut();
                let before_dv = carry_dv.then(|| ctx.wb.sheet(si).dv.clone());
                let before_rich = capture_rich_before_coords(ctx.wb.sheet(si), &gate);
                let mut formulas = sheetcore::refs::FillFormulas::default();
                let txn = capture_sheet_txn(ctx.wb, si, &gate);
                let protected = ctx.wb.sheet(si).protection.as_ref().is_some_and(|p| p.sheet);
                let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
                let mut styles =
                    std::mem::replace(&mut ctx.wb.styles, sheetcore::style::StyleTable::new());
                let sh = ctx.wb.sheet_mut(si);
                for col in c1..=c2 {
                    let src = sh.authored_input(src_row, col).map(|c| c.into_owned());
                    let sid = sh.style_of(src_row, col);
                    let sid = if policy.writes_styles() && protected {
                        styles.protected_format_id(sh.style_of(r1, col), sid, &mut prot_cache)
                    } else {
                        sid
                    };
                    if policy.writes_cells() {
                        match src {
                            Some(cell) => {
                                let mut after = policy
                                    .transform_cell(&cell, |f| {
                                        formulas.translate(f, i64::from(r1 - src_row), 0)
                                    })
                                    .unwrap_or_default();
                                settle_fill(sh.authored_input(r1, col).as_deref(), &mut after, manual);
                                if after.is_blank() {
                                    if !sh.input_state(r1, col).is_spill_tail() {
                                        sh.remove(r1, col);
                                    }
                                } else {
                                    sh.set(r1, col, after);
                                }
                            }
                            None => {
                                if !sh.input_state(r1, col).is_spill_tail()
                                    && sh.authored_input(r1, col).is_some()
                                {
                                    sh.remove(r1, col);
                                }
                            }
                        }
                    }
                    copy_fill_metadata(sh, (src_row, col), (r1, col), true);
                    if policy.writes_styles() && sh.style_of(r1, col) != sid {
                        sh.set_style(r1, col, sid);
                    }
                }
                if carry_dv {
                    dv_clip.paste_plan(sh, &dv_plan);
                }
                ctx.wb.styles = styles;
                (before_dv, before_rich, txn)
            };
            if let Some(edit) = &array_edit {
                host.ctx_mut().wb.apply_array_edits(std::slice::from_ref(edit));
            }
            if let Some(original) = room_original {
                if host.submit_room_paste(original, false, false) {
                    host.set_repeat_action(RepeatAction::FillDown);
                }
                return;
            }
            let (deltas, changed_old_dv, rich_notes, focus, style_sids) = {
                let ctx = host.ctx_mut();
                let sh = ctx.wb.sheet(si);
                let deltas = sheetcore::undo::finish(txn, sh);
                let changed_old_dv = before_dv.filter(|old| *old != sh.dv);
                let rich_notes = finish_rich_note_edit(si, sh, before_rich);
                let style_sids: Vec<(u32, u32, u16)> = deltas
                    .iter()
                    .filter(|d| d.before_style != d.after_style)
                    .map(|d| (d.row, d.col, d.after_style))
                    .collect();
                (deltas, changed_old_dv, rich_notes, (si, ctx.sel.0, ctx.sel.1), style_sids)
            };
            let cell_keys = delta_cell_keys(&deltas);
            let recalc = if cell_keys.is_empty() {
                sheetcore::tx::RecalcScope::None
            } else {
                sheetcore::tx::RecalcScope::Cells(cell_keys.clone())
            };
            let action = make_fill_action(label, deltas, focus);
            let delegated_sync_ok = host.has_net()
                && array_edit.is_none() && changed_old_dv.is_none()
                && rich_notes
                    .as_ref()
                    .is_none_or(|rn| rn.rich.iter().all(|(_, _, _, a)| a.is_none()));
            let _delegated_scope = delegated_sync_ok
                .then(crate::collab_session::scoped_delegated_post_commit_sync);
            let committed = commit_fill_changes(
                host, action, rich_notes, changed_old_dv, array_edit, recalc, &cell_keys,
            );
            if committed.is_some() {
                if !style_sids.is_empty() && host.in_room() {
                    let style_wire: Vec<_> = {
                        let ctx = host.ctx_mut();
                        style_sids
                            .into_iter()
                            .map(|(r, c, sid)| (r, c, ctx.wb.styles.get(sid).clone()))
                            .collect()
                    };
                    host.queue_or_broadcast_style(si, style_wire);
                }
                host.set_repeat_action(RepeatAction::FillDown);
                *host.ctx_mut().status = format!("已从第 {} 行向下填充", src_row + 1);
            }
        } else {
            if c1 == 0 {
                return;
            }
            let src_col = c1 - 1;
            let sh = host.ctx_mut().wb.sheet(si);
            if !fill_line_uses_anchors(sh, (r1, src_col, r2, src_col))
                || !fill_line_uses_anchors(sh, (r1, c1, r2, c1))
            {
                *host.ctx_mut().status = "填充源或目标包含合并单元格的非首格，请调整选区".into();
                return;
            }
            if hidden_formula_copy_blocked(host, (r1, src_col, r2, src_col), (r1, c1, r2, c1)) {
                return;
            }
            let row_count = (r2 - r1 + 1) as u64;
            let in_room = host.in_room();
            if in_room && row_count > 200_000 {
                *host.ctx_mut().status = "填充范围过大（协作模式单次最多支持 20 万个单元格）".into();
                return;
            }
            if host.rect_overlaps_any_pivot(si, (r1, c1, r2, c1)) {
                *host.ctx_mut().status = "不能在数据透视表区域内填充".into();
                return;
            }
            if !in_room && row_count > sheetcore::undo::COW_BATCH_THRESHOLD as u64 {
                let (has_hidden, vis_rows, whole_col_copy, src_col_st, dst_col_st) = {
                    let ctx = host.ctx_mut();
                    let sh = ctx.wb.sheet(si);
                    let mapped =
                        MappedRows::visible_in_range(sh, r1, r2, RowFilterMode::FilterHiddenOnly);
                    let has_hidden = mapped.is_filtered();
                    let vis_rows = mapped.intervals();
                    let whole_col_copy =
                        !has_hidden && r1 == 0 && r2 == sheetcore::sync::MAX_ROWS - 1;
                    let src_col_st = sh.col_styles.get(&src_col).copied().unwrap_or(0);
                    let dst_col_st = sh.col_styles.get(&c1).copied().unwrap_or(0);
                    (has_hidden, vis_rows, whole_col_copy, src_col_st, dst_col_st)
                };
                if vis_rows.is_empty() {
                    *host.ctx_mut().status = "选区内没有可填充的可见单元格（筛选隐藏行已保留）".into();
                    return;
                }
                // 非整列或列样式不一致时需要逐行稠密写入，在克隆整表与进入稠密循环前按面积上限拦截。
                if !(whole_col_copy || src_col_st == dst_col_st)
                    && visible_row_count(&vis_rows) > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64
                {
                    *host.ctx_mut().status = "填充范围过大（单次最多支持 50 万个单元格）".into();
                    return;
                }
                let styles_change = {
                    let ctx = host.ctx_mut();
                    let sh = ctx.wb.sheet(si);
                    fill_runs_change(sh, &vis_rows, c1, c1, src_col, false)
                        || policy.writes_styles()
                            && col_fill_right_styles_change(
                                &ctx.wb.styles,
                                sh,
                                src_col,
                                c1,
                                &vis_rows,
                                whole_col_copy,
                            )
                };
                let req = fill_access_requirements(
                    si,
                    &vis_rows,
                    c1,
                    c1,
                    policy.writes_cells(),
                    styles_change,
                );
                let Ok(array_edit) = preflight_fill(host, &req, label) else { return };
                let carry_dv = policy.writes_data_validation() && {
                    let ctx = host.ctx_mut();
                    clipboard::CopiedValidations::touches_horizontal_intervals(
                        ctx.wb.sheet(si),
                        src_col,
                        c1,
                        c1,
                        &vis_rows,
                    )
                };
                if !host.can_paste_validations(carry_dv) {
                    return;
                }
                let (before_sheet, changed, sample, has_formula, dv_changed, col_style_changed) = {
                    let ctx = host.ctx_mut();
                    let before_sheet = ctx.wb.sheet(si).clone();
                    let mut formulas = sheetcore::refs::FillFormulas::default();
                    let mut changed = 0usize;
                    let mut sample = Vec::with_capacity(sheetcore::revision::MAX_CELLS);
                    let mut has_formula = false;
                    let protected = before_sheet.protection.as_ref().is_some_and(|p| p.sheet);
                    let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
                    let mut styles = std::mem::replace(
                        &mut ctx.wb.styles,
                        sheetcore::style::StyleTable::new(),
                    );
                    {
                        let sh = ctx.wb.sheet_mut(si);
                        let src_col_st = before_sheet.col_styles.get(&src_col).copied().unwrap_or(0);
                        let dst_col_st = before_sheet.col_styles.get(&c1).copied().unwrap_or(0);
                        let whole_col_copy =
                            !has_hidden && r1 == 0 && r2 == sheetcore::sync::MAX_ROWS - 1;
                        let src_col_st = if protected {
                            styles.protected_format_id(dst_col_st, src_col_st, &mut prot_cache)
                        } else {
                            src_col_st
                        };
                        if whole_col_copy && src_col_st != dst_col_st {
                            if src_col_st != 0 {
                                sh.col_styles.insert(c1, src_col_st);
                            } else {
                                sh.col_styles.remove(&c1);
                            }
                            sh.col_styles_dirty = true;
                        }
                        let mut apply_row = |sh: &mut sheetcore::Sheet, row: u32| {
                            let src_opt = before_sheet
                                .authored_input(row, src_col)
                                .map(|c| c.into_owned());
                            let src_sid = before_sheet.style_of(row, src_col);
                            let mut after = match src_opt {
                                Some(source) => {
                                    has_formula |= source.formula.is_some();
                                    policy
                                        .transform_cell(&source, |f| formulas.translate(f, 0, 1))
                                        .unwrap_or_default()
                                }
                                None => Cell::default(),
                            };
                            let before_state = before_sheet.input_state(row, c1);
                            let before_is_spill = before_state.is_spill_tail();
                            let before_cell = before_state.input.map(|c| c.into_owned());
                            settle_fill(before_cell.as_ref(), &mut after, manual);
                            let before_style = before_sheet.style_of(row, c1);
                            let src_sid = if protected {
                                styles.protected_format_id(before_style, src_sid, &mut prot_cache)
                            } else {
                                src_sid
                            };
                            let cell_same = before_cell.as_ref() == Some(&after)
                                || (after.is_blank() && before_cell.is_none());
                            if cell_same && before_style == src_sid && fill_metadata_same(sh, (row, src_col), (row, c1)) {
                                if sh.style_of(row, c1) != src_sid {
                                    sh.set_style(row, c1, src_sid);
                                }
                                return;
                            }
                            if sample.len() < sheetcore::revision::MAX_CELLS {
                                sample.push(sheetcore::undo::CellDelta {
                                    dynamic: None,
                                    sheet: si,
                                    row,
                                    col: c1,
                                    before: before_cell.unwrap_or_default(),
                                    after: after.clone(),
                                    before_style,
                                    after_style: src_sid,
                                });
                            }
                            if after.is_blank() {
                                if !before_is_spill {
                                    sh.remove(row, c1);
                                }
                            } else {
                                sh.set(row, c1, after);
                                copy_fill_metadata(sh, (row, src_col), (row, c1), true);
                            }
                            if sh.style_of(row, c1) != src_sid {
                                sh.set_style(row, c1, src_sid);
                            }
                            changed += 1;
                        };
                        if whole_col_copy || src_col_st == dst_col_st {
                            for &(vr1, vr2) in &vis_rows {
                                let mut rows_set = BTreeSet::new();
                                for (k, _) in before_sheet.iter_rect((vr1, src_col, vr2, src_col)) {
                                    rows_set.insert(k.row);
                                }
                                for (k, _) in before_sheet.iter_rect((vr1, c1, vr2, c1)) {
                                    rows_set.insert(k.row);
                                }
                                for (k, _) in before_sheet.styles.iter_rect((vr1, src_col, vr2, src_col)) {
                                    rows_set.insert(k.row);
                                }
                                for (k, _) in before_sheet.styles.iter_rect((vr1, c1, vr2, c1)) {
                                    rows_set.insert(k.row);
                                }
                                for row in rows_set {
                                    apply_row(sh, row);
                                }
                            }
                        } else {
                            for &(vr1, vr2) in &vis_rows {
                                for row in vr1..=vr2 {
                                    apply_row(sh, row);
                                }
                            }
                        }
                        if carry_dv {
                            clipboard::CopiedValidations::fill_horizontal_intervals(
                                sh,
                                src_col,
                                c1,
                                c1,
                                &vis_rows,
                            );
                        }
                    }
                    ctx.wb.styles = styles;
                    let dv_changed = before_sheet.dv != ctx.wb.sheet(si).dv;
                    let col_style_changed = before_sheet.col_styles != ctx.wb.sheet(si).col_styles;
                    (before_sheet, changed, sample, has_formula, dv_changed, col_style_changed)
                };
                if let Some(edit) = &array_edit {
                    host.ctx_mut().wb.apply_array_edits(std::slice::from_ref(edit));
                }
                if array_edit.is_some() || changed > 0 || dv_changed || col_style_changed {
                    let (focus, recalc) = {
                        let ctx = host.ctx_mut();
                        ctx.wb.calc_manual |= ctx.manual_calc;
                        let recalc = if array_edit.is_some() || has_formula || ctx.has_deps {
                            sheetcore::tx::RecalcScope::Full
                        } else {
                            sheetcore::tx::RecalcScope::None
                        };
                        ((si, ctx.sel.0, ctx.sel.1), recalc)
                    };
                    if host
                        .commit_fill_cow_batch_tx(label, si, &before_sheet, focus, recalc, dv_changed || array_edit.is_some())
                        .is_some()
                    {
                        host.record_cow_batch_revision_and_audit(
                            label,
                            si,
                            &before_sheet,
                            &sample,
                            changed,
                        );
                        host.set_repeat_action(RepeatAction::FillRight);
                    }
                }
                crate::recalc_sched::dispose_large_value(before_sheet);
                *host.ctx_mut().status = format!("已从 {} 列向右填充", col_label(src_col));
                return;
            }
            let mapped_rows = {
                let ctx = host.ctx_mut();
                MappedRows::visible_in_range(
                    ctx.wb.sheet(si),
                    r1,
                    r2,
                    RowFilterMode::FilterHiddenOnly,
                )
            };
            if mapped_rows.is_empty() {
                return;
            }
            let vis_intervals = mapped_rows.intervals();
            let gate = mapped_rows.keys(c1, c1);
            let ctx = host.ctx_mut();
            let (styles, sh) = (&ctx.wb.styles, ctx.wb.sheet(si));
            let runs_change = fill_runs_change(sh, &vis_intervals, c1, c1, src_col, false);
            let styles_change = runs_change || (policy.writes_styles() && gate.iter()
                .any(|&(row, _)| !styles.same_except_protection(sh.style_of(row, c1), sh.style_of(row, src_col))));
            let req = fill_access_requirements(
                si,
                &vis_intervals,
                c1,
                c1,
                policy.writes_cells(),
                styles_change,
            );
            let Ok(array_edit) = preflight_fill(host, &req, label) else { return };
            let vis_rows: Vec<u32> = gate.iter().map(|&(r, _)| r).collect();
            let Some(dv_plan) = CellTransferPlan::for_fill(
                policy,
                si,
                SourceAxis::Explicit(vis_rows.clone()),
                SourceAxis::Contiguous {
                    start: src_col,
                    len: 1,
                },
                mapped_rows,
                c1,
                1,
            ) else {
                return;
            };
            let (dv_clip, carry_dv) = {
                let ctx = host.ctx_mut();
                let sh = ctx.wb.sheet(si);
                let clip = clipboard::CopiedValidations::capture(
                    sh,
                    (r1, src_col, r2, src_col),
                    Some(&vis_rows),
                    None,
                );
                let carry = policy.writes_data_validation() && clip.touches_plan(sh, &dv_plan);
                (clip, carry)
            };
            if !host.can_paste_validations(carry_dv) {
                return;
            }
            let room_original = host.room_paste_original(carry_dv || runs_change || array_edit.is_some());
            let (before_dv, before_rich, txn) = {
                let ctx = host.ctx_mut();
                let before_dv = carry_dv.then(|| ctx.wb.sheet(si).dv.clone());
                let before_rich = capture_rich_before_coords(ctx.wb.sheet(si), &gate);
                let mut formulas = sheetcore::refs::FillFormulas::default();
                let txn = capture_sheet_txn(ctx.wb, si, &gate);
                let protected = ctx.wb.sheet(si).protection.as_ref().is_some_and(|p| p.sheet);
                let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
                let mut styles =
                    std::mem::replace(&mut ctx.wb.styles, sheetcore::style::StyleTable::new());
                let sh = ctx.wb.sheet_mut(si);
                for &(row, _) in &gate {
                    let src = sh.authored_input(row, src_col).map(|c| c.into_owned());
                    let sid = sh.style_of(row, src_col);
                    let sid = if policy.writes_styles() && protected {
                        styles.protected_format_id(sh.style_of(row, c1), sid, &mut prot_cache)
                    } else {
                        sid
                    };
                    if policy.writes_cells() {
                        match src {
                            Some(cell) => {
                                let mut after = policy
                                    .transform_cell(&cell, |f| formulas.translate(f, 0, 1))
                                    .unwrap_or_default();
                                settle_fill(sh.authored_input(row, c1).as_deref(), &mut after, manual);
                                if after.is_blank() {
                                    if !sh.input_state(row, c1).is_spill_tail() {
                                        sh.remove(row, c1);
                                    }
                                } else {
                                    sh.set(row, c1, after);
                                }
                            }
                            None => {
                                if !sh.input_state(row, c1).is_spill_tail()
                                    && sh.authored_input(row, c1).is_some()
                                {
                                    sh.remove(row, c1);
                                }
                            }
                        }
                    }
                    copy_fill_metadata(sh, (row, src_col), (row, c1), true);
                    if policy.writes_styles() && sh.style_of(row, c1) != sid {
                        sh.set_style(row, c1, sid);
                    }
                }
                if carry_dv {
                    dv_clip.paste_plan(sh, &dv_plan);
                }
                ctx.wb.styles = styles;
                (before_dv, before_rich, txn)
            };
            if let Some(edit) = &array_edit {
                host.ctx_mut().wb.apply_array_edits(std::slice::from_ref(edit));
            }
            if let Some(original) = room_original {
                if host.submit_room_paste(original, false, false) {
                    host.set_repeat_action(RepeatAction::FillRight);
                }
                return;
            }
            let (deltas, changed_old_dv, rich_notes, focus, style_sids) = {
                let ctx = host.ctx_mut();
                let sh = ctx.wb.sheet(si);
                let deltas = sheetcore::undo::finish(txn, sh);
                let changed_old_dv = before_dv.filter(|old| *old != sh.dv);
                let rich_notes = finish_rich_note_edit(si, sh, before_rich);
                let style_sids: Vec<(u32, u32, u16)> = deltas
                    .iter()
                    .filter(|d| d.before_style != d.after_style)
                    .map(|d| (d.row, d.col, d.after_style))
                    .collect();
                (deltas, changed_old_dv, rich_notes, (si, ctx.sel.0, ctx.sel.1), style_sids)
            };
            let cell_keys = delta_cell_keys(&deltas);
            let recalc = if cell_keys.is_empty() {
                sheetcore::tx::RecalcScope::None
            } else {
                sheetcore::tx::RecalcScope::Cells(cell_keys.clone())
            };
            let action = make_fill_action(label, deltas, focus);
            let delegated_sync_ok = host.has_net()
                && array_edit.is_none() && changed_old_dv.is_none()
                && rich_notes
                    .as_ref()
                    .is_none_or(|rn| rn.rich.iter().all(|(_, _, _, a)| a.is_none()));
            let _delegated_scope = delegated_sync_ok
                .then(crate::collab_session::scoped_delegated_post_commit_sync);
            let committed = commit_fill_changes(
                host, action, rich_notes, changed_old_dv, array_edit, recalc, &cell_keys,
            );
            if committed.is_some() {
                if !style_sids.is_empty() && host.in_room() {
                    let style_wire: Vec<_> = {
                        let ctx = host.ctx_mut();
                        style_sids
                            .into_iter()
                            .map(|(r, c, sid)| (r, c, ctx.wb.styles.get(sid).clone()))
                            .collect()
                    };
                    host.queue_or_broadcast_style(si, style_wire);
                }
                host.set_repeat_action(RepeatAction::FillRight);
                *host.ctx_mut().status = format!("已从 {} 列向右填充", col_label(src_col));
            }
        }
        return;
    }

    let area = (u64::from(r2 - r1) + 1) * (u64::from(c2 - c1) + 1);
    let in_room = host.in_room();
    if area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
        *host.ctx_mut().status = "填充范围过大（单次最多支持 50 万个单元格）".into();
        return;
    }
    let (has_hidden, src_row) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let has_hidden = !sh.hidden_rows.is_empty() && sh.hidden_rows.intersects_range(r1, r2);
        let src_row = if down && has_hidden {
            match (r1..=r2).find(|r| !sh.hidden_rows.contains(r)) {
                Some(r) if r < r2 => r,
                _ => {
                    *ctx.status = "选区内没有可填充的可见行（筛选隐藏行已保留）".into();
                    return;
                }
            }
        } else {
            r1
        };
        (has_hidden, src_row)
    };
    let has_merges = match check_fill_merges(
        host.ctx_mut().wb.sheet(si), (src_row, c1, r2, c2), down,
    ) {
        Ok(found) => found,
        Err(reason) => {
            *host.ctx_mut().status = reason.into();
            return;
        }
    };
    let fill_rect_check = if down {
        (src_row + 1, c1, r2, c2)
    } else {
        (r1, c1 + 1, r2, c2)
    };
    if host.rect_overlaps_any_pivot(si, fill_rect_check) {
        *host.ctx_mut().status = "不能在数据透视表区域内填充".into();
        return;
    }
    let source = if down { (src_row, c1, src_row, c2) } else { (r1, c1, r2, c1) };
    if hidden_formula_copy_blocked(host, source, fill_rect_check) {
        return;
    }
    if !in_room && area > sheetcore::undo::COW_BATCH_THRESHOLD as u64 {
        let fill_rect = fill_rect_check;
        let w = c2 - c1 + 1;
        let (vis_rows, down_dv, down_plan, right_mask, carry_dv, styles_change) = {
            let ctx = host.ctx_mut();
            let sh = ctx.wb.sheet(si);
            let mapped = MappedRows::visible_in_range(
                sh,
                if down { src_row + 1 } else { r1 },
                r2,
                if has_hidden {
                    RowFilterMode::FilterHiddenOnly
                } else {
                    RowFilterMode::None
                },
            );
            let vis_rows = mapped.intervals();
            let styles_change = fill_runs_change(
                sh, &vis_rows, if down { c1 } else { c1 + 1 }, c2, if down { src_row } else { c1 }, down,
            ) || policy.writes_styles()
                && if down {
                    fill_down_rect_styles_change(&ctx.wb.styles, sh, src_row, c1, c2, &vis_rows)
                } else {
                    multi_col_fill_right_styles_change(&ctx.wb.styles, sh, c1, c1 + 1, c2, &vis_rows)
                };
            let mut mask = fill_validation_mask(sh, fill_rect, (src_row, c1, r2, c2), &vis_rows, down);
            let mut down_plan = down
                .then(|| {
                    CellTransferPlan::for_fill(
                        policy,
                        si,
                        SourceAxis::Contiguous {
                            start: src_row,
                            len: 1,
                        },
                        SourceAxis::Contiguous { start: c1, len: w },
                        mapped,
                        c1,
                        w,
                    )
                })
                .flatten();
            if let Some(plan) = &mut down_plan {
                plan.write_mask = mask.take();
            }
            let down_dv = down.then(|| {
                clipboard::CopiedValidations::capture(sh, (src_row, c1, src_row, c2), None, None)
            });
            let carry_dv = policy.writes_data_validation()
                && if let (Some(dv), Some(plan)) = (&down_dv, &down_plan) {
                    dv.touches_plan(sh, plan)
                } else {
                    clipboard::CopiedValidations::touches_horizontal_intervals(
                        sh,
                        c1,
                        c1 + 1,
                        c2,
                        &vis_rows,
                    )
                };
            (vis_rows, down_dv, down_plan, mask, carry_dv, styles_change)
        };
        if vis_rows.is_empty() {
            *host.ctx_mut().status = "选区内没有可填充的可见单元格（筛选隐藏行已保留）".into();
            return;
        }
        let req = fill_access_requirements(
            si,
            &vis_rows,
            if down { c1 } else { c1 + 1 },
            c2,
            policy.writes_cells(),
            styles_change,
        );
        let mut req = req;
        if let Some(mask) = down_plan.as_ref().and_then(|p| p.write_mask.as_ref()).or(right_mask.as_ref()) {
            req.content_rects.clone_from(mask);
        }
        let Ok(array_edit) = preflight_fill(host, &req, label) else { return };
        if !host.can_paste_validations(carry_dv) {
            return;
        }
        let (before_sheet, changed, sample, has_formula, dv_changed) = {
            let ctx = host.ctx_mut();
            let before_sheet = ctx.wb.sheet(si).clone();
            let mut formulas = sheetcore::refs::FillFormulas::default();
            let mut changed = 0usize;
            let mut sample = Vec::with_capacity(sheetcore::revision::MAX_CELLS);
            let mut has_formula = false;
            let mut styles =
                std::mem::replace(&mut ctx.wb.styles, sheetcore::style::StyleTable::new());
            {
                let sh = ctx.wb.sheet_mut(si);
                let protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
                let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
                if down {
                    let sources: Vec<(u32, Option<Cell>, u16)> = (c1..=c2)
                        .map(|col| {
                            (
                                col,
                                sh.authored_input(src_row, col).map(|cell| cell.into_owned()),
                                sh.style_of(src_row, col),
                            )
                        })
                        .collect();
                    for (col, source_opt, src_sid) in sources {
                        let source = source_opt.unwrap_or_default();
                        has_formula |= source.formula.is_some();
                        if source.is_blank() && src_sid == 0 {
                            let col_st = sh.col_styles.get(&col).copied().unwrap_or(0);
                            for &(vr1, vr2) in &vis_rows {
                                if col_st == 0 {
                                    let mut rows_to_clear = BTreeSet::new();
                                    for (k, _) in sh.iter_rect((vr1, col, vr2, col)) {
                                        rows_to_clear.insert(k.row);
                                    }
                                    for (k, _) in sh.styles.iter_rect((vr1, col, vr2, col)) {
                                        rows_to_clear.insert(k.row);
                                    }
                                    for span in sh.row_styles.spans_in_range(vr1, vr2) {
                                        if span.style_id != 0 {
                                            rows_to_clear.extend(span.start..=span.end);
                                        }
                                    }
                                    for row in rows_to_clear {
                                        if has_merges && !fill_anchor(sh, row, col) { continue; }
                                        let before_state = sh.input_state(row, col);
                                        let before_is_spill = before_state.is_spill_tail();
                                        let before_cell = before_state.input.map(|c| c.into_owned());
                                        let before_style = sh.style_of(row, col);
                                        let target_sid = if protected {
                                            styles.protected_format_id(before_style, 0, &mut prot_cache)
                                        } else {
                                            0
                                        };
                                        if before_cell.is_none() && before_style == target_sid {
                                            continue;
                                        }
                                        if sample.len() < sheetcore::revision::MAX_CELLS {
                                            sample.push(sheetcore::undo::CellDelta {
                                                dynamic: None,
                                                sheet: si,
                                                row,
                                                col,
                                                before: before_cell.clone().unwrap_or_default(),
                                                after: Cell::default(),
                                                before_style,
                                                after_style: target_sid,
                                            });
                                        }
                                        if !before_is_spill && before_cell.is_some() {
                                            sh.remove(row, col);
                                        }
                                        if protected {
                                            Workbook::apply_cell_style_preserving_protection_on(
                                                sh,
                                                &mut styles,
                                                row,
                                                col,
                                                0,
                                                &mut prot_cache,
                                            );
                                        } else if before_style != 0 {
                                            sh.set_style(row, col, 0);
                                        }
                                        changed += 1;
                                    }
                                } else {
                                    for row in vr1..=vr2 {
                                        if has_merges && !fill_anchor(sh, row, col) { continue; }
                                        let before_state = sh.input_state(row, col);
                                        let before_is_spill = before_state.is_spill_tail();
                                        let before_cell = before_state.input.map(|c| c.into_owned());
                                        let before_style = sh.style_of(row, col);
                                        let target_sid = if protected {
                                            styles.protected_format_id(before_style, 0, &mut prot_cache)
                                        } else {
                                            0
                                        };
                                        if before_cell.is_none() && before_style == target_sid {
                                            continue;
                                        }
                                        if sample.len() < sheetcore::revision::MAX_CELLS {
                                            sample.push(sheetcore::undo::CellDelta {
                                                dynamic: None,
                                                sheet: si,
                                                row,
                                                col,
                                                before: before_cell.clone().unwrap_or_default(),
                                                after: Cell::default(),
                                                before_style,
                                                after_style: target_sid,
                                            });
                                        }
                                        if !before_is_spill && before_cell.is_some() {
                                            sh.remove(row, col);
                                        }
                                        if protected {
                                            Workbook::apply_cell_style_preserving_protection_on(
                                                sh,
                                                &mut styles,
                                                row,
                                                col,
                                                0,
                                                &mut prot_cache,
                                            );
                                        } else if before_style != 0 {
                                            sh.set_style(row, col, 0);
                                        }
                                        changed += 1;
                                    }
                                }
                            }
                            continue;
                        }
                        for &(vr1, vr2) in &vis_rows {
                            if source.formula.is_none()
                                && sh.iter_rect((vr1, col, vr2, col)).next().is_none()
                            {
                                for row in vr1..=vr2 {
                                    if has_merges && !fill_anchor(sh, row, col) { continue; }
                                    let before_style = sh.style_of(row, col);
                                    let src_sid = if protected {
                                        styles.protected_format_id(before_style, src_sid, &mut prot_cache)
                                    } else {
                                        src_sid
                                    };
                                    if source.is_blank() && before_style == src_sid {
                                        continue;
                                    }
                                    if sample.len() < sheetcore::revision::MAX_CELLS {
                                        sample.push(sheetcore::undo::CellDelta {
                                            dynamic: None,
                                            sheet: si,
                                            row,
                                            col,
                                            before: Cell::default(),
                                            after: source.clone(),
                                            before_style,
                                            after_style: src_sid,
                                        });
                                    }
                                    if !source.is_blank() {
                                        sh.set(row, col, source.clone());
                                        copy_fill_metadata(sh, (src_row, col), (row, col), true);
                                    }
                                    if before_style != src_sid {
                                        sh.set_style(row, col, src_sid);
                                    }
                                    changed += 1;
                                }
                                continue;
                            }
                            for row in vr1..=vr2 {
                                if has_merges && !fill_anchor(sh, row, col) { continue; }
                                let mut after = Cell {
                                    value: source.value.clone(),
                                    formula: source.formula.as_deref().map(|f| {
                                        formulas.translate(f, i64::from(row - src_row), 0).into()
                                    }),
                                };
                                let before_state = sh.input_state(row, col);
                                let before_is_spill = before_state.is_spill_tail();
                                let before_cell = before_state.input.map(|c| c.into_owned());
                                settle_fill(before_cell.as_ref(), &mut after, manual);
                                let before_style = sh.style_of(row, col);
                                let src_sid = if protected {
                                    styles.protected_format_id(before_style, src_sid, &mut prot_cache)
                                } else {
                                    src_sid
                                };
                                let cell_same = before_cell.as_ref() == Some(&after)
                                    || (after.is_blank() && before_cell.is_none());
                                if cell_same && before_style == src_sid && fill_metadata_same(sh, (src_row, col), (row, col)) {
                                    continue;
                                }
                                if sample.len() < sheetcore::revision::MAX_CELLS {
                                    sample.push(sheetcore::undo::CellDelta {
                                        dynamic: None,
                                        sheet: si,
                                        row,
                                        col,
                                        before: before_cell.unwrap_or_default(),
                                        after: after.clone(),
                                        before_style,
                                        after_style: src_sid,
                                    });
                                }
                                if after.is_blank() {
                                    if !before_is_spill {
                                        sh.remove(row, col);
                                    }
                                } else {
                                    sh.set(row, col, after);
                                    copy_fill_metadata(sh, (src_row, col), (row, col), true);
                                }
                                if before_style != src_sid {
                                    sh.set_style(row, col, src_sid);
                                }
                                changed += 1;
                            }
                        }
                    }
                } else {
                    let src_col_st = sh.col_styles.get(&c1).copied().unwrap_or(0);
                    let dst_has_col_style =
                        ((c1 + 1)..=c2).any(|c| sh.col_styles.get(&c).copied().unwrap_or(0) != 0);
                    let mut fill_horiz_row = |sh: &mut sheetcore::Sheet, row: u32| {
                        let source = sh
                            .authored_input(row, c1)
                            .map(|c| c.into_owned())
                            .unwrap_or_default();
                        let src_sid = sh.style_of(row, c1);
                        has_formula |= source.formula.is_some();
                        if source.formula.is_none()
                            && sh.iter_rect((row, c1 + 1, row, c2)).next().is_none()
                        {
                            for col in (c1 + 1)..=c2 {
                                if has_merges && !fill_anchor(sh, row, col) { continue; }
                                let before_style = sh.style_of(row, col);
                                let src_sid = if protected {
                                    styles.protected_format_id(before_style, src_sid, &mut prot_cache)
                                } else {
                                    src_sid
                                };
                                if source.is_blank() && before_style == src_sid {
                                    continue;
                                }
                                if sample.len() < sheetcore::revision::MAX_CELLS {
                                    sample.push(sheetcore::undo::CellDelta {
                                        dynamic: None,
                                        sheet: si,
                                        row,
                                        col,
                                        before: Cell::default(),
                                        after: source.clone(),
                                        before_style,
                                        after_style: src_sid,
                                    });
                                }
                                if !source.is_blank() {
                                    sh.set(row, col, source.clone());
                                    copy_fill_metadata(sh, (row, c1), (row, col), true);
                                }
                                if before_style != src_sid {
                                    sh.set_style(row, col, src_sid);
                                }
                                changed += 1;
                            }
                            return;
                        }
                        for col in (c1 + 1)..=c2 {
                            if has_merges && !fill_anchor(sh, row, col) { continue; }
                            let mut after = Cell {
                                value: source.value.clone(),
                                formula: source.formula.as_deref().map(|f| {
                                    formulas.translate(f, 0, i64::from(col - c1)).into()
                                }),
                            };
                            let before_state = sh.input_state(row, col);
                            let before_is_spill = before_state.is_spill_tail();
                            let before_cell = before_state.input.map(|c| c.into_owned());
                            settle_fill(before_cell.as_ref(), &mut after, manual);
                            let before_style = sh.style_of(row, col);
                            let src_sid = if protected {
                                styles.protected_format_id(before_style, src_sid, &mut prot_cache)
                            } else {
                                src_sid
                            };
                            let cell_same = before_cell.as_ref() == Some(&after)
                                || (after.is_blank() && before_cell.is_none());
                            if cell_same && before_style == src_sid && fill_metadata_same(sh, (row, c1), (row, col)) {
                                continue;
                            }
                            if sample.len() < sheetcore::revision::MAX_CELLS {
                                sample.push(sheetcore::undo::CellDelta {
                                    dynamic: None,
                                    sheet: si,
                                    row,
                                    col,
                                    before: before_cell.unwrap_or_default(),
                                    after: after.clone(),
                                    before_style,
                                    after_style: src_sid,
                                });
                            }
                            if after.is_blank() {
                                if !before_is_spill {
                                    sh.remove(row, col);
                                }
                            } else {
                                sh.set(row, col, after);
                                copy_fill_metadata(sh, (row, c1), (row, col), true);
                            }
                            if before_style != src_sid {
                                sh.set_style(row, col, src_sid);
                            }
                            changed += 1;
                        }
                    };
                    if src_col_st == 0 && !dst_has_col_style {
                        for &(vr1, vr2) in &vis_rows {
                            let mut active_rows = BTreeSet::new();
                            for (k, _) in sh.iter_rect((vr1, c1, vr2, c2)) {
                                active_rows.insert(k.row);
                            }
                            for (k, _) in sh.styles.iter_rect((vr1, c1, vr2, c2)) {
                                active_rows.insert(k.row);
                            }
                            for row in active_rows {
                                fill_horiz_row(sh, row);
                            }
                        }
                    } else {
                        for &(vr1, vr2) in &vis_rows {
                            for row in vr1..=vr2 {
                                fill_horiz_row(sh, row);
                            }
                        }
                    }
                }
                if carry_dv {
                    if let (Some(dv), Some(plan)) = (&down_dv, &down_plan) {
                        dv.paste_plan(sh, plan);
                    } else if let Some(bands) = &right_mask {
                        for &(a, left, b, right) in bands {
                            clipboard::CopiedValidations::fill_horizontal_intervals(
                                sh, c1, left, right, &[(a, b)],
                            );
                        }
                    } else {
                        clipboard::CopiedValidations::fill_horizontal_intervals(
                            sh,
                            c1,
                            c1 + 1,
                            c2,
                            &vis_rows,
                        );
                    }
                }
            }
            ctx.wb.styles = styles;
            let dv_changed = before_sheet.dv != ctx.wb.sheet(si).dv;
            (before_sheet, changed, sample, has_formula, dv_changed)
        };
        if let Some(edit) = &array_edit {
            host.ctx_mut().wb.apply_array_edits(std::slice::from_ref(edit));
        }
        if array_edit.is_some() || changed > 0 || dv_changed {
            let (focus, recalc) = {
                let ctx = host.ctx_mut();
                ctx.wb.calc_manual |= ctx.manual_calc;
                let recalc = if array_edit.is_some() || has_formula || ctx.has_deps {
                    sheetcore::tx::RecalcScope::Full
                } else {
                    sheetcore::tx::RecalcScope::None
                };
                ((si, ctx.sel.0, ctx.sel.1), recalc)
            };
            if host
                .commit_fill_cow_batch_tx(label, si, &before_sheet, focus, recalc, dv_changed || array_edit.is_some())
                .is_some()
            {
                host.record_cow_batch_revision_and_audit(
                    label,
                    si,
                    &before_sheet,
                    &sample,
                    changed,
                );
                host.set_repeat_action(if down {
                    RepeatAction::FillDown
                } else {
                    RepeatAction::FillRight
                });
            }
        }
        crate::recalc_sched::dispose_large_value(before_sheet);
        *host.ctx_mut().status = if down {
            format!("已用首行填充 {}-{} 行", r1 + 1, r2 + 1)
        } else {
            format!("已用首列填充到第 {} 列", c2 + 1)
        };
        return;
    }

    // 实际被写的是尾端目标区（首行/首列只是源），门禁按真实写入范围收集且跳过筛选隐藏行
    let mapped_rows = {
        let ctx = host.ctx_mut();
        MappedRows::visible_in_range(
            ctx.wb.sheet(si),
            if down { src_row + 1 } else { r1 },
            r2,
            if has_hidden {
                RowFilterMode::FilterHiddenOnly
            } else {
                RowFilterMode::None
            },
        )
    };
    if mapped_rows.is_empty() {
        *host.ctx_mut().status = "选区内没有可填充的可见单元格（筛选隐藏行已保留）".into();
        return;
    }
    let vis_intervals = mapped_rows.intervals();
    let dst_c1 = if down { c1 } else { c1 + 1 };
    let mut gate = mapped_rows.keys(dst_c1, c2);
    if has_merges {
        let sh = host.ctx_mut().wb.sheet(si);
        gate.retain(|&(r, c)| fill_anchor(sh, r, c));
        if gate.is_empty() {
            return;
        }
    }
    let runs_change = fill_runs_change(
        host.ctx_mut().wb.sheet(si), &vis_intervals, dst_c1, c2, if down { src_row } else { c1 }, down,
    );
    let styles_change = runs_change || policy.writes_styles() && {
        let ctx = host.ctx_mut();
        let (styles, sh) = (&ctx.wb.styles, ctx.wb.sheet(si));
        gate.iter().any(|&(row, col)| {
            let (sr, sc) = if down { (src_row, col) } else { (row, c1) };
            !styles.same_except_protection(sh.style_of(row, col), sh.style_of(sr, sc))
        })
    };
    let req = fill_access_requirements(
        si,
        &vis_intervals,
        dst_c1,
        c2,
        policy.writes_cells(),
        styles_change,
    );
    let mut req = req;
    if has_merges && !host.ctx_mut().wb.sheet(si).arrays.is_empty() {
        req.content_rects.clear();
        req.content_cells.clone_from(&gate);
    }
    let Ok(array_edit) = preflight_fill(host, &req, label) else { return };
    let dst_vis_rows: Option<Vec<u32>> = has_hidden.then(|| {
        mapped_rows
            .to_dense_rows(sheetcore::undo::MAX_DENSE_RECT_KEYS)
            .unwrap_or_default()
    });
    let w = c2 - c1 + 1;
    let Some(mut dv_plan) = (if down {
        CellTransferPlan::for_fill(
            policy,
            si,
            SourceAxis::Contiguous {
                start: src_row,
                len: 1,
            },
            SourceAxis::Contiguous { start: c1, len: w },
            mapped_rows,
            c1,
            w,
        )
    } else {
        let src_rows = SourceAxis::from_bounds_and_explicit(r1, r2, dst_vis_rows.as_deref());
        CellTransferPlan::for_fill(
            policy,
            si,
            src_rows,
            SourceAxis::Contiguous { start: c1, len: 1 },
            mapped_rows,
            c1 + 1,
            c2 - c1,
        )
    }) else {
        return;
    };
    let (dv_clip, carry_dv) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        dv_plan.write_mask = fill_validation_mask(sh, fill_rect_check, (src_row, c1, r2, c2), &vis_intervals, down);
        let dv_clip = if down {
            clipboard::CopiedValidations::capture(sh, (src_row, c1, src_row, c2), None, None)
        } else {
            clipboard::CopiedValidations::capture(
                sh,
                (r1, c1, r2, c1),
                dst_vis_rows.as_deref(),
                None,
            )
        };
        let carry_dv = policy.writes_data_validation() && dv_clip.touches_plan(sh, &dv_plan);
        (dv_clip, carry_dv)
    };
    if !host.can_paste_validations(carry_dv) {
        return;
    }
    let room_original = host.room_paste_original(carry_dv || runs_change || array_edit.is_some());
    let (before_dv, before_rich, changes, filled_keys, style_wire) = {
        let ctx = host.ctx_mut();
        let before_dv = carry_dv.then(|| ctx.wb.sheet(si).dv.clone());
        let before_rich = capture_rich_before_coords(ctx.wb.sheet(si), &gate);
        let mut formulas = sheetcore::refs::FillFormulas::default();
        let mut changes = Vec::new();
        let mut filled_keys = Vec::new();
        let mut style_wire = Vec::new();
        let protected = ctx.wb.sheet(si).protection.as_ref().is_some_and(|p| p.sheet);
        let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
        let mut styles =
            std::mem::replace(&mut ctx.wb.styles, sheetcore::style::StyleTable::new());
        {
            let sh = ctx.wb.sheet_mut(si);
            for &(row, col) in &gate {
                let (sr, sc) = if down { (src_row, col) } else { (row, c1) };
                let src_opt = sh.authored_input(sr, sc).map(|c| c.into_owned());
                let src_sid = sh.style_of(sr, sc);
                let before_state = sh.input_state(row, col);
                let before_is_spill = before_state.is_spill_tail();
                let before_style = sh.style_of(row, col);
                let before = before_state.input.map(|c| c.into_owned()).unwrap_or_default();
                let was_dynamic = sh.is_declared_dynamic_formula(row, col);
                let declared = sh.is_declared_dynamic_formula(sr, sc);
                let mut after = match src_opt {
                    Some(source) => policy
                        .transform_cell(&source, |f| {
                            formulas.translate(f, i64::from(row - sr), i64::from(col - sc))
                        })
                        .unwrap_or_default(),
                    None => Cell::default(),
                };
                settle_fill(Some(&before), &mut after, manual);
                let src_sid = if policy.writes_styles() && protected {
                    styles.protected_format_id(before_style, src_sid, &mut prot_cache)
                } else {
                    src_sid
                };
                let cell_changed = before != after || was_dynamic != declared;
                let style_changed = policy.writes_styles() && before_style != src_sid;
                if !cell_changed && !style_changed {
                    copy_fill_metadata(sh, (sr, sc), (row, col), true);
                    continue;
                }
                if cell_changed {
                    if after.is_blank() {
                        if !before_is_spill {
                            sh.remove(row, col);
                        }
                    } else {
                        sh.set(row, col, after.clone());
                    }
                    filled_keys.push((si, row, col));
                }
                copy_fill_metadata(sh, (sr, sc), (row, col), true);
                if style_changed {
                    sh.set_style(row, col, src_sid);
                    style_wire.push((row, col, src_sid));
                }
                changes.push(sheetcore::undo::CellDelta {
                    dynamic: (was_dynamic != declared).then_some((was_dynamic, declared)),
                    sheet: si,
                    row,
                    col,
                    before,
                    after,
                    before_style,
                    after_style: if style_changed { src_sid } else { before_style },
                });
            }
            if carry_dv {
                dv_clip.paste_plan(sh, &dv_plan);
            }
        }
        ctx.wb.styles = styles;
        (before_dv, before_rich, changes, filled_keys, style_wire)
    };
    if let Some(edit) = &array_edit {
        host.ctx_mut().wb.apply_array_edits(std::slice::from_ref(edit));
    }
    if let Some(original) = room_original {
        if host.submit_room_paste(original, false, false) {
            host.set_repeat_action(if down {
                RepeatAction::FillDown
            } else {
                RepeatAction::FillRight
            });
        }
        return;
    }
    let (changed_old_dv, rich_notes, focus) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let changed_old_dv = before_dv.filter(|old| *old != sh.dv);
        let rich_notes = finish_rich_note_edit(si, sh, before_rich);
        (changed_old_dv, rich_notes, (si, ctx.sel.0, ctx.sel.1))
    };
    let recalc = if filled_keys.is_empty() {
        sheetcore::tx::RecalcScope::None
    } else {
        sheetcore::tx::RecalcScope::Cells(filled_keys.clone())
    };
    let action = make_fill_action(label, changes, focus);
    let delegated_sync_ok = host.has_net()
        && array_edit.is_none() && changed_old_dv.is_none()
        && rich_notes
            .as_ref()
            .is_none_or(|rn| rn.rich.iter().all(|(_, _, _, a)| a.is_none()));
    let _delegated_scope =
        delegated_sync_ok.then(crate::collab_session::scoped_delegated_post_commit_sync);
    let committed = commit_fill_changes(
        host, action, rich_notes, changed_old_dv, array_edit, recalc, &filled_keys,
    );
    if committed.is_some() {
        if !style_wire.is_empty() && host.in_room() {
            let wire: Vec<_> = {
                let ctx = host.ctx_mut();
                style_wire
                    .into_iter()
                    .map(|(r, c, sid)| (r, c, ctx.wb.styles.get(sid).clone()))
                    .collect()
            };
            host.queue_or_broadcast_style(si, wire);
        }
        host.set_repeat_action(if down {
            RepeatAction::FillDown
        } else {
            RepeatAction::FillRight
        });
        *host.ctx_mut().status = if down {
            format!("已用首行填充 {}-{} 行", r1 + 1, r2 + 1)
        } else {
            format!("已用首列填充到第 {} 列", c2 + 1)
        };
    }
}

/// 填充柄：委托给 4 向智能填充引擎（保留原有签名）。
pub(crate) fn fill_to(host: &mut impl FillOpHost, target_row: u32, vertical: bool) {
    fill_to_checked(host, target_row, vertical);
}

pub(crate) fn fill_to_checked(host: &mut impl FillOpHost, target_row: u32, vertical: bool) -> bool {
    smart_fill_to_mode_checked(host, target_row, vertical, fill_seq::FillMode::Smart, true)
}

/// Both handle gestures and direct commands use the same permission check in
/// the fill engine, after it resolves the actual sample and visible targets.
pub(crate) fn smart_fill_to_mode_checked(
    host: &mut impl FillOpHost,
    target: u32,
    vertical: bool,
    mode: fill_seq::FillMode,
    record_last_fill: bool,
) -> bool {
    host.smart_fill_to_mode_checked(target, vertical, mode, record_last_fill)
}

// ============================================================================
// 2. Clear Commands, Style Presets & Ribbon Fill Down
// ============================================================================

const COLLAB_STYLE_CLEAR_CAP: usize = 200_000;
const COLLAB_STYLE_CLEAR_TOO_LARGE_MSG: &str =
    "选区包含过多带格式单元格（超过 20 万格），协作模式下不能整块清除格式，请缩小选区";

#[inline]
fn is_full_col_rect((r1, _c1, r2, _c2): (u32, u32, u32, u32)) -> bool {
    sheetcore::transfer::covers_all_rows(r1, r2)
}

#[inline]
fn is_full_row_rect((_r1, c1, _r2, c2): (u32, u32, u32, u32)) -> bool {
    sheetcore::transfer::covers_all_columns(c1, c2)
}

#[inline]
fn is_full_sheet_rect(rect: (u32, u32, u32, u32)) -> bool {
    is_full_col_rect(rect) && is_full_row_rect(rect)
}

#[inline]
fn reset_cell_style_to_default(style: &mut sheetcore::style::CellStyle) {
    *style = sheetcore::style::CellStyle::default_dark();
}

/// True iff `StyleTable::intern_derived(sid, CellStyle::default_dark())` resolves cleanly to style
/// id `0` without retaining hidden `quote_prefix` / `theme` / `pattern` extras.
#[inline]
fn style_clears_via_axis_reset(styles: &sheetcore::style::StyleTable, sid: u16) -> bool {
    sid == 0
        || (*styles.get(0) == sheetcore::style::CellStyle::default_dark()
            && !styles.quote_of(sid)
            && styles.theme_of(sid) == Default::default()
            && styles.pattern_of(sid).is_none())
}

/// Returns `true` when a single-sheet collab style clear over full-column / full-row / full-sheet
/// axis styles can safely delegate to `host.apply_style_with(reset_cell_style_to_default)` so
/// `col_styles`/`row_styles` clear atomically via `AxisStylePatch` without expanding 1M per-cell
/// style deltas, while still bounding explicit `sh.styles` + non-axis cells within
/// `COLLAB_STYLE_CLEAR_CAP` and never leaving perpendicular axis styles or extra metadata behind.
fn can_delegate_collab_axis_clear(
    wb: &Workbook,
    si: usize,
    rects: &[(u32, u32, u32, u32)],
    cur_rect_idx: &ClearRectIndex,
    policy: CellTransferPolicy,
    carry_dv: bool,
    change_runs: bool,
) -> bool {
    if !policy.writes_styles() || carry_dv || change_runs {
        return false;
    }
    let sh = wb.sheet(si);
    if sh.col_styles.is_empty() && sh.row_styles.is_empty() {
        return false;
    }
    if *wb.styles.get(0) != sheetcore::style::CellStyle::default_dark() {
        return false;
    }
    let mut has_full_sheet = false;
    let mut has_full_col = false;
    let mut has_full_row = false;
    let mut hits_axis_style = false;
    let mut non_axis_area = 0usize;
    for &rect in rects {
        let (r1, c1, r2, c2) = rect;
        if r1 > r2 || c1 > c2 {
            continue;
        }
        if is_full_sheet_rect(rect) {
            has_full_sheet = true;
            if sh.col_styles.span_style_ids().any(|s| s != 0)
                || sh.row_styles.span_style_ids().any(|s| s != 0)
            {
                hits_axis_style = true;
            }
        } else if is_full_col_rect(rect) {
            has_full_col = true;
            if sh.col_styles.spans_in_range(c1, c2).any(|s| s.style_id != 0) {
                hits_axis_style = true;
            }
        } else if is_full_row_rect(rect) {
            has_full_row = true;
            if sh.row_styles.spans_in_range(r1, r2).any(|s| s.style_id != 0) {
                hits_axis_style = true;
            }
        } else {
            let area = u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1));
            if area > COLLAB_STYLE_CLEAR_CAP as u64 {
                return false;
            }
            non_axis_area = non_axis_area.saturating_add(area as usize);
            if non_axis_area > COLLAB_STYLE_CLEAR_CAP {
                return false;
            }
            if sh
                .col_styles
                .spans_in_range(c1, c2)
                .any(|s| !style_clears_via_axis_reset(&wb.styles, s.style_id))
                || sh
                    .row_styles
                    .spans_in_range(r1, r2)
                    .any(|s| !style_clears_via_axis_reset(&wb.styles, s.style_id))
            {
                return false;
            }
        }
    }
    if !hits_axis_style {
        return false;
    }
    if has_full_sheet {
        if sh
            .col_styles
            .span_style_ids()
            .any(|s| !style_clears_via_axis_reset(&wb.styles, s))
            || sh
                .row_styles
                .span_style_ids()
                .any(|s| !style_clears_via_axis_reset(&wb.styles, s))
        {
            return false;
        }
    } else {
        if has_full_col {
            for (&r, &s) in &sh.row_styles {
                if s != 0
                    && !rects
                        .iter()
                        .any(|&rc| is_full_row_rect(rc) && r >= rc.0 && r <= rc.2)
                {
                    return false;
                }
            }
            for (&c, &s) in &sh.col_styles {
                if rects
                    .iter()
                    .any(|&rc| is_full_col_rect(rc) && c >= rc.1 && c <= rc.3)
                    && !style_clears_via_axis_reset(&wb.styles, s)
                {
                    return false;
                }
            }
        }
        if has_full_row {
            for (&c, &s) in &sh.col_styles {
                if s != 0
                    && !rects
                        .iter()
                        .any(|&rc| is_full_col_rect(rc) && c >= rc.1 && c <= rc.3)
                {
                    return false;
                }
            }
            for (&r, &s) in &sh.row_styles {
                if rects
                    .iter()
                    .any(|&rc| is_full_row_rect(rc) && r >= rc.0 && r <= rc.2)
                    && !style_clears_via_axis_reset(&wb.styles, s)
                {
                    return false;
                }
            }
        }
    }
    // For `ClearAll`, only delegate to axis-style-only clear when no cells/notes/threads exist in
    // the selection (preserving a single atomic undo step).
    if policy.writes_cells()
        && rects.iter().any(|&rect| {
            sh.iter_rect(rect)
                .any(|(k, _)| sh.authored_input(k.row, k.col).is_some())
        })
    {
        return false;
    }
    if policy.writes_comments()
        && (sh
            .notes
            .keys()
            .any(|k| cell_ref_hits_clear_index(sh, cur_rect_idx, k))
            || sh
                .threads
                .keys()
                .any(|k| cell_ref_hits_clear_index(sh, cur_rect_idx, k)))
    {
        return false;
    }
    // Bound explicit `sh.styles` entries so `apply_axis_style_xy_to_sheet`'s `sparse_wire` never
    // expands >200k explicit/Uniform cells.
    let mut explicit_entries = non_axis_area;
    if !sh.styles.is_empty() {
        let mut ok = true;
        for &rect in rects {
            if rect.0 > rect.2 || rect.1 > rect.3 {
                continue;
            }
            let is_axis = is_full_col_rect(rect) || is_full_row_rect(rect);
            sh.styles.visit_rect_style_runs(rect, |_col, rr1, rr2, sid| {
                if !style_clears_via_axis_reset(&wb.styles, sid) {
                    ok = false;
                    return std::ops::ControlFlow::Break(());
                }
                if is_axis {
                    explicit_entries =
                        explicit_entries.saturating_add((rr2 - rr1 + 1) as usize);
                    if explicit_entries > COLLAB_STYLE_CLEAR_CAP {
                        ok = false;
                        return std::ops::ControlFlow::Break(());
                    }
                }
                std::ops::ControlFlow::Continue(())
            });
            if !ok {
                return false;
            }
        }
    }
    true
}

/// Count non-zero styled cells inside a single `rect` without allocating cell coordinates,
/// aborting immediately once `limit` is exceeded. Used before allocating keys on giant rects
/// so collab full-column / `Ctrl+A` style clears never enumerate 1M empty rows or silently drop
/// non-zero styles.
///
/// When `skip_whole_axis_styles` is `true` (e.g. a `ConditionalPastePatch` transaction that
/// cannot mutate `col_styles`/`row_styles` or expand 1M inherited axis overrides), whole-column
/// `col_styles` on full-column rects and whole-row `row_styles` on full-row rects are excluded
/// from per-cell expansion, while explicit cell-level `sh.styles` and partial-axis slices remain
/// strictly counted and capped.
fn count_styled_cells_in_rect_bounded(
    sh: &sheetcore::Sheet,
    rect: (u32, u32, u32, u32),
    limit: usize,
    skip_whole_axis_styles: bool,
) -> Option<usize> {
    let (r1, c1, r2, c2) = rect;
    let skip_col_styles = skip_whole_axis_styles && is_full_col_rect(rect);
    let skip_row_styles = skip_whole_axis_styles && is_full_row_rect(rect);
    let mut total = 0usize;

    if !sh.styles.is_empty() {
        let mut exceeded = false;
        sh.styles.visit_rect_style_runs(rect, |_col, run_r1, run_r2, sid| {
            if sid != 0 {
                let len = (run_r2 - run_r1 + 1) as usize;
                total = total.saturating_add(len);
                if total > limit {
                    exceeded = true;
                    return std::ops::ControlFlow::Break(());
                }
            }
            std::ops::ControlFlow::Continue(())
        });
        if exceeded {
            return None;
        }
    }

    if !skip_col_styles && !sh.col_styles.is_empty() {
        let col_rows = (r2 - r1 + 1) as usize;
        for (&col, &sid) in &sh.col_styles {
            if sid == 0 || col < c1 || col > c2 {
                continue;
            }
            // Count rows in `r1..=r2` covered by explicit `sh.styles` entries (both `sid != 0`
            // already counted above and `sid == 0` explicit overrides that clear the col style).
            let mut explicit_rows = 0usize;
            if !sh.styles.is_empty() {
                sh.styles
                    .visit_rect_style_runs((r1, col, r2, col), |_c, rr1, rr2, _sid| {
                        explicit_rows = explicit_rows.saturating_add((rr2 - rr1 + 1) as usize);
                        std::ops::ControlFlow::Continue(())
                    });
            }
            let mut inherited = col_rows.saturating_sub(explicit_rows);
            if !sh.row_styles.is_empty() && inherited > 0 {
                for span in sh.row_styles.spans_in_range(r1, r2).filter(|s| s.style_id == 0) {
                    for row in span.start..=span.end {
                        if sh.explicit_style_of(row, col).is_none() {
                            inherited = inherited.saturating_sub(1);
                        }
                    }
                }
            }
            total = total.saturating_add(inherited);
            if total > limit {
                return None;
            }
        }
    }

    if !skip_row_styles && !sh.row_styles.is_empty() {
        let row_cols = (c2 - c1 + 1) as usize;
        let styled = sh.row_styles.spans_in_range(r1, r2).filter(|s| s.style_id != 0);
        for row in styled.flat_map(|s| s.start..=s.end) {
            if sh.styles.is_empty() && (skip_col_styles || sh.col_styles.is_empty()) {
                total = total.saturating_add(row_cols);
                if total > limit {
                    return None;
                }
            } else {
                for c in c1..=c2 {
                    if sh.explicit_style_of(row, c).is_none()
                        && (skip_col_styles || sh.col_styles.get(&c).copied().unwrap_or(0) == 0)
                        && sh.style_of(row, c) != 0
                    {
                        total = total.saturating_add(1);
                        if total > limit {
                            return None;
                        }
                    }
                }
            }
        }
    }

    Some(total)
}

/// Collect the exact coordinates inside `rects` that will be modified by a clear operation on
/// `sh` (contents and/or styles).
/// - `ClearContents` is strictly O(populated) via `sh.iter_rect` + `authored_input.is_some()`.
/// - `ClearFormats` / `ClearAll` skips `sid == 0` empty rows via `visit_rect_style_runs`, never
///   silently drops non-zero explicit styles, and returns `Err` pre-mutation if styled cells exceed
///   `style_cap` (preventing 1M-row delta / `CellStyle::default()` explosions in collab mode).
/// - When `skip_whole_axis_styles` is `true`, full-column `col_styles` and full-row `row_styles`
///   are not expanded into 1M per-cell style keys (letting `ConditionalPastePatch` clear populated
///   cells + sparse explicit styles + DV atomically), while explicit `sh.styles` and partial-axis
///   slices remain strictly expanded/capped.
fn collect_clear_keys_for_sheet(
    sh: &sheetcore::Sheet,
    rects: &[(u32, u32, u32, u32)],
    policy: CellTransferPolicy,
    style_cap: Option<usize>,
    skip_whole_axis_styles: bool,
) -> Result<Vec<(u32, u32)>, &'static str> {
    let mut keys = Vec::new();
    let mut style_keys = Vec::new();
    let check_style_cap = |style_keys: &mut Vec<(u32, u32)>| -> Result<(), &'static str> {
        if let Some(cap) = style_cap
            && style_keys.len() > cap
        {
            if rects.len() > 1 {
                style_keys.sort_unstable();
                style_keys.dedup();
            }
            if style_keys.len() > cap {
                return Err(COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
            }
        }
        Ok(())
    };

    for &rect in rects {
        let (r1, c1, r2, c2) = rect;
        if r1 > r2 || c1 > c2 {
            continue;
        }
        if policy.writes_cells() {
            for (k, _) in sh.iter_rect(rect) {
                if sh.authored_input(k.row, k.col).is_some() {
                    keys.push((k.row, k.col));
                }
            }
        }
        if policy.writes_styles() {
            sh.collect_character_formatting_keys_in_rect(rect, &mut keys);
            let skip_col_styles = skip_whole_axis_styles && is_full_col_rect(rect);
            let skip_row_styles = skip_whole_axis_styles && is_full_row_rect(rect);
            if let Some(cap) = style_cap {
                let rect_area = u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1));
                if rect_area > cap as u64 {
                    let Some(rect_styled) = count_styled_cells_in_rect_bounded(
                        sh,
                        rect,
                        cap,
                        skip_whole_axis_styles,
                    ) else {
                        return Err(COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
                    };
                    if rects.len() == 1 && style_keys.len().saturating_add(rect_styled) > cap {
                        return Err(COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
                    }
                }
            }

            if !sh.styles.is_empty() {
                let mut exceeded = false;
                sh.styles.visit_rect_style_runs(rect, |col, run_r1, run_r2, sid| {
                    if sid == 0 {
                        return std::ops::ControlFlow::Continue(());
                    }
                    let run_len = (run_r2 - run_r1 + 1) as usize;
                    if let Some(cap) = style_cap
                        && run_len > cap
                    {
                        exceeded = true;
                        return std::ops::ControlFlow::Break(());
                    }
                    if let Some(cap) = style_cap
                        && style_keys.len().saturating_add(run_len) > cap
                    {
                        if rects.len() > 1 {
                            style_keys.sort_unstable();
                            style_keys.dedup();
                        }
                        if style_keys.len().saturating_add(run_len) > cap {
                            exceeded = true;
                            return std::ops::ControlFlow::Break(());
                        }
                    }
                    for r in run_r1..=run_r2 {
                        style_keys.push((r, col));
                    }
                    std::ops::ControlFlow::Continue(())
                });
                if exceeded {
                    return Err(COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
                }
            }

            if !skip_col_styles && !sh.col_styles.is_empty() {
                let end = u64::from(r2);
                for (&col, &sid) in &sh.col_styles {
                    if sid == 0 || col < c1 || col > c2 {
                        continue;
                    }
                    // Walk gaps between explicit `sh.styles` runs in `col` so even full-column
                    // selections with mostly explicit overrides stay O(pages + inherited_rows).
                    let mut cursor = u64::from(r1);
                    let mut exceeded = false;
                    if !sh.styles.is_empty() {
                        sh.styles.visit_rect_style_runs(
                            (r1, col, r2, col),
                            |_c, run_r1, run_r2, _esid| {
                                let gap_end = u64::from(run_r1);
                                while cursor < gap_end {
                                    let r = cursor as u32;
                                    if sh.style_of(r, col) != 0 {
                                        style_keys.push((r, col));
                                        if check_style_cap(&mut style_keys).is_err() {
                                            exceeded = true;
                                            return std::ops::ControlFlow::Break(());
                                        }
                                    }
                                    cursor += 1;
                                }
                                cursor = cursor.max(u64::from(run_r2) + 1);
                                std::ops::ControlFlow::Continue(())
                            },
                        );
                    }
                    if exceeded {
                        return Err(COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
                    }
                    while cursor <= end {
                        let r = cursor as u32;
                        if sh.style_of(r, col) != 0 {
                            style_keys.push((r, col));
                            check_style_cap(&mut style_keys)?;
                        }
                        cursor += 1;
                    }
                }
            }

            if !skip_row_styles && !sh.row_styles.is_empty() {
                let styled = sh.row_styles.spans_in_range(r1, r2).filter(|s| s.style_id != 0);
                for row in styled.flat_map(|s| s.start..=s.end) {
                    for c in c1..=c2 {
                        if sh.explicit_style_of(row, c).is_none()
                            && (skip_col_styles || sh.col_styles.get(&c).copied().unwrap_or(0) == 0)
                            && sh.style_of(row, c) != 0
                        {
                            style_keys.push((row, c));
                            check_style_cap(&mut style_keys)?;
                        }
                    }
                }
            }
        }
    }
    check_style_cap(&mut style_keys)?;
    keys.extend(style_keys);
    keys.sort_unstable();
    keys.dedup();
    Ok(keys)
}

/// 只清内容，保留格式/批注（Excel「清除内容」）。
pub(crate) fn clear_values(host: &mut impl FillOpHost) {
    clear_rects(host, ClearPart::Contents);
}

/// 清除格式（保留内容）。
pub(crate) fn clear_formats(host: &mut impl FillOpHost) {
    clear_rects(host, ClearPart::Formats);
}

/// 清除全部（内容 + 格式），一次事务、一步撤销。
pub(crate) fn clear_all(host: &mut impl FillOpHost) {
    clear_rects(host, ClearPart::All);
}

/// 清空 `ranges` 后失效、且允许写入的联动下级，以及因保护或他人锁定而跳过的个数。
fn stale_cascade_children(
    host: &mut impl FillOpHost,
    si: usize,
    ranges: &[(u32, u32, u32, u32)],
) -> (Vec<(u32, u32)>, usize) {
    use sheetcore::cascade_dv::{CascadePreview, ParentChanges};
    let ctx = host.ctx_mut();
    let Some(preview) = CascadePreview::new(ctx.wb, si, ParentChanges::Clear(ranges)) else {
        return Default::default();
    };
    let status = ctx.status.clone();
    let planned = preview.plan(|r, c| {
        let req = AccessRequirements::for_sheet(si).with_content_rect((r, c, r, c));
        host.preflight_access(&req, "清除内容")
    });
    *host.ctx_mut().status = status;
    planned
}

/// 统一的 ClearContents/ClearFormats/ClearAll 命令：整列/整行/全表走 O(sparse) 路径避免爆内存。
pub(crate) fn clear_rects(host: &mut impl FillOpHost, part: ClearPart) {
    let policy = CellTransferPolicy::for_op(match part {
        ClearPart::Contents => TransferOpKind::ClearContents,
        ClearPart::Formats => TransferOpKind::ClearFormats,
        ClearPart::All => TransferOpKind::ClearAll,
    });
    let primary_rect = host.sel_rect();
    let (si_cur, raw_sel_rects, rects) = {
        let ctx = host.ctx_mut();
        let mut sel_rects = ctx.extra_sel.to_vec();
        sel_rects.push(primary_rect);
        let vis = visible_rects_for_filter(ctx.wb.sheet(ctx.sheet_idx), &sel_rects);
        (ctx.sheet_idx, sel_rects, vis)
    };
    let mut targets: Vec<(usize, Vec<(u32, u32, u32, u32)>)> = Vec::new();
    if !rects.is_empty() {
        targets.push((si_cur, rects.clone()));
    }
    {
        let ctx = host.ctx_mut();
        if ctx.selected_sheets.contains(&si_cur) {
            for &si in ctx.selected_sheets {
                if si == si_cur || si >= ctx.wb.sheets.len() || ctx.wb.sheet(si).is_hidden() {
                    continue;
                }
                let visible = visible_rects_for_filter(ctx.wb.sheet(si), &raw_sel_rects);
                if !visible.is_empty() {
                    targets.push((si, visible));
                }
            }
        }
    }
    if targets.is_empty() {
        *host.ctx_mut().status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
        return;
    }
    if policy.writes_cells() {
        let ctx = host.ctx_mut();
        if targets.iter().any(|(si, rects)| {
            let sh = ctx.wb.sheet(*si);
            !sh.tables.is_empty()
                && rects
                    .iter()
                    .any(|&rect| crate::table_growth::includes_header(sh, rect))
        }) {
            *ctx.status = crate::table_growth::header_edit_notice();
            return;
        }
    }
    // 数据透视表保护：全选单张原生透视表按 Delete/清除内容或全部时整体删除（可撤销）；
    // 禁止局部清除透视表单元格破坏报表结构。
    let cur_rect_idx = ClearRectIndex::new(&rects);
    if let Some(cur_idx) = cur_rect_idx.as_ref()
        && rects_overlap_any_pivot_indexed(host, si_cur, cur_idx)
    {
        let delete_pid = if policy.writes_cells() && rects.len() == 1 {
            let ctx = host.ctx_mut();
            let (sr1, sc1, sr2, sc2) = rects[0];
            let hit_native: Vec<(u64, (u32, u32, u32, u32))> = ctx
                .wb
                .pivots
                .iter()
                .filter(|p| {
                    p.target_sheet == si_cur
                        && sr1 <= p.rect.2
                        && sr2 >= p.rect.0
                        && sc1 <= p.rect.3
                        && sc2 >= p.rect.1
                })
                .map(|p| (p.id, p.rect))
                .collect();
            let sid = ctx.wb.sheet(si_cur).identity;
            let hits_ext = ctx.wb.external_pivots.iter().any(|ep| {
                ep.sheet_id == sid
                    && sr1 <= ep.rect.2
                    && sr2 >= ep.rect.0
                    && sc1 <= ep.rect.3
                    && sc2 >= ep.rect.1
            });
            if !hits_ext
                && hit_native.len() == 1
                && sr1 <= hit_native[0].1.0
                && sc1 <= hit_native[0].1.1
                && sr2 >= hit_native[0].1.2
                && sc2 >= hit_native[0].1.3
            {
                let (pid, pr) = hit_native[0];
                let exact = (sr1, sc1, sr2, sc2) == pr;
                let extra_nonempty = !exact
                    && ctx
                        .wb
                        .sheet(si_cur)
                        .iter_rect_views((sr1, sc1, sr2, sc2))
                        .any(|(pos, cell)| {
                            !(pos.row >= pr.0
                                && pos.row <= pr.2
                                && pos.col >= pr.1
                                && pos.col <= pr.3)
                                && !matches!(cell.value().as_ref(), sheetcore::model::Value::Empty)
                        });
                (!extra_nonempty).then_some(pid)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(pid) = delete_pid {
            host.delete_pivot_by_id(pid);
            return;
        }
        *host.ctx_mut().status =
            "不能直接清除数据透视表的局部内容（请全选透视表按 Delete 或右键「删除透视表」）".into();
        return;
    }

    // 清空联动上级后，各表失效的下级在同一步撤销里一并清空。
    let mut cascade_children = false;
    let mut skipped_children = 0usize;
    if matches!(part, ClearPart::Contents) {
        for (si, ranges) in &mut targets {
            let (stale, skipped) = stale_cascade_children(host, *si, ranges);
            skipped_children += skipped;
            cascade_children |= !stale.is_empty();
            ranges.extend(stale.into_iter().map(|(r, c)| (r, c, r, c)));
        }
    }
    let (rects, cur_rect_idx) = if cascade_children {
        let rects = targets
            .iter()
            .find(|(si, _)| *si == si_cur)
            .map(|(_, ranges)| ranges.clone())
            .unwrap_or_default();
        let index = ClearRectIndex::new(&rects);
        (rects, index)
    } else {
        (rects, cur_rect_idx)
    };

    let total_area: u64 = rects
        .iter()
        .map(|&(r1, c1, r2, c2)| (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64)
        .fold(0u64, |a, b| a.saturating_add(b));
    let is_giant_axis = total_area > 200_000
        || rects
            .iter()
            .any(|&(r1, c1, r2, c2)| (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 > 200_000);
    let what = match part {
        ClearPart::Contents => "清除内容",
        ClearPart::Formats => "清除格式",
        ClearPart::All => "清除全部",
    };
    let skipped_note = if skipped_children > 0 {
        format!("（另有 {skipped_children} 个下级受保护或被他人锁定未清空）")
    } else {
        String::new()
    };

    let mut change_runs = false;
    let mut array_edits = Vec::new();
    for (si, ranges) in &targets {
        let target_idx = if *si == si_cur && cur_rect_idx.is_some() {
            None
        } else {
            ClearRectIndex::new(ranges)
        };
        let idx_ref = target_idx
            .as_ref()
            .or(cur_rect_idx.as_ref())
            .expect("non-empty target ranges");
        if *si != si_cur && rects_overlap_any_pivot_indexed(host, *si, idx_ref) {
            *host.ctx_mut().status = "不能清除成组工作表中的数据透视表区域".into();
            return;
        }
        let mut extra_comment_anchors: Vec<(u32, u32)> = Vec::new();
        if policy.writes_comments() {
            {
                let ctx = host.ctx_mut();
                let sh = ctx.wb.sheet(*si);
                if !sh.merges.is_empty() && (!sh.notes.is_empty() || !sh.threads.is_empty()) {
                    for &k in sh.notes.keys().chain(sh.threads.keys()) {
                        if !idx_ref.contains_point(k.row, k.col)
                            && cell_ref_hits_clear_index(sh, idx_ref, &k)
                        {
                            extra_comment_anchors.push((k.row, k.col));
                        }
                    }
                    extra_comment_anchors.sort_unstable();
                    extra_comment_anchors.dedup();
                }
            }
            let thread_ok = if extra_comment_anchors.is_empty() {
                host.thread_rects_allowed(*si, ranges)
            } else {
                let mut check_rects = Vec::with_capacity(ranges.len() + extra_comment_anchors.len());
                check_rects.extend_from_slice(ranges);
                for &(ar, ac) in &extra_comment_anchors {
                    check_rects.push((ar, ac, ar, ac));
                }
                host.thread_rects_allowed(*si, &check_rects)
            };
            if !thread_ok {
                return;
            }
        }
        let mut req = AccessRequirements::for_sheet(*si);
        if policy.writes_cells() {
            req.content_rects.clone_from(ranges);
            match idx_ref.array_edit(*si, host.ctx_mut().wb.sheet(*si)) {
                Ok(Some(edit)) => array_edits.push(edit),
                Ok(None) => {}
                Err(msg) => {
                    *host.ctx_mut().status = format!("{msg}，不能{what}");
                    return;
                }
            }
        }
        if !extra_comment_anchors.is_empty() {
            req.content_cells.extend(extra_comment_anchors);
        }
        if policy.writes_cells() || policy.writes_styles() {
            let ctx = host.ctx_mut();
            let sh = ctx.wb.sheet(*si);
            let has_runs = (!sh.rich.is_empty()
                && sh.rich.keys().any(|&(r, c)| idx_ref.contains_point(r, c)))
                || sh.has_source_character_data_in_rects(ranges);
            change_runs |= has_runs;
            if policy.writes_cells() {
                req.format_cells = has_runs;
            }
        }
        if policy.writes_styles() {
            req.format_cell_rects.clone_from(ranges);
        }
        if !host.preflight_access(&req, what) {
            return;
        }
    }

    let dv_sheets: Vec<usize> = if policy.writes_data_validation() {
        let ctx = host.ctx_mut();
        targets.iter()
            .filter(|(si, ranges)| dv_intersects_rects(ctx.wb.sheet(*si), ranges))
            .map(|(si, _)| *si)
            .collect()
    } else {
        Vec::new()
    };
    let carry_dv = !dv_sheets.is_empty();
    if carry_dv {
        if dv_sheets.contains(&si_cur) {
            if !host.can_paste_validations(true) {
                return;
            }
        } else if host.collab_blocks_validation_sync() {
            *host.ctx_mut().status = "此协作会话尚未协商数据验证同步，请升级后重试或仅粘贴值".into();
            return;
        }
        let protected_other = {
            let ctx = host.ctx_mut();
            dv_sheets.iter().any(|&osi| {
                osi != ctx.sheet_idx
                    && ctx.wb.sheet(osi).protection.as_ref().is_some_and(|p| p.sheet)
            })
        };
        if protected_other {
            *host.ctx_mut().status = "工作表受保护，无法更改数据验证".into();
            return;
        }
    }
    // Full-axis defaults are intervals. In an offline group, take the same
    // sparse snapshots as a single sheet and commit all affected sheets at once.
    let single = targets.len() == 1 && targets[0].0 == si_cur;
    let grouped = (!single && !host.in_room() && !host.has_net()
        && policy.writes_styles()
        && raw_sel_rects.iter().any(|&r| is_full_row_rect(r) || is_full_col_rect(r)))
        .then(|| host.grouped_clear_commit()).flatten();
    if grouped.is_some() || (single && !host.in_room()
        && (is_giant_axis || total_area > sheetcore::undo::COW_BATCH_THRESHOLD as u64))
    {
        let mut apply = |si: usize, rects: &[(u32, u32, u32, u32)], cur_idx: &ClearRectIndex| {
            let ctx = host.ctx_mut();
            let before_sheet = ctx.wb.sheet(si).clone();
            let protected = before_sheet.protection.as_ref().is_some_and(|p| p.sheet);
            let mut cells_removed = 0usize;
            let mut rich_cleared = false;
            let mut styles =
                std::mem::replace(&mut ctx.wb.styles, sheetcore::style::StyleTable::new());
            {
                let sh = ctx.wb.sheet_mut(si);
                if policy.writes_cells() {
                    cells_removed = sh.clear_inputs_in_rects(rects);
                    if let Some(edit) = array_edits.iter().find(|edit| edit.sheet == si) {
                        edit.install(sh);
                    }
                } else if policy.writes_styles() {
                    for &(r1, c1, r2, c2) in rects {
                        rich_cleared |= sh.strip_character_formatting_rect(r1, c1, r2, c2);
                    }
                }
                if policy.writes_styles() {
                    let mut full_sheet = false;
                    let mut full_width_rows: Vec<(u32, u32)> = Vec::new();
                    let mut full_height_cols: Vec<(u32, u32)> = Vec::new();
                    let mut other_style_rects: Vec<(u32, u32, u32, u32)> = Vec::new();
                    for &rect in rects {
                        let (r1, c1, r2, c2) = rect;
                        if is_full_sheet_rect(rect) {
                            full_sheet = true;
                        } else if is_full_row_rect(rect) {
                            full_width_rows.push((r1, r2));
                        } else if is_full_col_rect(rect) {
                            full_height_cols.push((c1, c2));
                        } else {
                            other_style_rects.push((r1, c1, r2, c2));
                        }
                    }
                    if protected {
                        let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
                        if full_sheet {
                            Workbook::apply_style_id_full_sheet_preserving_protection_on(
                                sh,
                                &mut styles,
                                0,
                                &mut prot_cache,
                            );
                        } else {
                            for (r1, r2) in full_width_rows {
                                Workbook::apply_style_id_full_rows_preserving_protection_on(
                                    sh,
                                    &mut styles,
                                    r1,
                                    r2,
                                    0,
                                    &mut prot_cache,
                                );
                            }
                            for (c1, c2) in full_height_cols {
                                Workbook::apply_style_id_full_cols_preserving_protection_on(
                                    sh,
                                    &mut styles,
                                    c1,
                                    c2,
                                    |_| 0,
                                    &mut prot_cache,
                                );
                            }
                            for (r1, c1, r2, c2) in other_style_rects {
                                let mut eff_r2 = r2;
                                if r1 > 0 && r2 >= 1_000_000 {
                                    let col_styled =
                                        sh.col_styles.spans_in_range(c1, c2).next().is_some();
                                    if !col_styled {
                                        let max_styled_r = sh
                                            .styles
                                            .max_coords()
                                            .map(|(r, _)| r)
                                            .into_iter()
                                            .chain(sh.row_styles.max_index())
                                            .max();
                                        match max_styled_r {
                                            Some(mr) if mr >= r1 => eff_r2 = eff_r2.min(mr),
                                            _ => continue,
                                        }
                                    }
                                }
                                Workbook::apply_style_id_rect_preserving_protection_on(
                                    sh,
                                    &mut styles,
                                    (r1, c1, eff_r2, c2),
                                    0,
                                    &mut prot_cache,
                                );
                            }
                        }
                    } else if full_sheet {
                        sh.clear_full_width_row_styles(&[(0, sheetcore::sync::MAX_ROWS - 1)]);
                    } else {
                        if !full_width_rows.is_empty() {
                            sh.clear_full_width_row_styles(&full_width_rows);
                        }
                        for (c1, c2) in full_height_cols {
                            sh.set_col_style_range(c1, c2, 0);
                            if !sh.styles.is_empty() || !sh.row_styles.is_empty() {
                                sh.set_style_rect(0, c1, sheetcore::sync::MAX_ROWS - 1, c2, 0);
                            }
                        }
                        for (r1, c1, r2, c2) in other_style_rects {
                            // Clamp unbounded empty row tails (e.g. filtered whole-column tails)
                            // when no col_styles/row_styles/styles exist past the data boundary.
                            let mut eff_r2 = r2;
                            if r1 > 0 && r2 >= 1_000_000 {
                                let col_styled =
                                    sh.col_styles.spans_in_range(c1, c2).next().is_some();
                                if !col_styled {
                                    let max_styled_r = sh
                                        .styles
                                        .max_coords()
                                        .map(|(r, _)| r)
                                        .into_iter()
                                        .chain(sh.row_styles.max_index())
                                        .max();
                                    match max_styled_r {
                                        Some(mr) if mr >= r1 => eff_r2 = eff_r2.min(mr),
                                        _ => continue,
                                    }
                                }
                            }
                            sh.set_style_rect(r1, c1, eff_r2, c2, 0);
                        }
                    }
                }
                if policy.writes_comments() {
                    let nks: Vec<_> = if sh.notes.is_empty() {
                        Vec::new()
                    } else {
                        sh.notes
                            .keys()
                            .copied()
                            .filter(|k| cell_ref_hits_clear_index(sh, cur_idx, k))
                            .collect()
                    };
                    for k in &nks {
                        sh.notes.remove(k);
                    }
                    if !nks.is_empty() {
                        sh.notes_dirty = true;
                    }
                    let tks: Vec<_> = if sh.threads.is_empty() {
                        Vec::new()
                    } else {
                        sh.threads
                            .keys()
                            .copied()
                            .filter(|k| cell_ref_hits_clear_index(sh, cur_idx, k))
                            .collect()
                    };
                    for k in &tks {
                        sh.threads.remove(k);
                    }
                    if !tks.is_empty() {
                        sh.threads_dirty = true;
                    }
                }
                if carry_dv {
                    for &rect in rects {
                        clipboard::CopiedValidations::remove_from_source(sh, rect, None, None);
                    }
                }
            }
            ctx.wb.styles = styles;
            let dv_changed = carry_dv && before_sheet.dv != ctx.wb.sheet(si).dv;
            if dv_changed {
                *ctx.last_fill = None;
            }
            (
                before_sheet,
                cells_removed,
                dv_changed,
                rich_cleared,
                (si, ctx.sel.0, ctx.sel.1),
            )
        };
        if let Some(commit) = grouped {
            let mut before = Vec::with_capacity(targets.len());
            for (si, ranges) in &targets {
                let index = ClearRectIndex::new(ranges).expect("non-empty selected ranges");
                let (sheet, ..) = apply(*si, ranges, &index);
                before.push((*si, sheet));
            }
            let focus = {
                let ctx = host.ctx_mut();
                (si_cur, ctx.sel.0, ctx.sel.1)
            };
            if let Some((id, changed)) = commit(host, what, &before, focus, policy.writes_cells()) {
                let mut changed = changed.into_iter().peekable();
                for (si, ranges) in &targets {
                    if changed.next_if_eq(si).is_some() {
                        host.audit_note_style_rects(what, *si, ranges, Some(id));
                    }
                }
                host.set_repeat_action(RepeatAction::Clear(part));
                *host.ctx_mut().status = format!("已{what}{skipped_note}");
            }
            crate::recalc_sched::dispose_large_value(before);
            return;
        }
        let (before_sheet, cells_removed, dv_changed, rich_cleared, focus) =
            apply(si_cur, &rects, cur_rect_idx.as_ref().expect("non-empty primary"));
        let si = si_cur;
        let recalc = if policy.writes_cells() && (cells_removed > 0 || !array_edits.is_empty()) {
            sheetcore::tx::RecalcScope::Full
        } else {
            sheetcore::tx::RecalcScope::None
        };
        let undo_id = host.commit_fill_cow_batch_tx(
            what,
            si,
            &before_sheet,
            focus,
            recalc,
            dv_changed || rich_cleared || !array_edits.is_empty(),
        );
        if undo_id.is_some() {
            if !policy.writes_cells() && policy.writes_styles() {
                host.audit_note_style_rects(what, si, &rects, undo_id);
            }
            host.set_repeat_action(RepeatAction::Clear(part));
            *host.ctx_mut().status = format!("已{what}{skipped_note}");
        }
        crate::recalc_sched::dispose_large_value(before_sheet);
        return;
    }

    // Single-sheet collab whole-axis style clear (`ClearFormats`, or `ClearAll` on a purely
    // style-formatted empty axis with no cells/notes/threads/DV): route through `apply_style_with`
    // so `col_styles`/`row_styles` sync atomically via `AxisStylePatch` without expanding 1M cell
    // style deltas.
    if targets.len() == 1
        && targets[0].0 == si_cur
        && let Some(cur_idx) = cur_rect_idx.as_ref()
        && array_edits.is_empty()
        && (host.in_room() || host.has_net())
        && {
            let ctx = host.ctx_mut();
            can_delegate_collab_axis_clear(
                ctx.wb,
                si_cur,
                &targets[0].1,
                cur_idx,
                policy,
                carry_dv,
                change_runs,
            )
        }
    {
        let (before_rev, prev_status) = {
            let ctx = host.ctx_mut();
            (
                ctx.wb.sheet(si_cur).display_style_revision(),
                std::mem::take(ctx.status),
            )
        };
        host.apply_style_with(reset_cell_style_to_default);
        let changed = host.ctx_mut().wb.sheet(si_cur).display_style_revision() != before_rev;
        if changed {
            host.set_repeat_action(RepeatAction::Clear(part));
            *host.ctx_mut().status = format!("已{what}");
        } else {
            let ctx = host.ctx_mut();
            if ctx.status.is_empty() {
                *ctx.status = prev_status;
            }
        }
        return;
    }

    // The conditional transaction carries defaults as compressed ranges. Unused
    // cells must inherit the cleared default as well as cells in the sparse journal.
    let clear_axes = policy.writes_styles() && (host.in_room() || host.has_net()) && {
        let ctx = host.ctx_mut();
        targets.iter().any(|(si, areas)| {
            let sh = ctx.wb.sheet(*si);
            areas.iter().any(|&rect| {
                (is_full_col_rect(rect) && sh.col_styles.intersects_range(rect.1, rect.3))
                    || (is_full_row_rect(rect) && sh.row_styles.intersects_range(rect.0, rect.2))
            })
        })
    };
    if clear_axes {
        let ctx = host.ctx_mut();
        if targets.iter().any(|(si, _)| ctx.wb.sheet(*si).protection.is_some()) {
            *ctx.status = "工作表受保护，不能同时清除行列默认格式，未清除任何内容".into();
            return;
        }
    }
    let room_original = host.room_paste_original(carry_dv || change_runs || !array_edits.is_empty() || clear_axes);
    let skip_whole_axis_styles = room_original.is_some();
    let style_cap = (host.in_room() || host.has_net()).then_some(COLLAB_STYLE_CLEAR_CAP);
    let mut target_keys: Vec<(usize, Vec<(u32, u32)>, Vec<(u32, u32, u32, u32)>)> =
        Vec::with_capacity(targets.len());
    {
        let ctx = host.ctx_mut();
        for (target_si, rects) in targets {
            let sh = ctx.wb.sheet(target_si);
            #[cfg(test)]
            m5p2b_history::reject_dense_axis(sh, &rects, skip_whole_axis_styles);
            let keys = match collect_clear_keys_for_sheet(
                sh,
                &rects,
                policy,
                style_cap,
                skip_whole_axis_styles,
            ) {
                Ok(keys) => keys,
                Err(msg) => {
                    *ctx.status = msg.into();
                    return;
                }
            };
            target_keys.push((target_si, keys, rects));
        }
    }
    let (before_dvs, all_deltas, clear_note_edit) = {
        let ctx = host.ctx_mut();
        let before_dvs: Vec<(usize, Vec<sheetcore::dv::DataValidation>)> = if room_original.is_none()
        {
            dv_sheets.iter().map(|&si| (si, ctx.wb.sheet(si).dv.clone())).collect()
        } else {
            Vec::new()
        };
        let mut all_deltas = Vec::new();
        let mut clear_note_edit = sheetcore::undo::NoteUndoEdit::default();
        let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
        let mut styles =
            std::mem::replace(&mut ctx.wb.styles, sheetcore::style::StyleTable::new());
        for (target_si, keys, rects) in target_keys {
            let sh = ctx.wb.sheet_mut(target_si);
            let protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
            let before = sheetcore::undo::capture(sh, target_si, &keys);
            if clear_axes && room_original.is_some() && !protected {
                let cols = sheetcore::layout::HiddenIndices::from_intervals(
                    rects.iter().filter(|&&rect| is_full_col_rect(rect)).map(|rect| (rect.1, rect.3)),
                );
                let rows = sheetcore::layout::HiddenIndices::from_intervals(
                    rects.iter().filter(|&&rect| is_full_row_rect(rect)).map(|rect| (rect.0, rect.2)),
                );
                sh.set_col_styles_ranges(cols.intervals().iter().map(|&(lo, hi)| (lo, hi, 0)));
                sh.set_row_styles_ranges(rows.intervals().iter().map(|&(lo, hi)| (lo, hi, 0)));
            }
            for &(r, c) in &keys {
                if policy.writes_cells() && sh.authored_input(r, c).is_some() {
                    if let Some(runs) = sh.rich.get(&(r, c)) {
                        clear_note_edit.rich.push((target_si, (r, c), Some(runs.clone()), None));
                    }
                    if let Some(&vm) = sh.rich_vm.get(&sheetcore::CellRef::new(r, c)) {
                        clear_note_edit.vm.push((target_si, (r, c), Some(vm), None));
                    }
                    sh.remove(r, c);
                }
                if !policy.writes_cells() && policy.writes_styles() {
                    if let Some(runs) = sh.rich.get(&(r, c)) {
                        clear_note_edit.rich.push((target_si, (r, c), Some(runs.clone()), None));
                    }
                    sh.strip_character_formatting_cell(r, c);
                }
                if policy.writes_styles() && protected {
                    Workbook::apply_cell_style_preserving_protection_on(
                        sh,
                        &mut styles,
                        r,
                        c,
                        0,
                        &mut prot_cache,
                    );
                } else if policy.writes_styles() && sh.style_of(r, c) != 0 {
                    sh.set_style(r, c, 0);
                }
            }
            if let Some(edit) = array_edits.iter().find(|a| a.sheet == target_si) {
                edit.install(sh);
            }
            all_deltas.extend(sheetcore::undo::finish(before, sh));
            if policy.writes_comments() && (!sh.notes.is_empty() || !sh.threads.is_empty()) {
                let comment_idx = if target_si == si_cur && cur_rect_idx.is_some() {
                    None
                } else {
                    ClearRectIndex::new(&rects)
                };
                let cidx = comment_idx
                    .as_ref()
                    .or(cur_rect_idx.as_ref())
                    .expect("non-empty comment rects");
                let mut nks: Vec<_> = if sh.notes.is_empty() {
                    Vec::new()
                } else {
                    sh.notes
                        .keys()
                        .copied()
                        .filter(|k| cell_ref_hits_clear_index(sh, cidx, k))
                        .collect()
                };
                nks.sort_unstable_by_key(|k| (k.row, k.col));
                for k in nks {
                    if let Some(old) = sh.notes.remove(&k) {
                        clear_note_edit
                            .notes
                            .push((target_si, (k.row, k.col), Some(old), None));
                        sh.notes_dirty = true;
                    }
                }
                let mut tks: Vec<_> = if sh.threads.is_empty() {
                    Vec::new()
                } else {
                    sh.threads
                        .keys()
                        .copied()
                        .filter(|k| cell_ref_hits_clear_index(sh, cidx, k))
                        .collect()
                };
                tks.sort_unstable_by_key(|k| (k.row, k.col));
                for k in tks {
                    if let Some(old) = sh.threads.remove(&k) {
                        clear_note_edit
                            .threads
                            .push((target_si, (k.row, k.col), Some(old), None));
                        sh.threads_dirty = true;
                    }
                }
            }
            if carry_dv && dv_sheets.contains(&target_si) {
                for &rect in &rects {
                    clipboard::CopiedValidations::remove_from_source(sh, rect, None, None);
                }
            }
        }
        ctx.wb.styles = styles;
        (before_dvs, all_deltas, clear_note_edit)
    };
    if let Some(original) = room_original {
        if all_deltas.is_empty() && clear_note_edit.is_empty() && !carry_dv && !clear_axes && array_edits.is_empty() {
            *host.ctx_mut().wb = original;
            return;
        }
        if host.submit_room_paste(original, false, false) {
            host.ctx_mut().status.push_str(&skipped_note);
            host.set_repeat_action(RepeatAction::Clear(part));
            *host.ctx_mut().last_fill = None;
        }
        return;
    }
    let (dv_refs, dv_changed, focus) = {
        let ctx = host.ctx_mut();
        let mut dv_refs = sheetcore::undo::MoveReferences::default();
        let mut dv_changed = !array_edits.is_empty();
        dv_refs.record_arrays(array_edits);
        for (target_si, old_dv) in before_dvs {
            if old_dv != ctx.wb.sheet(target_si).dv {
                dv_refs.record_pasted_dv(ctx.wb.sheet(target_si), old_dv);
                dv_changed = true;
            }
        }
        if dv_changed {
            *ctx.last_fill = None;
        }
        (
            dv_refs,
            dv_changed,
            (ctx.sheet_idx, ctx.sel.0, ctx.sel.1),
        )
    };
    if all_deltas.is_empty() && !dv_changed && clear_note_edit.is_empty() {
        return;
    }
    let changed_cell_keys = delta_cell_keys(&all_deltas);
    let mut changed_style_sheets: BTreeMap<usize, Vec<(u32, u32, u16)>> = BTreeMap::new();
    if policy.writes_styles() && host.has_net() {
        for d in &all_deltas {
            if d.before_style != d.after_style {
                changed_style_sheets
                    .entry(d.sheet)
                    .or_default()
                    .push((d.row, d.col, d.after_style));
            }
        }
    }
    let recalc = if changed_cell_keys.is_empty() {
        sheetcore::tx::RecalcScope::None
    } else {
        sheetcore::tx::RecalcScope::Cells(changed_cell_keys.clone())
    };
    let invalidate_for_notes = !clear_note_edit.is_empty();
    let note_opt = (!clear_note_edit.is_empty()).then_some(clear_note_edit);
    let action = make_fill_action(what, all_deltas, focus);
    let delegated_sync_ok = host.has_net()
        && !dv_changed
        && note_opt
            .as_ref()
            .is_none_or(|rn| rn.rich.iter().all(|(_, _, _, a)| a.is_none()));
    let _delegated_scope =
        delegated_sync_ok.then(crate::collab_session::scoped_delegated_post_commit_sync);
    if dv_changed {
        host.commit_fill_move_references_tx(
            action,
            note_opt,
            dv_refs,
            true,
            recalc,
            true,
            &changed_cell_keys,
            true,
        );
    } else if !action.is_empty() || note_opt.is_some() {
        host.commit_fill_notes_tx(
            action,
            note_opt,
            true,
            recalc,
            invalidate_for_notes,
            &changed_cell_keys,
            true,
        );
    }
    // 内容与格式是两条独立通道：清除全部/清除格式需同步实际清空后的样式（保留受保护表 locked/hidden）
    if !changed_style_sheets.is_empty() {
        for (target_si, coords) in changed_style_sheets {
            let items: Vec<(u32, u32, sheetcore::style::CellStyle)> = {
                let ctx = host.ctx_mut();
                coords
                    .into_iter()
                    .map(|(r, c, sid)| (r, c, ctx.wb.styles.get(sid).clone()))
                    .collect()
            };
            host.broadcast_style_if_connected(target_si, items);
        }
    }
    host.set_repeat_action(RepeatAction::Clear(part));
    *host.ctx_mut().status = format!("已{what}{skipped_note}");
}

/// 单元格样式库的 5 个预设（真写入 CellStyle）。
pub(crate) fn apply_style_preset(host: &mut impl FillOpHost, kind: &str) {
    let preset: fn(&mut sheetcore::style::CellStyle) = match kind {
        "normal" => |s| {
            let f = s.font.clone();
            *s = sheetcore::style::CellStyle {
                font: f,
                size: 11.0,
                color: [0, 0, 0],
                ..Default::default()
            };
        },
        "title" => |s| {
            s.bold = true;
            s.italic = false;
            s.size = 14.0;
            s.color = [31, 78, 121];
            s.fill = None;
        },
        "heading" => |s| {
            s.bold = true;
            s.size = 11.0;
            s.color = [31, 56, 100];
            s.fill = Some([217, 226, 243]);
        },
        "good" => |s| {
            s.bold = false;
            s.color = [0, 97, 0];
            s.fill = Some([198, 239, 206]);
        },
        "bad" => |s| {
            s.bold = false;
            s.color = [156, 0, 6];
            s.fill = Some([255, 199, 206]);
        },
        _ => return,
    };
    let primary_rect = host.sel_rect();
    let (si, rects) = {
        let ctx = host.ctx_mut();
        let mut sel_rects = ctx.extra_sel.to_vec();
        sel_rects.push(primary_rect);
        let vis = visible_rects_for_filter(ctx.wb.sheet(ctx.sheet_idx), &sel_rects);
        (ctx.sheet_idx, vis)
    };
    if rects.is_empty() {
        return;
    }
    let mut req = AccessRequirements::for_sheet(si);
    for &rect in &rects {
        req = req.with_format_rect(rect);
    }
    if !host.preflight_access(&req, "应用单元格样式") {
        return;
    }
    host.apply_style_with(preset);
}

/// 填充：把选区第一可见行复制到其余可见行（值、公式、样式、数据验证，自动跳过筛选隐藏行）。
#[allow(dead_code)]
pub(crate) fn fill_down(host: &mut impl FillOpHost) {
    let (r1, c1, r2, c2) = host.sel_rect();
    let ctx = host.ctx_mut();
    if r2 <= r1 || ctx.wb.sheet(ctx.sheet_idx).any_merge_overlapping_rect(r1, c1, r2, c2) {
        fill_cmd(host, true);
        return;
    }
    if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 > 200_000 {
        *host.ctx_mut().status = "填充范围过大（超过 20 万格），请缩小选区".into();
        return;
    }
    let (si, has_hidden, src_row) = {
        let ctx = host.ctx_mut();
        let si = ctx.sheet_idx;
        let sh = ctx.wb.sheet(si);
        let has_hidden = !sh.hidden_rows.is_empty() && sh.hidden_rows.intersects_range(r1, r2);
        let src_row = if has_hidden {
            match (r1..=r2).find(|r| !sh.hidden_rows.contains(r)) {
                Some(r) if r < r2 => r,
                _ => {
                    *ctx.status = "选区内没有可填充的可见行（筛选隐藏行已保留）".into();
                    return;
                }
            }
        } else {
            r1
        };
        (si, has_hidden, src_row)
    };
    if host.rect_overlaps_any_pivot(si, (src_row + 1, c1, r2, c2)) {
        *host.ctx_mut().status = "不能在数据透视表区域内填充".into();
        return;
    }
    let policy = CellTransferPolicy::for_op(TransferOpKind::Fill);
    let mapped_rows = {
        let ctx = host.ctx_mut();
        MappedRows::visible_in_range(
            ctx.wb.sheet(si),
            src_row + 1,
            r2,
            if has_hidden {
                RowFilterMode::FilterHiddenOnly
            } else {
                RowFilterMode::None
            },
        )
    };
    if mapped_rows.is_empty() {
        *host.ctx_mut().status = "选区内没有可填充的可见单元格（筛选隐藏行已保留）".into();
        return;
    }
    let vis_intervals = mapped_rows.intervals();
    let vis_dst_rows = mapped_rows
        .to_dense_rows(200_000)
        .unwrap_or_default();
    let keys = mapped_rows.keys(c1, c2);
    let runs_change = fill_runs_change(host.ctx_mut().wb.sheet(si), &vis_intervals, c1, c2, src_row, true);
    let styles_change = runs_change || policy.writes_styles() && {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        fill_down_rect_styles_change(&ctx.wb.styles, sh, src_row, c1, c2, &vis_intervals)
    };
    let req = fill_access_requirements(
        si,
        &vis_intervals,
        c1,
        c2,
        policy.writes_cells(),
        styles_change,
    );
    let Ok(array_edit) = preflight_fill(host, &req, "向下填充") else { return };
    let w = c2 - c1 + 1;
    let Some(dv_plan) = CellTransferPlan::for_fill(
        policy,
        si,
        SourceAxis::Contiguous {
            start: src_row,
            len: 1,
        },
        SourceAxis::Contiguous { start: c1, len: w },
        mapped_rows,
        c1,
        w,
    ) else {
        return;
    };
    let (dv_clip, carry_dv) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let clip =
            clipboard::CopiedValidations::capture(sh, (src_row, c1, src_row, c2), None, None);
        let carry = policy.writes_data_validation() && clip.touches_plan(sh, &dv_plan);
        (clip, carry)
    };
    if !host.can_paste_validations(carry_dv) {
        return;
    }
    let room_original = host.room_paste_original(carry_dv || runs_change || array_edit.is_some());
    let (before_dv, before_rich, txn) = {
        let ctx = host.ctx_mut();
        let before_dv = carry_dv.then(|| ctx.wb.sheet(si).dv.clone());
        let before_rich = capture_rich_before_coords(ctx.wb.sheet(si), &keys);
        let txn = capture_sheet_txn(ctx.wb, si, &keys);
        let manual = ctx.manual_calc || ctx.wb.calc_manual;
        let mut formulas = sheetcore::refs::FillFormulas::default();
        let protected = ctx.wb.sheet(si).protection.as_ref().is_some_and(|p| p.sheet);
        let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
        let mut styles =
            std::mem::replace(&mut ctx.wb.styles, sheetcore::style::StyleTable::new());
        let sh = ctx.wb.sheet_mut(si);
        for cc in c1..=c2 {
            let src = sh.authored_input(src_row, cc).map(|c| c.into_owned());
            let style_id = sh.style_of(src_row, cc);
            for &rr in &vis_dst_rows {
                let style_id = if policy.writes_styles() && protected {
                    styles.protected_format_id(sh.style_of(rr, cc), style_id, &mut prot_cache)
                } else {
                    style_id
                };
                if policy.writes_cells() {
                    match &src {
                        Some(cell) => {
                            let mut next_cell = policy
                                .transform_cell(cell, |f| {
                                    formulas.translate(f, i64::from(rr - src_row), 0)
                                })
                                .unwrap_or_default();
                            settle_fill(sh.authored_input(rr, cc).as_deref(), &mut next_cell, manual);
                            if next_cell.is_blank() {
                                if !sh.input_state(rr, cc).is_spill_tail() {
                                    sh.remove(rr, cc);
                                }
                            } else {
                                sh.set(rr, cc, next_cell);
                            }
                        }
                        None => {
                            if !sh.input_state(rr, cc).is_spill_tail()
                                && sh.authored_input(rr, cc).is_some()
                            {
                                sh.remove(rr, cc);
                            }
                        }
                    }
                }
                copy_fill_metadata(sh, (src_row, cc), (rr, cc), true);
                if policy.writes_styles() && sh.style_of(rr, cc) != style_id {
                    sh.set_style(rr, cc, style_id);
                }
            }
        }
        if carry_dv {
            dv_clip.paste_plan(sh, &dv_plan);
        }
        ctx.wb.styles = styles;
        (before_dv, before_rich, txn)
    };
    if let Some(edit) = &array_edit {
        host.ctx_mut().wb.apply_array_edits(std::slice::from_ref(edit));
    }
    if let Some(original) = room_original {
        if host.submit_room_paste(original, false, false) {
            host.set_repeat_action(RepeatAction::FillDown);
        }
        return;
    }
    let (deltas, changed_old_dv, rich_notes, focus, style_sids) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let deltas = sheetcore::undo::finish(txn, sh);
        let changed_old_dv = before_dv.filter(|old| *old != sh.dv);
        let rich_notes = finish_rich_note_edit(si, sh, before_rich);
        let style_sids: Vec<(u32, u32, u16)> = deltas
            .iter()
            .filter(|d| d.before_style != d.after_style)
            .map(|d| (d.row, d.col, d.after_style))
            .collect();
        (deltas, changed_old_dv, rich_notes, (si, ctx.sel.0, ctx.sel.1), style_sids)
    };
    let cell_keys = delta_cell_keys(&deltas);
    let recalc = if cell_keys.is_empty() {
        sheetcore::tx::RecalcScope::None
    } else {
        sheetcore::tx::RecalcScope::Cells(cell_keys.clone())
    };
    let action = make_fill_action("填充", deltas, focus);
    let delegated_sync_ok = host.has_net()
        && array_edit.is_none() && changed_old_dv.is_none()
        && rich_notes
            .as_ref()
            .is_none_or(|rn| rn.rich.iter().all(|(_, _, _, a)| a.is_none()));
    let _delegated_scope =
        delegated_sync_ok.then(crate::collab_session::scoped_delegated_post_commit_sync);
    let committed = commit_fill_changes(
        host, action, rich_notes, changed_old_dv, array_edit, recalc, &cell_keys,
    );
    if committed.is_some() {
        if !style_sids.is_empty() && host.in_room() {
            let style_wire: Vec<_> = {
                let ctx = host.ctx_mut();
                style_sids
                    .into_iter()
                    .map(|(r, c, sid)| (r, c, ctx.wb.styles.get(sid).clone()))
                    .collect()
            };
            host.queue_or_broadcast_style(si, style_wire);
        }
        host.set_repeat_action(RepeatAction::FillDown);
        *host.ctx_mut().status = "已向下填充".into();
    }
}

// ============================================================================
// 3. Selection Drag Move / Shift-Insert / Ctrl-Copy
// ============================================================================

/// 收集因移动选区而需要重定位公式引用的工作簿其他单元格。
pub(crate) fn collect_move_formula_rewrites(
    wb: &Workbook,
    src_si: usize,
    src_rect: (u32, u32, u32, u32),
    dst_si: usize,
    dr: i64,
    dc: i64,
    exclude_dst: Option<(usize, (u32, u32, u32, u32))>,
) -> Vec<(usize, u32, u32, String)> {
    let src_name = &wb.sheet(src_si).name;
    let dst_name = &wb.sheet(dst_si).name;
    let in_box = |rect: (u32, u32, u32, u32), r: u32, c: u32| {
        r >= rect.0 && r <= rect.2 && c >= rect.1 && c <= rect.3
    };
    let mut out = Vec::new();
    for (s_idx, sh) in wb.sheets.iter().enumerate() {
        let own_name = &sh.name;
        for (cref, cell) in sh.iter() {
            if s_idx == src_si && in_box(src_rect, cref.row, cref.col) {
                continue;
            }
            if let Some((ex_si, ex_rect)) = exclude_dst
                && s_idx == ex_si
                && in_box(ex_rect, cref.row, cref.col)
            {
                continue;
            }
            let Some(f) = cell.formula.as_deref() else {
                continue;
            };
            let nf = sheetcore::refs::relocate_moved_rect(
                f, own_name, src_name, src_rect, dst_name, dr, dc,
            );
            if nf != f {
                out.push((s_idx, cref.row, cref.col, nf));
            }
        }
    }
    out
}

/// Capture the styles before either rectangle changes. An outer border can be
/// stored on the adjoining unselected cell, which keeps its own side of the line.
fn drag_styles(
    wb: &Workbook,
    si: usize,
    (top, left, bottom, right): (u32, u32, u32, u32),
) -> (sheetcore::style::StyleTable, Vec<u16>) {
    let sheet = wb.sheet(si);
    let mut palette = wb.styles.clone();
    let mut variants = std::collections::HashMap::new();
    let mut ids = Vec::with_capacity((bottom - top + 1) as usize * (right - left + 1) as usize);
    for r in top..=bottom {
        for c in left..=right {
            let base = sheet.style_of(r, c);
            let mut sid = base;
            if r == top || r == bottom || c == left || c == right {
                let style = wb.styles.get(base);
                let mut edges = style.border;
                for (side, outside, neighbour) in [
                    (0, c == left, c.checked_sub(1).map(|col| (r, col))),
                    (1, c == right, (c + 1 < sheetcore::sync::MAX_COLS).then_some((r, c + 1))),
                    (2, r == top, r.checked_sub(1).map(|row| (row, c))),
                    (3, r == bottom, (r + 1 < sheetcore::sync::MAX_ROWS).then_some((r + 1, c))),
                ] {
                    if outside && let Some((row, col)) = neighbour {
                        let opposite = wb.styles.get(sheet.style_of(row, col)).border[side ^ 1];
                        if crate::border_lines::border_rank(&opposite) > crate::border_lines::border_rank(&edges[side]) {
                            edges[side] = opposite;
                        }
                    }
                }
                if edges != style.border {
                    sid = *variants.entry((base, edges)).or_insert_with(|| {
                        let mut derived = style.clone();
                        derived.border = edges;
                        palette.intern_derived(base, derived)
                    });
                }
            }
            ids.push(sid);
        }
    }
    (palette, ids)
}

fn expand_single_merge_anchor_rect(
    sh: &sheetcore::Sheet,
    rect: (u32, u32, u32, u32),
) -> (u32, u32, u32, u32) {
    if rect.0 == rect.2
        && rect.1 == rect.3
        && let Some(m) = sh.merge_at(rect.0, rect.1)
        && m.0 == rect.0
        && m.1 == rect.1
    {
        return m;
    }
    rect
}

struct DragMergePlan {
    src_merges: Vec<(u32, u32, u32, u32)>,
    dst_merges: Vec<(u32, u32, u32, u32)>,
}

fn plan_drag_merges(
    sh: &sheetcore::Sheet,
    src: (u32, u32, u32, u32),
    dst: (u32, u32, u32, u32),
    is_move: bool,
) -> Result<DragMergePlan, &'static str> {
    if sh.merges.is_empty() {
        return Ok(DragMergePlan {
            src_merges: Vec::new(),
            dst_merges: Vec::new(),
        });
    }
    let contains = |outer: (u32, u32, u32, u32), m: (u32, u32, u32, u32)| {
        m.0 >= outer.0 && m.2 <= outer.2 && m.1 >= outer.1 && m.3 <= outer.3
    };
    let mut src_merges = Vec::new();
    for m in sh.merges.overlapping_rect(src.0, src.1, src.2, src.3) {
        if !contains(src, m) {
            return Err("不能部分移动或复制合并单元格，请选中完整合并区域");
        }
        src_merges.push(m);
    }
    let mut dst_merges = Vec::new();
    for m in sh.merges.overlapping_rect(dst.0, dst.1, dst.2, dst.3) {
        if is_move && src_merges.contains(&m) {
            continue;
        }
        if !contains(dst, m) {
            return Err("目标区域包含部分合并单元格，无法覆盖（请调整目标位置或先取消合并）");
        }
        dst_merges.push(m);
    }
    Ok(DragMergePlan {
        src_merges,
        dst_merges,
    })
}

/// 拖动选区移动（dr/dc 可正可负）：值、样式、批注、富文本、超链接一起搬。
pub(crate) fn move_selection_by(host: &mut impl FillOpHost, dr: i64, dc: i64) {
    move_selection_with_history(host, dr, dc, true);
}

// An insert-and-move records its own combined structural history after this step.
pub(crate) fn move_selection_with_history(
    host: &mut impl FillOpHost,
    dr: i64,
    dc: i64,
    record_history: bool,
) -> bool {
    if host.edit_blocked() {
        return false;
    }
    let follow_protected = host.follows_moves_on_protected_sheets();
    let raw_sel = host.sel_rect();
    let (si, (r1, c1, r2, c2)) = {
        let ctx = host.ctx_mut();
        let si = ctx.sheet_idx;
        (si, expand_single_merge_anchor_rect(ctx.wb.sheet(si), raw_sel))
    };
    if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 > 200_000 {
        *host.ctx_mut().status = "移动选区过大（超过 20 万格），操作已取消".into();
        return false;
    }
    let nr1 = (r1 as i64 + dr).max(0) as u32;
    let nc1 = (c1 as i64 + dc).max(0) as u32;
    let nr2 = nr1 + (r2 - r1);
    let nc2 = nc1 + (c2 - c1);
    if (nr1, nc1) == (r1, c1) {
        return false;
    }
    if host.rect_overlaps_any_pivot(si, (r1, c1, r2, c2))
        || host.rect_overlaps_any_pivot(si, (nr1, nc1, nr2, nc2))
    {
        *host.ctx_mut().status =
            "不能拖拽移动数据透视表的局部区域（请使用「透视表分析 → 移动透视表」）".into();
        return false;
    }
    if !host.thread_rects_allowed(si, &[(r1, c1, r2, c2), (nr1, nc1, nr2, nc2)]) {
        return false;
    }
    if nr2 >= sheetcore::sync::MAX_ROWS || nc2 >= sheetcore::sync::MAX_COLS {
        *host.ctx_mut().status = "移动目标超出工作表边界".into();
        return false;
    }
    if {
        let sh = host.ctx_mut().wb.sheet(si);
        sh.hidden_rows.intersects_range(r1, r2) || sh.hidden_rows.intersects_range(nr1, nr2)
    } {
        *host.ctx_mut().status =
            "不能在包含筛选隐藏行的区域执行拖拽移动，请先清除筛选或仅选择连续可见行".into();
        return false;
    }
    let merge_plan = {
        let sh = host.ctx_mut().wb.sheet(si);
        match plan_drag_merges(sh, (r1, c1, r2, c2), (nr1, nc1, nr2, nc2), true) {
            Ok(plan) => plan,
            Err(msg) => {
                *host.ctx_mut().status = msg.into();
                return false;
            }
        }
    };
    let merges_change = !merge_plan.src_merges.is_empty() || !merge_plan.dst_merges.is_empty();
    let eff_dr = nr1 as i64 - r1 as i64;
    let eff_dc = nc1 as i64 - c1 as i64;
    let array_move = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        match sheetcore::undo::ArrayEdit::plan_move(si, sh, (r1, c1, r2, c2), (nr1, nc1, nr2, nc2)) {
            Ok(edit) => edit,
            Err(message) => {
                *ctx.status = message.into();
                return false;
            }
        }
    };
    let ext_rewrites = {
        let ctx = host.ctx_mut();
        collect_move_formula_rewrites(
            ctx.wb,
            si,
            (r1, c1, r2, c2),
            si,
            eff_dr,
            eff_dc,
            Some((si, (nr1, nc1, nr2, nc2))),
        )
    };
    if hidden_formula_copy_blocked(host, (r1, c1, r2, c2), (nr1, nc1, nr2, nc2)) {
        return false;
    }
    let (drag_palette, dst_styles) = drag_styles(host.ctx_mut().wb, si, (r1, c1, r2, c2));
    let (src_styles_change, dst_styles_change) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let in_dst = |r: u32, c: u32| r >= nr1 && r <= nr2 && c >= nc1 && c <= nc2;
        let mut src_fmt = false;
        'src_scan: for r in r1..=r2 {
            for c in c1..=c2 {
                if !in_dst(r, c) && (sh.style_of(r, c) != 0 || sh.rich.contains_key(&(r, c))) {
                    src_fmt = true;
                    break 'src_scan;
                }
            }
        }
        let mut dst_fmt = false;
        'dst_scan: for dr0 in 0..=(r2 - r1) {
            for dc0 in 0..=(c2 - c1) {
                let index = dr0 as usize * (c2 - c1 + 1) as usize + dc0 as usize;
                if sh.style_of(nr1 + dr0, nc1 + dc0) != dst_styles[index]
                    || sh.rich.get(&(r1 + dr0, c1 + dc0)) != sh.rich.get(&(nr1 + dr0, nc1 + dc0))
                {
                    dst_fmt = true;
                    break 'dst_scan;
                }
            }
        }
        (src_fmt, dst_fmt)
    };
    let mut main_req = AccessRequirements::for_sheet(si)
        .with_content_rect((nr1, nc1, nr2, nc2))
        .with_source_clear(
            si,
            Vec::new(),
            vec![(r1, c1, r2, c2)],
            src_styles_change || !merge_plan.src_merges.is_empty(),
        );
    if dst_styles_change || merges_change {
        main_req = main_req.with_format_rect((nr1, nc1, nr2, nc2));
    }
    let mut keys = sheetcore::undo::rect_keys(r1, c1, r2, c2);
    keys.extend(sheetcore::undo::rect_keys(nr1, nc1, nr2, nc2));
    for &(s, rr, cc, _) in &ext_rewrites {
        if s == si {
            keys.push((rr, cc));
            main_req.content_cells.push((rr, cc));
        }
    }
    keys.sort_unstable();
    keys.dedup();
    main_req.content_cells.sort_unstable();
    main_req.content_cells.dedup();
    if !host.preflight_access(&main_req, "移动单元格") {
        return false;
    }
    let cross_before: Vec<(usize, Vec<sheetcore::undo::CellDelta>)> = {
        let ctx = host.ctx_mut();
        let mut by_sheet: BTreeMap<usize, Vec<(u32, u32)>> = BTreeMap::new();
        for &(s, rr, cc, _) in &ext_rewrites {
            if s != si {
                by_sheet.entry(s).or_default().push((rr, cc));
            }
        }
        by_sheet
            .into_iter()
            .map(|(s, mut ks)| {
                ks.sort_unstable();
                ks.dedup();
                (s, sheetcore::undo::capture(ctx.wb.sheet(s), s, &ks))
            })
            .collect()
    };
    for (sheet, captured) in &cross_before {
        let mut cross_req = AccessRequirements::for_sheet(*sheet);
        cross_req.content_cells = captured.iter().map(|d| (d.row, d.col)).collect();
        if !host.preflight_access(&cross_req, "移动单元格") {
            return false;
        }
    }
    let policy = CellTransferPolicy::for_op(TransferOpKind::CutMove);
    let Some(transfer_plan) =
        CellTransferPlan::for_rect_transfer(policy, si, (r1, c1, r2, c2), (nr1, nc1))
    else {
        *host.ctx_mut().status = "移动目标超出工作表边界".into();
        return false;
    };
    let (moved_dv, carry_dv, moved_cf, carry_cf) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let moved_dv = clipboard::CopiedValidations::capture(sh, (r1, c1, r2, c2), None, None);
        let carry_dv = policy.writes_data_validation()
            && (!moved_dv.is_empty() || moved_dv.touches_plan(sh, &transfer_plan));
        let moved_cf = clipboard::CopiedRules::capture(sh, (r1, c1, r2, c2), None, None);
        let can_format_cf = sh
            .protection
            .as_ref()
            .is_none_or(|p| p.can(sheetcore::protection::ProtOp::FormatCells));
        let carry_cf = policy.writes_conditional_format()
            && can_format_cf
            && (!moved_cf.is_empty() || moved_cf.touches_plan(&sh.cf, &transfer_plan));
        (moved_dv, carry_dv, moved_cf, carry_cf)
    };
    if !host.can_paste_validations(carry_dv) {
        return false;
    }
    let room_original = host.room_paste_original(true);
    let (txn, move_note_edit, move_merge_edit, refs, names_changed, invalidate_render, ext_move_change) = {
        let ctx = host.ctx_mut();
        ctx.wb.styles = drag_palette;
        let before_merges = merges_change.then(|| ctx.wb.sheet(si).merges.to_vec());
        let before_dv = carry_dv.then(|| ctx.wb.sheet(si).dv.clone());
        let before_cf = carry_cf.then(|| ctx.wb.sheet(si).cf.clone());
        let link_changes = if policy.writes_hyperlinks() {
            sheetcore::hyperlinks::cut_links(
                ctx.wb,
                si,
                (r1, c1, r2, c2),
                si,
                (nr1, nc1),
                None,
                None,
                false,
            )
        } else {
            Vec::new()
        };
        let txn = capture_sheet_txn(ctx.wb, si, &keys);
        let array_source = array_move.as_ref().map(|_| ctx.wb.sheet(si).clone());
        let src_sheet_name = ctx.wb.sheet(si).name.clone();
        let w = (c2 - c1 + 1) as usize;
        let mut cells: Vec<(u32, u32, Option<Cell>, bool)> = Vec::new();
        for r in r1..=r2 {
            for c in c1..=c2 {
                let sheet = ctx.wb.sheet(si);
                let state = sheet.input_state(r, c);
                let cell = state.input.map(|cell| cell.into_owned());
                let declared_dynamic =
                    policy.carries_dynamic_declaration() && state.declared_dynamic;
                if cell.is_some() || declared_dynamic {
                    cells.push((r - r1, c - c1, cell, declared_dynamic));
                }
            }
        }
        let mut annotations = TransferredAnnotations::capture(
            ctx.wb.sheet(si),
            (r1, c1, r2, c2),
            (nr1, nc1, nr2, nc2),
            true,
        );
        let movement = clipboard::cut::CutRange::drag(ctx.wb, si, (r1, c1, r2, c2), (nr1, nc1));
        let rich = movement.rich_changes_for_policy(ctx.wb, si, &policy);
        let mut refs = movement.workbook_references(ctx.wb, follow_protected);
        let mut styles =
            std::mem::replace(&mut ctx.wb.styles, sheetcore::style::StyleTable::new());
        {
            let sh = ctx.wb.sheet_mut(si);
            let protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
            let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
            let in_dst = |r: u32, c: u32| r >= nr1 && r <= nr2 && c >= nc1 && c <= nc2;
            for r in r1..=r2 {
                for c in c1..=c2 {
                    if sh.authored_input(r, c).is_some() {
                        sh.remove(r, c);
                    }
                    if !in_dst(r, c) && (sh.style_of(r, c) != 0 || sh.rich.contains_key(&(r, c))) {
                        if protected {
                            Workbook::apply_cell_style_preserving_protection_on(
                                sh,
                                &mut styles,
                                r,
                                c,
                                0,
                                &mut prot_cache,
                            );
                            continue;
                        }
                        sh.set_style(r, c, 0);
                    }
                }
            }
            // Empty source cells overwrite the corresponding destination slots too.
            for dr0 in 0..=(r2 - r1) {
                for dc0 in 0..=(c2 - c1) {
                    let (r, c) = (nr1 + dr0, nc1 + dc0);
                    if sh.authored_input(r, c).is_some() {
                        sh.remove(r, c);
                    }
                    let target_sid = dst_styles[(dr0 as usize) * w + (dc0 as usize)];
                    let target_sid = if protected {
                        styles.protected_format_id(sh.style_of(r, c), target_sid, &mut prot_cache)
                    } else {
                        target_sid
                    };
                    if sh.style_of(r, c) != target_sid {
                        sh.set_style(r, c, target_sid);
                    }
                }
            }
            // 先清掉源区域与目标区域上的附属数据，再把快照写到目标（源/目标重叠也不会丢）
            for r in r1..=r2 {
                for c in c1..=c2 {
                    if sh.rich.remove(&(r, c)).is_some() {
                        sh.rich_dirty = true;
                    }
                }
            }
            if policy.writes_comments() {
                annotations.apply_to_sheet(sh, (nr1, nc1));
            }
            for (dr0, dc0, cell_opt, declared_dynamic) in cells {
                let (r, c) = (nr1 + dr0, nc1 + dc0);
                if let Some(cell) = cell_opt {
                    // Excel 拖拽移动语义：不平移块外引用，仅重定位块内自引用
                    let moved_cell = policy
                        .transform_cell(&cell, |f| {
                            sheetcore::refs::relocate_moved_rect(
                                f,
                                &src_sheet_name,
                                &src_sheet_name,
                                (r1, c1, r2, c2),
                                &src_sheet_name,
                                eff_dr,
                                eff_dc,
                            )
                        })
                        .unwrap_or(cell);
                    if policy.carries_dynamic_declaration() {
                        sh.set_with_dynamic_declaration(r, c, moved_cell, declared_dynamic);
                    } else {
                        sh.set(r, c, moved_cell);
                    }
                }
            }
            if merges_change {
                sh.transfer_drag_merges(
                    &merge_plan.src_merges,
                    &merge_plan.dst_merges,
                    eff_dr,
                    eff_dc,
                    true,
                );
            }
        }
        ctx.wb.styles = styles;
        sheetcore::undo::NoteUndoEdit::install_links(ctx.wb, &link_changes);
        if let (Some(edit), Some(before)) = (array_move, array_source) {
            ctx.wb.apply_array_edits(std::slice::from_ref(&edit));
            ctx.wb.apply_array_move(si, &before, (r1, c1, r2, c2), (nr1, nc1));
            refs.record_arrays([edit]);
        }
        let move_note_edit = annotations.finish_undo_edit(ctx.wb.sheet(si), si, link_changes);
        let move_merge_edit = before_merges
            .and_then(|b| sheetcore::undo::MergeEdit::between(si, &b, &ctx.wb.sheet(si).merges));
        ctx.wb.apply_move_formula_rewrites(&ext_rewrites);
        let names_changed = refs.replay(ctx.wb, true);
        refs.install_cut_rich(ctx.wb, rich);
        let mut invalidate_render = refs.original_cf(ctx.wb.sheet(si).identity).is_some();
        if carry_dv || carry_cf {
            let ext_move = movement.to_external_ref_change();
            {
                let sh = ctx.wb.sheet_mut(si);
                let own_name = sh.name.clone();
                if carry_dv {
                    if let Some(ref orig_dv) = before_dv {
                        sh.dv = orig_dv.clone();
                    }
                    clipboard::CopiedValidations::remove_from_source(
                        sh,
                        (r1, c1, r2, c2),
                        None,
                        None,
                    );
                    sheetcore::undo::MoveReferences::rewrite_sheet_dv(sh, &ext_move);
                    moved_dv.paste_cut_plan(sh, &transfer_plan, |f| movement.moved_formula(f));
                }
                if carry_cf {
                    if let Some(ref orig_cf) = before_cf {
                        sh.cf = orig_cf.clone();
                    }
                    clipboard::CopiedRules::remove_from_source(
                        sh,
                        (r1, c1, r2, c2),
                        None,
                        None,
                    );
                    let cleared = transfer_plan.target_rects();
                    for rect in &cleared {
                        clipboard::CopiedRules::remove_from_source(sh, *rect, None, None);
                    }
                    if follow_protected || sh.protection.as_ref().is_none_or(|p| !p.sheet) {
                        sheetcore::undo::MoveReferences::rewrite_sheet_cf(sh, &ext_move);
                    }
                    if moved_cf.paste_cut_plan(
                        &mut sh.cf,
                        &own_name,
                        &transfer_plan,
                        |f| movement.moved_formula(f),
                    ) {
                        sh.cf_dirty = true;
                        sh.bump_display_style_revision();
                    }
                }
            }
            if let Some(old_dv) = before_dv {
                let changed = old_dv != ctx.wb.sheet(si).dv;
                refs.record_pasted_dv(ctx.wb.sheet(si), old_dv);
                invalidate_render |= changed;
            }
            if let Some(old_cf) = before_cf {
                let changed = old_cf != ctx.wb.sheet(si).cf;
                refs.record_pasted_cf(ctx.wb.sheet(si), old_cf);
                invalidate_render |= changed;
            }
        }
        (
            txn,
            move_note_edit,
            move_merge_edit,
            refs,
            names_changed,
            invalidate_render,
            movement.to_external_ref_change(),
        )
    };
    if let Some(original) = room_original {
        let move_range =
            sheetcore::cell_shift_patch::PortableMoveRange::from_external_ref_change(ext_move_change);
        let submitted = host.submit_room_drag(original, keys, move_range);
        if submitted {
            let ctx = host.ctx_mut();
            *ctx.sel = (nr1, nc1);
            *ctx.sel_end = (nr2, nc2);
        }
        return submitted;
    }
    if !record_history {
        return true;
    }
    let label = "移动单元格";
    let (deltas, touched) = {
        let ctx = host.ctx_mut();
        let mut deltas = sheetcore::undo::finish(txn, ctx.wb.sheet(si));
        for (sheet, captured) in cross_before {
            deltas.extend(sheetcore::undo::finish(captured, ctx.wb.sheet(sheet)));
        }
        let touched = delta_cell_keys(&deltas);
        (deltas, touched)
    };
    let recalc = if names_changed {
        sheetcore::tx::RecalcScope::Full
    } else if touched.is_empty() {
        sheetcore::tx::RecalcScope::None
    } else {
        sheetcore::tx::RecalcScope::Cells(touched)
    };
    let note_opt = (!move_note_edit.is_empty()).then_some(move_note_edit);
    let mut action = make_fill_action(label, deltas, (si, nr1, nc1));
    action.merges = move_merge_edit;
    let invalidate_for_move = invalidate_render || action.merges.is_some();
    let committed = host.commit_fill_move_references_tx(
        action,
        note_opt,
        refs,
        true,
        recalc,
        invalidate_for_move,
        &[],
        false,
    );
    if let Some(entry_id) = committed {
        host.propagate_external_ref_changes(&[ext_move_change], Some(entry_id));
    }
    {
        let ctx = host.ctx_mut();
        *ctx.sel = (nr1, nc1);
        *ctx.sel_end = (nr2, nc2);
        if committed.is_some() {
            *ctx.status = format!("已移动到 {}", cell_name(nr1, nc1));
        }
    }
    true
}

/// Preview and commit project onto the same axis. A diagonal tie is vertical.
pub(crate) fn shift_insert_delta(dr: i64, dc: i64) -> (i64, i64) {
    if dr.unsigned_abs() >= dc.unsigned_abs() {
        (dr, 0)
    } else {
        (0, dc)
    }
}

/// Shift+拖动：把选区「插」到目标位置（整行下移 / 整列右移），Excel 的 shift 拖放。
pub(crate) fn shift_insert_by(host: &mut impl FillOpHost, dr: i64, dc: i64) {
    let raw_sel = host.sel_rect();
    let (r1, c1, r2, c2) = {
        let ctx = host.ctx_mut();
        expand_single_merge_anchor_rect(ctx.wb.sheet(ctx.sheet_idx), raw_sel)
    };
    let offset = |start: u32, delta: i64| {
        i64::from(start)
            .saturating_add(delta)
            .clamp(0, i64::from(u32::MAX)) as u32
    };
    let (dr, dc) = shift_insert_delta(dr, dc);
    let (nr1, nc1) = (offset(r1, dr), offset(c1, dc));
    let vertical = dc == 0;
    let (height, width) = (r2 - r1 + 1, c2 - c1 + 1);
    let too_large = u64::from(height) * u64::from(width) > 200_000;
    let (dst_r1, dst_c1) = if vertical { (nr1, c1) } else { (r1, nc1) };
    let splits_source = if vertical {
        (r1..=r2).contains(&nr1)
    } else {
        (c1..=c2).contains(&nc1)
    };
    let post_r = r1 + if vertical && nr1 <= r1 { height } else { 0 };
    let post_c = c1 + if !vertical && nc1 <= c1 { width } else { 0 };
    let fits = |r, c| {
        r < sheetcore::sync::MAX_ROWS.saturating_sub(height - 1)
            && c < sheetcore::sync::MAX_COLS.saturating_sub(width - 1)
    };
    let target_fits = fits(dst_r1, dst_c1);
    let source_fits = fits(post_r, post_c);
    if host.in_room() {
        *host.ctx_mut().status =
            "当前协作会话不能原子提交插入并移动，请使用整行/整列拖动或普通剪切".into();
        if too_large || splits_source || !target_fits || !source_fits {
            return;
        }
        // The move writes its source and the insertion shifts the whole sheet
        // below/right of the boundary, including leased but empty cells.
        let last_row = sheetcore::sync::MAX_ROWS - 1;
        let last_col = sheetcore::sync::MAX_COLS - 1;
        let shifted = if vertical {
            (nr1, 0, last_row, last_col)
        } else {
            (0, nc1, last_row, last_col)
        };
        let sheet = host.ctx_mut().sheet_idx;
        if let Some(msg) =
            host.shift_insert_collab_lock_conflict(sheet, &[(r1, c1, r2, c2), shifted])
        {
            *host.ctx_mut().status = msg;
        }
        return;
    }
    if host.edit_blocked() {
        return;
    }
    if too_large {
        *host.ctx_mut().status = "移动选区过大（超过 20 万格），操作已取消".into();
        return;
    }
    if (nr1, nc1) == (r1, c1) {
        return;
    }
    // 目标落在源块里就没意义
    if nr1 >= r1 && nr1 <= r2 && nc1 >= c1 && nc1 <= c2 {
        return;
    }
    if !target_fits {
        *host.ctx_mut().status = "移动目标超出工作表边界".into();
        return;
    }
    // Inserting inside the selected rows/columns would split the source rectangle.
    if splits_source {
        return;
    }
    if !source_fits {
        *host.ctx_mut().status = "插入后源选区超出工作表边界".into();
        return;
    }
    let last_row = sheetcore::sync::MAX_ROWS - 1;
    let last_col = sheetcore::sync::MAX_COLS - 1;
    let shifted_rect = if vertical {
        (nr1, 0, last_row, last_col)
    } else {
        (0, nc1, last_row, last_col)
    };
    let (idx, src_has_style, hidden_conflict, merge_err) = {
        let ctx = host.ctx_mut();
        let idx = ctx.sheet_idx;
        let sh = ctx.wb.sheet(idx);
        let dst_r2 = dst_r1 + height - 1;
        let hidden_conflict = sh.hidden_rows.intersects_range(r1, r2)
            || sh.hidden_rows.intersects_range(dst_r1, dst_r2);
        let merge_err: Option<&'static str> = if sh.merges.is_empty() {
            None
        } else if sh
            .merges
            .overlapping_rect(r1, c1, r2, c2)
            .into_iter()
            .any(|m| !(m.0 >= r1 && m.2 <= r2 && m.1 >= c1 && m.3 <= c2))
        {
            Some("不能部分移动或复制合并单元格，请选中完整合并区域")
        } else if vertical
            && sh
                .merges
                .overlapping_rect(nr1, c1, nr1, c2)
                .into_iter()
                .any(|m| m.0 < nr1 && m.2 >= nr1)
        {
            Some("目标位置会切分已有合并单元格，无法插入移动（请调整目标位置或先取消合并）")
        } else if !vertical
            && sh
                .merges
                .overlapping_rect(r1, nc1, r2, nc1)
                .into_iter()
                .any(|m| m.1 < nc1 && m.3 >= nc1)
        {
            Some("目标位置会切分已有合并单元格，无法插入移动（请调整目标位置或先取消合并）")
        } else {
            None
        };
        let src_has_style = (r1..=r2).any(|r| (c1..=c2).any(|c| sh.style_of(r, c) != 0))
            || sh.merges.any_overlapping_rect(r1, c1, r2, c2);
        (idx, src_has_style, hidden_conflict, merge_err)
    };
    if hidden_conflict {
        *host.ctx_mut().status =
            "不能在包含筛选隐藏行的区域执行插入移动，请先清除筛选或仅选择连续可见行".into();
        return;
    }
    if let Some(msg) = merge_err {
        *host.ctx_mut().status = msg.into();
        return;
    }
    let insert_op_denied = {
        let ctx = host.ctx_mut();
        let need_op = if vertical {
            sheetcore::protection::ProtOp::InsertRows
        } else {
            sheetcore::protection::ProtOp::InsertColumns
        };
        ctx.wb
            .sheet(idx)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet && !p.can(need_op))
    };
    if insert_op_denied {
        *host.ctx_mut().status = if vertical {
            "工作表受保护：没有「插入行」权限，不能插入并移动".into()
        } else {
            "工作表受保护：没有「插入列」权限，不能插入并移动".into()
        };
        return;
    }
    let req = AccessRequirements::for_sheet(idx)
        .with_content_rect(shifted_rect)
        .with_source_clear(idx, Vec::new(), vec![(r1, c1, r2, c2)], src_has_style);
    if !host.preflight_access(&req, "插入并移动") {
        return;
    }
    let op = if vertical {
        sheetcore::structural::Structural::InsertRows {
            at: nr1,
            n: height,
        }
    } else {
        sheetcore::structural::Structural::InsertCols {
            at: nc1,
            n: width,
        }
    };
    if host.rect_overlaps_any_pivot(idx, (r1, c1, r2, c2))
        || host.structural_partially_slices_pivot(idx, &op)
    {
        *host.ctx_mut().status = "不能更改数据透视表的该部分（请整体移动或删除透视表）".into();
        return;
    }
    {
        let ctx = host.ctx_mut();
        if let Err(err) = sheetcore::tx::WorkbookTx::preflight(
            ctx.wb,
            &sheetcore::tx::TxIntent::from_structural(idx, &op),
        ) {
            *ctx.status = err.message().into();
            return;
        }
    }
    let (original, mut before, old_selection) = {
        let ctx = host.ctx_mut();
        let original = ctx.wb.clone();
        let before = sheetcore::undo::snapshot_structure(&original, idx, &op);
        sheetcore::structural::apply_structural_wb(ctx.wb, idx, &op);
        let old_selection = (*ctx.sel, *ctx.sel_end);
        *ctx.sel = (post_r, post_c);
        *ctx.sel_end = (post_r + height - 1, post_c + width - 1);
        (original, before, old_selection)
    };
    if !move_selection_with_history(
        host,
        i64::from(dst_r1) - i64::from(post_r),
        i64::from(dst_c1) - i64::from(post_c),
        false,
    ) {
        let ctx = host.ctx_mut();
        *ctx.wb = original;
        (*ctx.sel, *ctx.sel_end) = old_selection;
        return;
    }
    // Source references before the insertion boundary can still change in the move.
    let (after, target_sheet_name) = {
        let ctx = host.ctx_mut();
        before.include_foreign_move_changes(&original, ctx.wb);
        (before.capture_after(ctx.wb), ctx.wb.sheet(idx).name.clone())
    };
    let label = if vertical { "插入行并移动" } else { "插入列并移动" };
    let (focus_row, focus_col) = old_selection.0;
    host.commit_structure_tx(
        label,
        (idx, focus_row, focus_col),
        before,
        after,
        sheetcore::tx::TxEffects {
            recalc: sheetcore::tx::RecalcScope::Full,
            invalidate_deps: true,
            invalidate_render_caches: true,
            coord_changed: true,
            structural: true,
            touched_sheets: vec![idx],
            external_ref_changes: vec![
                sheetcore::xlinks::ExternalRefChange::from_structural(
                    target_sheet_name.clone(),
                    idx,
                    &op,
                ),
                sheetcore::xlinks::ExternalRefChange::MoveRange {
                    src_sheet: target_sheet_name.clone(),
                    src_rect: (post_r, post_c, post_r + height - 1, post_c + width - 1),
                    dst_sheet: target_sheet_name,
                    dr: i64::from(dst_r1) - i64::from(post_r),
                    dc: i64::from(dst_c1) - i64::from(post_c),
                    rows: None,
                    dest_rows: None,
                },
            ],
            ..Default::default()
        },
    );
    let (dst_r2, dst_c2) = (dst_r1 + height - 1, dst_c1 + width - 1);
    let ctx = host.ctx_mut();
    *ctx.sel = (dst_r1, dst_c1);
    *ctx.sel_end = (dst_r2, dst_c2);
    *ctx.status = format!(
        "已插入到 {}（{}）",
        cell_name(dst_r1, dst_c1),
        if vertical { "整行下移" } else { "整列右移" }
    );
}

/// Ctrl+拖动选区边框：复制到新位置（源保留）。
pub(crate) fn copy_selection_by(host: &mut impl FillOpHost, dr: i64, dc: i64) {
    if host.edit_blocked() {
        return;
    }
    let raw_sel = host.sel_rect();
    let (si, (r1, c1, r2, c2)) = {
        let ctx = host.ctx_mut();
        let si = ctx.sheet_idx;
        (si, expand_single_merge_anchor_rect(ctx.wb.sheet(si), raw_sel))
    };
    if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 > 200_000 {
        *host.ctx_mut().status = "移动选区过大（超过 20 万格），操作已取消".into();
        return;
    }
    let nr1 = (r1 as i64 + dr).max(0) as u32;
    let nc1 = (c1 as i64 + dc).max(0) as u32;
    let Some(nr2) = nr1
        .checked_add(r2 - r1)
        .filter(|&v| v < sheetcore::sync::MAX_ROWS)
    else {
        *host.ctx_mut().status = "复制目标超出工作表边界".into();
        return;
    };
    let Some(nc2) = nc1
        .checked_add(c2 - c1)
        .filter(|&v| v < sheetcore::sync::MAX_COLS)
    else {
        *host.ctx_mut().status = "复制目标超出工作表边界".into();
        return;
    };
    if (nr1, nc1) == (r1, c1) {
        return;
    }
    let area = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
    if area > 200_000 {
        *host.ctx_mut().status = "复制范围过大（单次最多支持 20 万个单元格）".into();
        return;
    }
    if host.rect_overlaps_any_pivot(si, (nr1, nc1, nr2, nc2)) {
        *host.ctx_mut().status = "不能复制到数据透视表区域内".into();
        return;
    }
    if !host.thread_rects_allowed(si, &[(r1, c1, r2, c2), (nr1, nc1, nr2, nc2)]) {
        return;
    }
    if {
        let sh = host.ctx_mut().wb.sheet(si);
        sh.hidden_rows.intersects_range(r1, r2) || sh.hidden_rows.intersects_range(nr1, nr2)
    } {
        *host.ctx_mut().status =
            "不能在包含筛选隐藏行的区域执行拖拽复制，请先清除筛选或使用 Ctrl+C / Ctrl+V 复制可见单元格"
                .into();
        return;
    }
    let merge_plan = {
        let sh = host.ctx_mut().wb.sheet(si);
        match plan_drag_merges(sh, (r1, c1, r2, c2), (nr1, nc1, nr2, nc2), false) {
            Ok(plan) => plan,
            Err(msg) => {
                *host.ctx_mut().status = msg.into();
                return;
            }
        }
    };
    let merges_change = !merge_plan.src_merges.is_empty() || !merge_plan.dst_merges.is_empty();
    if hidden_formula_copy_blocked(host, (r1, c1, r2, c2), (nr1, nc1, nr2, nc2)) {
        return;
    }
    let policy = CellTransferPolicy::for_op(TransferOpKind::DragCopy);
    let (drag_palette, dst_styles) = drag_styles(host.ctx_mut().wb, si, (r1, c1, r2, c2));
    let (styles_change, runs_change, links_change) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let mut styles = false;
        let mut runs = false;
        let mut links = false;
        for dr0 in 0..=(r2 - r1) {
            for dc0 in 0..=(c2 - c1) {
                let src = (r1 + dr0, c1 + dc0);
                let dst = (nr1 + dr0, nc1 + dc0);
                styles |= policy.writes_styles() && !styles
                    && dst_styles[dr0 as usize * (c2 - c1 + 1) as usize + dc0 as usize] != sh.style_of(dst.0, dst.1);
                runs |= !runs && !sh.rich.is_empty() && sh.rich.get(&src) != sh.rich.get(&dst);
                links |= !links && !sh.hyperlinks.is_empty()
                    && sh.hyperlinks.get(&src) != sh.hyperlinks.get(&dst);
            }
        }
        (styles, runs, links)
    };
    let Some(transfer_plan) =
        CellTransferPlan::for_rect_transfer(policy, si, (r1, c1, r2, c2), (nr1, nc1))
    else {
        *host.ctx_mut().status = "复制目标超出工作表边界".into();
        return;
    };
    let native = match transfer_plan.same_sheet_native_drag(host.ctx_mut().wb) {
        Ok(p) => p,
        Err(message) => {
            *host.ctx_mut().status = message.into();
            return;
        }
    };
    let mut req = AccessRequirements::for_sheet(si).with_content_rect((nr1, nc1, nr2, nc2));
    if styles_change || runs_change || merges_change {
        req = req.with_format_rect((nr1, nc1, nr2, nc2));
    }
    if native.assigns_picture() { req = req.with_edit_objects(); }
    if !host.preflight_access(&req, "复制单元格") {
        return;
    }
    let (copied_dv, carry_dv, copied_cf, carry_cf) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let copied_dv = clipboard::CopiedValidations::capture(sh, (r1, c1, r2, c2), None, None);
        let carry_dv =
            policy.writes_data_validation() && copied_dv.touches_plan(sh, &transfer_plan);
        let copied_cf = clipboard::CopiedRules::capture(sh, (r1, c1, r2, c2), None, None);
        let can_format_cf = sh
            .protection
            .as_ref()
            .is_none_or(|p| p.can(sheetcore::protection::ProtOp::FormatCells));
        let carry_cf = policy.writes_conditional_format()
            && can_format_cf
            && copied_cf.touches_plan(&sh.cf, &transfer_plan);
        (copied_dv, carry_dv, copied_cf, carry_cf)
    };
    if !host.can_paste_validations(carry_dv) {
        return;
    }
    let room_original = host
        .room_paste_original(native.changed() || carry_dv || carry_cf || runs_change || links_change || merges_change);
    let before_metadata = (room_original.is_none() && (native.changed() || runs_change || links_change))
        .then(|| host.ctx_mut().wb.sheet(si).clone());
    let dst_keys = sheetcore::undo::rect_keys(nr1, nc1, nr2, nc2);
    let (before_dv, before_cf, before_merges, txn, annotations, rich_or_links_changed) = {
        let ctx = host.ctx_mut();
        ctx.wb.styles = drag_palette;
        let before_dv = (carry_dv && room_original.is_none()).then(|| ctx.wb.sheet(si).dv.clone());
        let before_cf = (carry_cf && room_original.is_none()).then(|| ctx.wb.sheet(si).cf.clone());
        let before_merges =
            (merges_change && room_original.is_none()).then(|| ctx.wb.sheet(si).merges.to_vec());
        let txn = capture_sheet_txn(ctx.wb, si, &dst_keys);
        // 先把源区域的快照取出来（不改源；空单元格的样式一并保留）
        let w = (c2 - c1 + 1) as usize;
        let mut cells: Vec<(u32, u32, Option<Cell>, bool)> = Vec::new();
        let (mut annotations, rich, links) = {
            let sh = ctx.wb.sheet(si);
            for r in r1..=r2 {
                for c in c1..=c2 {
                    let state = sh.input_state(r, c);
                    let cell = state.input.map(|c| c.into_owned());
                    let declared_dynamic =
                        policy.carries_dynamic_declaration() && state.declared_dynamic;
                    if cell.is_some() || declared_dynamic {
                        cells.push((r - r1, c - c1, cell, declared_dynamic));
                    }
                }
            }
            let annotations =
                TransferredAnnotations::capture(sh, (r1, c1, r2, c2), (nr1, nc1, nr2, nc2), false);
            let rich: Vec<_> = sh
                .rich
                .iter()
                .filter(|((r, c), _)| *r >= r1 && *r <= r2 && *c >= c1 && *c <= c2)
                .map(|((r, c), v)| ((r - r1, c - c1), v.clone()))
                .collect();
            let links: Vec<_> = sh
                .hyperlinks
                .iter()
                .filter(|((r, c), _)| *r >= r1 && *r <= r2 && *c >= c1 && *c <= c2)
                .map(|((r, c), v)| ((r - r1, c - c1), v.clone()))
                .collect();
            (annotations, rich, links)
        };
        let mut rich_or_links_changed = false;
        let protected = ctx.wb.sheet(si).protection.as_ref().is_some_and(|p| p.sheet);
        let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
        let mut styles =
            std::mem::replace(&mut ctx.wb.styles, sheetcore::style::StyleTable::new());
        {
            let sh = ctx.wb.sheet_mut(si);
            // 目标区域先清空（Excel 复制粘贴也是覆盖）
            for dr0 in 0..=(r2 - r1) {
                for dc0 in 0..=(c2 - c1) {
                    let (r, c) = (nr1 + dr0, nc1 + dc0);
                    if sh.authored_input(r, c).is_some() {
                        sh.remove(r, c);
                    }
                    if policy.writes_styles() {
                        let target_sid = dst_styles[(dr0 as usize) * w + (dc0 as usize)];
                        let target_sid = if protected {
                            styles.protected_format_id(
                                sh.style_of(r, c),
                                target_sid,
                                &mut prot_cache,
                            )
                        } else {
                            target_sid
                        };
                        if sh.style_of(r, c) != target_sid {
                            sh.set_style(r, c, target_sid);
                        }
                    }
                    if sh.rich.remove(&(r, c)).is_some() {
                        sh.rich_dirty = true;
                        rich_or_links_changed = true;
                    }
                    if sh.hyperlinks.remove(&(r, c)).is_some() {
                        sh.hyperlinks_dirty = true;
                        rich_or_links_changed = true;
                    }
                }
            }
            if policy.writes_comments() {
                annotations.apply_to_sheet(sh, (nr1, nc1));
            }
            for ((r, c), v) in rich {
                sh.rich.insert((nr1 + r, nc1 + c), v);
                sh.rich_dirty = true;
                rich_or_links_changed = true;
            }
            if policy.writes_hyperlinks() {
                for ((r, c), v) in links {
                    sh.hyperlinks.insert((nr1 + r, nc1 + c), v);
                    sh.hyperlinks_dirty = true;
                    rich_or_links_changed = true;
                }
            }
            let copy_sheet_name = sh.name.clone();
            let eff_dr = nr1 as i64 - r1 as i64;
            let eff_dc = nc1 as i64 - c1 as i64;
            for (dr0, dc0, cell_opt, declared_dynamic) in cells {
                let (r, c) = (nr1 + dr0, nc1 + dc0);
                if let Some(cell) = cell_opt {
                    // 相对引用按实际带符号位移平移（支持向任意方向 Ctrl+拖拽复制）
                    let copied_cell = policy
                        .transform_cell(&cell, |f| {
                            sheetcore::refs::translate(f, eff_dr, eff_dc, &copy_sheet_name)
                        })
                        .unwrap_or(cell);
                    if policy.carries_dynamic_declaration() {
                        sh.set_with_dynamic_declaration(r, c, copied_cell, declared_dynamic);
                    } else {
                        sh.set(r, c, copied_cell);
                    }
                }
            }
            native.install(sh);
            rich_or_links_changed |= native.changed();
            if carry_dv {
                copied_dv.paste_plan(sh, &transfer_plan);
            }
            if carry_cf {
                copied_cf.paste_plan(sh, &transfer_plan);
            }
            if merges_change {
                sh.transfer_drag_merges(
                    &merge_plan.src_merges,
                    &merge_plan.dst_merges,
                    eff_dr,
                    eff_dc,
                    false,
                );
            }
        }
        ctx.wb.styles = styles;
        (
            before_dv,
            before_cf,
            before_merges,
            txn,
            annotations,
            rich_or_links_changed,
        )
    };
    if let Some(original) = room_original {
        if host.submit_room_paste(original, false, false) {
            let ctx = host.ctx_mut();
            *ctx.sel = (nr1, nc1);
            *ctx.sel_end = (nr2, nc2);
        }
        return;
    }
    let (deltas, copy_note_edit, copy_merge_edit, changed_old_dv, changed_old_cf, style_sids) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let deltas = sheetcore::undo::finish(txn, sh);
        let copy_note_edit = if let Some(before) = &before_metadata {
            sheetcore::undo::NoteUndoEdit::between_sheet(si, before, sh).unwrap_or_default()
        } else {
            annotations.finish_undo_edit(sh, si, Vec::new())
        };
        let copy_merge_edit =
            before_merges.and_then(|b| sheetcore::undo::MergeEdit::between(si, &b, &sh.merges));
        let changed_old_dv = before_dv.filter(|old| *old != sh.dv);
        let changed_old_cf = before_cf.filter(|old| *old != sh.cf);
        let style_sids: Vec<(u32, u32, u16)> = deltas
            .iter()
            .filter(|d| d.before_style != d.after_style)
            .map(|d| (d.row, d.col, d.after_style))
            .collect();
        (
            deltas,
            copy_note_edit,
            copy_merge_edit,
            changed_old_dv,
            changed_old_cf,
            style_sids,
        )
    };
    if deltas.is_empty()
        && copy_note_edit.is_empty()
        && copy_merge_edit.is_none()
        && changed_old_dv.is_none()
        && changed_old_cf.is_none()
    {
        let ctx = host.ctx_mut();
        *ctx.sel = (nr1, nc1);
        *ctx.sel_end = (nr2, nc2);
        return;
    }
    let cell_keys = delta_cell_keys(&deltas);
    let recalc = if cell_keys.is_empty() {
        sheetcore::tx::RecalcScope::None
    } else {
        sheetcore::tx::RecalcScope::Cells(cell_keys.clone())
    };
    let note_opt = (!copy_note_edit.is_empty()).then_some(copy_note_edit);
    let mut action = make_fill_action("复制单元格", deltas, (si, nr1, nc1));
    action.merges = copy_merge_edit;
    let delegated_sync_ok = host.has_net()
        && changed_old_dv.is_none()
        && changed_old_cf.is_none()
        && action.merges.is_none()
        && !rich_or_links_changed
        && note_opt
            .as_ref()
            .is_none_or(|rn| rn.rich.iter().all(|(_, _, _, a)| a.is_none()));
    let _delegated_scope =
        delegated_sync_ok.then(crate::collab_session::scoped_delegated_post_commit_sync);
    let invalidate_for_copy = rich_or_links_changed || action.merges.is_some();
    let committed = if changed_old_dv.is_some() || changed_old_cf.is_some() {
        let mut refs = sheetcore::undo::MoveReferences::default();
        {
            let ctx = host.ctx_mut();
            if let Some(old_dv) = changed_old_dv {
                refs.record_pasted_dv(ctx.wb.sheet(si), old_dv);
            }
            if let Some(old_cf) = changed_old_cf {
                refs.record_pasted_cf(ctx.wb.sheet(si), old_cf);
            }
        }
        host.commit_fill_move_references_tx(
            action,
            note_opt,
            refs,
            true,
            recalc,
            true,
            &cell_keys,
            true,
        )
    } else {
        host.commit_fill_notes_tx(
            action,
            note_opt,
            true,
            recalc,
            invalidate_for_copy,
            &cell_keys,
            true,
        )
    };
    if committed.is_some() {
        if !style_sids.is_empty() && host.has_net() {
            let style_wire: Vec<_> = {
                let ctx = host.ctx_mut();
                style_sids
                    .into_iter()
                    .map(|(r, c, sid)| (r, c, ctx.wb.styles.get(sid).clone()))
                    .collect()
            };
            host.broadcast_style_if_connected(si, style_wire);
        }
        let ctx = host.ctx_mut();
        *ctx.sel = (nr1, nc1);
        *ctx.sel_end = (nr2, nc2);
        *ctx.status = format!("已复制到 {}", cell_name(nr1, nc1));
    }
}

// ============================================================================
// 4. Standalone Narrow-Interface Unit Tests (Zero App Shell Coupling)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::Value;

    #[test]
    fn transferring_equal_summaries_replays_both_comment_kinds() {
        use sheetcore::{CellRef, Sheet, notes::{Note, ThreadedComment, ThreadEntry}};
        let _env = crate::test_env::TestEnv::new("fill-summary-replay");
        let discussion = ThreadedComment {
            r: 1, c: 0, resolved: false,
            entries: vec![ThreadEntry {
                id: "{00000000-0000-4000-8000-000000000007}".into(),
                author: "Dan".into(), timestamp: "2026-11-26T08:00:00Z".into(), text: "same".into(),
            }],
        };
        let a1 = CellRef::new(0, 0);
        let a2 = CellRef::new(1, 0);
        let summary = discussion.summary_note();
        let legacy = Note { r: 0, ..summary.clone() };
        let mut original = Sheet::new("Transfer");
        original.notes.insert(a1, legacy.clone());
        original.notes.insert(a2, summary.clone());
        original.threads.insert(a2, discussion.clone());
        for from in [0, 1] {
            let mut sh = original.clone();
            let to = 1 - from;
            let mut run = TransferredAnnotations::capture(
                &sh, (from, 0, from, 0), (to, 0, to, 0), false,
            );
            run.apply_to_sheet(&mut sh, (to, 0));
            let edit = run.finish_undo_edit(&sh, 0, Vec::new());
            for redo in [false, true, false] {
                let sent = edit.apply(std::slice::from_mut(&mut sh), redo);
                assert_eq!(sent.len(), 1, "from={from} redo={redo}");
                assert_eq!(sh.notes.get(&a1), Some(&legacy));
                assert_eq!(sh.notes.get(&a2), Some(&summary));
                assert_eq!(sh.threads.contains_key(&a1), redo && from == 1);
                assert_eq!(sh.threads.contains_key(&a2), !redo || from == 1);
            }
        }
    }

    struct MockFillHost {
        wb: Workbook,
        undo: sheetcore::undo::UndoStack,
        sheet_idx: usize,
        sel: (u32, u32),
        sel_end: (u32, u32),
        doc_gen: u64,
        status: String,
        extra_sel: Vec<(u32, u32, u32, u32)>,
        selected_sheets: BTreeSet<usize>,
        last_fill: Option<LastFillState>,
        last_repeat: Option<RepeatAction>,
        in_room: bool,
        has_net: bool,
        deny_preflight: bool,
        collab_conflict: Option<String>,
        structure_commits: usize,
        cow_commits: usize,
        smart_fill_calls: Vec<(u32, bool, fill_seq::FillMode, bool)>,
        broadcast_cells_log: Vec<Vec<(usize, u32, u32)>>,
        broadcast_styles_log: Vec<(usize, Vec<(u32, u32, sheetcore::style::CellStyle)>)>,
        axis_styles_log: Vec<(usize, sheetcore::sync::AxisStylePatch)>,
    }

    impl MockFillHost {
        fn new() -> Self {
            Self {
                wb: Workbook::new_blank(),
                undo: sheetcore::undo::UndoStack::default(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                doc_gen: 1,
                status: String::new(),
                extra_sel: Vec::new(),
                selected_sheets: BTreeSet::new(),
                last_fill: None,
                last_repeat: None,
                in_room: false,
                has_net: false,
                deny_preflight: false,
                collab_conflict: None,
                structure_commits: 0,
                cow_commits: 0,
                smart_fill_calls: Vec::new(),
                broadcast_cells_log: Vec::new(),
                broadcast_styles_log: Vec::new(),
                axis_styles_log: Vec::new(),
            }
        }

        fn set_val(&mut self, r: u32, c: u32, v: Value) {
            self.wb.sheet_mut(self.sheet_idx).set(
                r,
                c,
                Cell {
                    value: v,
                    formula: None,
                },
            );
        }

        fn set_formula(&mut self, r: u32, c: u32, f: &str) {
            self.wb.sheet_mut(self.sheet_idx).set(
                r,
                c,
                Cell {
                    value: Value::Empty,
                    formula: Some(f.into()),
                },
            );
        }
    }

    impl FillOpHost for MockFillHost {
        fn ctx_mut(&mut self) -> FillOpCtx<'_> {
            FillOpCtx {
                wb: &mut self.wb,
                sheet_idx: self.sheet_idx,
                sel: &mut self.sel,
                sel_end: &mut self.sel_end,
                status: &mut self.status,
                extra_sel: &self.extra_sel,
                selected_sheets: &self.selected_sheets,
                last_fill: &mut self.last_fill,
                manual_calc: false,
                has_deps: false,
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

        fn has_net(&self) -> bool {
            self.has_net
        }

        fn in_room(&self) -> bool {
            self.in_room
        }

        fn collab_blocks_validation_sync(&self) -> bool {
            false
        }

        fn edit_blocked(&mut self) -> bool {
            false
        }

        fn finish_edit_for_selection_command(&mut self) -> bool { true }

        fn rect_overlaps_any_pivot(&self, _sheet_idx: usize, _rect: (u32, u32, u32, u32)) -> bool {
            false
        }

        fn structural_partially_slices_pivot(
            &self,
            _sheet_idx: usize,
            _op: &sheetcore::structural::Structural,
        ) -> bool {
            false
        }

        fn delete_pivot_by_id(&mut self, _pivot_id: u64) {}

        fn thread_rects_allowed(&mut self, _sheet: usize, _rects: &[(u32, u32, u32, u32)]) -> bool {
            true
        }

        fn preflight_access(&mut self, _req: &AccessRequirements, _label: &str) -> bool {
            !self.deny_preflight
        }

        fn can_paste_validations(&mut self, _carry: bool) -> bool {
            true
        }

        fn shift_insert_collab_lock_conflict(
            &self,
            _sheet: usize,
            _rects: &[(u32, u32, u32, u32)],
        ) -> Option<String> {
            self.collab_conflict.clone()
        }

        fn room_paste_original(&self, _carry: bool) -> Option<Workbook> {
            None
        }

        fn submit_room_paste(
            &mut self,
            _original: Workbook,
            _include_merges: bool,
            _clear_cut: bool,
        ) -> bool {
            false
        }

        fn submit_room_drag(
            &mut self,
            _original: Workbook,
            _keys: Vec<(u32, u32)>,
            _move_range: Option<sheetcore::cell_shift_patch::PortableMoveRange>,
        ) -> bool {
            false
        }

        fn broadcast_style_if_connected(
            &mut self,
            sheet: usize,
            items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
        ) {
            self.broadcast_styles_log.push((sheet, items));
        }

        fn queue_or_broadcast_style(
            &mut self,
            _sheet: usize,
            _items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
        ) {
        }

        fn record_revision_sample(
            &mut self,
            _label: &str,
            _deltas: &[sheetcore::undo::CellDelta],
            _total: usize,
        ) {
        }

        fn commit_fill_move_references_tx(
            &mut self,
            action: sheetcore::undo::Action,
            notes: Option<sheetcore::undo::NoteUndoEdit>,
            refs: sheetcore::undo::MoveReferences,
            _record_revision: bool,
            recalc: sheetcore::tx::RecalcScope,
            _invalidate_render_caches: bool,
            broadcast_cells: &[(usize, u32, u32)],
            _broadcast_notes: bool,
        ) -> Option<u64> {
            let notes = notes.filter(|n| !n.is_empty());
            if action.is_empty() && notes.is_none() && refs.is_empty() {
                return None;
            }
            if !broadcast_cells.is_empty() {
                self.broadcast_cells_log.push(broadcast_cells.to_vec());
            }
            if !refs.is_empty() {
                self.undo.push_with_move_references(action, notes, refs);
            } else if notes.is_some() {
                self.undo.push_with_notes(action, notes);
            } else {
                self.undo.push(action);
            }
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            if !matches!(recalc, sheetcore::tx::RecalcScope::None) {
                sheetcore::formula::recalc_all(&mut self.wb);
            }
            self.undo.top_undo_id()
        }

        fn commit_fill_notes_tx(
            &mut self,
            action: sheetcore::undo::Action,
            notes: Option<sheetcore::undo::NoteUndoEdit>,
            record_revision: bool,
            recalc: sheetcore::tx::RecalcScope,
            invalidate_render_caches: bool,
            broadcast_cells: &[(usize, u32, u32)],
            broadcast_notes: bool,
        ) -> Option<u64> {
            self.commit_fill_move_references_tx(
                action,
                notes,
                sheetcore::undo::MoveReferences::default(),
                record_revision,
                recalc,
                invalidate_render_caches,
                broadcast_cells,
                broadcast_notes,
            )
        }

        fn commit_fill_cow_batch_tx(
            &mut self,
            label: &str,
            sheet_idx: usize,
            before_sheet: &sheetcore::Sheet,
            focus: (usize, u32, u32),
            recalc: sheetcore::tx::RecalcScope,
            _invalidate_render_caches: bool,
        ) -> Option<u64> {
            let before_id = self.undo.top_undo_id();
            self.undo.push_cow_batch(
                label.to_string(),
                sheet_idx,
                before_sheet,
                self.wb.sheet(sheet_idx),
                focus,
            );
            let after_id = self.undo.top_undo_id();
            if after_id == before_id {
                return None;
            }
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.cow_commits += 1;
            if !matches!(recalc, sheetcore::tx::RecalcScope::None) {
                sheetcore::formula::recalc_all(&mut self.wb);
            }
            after_id
        }

        fn commit_structure_tx(
            &mut self,
            label: &str,
            focus: (usize, u32, u32),
            before: sheetcore::undo::StructureSnapshot,
            after: sheetcore::undo::StructureSnapshot,
            effects: sheetcore::tx::TxEffects,
        ) {
            let commit = sheetcore::tx::TxCommit::from_structure(
                label.to_string(),
                focus,
                before,
                after,
                effects,
            );
            self.undo.push_tx(commit);
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.structure_commits += 1;
        }

        fn audit_note_style_rects(
            &mut self,
            _label: &str,
            _sheet_idx: usize,
            _rects: &[(u32, u32, u32, u32)],
            _undo_id: Option<u64>,
        ) {
        }

        fn set_repeat_action(&mut self, act: RepeatAction) {
            self.last_repeat = Some(act);
        }

        fn apply_style_with(&mut self, f: fn(&mut sheetcore::style::CellStyle)) {
            let si = self.sheet_idx;
            let mut sel_rects = self.extra_sel.clone();
            sel_rects.push(self.sel_rect());
            let rects = visible_rects_for_filter(self.wb.sheet(si), &sel_rects);
            if rects.iter().any(|&rc| is_full_col_rect(rc) || is_full_row_rect(rc)) {
                let mut full_sheet = false;
                let mut full_cols = Vec::new();
                let mut full_rows = Vec::new();
                let mut other_rects = Vec::new();
                for &rc in &rects {
                    if is_full_sheet_rect(rc) {
                        full_sheet = true;
                    } else if is_full_col_rect(rc) {
                        full_cols.push((rc.1, rc.3));
                    } else if is_full_row_rect(rc) {
                        full_rows.push((rc.0, rc.2));
                    } else {
                        other_rects.push(rc);
                    }
                }
                if full_sheet {
                    full_cols.clear();
                    full_rows.clear();
                    other_rects.clear();
                }
                let before_sheet = self.wb.sheet(si).clone();
                let applied = self.wb.apply_axis_style_xy_to_sheet(
                    si,
                    full_sheet,
                    &full_cols,
                    &full_rows,
                    &other_rects,
                    false,
                    false,
                    self.has_net,
                    |st, _r, _c| f(st),
                );
                if self.has_net {
                    if !applied.axis_patch.is_empty() {
                        self.axis_styles_log.push((si, applied.axis_patch));
                    }
                    if !applied.sparse_wire.is_empty() {
                        self.broadcast_styles_log.push((si, applied.sparse_wire));
                    }
                }
                let focus = (si, self.sel.0, self.sel.1);
                let _ = self.commit_fill_cow_batch_tx(
                    "设置格式",
                    si,
                    &before_sheet,
                    focus,
                    sheetcore::tx::RecalcScope::None,
                    false,
                );
                return;
            }
            let (r1, c1, r2, c2) = self.sel_rect();
            for r in r1..=r2 {
                for c in c1..=c2 {
                    let old_id = self.wb.sheet(si).style_of(r, c);
                    let mut st = self.wb.styles.get(old_id).clone();
                    f(&mut st);
                    let new_id = self.wb.styles.intern(st);
                    self.wb.sheet_mut(si).set_style(r, c, new_id);
                }
            }
        }

        fn smart_fill_to_mode_checked(
            &mut self,
            target_row: u32,
            vertical: bool,
            mode: fill_seq::FillMode,
            record_last_fill: bool,
        ) -> bool {
            self.smart_fill_calls
                .push((target_row, vertical, mode, record_last_fill));
            true
        }
    }

    #[test]
    fn fill_down_limit_follows_neighbour_and_skips_hidden_rows() {
        let mut host = MockFillHost::new();
        for r in 0..=4 {
            host.set_val(r, 1, Value::Number((r + 1) as f64));
        }
        host.wb.sheet_mut(0).hidden_rows.insert(1);
        assert_eq!(fill_down_limit(host.wb.sheet(0), 0, 0, 0), 4);
        // No neighbour data returns selection bottom row unchanged.
        assert_eq!(fill_down_limit(host.wb.sheet(0), 0, 5, 5), 0);
    }

    #[test]
    fn fill_cmd_and_fill_down_translate_formulas_and_skip_hidden_rows() {
        let mut host = MockFillHost::new();
        host.set_val(0, 0, Value::Number(10.0));
        host.set_val(1, 0, Value::Number(20.0));
        host.set_val(2, 0, Value::Number(30.0));
        host.set_formula(0, 1, "=A1*2");
        host.wb.sheet_mut(0).hidden_rows.insert(1);
        host.sel = (0, 1);
        host.sel_end = (2, 1);

        fill_cmd(&mut host, true);
        assert!(host.wb.sheet(0).get(1, 1).is_none(), "hidden row must stay untouched");
        assert_eq!(
            host.wb
                .sheet(0)
                .get(2, 1)
                .and_then(|c| c.formula.as_deref().map(str::to_owned))
                .as_deref(),
            Some("=A3*2")
        );
        assert_eq!(host.wb.sheet(0).value(2, 1), Value::Number(60.0));
        assert!(matches!(host.last_repeat, Some(RepeatAction::FillDown)));

        // Ribbon fill_down also respects hidden rows and translates formulas.
        host.set_formula(0, 3, "=A1+5");
        host.sel = (0, 3);
        host.sel_end = (2, 3);
        fill_down(&mut host);
        assert!(host.wb.sheet(0).get(1, 3).is_none());
        assert_eq!(
            host.wb
                .sheet(0)
                .get(2, 3)
                .and_then(|c| c.formula.as_deref().map(str::to_owned))
                .as_deref(),
            Some("=A3+5")
        );
        assert_eq!(host.wb.sheet(0).value(2, 3), Value::Number(35.0));

        // Single-column Ctrl+R copies from column to the left with column shift.
        host.sel = (0, 2);
        host.sel_end = (0, 2);
        fill_cmd(&mut host, false);
        assert_eq!(
            host.wb
                .sheet(0)
                .get(0, 2)
                .and_then(|c| c.formula.as_deref().map(str::to_owned))
                .as_deref(),
            Some("=B1*2")
        );
        assert!(matches!(host.last_repeat, Some(RepeatAction::FillRight)));

        // fill_to delegates cleanly to host smart-fill engine.
        assert!(fill_to_checked(&mut host, 5, true));
        assert_eq!(host.smart_fill_calls, vec![(5, true, fill_seq::FillMode::Smart, true)]);
    }

    #[test]
    fn clear_values_formats_all_and_style_presets_work_through_narrow_host() {
        let mut host = MockFillHost::new();
        host.set_val(0, 0, Value::Text("hello".into()));
        host.sel = (0, 0);
        host.sel_end = (0, 0);
        apply_style_preset(&mut host, "heading");
        let styled_id = host.wb.sheet(0).style_of(0, 0);
        assert!(host.wb.styles.get(styled_id).bold);
        assert_eq!(host.wb.styles.get(styled_id).fill, Some([217, 226, 243]));

        // Clear contents preserves formatting.
        clear_values(&mut host);
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(host.wb.sheet(0).style_of(0, 0), styled_id);

        // Restore value + note, then clear formats preserves value and note.
        host.set_val(0, 0, Value::Number(42.0));
        host.wb.sheet_mut(0).notes.insert(
            CellRef::new(0, 0),
            sheetcore::notes::Note {
                r: 0,
                c: 0,
                author: "tester".into(),
                text: "memo".into(),
            },
        );
        clear_formats(&mut host);
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(42.0));
        assert_eq!(host.wb.sheet(0).style_of(0, 0), 0);
        assert!(host.wb.sheet(0).notes.contains_key(&CellRef::new(0, 0)));

        // Clear all removes value, style, and note.
        apply_style_preset(&mut host, "good");
        clear_all(&mut host);
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(host.wb.sheet(0).style_of(0, 0), 0);
        assert!(host.wb.sheet(0).notes.is_empty());
    }

    #[test]
    fn move_copy_and_shift_insert_relocate_and_preserve_references() {
        let mut host = MockFillHost::new();
        host.set_val(0, 0, Value::Number(7.0));
        host.set_formula(0, 3, "=A1+1");
        host.wb.sheet_mut(0).notes.insert(
            CellRef::new(0, 0),
            sheetcore::notes::Note {
                r: 0,
                c: 0,
                author: "a".into(),
                text: "note-a1".into(),
            },
        );
        host.sel = (0, 0);
        host.sel_end = (0, 0);

        // Drag move A1 -> B2 updates external reference D1 (=A1+1 -> =B2+1) and moves note.
        move_selection_by(&mut host, 1, 1);
        assert_eq!(host.sel, (1, 1));
        assert!(host.wb.sheet(0).get(0, 0).is_none());
        assert_eq!(host.wb.sheet(0).value(1, 1), Value::Number(7.0));
        assert_eq!(
            host.wb
                .sheet(0)
                .get(0, 3)
                .and_then(|c| c.formula.as_deref().map(str::to_owned))
                .as_deref(),
            Some("=B2+1")
        );
        assert!(host.wb.sheet(0).notes.contains_key(&CellRef::new(1, 1)));
        assert!(!host.wb.sheet(0).notes.contains_key(&CellRef::new(0, 0)));

        // Ctrl+drag copy B2 -> B4 preserves B2 and copies value + note.
        copy_selection_by(&mut host, 2, 0);
        assert_eq!(host.sel, (3, 1));
        assert_eq!(host.wb.sheet(0).value(1, 1), Value::Number(7.0));
        assert_eq!(host.wb.sheet(0).value(3, 1), Value::Number(7.0));
        assert!(host.wb.sheet(0).notes.contains_key(&CellRef::new(3, 1)));

        // Shift+drag insert B4 -> row 0 commits a structural transaction.
        shift_insert_by(&mut host, -3, 0);
        assert_eq!(host.structure_commits, 1);
        assert_eq!(host.sel, (0, 1));
        assert_eq!(host.wb.sheet(0).value(0, 1), Value::Number(7.0));

        // Collab mode rejects shift_insert_by with lock conflict message if present.
        host.in_room = true;
        host.collab_conflict = Some("Alice 正在编辑 B1，不能插入并移动".into());
        shift_insert_by(&mut host, 2, 0);
        assert_eq!(host.status, "Alice 正在编辑 B1，不能插入并移动");
    }

    #[test]
    fn border_drag_preserves_inherited_and_neighbour_edges_on_move_copy_and_undo() {
        use sheetcore::style::{Border, CellStyle};
        let env = crate::test_env::TestEnv::new("drag-visible-borders");
        let thin = Border { style: 1, color: [20, 40, 60] };
        let thick = Border { style: 3, color: [200, 80, 20] };
        for (copy, width) in [(false, 1), (false, 2), (true, 2)] {
            let mut host = MockFillHost::new();
            let mut inherited = CellStyle::default();
            inherited.border[2] = thin;
            let base = host.wb.styles.intern(inherited);
            host.wb.sheet_mut(0).set_row_style(1, base);
            let mut neighbour = CellStyle::default();
            neighbour.border[3] = thick;
            let outer = host.wb.styles.intern(neighbour);
            host.wb.sheet_mut(0).set_style(0, 1, outer);
            host.sel = (1, 1);
            host.sel_end = (1, width);
            host.deny_preflight = true;
            let palette_len = host.wb.styles.len();
            if copy {
                copy_selection_by(&mut host, 2, 0);
            } else {
                move_selection_by(&mut host, 2, 0);
            }
            assert_eq!(host.wb.styles.len(), palette_len);
            assert_eq!(host.wb.sheet(0).style_of(3, 1), 0);
            assert_eq!(host.undo.depth(), (0, 0));
            host.deny_preflight = false;
            if copy {
                copy_selection_by(&mut host, 2, 0);
            } else {
                move_selection_by(&mut host, 2, 0);
            }
            let sh = host.wb.sheet(0);
            assert_eq!(host.wb.styles.get(sh.style_of(3, 1)).border[2], thick);
            if width == 2 {
                assert_eq!(host.wb.styles.get(sh.style_of(3, 2)).border[2], thin);
            }
            assert_eq!(sh.style_of(0, 1), outer);
            assert_eq!(sh.style_of(1, 1), if copy { base } else { 0 });
            let path = env.path("border-drag.xlsx");
            sheetcore::xlsx::save_atomic(&path, &host.wb).unwrap();
            let reopened = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(reopened.styles.get(reopened.sheet(0).style_of(3, 1)).border[2], thick);
            assert!(host.undo.undo_workbook(&mut host.wb, |_, _, _, _| true).is_some());
            assert_eq!(host.wb.sheet(0).style_of(1, 1), base);
            assert_eq!(host.wb.sheet(0).style_of(3, 1), 0);
        }
    }

    #[test]
    fn dragging_a_picture_cell_moves_its_picture_with_undo_and_redo() {
        let mut host = MockFillHost::new();
        let picture = || Cell { value: Value::Error(sheetcore::formula::ErrKind::Value), formula: None };
        let (from, to) = (CellRef::new(0, 0), CellRef::new(1, 1));
        let sh = host.wb.sheet_mut(0);
        sh.set(0, 0, picture());
        sh.set(1, 1, picture());
        sh.rich_vm.insert(from, 7);
        sh.rich_vm.insert(to, 9);
        let bound = |host: &MockFillHost| {
            let vm = &host.wb.sheet(0).rich_vm;
            (vm.get(&from).copied(), vm.get(&to).copied())
        };
        host.sel = (0, 0);
        host.sel_end = (0, 0);
        move_selection_by(&mut host, 1, 1);
        assert_eq!(bound(&host), (None, Some(7)));
        assert!(host.undo.undo_workbook(&mut host.wb, |_, _, _, _| true).is_some());
        assert_eq!(bound(&host), (Some(7), Some(9)));
        assert!(host.undo.redo_workbook(&mut host.wb, |_, _, _, _| true).is_some());
        assert_eq!(bound(&host), (None, Some(7)));
    }

    #[test]
    fn drag_move_and_drag_copy_transfer_cf_dv_and_dynamic_declarations_with_undo() {
        use sheetcore::{
            cf::{CfBlock, CfKind, CfRule, Dxf},
            dv::{self, DataValidation, DvKind},
        };
        let mut host = MockFillHost::new();
        {
            let sh = host.wb.sheet_mut(0);
            sh.set_with_dynamic_declaration(
                0,
                0,
                Cell {
                    value: Value::Number(1.0),
                    formula: Some("=SEQUENCE(1)".into()),
                },
                true,
            );
            sh.dv.push(DataValidation {
                ranges: vec![(0, 0, 0, 0)],
                kind: DvKind::Whole,
                f1: "1".into(),
                f2: "9".into(),
                ..Default::default()
            });
            sh.cf.dxfs.push(Dxf {
                fill: Some([255, 220, 180]),
                ..Default::default()
            });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 0, 0)],
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr {
                        formula: "=A1>0".into(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            });
        }
        host.sel = (0, 0);
        host.sel_end = (0, 0);

        // 1) DragCopy A1 -> C1 preserves A1 and copies CF, DV, and dynamic array declaration.
        copy_selection_by(&mut host, 0, 2);
        assert!(host.wb.sheet(0).is_declared_dynamic_formula(0, 0));
        assert!(host.wb.sheet(0).is_declared_dynamic_formula(0, 2));
        assert_eq!(dv::find(&host.wb.sheet(0).dv, 0, 2).map(|d| d.f2.as_str()), Some("9"));
        assert!(
            host.wb
                .sheet(0)
                .cf
                .blocks
                .iter()
                .flat_map(|b| &b.ranges)
                .any(|&r| r == (0, 2, 0, 2))
        );

        // Undo DragCopy removes C1 CF, DV, and dynamic declaration while keeping A1 intact.
        assert!(host.undo.undo_workbook(&mut host.wb, |_, _, _, _| true).is_some());
        assert!(!host.wb.sheet(0).is_declared_dynamic_formula(0, 2));
        assert!(dv::find(&host.wb.sheet(0).dv, 0, 2).is_none());
        assert!(
            !host
                .wb
                .sheet(0)
                .cf
                .blocks
                .iter()
                .flat_map(|b| &b.ranges)
                .any(|&r| r == (0, 2, 0, 2))
        );

        // 2) CutMove (border drag) A1 -> B2 moves CF, DV, and dynamic declaration, then undo restores A1.
        host.sel = (0, 0);
        host.sel_end = (0, 0);
        move_selection_by(&mut host, 1, 1);
        assert!(!host.wb.sheet(0).is_declared_dynamic_formula(0, 0));
        assert!(host.wb.sheet(0).is_declared_dynamic_formula(1, 1));
        assert!(dv::find(&host.wb.sheet(0).dv, 0, 0).is_none());
        assert_eq!(dv::find(&host.wb.sheet(0).dv, 1, 1).map(|d| d.f2.as_str()), Some("9"));
        assert!(
            host.wb
                .sheet(0)
                .cf
                .blocks
                .iter()
                .flat_map(|b| &b.ranges)
                .any(|&r| r == (1, 1, 1, 1))
        );
        assert!(
            !host
                .wb
                .sheet(0)
                .cf
                .blocks
                .iter()
                .flat_map(|b| &b.ranges)
                .any(|&r| r == (0, 0, 0, 0))
        );

        assert!(host.undo.undo_workbook(&mut host.wb, |_, _, _, _| true).is_some());
        assert!(host.wb.sheet(0).is_declared_dynamic_formula(0, 0));
        assert!(!host.wb.sheet(0).is_declared_dynamic_formula(1, 1));
        assert!(dv::find(&host.wb.sheet(0).dv, 0, 0).is_some());
        assert!(dv::find(&host.wb.sheet(0).dv, 1, 1).is_none());
        assert!(
            host.wb
                .sheet(0)
                .cf
                .blocks
                .iter()
                .flat_map(|b| &b.ranges)
                .any(|&r| r == (0, 0, 0, 0))
        );
    }

    #[test]
    fn m53b_protected_sheet_permission_separation_and_atomic_zero_residue() {
        use crate::SheetApp;
        use crate::test_env::TestEnv;
        use sheetcore::protection::{ProtectedRange, SheetProtection};

        let _env = TestEnv::new("m53b-protected-perm-sep");
        let ctx = eframe::egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        let mut unlocked_st = app.wb.styles.get(0).clone();
        unlocked_st.locked = false;
        let unlocked_sid = app.wb.styles.intern(unlocked_st.clone());

        let mut unlocked_bold = unlocked_st;
        unlocked_bold.bold = true;
        let unlocked_bold_sid = app.wb.styles.intern(unlocked_bold);

        {
            let sh = app.wb.sheet_mut(0);
            // Unlocked styled A1 & plain unlocked A2, B1, B2, C1, C2; locked D1 (style 0).
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set_style(0, 0, unlocked_bold_sid);
            sh.set(1, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set_style(1, 0, unlocked_sid);

            sh.set(0, 1, Cell { value: Value::Number(30.0), formula: None });
            sh.set_style(0, 1, unlocked_sid);
            sh.set_style(1, 1, unlocked_sid);

            sh.set(0, 2, Cell { value: Value::Text("keep".into()), formula: None });
            sh.set_style(0, 2, unlocked_sid);
            sh.set_style(1, 2, unlocked_sid);

            sh.set(0, 3, Cell { value: Value::Text("locked".into()), formula: None });

            // Allow-edit protected range E1:E2 with default style 0 (no style change on drag-move).
            sh.set(0, 4, Cell { value: Value::Text("range-move".into()), formula: None });
            sh.protected_ranges
                .push(ProtectedRange::new("Editable", vec![(0, 4, 1, 4)], ""));

            sh.protection = Some(SheetProtection {
                sheet: true,
                ..Default::default()
            });
        }
        app.wb.dirty = false;
        let undo0 = app.undo.depth();
        let gen0 = app.doc_gen;

        // 1) Protected with FormatCells = false:
        //    - ClearFormats / ClearAll / StylePreset on UNLOCKED A1 must be rejected atomically!
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        clear_formats(&mut *app);
        assert!(app.status.contains("受保护"), "clear_formats status: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(app.wb.sheet(0).style_of(0, 0), unlocked_bold_sid);
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen0);

        clear_all(&mut *app);
        assert!(app.status.contains("受保护"), "clear_all status: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(app.wb.sheet(0).style_of(0, 0), unlocked_bold_sid);
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen0);

        apply_style_preset(&mut *app, "heading");
        assert!(app.status.contains("受保护"), "style preset status: {}", app.status);
        assert_eq!(app.wb.sheet(0).style_of(0, 0), unlocked_bold_sid);
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen0);

        // 2) Fill with style change (A1 bold -> A2 plain) rejected atomically across all fill entries!
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        fill_cmd(&mut *app, true);
        assert!(app.status.contains("受保护"), "fill_cmd down status: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(20.0));
        assert_eq!(app.wb.sheet(0).style_of(1, 0), unlocked_sid);
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen0);

        fill_down(&mut *app);
        assert!(app.status.contains("受保护"), "fill_down status: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(20.0));
        assert_eq!(app.wb.sheet(0).style_of(1, 0), unlocked_sid);
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);

        // Single-row Ctrl+D on A2 (from bold A1) rejected atomically.
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        fill_cmd(&mut *app, true);
        assert!(app.status.contains("受保护"), "single-row fill_cmd status: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(20.0));
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);

        // Smart fill (FillMode::Smart) from bold A1 to plain A2 rejected atomically.
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        assert!(!fill_to_checked(&mut *app, 1, true));
        assert!(app.status.contains("受保护"), "fill_to_checked status: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(20.0));
        assert_eq!(app.wb.sheet(0).style_of(1, 0), unlocked_sid);
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);

        // DragCopy from bold A1 -> plain A2 rejected atomically.
        copy_selection_by(&mut *app, 1, 0);
        assert!(app.status.contains("受保护"), "copy_selection_by status: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(20.0));
        assert_eq!(app.wb.sheet(0).style_of(1, 0), unlocked_sid);
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);

        // DragMove unlocked A1 (non-zero style) -> unlocked B2 resets A1 style to 0 -> rejected!
        move_selection_by(&mut *app, 1, 1);
        assert!(app.status.contains("受保护"), "move_selection_by fmt status: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
        assert_eq!(app.wb.sheet(0).style_of(0, 0), unlocked_bold_sid);
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);

        // Huge million-row range (A:A clear / B:B fill_cmd right) rejected in O(sparse) with zero residue.
        app.sel = (0, 0);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        clear_values(&mut *app);
        assert!(app.status.contains("受保护"), "huge clear_values status: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);

        app.sel = (0, 1);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 1);
        fill_cmd(&mut *app, false);
        assert!(app.status.contains("受保护"), "huge fill_cmd right status: {}", app.status);
        assert_eq!(app.undo.depth(), undo0);
        assert!(!app.wb.dirty);

        // 3) Protected with FormatCells = false, operations that do NOT change styles SUCCEED on unlocked cells!
        //    - ClearValues on unlocked A1 succeeds and preserves bold style.
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        clear_values(&mut *app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).style_of(0, 0), unlocked_bold_sid);
        assert!(app.wb.dirty);
        assert_eq!(app.undo.depth().0, undo0.0 + 1);

        //    - Fill B1 -> B2 (both have identical unlocked_sid -> no style change) succeeds!
        app.sel = (0, 1);
        app.sel_end = (1, 1);
        fill_cmd(&mut *app, true);
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(30.0));
        assert_eq!(app.wb.sheet(0).style_of(1, 1), unlocked_sid);

        //    - DragCopy C1 -> C2 (identical unlocked_sid) succeeds!
        app.sel = (0, 2);
        app.sel_end = (0, 2);
        copy_selection_by(&mut *app, 1, 0);
        assert_eq!(app.wb.sheet(0).value(1, 2), Value::Text("keep".into()));

        //    - DragMove inside allow-edit range E1 -> E2 (default style 0 on both -> no style change) succeeds!
        app.sel = (0, 4);
        app.sel_end = (0, 4);
        move_selection_by(&mut *app, 1, 0);
        assert_eq!(app.wb.sheet(0).value(0, 4), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(1, 4), Value::Text("range-move".into()));

        // 4) Grant FormatCells = true on the protected sheet:
        app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.format_cells = true;
        app.wb.dirty = false;
        let undo_before_fmt = app.undo.depth();

        //    - Locked D1: ClearValues / ClearAll STILL rejected; StylePreset & ClearFormats SUCCEED!
        app.sel = (0, 3);
        app.sel_end = (0, 3);
        clear_values(&mut *app);
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("locked".into()));
        assert!(!app.wb.dirty);
        assert_eq!(app.undo.depth(), undo_before_fmt);

        apply_style_preset(&mut *app, "good");
        let styled_d1 = app.wb.sheet(0).style_of(0, 3);
        assert_ne!(styled_d1, 0, "FormatCells allows styling locked cell");
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("locked".into()));

        clear_formats(&mut *app);
        assert_eq!(app.wb.sheet(0).style_of(0, 3), 0, "FormatCells allows clearing locked cell format");
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("locked".into()));

        //    - Unlocked A1 (bold) -> locked D1 via DragMove rejected (target locked); locked D1 -> unlocked A2 rejected (source locked).
        app.wb.dirty = false;
        let undo_before_drag = app.undo.depth();
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        move_selection_by(&mut *app, 0, 3);
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("locked".into()));
        assert_eq!(app.wb.sheet(0).style_of(0, 0), unlocked_bold_sid);
        assert!(!app.wb.dirty);
        assert_eq!(app.undo.depth(), undo_before_drag);

        app.sel = (0, 3);
        app.sel_end = (0, 3);
        move_selection_by(&mut *app, 1, -3);
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("locked".into()));
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(20.0));
        assert!(!app.wb.dirty);
        assert_eq!(app.undo.depth(), undo_before_drag);

        //    - Unlocked bold A1 -> plain unlocked A2 via Fill now SUCCEEDS with FormatCells = true!
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(99.0), formula: None });
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        fill_cmd(&mut *app, true);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(99.0));
        assert_eq!(app.wb.sheet(0).style_of(1, 0), unlocked_bold_sid);
    }

    #[test]
    fn m53b_collab_lock_conflict_rejects_all_fill_clear_drag_entries_with_zero_residue() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use crate::test_env::TestEnv;

        let env = TestEnv::new("m53b-collab-lock-reject");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            let bold = wb.styles.intern(sheetcore::style::CellStyle {
                bold: true,
                ..Default::default()
            });
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(11.0), formula: None });
            sh.set_style(0, 0, bold);
            sh.set(1, 0, Cell { value: Value::Number(22.0), formula: None });
            sh.set(1, 1, Cell { value: Value::Text("peer-locked".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Number(33.0), formula: None });
        });

        // Guest acquires live edit lock on B2 (row=1, col=1).
        guest.editor.edit_sel = Some((1, 1));
        guest.doc.collab.pending_edit = Some("peer-locked".into());
        guest.net.as_ref().unwrap().request_lock(0, 1, 1, "G");
        until(&mut host, &mut guest, |h, g| {
            h.lock_holder_on(0, 1, 1).is_some()
                && h.net
                    .as_ref()
                    .unwrap()
                    .host_lock_conflict_cells(0, &[(1, 1)])
                    .is_some()
                && g.doc.collab.my_lock == Some((0, 1, 1))
        });

        host.wb.dirty = false;
        let undo0 = host.undo.depth();
        let gen0 = host.doc_gen;
        let styles0 = host.wb.styles.len();
        let clock0 = host.doc.collab.peer.as_ref().unwrap().clock;
        let a1_style0 = host.wb.sheet(0).style_of(0, 0);
        let b2_style0 = host.wb.sheet(0).style_of(1, 1);

        let ops: Vec<(&str, (u32, u32), (u32, u32), fn(&mut crate::SheetApp))> = vec![
            ("fill_cmd_down", (0, 0), (2, 2), |a| fill_cmd(a, true)),
            ("fill_cmd_right", (0, 0), (2, 2), |a| fill_cmd(a, false)),
            ("fill_cmd_single_row", (1, 0), (1, 2), |a| fill_cmd(a, true)),
            ("fill_cmd_single_col", (0, 1), (2, 1), |a| fill_cmd(a, false)),
            ("fill_down", (0, 0), (2, 2), |a| fill_down(a)),
            ("fill_to", (0, 0), (0, 2), |a| {
                assert!(!fill_to_checked(a, 2, true));
            }),
            ("clear_values", (0, 0), (2, 2), |a| clear_values(a)),
            ("clear_formats", (0, 0), (2, 2), |a| clear_formats(a)),
            ("clear_all", (0, 0), (2, 2), |a| clear_all(a)),
            ("apply_style_preset", (0, 0), (2, 2), |a| apply_style_preset(a, "heading")),
            ("move_onto_locked", (0, 0), (0, 1), |a| move_selection_by(a, 1, 1)),
            ("move_from_locked", (1, 1), (1, 1), |a| move_selection_by(a, 0, 2)),
            ("copy_onto_locked", (0, 0), (0, 1), |a| copy_selection_by(a, 1, 1)),
            ("shift_insert", (0, 0), (0, 0), |a| shift_insert_by(a, 1, 0)),
        ];

        for (name, sel, sel_end, run) in ops {
            host.sel = sel;
            host.sel_end = sel_end;
            run(&mut host);
            assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(11.0), "{name}: A1 mutated");
            assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(22.0), "{name}: A2 mutated");
            assert_eq!(
                host.wb.sheet(0).value(1, 1),
                Value::Text("peer-locked".into()),
                "{name}: B2 mutated"
            );
            assert_eq!(host.wb.sheet(0).style_of(0, 0), a1_style0, "{name}: A1 style mutated");
            assert_eq!(host.wb.sheet(0).style_of(1, 1), b2_style0, "{name}: B2 style mutated");
            assert_eq!(host.undo.depth(), undo0, "{name}: undo mutated");
            assert!(!host.wb.dirty, "{name}: wb.dirty mutated");
            assert_eq!(host.doc_gen, gen0, "{name}: doc_gen mutated");
            assert_eq!(host.wb.styles.len(), styles0, "{name}: styles interned");
            assert_eq!(
                host.doc.collab.peer.as_ref().unwrap().clock,
                clock0,
                "{name}: outbound collab op emitted"
            );
        }

        host.poll_net();
        guest.poll_net();
        assert_eq!(guest.wb.sheet(0).value(1, 1), Value::Text("peer-locked".into()));
    }

    #[test]
    fn m53b_dynamic_array_spill_tail_fill_clear_move_copy_undo_redo_and_authored_broadcast() {
        use crate::SheetApp;
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use crate::test_env::TestEnv;
        use sheetcore::tx::{CellBatchIntent, CellWrite};

        let env = TestEnv::new("m53b-spill-tail-fill-clear-move");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

        // Seed B1 = =SEQUENCE(3, 1) (spilling B2=2, B3=3) and A2 = literal 2.0 on live room.
        host.execute_cell_batch_tx_opts(
            CellBatchIntent::new(
                0,
                vec![
                    CellWrite::cell(
                        0,
                        1,
                        Cell {
                            value: Value::Empty,
                            formula: Some("=SEQUENCE(3,1)".into()),
                        },
                    ),
                    CellWrite::cell(1, 1, Cell::default()),
                    CellWrite::cell(2, 1, Cell::default()),
                    CellWrite::cell(
                        1,
                        0,
                        Cell {
                            value: Value::Number(2.0),
                            formula: None,
                        },
                    ),
                ],
            ),
            Some("准备动态数组".into()),
            (0, 0, 1),
            false,
            true,
        )
        .unwrap();

        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(1, 1) == Value::Number(2.0)
                && h.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
                && h.wb.sheet(0).spilled.contains(&CellRef::new(2, 1))
                && g.wb.sheet(0).value(1, 1) == Value::Number(2.0)
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
                && g.wb.sheet(0).spilled.contains(&CellRef::new(2, 1))
        });

        // 1) ClearValues ONLY on spill tail B2 is a strict no-op: no dirty, no undo, no broadcast.
        host.wb.dirty = false;
        let undo0 = host.undo.depth();
        let gen0 = host.doc_gen;
        let clock0 = host.doc.collab.peer.as_ref().unwrap().clock;
        host.sel = (1, 1);
        host.sel_end = (1, 1);
        clear_values(&mut *host);
        assert!(!host.wb.dirty, "clearing spill tail only must be no-op");
        assert_eq!(host.undo.depth(), undo0);
        assert_eq!(host.doc_gen, gen0);
        assert_eq!(host.doc.collab.peer.as_ref().unwrap().clock, clock0);
        assert!(host.wb.sheet(0).spilled.contains(&CellRef::new(1, 1)));
        assert_eq!(host.wb.sheet(0).value(1, 1), Value::Number(2.0));

        // 2) Same-value FillRight from authored A2 (2.0) onto spill tail B2 (cached 2.0):
        //    takes ownership -> #SPILL! on host & guest, and Undo/Redo converges cleanly!
        host.sel = (1, 0);
        host.sel_end = (1, 1);
        fill_cmd(&mut *host, false);
        assert_eq!(host.undo.depth().0, undo0.0 + 1);
        assert!(host.wb.dirty);
        assert!(
            sheetcore::formula::is_cached_spill_error(&host.wb.sheet(0).value(0, 1)),
            "same-value fill over spill tail must trigger #SPILL!"
        );
        assert!(!host.wb.sheet(0).spilled.contains(&CellRef::new(1, 1)));
        assert_eq!(host.wb.sheet(0).value(1, 1), Value::Number(2.0));
        until(&mut host, &mut guest, |_, g| {
            sheetcore::formula::is_cached_spill_error(&g.wb.sheet(0).value(0, 1))
                && !g.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
                && g.wb.sheet(0).value(1, 1) == Value::Number(2.0)
        });

        // Undo restores B2 to empty -> B1:B3 spills 1,2,3 cleanly on both peers!
        assert!(host.apply_undo(false), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 1) == Value::Number(1.0)
                && h.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
                && g.wb.sheet(0).value(0, 1) == Value::Number(1.0)
                && g.wb.sheet(0).value(2, 1) == Value::Number(3.0)
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
        });

        // Redo re-establishes authored blocker B2=2.0 -> #SPILL!, then ClearValues on blocker B2
        // broadcasts authored blank (NOT derived 2.0) so both peers resolve back to 1,2,3!
        assert!(host.apply_undo(true), "{}", host.status);
        until(&mut host, &mut guest, |_, g| {
            sheetcore::formula::is_cached_spill_error(&g.wb.sheet(0).value(0, 1))
        });
        host.sel = (1, 1);
        host.sel_end = (1, 1);
        clear_values(&mut *host);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 1) == Value::Number(1.0)
                && h.wb.sheet(0).value(1, 1) == Value::Number(2.0)
                && h.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
                && g.wb.sheet(0).value(0, 1) == Value::Number(1.0)
                && g.wb.sheet(0).value(1, 1) == Value::Number(2.0)
                && g.wb.sheet(0).value(2, 1) == Value::Number(3.0)
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
        });

        // 3) DragCopy entire B1:B3 (anchor + spill tails) -> D1:D3:
        //    must NOT materialize spill tails B2/B3 into static literals in D2/D3!
        host.sel = (0, 1);
        host.sel_end = (2, 1);
        copy_selection_by(&mut *host, 0, 2);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 3) == Value::Number(1.0)
                && h.wb.sheet(0).value(1, 3) == Value::Number(2.0)
                && h.wb.sheet(0).value(2, 3) == Value::Number(3.0)
                && h.wb.sheet(0).spilled.contains(&CellRef::new(1, 3))
                && h.wb.sheet(0).spilled.contains(&CellRef::new(2, 3))
                && g.wb.sheet(0).value(0, 3) == Value::Number(1.0)
                && g.wb.sheet(0).value(2, 3) == Value::Number(3.0)
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 3))
        });
        assert!(host.apply_undo(false), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 3) == Value::Empty
                && !h.wb.sheet(0).spilled.contains(&CellRef::new(1, 3))
                && g.wb.sheet(0).value(0, 3) == Value::Empty
                && !g.wb.sheet(0).spilled.contains(&CellRef::new(1, 3))
        });

        // 4) ClearValues over B1:B3 (anchor + spill tails) evicts spill on both peers & roundtrips Undo/Redo.
        host.sel = (0, 1);
        host.sel_end = (2, 1);
        clear_values(&mut *host);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 1) == Value::Empty
                && h.wb.sheet(0).value(1, 1) == Value::Empty
                && !h.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
                && g.wb.sheet(0).value(0, 1) == Value::Empty
                && g.wb.sheet(0).value(1, 1) == Value::Empty
                && !g.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
        });
        assert!(host.apply_undo(false), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 1) == Value::Number(1.0)
                && h.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
                && g.wb.sheet(0).value(0, 1) == Value::Number(1.0)
                && g.wb.sheet(0).spilled.contains(&CellRef::new(1, 1))
        });

        // 5) Standalone DragMove of anchor+spill B1:B3 -> E1:E3 moves ONLY authored formula (zero #SPILL!),
        //    and DragMove of literal onto spill tail triggers #SPILL! and undoes cleanly!
        let ctx = eframe::egui::Context::default();
        let mut local = SheetApp::new_with_context(&ctx, None);
        local.wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(3,1)".into()),
            },
        );
        local.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(2.0),
                formula: None,
            },
        );
        local.recalc_all_and_deps_adaptive();
        assert!(local.wb.sheet(0).spilled.contains(&CellRef::new(1, 1)));

        // Move B1:B3 -> E1:E3 cleanly
        local.sel = (0, 1);
        local.sel_end = (2, 1);
        move_selection_by(&mut *local, 0, 3);
        assert_eq!(local.wb.sheet(0).value(0, 4), Value::Number(1.0));
        assert_eq!(local.wb.sheet(0).value(1, 4), Value::Number(2.0));
        assert_eq!(local.wb.sheet(0).value(2, 4), Value::Number(3.0));
        assert!(local.wb.sheet(0).spilled.contains(&CellRef::new(1, 4)));
        assert!(local.wb.sheet(0).spilled.contains(&CellRef::new(2, 4)));
        assert_eq!(local.wb.sheet(0).value(0, 1), Value::Empty);
        assert!(!local.wb.sheet(0).spilled.contains(&CellRef::new(1, 1)));
        assert!(local.apply_undo(false), "{}", local.status);
        assert_eq!(local.wb.sheet(0).value(0, 1), Value::Number(1.0));
        assert!(local.wb.sheet(0).spilled.contains(&CellRef::new(1, 1)));
        assert_eq!(local.wb.sheet(0).value(0, 4), Value::Empty);

        // Move literal A1 (2.0) onto spill tail B2 (cached 2.0) -> triggers #SPILL!, Undo restores!
        local.sel = (0, 0);
        local.sel_end = (0, 0);
        move_selection_by(&mut *local, 1, 1);
        assert!(sheetcore::formula::is_cached_spill_error(&local.wb.sheet(0).value(0, 1)));
        assert!(!local.wb.sheet(0).spilled.contains(&CellRef::new(1, 1)));
        assert_eq!(local.wb.sheet(0).value(1, 1), Value::Number(2.0));
        assert!(local.apply_undo(false), "{}", local.status);
        assert_eq!(local.wb.sheet(0).value(0, 0), Value::Number(2.0));
        assert_eq!(local.wb.sheet(0).value(0, 1), Value::Number(1.0));
        assert!(local.wb.sheet(0).spilled.contains(&CellRef::new(1, 1)));
    }

    #[test]
    fn m53b_strict_noop_never_marks_dirty_pushes_undo_bumps_doc_gen_or_broadcasts() {
        use crate::SheetApp;
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use crate::test_env::TestEnv;
        use sheetcore::tx::{CellBatchIntent, CellWrite};

        let env = TestEnv::new("m53b-strict-noop");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});

        // Seed identical cells E1=10, E2=10, F1=10 (all default style 0).
        host.execute_cell_batch_tx_opts(
            CellBatchIntent::new(
                0,
                vec![
                    CellWrite::cell(0, 4, Cell { value: Value::Number(10.0), formula: None }),
                    CellWrite::cell(1, 4, Cell { value: Value::Number(10.0), formula: None }),
                    CellWrite::cell(0, 5, Cell { value: Value::Number(10.0), formula: None }),
                ],
            ),
            Some("准备无变化样本".into()),
            (0, 0, 4),
            false,
            true,
        )
        .unwrap();
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(0, 4) == Value::Number(10.0)
                && g.wb.sheet(0).value(1, 4) == Value::Number(10.0)
                && g.wb.sheet(0).value(0, 5) == Value::Number(10.0)
        });

        host.wb.dirty = false;
        let undo0 = host.undo.depth();
        let gen0 = host.doc_gen;
        let clock0 = host.doc.collab.peer.as_ref().unwrap().clock;

        let check_clean = |h: &SheetApp, label: &str| {
            assert!(!h.wb.dirty, "{label}: strict no-op must not mark wb.dirty");
            assert_eq!(h.undo.depth(), undo0, "{label}: strict no-op must not push undo");
            assert_eq!(h.doc_gen, gen0, "{label}: strict no-op must not bump doc_gen");
            assert_eq!(
                h.doc.collab.peer.as_ref().unwrap().clock,
                clock0,
                "{label}: strict no-op must not emit collab ops"
            );
        };

        // 1) ClearValues / ClearFormats / ClearAll on empty default-styled range H1:I3
        host.sel = (0, 7);
        host.sel_end = (2, 8);
        clear_values(&mut *host);
        check_clean(&host, "clear_values_empty");
        clear_formats(&mut *host);
        check_clean(&host, "clear_formats_default");
        clear_all(&mut *host);
        check_clean(&host, "clear_all_empty");

        // 2) Multi-row FillDown on identical E1:E2
        host.sel = (0, 4);
        host.sel_end = (1, 4);
        fill_cmd(&mut *host, true);
        check_clean(&host, "fill_cmd_down_identical");
        fill_down(&mut *host);
        check_clean(&host, "fill_down_identical");

        // 3) Single-row FillDown on E2 (already matches E1)
        host.sel = (1, 4);
        host.sel_end = (1, 4);
        fill_cmd(&mut *host, true);
        check_clean(&host, "fill_cmd_single_row_identical");

        // 4) Single-col FillRight on F1 (already matches E1)
        host.sel = (0, 5);
        host.sel_end = (0, 5);
        fill_cmd(&mut *host, false);
        check_clean(&host, "fill_cmd_single_col_identical");

        // 5) DragCopy E1 -> F1 (already identical value & style)
        host.sel = (0, 4);
        host.sel_end = (0, 4);
        copy_selection_by(&mut *host, 0, 1);
        check_clean(&host, "copy_selection_identical");

        // 6) Standalone local no-ops: DragMove empty cell, CoW ClearAll empty column, CoW FillDown empty >20k
        let ctx = eframe::egui::Context::default();
        let mut local = SheetApp::new_with_context(&ctx, None);
        local.wb.dirty = false;
        let l_undo0 = local.undo.depth();
        let l_gen0 = local.doc_gen;

        local.sel = (0, 10);
        local.sel_end = (0, 10);
        move_selection_by(&mut *local, 0, 1);
        assert!(!local.wb.dirty, "move empty cell must be strict no-op");
        assert_eq!(local.undo.depth(), l_undo0);
        assert_eq!(local.doc_gen, l_gen0);

        local.sel = (0, 25);
        local.sel_end = (sheetcore::sync::MAX_ROWS - 1, 25);
        clear_all(&mut *local);
        assert!(!local.wb.dirty, "CoW clear_all on empty column must be strict no-op");
        assert_eq!(local.undo.depth(), l_undo0);
        assert_eq!(local.doc_gen, l_gen0);

        local.sel = (0, 25);
        local.sel_end = (30_000, 25);
        fill_cmd(&mut *local, true);
        assert!(!local.wb.dirty, "CoW fill_cmd on empty 30k range must be strict no-op");
        assert_eq!(local.undo.depth(), l_undo0);
        assert_eq!(local.doc_gen, l_gen0);
    }

    #[test]
    fn clear_rect_index_handles_inverted_and_mixed_tall_short_rects() {
        let mut rects = vec![(10_000, 4, 0, 4), (12, 0, 10, 0), (22, 0, 20, 0)];
        for r in (100..500).step_by(2) {
            rects.push((r, 1, r, 1));
        }
        let idx = ClearRectIndex::new(&rects).expect("non-empty clear index");
        // Inverted query strictly in gap (must not panic)
        assert!(!idx.overlaps_rect(18, 0, 14, 0));
        // Inverted query hitting short rect
        assert!(idx.overlaps_rect(15, 0, 11, 0));
        // Point queries across short and tall tiers
        assert!(idx.contains_point(11, 0));
        assert!(!idx.contains_point(15, 0));
        assert!(idx.contains_point(7_777, 4));
        assert!(!idx.contains_point(7_777, 2));
        assert!(idx.contains_point(200, 1));
        assert!(!idx.contains_point(201, 1));

        // Partial array overlap with inverted array coords
        let mut sh = sheetcore::Sheet::new("S");
        sh.arrays.push((sheetcore::CellRef::new(10, 0), (15, 0, 10, 0)));
        assert!(idx.array_edit(0, &sh).is_err());
        sh.arrays.clear();
        sh.arrays.push((sheetcore::CellRef::new(10, 0), (12, 0, 10, 0)));
        assert!(idx.array_edit(0, &sh).unwrap().is_some());
    }

    #[test]
    fn collab_full_column_and_ctrl_a_clear_never_enumerates_million_empty_rows() {
        let mut host = MockFillHost::new();
        host.in_room = true;
        host.has_net = true;

        let mut bold = sheetcore::style::CellStyle::default();
        bold.bold = true;
        let bold_sid = host.wb.styles.intern(bold);

        let mut fill_st = sheetcore::style::CellStyle::default();
        fill_st.fill = Some([0xEE, 0xEE, 0xAA]);
        let fill_sid = host.wb.styles.intern(fill_st.clone());

        // Populate sparse data in col 0 and col 2, plus a full-column uniform style on col 0,
        // a col_style default on col 2, a single explicit sparse style far down in col 1,
        // a merged cell in col 0..=1, and a note in col 0.
        host.set_val(0, 0, Value::Number(10.0));
        host.set_val(5, 0, Value::Text("keep-until-cleared".into()));
        host.set_formula(10, 0, "=A1*2");
        host.set_val(2, 2, Value::Number(42.0));
        {
            let sh = host.wb.sheet_mut(0);
            sh.set_style_rect(0, 0, sheetcore::sync::MAX_ROWS - 1, 0, bold_sid);
            sh.set_style(777_777, 1, fill_sid);
            sh.col_styles.insert(2, fill_sid);
            sh.merges.push((2, 0, 3, 1));
            sh.notes.insert(
                sheetcore::CellRef::new(5, 0),
                sheetcore::notes::Note {
                    r: 5,
                    c: 0,
                    author: "alice".into(),
                    text: "audit note".into(),
                },
            );
        }

        // 1) Protection / preflight denial must block cleanly with zero mutations.
        host.deny_preflight = true;
        host.sel = (0, 0);
        host.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        clear_values(&mut host);
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert!(host.broadcast_cells_log.is_empty());
        assert!(host.broadcast_styles_log.is_empty());
        host.deny_preflight = false;

        // 2) Full-column ClearContents in collab mode: clears ONLY populated authored cells,
        // preserves styles and notes, never touches 1M empty rows.
        host.sel = (0, 0);
        host.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        clear_values(&mut host);
        assert_eq!(host.cow_commits, 0, "collab mode must stay on delta path, not local CoW");
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(host.wb.sheet(0).value(5, 0), Value::Empty);
        assert_eq!(host.wb.sheet(0).value(10, 0), Value::Empty);
        assert_eq!(host.wb.sheet(0).style_of(0, 0), bold_sid, "ClearContents preserves style");
        assert!(
            host.wb.sheet(0).notes.contains_key(&sheetcore::CellRef::new(5, 0)),
            "ClearContents preserves note"
        );
        assert_eq!(host.broadcast_cells_log.len(), 1);
        assert_eq!(
            host.broadcast_cells_log[0],
            vec![(0, 0, 0), (0, 5, 0), (0, 10, 0)],
            "exact 3 populated cells broadcast, never 1M empty rows"
        );
        assert!(host.broadcast_styles_log.is_empty());

        // Undo restores values & formula cleanly.
        assert!(host.undo.undo_workbook(&mut host.wb, |_, _, _, _| true).is_some());
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(host.wb.sheet(0).value(5, 0), Value::Text("keep-until-cleared".into()));
        assert_eq!(host.wb.sheet(0).formula_of(10, 0), Some("=A1*2"));

        // 3) Full-column ClearFormats & ClearAll on col 0 (1M explicit Uniform sh.styles) AND
        // partial-column slice >200k rows on col 4 (col_styles[4]): must refuse pre-mutation with
        // clear status message and ZERO partial mutations / broadcasts / undo pushes; while
        // full-column ClearFormats & empty-template ClearAll on col 4 (col_styles[4]) clear
        // atomically via AxisStylePatch without expanding 1M per-cell style deltas!
        host.wb.sheet_mut(0).col_styles.insert(4, fill_sid);
        host.broadcast_cells_log.clear();
        host.broadcast_styles_log.clear();
        host.axis_styles_log.clear();
        let undo_depth_before = host.undo.depth();
        let doc_gen_before = host.doc_gen;
        host.sel = (0, 0);
        host.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        clear_formats(&mut host);
        assert_eq!(host.status, COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
        assert_eq!(host.wb.sheet(0).style_of(0, 0), bold_sid, "refusal leaves row 0 intact");
        assert_eq!(host.wb.sheet(0).style_of(500_000, 0), bold_sid, "refusal leaves row 500k intact");
        assert_eq!(host.undo.depth(), undo_depth_before);
        assert_eq!(host.doc_gen, doc_gen_before);
        assert!(host.broadcast_cells_log.is_empty());
        assert!(host.broadcast_styles_log.is_empty());
        assert!(host.axis_styles_log.is_empty());

        host.status.clear();
        clear_all(&mut host);
        assert_eq!(host.status, COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(10.0), "ClearAll refusal keeps values");
        assert_eq!(host.wb.sheet(0).style_of(0, 0), bold_sid, "ClearAll refusal keeps styles");
        assert!(
            host.wb.sheet(0).notes.contains_key(&sheetcore::CellRef::new(5, 0)),
            "ClearAll refusal keeps notes"
        );
        assert_eq!(host.undo.depth(), undo_depth_before);
        assert_eq!(host.doc_gen, doc_gen_before);
        assert!(host.broadcast_cells_log.is_empty());
        assert!(host.broadcast_styles_log.is_empty());
        assert!(host.axis_styles_log.is_empty());

        // Partial-column slice (>200k rows) of col_styles col 4 cannot be cleared as a whole-axis
        // op -> must refuse cleanly pre-mutation with zero mutations or broadcasts.
        host.status.clear();
        host.sel = (0, 4);
        host.sel_end = (300_000, 4);
        clear_formats(&mut host);
        assert_eq!(
            host.status, COLLAB_STYLE_CLEAR_TOO_LARGE_MSG,
            "partial-column slice >200k on col_styles must refuse pre-mutation"
        );
        assert_eq!(host.wb.sheet(0).style_of(0, 4), fill_sid);
        assert_eq!(host.wb.sheet(0).style_of(300_000, 4), fill_sid);
        assert_eq!(host.undo.depth(), undo_depth_before);
        assert_eq!(host.doc_gen, doc_gen_before);
        assert!(host.broadcast_styles_log.is_empty());
        assert!(host.axis_styles_log.is_empty());

        // Full-column ClearFormats on formatted empty template col 4 (col_styles[4] = fill_sid)
        // routes through axis-style sync: clears col_styles[4] atomically without 1M cell deltas!
        host.status.clear();
        host.sel = (0, 4);
        host.sel_end = (sheetcore::sync::MAX_ROWS - 1, 4);
        clear_formats(&mut host);
        assert_eq!(host.status, "已清除格式");
        assert!(
            !host.wb.sheet(0).col_styles.contains_key(&4),
            "full-column ClearFormats must remove col_styles[4]"
        );
        assert_eq!(host.wb.sheet(0).style_of(0, 4), 0);
        assert_eq!(host.wb.sheet(0).style_of(500_000, 4), 0);
        assert!(
            host.broadcast_styles_log.is_empty(),
            "whole-axis col_styles clear must not expand 1M per-cell style broadcasts"
        );
        assert_eq!(host.axis_styles_log.len(), 1);
        assert_eq!(host.axis_styles_log[0].1.cols, vec![(4, None)]);
        // Undo restores col_styles[4] cleanly, then full-column ClearAll on empty template col 4
        // also clears col_styles[4] atomically via AxisStylePatch.
        assert!(host.undo.undo_workbook(&mut host.wb, |_, _, _, _| true).is_some());
        assert_eq!(host.wb.sheet(0).style_of(0, 4), fill_sid);
        host.axis_styles_log.clear();
        host.status.clear();
        clear_all(&mut host);
        assert_eq!(host.status, "已清除全部");
        assert!(!host.wb.sheet(0).col_styles.contains_key(&4));
        assert_eq!(host.wb.sheet(0).style_of(500_000, 4), 0);
        assert_eq!(host.axis_styles_log.len(), 1);
        assert_eq!(host.axis_styles_log[0].1.cols, vec![(4, None)]);

        // 4) Full-column ClearFormats on col 1 (single sparse explicit styled cell at row 777_777):
        // skips 1,048,575 empty rows and clears the exact sparse styled cell atomically.
        host.broadcast_styles_log.clear();
        host.sel = (0, 1);
        host.sel_end = (sheetcore::sync::MAX_ROWS - 1, 1);
        clear_formats(&mut host);
        assert_eq!(host.wb.sheet(0).style_of(777_777, 1), 0);
        assert_eq!(host.broadcast_styles_log.len(), 1);
        assert_eq!(host.broadcast_styles_log[0].1.len(), 1);
        assert_eq!(host.broadcast_styles_log[0].1[0].0, 777_777);
        assert_eq!(host.broadcast_styles_log[0].1[0].1, 1);

        // 5) Bounded ClearFormats on col 0 (rows 0..=20, uniform style) & col 2 (rows 0..=15,
        // col_styles) fits within COLLAB_STYLE_CLEAR_CAP -> clears EVERY styled cell in range
        // with zero leftovers and full undo restoration!
        host.broadcast_styles_log.clear();
        host.sel = (0, 0);
        host.sel_end = (20, 0);
        clear_formats(&mut host);
        for r in 0..=20 {
            assert_eq!(host.wb.sheet(0).style_of(r, 0), 0, "bounded col 0 row {r} cleared");
        }
        assert_eq!(host.wb.sheet(0).style_of(21, 0), bold_sid, "row 21 outside selection untouched");
        assert_eq!(host.broadcast_styles_log.len(), 1);
        assert_eq!(host.broadcast_styles_log[0].1.len(), 21);

        host.broadcast_styles_log.clear();
        host.sel = (0, 2);
        host.sel_end = (15, 2);
        clear_formats(&mut host);
        for r in 0..=15 {
            assert_eq!(host.wb.sheet(0).style_of(r, 2), 0, "bounded col_styles row {r} cleared");
        }
        assert_eq!(host.wb.sheet(0).style_of(16, 2), fill_sid, "row 16 outside selection untouched");
        assert_eq!(host.broadcast_styles_log.len(), 1);
        assert_eq!(host.broadcast_styles_log[0].1.len(), 16);
        assert!(host.undo.undo_workbook(&mut host.wb, |_, _, _, _| true).is_some());
        assert_eq!(host.wb.sheet(0).style_of(0, 2), fill_sid);
        assert_eq!(host.wb.sheet(0).style_of(15, 2), fill_sid);

        // 6) Ctrl+A ClearAll on a sheet with populated cells & sparse explicit styles far apart
        // (row 500_000, <= COLLAB_STYLE_CLEAR_CAP total styled cells) clears ALL values, styles,
        // and notes atomically without enumerating 1M empty rows, and undo restores everything.
        let mut sparse_host = MockFillHost::new();
        sparse_host.in_room = true;
        sparse_host.has_net = true;
        let s_fill_sid = sparse_host.wb.styles.intern(fill_st);
        sparse_host.set_val(0, 0, Value::Number(10.0));
        sparse_host.set_val(500_000, 2, Value::Number(99.0));
        {
            let sh = sparse_host.wb.sheet_mut(0);
            sh.set_style(0, 0, s_fill_sid);
            sh.set_style(500_000, 2, s_fill_sid);
            sh.set_style(999_999, 5, s_fill_sid);
            sh.notes.insert(
                sheetcore::CellRef::new(5, 0),
                sheetcore::notes::Note {
                    r: 5,
                    c: 0,
                    author: "alice".into(),
                    text: "audit note".into(),
                },
            );
        }
        sparse_host.sel = (0, 0);
        sparse_host.sel_end = (sheetcore::sync::MAX_ROWS - 1, sheetcore::sync::MAX_COLS - 1);
        clear_all(&mut sparse_host);
        assert_eq!(sparse_host.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(sparse_host.wb.sheet(0).value(500_000, 2), Value::Empty);
        assert_eq!(sparse_host.wb.sheet(0).style_of(0, 0), 0);
        assert_eq!(sparse_host.wb.sheet(0).style_of(500_000, 2), 0);
        assert_eq!(sparse_host.wb.sheet(0).style_of(999_999, 5), 0);
        assert!(sparse_host.wb.sheet(0).notes.is_empty());
        assert_eq!(sparse_host.broadcast_cells_log, vec![vec![(0, 0, 0), (0, 500_000, 2)]]);
        assert_eq!(sparse_host.broadcast_styles_log.len(), 1);
        assert_eq!(sparse_host.broadcast_styles_log[0].1.len(), 3);

        // Undo Ctrl+A ClearAll restores values, styles, and notes atomically.
        assert!(sparse_host.undo.undo_workbook(&mut sparse_host.wb, |_, _, _, _| true).is_some());
        assert_eq!(sparse_host.wb.sheet(0).value(500_000, 2), Value::Number(99.0));
        assert_eq!(sparse_host.wb.sheet(0).style_of(999_999, 5), s_fill_sid);
        assert!(sparse_host.wb.sheet(0).notes.contains_key(&sheetcore::CellRef::new(5, 0)));
    }

    #[test]
    fn collab_whole_axis_clear_formats_and_dv_clear_all_converge_while_partial_and_uniform_refuse() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        use crate::test_env::TestEnv;
        use sheetcore::dv::{self, DataValidation, DvKind};

        let env = TestEnv::new("fill-ops-collab-whole-axis-clear");
        let baseline = |wb: &mut Workbook| {
            let bold_sid = wb.styles.intern(sheetcore::style::CellStyle {
                bold: true,
                ..Default::default()
            });
            let col_sid = wb.styles.intern(sheetcore::style::CellStyle {
                fill: Some([255, 242, 204]),
                ..Default::default()
            });
            let sh = wb.sheet_mut(0);
            // Col 4: whole-column col_styles + 1 sparse explicit style (ClearFormats clears atomically).
            sh.col_styles.insert(4, col_sid);
            sh.set_style(2, 4, bold_sid);
            // Col 5: whole-column col_styles (partial >200k slice must refuse pre-mutation).
            sh.col_styles.insert(5, col_sid);
            // Col 6: populated cell (1M explicit Uniform sh.styles applied post-join below so
            // XLSX save/load cannot collapse it into col_styles).
            sh.set(10, 6, Cell { value: Value::Number(7.0), formula: None });
            // Col 14: whole-column col_styles + cell value (plus DV below) for ConditionalPastePatch.
            sh.col_styles.insert(14, col_sid);
            sh.set(4, 14, Cell { value: Value::Text("待清除".into()), formula: None });
        };
        let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
        let bold_sid = guest.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        guest
            .wb
            .sheet_mut(0)
            .set_style_rect(0, 6, sheetcore::sync::MAX_ROWS - 1, 6, bold_sid);
        assert!(!guest.wb.sheet(0).col_styles.contains_key(&6));
        assert_eq!(guest.wb.sheet(0).explicit_style_of(500_000, 6), Some(bold_sid));
        let rule = DataValidation {
            ranges: vec![(0, 14, sheetcore::sync::MAX_ROWS - 1, 14)],
            kind: DvKind::List,
            f1: r#""普通常规,普通常规1""#.into(),
            ..Default::default()
        };
        assert!(
            host.replace_validation_rule((0, 14, sheetcore::sync::MAX_ROWS - 1, 14), Some(rule.clone())),
            "{}",
            host.status
        );
        until(&mut host, &mut guest, |h, g| {
            dv::find(&h.wb.sheet(0).dv, 4, 14).is_some_and(|d| d.same_rule(&rule))
                && h.wb.sheet(0).dv == g.wb.sheet(0).dv
        });

        // 1) Whole-column ClearFormats on col 4 (col_styles + 1 sparse explicit style) clears
        // col_styles[4] and sparse explicit style atomically on BOTH Host and Guest.
        guest.sel = (0, 4);
        guest.sel_end = (sheetcore::sync::MAX_ROWS - 1, 4);
        clear_formats(&mut *guest);
        assert_eq!(guest.status, "已清除格式");
        until(&mut host, &mut guest, |h, g| {
            !h.wb.sheet(0).col_styles.contains_key(&4)
                && !g.wb.sheet(0).col_styles.contains_key(&4)
                && h.wb.sheet(0).style_of(0, 4) == 0
                && h.wb.sheet(0).style_of(2, 4) == 0
                && h.wb.sheet(0).style_of(500_000, 4) == 0
                && g.wb.sheet(0).style_of(0, 4) == 0
                && g.wb.sheet(0).style_of(2, 4) == 0
                && g.wb.sheet(0).style_of(500_000, 4) == 0
        });

        // 2) Partial-column (>200k rows) ClearFormats on col 5 (col_styles) refuses pre-mutation
        // with zero leftovers on both peers.
        guest.status.clear();
        guest.sel = (0, 5);
        guest.sel_end = (300_000, 5);
        clear_formats(&mut *guest);
        assert_eq!(guest.status, COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
        assert!(guest.wb.sheet(0).col_styles.contains_key(&5));
        assert!(host.wb.sheet(0).col_styles.contains_key(&5));

        // 3) Full-column ClearFormats & ClearAll on col 6 (1M explicit Uniform sh.styles) refuses
        // pre-mutation with zero mutations.
        guest.status.clear();
        guest.sel = (0, 6);
        guest.sel_end = (sheetcore::sync::MAX_ROWS - 1, 6);
        clear_formats(&mut *guest);
        assert_eq!(guest.status, COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
        assert_eq!(guest.wb.sheet(0).explicit_style_of(0, 6), Some(bold_sid));
        assert_eq!(guest.wb.sheet(0).explicit_style_of(500_000, 6), Some(bold_sid));
        guest.status.clear();
        clear_all(&mut *guest);
        assert_eq!(guest.status, COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
        assert_eq!(guest.wb.sheet(0).value(10, 6), Value::Number(7.0));
        assert_eq!(guest.wb.sheet(0).explicit_style_of(10, 6), Some(bold_sid));

        // 4) Partial-column (>200k rows) ClearAll on col 14 (col_styles + DV) still refuses
        // pre-mutation with DV and value untouched!
        guest.status.clear();
        guest.sel = (0, 14);
        guest.sel_end = (300_000, 14);
        clear_all(&mut *guest);
        assert_eq!(guest.status, COLLAB_STYLE_CLEAR_TOO_LARGE_MSG);
        assert_eq!(guest.wb.sheet(0).value(4, 14), Value::Text("待清除".into()));
        assert!(dv::find(&guest.wb.sheet(0).dv, 4, 14).is_some_and(|d| d.same_rule(&rule)));

        // 5) Whole-column ClearAll on col 14 (col_styles + populated cell + DV) commits via
        // ConditionalPastePatch without expanding 1M cell style deltas, converges, and undoes!
        guest.status.clear();
        guest.sel = (0, 14);
        guest.sel_end = (sheetcore::sync::MAX_ROWS - 1, 14);
        clear_all(&mut *guest);
        until(&mut host, &mut guest, |h, g| {
            dv::find(&h.wb.sheet(0).dv, 4, 14).is_none()
                && dv::find(&h.wb.sheet(0).dv, sheetcore::sync::MAX_ROWS - 1, 14).is_none()
                && h.wb.sheet(0).value(4, 14) == Value::Empty
                && h.wb.sheet(0).style_of(4, 14) == 0
                && h.wb.sheet(0).dv == g.wb.sheet(0).dv
                && g.wb.sheet(0).value(4, 14) == Value::Empty
                && g.wb.sheet(0).style_of(4, 14) == 0
        });
        assert!(guest.apply_undo(false), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| {
            dv::find(&h.wb.sheet(0).dv, 4, 14).is_some_and(|d| d.same_rule(&rule))
                && h.wb.sheet(0).value(4, 14) == Value::Text("待清除".into())
                && h.wb.sheet(0).dv == g.wb.sheet(0).dv
                && g.wb.sheet(0).value(4, 14) == Value::Text("待清除".into())
        });
    }

    #[test]
    fn offline_fill_cmd_rejects_whole_column_ctrl_a_and_dense_partial_col_without_side_effects() {
        use crate::SheetApp;
        use crate::test_env::TestEnv;
        use sheetcore::style::CellStyle;
        use sheetcore::sync::{MAX_COLS, MAX_ROWS};

        let _env = TestEnv::new("offline-fill-cmd-area-cap");
        let ctx = eframe::egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let bold_sid = app.wb.styles.intern(CellStyle {
            bold: true,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(42.0), formula: None });
            sh.set(5, 0, Cell { value: Value::Text("from-a".into()), formula: None });
            sh.col_styles.insert(0, bold_sid);
        }
        app.wb.dirty = false;
        let undo0 = app.undo.depth();
        let gen0 = app.doc_gen;

        let cases: &[(&str, (u32, u32), (u32, u32), bool)] = &[
            ("whole_col_ctrl_d", (0, 0), (MAX_ROWS - 1, 0), true),
            ("ctrl_a_ctrl_d", (0, 0), (MAX_ROWS - 1, MAX_COLS - 1), true),
            ("ctrl_a_ctrl_r", (0, 0), (MAX_ROWS - 1, MAX_COLS - 1), false),
            ("multi_col_whole_ctrl_r", (0, 0), (MAX_ROWS - 1, 1), false),
            (
                "exact_cap_plus_one_ctrl_d",
                (0, 0),
                (sheetcore::undo::MAX_DENSE_RECT_KEYS as u32, 0),
                true,
            ),
            // Partial single-col Ctrl+R with col_styles[0] != col_styles[1] would need >500k dense writes.
            ("dense_partial_single_col_ctrl_r", (1, 1), (MAX_ROWS - 1, 1), false),
        ];

        for &(name, sel, sel_end, down) in cases {
            app.status.clear();
            app.sel = sel;
            app.sel_end = sel_end;
            let started = std::time::Instant::now();
            fill_cmd(&mut *app, down);
            let elapsed = started.elapsed();
            assert!(
                app.status.contains("填充范围过大"),
                "{name}: expected range-limit status, got {:?}",
                app.status
            );
            assert!(
                elapsed < std::time::Duration::from_secs(2),
                "{name}: range rejection must not stall, took {elapsed:?}"
            );
            assert_eq!(app.undo.depth(), undo0, "{name}: undo mutated");
            assert!(!app.wb.dirty, "{name}: dirty mutated");
            assert_eq!(app.doc_gen, gen0, "{name}: doc_gen mutated");
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty, "{name}: A2 mutated");
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty, "{name}: B1 mutated");
            assert_eq!(app.wb.sheet(0).value(5, 1), Value::Empty, "{name}: B6 mutated");
            assert!(!app.wb.sheet(0).col_styles.contains_key(&1), "{name}: col B style mutated");
        }

        // Whole-column single-col Ctrl+R (B:B) still uses the O(sparse) fast path cleanly.
        app.sel = (0, 1);
        app.sel_end = (MAX_ROWS - 1, 1);
        fill_cmd(&mut *app, false);
        assert_eq!(app.wb.sheet(0).value(5, 1), Value::Text("from-a".into()));
        assert_eq!(app.wb.sheet(0).col_styles.get(&1).copied(), Some(bold_sid));
        assert_eq!(app.undo.depth().0, undo0.0 + 1);
    }

    #[test]
    fn clear_rects_full_width_tail_with_col_styles_stays_compact_and_undoes() {
        use crate::SheetApp;
        use eframe::egui;
        use sheetcore::model::{Cell, Value};
        use sheetcore::sync::MAX_ROWS;
        let _env = crate::test_env::TestEnv::new("clear-rects-full-width-col-styles");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let fill_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([200, 220, 255]),
            ..Default::default()
        });
        app.wb.sheet_mut(0).set_col_style_range(0, 16_383, fill_sid);
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("Header".into()), formula: None });
        app.wb.sheet_mut(0).set(5, 0, Cell { value: Value::Text("Body".into()), formula: None });

        // Clear formats on rows 2:1048576 (0-based 1..=1_048_575) with full-sheet col_styles.
        let t0 = std::time::Instant::now();
        app.sel = (1, 0);
        app.sel_end = (MAX_ROWS - 1, 16_383);
        app.clear_formats();
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(app.wb.sheet(0).styles.len(), 0, "must not expand 67M explicit styles");
        assert_eq!(app.wb.sheet(0).style_of(0, 0), fill_sid, "header row style preserved");
        assert_eq!(app.wb.sheet(0).style_of(0, 16_383), fill_sid);
        assert_eq!(app.wb.sheet(0).style_of(1, 0), 0, "cleared row 1 must have style 0");
        assert_eq!(app.wb.sheet(0).style_of(500_000, 500), 0);

        // Undo restores full-sheet col_styles exactly.
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).style_of(500_000, 500), fill_sid);
    }

    #[test]
    fn h21_clear_all_respects_hidden_merge_anchor_and_preflights_visible_redirected_anchor() {
        use crate::SheetApp;
        use eframe::egui;
        use sheetcore::model::CellRef;
        use sheetcore::notes::Note;
        use sheetcore::protection::SheetProtection;
        use sheetcore::style::CellStyle;

        let _env = crate::test_env::TestEnv::new("h21-clear-all-merge-anchor");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // (a) Hidden merge anchor (0,0) of merge (0,0,2,0): clearing visible slave (2,0)
        //     must NOT delete the note on hidden row 0.
        {
            let sh = app.wb.sheet_mut(0);
            sh.merges.push((0, 0, 2, 0));
            sh.hidden_rows.insert(0);
            sh.notes.insert(
                CellRef::new(0, 0),
                Note { r: 0, c: 0, author: "a".into(), text: "hidden-anchor-note".into() },
            );
        }
        app.sel = (2, 0);
        app.sel_end = (2, 0);
        clear_rects(&mut *app, ClearPart::All);
        assert_eq!(
            app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
            Some("hidden-anchor-note"),
            "hidden merge anchor note must never be deleted by ClearAll on slave row"
        );

        // (b) Visible merge anchor (0,0) is LOCKED on a protected sheet while slave (2,0)
        //     is UNLOCKED: ClearAll on (2,0) must preflight redirected anchor (0,0) and reject!
        let unlocked = app.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
        {
            let sh = app.wb.sheet_mut(0);
            sh.hidden_rows.clear();
            sh.set_style(0, 0, 0); // locked
            sh.set_style(2, 0, unlocked);
            let mut prot = SheetProtection::new_with_password("pw");
            prot.perms.format_cells = true;
            sh.protection = Some(prot);
        }
        app.sel = (2, 0);
        app.sel_end = (2, 0);
        clear_rects(&mut *app, ClearPart::All);
        assert_eq!(
            app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
            Some("hidden-anchor-note"),
            "locked visible merge anchor must block ClearAll via preflight"
        );
    }

    #[test]
    fn h26_single_row_ctrl_d_rejects_filter_hidden_row() {
        use crate::SheetApp;
        use eframe::egui;
        use sheetcore::model::{Cell, Value};

        let _env = crate::test_env::TestEnv::new("h26-single-row-ctrl-d-hidden");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(123.0), formula: None });
            sh.hidden_rows.insert(1);
        }
        app.wb.dirty = false;
        let undo_before = app.undo.depth();
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        fill_cmd(&mut *app, true);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty, "hidden row must stay empty");
        assert!(!app.wb.dirty, "rejected Ctrl+D must not dirty workbook");
        assert_eq!(app.undo.depth(), undo_before, "rejected Ctrl+D must not push undo");
    }
    /// What the preflight must answer, one cell at a time.
    fn naive_differs(
        wb: &Workbook,
        rows: &[(u32, u32)],
        cols: std::ops::RangeInclusive<u32>,
        source: impl Fn(u32, u32) -> (u32, u32),
    ) -> bool {
        let sh = wb.sheet(0);
        cols.into_iter().any(|c| {
            rows.iter().flat_map(|&(a, b)| a..=b).any(|r| {
                let (sr, sc) = source(r, c);
                !wb.styles.same_except_protection(sh.style_of(r, c), sh.style_of(sr, sc))
            })
        })
    }

    #[test]
    fn perf_stalls_fill_style_preflight_matches_every_cell() {
        use sheetcore::style::CellStyle;
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut roll = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 33) as u32 % n
        };
        let (mut changed, mut kept) = (0, 0);
        for round in 0..3000 {
            let mut wb = Workbook::new_blank();
            let bold = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
            // Differs from `bold` only in protection, which a fill never carries over.
            let open = wb.styles.intern(CellStyle { bold: true, locked: false, ..Default::default() });
            let plain_open = wb.styles.intern(CellStyle { locked: false, ..Default::default() });
            let italic = wb.styles.intern(CellStyle { italic: true, ..Default::default() });
            // Most rounds stay inside one look so that "nothing changes" is reached too.
            let palette: &[u16] = match round % 4 {
                0 => &[bold, open],
                1 => &[0, plain_open],
                _ => &[0, plain_open, bold, open, italic],
            };
            let sh = wb.sheet_mut(0);
            let pick = |roll: &mut dyn FnMut(u32) -> u32| palette[roll(palette.len() as u32) as usize];
            for c in 0..4 {
                if round % 4 == 0 || roll(2) == 0 {
                    sh.col_styles.insert(c, pick(&mut roll));
                }
            }
            for _ in 0..roll(4) {
                let (a, len, st) = (roll(40), roll(12), pick(&mut roll));
                for r in a..=a + len {
                    sh.row_styles.insert(r, st);
                }
            }
            for _ in 0..roll(4) {
                let (a, c, len, st) = (roll(40), roll(4), roll(12), pick(&mut roll));
                for r in a..=a + len {
                    sh.styles.insert(CellRef::new(r, c), st);
                }
            }
            for _ in 0..roll(10) {
                sh.hidden_rows.insert(roll(50));
            }
            let first = roll(20);
            let rows = MappedRows::visible_in_range(sh, first + 1, first + 1 + roll(30), RowFilterMode::FilterHiddenOnly)
                .intervals();
            let sh = wb.sheet(0);
            let down = naive_differs(&wb, &rows, 0..=3, |_, c| (first, c));
            assert_eq!(
                fill_down_rect_styles_change(&wb.styles, sh, first, 0, 3, &rows), down, "down, round {round}",
            );
            let right = naive_differs(&wb, &rows, 1..=3, |r, _| (r, 0));
            assert_eq!(
                multi_col_fill_right_styles_change(&wb.styles, sh, 0, 1, 3, &rows), right, "right, round {round}",
            );
            changed += usize::from(down) + usize::from(right);
            kept += usize::from(!down) + usize::from(!right);
        }
        assert!(changed > 500 && kept > 500, "both answers must be covered: {changed}/{kept}");
    }

    #[test]
    fn perf_stalls_fill_style_preflight_grows_with_rows_not_their_square() {
        use sheetcore::style::CellStyle;
        let runs = |rows: u32| {
            let mut wb = Workbook::new_blank();
            let a = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
            let b = wb.styles.intern(CellStyle { bold: true, locked: false, ..Default::default() });
            let sh = wb.sheet_mut(0);
            // Neighbouring rows differ, so no two of them share a span.
            sh.row_styles = (0..rows).map(|r| (r, if r % 2 == 0 { a } else { b })).collect();
            sh.styles.insert(CellRef::new(5, 0), a);
            // Every third row is filtered out.
            let vis: Vec<(u32, u32)> = (1..rows - 2).step_by(3).map(|r| (r, r + 1)).collect();
            FILL_STYLE_RUNS.with(|n| n.set(0));
            assert!(!fill_down_rect_styles_change(&wb.styles, wb.sheet(0), 0, 0, 0, &vis));
            assert!(!multi_col_fill_right_styles_change(&wb.styles, wb.sheet(0), 0, 1, 1, &vis));
            FILL_STYLE_RUNS.with(|n| n.get())
        };
        let (small, large) = (runs(3_000), runs(30_000));
        assert!(large <= small * 11, "{small} runs for 3,000 rows became {large} for 30,000");
        assert!(large <= 4 * 30_000, "each visible row is looked at once per column: {large}");
    }
}

#[cfg(test)]
mod m5p2b_history;
