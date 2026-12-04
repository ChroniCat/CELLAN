//! 填充、清除、样式预设与选区拖拽移动/插入/复制核心操作（独立窄接口模块）。
//!
//! 本模块仅依赖窄状态视图 [`FillOpCtx`] 与窄宿主门面 [`FillOpHost`]，严禁耦合应用外壳类型。
//! 写入前通过短生命周期 `host.ctx_mut()` 读取或修改文档状态，在调用事务提交、预检、重算或
//! 协作广播钩子前释放 `ctx`，避免双 `&mut self` split-borrow 冲突；同时保留 `wb` / `undo`
//! 字段名以确保 M1 裸写棘轮完整可见，并为后续 M3a `CellTransferPolicy` 收敛奠定结构基础。

use std::collections::{BTreeMap, BTreeSet};

use sheetcore::model::{Cell, CellRef, Workbook, cell_name, col_label};
use sheetcore::transfer::{
    CellTransferPlan, CellTransferPolicy, MappedRows, RowFilterMode, SourceAxis, TransferOpKind,
};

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
    pub(crate) before_dv: Option<std::sync::Arc<Vec<sheetcore::dv::DataValidation>>>,
    pub(crate) expected_dv: Option<std::sync::Arc<Vec<sheetcore::dv::DataValidation>>>,
    pub(crate) popup_open: bool,
}

/// 填充/清除/拖拽移动所需的最小可变状态视图。
///
/// 保留 `wb` 与 `undo` 字段名以便 `arch_guard_tests` 持续追踪存量裸写与撤销栈写入。
pub(crate) struct FillOpCtx<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) undo: &'a mut sheetcore::undo::UndoStack,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) doc_gen: &'a mut u64,
    pub(crate) status: &'a mut String,
    pub(crate) extra_sel: &'a [(u32, u32, u32, u32)],
    pub(crate) selected_sheets: &'a BTreeSet<usize>,
    pub(crate) last_fill: &'a mut Option<LastFillState>,
    pub(crate) invalid_gen: &'a mut u64,
    pub(crate) last_edit: &'a mut Option<std::time::Instant>,
    pub(crate) manual_calc: bool,
    pub(crate) has_deps: bool,
}

/// 填充/清除/拖拽移动对应用宿主的窄回调门面。
pub(crate) trait FillOpHost {
    fn ctx_mut(&mut self) -> FillOpCtx<'_>;

    fn sel_rect(&self) -> (u32, u32, u32, u32);
    fn has_net(&self) -> bool;
    fn in_room(&self) -> bool;
    fn collab_blocks_validation_sync(&self) -> bool;

    fn edit_blocked(&mut self) -> bool;
    fn commit_edit(&mut self);

    fn rect_overlaps_any_pivot(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool;
    fn structural_partially_slices_pivot(
        &self,
        sheet_idx: usize,
        op: &sheetcore::structural::Structural,
    ) -> bool;
    fn delete_pivot_by_id(&mut self, pivot_id: u64);

    fn thread_rects_allowed(&mut self, sheet: usize, rects: &[(u32, u32, u32, u32)]) -> bool;
    fn write_preflight(&mut self, keys: &[(u32, u32)], what: &str) -> bool;
    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], what: &str) -> bool;
    fn check_sparse_rect_preflight(
        &mut self,
        si: usize,
        rect: (u32, u32, u32, u32),
        sparse_keys: &[(u32, u32)],
        op: &str,
    ) -> bool;
    fn can_paste_validations(&mut self, carry: bool) -> bool;
    fn shift_insert_collab_lock_conflict(
        &self,
        sheet: usize,
        rects: &[(u32, u32, u32, u32)],
    ) -> Option<String>;
    fn push_leased_cells_for_shift(
        &self,
        sheet: usize,
        vertical: bool,
        boundary: u32,
        out: &mut Vec<(u32, u32)>,
    );

    fn room_paste_original(&self, carry: bool) -> Option<Workbook>;
    fn submit_room_paste(
        &mut self,
        original: Workbook,
        include_merges: bool,
        clear_cut: bool,
    ) -> bool;
    fn submit_room_drag(&mut self, original: Workbook, keys: Vec<(u32, u32)>) -> bool;

    fn broadcast_style_if_connected(
        &self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    );
    fn queue_or_broadcast_style(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    );
    fn broadcast_note_undo_edit(&self, edit: &sheetcore::undo::NoteUndoEdit);

    fn txn_end(&mut self, label: &str, before: Vec<sheetcore::undo::CellDelta>);
    fn record_deltas(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>);
    fn record_revision(&mut self, label: &str, deltas: &[sheetcore::undo::CellDelta]);
    fn record_revision_sample(
        &mut self,
        label: &str,
        deltas: &[sheetcore::undo::CellDelta],
        total: usize,
    );
    fn commit_cow_batch_tx(
        &mut self,
        label: &str,
        sheet_idx: usize,
        before_sheet: &sheetcore::Sheet,
        focus: (usize, u32, u32),
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
    );
    fn commit_structure_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        before: sheetcore::undo::StructureSnapshot,
        after: sheetcore::undo::StructureSnapshot,
        effects: sheetcore::tx::TxEffects,
    );

    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]);
    fn fast_recalc_cells(&mut self, keys: &[(usize, u32, u32)]);
    fn recalc_all_and_deps_adaptive(&mut self);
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
// Internal Helpers (Transfer / Filter / Annotation Building Blocks for M3a)
// ============================================================================

fn capture_sheet_txn(
    wb: &Workbook,
    si: usize,
    keys: &[(u32, u32)],
) -> Vec<sheetcore::undo::CellDelta> {
    sheetcore::undo::capture(wb.sheet(si), si, keys)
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

fn dv_intersects_rects(sh: &sheetcore::Sheet, rects: &[(u32, u32, u32, u32)]) -> bool {
    sh.dv.iter().any(|rule| {
        rule.ranges.iter().any(|&(ar1, ac1, ar2, ac2)| {
            rects.iter().any(|&(br1, bc1, br2, bc2)| {
                ar1 <= br2 && br1 <= ar2 && ac1 <= bc2 && bc1 <= ac2
            })
        })
    })
}

fn cell_ref_hits_clear_rects(
    sh: &sheetcore::Sheet,
    rects: &[(u32, u32, u32, u32)],
    k: &CellRef,
) -> bool {
    rects.iter().any(|&(r1, c1, r2, c2)| {
        (k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
            || sh.merge_at(k.row, k.col).is_some_and(|(mr1, mc1, mr2, mc2)| {
                (k.row, k.col) == (mr1, mc1)
                    && mr1 <= r2
                    && mr2 >= r1
                    && mc1 <= c2
                    && mc2 >= c1
            })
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
        edit
    }
}

// ============================================================================
// 1. Fill Handle & Ctrl+D / Ctrl+R Operations
// ============================================================================

/// 双击填充柄时的终点：看左右相邻列谁有连续数据（自动跳过筛选隐藏行）。
pub(crate) fn fill_down_limit(sh: &sheetcore::Sheet, r2: u32, c1: u32, c2: u32) -> u32 {
    let mut first_vis = r2 + 1;
    while first_vis < 1_048_576 && sh.hidden_rows.contains(&first_vis) {
        first_vis += 1;
    }
    if first_vis >= 1_048_576 {
        return r2;
    }
    let neighbour = if c1 > 0 && sh.get(first_vis, c1 - 1).is_some_and(|c| !c.is_blank()) {
        Some(c1 - 1)
    } else if c2 + 1 < sheetcore::sync::MAX_COLS
        && sh.get(first_vis, c2 + 1).is_some_and(|c| !c.is_blank())
    {
        Some(c2 + 1)
    } else {
        None
    };
    let Some(nc) = neighbour else {
        return r2;
    };
    let mut r = first_vis;
    let mut last_non_empty = r2;
    while r < 1_048_576 {
        if sh.hidden_rows.contains(&r) {
            r += 1;
            continue;
        }
        if sh.get(r, nc).is_some_and(|c| !c.is_blank()) {
            last_non_empty = r;
            r += 1;
        } else {
            break;
        }
    }
    last_non_empty
}

/// Ctrl+D / Ctrl+R：用选区首行（首列）填满整个选区，公式按位移调整（自动跳过筛选隐藏行）；
/// 单行按 Ctrl+D 时从上方最近可见行复制到当前行，单列按 Ctrl+R 时从左侧一列复制到当前列（Excel 同款）。
pub(crate) fn fill_cmd(host: &mut impl FillOpHost, down: bool) {
    if host.edit_blocked() {
        return;
    }
    host.commit_edit();
    let (r1, c1, r2, c2) = host.sel_rect();
    let label = if down { "向下填充" } else { "向右填充" };
    let policy = CellTransferPolicy::for_op(TransferOpKind::Fill);
    let si = host.ctx_mut().sheet_idx;
    // 单行 Ctrl+D（复制上一可见行）或单列 Ctrl+R（复制左侧一列）
    if (down && r2 == r1) || (!down && c2 == c1) {
        if down {
            if r1 == 0 {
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
            let gate = sheetcore::undo::rect_keys(r1, c1, r1, c2);
            if host.rect_overlaps_any_pivot(si, (r1, c1, r1, c2)) {
                *host.ctx_mut().status = "不能在数据透视表区域内填充".into();
                return;
            }
            if !host.write_preflight(&gate, label) {
                return;
            }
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
            let room_original = host.room_paste_original(carry_dv);
            let (before_dv, txn, touched, style_wire) = {
                let ctx = host.ctx_mut();
                let before_dv = carry_dv.then(|| ctx.wb.sheet(si).dv.clone());
                let mut formulas = sheetcore::refs::FillFormulas::default();
                let txn = capture_sheet_txn(ctx.wb, si, &gate);
                let mut touched = Vec::with_capacity(gate.len());
                let mut style_wire = Vec::new();
                for col in c1..=c2 {
                    let src = ctx.wb.sheet(si).get(src_row, col).map(|c| c.into_owned());
                    let sid = ctx.wb.sheet(si).style_of(src_row, col);
                    if policy.writes_cells() {
                        match src {
                            Some(cell) => {
                                let after = policy
                                    .transform_cell(&cell, |f| {
                                        formulas.translate(f, i64::from(r1 - src_row), 0)
                                    })
                                    .unwrap_or_default();
                                ctx.wb.sheet_mut(si).set(r1, col, after);
                            }
                            None => {
                                ctx.wb.sheet_mut(si).remove(r1, col);
                            }
                        }
                    }
                    if policy.writes_styles() {
                        ctx.wb.sheet_mut(si).set_style(r1, col, sid);
                        style_wire.push((r1, col, ctx.wb.styles.get(sid).clone()));
                    }
                    touched.push((si, r1, col));
                }
                if carry_dv {
                    dv_clip.paste_plan(ctx.wb.sheet_mut(si), &dv_plan);
                }
                (before_dv, txn, touched, style_wire)
            };
            if let Some(original) = room_original {
                if host.submit_room_paste(original, false, false) {
                    host.set_repeat_action(RepeatAction::FillDown);
                }
                return;
            }
            let changed_old_dv = {
                let ctx = host.ctx_mut();
                before_dv.filter(|old| *old != ctx.wb.sheet(si).dv)
            };
            if let Some(old_dv) = changed_old_dv {
                let deltas = {
                    let ctx = host.ctx_mut();
                    sheetcore::undo::finish(txn, ctx.wb.sheet(si))
                };
                if !deltas.is_empty() {
                    host.record_revision(label, &deltas);
                }
                let ctx = host.ctx_mut();
                let mut refs = sheetcore::undo::MoveReferences::default();
                refs.record_pasted_dv(ctx.wb.sheet(si), old_dv);
                ctx.undo.push_with_move_references(
                    sheetcore::undo::Action {
                        label: label.into(),
                        deltas,
                        focus: (si, ctx.sel.0, ctx.sel.1),
                        merges: None,
                        snap_before: None,
                        snap_after: None,
                        by_site: 0,
                        pictures: None,
                        shapes: None,
                        refresh_sizes: None,
                    },
                    None,
                    refs,
                );
                *ctx.invalid_gen = u64::MAX;
            } else {
                host.txn_end(label, txn);
            }
            if !style_wire.is_empty() {
                host.broadcast_style_if_connected(si, style_wire);
            }
            host.recalc_and_broadcast(&touched);
            {
                let ctx = host.ctx_mut();
                ctx.wb.dirty = true;
                *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
            }
            host.set_repeat_action(RepeatAction::FillDown);
            {
                let ctx = host.ctx_mut();
                *ctx.last_edit = Some(std::time::Instant::now());
                *ctx.status = format!("已从第 {} 行向下填充", src_row + 1);
            }
        } else {
            if c1 == 0 {
                return;
            }
            let src_col = c1 - 1;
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
                if !host.check_sparse_rect_preflight(si, (r1, c1, r2, c1), &[], label) {
                    return;
                }
                let (has_hidden, vis_rows) = {
                    let ctx = host.ctx_mut();
                    let sh = ctx.wb.sheet(si);
                    let mapped =
                        MappedRows::visible_in_range(sh, r1, r2, RowFilterMode::FilterHiddenOnly);
                    (mapped.is_filtered(), mapped.intervals())
                };
                if vis_rows.is_empty() {
                    *host.ctx_mut().status = "选区内没有可填充的可见单元格（筛选隐藏行已保留）".into();
                    return;
                }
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
                    {
                        let sh = ctx.wb.sheet_mut(si);
                        let src_col_st = before_sheet.col_styles.get(&src_col).copied().unwrap_or(0);
                        let dst_col_st = before_sheet.col_styles.get(&c1).copied().unwrap_or(0);
                        let whole_col_copy =
                            !has_hidden && r1 == 0 && r2 == sheetcore::sync::MAX_ROWS - 1;
                        if whole_col_copy && src_col_st != dst_col_st {
                            if src_col_st != 0 {
                                sh.col_styles.insert(c1, src_col_st);
                            } else {
                                sh.col_styles.remove(&c1);
                            }
                            sh.col_styles_dirty = true;
                        }
                        let mut apply_row = |sh: &mut sheetcore::Sheet, row: u32| {
                            let src_opt = before_sheet.get(row, src_col).map(|c| c.into_owned());
                            let src_sid = before_sheet.style_of(row, src_col);
                            let after = match src_opt {
                                Some(source) => {
                                    has_formula |= source.formula.is_some();
                                    policy
                                        .transform_cell(&source, |f| formulas.translate(f, 0, 1))
                                        .unwrap_or_default()
                                }
                                None => Cell::default(),
                            };
                            let before_cell = before_sheet.get(row, c1).map(|c| c.into_owned());
                            let before_style = before_sheet.style_of(row, c1);
                            let cell_same = before_cell.as_ref() == Some(&after)
                                || (after.is_blank() && before_cell.is_none());
                            if cell_same && before_style == src_sid {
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
                                sh.remove(row, c1);
                            } else {
                                sh.set(row, c1, after);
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
                    let dv_changed = before_sheet.dv != ctx.wb.sheet(si).dv;
                    let col_style_changed = before_sheet.col_styles != ctx.wb.sheet(si).col_styles;
                    if dv_changed {
                        *ctx.invalid_gen = u64::MAX;
                    }
                    (before_sheet, changed, sample, has_formula, dv_changed, col_style_changed)
                };
                if changed > 0 || dv_changed || col_style_changed {
                    if !sample.is_empty() {
                        host.record_revision_sample(label, &sample, changed);
                    }
                    let (focus, recalc) = {
                        let ctx = host.ctx_mut();
                        ctx.wb.calc_manual |= ctx.manual_calc;
                        let recalc = if has_formula || ctx.has_deps {
                            sheetcore::tx::RecalcScope::Full
                        } else {
                            sheetcore::tx::RecalcScope::None
                        };
                        ((si, ctx.sel.0, ctx.sel.1), recalc)
                    };
                    host.commit_cow_batch_tx(
                        label,
                        si,
                        &before_sheet,
                        focus,
                        recalc,
                        dv_changed,
                    );
                    host.set_repeat_action(RepeatAction::FillRight);
                }
                std::thread::spawn(move || drop(before_sheet));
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
            let gate = mapped_rows.keys(c1, c1);
            if !host.write_preflight(&gate, label) {
                return;
            }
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
            let room_original = host.room_paste_original(carry_dv);
            let (before_dv, txn, touched, style_wire) = {
                let ctx = host.ctx_mut();
                let before_dv = carry_dv.then(|| ctx.wb.sheet(si).dv.clone());
                let mut formulas = sheetcore::refs::FillFormulas::default();
                let txn = capture_sheet_txn(ctx.wb, si, &gate);
                let mut touched = Vec::with_capacity(gate.len());
                let mut style_wire = Vec::new();
                for &(row, _) in &gate {
                    let src = ctx.wb.sheet(si).get(row, src_col).map(|c| c.into_owned());
                    let sid = ctx.wb.sheet(si).style_of(row, src_col);
                    if policy.writes_cells() {
                        match src {
                            Some(cell) => {
                                let after = policy
                                    .transform_cell(&cell, |f| formulas.translate(f, 0, 1))
                                    .unwrap_or_default();
                                ctx.wb.sheet_mut(si).set(row, c1, after);
                            }
                            None => {
                                ctx.wb.sheet_mut(si).remove(row, c1);
                            }
                        }
                    }
                    if policy.writes_styles() {
                        ctx.wb.sheet_mut(si).set_style(row, c1, sid);
                        style_wire.push((row, c1, ctx.wb.styles.get(sid).clone()));
                    }
                    touched.push((si, row, c1));
                }
                if carry_dv {
                    dv_clip.paste_plan(ctx.wb.sheet_mut(si), &dv_plan);
                }
                (before_dv, txn, touched, style_wire)
            };
            if let Some(original) = room_original {
                if host.submit_room_paste(original, false, false) {
                    host.set_repeat_action(RepeatAction::FillRight);
                }
                return;
            }
            let changed_old_dv = {
                let ctx = host.ctx_mut();
                before_dv.filter(|old| *old != ctx.wb.sheet(si).dv)
            };
            if let Some(old_dv) = changed_old_dv {
                let deltas = {
                    let ctx = host.ctx_mut();
                    sheetcore::undo::finish(txn, ctx.wb.sheet(si))
                };
                if !deltas.is_empty() {
                    host.record_revision(label, &deltas);
                }
                let ctx = host.ctx_mut();
                let mut refs = sheetcore::undo::MoveReferences::default();
                refs.record_pasted_dv(ctx.wb.sheet(si), old_dv);
                ctx.undo.push_with_move_references(
                    sheetcore::undo::Action {
                        label: label.into(),
                        deltas,
                        focus: (si, ctx.sel.0, ctx.sel.1),
                        merges: None,
                        snap_before: None,
                        snap_after: None,
                        by_site: 0,
                        pictures: None,
                        shapes: None,
                        refresh_sizes: None,
                    },
                    None,
                    refs,
                );
                *ctx.invalid_gen = u64::MAX;
            } else {
                host.txn_end(label, txn);
            }
            if !style_wire.is_empty() {
                host.broadcast_style_if_connected(si, style_wire);
            }
            host.recalc_and_broadcast(&touched);
            {
                let ctx = host.ctx_mut();
                ctx.wb.dirty = true;
                *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
            }
            host.set_repeat_action(RepeatAction::FillRight);
            {
                let ctx = host.ctx_mut();
                *ctx.last_edit = Some(std::time::Instant::now());
                *ctx.status = format!("已从 {} 列向右填充", col_label(src_col));
            }
        }
        return;
    }

    let area = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
    let in_room = host.in_room();
    if in_room && area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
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
    let fill_rect_check = if down {
        (src_row + 1, c1, r2, c2)
    } else {
        (r1, c1 + 1, r2, c2)
    };
    if host.rect_overlaps_any_pivot(si, fill_rect_check) {
        *host.ctx_mut().status = "不能在数据透视表区域内填充".into();
        return;
    }
    if !in_room && area > sheetcore::undo::COW_BATCH_THRESHOLD as u64 {
        let fill_rect = if down {
            (src_row + 1, c1, r2, c2)
        } else {
            (r1, c1 + 1, r2, c2)
        };
        if !host.check_sparse_rect_preflight(si, fill_rect, &[], label) {
            return;
        }
        let w = c2 - c1 + 1;
        let (vis_rows, down_dv, down_plan, carry_dv) = {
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
            let down_plan = down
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
            (vis_rows, down_dv, down_plan, carry_dv)
        };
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
            {
                let sh = ctx.wb.sheet_mut(si);
                if down {
                    let sources: Vec<(u32, Option<Cell>, u16)> = (c1..=c2)
                        .map(|col| {
                            (
                                col,
                                sh.get(src_row, col).map(|cell| cell.into_owned()),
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
                                    for (&r, &rsid) in &sh.row_styles {
                                        if r >= vr1 && r <= vr2 && rsid != 0 {
                                            rows_to_clear.insert(r);
                                        }
                                    }
                                    for row in rows_to_clear {
                                        let before_cell = sh.get(row, col).map(|c| c.into_owned());
                                        let before_style = sh.style_of(row, col);
                                        if before_cell.is_none() && before_style == 0 {
                                            continue;
                                        }
                                        if sample.len() < sheetcore::revision::MAX_CELLS {
                                            sample.push(sheetcore::undo::CellDelta {
                                                dynamic: None,
                                                sheet: si,
                                                row,
                                                col,
                                                before: before_cell.unwrap_or_default(),
                                                after: Cell::default(),
                                                before_style,
                                                after_style: 0,
                                            });
                                        }
                                        sh.remove(row, col);
                                        if before_style != 0 {
                                            sh.set_style(row, col, 0);
                                        }
                                        changed += 1;
                                    }
                                } else {
                                    for row in vr1..=vr2 {
                                        let before_cell = sh.get(row, col).map(|c| c.into_owned());
                                        let before_style = sh.style_of(row, col);
                                        if before_cell.is_none() && before_style == 0 {
                                            continue;
                                        }
                                        if sample.len() < sheetcore::revision::MAX_CELLS {
                                            sample.push(sheetcore::undo::CellDelta {
                                                dynamic: None,
                                                sheet: si,
                                                row,
                                                col,
                                                before: before_cell.unwrap_or_default(),
                                                after: Cell::default(),
                                                before_style,
                                                after_style: 0,
                                            });
                                        }
                                        sh.remove(row, col);
                                        if before_style != 0 {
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
                                    let before_style = sh.style_of(row, col);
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
                                    }
                                    if before_style != src_sid {
                                        sh.set_style(row, col, src_sid);
                                    }
                                    changed += 1;
                                }
                                continue;
                            }
                            for row in vr1..=vr2 {
                                let after = Cell {
                                    value: source.value.clone(),
                                    formula: source.formula.as_deref().map(|f| {
                                        formulas.translate(f, i64::from(row - src_row), 0).into()
                                    }),
                                };
                                let before_style = sh.style_of(row, col);
                                let cell_same = sh.get(row, col).as_deref() == Some(&after)
                                    || (after.is_blank() && sh.get(row, col).is_none());
                                if cell_same && before_style == src_sid {
                                    continue;
                                }
                                if sample.len() < sheetcore::revision::MAX_CELLS {
                                    let before =
                                        sh.get(row, col).map(|c| c.into_owned()).unwrap_or_default();
                                    sample.push(sheetcore::undo::CellDelta {
                                        dynamic: None,
                                        sheet: si,
                                        row,
                                        col,
                                        before,
                                        after: after.clone(),
                                        before_style,
                                        after_style: src_sid,
                                    });
                                }
                                if after.is_blank() {
                                    sh.remove(row, col);
                                } else {
                                    sh.set(row, col, after);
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
                        let source = sh.get(row, c1).map(|c| c.into_owned()).unwrap_or_default();
                        let src_sid = sh.style_of(row, c1);
                        has_formula |= source.formula.is_some();
                        if source.formula.is_none()
                            && sh.iter_rect((row, c1 + 1, row, c2)).next().is_none()
                        {
                            for col in (c1 + 1)..=c2 {
                                let before_style = sh.style_of(row, col);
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
                                }
                                if before_style != src_sid {
                                    sh.set_style(row, col, src_sid);
                                }
                                changed += 1;
                            }
                            return;
                        }
                        for col in (c1 + 1)..=c2 {
                            let after = Cell {
                                value: source.value.clone(),
                                formula: source.formula.as_deref().map(|f| {
                                    formulas.translate(f, 0, i64::from(col - c1)).into()
                                }),
                            };
                            let before_style = sh.style_of(row, col);
                            let cell_same = sh.get(row, col).as_deref() == Some(&after)
                                || (after.is_blank() && sh.get(row, col).is_none());
                            if cell_same && before_style == src_sid {
                                continue;
                            }
                            if sample.len() < sheetcore::revision::MAX_CELLS {
                                let before =
                                    sh.get(row, col).map(|c| c.into_owned()).unwrap_or_default();
                                sample.push(sheetcore::undo::CellDelta {
                                    dynamic: None,
                                    sheet: si,
                                    row,
                                    col,
                                    before,
                                    after: after.clone(),
                                    before_style,
                                    after_style: src_sid,
                                });
                            }
                            if after.is_blank() {
                                sh.remove(row, col);
                            } else {
                                sh.set(row, col, after);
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
            let dv_changed = before_sheet.dv != ctx.wb.sheet(si).dv;
            if dv_changed {
                *ctx.invalid_gen = u64::MAX;
            }
            (before_sheet, changed, sample, has_formula, dv_changed)
        };
        if changed > 0 || dv_changed {
            if !sample.is_empty() {
                host.record_revision_sample(label, &sample, changed);
            }
            let (focus, recalc) = {
                let ctx = host.ctx_mut();
                ctx.wb.calc_manual |= ctx.manual_calc;
                let recalc = if has_formula || ctx.has_deps {
                    sheetcore::tx::RecalcScope::Full
                } else {
                    sheetcore::tx::RecalcScope::None
                };
                ((si, ctx.sel.0, ctx.sel.1), recalc)
            };
            host.commit_cow_batch_tx(label, si, &before_sheet, focus, recalc, dv_changed);
            host.set_repeat_action(if down {
                RepeatAction::FillDown
            } else {
                RepeatAction::FillRight
            });
        }
        std::thread::spawn(move || drop(before_sheet));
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
    let gate = mapped_rows.keys(if down { c1 } else { c1 + 1 }, c2);
    if !host.write_preflight(&gate, label) {
        return;
    }
    let dst_vis_rows: Option<Vec<u32>> = has_hidden.then(|| {
        mapped_rows
            .to_dense_rows(sheetcore::undo::MAX_DENSE_RECT_KEYS)
            .unwrap_or_default()
    });
    let w = c2 - c1 + 1;
    let Some(dv_plan) = (if down {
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
    let room_original = host.room_paste_original(carry_dv);
    let (before_dv, changes, filled_keys, style_wire) = {
        let ctx = host.ctx_mut();
        let before_dv = carry_dv.then(|| ctx.wb.sheet(si).dv.clone());
        let mut formulas = sheetcore::refs::FillFormulas::default();
        let mut changes = Vec::new();
        let mut filled_keys = Vec::new();
        let mut style_wire = Vec::new();
        {
            let sh = ctx.wb.sheet_mut(si);
            for &(row, col) in &gate {
                let (sr, sc) = if down { (src_row, col) } else { (row, c1) };
                let src_opt = sh.get(sr, sc).map(|c| c.into_owned());
                let src_sid = sh.style_of(sr, sc);
                let after = match src_opt {
                    Some(source) => policy
                        .transform_cell(&source, |f| {
                            formulas.translate(f, i64::from(row - sr), i64::from(col - sc))
                        })
                        .unwrap_or_default(),
                    None => Cell::default(),
                };
                let before_style = sh.style_of(row, col);
                let before = sh.get(row, col).map(|c| c.into_owned()).unwrap_or_default();
                if before == after && before_style == src_sid {
                    continue;
                }
                if after.is_blank() {
                    sh.remove(row, col);
                } else {
                    sh.set(row, col, after.clone());
                }
                if before_style != src_sid {
                    sh.set_style(row, col, src_sid);
                    style_wire.push((row, col, src_sid));
                }
                changes.push(sheetcore::undo::CellDelta {
                    dynamic: None,
                    sheet: si,
                    row,
                    col,
                    before,
                    after,
                    before_style,
                    after_style: src_sid,
                });
                filled_keys.push((si, row, col));
            }
            if carry_dv {
                dv_clip.paste_plan(sh, &dv_plan);
            }
        }
        (before_dv, changes, filled_keys, style_wire)
    };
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
    let changed_old_dv = {
        let ctx = host.ctx_mut();
        before_dv.filter(|old| *old != ctx.wb.sheet(si).dv)
    };
    if let Some(old_dv) = changed_old_dv {
        if !changes.is_empty() {
            host.record_revision(label, &changes);
        }
        let ctx = host.ctx_mut();
        let mut refs = sheetcore::undo::MoveReferences::default();
        refs.record_pasted_dv(ctx.wb.sheet(si), old_dv);
        ctx.undo.push_with_move_references(
            sheetcore::undo::Action {
                label: label.into(),
                deltas: changes,
                focus: (si, ctx.sel.0, ctx.sel.1),
                merges: None,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            None,
            refs,
        );
        *ctx.invalid_gen = u64::MAX;
    } else {
        host.record_deltas(label, changes);
    }
    if !style_wire.is_empty() {
        let wire: Vec<_> = {
            let ctx = host.ctx_mut();
            style_wire
                .into_iter()
                .map(|(r, c, sid)| (r, c, ctx.wb.styles.get(sid).clone()))
                .collect()
        };
        host.queue_or_broadcast_style(si, wire);
    }
    host.recalc_and_broadcast(&filled_keys);
    {
        let ctx = host.ctx_mut();
        *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
    }
    host.set_repeat_action(if down {
        RepeatAction::FillDown
    } else {
        RepeatAction::FillRight
    });
    {
        let ctx = host.ctx_mut();
        ctx.wb.dirty = true;
        *ctx.status = if down {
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
    host.smart_fill_to_mode_checked(target_row, vertical, fill_seq::FillMode::Smart, true)
}

// ============================================================================
// 2. Clear Commands, Style Presets & Ribbon Fill Down
// ============================================================================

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

/// 统一的 ClearContents/ClearFormats/ClearAll 命令：整列/整行/全表走 O(sparse) 路径避免爆内存。
pub(crate) fn clear_rects(host: &mut impl FillOpHost, part: ClearPart) {
    let policy = CellTransferPolicy::for_op(match part {
        ClearPart::Contents => TransferOpKind::ClearContents,
        ClearPart::Formats => TransferOpKind::ClearFormats,
        ClearPart::All => TransferOpKind::ClearAll,
    });
    let primary_rect = host.sel_rect();
    let (si_cur, rects) = {
        let ctx = host.ctx_mut();
        let mut sel_rects = ctx.extra_sel.to_vec();
        sel_rects.push(primary_rect);
        let vis = visible_rects_for_filter(ctx.wb.sheet(ctx.sheet_idx), &sel_rects);
        (ctx.sheet_idx, vis)
    };
    if rects.is_empty() {
        *host.ctx_mut().status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
        return;
    }
    // 数据透视表保护：全选单张原生透视表按 Delete/清除内容或全部时整体删除（可撤销）；
    // 禁止局部清除透视表单元格破坏报表结构。
    if rects.iter().any(|&r| host.rect_overlaps_any_pivot(si_cur, r)) {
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

    // Fast O(pages) CoW batch clear for large/full-sheet non-collab selections (no BTreeSet / CellDelta explosion).
    if !host.in_room()
        && (is_giant_axis || total_area > sheetcore::undo::COW_BATCH_THRESHOLD as u64)
    {
        let si = si_cur;
        for &rect in &rects {
            if !host.check_sparse_rect_preflight(si, rect, &[], what) {
                return;
            }
        }
        let carry_dv = policy.writes_data_validation() && {
            let ctx = host.ctx_mut();
            dv_intersects_rects(ctx.wb.sheet(si), &rects)
        };
        if !host.can_paste_validations(carry_dv) {
            return;
        }
        let (before_sheet, cells_removed, dv_changed, focus) = {
            let ctx = host.ctx_mut();
            let before_sheet = ctx.wb.sheet(si).clone();
            let mut cells_removed = 0usize;
            {
                let sh = ctx.wb.sheet_mut(si);
                for &(r1, c1, r2, c2) in &rects {
                    if policy.writes_cells() {
                        cells_removed += sh.clear_cells_rect(r1, c1, r2, c2);
                    }
                    if policy.writes_styles() {
                        if r1 == 0 && r2 >= 1_000_000 && c1 == 0 && c2 >= 16_000 {
                            sh.col_styles.clear();
                            sh.row_styles.clear();
                            sh.col_styles_dirty = true;
                            sh.row_styles_dirty = true;
                        } else if r1 == 0 && r2 >= 1_000_000 {
                            sh.col_styles.retain(|&c, _| c < c1 || c > c2);
                            sh.col_styles_dirty = true;
                        } else if c1 == 0 && c2 >= 16_000 {
                            sh.row_styles.retain(|&r, _| r < r1 || r > r2);
                            sh.row_styles_dirty = true;
                        }
                        sh.set_style_rect(r1, c1, r2, c2, 0);
                    }
                }
                if policy.writes_comments() {
                    let nks: Vec<_> = sh
                        .notes
                        .keys()
                        .copied()
                        .filter(|k| cell_ref_hits_clear_rects(sh, &rects, k))
                        .collect();
                    for k in &nks {
                        sh.notes.remove(k);
                    }
                    if !nks.is_empty() {
                        sh.notes_dirty = true;
                    }
                    let tks: Vec<_> = sh
                        .threads
                        .keys()
                        .copied()
                        .filter(|k| cell_ref_hits_clear_rects(sh, &rects, k))
                        .collect();
                    for k in &tks {
                        sh.threads.remove(k);
                    }
                    if !tks.is_empty() {
                        sh.threads_dirty = true;
                    }
                }
                if carry_dv {
                    for &rect in &rects {
                        clipboard::CopiedValidations::remove_from_source(sh, rect, None, None);
                    }
                }
            }
            let dv_changed = carry_dv && before_sheet.dv != ctx.wb.sheet(si).dv;
            if dv_changed {
                *ctx.invalid_gen = u64::MAX;
                *ctx.last_fill = None;
            }
            (before_sheet, cells_removed, dv_changed, (si, ctx.sel.0, ctx.sel.1))
        };
        let recalc = if policy.writes_cells() && cells_removed > 0 {
            sheetcore::tx::RecalcScope::Full
        } else {
            sheetcore::tx::RecalcScope::None
        };
        host.commit_cow_batch_tx(what, si, &before_sheet, focus, recalc, dv_changed);
        if !policy.writes_cells() && policy.writes_styles() {
            let undo_id = host.ctx_mut().undo.top_undo_id();
            host.audit_note_style_rects(what, si, &rects, undo_id);
        }
        host.set_repeat_action(RepeatAction::Clear(part));
        std::thread::spawn(move || drop(before_sheet));
        *host.ctx_mut().status = format!("已{what}");
        return;
    }

    let (keys, axis_cols, axis_rows, extra_sheets) = {
        let ctx = host.ctx_mut();
        let mut keys: Vec<(u32, u32)> = Vec::new();
        let mut axis_cols: Vec<(u32, u32)> = Vec::new();
        let mut axis_rows: Vec<(u32, u32)> = Vec::new();
        if is_giant_axis {
            let sh = ctx.wb.sheet(ctx.sheet_idx);
            let mut key_set = BTreeSet::new();
            for &(r1, c1, r2, c2) in &rects {
                if r1 == 0 && r2 >= 1_000_000 && c1 == 0 && c2 >= 16_000 {
                    axis_cols.push((0, 16_383));
                    axis_rows.push((0, 1_048_575));
                } else if r1 == 0 && r2 >= 1_000_000 {
                    axis_cols.push((c1, c2));
                } else if c1 == 0 && c2 >= 16_000 {
                    axis_rows.push((r1, r2));
                }
                if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 <= 200_000 && total_area <= 200_000
                {
                    for k in sheetcore::undo::rect_keys(r1, c1, r2, c2) {
                        key_set.insert(k);
                    }
                } else {
                    if policy.writes_cells() {
                        for (cr, _) in sh.iter_rect((r1, c1, r2, c2)) {
                            key_set.insert((cr.row, cr.col));
                        }
                    }
                    if policy.writes_styles() {
                        for (k, _) in sh.styles.iter_rect((r1, c1, r2, c2)) {
                            key_set.insert((k.row, k.col));
                        }
                    }
                }
            }
            keys.extend(key_set);
        } else {
            for (r1, c1, r2, c2) in rects.iter().copied() {
                keys.extend(sheetcore::undo::rect_keys(r1, c1, r2, c2));
            }
            keys.sort_unstable();
            keys.dedup();
        }
        let extra_sheets: Vec<usize> = if ctx.selected_sheets.len() > 1
            && ctx.selected_sheets.contains(&ctx.sheet_idx)
        {
            ctx.selected_sheets
                .iter()
                .copied()
                .filter(|&si| si != ctx.sheet_idx && si < ctx.wb.sheets.len())
                .collect()
        } else {
            Vec::new()
        };
        (keys, axis_cols, axis_rows, extra_sheets)
    };
    if policy.writes_comments()
        && std::iter::once(si_cur)
            .chain(extra_sheets.iter().copied())
            .any(|sheet| !host.thread_rects_allowed(sheet, &rects))
    {
        return;
    }
    if !host.write_preflight(&keys, what) {
        return;
    }
    for &osi in &extra_sheets {
        if !host.write_preflight_on(osi, &keys, what) {
            return;
        }
    }
    let dv_sheets: Vec<usize> = if policy.writes_data_validation() {
        let ctx = host.ctx_mut();
        std::iter::once(ctx.sheet_idx)
            .chain(extra_sheets.iter().copied())
            .filter(|&target_si| dv_intersects_rects(ctx.wb.sheet(target_si), &rects))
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
            *host.ctx_mut().status = "此协作房间尚未协商数据验证同步，请升级后重试或仅粘贴值".into();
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
    let room_original = host.room_paste_original(carry_dv);
    let (before_dvs, before_main, before_extras, extra_touched, clear_note_edit) = {
        let ctx = host.ctx_mut();
        let before_dvs: Vec<(usize, Vec<sheetcore::dv::DataValidation>)> = if room_original.is_none()
        {
            dv_sheets
                .iter()
                .map(|&target_si| (target_si, ctx.wb.sheet(target_si).dv.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let before_main = sheetcore::undo::capture(ctx.wb.sheet(ctx.sheet_idx), ctx.sheet_idx, &keys);
        let before_extras: Vec<(usize, Vec<sheetcore::undo::CellDelta>)> = extra_sheets
            .iter()
            .map(|&osi| (osi, sheetcore::undo::capture(ctx.wb.sheet(osi), osi, &keys)))
            .collect();
        for &(r, c) in keys.iter() {
            if policy.writes_cells() && ctx.wb.sheet(ctx.sheet_idx).get(r, c).is_some() {
                ctx.wb.sheet_mut(ctx.sheet_idx).set(
                    r,
                    c,
                    Cell {
                        value: sheetcore::model::Value::Empty,
                        formula: None,
                    },
                );
            }
            if policy.writes_styles() {
                ctx.wb.sheet_mut(ctx.sheet_idx).set_style(r, c, 0);
            }
        }
        let mut extra_touched = Vec::new();
        for &osi in &extra_sheets {
            for &(r, c) in &keys {
                if policy.writes_cells() && ctx.wb.sheet(osi).get(r, c).is_some() {
                    ctx.wb.sheet_mut(osi).set(
                        r,
                        c,
                        Cell {
                            value: sheetcore::model::Value::Empty,
                            formula: None,
                        },
                    );
                    extra_touched.push((osi, r, c));
                }
                if policy.writes_styles() {
                    ctx.wb.sheet_mut(osi).set_style(r, c, 0);
                }
            }
        }
        if policy.writes_styles() && room_original.is_none() {
            let sh = ctx.wb.sheet_mut(ctx.sheet_idx);
            if !axis_cols.is_empty() {
                sh.col_styles
                    .retain(|&c, _| !axis_cols.iter().any(|&(c1, c2)| c >= c1 && c <= c2));
                sh.col_styles_dirty = true;
            }
            if !axis_rows.is_empty() {
                sh.row_styles
                    .retain(|&r, _| !axis_rows.iter().any(|&(r1, r2)| r >= r1 && r <= r2));
                sh.row_styles_dirty = true;
            }
        }
        let mut clear_note_edit = sheetcore::undo::NoteUndoEdit::default();
        if policy.writes_comments() || carry_dv {
            let all_sheets_to_clear: Vec<usize> = std::iter::once(ctx.sheet_idx)
                .chain(extra_sheets.iter().copied())
                .collect();
            for target_si in all_sheets_to_clear {
                let sh = ctx.wb.sheet_mut(target_si);
                if policy.writes_comments() {
                    let mut nks: Vec<_> = sh
                        .notes
                        .keys()
                        .copied()
                        .filter(|k| cell_ref_hits_clear_rects(sh, &rects, k))
                        .collect();
                    nks.sort_unstable_by_key(|k| (k.row, k.col));
                    for k in nks {
                        if let Some(old) = sh.notes.remove(&k) {
                            clear_note_edit
                                .notes
                                .push((target_si, (k.row, k.col), Some(old), None));
                            sh.notes_dirty = true;
                        }
                    }
                    let mut tks: Vec<_> = sh
                        .threads
                        .keys()
                        .copied()
                        .filter(|k| cell_ref_hits_clear_rects(sh, &rects, k))
                        .collect();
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
        }
        (before_dvs, before_main, before_extras, extra_touched, clear_note_edit)
    };
    if let Some(original) = room_original {
        if host.submit_room_paste(original, false, false) {
            host.set_repeat_action(RepeatAction::Clear(part));
            *host.ctx_mut().last_fill = None;
        }
        return;
    }
    let (dv_refs, dv_changed, all_deltas) = {
        let ctx = host.ctx_mut();
        let mut dv_refs = sheetcore::undo::MoveReferences::default();
        let mut dv_changed = false;
        for (target_si, old_dv) in before_dvs {
            if old_dv != ctx.wb.sheet(target_si).dv {
                dv_refs.record_pasted_dv(ctx.wb.sheet(target_si), old_dv);
                dv_changed = true;
            }
        }
        let mut all_deltas = sheetcore::undo::finish(before_main, ctx.wb.sheet(ctx.sheet_idx));
        for (osi, b) in before_extras {
            all_deltas.extend(sheetcore::undo::finish(b, ctx.wb.sheet(osi)));
        }
        (dv_refs, dv_changed, all_deltas)
    };
    if dv_changed {
        if !all_deltas.is_empty() {
            host.record_revision(what, &all_deltas);
        }
        if !clear_note_edit.is_empty() {
            host.broadcast_note_undo_edit(&clear_note_edit);
        }
        let ctx = host.ctx_mut();
        ctx.undo.push_with_move_references(
            sheetcore::undo::Action {
                label: what.to_string(),
                merges: None,
                deltas: all_deltas,
                focus: (ctx.sheet_idx, ctx.sel.0, ctx.sel.1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            (!clear_note_edit.is_empty()).then_some(clear_note_edit),
            dv_refs,
        );
        *ctx.invalid_gen = u64::MAX;
        *ctx.last_fill = None;
    } else if !all_deltas.is_empty() {
        host.record_deltas(what, all_deltas);
        if !clear_note_edit.is_empty() {
            host.broadcast_note_undo_edit(&clear_note_edit);
            host.ctx_mut().undo.attach_notes_to_last(clear_note_edit);
        }
    } else if !clear_note_edit.is_empty() {
        host.broadcast_note_undo_edit(&clear_note_edit);
        let ctx = host.ctx_mut();
        ctx.undo.push_with_notes(
            sheetcore::undo::Action {
                label: what.to_string(),
                merges: None,
                deltas: Vec::new(),
                focus: (ctx.sheet_idx, ctx.sel.0, ctx.sel.1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            Some(clear_note_edit),
        );
    }
    if !extra_touched.is_empty() {
        host.recalc_and_broadcast(&extra_touched);
    }
    if policy.writes_styles() && !extra_sheets.is_empty() && host.has_net() {
        let default_st = sheetcore::style::CellStyle::default();
        let wire: Vec<(u32, u32, sheetcore::style::CellStyle)> = keys
            .iter()
            .map(|&(r, c)| (r, c, default_st.clone()))
            .collect();
        for &osi in &extra_sheets {
            host.broadcast_style_if_connected(osi, wire.clone());
        }
    }
    {
        let ctx = host.ctx_mut();
        ctx.wb.dirty = true;
        *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
    }
    host.set_repeat_action(RepeatAction::Clear(part));
    // 内容与格式是两条独立通道：清除全部必须同时发，不能只发内容
    if policy.writes_styles() && host.has_net() {
        let items: Vec<(u32, u32, sheetcore::style::CellStyle)> = keys
            .iter()
            .map(|(r, c)| (*r, *c, sheetcore::style::CellStyle::default()))
            .collect();
        host.broadcast_style_if_connected(si_cur, items);
    }
    if policy.writes_cells() {
        let keys3: Vec<(usize, u32, u32)> = keys.iter().map(|(r, c)| (si_cur, *r, *c)).collect();
        host.recalc_and_broadcast(&keys3);
    }
    *host.ctx_mut().status = format!("已{what}");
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
    host.apply_style_with(preset);
}

/// 填充：把选区第一可见行复制到其余可见行（值、公式、样式、数据验证，自动跳过筛选隐藏行）。
#[allow(dead_code)]
pub(crate) fn fill_down(host: &mut impl FillOpHost) {
    let (r1, c1, r2, c2) = host.sel_rect();
    if r2 <= r1 {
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
    let vis_dst_rows = mapped_rows
        .to_dense_rows(200_000)
        .unwrap_or_default();
    let keys = mapped_rows.keys(c1, c2);
    if !host.write_preflight(&keys, "向下填充") {
        return;
    }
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
    let room_original = host.room_paste_original(carry_dv);
    let (before_dv, txn) = {
        let ctx = host.ctx_mut();
        let before_dv = carry_dv.then(|| ctx.wb.sheet(si).dv.clone());
        let txn = capture_sheet_txn(ctx.wb, si, &keys);
        let mut formulas = sheetcore::refs::FillFormulas::default();
        for cc in c1..=c2 {
            let src = ctx.wb.sheet(si).get(src_row, cc).map(|c| c.into_owned());
            let style_id = ctx.wb.sheet(si).style_of(src_row, cc);
            for &rr in &vis_dst_rows {
                if policy.writes_cells() {
                    match &src {
                        Some(cell) => {
                            let next_cell = policy
                                .transform_cell(cell, |f| {
                                    formulas.translate(f, i64::from(rr - src_row), 0)
                                })
                                .unwrap_or_default();
                            ctx.wb.sheet_mut(si).set(rr, cc, next_cell);
                        }
                        None => {
                            ctx.wb.sheet_mut(si).remove(rr, cc);
                        }
                    }
                }
                if policy.writes_styles() {
                    ctx.wb.sheet_mut(si).set_style(rr, cc, style_id);
                }
            }
        }
        if carry_dv {
            dv_clip.paste_plan(ctx.wb.sheet_mut(si), &dv_plan);
        }
        (before_dv, txn)
    };
    if let Some(original) = room_original {
        if host.submit_room_paste(original, false, false) {
            host.set_repeat_action(RepeatAction::FillDown);
        }
        return;
    }
    let changed_old_dv = {
        let ctx = host.ctx_mut();
        before_dv.filter(|old| *old != ctx.wb.sheet(si).dv)
    };
    if let Some(old_dv) = changed_old_dv {
        let deltas = {
            let ctx = host.ctx_mut();
            sheetcore::undo::finish(txn, ctx.wb.sheet(si))
        };
        if !deltas.is_empty() {
            host.record_revision("填充", &deltas);
        }
        let ctx = host.ctx_mut();
        let mut refs = sheetcore::undo::MoveReferences::default();
        refs.record_pasted_dv(ctx.wb.sheet(si), old_dv);
        ctx.undo.push_with_move_references(
            sheetcore::undo::Action {
                label: "填充".into(),
                deltas,
                focus: (si, ctx.sel.0, ctx.sel.1),
                merges: None,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            None,
            refs,
        );
        *ctx.invalid_gen = u64::MAX;
    } else {
        host.txn_end("填充", txn);
    }
    let filled: Vec<(usize, u32, u32)> = vis_dst_rows
        .iter()
        .flat_map(|&rr| (c1..=c2).map(move |cc| (si, rr, cc)))
        .collect();
    host.recalc_and_broadcast(&filled);
    {
        let ctx = host.ctx_mut();
        ctx.wb.dirty = true;
        *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
    }
    host.set_repeat_action(RepeatAction::FillDown);
    *host.ctx_mut().status = "已向下填充".into();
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
    let (r1, c1, r2, c2) = host.sel_rect();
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
    let si = host.ctx_mut().sheet_idx;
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
    let eff_dr = nr1 as i64 - r1 as i64;
    let eff_dc = nc1 as i64 - c1 as i64;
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
    let mut keys = sheetcore::undo::rect_keys(r1, c1, r2, c2);
    keys.extend(sheetcore::undo::rect_keys(nr1, nc1, nr2, nc2));
    for &(s, rr, cc, _) in &ext_rewrites {
        if s == si {
            keys.push((rr, cc));
        }
    }
    keys.sort_unstable();
    keys.dedup();
    if !host.write_preflight(&keys, "移动单元格") {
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
            .map(|(s, ks)| (s, sheetcore::undo::capture(ctx.wb.sheet(s), s, &ks)))
            .collect()
    };
    for (sheet, captured) in &cross_before {
        let cells: Vec<_> = captured.iter().map(|d| (d.row, d.col)).collect();
        if !host.write_preflight_on(*sheet, &cells, "移动单元格") {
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
    let (txn, move_note_edit, refs, names_changed) = {
        let ctx = host.ctx_mut();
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
        let src_sheet_name = ctx.wb.sheet(si).name.clone();
        let mut cells: Vec<(u32, u32, Cell, Option<u16>, bool)> = Vec::new();
        for r in r1..=r2 {
            for c in c1..=c2 {
                let sheet = ctx.wb.sheet(si);
                let cell = sheet.get(r, c).map(|cell| cell.into_owned());
                let style = sheet.styles.get(&CellRef::new(r, c)).copied();
                let declared_dynamic =
                    policy.carries_dynamic_declaration() && sheet.is_declared_dynamic_formula(r, c);
                if cell.is_some() || style.is_some() || declared_dynamic {
                    cells.push((
                        r - r1,
                        c - c1,
                        cell.unwrap_or_default(),
                        style,
                        declared_dynamic,
                    ));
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
        let mut refs = movement.workbook_references(ctx.wb);
        {
            let sh = ctx.wb.sheet_mut(si);
            for r in r1..=r2 {
                for c in c1..=c2 {
                    sh.remove(r, c);
                    sh.set_style(r, c, 0);
                }
            }
            // Empty source cells overwrite the corresponding destination slots too.
            for r in nr1..=nr2 {
                for c in nc1..=nc2 {
                    sh.remove(r, c);
                    sh.set_style(r, c, 0);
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
            for (dr0, dc0, cell, st, declared_dynamic) in cells {
                let (r, c) = (nr1 + dr0, nc1 + dc0);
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
                if let Some(id) = st {
                    sh.set_style(r, c, id);
                }
            }
        }
        sheetcore::undo::NoteUndoEdit::install_links(ctx.wb, &link_changes);
        let move_note_edit = annotations.finish_undo_edit(ctx.wb.sheet(si), si, link_changes);
        for (s, rr, cc, nf) in &ext_rewrites {
            if let Some(mut cell) = ctx.wb.sheet(*s).get(*rr, *cc).map(|c| c.into_owned()) {
                cell.formula = Some(nf.as_str().into());
                ctx.wb.sheet_mut(*s).set(*rr, *cc, cell);
            }
        }
        let names_changed = refs.replay(ctx.wb, true);
        refs.install_cut_rich(ctx.wb, rich);
        if carry_dv || carry_cf {
            {
                let sh = ctx.wb.sheet_mut(si);
                if carry_dv {
                    clipboard::CopiedValidations::remove_from_source(
                        sh,
                        (r1, c1, r2, c2),
                        None,
                        None,
                    );
                    moved_dv.paste_cut_plan(sh, &transfer_plan, |f| movement.moved_formula(f));
                }
                if carry_cf {
                    clipboard::CopiedRules::remove_from_source(
                        sh,
                        (r1, c1, r2, c2),
                        None,
                        None,
                    );
                    moved_cf.paste_plan(sh, &transfer_plan);
                }
            }
            if let Some(old_dv) = before_dv {
                refs.record_pasted_dv(ctx.wb.sheet(si), old_dv);
                *ctx.invalid_gen = u64::MAX;
            }
            if let Some(old_cf) = before_cf
                && old_cf != ctx.wb.sheet(si).cf
            {
                refs.record_pasted_cf(ctx.wb.sheet(si), old_cf);
            }
        }
        (txn, move_note_edit, refs, names_changed)
    };
    if let Some(original) = room_original {
        let submitted = host.submit_room_drag(original, keys);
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
        let touched: Vec<_> = deltas.iter().map(|d| (d.sheet, d.row, d.col)).collect();
        (deltas, touched)
    };
    host.record_revision(label, &deltas);
    {
        let ctx = host.ctx_mut();
        ctx.undo.push_with_move_references(
            sheetcore::undo::Action {
                label: label.into(),
                deltas,
                focus: (si, nr1, nc1),
                merges: None,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            (!move_note_edit.is_empty()).then_some(move_note_edit),
            refs,
        );
        *ctx.sel = (nr1, nc1);
        *ctx.sel_end = (nr2, nc2);
    }
    if names_changed {
        host.recalc_all_and_deps_adaptive();
    } else {
        host.fast_recalc_cells(&touched);
    }
    {
        let ctx = host.ctx_mut();
        *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
        ctx.wb.dirty = true;
        *ctx.status = format!("已移动到 {}", cell_name(nr1, nc1));
    }
    true
}

/// Shift+拖动：把选区「插」到目标位置（整行下移 / 整列右移），Excel 的 shift 拖放。
pub(crate) fn shift_insert_by(host: &mut impl FillOpHost, dr: i64, dc: i64) {
    let (r1, c1, r2, c2) = host.sel_rect();
    let offset = |start: u32, delta: i64| {
        i64::from(start)
            .saturating_add(delta)
            .clamp(0, i64::from(u32::MAX)) as u32
    };
    let (nr1, nc1) = (offset(r1, dr), offset(c1, dc));
    let vertical = dr.unsigned_abs() >= dc.unsigned_abs();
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
            "当前协作房间不能原子提交插入并移动，请使用整行/整列拖动或普通剪切".into();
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
    let (idx, mut gate) = {
        let ctx = host.ctx_mut();
        let idx = ctx.sheet_idx;
        let mut gate = sheetcore::undo::rect_keys(r1, c1, r2, c2);
        let sh = ctx.wb.sheet(idx);
        for (k, _) in sh.iter() {
            if (vertical && k.row >= nr1) || (!vertical && k.col >= nc1) {
                gate.push((k.row, k.col));
            }
        }
        for k in sh.styles.keys() {
            if (vertical && k.row >= nr1) || (!vertical && k.col >= nc1) {
                gate.push((k.row, k.col));
            }
        }
        (idx, gate)
    };
    // 空目标格没有 Cell/Style 可枚举，但别人可能正锁着它；租约表本身是稀疏的
    host.push_leased_cells_for_shift(idx, vertical, if vertical { nr1 } else { nc1 }, &mut gate);
    gate.sort_unstable();
    gate.dedup();
    if !host.write_preflight(&gate, "插入并移动") {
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
    let after = {
        let ctx = host.ctx_mut();
        before.include_foreign_move_changes(&original, ctx.wb);
        before.capture_after(ctx.wb)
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
    let (r1, c1, r2, c2) = host.sel_rect();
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
    let si = host.ctx_mut().sheet_idx;
    if host.rect_overlaps_any_pivot(si, (nr1, nc1, nr2, nc2)) {
        *host.ctx_mut().status = "不能复制到数据透视表区域内".into();
        return;
    }
    if !host.thread_rects_allowed(si, &[(r1, c1, r2, c2), (nr1, nc1, nr2, nc2)]) {
        return;
    }
    let dst_keys = sheetcore::undo::rect_keys(nr1, nc1, nr2, nc2);
    if !host.write_preflight(&dst_keys, "复制单元格") {
        return;
    }
    let policy = CellTransferPolicy::for_op(TransferOpKind::DragCopy);
    let Some(transfer_plan) =
        CellTransferPlan::for_rect_transfer(policy, si, (r1, c1, r2, c2), (nr1, nc1))
    else {
        *host.ctx_mut().status = "复制目标超出工作表边界".into();
        return;
    };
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
    let room_original = host.room_paste_original(carry_dv || carry_cf);
    let mut keys = dst_keys.clone();
    keys.extend(sheetcore::undo::rect_keys(r1, c1, r2, c2));
    let (before_dv, before_cf, txn, annotations) = {
        let ctx = host.ctx_mut();
        let before_dv = (carry_dv && room_original.is_none()).then(|| ctx.wb.sheet(si).dv.clone());
        let before_cf = (carry_cf && room_original.is_none()).then(|| ctx.wb.sheet(si).cf.clone());
        let txn = capture_sheet_txn(ctx.wb, si, &keys);
        // 先把源区域的快照取出来（不改源；空单元格的样式一并保留）
        let mut cells: Vec<(u32, u32, Option<Cell>, u16, bool)> = Vec::new();
        let (mut annotations, rich, links) = {
            let sh = ctx.wb.sheet(si);
            for r in r1..=r2 {
                for c in c1..=c2 {
                    let cell = sh.get(r, c).map(|c| c.into_owned());
                    let sid = sh.style_of(r, c);
                    let declared_dynamic = policy.carries_dynamic_declaration()
                        && sh.is_declared_dynamic_formula(r, c);
                    if cell.is_some() || sid != 0 || declared_dynamic {
                        cells.push((r - r1, c - c1, cell, sid, declared_dynamic));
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
        {
            let sh = ctx.wb.sheet_mut(si);
            // 目标区域先清空（Excel 复制粘贴也是覆盖）
            for r in nr1..=nr2 {
                for c in nc1..=nc2 {
                    sh.remove(r, c);
                    sh.set_style(r, c, 0);
                    if sh.rich.remove(&(r, c)).is_some() {
                        sh.rich_dirty = true;
                    }
                    if sh.hyperlinks.remove(&(r, c)).is_some() {
                        sh.hyperlinks_dirty = true;
                    }
                }
            }
            if policy.writes_comments() {
                annotations.apply_to_sheet(sh, (nr1, nc1));
            }
            for ((r, c), v) in rich {
                sh.rich.insert((nr1 + r, nc1 + c), v);
                sh.rich_dirty = true;
            }
            if policy.writes_hyperlinks() {
                for ((r, c), v) in links {
                    sh.hyperlinks.insert((nr1 + r, nc1 + c), v);
                    sh.hyperlinks_dirty = true;
                }
            }
            let copy_sheet_name = sh.name.clone();
            let eff_dr = nr1 as i64 - r1 as i64;
            let eff_dc = nc1 as i64 - c1 as i64;
            for (dr0, dc0, cell_opt, sid, declared_dynamic) in cells {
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
                if sid != 0 && policy.writes_styles() {
                    sh.set_style(r, c, sid);
                }
            }
            if carry_dv {
                copied_dv.paste_plan(sh, &transfer_plan);
            }
            if carry_cf {
                copied_cf.paste_plan(sh, &transfer_plan);
            }
        }
        (before_dv, before_cf, txn, annotations)
    };
    if let Some(original) = room_original {
        if host.submit_room_paste(original, false, false) {
            let ctx = host.ctx_mut();
            *ctx.sel = (nr1, nc1);
            *ctx.sel_end = (nr2, nc2);
        }
        return;
    }
    let (copy_note_edit, changed_old_dv, changed_old_cf) = {
        let ctx = host.ctx_mut();
        let copy_note_edit = annotations.finish_undo_edit(ctx.wb.sheet(si), si, Vec::new());
        let changed_old_dv = before_dv.filter(|old| *old != ctx.wb.sheet(si).dv);
        let changed_old_cf = before_cf.filter(|old| *old != ctx.wb.sheet(si).cf);
        (copy_note_edit, changed_old_dv, changed_old_cf)
    };
    if changed_old_dv.is_some() || changed_old_cf.is_some() {
        let deltas = {
            let ctx = host.ctx_mut();
            sheetcore::undo::finish(txn, ctx.wb.sheet(si))
        };
        if !deltas.is_empty() {
            host.record_revision("复制单元格", &deltas);
        }
        if !copy_note_edit.is_empty() {
            host.broadcast_note_undo_edit(&copy_note_edit);
        }
        let ctx = host.ctx_mut();
        let mut refs = sheetcore::undo::MoveReferences::default();
        if let Some(old_dv) = changed_old_dv {
            refs.record_pasted_dv(ctx.wb.sheet(si), old_dv);
            *ctx.invalid_gen = u64::MAX;
        }
        if let Some(old_cf) = changed_old_cf {
            refs.record_pasted_cf(ctx.wb.sheet(si), old_cf);
        }
        ctx.undo.push_with_move_references(
            sheetcore::undo::Action {
                label: "复制单元格".into(),
                merges: None,
                deltas,
                focus: (si, nr1, nc1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            (!copy_note_edit.is_empty()).then_some(copy_note_edit),
            refs,
        );
    } else {
        let undo_before = host.ctx_mut().undo.depth().0;
        host.txn_end("复制单元格", txn);
        if !copy_note_edit.is_empty() {
            host.broadcast_note_undo_edit(&copy_note_edit);
            let ctx = host.ctx_mut();
            if ctx.undo.depth().0 > undo_before {
                ctx.undo.attach_notes_to_last(copy_note_edit);
            } else {
                ctx.undo.push_with_notes(
                    sheetcore::undo::Action {
                        label: "复制单元格".into(),
                        merges: None,
                        deltas: Vec::new(),
                        focus: (si, nr1, nc1),
                        snap_before: None,
                        snap_after: None,
                        by_site: 0,
                        pictures: None,
                        shapes: None,
                        refresh_sizes: None,
                    },
                    Some(copy_note_edit),
                );
            }
        }
    }
    if host.has_net() {
        let style_wire: Vec<_> = {
            let ctx = host.ctx_mut();
            dst_keys
                .iter()
                .map(|&(r, c)| {
                    let sid = ctx.wb.sheet(si).style_of(r, c);
                    (r, c, ctx.wb.styles.get(sid).clone())
                })
                .collect()
        };
        if !style_wire.is_empty() {
            host.broadcast_style_if_connected(si, style_wire);
        }
    }
    {
        let ctx = host.ctx_mut();
        *ctx.sel = (nr1, nc1);
        *ctx.sel_end = (nr2, nc2);
    }
    let copied_keys: Vec<(usize, u32, u32)> =
        dst_keys.into_iter().map(|(r, c)| (si, r, c)).collect();
    host.recalc_and_broadcast(&copied_keys);
    {
        let ctx = host.ctx_mut();
        *ctx.last_edit = Some(std::time::Instant::now());
        *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
        ctx.wb.dirty = true;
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
        invalid_gen: u64,
        last_edit: Option<std::time::Instant>,
        last_repeat: Option<RepeatAction>,
        in_room: bool,
        collab_conflict: Option<String>,
        structure_commits: usize,
        cow_commits: usize,
        smart_fill_calls: Vec<(u32, bool, fill_seq::FillMode, bool)>,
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
                invalid_gen: 0,
                last_edit: None,
                last_repeat: None,
                in_room: false,
                collab_conflict: None,
                structure_commits: 0,
                cow_commits: 0,
                smart_fill_calls: Vec::new(),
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
                undo: &mut self.undo,
                sheet_idx: self.sheet_idx,
                sel: &mut self.sel,
                sel_end: &mut self.sel_end,
                doc_gen: &mut self.doc_gen,
                status: &mut self.status,
                extra_sel: &self.extra_sel,
                selected_sheets: &self.selected_sheets,
                last_fill: &mut self.last_fill,
                invalid_gen: &mut self.invalid_gen,
                last_edit: &mut self.last_edit,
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
            false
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

        fn commit_edit(&mut self) {}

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

        fn write_preflight(&mut self, _keys: &[(u32, u32)], _what: &str) -> bool {
            true
        }

        fn write_preflight_on(&mut self, _sheet: usize, _keys: &[(u32, u32)], _what: &str) -> bool {
            true
        }

        fn check_sparse_rect_preflight(
            &mut self,
            _si: usize,
            _rect: (u32, u32, u32, u32),
            _sparse_keys: &[(u32, u32)],
            _op: &str,
        ) -> bool {
            true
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

        fn push_leased_cells_for_shift(
            &self,
            _sheet: usize,
            _vertical: bool,
            _boundary: u32,
            _out: &mut Vec<(u32, u32)>,
        ) {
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

        fn submit_room_drag(&mut self, _original: Workbook, _keys: Vec<(u32, u32)>) -> bool {
            false
        }

        fn broadcast_style_if_connected(
            &self,
            _sheet: usize,
            _items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
        ) {
        }

        fn queue_or_broadcast_style(
            &mut self,
            _sheet: usize,
            _items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
        ) {
        }

        fn broadcast_note_undo_edit(&self, _edit: &sheetcore::undo::NoteUndoEdit) {}

        fn txn_end(&mut self, label: &str, before: Vec<sheetcore::undo::CellDelta>) {
            let deltas = sheetcore::undo::finish(before, self.wb.sheet(self.sheet_idx));
            self.record_deltas(label, deltas);
        }

        fn record_deltas(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>) {
            if deltas.is_empty() {
                return;
            }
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

        fn record_revision(&mut self, _label: &str, _deltas: &[sheetcore::undo::CellDelta]) {}

        fn record_revision_sample(
            &mut self,
            _label: &str,
            _deltas: &[sheetcore::undo::CellDelta],
            _total: usize,
        ) {
        }

        fn commit_cow_batch_tx(
            &mut self,
            label: &str,
            sheet_idx: usize,
            before_sheet: &sheetcore::Sheet,
            focus: (usize, u32, u32),
            _recalc: sheetcore::tx::RecalcScope,
            _invalidate_render_caches: bool,
        ) {
            self.undo.push_cow_batch(
                label.to_string(),
                sheet_idx,
                before_sheet,
                self.wb.sheet(sheet_idx),
                focus,
            );
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.cow_commits += 1;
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

        fn recalc_and_broadcast(&mut self, _keys: &[(usize, u32, u32)]) {
            sheetcore::formula::recalc_all(&mut self.wb);
        }

        fn fast_recalc_cells(&mut self, _keys: &[(usize, u32, u32)]) {
            sheetcore::formula::recalc_all(&mut self.wb);
        }

        fn recalc_all_and_deps_adaptive(&mut self) {
            sheetcore::formula::recalc_all(&mut self.wb);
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
            let (r1, c1, r2, c2) = self.sel_rect();
            let si = self.sheet_idx;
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
}
