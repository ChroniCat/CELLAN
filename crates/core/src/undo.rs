//! 撤销/重做：记录「改之前」和「改之后」，按动作成组回退。
//!
//! 不存整本工作簿快照——152 MB 的文件拷一份就废了。每次动作只记受影响的格子，
//! 一个动作里可能有上万格（整列粘贴），但每格只存两个 `Cell`（40 字节）+ 两个样式号。
//!
//! 协作场景：撤销时如果某格当前值已经不是「我改成的样子」，说明别人后来动过，
//! 跳过它——不拿旧值盖掉别人的新编辑。

#[path = "undo_structural_cells.rs"]
mod structural_cells;
#[path = "undo_move_refs.rs"]
mod move_refs;
#[path = "undo_room_links.rs"]
mod room_links;
pub use room_links::CarriedRoomStep;
pub use move_refs::{MoveReferences, PasteResults, ReportMove, has_row_gaps};
#[path = "undo_structural_history.rs"]
pub(crate) mod structural_history;
use crate::model::{Cell, CellRef, Sheet, Workbook};
use std::collections::HashSet;
#[path = "undo_references.rs"]
mod structure_refs;

/// 一格的前后状态
#[derive(Clone, Debug)]
pub struct CellDelta {
    /// Input declarations captured alongside formula text. Some operations only track formatting.
    pub dynamic: Option<(bool, bool)>,
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
    pub before: Cell,
    pub after: Cell,
    /// 样式号（StyleTable 里的索引，内容去重后稳定）
    pub before_style: u16,
    pub after_style: u16,
}

/// True when `(row, col)` lies inside an active non-zero dynamic spill footprint
/// (excluding its anchor) or a legacy CSE array rect (excluding its anchor).
fn sheet_has_live_spill_cover(sheet: &Sheet, row: u32, col: u32) -> bool {
    sheet.spill_shapes.iter().any(|(&anchor, &(h, w))| {
        h > 0
            && w > 0
            && (anchor.row != row || anchor.col != col)
            && row >= anchor.row
            && col >= anchor.col
            && row <= anchor.row.saturating_add(h - 1)
            && col <= anchor.col.saturating_add(w - 1)
    }) || sheet.arrays.iter().any(|&(anchor, (r1, c1, r2, c2))| {
        (anchor.row != row || anchor.col != col)
            && row >= r1
            && row <= r2
            && col >= c1
            && col <= c2
    })
}

/// True when `sheet` tracks dynamic `spill_shapes` and `(row, col)` is NOT covered by any
/// active non-zero spill footprint or legacy CSE array (e.g. its anchor became `(0, 0)` `#SPILL!`
/// in manual calculation mode).
fn sheet_spill_tail_is_orphaned(sheet: &Sheet, row: u32, col: u32) -> bool {
    !sheet.spill_shapes.is_empty() && !sheet_has_live_spill_cover(sheet, row, col)
}

impl CellDelta {
    fn can_replay(&self, sheet: &Sheet, redo: bool, guard: &mut impl FnMut(usize,u32,u32,&Cell) -> bool) -> bool {
        self.can_replay_with_spill(sheet, redo, false, guard)
    }

    fn can_replay_with_spill(
        &self,
        sheet: &Sheet,
        redo: bool,
        overwrote_spill: bool,
        guard: &mut impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> bool {
        let blank = Cell::default();
        let state = sheet.input_state(self.row, self.col);
        let (expected, style) = if redo { (&self.before,self.before_style) } else { (&self.after,self.after_style) };
        let (input_matches, guard_cell) = if state.is_spill_tail() {
            // Only a recorded Tx spill overwrite stores a cache in `before`.
            // A prior literal matching a newly generated value is a conflict.
            // On Redo of an overwritten spill tail, volatile anchors (e.g. RANDARRAY)
            // or intervening recalcs can produce a different spilled value; matching
            // spill-tail state (no formula, no rich text, matching style) suffices.
            let matches = !sheet.rich.contains_key(&(self.row, self.col))
                && sheet.style_of(self.row, self.col) == style
                && (expected.is_blank()
                    || (redo
                        && overwrote_spill
                        && expected.formula.is_none()
                        && sheet.formula_of(self.row, self.col).is_none()));
            (matches, &blank)
        } else if redo
            && overwrote_spill
            && expected.formula.is_none()
            && !sheet.rich.contains_key(&(self.row, self.col))
            && sheet.style_of(self.row, self.col) == style
            && state.input.as_deref().is_none_or(Cell::is_blank)
            && sheet_spill_tail_is_orphaned(sheet, self.row, self.col)
        {
            // Manual-calc Undo of a spill overwrite after `#SPILL!` leaves the cell blank
            // instead of resurrecting an orphan spilled value; allow Redo back to `after`.
            (true, &blank)
        } else {
            let current = state.input.as_deref().unwrap_or(&blank);
            (current.same_input(expected), current)
        };
        input_matches
            && self.dynamic.is_none_or(|(before, after)| {
                state.declared_dynamic == if redo { before } else { after }
            })
            && (self.before_style == self.after_style || sheet.style_of(self.row,self.col) == style)
            && guard(self.sheet,self.row,self.col,guard_cell)
    }

    fn replay(&self, sheet: &mut Sheet, redo: bool, style_changes: &mut Vec<(usize,u32,u32)>) {
        self.replay_with_spill(sheet, redo, None, false, style_changes);
    }

    fn replay_with_spill(
        &self,
        sheet: &mut Sheet,
        redo: bool,
        restore_spilled: Option<bool>,
        restore_inherited: bool,
        style_changes: &mut Vec<(usize, u32, u32)>,
    ) {
        let cell = if !self.before.same_input(&self.after) || restore_spilled == Some(false) {
            Some(if redo { self.after.clone() } else { self.before.clone() })
        } else {
            None
        };
        sheet.restore_cell_from_history(self.row, self.col, cell, restore_spilled);
        if self.before_style != self.after_style {
            if restore_inherited {
                sheet.set_explicit_style(self.row, self.col, None);
            } else {
                sheet.set_style(self.row, self.col, if redo { self.after_style } else { self.before_style });
            }
            style_changes.push((self.sheet, self.row, self.col));
        }
        if let Some((before, after)) = self.dynamic {
            sheet.set_dynamic_formula_declaration(self.row, self.col, if redo { after } else { before });
        }
    }
}

/// 整表快照（结构性改动用：删行之后没法靠「逐格回填」还原）
#[derive(Clone, Debug, Default)]
pub struct SheetSnapshot {
    pub sheet: usize,
    pub cells: Vec<(u32, u32, Cell, u16)>,
    declared_dynamic_formulas: crate::model::CellSet<CellRef>,
    pub merges: Vec<(u32, u32, u32, u32)>,
    pub notes: Vec<((u32, u32), crate::notes::Note)>,
    pub threads: Vec<((u32, u32), crate::notes::ThreadedComment)>,
}

pub fn snapshot_sheet(sheet: &Sheet, idx: usize) -> SheetSnapshot {
    SheetSnapshot {
        sheet: idx,
        declared_dynamic_formulas: sheet.declared_dynamic_formulas.clone(),
        cells: sheet
            .iter_views()
            .map(|(k, c)| {
                (
                    k.row,
                    k.col,
                    c.to_cell(),
                    sheet.explicit_style_of(k.row, k.col).unwrap_or(0),
                )
            })
            .collect(),
        merges: sheet.merges.to_vec(),
        notes: sheet.notes.iter().map(|(k, v)| ((k.row, k.col), v.clone())).collect(),
        threads: sheet.threads.iter().map(|(k, v)| ((k.row, k.col), v.clone())).collect(),
    }
}

pub fn restore_sheet(sheet: &mut Sheet, snap: &SheetSnapshot) {
    let old_keys: Vec<CellRef> = sheet.iter_views().map(|(k, _)| k).collect();
    let old_styles: Vec<CellRef> = sheet.styles.iter().map(|(k, _)| k).collect();
    sheet.clear();
    for k in old_keys {
        sheet.cleared.insert(k);
    }
    for k in old_styles {
        sheet.set_style(k.row, k.col, 0);
    }
    for (r, c, cell, st) in snap.cells.iter() {
        sheet.set(*r, *c, cell.clone());
        if *st != 0 {
            sheet.set_style(*r, *c, *st);
        }
    }
    sheet.merges = snap.merges.clone().into();
    sheet.declared_dynamic_formulas = snap.declared_dynamic_formulas.clone();
    sheet.merges_dirty = true;
    sheet.notes.clear();
    for &((r, c), ref n) in &snap.notes {
        sheet.notes.insert(CellRef::new(r, c), n.clone());
    }
    sheet.notes_dirty = true;
    sheet.threads.clear();
    for &((r, c), ref tc) in &snap.threads {
        sheet.threads.insert(CellRef::new(r, c), tc.clone());
    }
    sheet.threads_dirty = true;
}

/// 形状（文本框）改动的前后快照：文本框不在格子模型里，靠整组前后状态回退
#[derive(Clone, Debug)]
pub struct ShapeEdit {
    pub sheet: usize,
    pub before: Vec<crate::textbox::TextBox>,
    pub after: Vec<crate::textbox::TextBox>,
}

/// 图片改动的前后快照：图片不在格子模型里，整组前后状态回退
#[derive(Clone, Debug)]
pub struct PictureEdit {
    pub sheet: usize,
    pub before: Vec<crate::pic::Picture>,
    pub after: Vec<crate::pic::Picture>,
    pub chart_depths: Vec<(u64, usize, usize)>,
}

type MergeRect = (u32, u32, u32, u32);

/// 合并/取消合并：只记差异，不整表快照。撤销/重做按差异增删，
/// 因此动作之后别人新增的无关合并不会被旧的整表列表覆盖。
#[derive(Clone, Debug)]
pub struct MergeEdit {
    sheets: Vec<SheetMergeDiff>,
}

#[derive(Clone, Debug)]
struct SheetMergeDiff {
    sheet: usize,
    added: Vec<MergeRect>,
    removed: Vec<MergeRect>,
}

impl MergeEdit {
    pub fn added_rects_on_sheet(&self, sheet: usize) -> impl Iterator<Item = crate::transfer::Rect> + '_ {
        self.sheets.iter().filter(move |diff| diff.sheet == sheet)
            .flat_map(|diff| diff.added.iter().copied())
    }

    pub fn between(
        sheet: usize,
        before: &[MergeRect],
        after: &[MergeRect],
    ) -> Option<Self> {
        let previous: std::collections::HashSet<_> = before.iter().collect();
        let next: std::collections::HashSet<_> = after.iter().collect();
        let added: Vec<_> = after.iter().copied().filter(|r| !previous.contains(r)).collect();
        let removed: Vec<_> = before.iter().copied().filter(|r| !next.contains(r)).collect();
        (!added.is_empty() || !removed.is_empty()).then(|| Self {
            sheets: vec![SheetMergeDiff { sheet, added, removed }],
        })
    }

    /// Group diffs from distinct sheets into one reversible clipboard operation.
    pub fn join(edits: impl IntoIterator<Item = Self>) -> Option<Self> {
        let sheets: Vec<_> = edits.into_iter().flat_map(|edit| edit.sheets).collect();
        (!sheets.is_empty()).then_some(Self { sheets })
    }

    /// Iterate all added and removed merge rectangles with their sheet indices.
    pub fn iter_rects(&self) -> impl Iterator<Item = (usize, MergeRect)> + '_ {
        self.sheets.iter().flat_map(|s| {
            s.added
                .iter()
                .chain(s.removed.iter())
                .map(move |&r| (s.sheet, r))
        })
    }

    fn apply_to_owned_cells(
        &self,
        sheets: &mut [Sheet],
        deltas: &[CellDelta],
        guard: &mut impl FnMut(usize, u32, u32, &Cell) -> bool,
        forward: bool,
    ) -> Option<Vec<(usize, MergeRect, bool)>> {
        for d in deltas {
            if !d.can_replay(sheets.get(d.sheet)?, forward, guard) { return None; }
        }
        self.apply(sheets, forward)
    }

    /// Validate every affected sheet before installing any side of a cut.
    pub fn apply(&self, sheets: &mut [Sheet], forward: bool) -> Option<Vec<(usize, MergeRect, bool)>> {
        let mut plans = Vec::new();
        for diff in &self.sheets {
            let (add, remove) = if forward { (&diff.added, &diff.removed) } else { (&diff.removed, &diff.added) };
            let (next, changes) = plan_merge_diff(sheets.get(diff.sheet)?, add, remove)?;
            plans.push((diff.sheet, next, changes));
        }
        let mut applied = Vec::new();
        for (idx, next, changes) in plans {
            sheets[idx].merges = next;
            sheets[idx].merges_dirty = true;
            applied.extend(changes.into_iter().map(|(rect, on)| (idx, rect, on)));
        }
        Some(applied)
    }
}

fn rects_overlap(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

/// 规划一组合并差异。先完整校验再一次性替换列表：
/// 任意一个要恢复的合并与当前表里的合并相交，整组操作放弃（返回 None），
/// 调用方必须同时放弃同一动作的 CellDelta，保证结构和内容原子一致。
fn plan_merge_diff(
    sheet: &Sheet,
    add: &[(u32, u32, u32, u32)],
    remove: &[(u32, u32, u32, u32)],
) -> Option<(crate::merges::Merges, Vec<((u32, u32, u32, u32), bool)>)> {
    // Large multi-area pastes and their inverse must not repeatedly shift the
    // entire vector or compare every incoming block with every previous one.
    if add.len() + remove.len() > 32 {
        use std::collections::{HashMap, HashSet};
        let mut removals = HashMap::new();
        for &rect in remove {
            *removals.entry(rect).or_insert(0usize) += 1;
        }
        let mut next = Vec::with_capacity(sheet.merges.len() + add.len());
        for &rect in &sheet.merges {
            if let Some(count) = removals.get_mut(&rect)
                && *count > 0
            {
                *count -= 1;
            } else {
                next.push(rect);
            }
        }
        if removals.values().any(|&n| n != 0) {
            return None;
        }
        let kept = next.len();
        if !add.is_empty() {
            let mut seen: HashSet<_> = next.iter().copied().collect();
            next.extend(add.iter().copied().filter(|&rect| seen.insert(rect)));
            let incoming = &next[kept..];
            if incoming.is_empty() && remove.is_empty() {
                return Some((sheet.merges.clone(), Vec::new()));
            }
            // A legacy document can already contain unrelated overlapping
            // blocks. Only in that case fall back to checking the additions.
            if !incoming.is_empty() && !crate::merges::are_disjoint(&next) {
                if crate::merges::are_disjoint(&next[..kept])
                    || !crate::merges::are_disjoint(incoming)
                    || next[..kept].iter().any(|&(a, b, c, d)| a > c || b > d)
                    || crate::merges::groups_overlap(
                        next[..kept].iter().copied(), incoming.iter().copied(),
                    )
                {
                    return None;
                }
            }
        }
        let changed = remove.iter().map(|&r| (r, false))
            .chain(next[kept..].iter().map(|&r| (r, true))).collect();
        return Some((next.into(), changed));
    }
    let mut next = sheet.merges.clone();
    let mut changed = Vec::new();
    for r in remove {
        let pos = next.iter().position(|m| m == r)?;
        next.remove(pos);
        changed.push((*r, false));
    }
    for r in add {
        if next.iter().any(|m| m == r) {
            continue;
        }
        if next.iter().any(|m| rects_overlap(*m, *r)) {
            return None;
        }
        next.push(*r);
        changed.push((*r, true));
    }
    Some((next, changed))
}

/// 一个可撤销的动作
#[derive(Clone, Debug)]
pub struct Action {
    pub label: String,
    pub deltas: Vec<CellDelta>,
    /// 动作发生前，选区/活动格在哪（撤销后把用户送回现场）
    pub focus: (usize, u32, u32),
    /// 结构性改动：整表前后快照（表太大时留空，表示不可撤销）
    pub snap_before: Option<SheetSnapshot>,
    pub snap_after: Option<SheetSnapshot>,
    /// 这个动作是谁做的（协作站点号）；0 表示单人/未知
    pub by_site: u32,
    /// 形状（文本框）改动；None = 普通格子动作
    pub shapes: Option<ShapeEdit>,
    /// 图片改动（插入/移动/缩放/删除）；None = 不涉及图片
    pub pictures: Option<PictureEdit>,
    /// 合并状态改动；None = 不涉及合并
    pub merges: Option<MergeEdit>,
    /// 刷新外部数据时的源尺寸（前, 后）：撤销/重做要一并还原，否则范围记录漂移
    pub refresh_sizes: Option<(Vec<(String, u32, u32)>, Vec<(String, u32, u32)>)>,
}

impl Action {
    pub fn len(&self) -> usize {
        self.deltas
            .len()
            .max(
                self.snap_before
                    .as_ref()
                    .map(|s| s.cells.len())
                    .unwrap_or(0),
            )
            .max(if self.shapes.is_some() { 1 } else { 0 })
            .max(if self.pictures.is_some() { 1 } else { 0 })
            .max(if self.merges.is_some() { 1 } else { 0 })
            .max(usize::from(self.refresh_sizes.is_some()))
    }

    pub fn is_empty(&self) -> bool {
        self.deltas.is_empty()
            && self.snap_before.is_none()
            && self.shapes.is_none()
            && self.pictures.is_none()
            && self.merges.is_none()
            && self.refresh_sizes.is_none()
    }
}

#[derive(Default)]
struct TrackedEntries {
    entries: Vec<Entry>,
    rev: u64,
}

impl TrackedEntries {
    #[inline]
    fn rev(&self) -> u64 {
        self.rev
    }

    #[inline]
    fn as_mut_vec(&mut self) -> &mut Vec<Entry> {
        self.rev = self.rev.wrapping_add(1);
        &mut self.entries
    }

    #[inline]
    fn push(&mut self, entry: Entry) {
        self.as_mut_vec().push(entry);
    }

    #[inline]
    fn pop(&mut self) -> Option<Entry> {
        self.as_mut_vec().pop()
    }

    #[inline]
    fn clear(&mut self) {
        if !self.entries.is_empty() {
            self.as_mut_vec().clear();
        }
    }
}

impl std::ops::Deref for TrackedEntries {
    type Target = [Entry];

    #[inline]
    fn deref(&self) -> &[Entry] {
        &self.entries
    }
}

impl std::ops::DerefMut for TrackedEntries {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Entry] {
        self.rev = self.rev.wrapping_add(1);
        &mut self.entries
    }
}

pub struct UndoStack {
    done: TrackedEntries,
    undone: Vec<Entry>,
    pending_local_redo: Option<Box<PendingLocalRedo>>,
    pending_compaction: bool,
    /// 最多保留多少步
    pub limit: usize,
    /// 我是谁（协作站点号）；0 表示单人。撤销只退自己的动作
    pub site: u32,
    /// 最近一次 MetaEdit 撤销/重做产出的协作元数据广播载荷
    last_meta_sync: Vec<(usize, crate::sync::SheetMetaKind)>,
    /// 最近一次撤销/重做涉及定义名称等需触发重算的簿级变更
    last_needs_recalc: bool,
    /// 最近一次撤销/重做变更了 `wb.links`（如撤销/重做断开外部链接），宿主须重置链接跟踪状态
    last_external_links_changed: bool,
    /// 最近一次 MetaEdit 筛选撤销/重做是否已显式恢复 `in_place_advanced_filter`
    last_filter_adv_explicit: bool,
    /// 最近一次撤销/重做因原子冲突被整体拒绝并保留在原栈上
    last_atomic_refused: bool,
    /// Steps ever added to `done` of this stack. See [`Self::recorded_steps`].
    recorded_steps: u64,
}

/// 撤销/重做实际改了哪些格子
pub struct Applied {
    /// 每个表里被改动的格子（用于重算与协作广播）
    pub touched: Vec<(usize, u32, u32)>,
    /// Cell deltas that actually changed a format and must broadcast it to peers.
    pub style_changes: Vec<(usize, u32, u32)>,
    pub label: String,
    pub focus: (usize, u32, u32),
    /// 因为别人改过而跳过的格子数
    pub skipped: usize,
    /// Structural restoration changes coordinates and references across sheets.
    /// Rebuild dependencies and recalculate the workbook after applying it.
    pub structural: bool,
    /// True when grid coordinates or sheet indices changed (structural, sheet-tab,
    /// or sparse partial cell-shift replay).
    pub coord_changed: bool,
    /// 撤销/重做后要写回的外源源尺寸（名字, 行, 列）
    pub refresh_sizes: Option<Vec<(String, u32, u32)>>,
    /// 撤销/重做实际发生的合并结构变化：(表, 矩形, 是否新增)
    pub merge_changes: Vec<(usize, (u32, u32, u32, u32), bool)>,
    /// 合并结构与当前表冲突，整个动作（含 CellDelta）未应用
    pub merge_conflict: bool,
    /// Exact changed cell count when offline CoW fast-swap caps `touched` to a 2,001-cell sentinel.
    total_touched: usize,
    /// Exact `(sheet, changed_cell_value_or_formula_journal)` populated by offline CoW fast-swap so
    /// undo/redo can run incremental recalculation instead of throwing away the dependency graph.
    pub recalc_journal: Option<(usize, crate::model::CellJournal)>,
    /// True when this undo/redo step ONLY changed formatting (cell styles and/or row/col axis
    /// styles), with no cell value, formula, spill, dynamic declaration, merge, annotation, or
    /// structural changes. Callers can skip recalculation when `!wb.precision_as_displayed`.
    pub style_only: bool,
}

/// Format-only coordinates for the next history replay. Reuse CoW masks for
/// large single-sheet actions, and build compact per-sheet masks for deltas.
#[derive(Default)]
pub struct ReplayStyles {
    styles: std::collections::HashMap<usize, crate::model::CellJournal>,
    inputs: std::collections::HashMap<usize, crate::model::CellJournal>,
}

impl ReplayStyles {
    pub fn is_empty(&self) -> bool {
        self.styles.values().all(crate::model::CellJournal::is_empty)
    }

    pub fn contains(&self, &(si, row, col): &(usize, u32, u32)) -> bool {
        let key = CellRef::new(row, col);
        self.styles.get(&si).is_some_and(|mask| mask.contains(&key))
            && !self.inputs.get(&si).is_some_and(|mask| mask.contains(&key))
    }
}

impl Applied {
    /// Total number of cells changed by this undo/redo step (exact even when `touched` is capped in offline CoW fast-swap).
    #[inline]
    pub fn touched_count(&self) -> usize {
        self.total_touched.max(self.touched.len())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BudgetAnchor {
    DoneTop,
    UndoneTop,
}

const HISTORY_PAYLOAD_BUDGET: usize = 256 * 1024 * 1024;

static NEXT_ENTRY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static NEXT_GROUP: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

fn next_group_id_raw() -> u32 {
    loop {
        let id = NEXT_GROUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// Single row height delta (with auto-height ownership tracking) attached to a cell/style undo entry
/// so Wrap Text / editing / pasting undoes both content/style and automatic row-height adjustment in one step.
#[derive(Clone, Debug, PartialEq)]
pub struct RowHeightChange {
    pub row: u32,
    pub before: Option<f32>,
    pub after: Option<f32>,
    pub before_auto: bool,
    pub after_auto: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct RowHeightSidecar {
    sheet: usize,
    sheet_id: u64,
    changes: Vec<RowHeightChange>,
    hidden_rows_user: Vec<(u32, bool, bool)>,
}

struct EntryStamp {
    added_images: Option<Box<crate::cell_images::Assets>>,
    link_source: Option<Box<crate::external::Source>>,
    move_refs: Option<Box<MoveReferences>>,
    row_heights: Option<Box<RowHeightSidecar>>,
    sort_created: Option<u64>,
    sort_replay: Option<(u64, bool, Option<u64>)>,
    recalc_filter_on_undo: bool,
    group_id: u32,
    id: u64,
    payload_bytes: usize,
}

fn next_entry(payload_bytes: usize) -> EntryStamp {
    EntryStamp { added_images: None, link_source: None, move_refs: None, row_heights: None, sort_created: None, sort_replay: None, recalc_filter_on_undo: false, group_id: 0, id: NEXT_ENTRY.fetch_add(1, std::sync::atomic::Ordering::Relaxed), payload_bytes }
}

impl EntryStamp {
    fn link_matches(&self, wb: &Workbook, redo: bool) -> bool {
        self.link_source.as_deref().is_none_or(|src| {
            wb.sources.iter().find(|s| s.name == src.name) == if redo { None } else { Some(src) }
        })
    }

    fn replay_image(&self, wb: &mut Workbook, redo: bool) {
        let Some(images) = self.added_images.as_deref() else { return };
        if redo {
            for (id, asset) in images {
                wb.retired_cell_images.remove(id);
                wb.cell_images.insert(id.clone(), asset.clone());
                wb.cell_image_catalog.insert(id.clone());
            }
        } else {
            // Resolve surviving references once for the entire operation.
            crate::cell_images::undo_image_additions(wb, images.keys().cloned());
        }
    }

    fn replay_link(&self, wb: &mut Workbook, redo: bool) {
        if let Some(src) = self.link_source.as_deref() {
            if redo {
                wb.sources.push(src.clone());
            } else {
                wb.sources.retain(|s| s.name != src.name);
            }
        }
    }

    fn replay_row_heights(
        &self,
        wb: &mut Workbook,
        redo: bool,
    ) -> Vec<(usize, crate::sync::SheetMetaKind)> {
        let mut syncs = Vec::new();
        let Some(sidecar) = self.row_heights.as_deref() else {
            return syncs;
        };
        let Some(sh) = wb.sheets.get_mut(sidecar.sheet) else {
            return syncs;
        };
        if sh.identity != sidecar.sheet_id {
            return syncs;
        }
        if sh
            .protection
            .as_ref()
            .is_some_and(|p| !p.can(crate::protection::ProtOp::FormatRows))
        {
            return syncs;
        }
        let mut dirty = false;
        if !sidecar.changes.is_empty() {
            let def = sh.rows.default_size();
            let mut items = Vec::with_capacity(sidecar.changes.len());
            for ch in &sidecar.changes {
                let target = if redo { ch.after } else { ch.before };
                let h = target.unwrap_or(def);
                items.push((ch.row, h));
            }
            sh.rows.set_many(items.iter().copied());
            let mut wire_items = Vec::with_capacity(sidecar.changes.len());
            for (ch, &(row, h)) in sidecar.changes.iter().zip(items.iter()) {
                let target_auto = if redo { ch.after_auto } else { ch.before_auto };
                let is_auto = target_auto && sh.rows.custom_size_at(row).is_some();
                if is_auto {
                    sh.auto_row_heights.insert(row);
                } else {
                    sh.auto_row_heights.remove(&row);
                }
                wire_items.push((row, h, is_auto));
            }
            dirty = true;
            syncs.push((
                sidecar.sheet,
                crate::sync::SheetMetaKind::RowHeightsAuto(wire_items),
            ));
        }
        if !sidecar.hidden_rows_user.is_empty() {
            let mut items = Vec::with_capacity(sidecar.hidden_rows_user.len());
            for &(row, before, after) in &sidecar.hidden_rows_user {
                let hide = if redo { after } else { before };
                if hide {
                    sh.hidden_rows_user.insert(row);
                } else {
                    sh.hidden_rows_user.remove(&row);
                }
                items.push((row, hide));
            }
            dirty = true;
            syncs.push((sidecar.sheet, crate::sync::SheetMetaKind::HiddenRows(items)));
        }
        if dirty {
            sh.layout_dirty = true;
            sh.bump_display_style_revision();
        }
        syncs
    }
}

pub(crate) fn cell_heap_bytes(cell: &Cell) -> usize {
    cell.formula.as_deref().map_or(0, str::len) + match &cell.value {
        crate::Value::Text(text) => text.len(),
        _ => 0,
    }
}

/// Shared sink abstraction so `ArcHeapCounter` and `LocalArcSet` share identical
/// zero-materialization `ColSlab` / `ValueSlab` / `MixedSlab` / `SharedFormulaSlab` accounting.
trait ArcSink {
    fn add_ptr_len(&mut self, ptr: usize, len: usize);

    #[inline]
    fn add_arc_impl(&mut self, s: &std::sync::Arc<str>) {
        let len = s.len();
        if len == 0 {
            return;
        }
        self.add_ptr_len(std::sync::Arc::as_ptr(s) as *const u8 as usize, len);
    }

    #[inline]
    fn add_text_impl(&mut self, text: &crate::model::CellText) {
        self.add_arc_impl(text);
        if let Some(units) = text.unpaired_units()
            && !units.is_empty()
        {
            self.add_ptr_len(units.as_ptr() as usize, std::mem::size_of_val(units));
        }
    }

    #[inline]
    fn add_value_impl(&mut self, value: &crate::model::Value) {
        if let crate::model::Value::Text(text) = value {
            self.add_text_impl(text);
        }
    }

    #[inline]
    fn add_cell_impl(&mut self, cell: &Cell) {
        if let Some(ref f) = cell.formula {
            self.add_arc_impl(f);
        }
        self.add_value_impl(&cell.value);
    }

    #[inline]
    fn add_template_impl(&mut self, tpl: &std::sync::Arc<crate::refs::SharedFormulaTemplate>) {
        let ptr = std::sync::Arc::as_ptr(tpl) as usize;
        self.add_ptr_len(ptr, tpl.payload_bytes());
    }

    fn add_value_slab_impl(&mut self, vs: &crate::store::ValueSlab) {
        match &vs.repr {
            crate::store::ValueSlabRepr::Dict { dict, .. } => {
                for v in dict.iter().skip(1) {
                    self.add_value_impl(v);
                }
            }
            crate::store::ValueSlabRepr::NumericWithExceptions(ex) => {
                for (_, v) in &ex.exceptions {
                    self.add_value_impl(v);
                }
            }
            crate::store::ValueSlabRepr::Sparse(vals)
            | crate::store::ValueSlabRepr::Dense(vals) => {
                for v in vals {
                    self.add_value_impl(v);
                }
            }
        }
    }

    fn add_value_slab_masked_impl(&mut self, vs: &crate::store::ValueSlab, mask: &[u64; 4]) {
        match &vs.repr {
            crate::store::ValueSlabRepr::Dict { codes, dict } => {
                let mut used = [0u64; 4];
                for w in 0..4usize {
                    let mut bits = mask[w] & vs.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let ro = w * 64 + tz;
                        if let Some(&code) = codes.get(ro)
                            && code != 0
                        {
                            used[(code as usize) / 64] |= 1u64 << ((code as usize) % 64);
                        }
                    }
                }
                for w in 0..4usize {
                    let mut bits = used[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if let Some(v) = dict.get(w * 64 + tz) {
                            self.add_value_impl(v);
                        }
                    }
                }
            }
            crate::store::ValueSlabRepr::NumericWithExceptions(ex) => {
                for &(ro, ref v) in &ex.exceptions {
                    let r = ro as usize;
                    if (mask[r / 64] & (1u64 << (r % 64))) != 0 {
                        self.add_value_impl(v);
                    }
                }
            }
            crate::store::ValueSlabRepr::Sparse(_) => {
                for w in 0..4usize {
                    let mut bits = mask[w] & vs.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if let Some(crate::store::CellView::Value(v)) = vs.get_view(w * 64 + tz) {
                            self.add_value_impl(v);
                        }
                    }
                }
            }
            crate::store::ValueSlabRepr::Dense(vals) => {
                for w in 0..4usize {
                    let mut bits = mask[w] & vs.present[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if let Some(v) = vals.get(w * 64 + tz) {
                            self.add_value_impl(v);
                        }
                    }
                }
            }
        }
    }

    fn add_shared_slab_impl(&mut self, sh: &crate::store::SharedFormulaSlab) {
        for run in &sh.runs {
            self.add_template_impl(&run.template);
        }
        if let crate::store::SharedCachedValues::Values(vs) = &sh.values {
            self.add_value_slab_impl(vs);
        }
        for (_, cell) in &sh.overrides {
            self.add_cell_impl(cell);
        }
        if let Some(cache) = sh.materialized_formula_cache() {
            for slot in cache {
                if let Some(arc) = slot.get() {
                    self.add_arc_impl(arc);
                }
            }
        }
    }

    fn add_shared_slab_masked_impl(
        &mut self,
        sh: &crate::store::SharedFormulaSlab,
        mask: &[u64; 4],
    ) {
        for run in &sh.runs {
            if (0..4).any(|w| (run.mask[w] & mask[w]) != 0) {
                self.add_template_impl(&run.template);
            }
        }
        if let crate::store::SharedCachedValues::Values(vs) = &sh.values {
            self.add_value_slab_masked_impl(vs, mask);
        }
        for &(ro, ref cell) in &sh.overrides {
            let r = ro as usize;
            if (mask[r / 64] & (1u64 << (r % 64))) != 0 {
                self.add_cell_impl(cell);
            }
        }
        if let Some(cache) = sh.materialized_formula_cache() {
            for w in 0..4usize {
                let mut bits = mask[w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    if let Some(arc) = cache.get(w * 64 + tz).and_then(|s| s.get()) {
                        self.add_arc_impl(arc);
                    }
                }
            }
        }
    }

    fn add_slab_impl(&mut self, slab: &crate::store::ColSlab) {
        match slab {
            crate::store::ColSlab::Numbers(_) => {}
            crate::store::ColSlab::Values(vs) => self.add_value_slab_impl(vs),
            crate::store::ColSlab::Mixed(ms) => match &ms.repr {
                crate::store::MixedSlabRepr::Sparse(cells)
                | crate::store::MixedSlabRepr::Dense(cells) => {
                    for c in cells {
                        self.add_cell_impl(c);
                    }
                }
                crate::store::MixedSlabRepr::NumericWithExceptions(ex) => {
                    for (_, c) in &ex.exceptions {
                        self.add_cell_impl(c);
                    }
                }
                crate::store::MixedSlabRepr::Shared(sh) => self.add_shared_slab_impl(sh),
            },
        }
    }

    fn add_slab_masked_impl(&mut self, slab: &crate::store::ColSlab, mask: &[u64; 4]) {
        match slab {
            crate::store::ColSlab::Numbers(_) => {}
            crate::store::ColSlab::Values(vs) => self.add_value_slab_masked_impl(vs, mask),
            crate::store::ColSlab::Mixed(ms) => match &ms.repr {
                crate::store::MixedSlabRepr::Sparse(_) => {
                    for w in 0..4usize {
                        let mut bits = mask[w] & ms.present[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            if let Some(crate::store::CellView::Cell(c)) = ms.get_view(w * 64 + tz)
                            {
                                self.add_cell_impl(c);
                            }
                        }
                    }
                }
                crate::store::MixedSlabRepr::Dense(cells) => {
                    for w in 0..4usize {
                        let mut bits = mask[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            if let Some(c) = cells.get(w * 64 + tz) {
                                self.add_cell_impl(c);
                            }
                        }
                    }
                }
                crate::store::MixedSlabRepr::NumericWithExceptions(ex) => {
                    for &(ro, ref c) in &ex.exceptions {
                        let r = ro as usize;
                        if (mask[r / 64] & (1u64 << (r % 64))) != 0 {
                            self.add_cell_impl(c);
                        }
                    }
                }
                crate::store::MixedSlabRepr::Shared(sh) => {
                    self.add_shared_slab_masked_impl(sh, mask)
                }
            },
        }
    }
}

/// Pointer-deduplicated heap-byte accumulator for shared `Arc<str>` formulas,
/// `Arc<SharedFormulaTemplate>` templates, and `CellText` strings inside an undo entry,
/// preventing `N×` / `2×` overbilling on repeated or unchanged shared strings,
/// deduplicating `DictText` slabs by unique dictionary entries, and accounting
/// `SharedFormulaSlab` with zero `formula_cache` materialization.
#[derive(Default)]
pub(crate) struct ArcHeapCounter {
    seen: crate::sort_filter::FxHashSet<usize>,
    last_ptr: usize,
    bytes: usize,
}

impl ArcSink for ArcHeapCounter {
    #[inline]
    fn add_ptr_len(&mut self, ptr: usize, len: usize) {
        ArcHeapCounter::add_ptr_len(self, ptr, len);
    }
}

impl ArcHeapCounter {
    #[inline]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    #[inline]
    pub(crate) fn add_ptr_len(&mut self, ptr: usize, len: usize) {
        if len == 0 || ptr == self.last_ptr {
            return;
        }
        self.last_ptr = ptr;
        if self.seen.insert(ptr) {
            self.bytes = self.bytes.saturating_add(len);
        }
    }

    #[inline]
    pub(crate) fn add_arc(&mut self, s: &std::sync::Arc<str>) {
        self.add_arc_impl(s);
    }

    #[inline]
    pub(crate) fn add_text(&mut self, text: &crate::model::CellText) {
        self.add_text_impl(text);
    }

    #[inline]
    pub(crate) fn add_value(&mut self, value: &crate::model::Value) {
        self.add_value_impl(value);
    }

    #[inline]
    pub(crate) fn add_cell(&mut self, cell: &Cell) {
        self.add_cell_impl(cell);
    }

    #[inline]
    pub(crate) fn add_cell_pair(&mut self, before: &Cell, after: &Cell) {
        match (&before.formula, &after.formula) {
            (Some(bf), Some(af)) if std::sync::Arc::ptr_eq(bf, af) => {
                self.add_arc(bf);
            }
            _ => {
                if let Some(ref bf) = before.formula {
                    self.add_arc(bf);
                }
                if let Some(ref af) = after.formula {
                    self.add_arc(af);
                }
            }
        }
        match (&before.value, &after.value) {
            (crate::model::Value::Text(bt), crate::model::Value::Text(at))
                if bt.shares_storage(at) =>
            {
                self.add_text(bt);
            }
            _ => {
                self.add_value(&before.value);
                self.add_value(&after.value);
            }
        }
    }

    /// Account unique heap strings/templates in a single `ColSlab` (O(1) skip for `Numbers`,
    /// O(unique dict entries) for `DictText`, O(exceptions) for `NumericWithExceptions`,
    /// and zero-materialization template-deduped accounting for `SharedFormulaSlab`).
    fn add_slab(&mut self, slab: &crate::store::ColSlab) {
        self.add_slab_impl(slab);
    }

    /// Account unique heap strings/templates for rows selected by `mask` in `slab`
    /// without materializing `SharedFormulaSlab::formula_cache` or `dense_cache`.
    fn add_slab_masked(&mut self, slab: &crate::store::ColSlab, mask: &[u64; 4]) {
        self.add_slab_masked_impl(slab, mask);
    }

    /// Account unique heap strings/templates across changed cells in `before` and `after` stores.
    fn add_store_diff(
        &mut self,
        before: &crate::store::Store,
        after: &crate::store::Store,
        cell_mask: &crate::model::CellJournal,
    ) {
        for (&(pi, col), &mask) in cell_mask.page_masks() {
            let a_slab = before.page(pi).and_then(|p| p.cols.get(col));
            let b_slab = after.page(pi).and_then(|p| p.cols.get(col));
            if a_slab.is_none_or(|s| s.is_numbers()) && b_slab.is_none_or(|s| s.is_numbers()) {
                continue;
            }
            if let Some(a) = a_slab {
                self.add_slab_masked(a, &mask);
            }
            if let Some(b) = b_slab
                && !a_slab.is_some_and(|a| std::sync::Arc::ptr_eq(a, b))
            {
                self.add_slab_masked(b, &mask);
            }
        }
    }
}

/// Worker-local pointer deduplicator for parallel slab builders; exports compact `(ptr, len)`
/// pairs for lock-free final cross-worker deduplication into [`ArcHeapCounter`].
#[derive(Default)]
struct LocalArcSet {
    seen: crate::sort_filter::FxHashSet<usize>,
    last_ptr: usize,
    entries: Vec<(usize, usize)>,
}

impl ArcSink for LocalArcSet {
    #[inline]
    fn add_ptr_len(&mut self, ptr: usize, len: usize) {
        LocalArcSet::add_ptr_len(self, ptr, len);
    }
}

impl LocalArcSet {
    #[inline]
    fn add_ptr_len(&mut self, ptr: usize, len: usize) {
        if len == 0 || ptr == self.last_ptr {
            return;
        }
        self.last_ptr = ptr;
        if self.seen.insert(ptr) {
            self.entries.push((ptr, len));
        }
    }

    fn add_slab(&mut self, slab: &crate::store::ColSlab) {
        self.add_slab_impl(slab);
    }
}

struct PrecompressedReplacement {
    cow: Box<CowBatchAction>,
    bytes: usize,
    captured_spilled: Vec<(usize, crate::model::CellSet<CellRef>)>,
}

/// Includes the retained heap size, which can be measured on a worker.
pub struct PreparedAction(Action, usize, Option<PrecompressedReplacement>, Vec<ArrayEdit>);

impl PreparedAction {
    /// Attach CSE array-registry edits cleared by this replacement batch so they
    /// commit through the existing `push_prepared_replacement_with_notes` entry point.
    pub fn set_arrays(&mut self, arrays: Vec<ArrayEdit>) {
        self.3 = arrays;
    }
    /// Build the large undo journal alongside the staged replacement without a `before` snapshot.
    /// Retain deltas until commit so late conflicts can still be removed exactly.
    pub fn precompress_replacement(&mut self) {
        self.precompress_replacement_inner(None);
    }

    /// Build the large single-sheet or multi-sheet undo journal (including spill tail style
    /// guards) off-thread alongside the staged replacement.
    pub fn precompress_replacement_with_before(&mut self, before: &Workbook) {
        self.precompress_replacement_inner(Some(before));
    }

    /// Whether a background CoW undo snapshot has already been prepared for fast commit.
    pub fn has_precompressed(&self) -> bool {
        self.2.is_some()
    }

    fn precompress_replacement_inner(&mut self, before: Option<&Workbook>) {
        self.2 = CowBatchAction::precompress_from_action(&self.0, before);
    }

    /// Remove late replacement conflicts from a coordinate-sorted journal.
    /// Look up every index before swap-removing so surviving order is irrelevant.
    pub fn skip_sorted_cells(&mut self, conflicts: &[(usize,u32,u32)]) -> &[CellDelta] {
        // The compact masks cover the original set. Never replay a rejected cell.
        self.2 = None;
        let deltas = &mut self.0.deltas;
        let mut indices: Vec<_> = conflicts.iter().filter_map(|key|
            deltas.binary_search_by_key(key, |d| (d.sheet,d.row,d.col)).ok()).collect();
        indices.sort_unstable();
        indices.dedup();
        if !indices.is_empty() {
            for i in indices.into_iter().rev() {
                deltas.swap_remove(i);
            }
            if let Some(d) = deltas.first() { self.0.focus = (d.sheet,d.row,d.col); }
            self.1 = self.0.payload_bytes();
        } else if let Some(d) = deltas.first() {
            self.0.focus = (d.sheet,d.row,d.col);
        }
        &self.0.deltas
    }
}

impl Action {
    pub fn prepare(self) -> PreparedAction {
        let bytes = self.payload_bytes();
        PreparedAction(self, bytes, None, Vec::new())
    }

    fn payload_bytes(&self) -> usize {
        let mut arcs = ArcHeapCounter::default();
        for d in &self.deltas {
            arcs.add_cell_pair(&d.before, &d.after);
        }
        let mut bytes = self.deltas.capacity() * std::mem::size_of::<CellDelta>();
        for snap in [&self.snap_before, &self.snap_after].into_iter().flatten() {
            bytes += std::mem::size_of_val(snap.cells.as_slice()) + std::mem::size_of_val(snap.merges.as_slice());
            for (_, _, cell, _) in &snap.cells {
                arcs.add_cell(cell);
            }
        }
        bytes += arcs.bytes();
        if let Some(edit) = &self.merges {
            bytes += edit.sheets.iter().map(|s| std::mem::size_of_val(s.added.as_slice())
                + std::mem::size_of_val(s.removed.as_slice())).sum::<usize>();
        }
        if let Some(edit) = &self.pictures {
            bytes += edit.before.iter().chain(&edit.after).map(|p|
                std::mem::size_of_val(p) + p.data.as_ref().map_or(0, |data| data.len())).sum::<usize>();
        }
        if let Some(edit) = &self.shapes {
            bytes += edit.before.iter().chain(&edit.after).map(|shape|
                std::mem::size_of_val(shape) + shape.text.len() + shape.name.len()).sum::<usize>();
        }
        if let Some((before, after)) = &self.refresh_sizes {
            bytes += (before.capacity() + after.capacity()) * std::mem::size_of::<(String, u32, u32)>()
                + before.iter().chain(after).map(|(s, _, _)| s.capacity()).sum::<usize>();
        }
        bytes
    }
}


pub type VmChange = (usize, (u32, u32), Option<u32>, Option<u32>);

/// Only an explicit history entry can restore native cell metadata. The
/// numeric id is scoped to this workbook, not to the displayed error text.
fn vm_conflicts(
    vm: &[VmChange], sheets: &[Sheet], redo: bool,
) -> HashSet<(usize, (u32, u32))> {
    vm.iter().filter_map(|&(si, pos, before, after)| {
        let expected = if redo { before } else { after };
        let key = CellRef::new(pos.0, pos.1);
        sheets.get(si).is_none_or(|sh| sh.rich_vm.get(&key).copied() != expected)
            .then_some((si, pos))
    }).collect()
}

/// 多表批注与线程会话变更记录：可附着在单元格批量动作（复制/剪切/清除/排序/拖动）上，
/// 与 `CellDelta` 同步单步原子撤销/重做，并自动产出协作广播载荷。
#[derive(Clone, Debug, Default)]
pub struct NoteUndoEdit {
    pub rich: Vec<(usize, (u32,u32), Option<Vec<crate::richtext::RichRun>>, Option<Vec<crate::richtext::RichRun>>)>,
    /// Pictures placed in cells (`Sheet::rich_vm`) that a sort or bulk edit moved.
    pub vm: Vec<VmChange>,
    pub links: Vec<crate::hyperlinks::LinkChange>,
    pub notes: Vec<(usize, (u32, u32), Option<crate::notes::Note>, Option<crate::notes::Note>)>,
    pub threads: Vec<(
        usize,
        (u32, u32),
        Option<crate::notes::ThreadedComment>,
        Option<crate::notes::ThreadedComment>,
    )>,
}

impl NoteUndoEdit {
    /// Ordinary input writes can detach a binding but cannot create one.
    /// Keep the sparse preimage for changed positions only.
    pub fn capture_vm(sh: &Sheet, si: usize, coords: &[(u32, u32)]) -> Vec<VmChange> {
        if sh.rich_vm.is_empty() { return Vec::new(); }
        coords.iter().filter_map(|&(r, c)| Self::vm_before(sh, si, r, c)).collect()
    }

    pub fn vm_before(sh: &Sheet, si: usize, r: u32, c: u32) -> Option<VmChange> {
        if sh.rich_vm.is_empty() { return None; }
        let &vm = sh.rich_vm.get(&CellRef::new(r, c))?;
        Some((si, (r, c), Some(vm), None))
    }

    /// Finish only the captured bindings. Later edits to other cells must not
    /// participate in this undo record, even if their error values are equal.
    pub fn finish_vm_in(mut captured: Vec<VmChange>, wb: &Workbook) -> Vec<VmChange> {
        captured.retain_mut(|(si, (r, c), old, new)| {
            let Some(sh) = wb.sheets.get(*si) else { return false };
            *new = sh.rich_vm.get(&CellRef::new(*r, *c)).copied();
            old != new
        });
        captured
    }

    pub fn finish_vm(mut captured: Vec<VmChange>, sh: &Sheet) -> Vec<VmChange> {
        captured.retain_mut(|(_, (r, c), old, new)| {
            *new = sh.rich_vm.get(&CellRef::new(*r, *c)).copied();
            old != new
        });
        captured
    }

    fn exclude_skipped_vm(
        &mut self, deltas: &[CellDelta], skipped: &HashSet<usize>,
        conflicts: &HashSet<(usize, (u32, u32))>,
    ) {
        if self.vm.is_empty() || (skipped.is_empty() && conflicts.is_empty()) { return; }
        let rejected: HashSet<_> = skipped.iter().map(|&i| {
            let d = &deltas[i];
            (d.sheet, (d.row, d.col))
        }).collect();
        self.vm.retain(|&(s, pos, ..)| {
            !rejected.contains(&(s, pos)) && !conflicts.contains(&(s, pos))
        });
    }

    pub fn is_empty(&self) -> bool {
        self.notes.is_empty() && self.threads.is_empty() && self.links.is_empty() && self.rich.is_empty()
            && self.vm.is_empty()
    }

    pub(crate) fn all_on_sheet(&self, sheet: usize) -> bool {
        self.vm.iter().all(|&(si, ..)| si == sheet) &&
        self.rich.iter().all(|&(si, ..)| si == sheet)
            && self.links.iter().all(|&(si, ..)| si == sheet)
            && self.notes.iter().all(|&(si, ..)| si == sheet)
            && self.threads.iter().all(|&(si, ..)| si == sheet)
    }

    pub fn payload_bytes(&self) -> usize {
        let note_b: usize = self
            .notes
            .iter()
            .map(|(_, _, b, a)| {
                std::mem::size_of::<(usize, (u32, u32), Option<crate::notes::Note>, Option<crate::notes::Note>)>()
                    + b.as_ref().map_or(0, |n| n.text.len() + n.author.len())
                    + a.as_ref().map_or(0, |n| n.text.len() + n.author.len())
            })
            .sum();
        let thread_b: usize = self
            .threads
            .iter()
            .map(|(_, _, b, a)| {
                let sz = |opt: &Option<crate::notes::ThreadedComment>| -> usize {
                    opt.as_ref().map_or(0, |tc| {
                        tc.entries
                            .iter()
                            .map(|e| e.id.len() + e.author.len() + e.timestamp.len() + e.text.len() + 96)
                            .sum()
                    })
                };
                64 + sz(b) + sz(a)
            })
            .sum();
        let links_b = self.links.iter().map(|(_, _, b, a)| {
            std::mem::size_of::<crate::hyperlinks::LinkChange>() + b.iter().chain(a).map(|l| {
                l.target.len() + l.location.len() + l.tooltip.len()
                    + l.attributes.iter().map(|(k,v)| k.len()+v.len()).sum::<usize>()
            }).sum::<usize>()
        }).sum::<usize>();
        let rich_b = self.rich.iter().map(|(_, _, b, a)| {
            b.iter().chain(a).flatten().map(|run| std::mem::size_of_val(run) + run.text.len()
                + run.font.as_ref().map_or(0,String::len)).sum::<usize>()
        }).sum::<usize>();
        note_b + thread_b + links_b + std::mem::size_of_val(self.rich.as_slice()) + rich_b
            + std::mem::size_of_val(self.vm.as_slice())
    }

    pub fn extend(&mut self, other: NoteUndoEdit) {
        self.notes.extend(other.notes);
        self.threads.extend(other.threads);
        self.links.extend(other.links);
        self.rich.extend(other.rich);
        self.vm.extend(other.vm);
    }

    /// Call after collecting both sparse diffs. A thread can replace a traditional
    /// note with exactly the same visible summary, or vice versa. In that case
    /// the ordinary diff has no entry, but replay still needs the note on both
    /// sides. Either sheet state supplies it. Never infer it from thread text.
    pub fn retain_unchanged_note_baselines<'a>(
        &mut self,
        mut lookup: impl FnMut(usize, CellRef) -> Option<&'a crate::notes::Note>,
    ) {
        let mut needed: HashSet<_> = self.threads.iter()
            .filter(|(_, _, b, a)| b.is_some() != a.is_some())
            .map(|(si, pos, ..)| (*si, *pos))
            .collect();
        if needed.is_empty() {
            return;
        }
        for &(si, pos, ..) in &self.notes {
            needed.remove(&(si, pos));
            if needed.is_empty() {
                return;
            }
        }
        for &(si, pos, ..) in &self.threads {
            if needed.remove(&(si, pos))
                && let Some(note) = lookup(si, CellRef::new(pos.0, pos.1))
            {
                self.notes.push((si, pos, Some(note.clone()), Some(note.clone())));
            }
        }
    }

    pub fn between_sheet(sheet_idx: usize, before: &Sheet, after: &Sheet) -> Option<Self> {
        if before.notes == after.notes && before.threads == after.threads && before.hyperlinks == after.hyperlinks && before.rich == after.rich
            && before.rich_vm == after.rich_vm {
            return None;
        }
        let mut out = Self::default();
        if before.rich_vm != after.rich_vm {
            let keys: std::collections::BTreeSet<_> = before.rich_vm.keys().chain(after.rich_vm.keys())
                .map(|k| (k.row, k.col)).collect();
            for pos in keys {
                let key = CellRef::new(pos.0, pos.1);
                let (b, a) = (before.rich_vm.get(&key).copied(), after.rich_vm.get(&key).copied());
                if b != a { out.vm.push((sheet_idx, pos, b, a)); }
            }
        }
        if before.rich != after.rich {
            let keys: std::collections::BTreeSet<_> = before.rich.keys().chain(after.rich.keys()).copied().collect();
            for pos in keys {
                let (b, a) = (before.rich.get(&pos), after.rich.get(&pos));
                if b != a { out.rich.push((sheet_idx, pos, b.cloned(), a.cloned())); }
            }
        }
        if before.hyperlinks != after.hyperlinks {
            let keys: std::collections::BTreeSet<_> = before.hyperlinks.keys().chain(after.hyperlinks.keys()).copied().collect();
            for pos in keys {
                let (b, a) = (before.hyperlinks.get(&pos), after.hyperlinks.get(&pos));
                if b != a { out.links.push((sheet_idx, pos, b.cloned(), a.cloned())); }
            }
        }
        if before.notes != after.notes {
            let mut keys: Vec<CellRef> = before
                .notes
                .keys()
                .chain(after.notes.keys())
                .copied()
                .collect();
            keys.sort_unstable_by_key(|k| (k.row, k.col));
            keys.dedup();
            for k in keys {
                let b = before.notes.get(&k).cloned();
                let a = after.notes.get(&k).cloned();
                if b != a {
                    out.notes.push((sheet_idx, (k.row, k.col), b, a));
                }
            }
        }
        if before.threads != after.threads {
            let mut keys: Vec<CellRef> = before
                .threads
                .keys()
                .chain(after.threads.keys())
                .copied()
                .collect();
            keys.sort_unstable_by_key(|k| (k.row, k.col));
            keys.dedup();
            for k in keys {
                let b = before.threads.get(&k).cloned();
                let a = after.threads.get(&k).cloned();
                if b != a {
                    out.threads.push((sheet_idx, (k.row, k.col), b, a));
                }
            }
        }
        out.retain_unchanged_note_baselines(|_, k| before.notes.get(&k));
        (!out.is_empty()).then_some(out)
    }

    pub fn install_links(wb: &mut Workbook, links: &[crate::hyperlinks::LinkChange]) {
        for (si, pos, _, after) in links {
            Self::set_link(wb.sheet_mut(*si), *pos, after);
        }
    }

    fn set_link(sheet: &mut Sheet, pos: (u32, u32), target: &Option<crate::hyperlinks::Hyperlink>) {
        if let Some(link) = target { sheet.hyperlinks.insert(pos, link.clone()); }
        else { sheet.hyperlinks.remove(&pos); }
        sheet.hyperlinks_dirty = true;
    }

    fn set_reordered_runs(sheet: &mut Sheet, pos: (u32,u32), target: &Option<Vec<crate::richtext::RichRun>>) {
        if let Some(runs) = target { sheet.rich.insert(pos, runs.clone()); }
        else { sheet.rich.remove(&pos); }
        sheet.rich_dirty = true;
    }

    /// Bind or release the in-cell pictures. A cell that holds something else by now (its replay
    /// was refused) must not get one: such a picture cell always stores an error value.
    pub(crate) fn apply_vm(sheet: &mut Sheet, pos: (u32, u32), target: Option<u32>) {
        let key = CellRef::new(pos.0, pos.1);
        sheet.overwritten_vm.remove(&key);
        let old = sheet.rich_vm.get(&key).copied();
        match target {
            Some(vm) if matches!(sheet.value_ref(pos.0, pos.1).as_ref(), crate::Value::Error(_)) => {
                sheet.rich_vm.insert(key, vm);
            }
            _ => {
                sheet.rich_vm.remove(&key);
            }
        }
        if old != sheet.rich_vm.get(&key).copied() {
            sheet.edited = true;
            sheet.bump_display_style_revision();
        }
    }

    pub fn apply_on_sheet(&self, sheet: &mut Sheet, redo: bool) {
        for &(_, pos, before, after) in &self.vm {
            Self::apply_vm(sheet, pos, if redo { after } else { before });
        }
        for (_, pos, before, after) in &self.rich {
            Self::set_reordered_runs(sheet, *pos, if redo { after } else { before });
        }
        for (_, pos, before, after) in &self.links {
            Self::set_link(sheet, *pos, if redo { after } else { before });
        }
        if !self.links.is_empty() || !self.rich.is_empty() { sheet.bump_display_style_revision(); }
        if !self.notes.is_empty() {
            let mut any = false;
            let iter: Box<dyn Iterator<Item = _>> = if redo {
                Box::new(self.notes.iter())
            } else {
                Box::new(self.notes.iter().rev())
            };
            for &(_, (r, c), ref before, ref after) in iter {
                let k = CellRef::new(r, c);
                match if redo { after } else { before } {
                    Some(n) => {
                        sheet.notes.insert(k, n.clone());
                    }
                    None => {
                        sheet.notes.remove(&k);
                    }
                }
                any = true;
            }
            if any {
                sheet.notes_dirty = true;
                sheet.bump_display_style_revision();
            }
        }
        if !self.threads.is_empty() {
            let mut any = false;
            let iter: Box<dyn Iterator<Item = _>> = if redo {
                Box::new(self.threads.iter())
            } else {
                Box::new(self.threads.iter().rev())
            };
            for &(_, (r, c), ref before, ref after) in iter {
                let k = CellRef::new(r, c);
                match if redo { after } else { before } {
                    Some(tc) => {
                        sheet.threads.insert(k, tc.clone());
                    }
                    None => {
                        sheet.threads.remove(&k);
                    }
                }
                any = true;
            }
            if any {
                sheet.threads_dirty = true;
                sheet.bump_display_style_revision();
            }
        }
    }

    pub fn to_meta_sync(&self, redo: bool) -> Vec<(usize, crate::sync::SheetMetaKind)> {
        use crate::sync::SheetMetaKind;
        let mut syncs = Vec::with_capacity(self.notes.len() + self.threads.len());
        let thread_cells: std::collections::HashSet<_> = self.threads.iter()
            .map(|(sheet, pos, _, _)| (*sheet, *pos)).collect();
        let mut note_targets = std::collections::HashMap::new();
        let note_iter: Box<dyn Iterator<Item = _>> = if redo {
            Box::new(self.notes.iter())
        } else {
            Box::new(self.notes.iter().rev())
        };
        for &(sheet, (row, col), ref before, ref after) in note_iter {
            let note = if redo { after } else { before };
            if thread_cells.contains(&(sheet, (row, col))) {
                note_targets.insert((sheet, (row, col)), (if redo { before } else { after }, note));
            } else {
                syncs.push((sheet, SheetMetaKind::Note { row, col,
                    author: note.as_ref().map_or_else(String::new, |n| n.author.clone()),
                    text: note.as_ref().map(|n| n.text.clone()),
                }));
            }
        }
        let thread_iter: Box<dyn Iterator<Item = _>> = if redo {
            Box::new(self.threads.iter())
        } else {
            Box::new(self.threads.iter().rev())
        };
        for &(sheet, (row, col), ref before, ref after) in thread_iter {
            let (before, after) = if redo { (before, after) } else { (after, before) };
            let notes = note_targets.get(&(sheet, (row, col)));
            let before_note = before.is_none().then(|| notes.and_then(|(n, _)| n.as_ref()).cloned()).flatten();
            let legacy_note = after.is_none().then(|| notes.and_then(|(_, n)| n.as_ref()).cloned()).flatten();
            syncs.push((sheet, SheetMetaKind::ThreadChange { row, col,
                before: before.clone().map(Box::new),
                after: after.clone().map(Box::new),
                before_note: before_note.map(Box::new),
                legacy_note: legacy_note.map(Box::new),
            }));
        }
        syncs
    }

    pub fn apply(&self, sheets: &mut [Sheet], redo: bool) -> Vec<(usize, crate::sync::SheetMetaKind)> {
        use crate::sync::SheetMetaKind;
        let mut syncs = self.to_meta_sync(redo);
        // One recorded transition per resolved anchor, including an empty source.
        let notes: std::collections::HashMap<_, _> = self.notes.iter().map(|(si, pos, before, after)| {
            let (source, target) = if redo { (before, after) } else { (after, before) };
            ((*si, *pos), (source.as_ref(), target.is_some()))
        }).collect();
        let mut dirty = std::collections::HashSet::new();
        syncs.retain(|(si, kind)| {
            let Some(sh) = sheets.get_mut(*si) else { return false };
            match kind {
                SheetMetaKind::Note { row, col, author, text } => {
                    let key = CellRef::new(*row, *col);
                    let Some(&(source, _)) = notes.get(&(*si, (*row, *col))) else { return false };
                    if !plain_note_matches(sh, key, source) { return false; }
                    if let Some(text) = text {
                        sh.notes.insert(key, crate::notes::Note { r: *row, c: *col, author: author.clone(), text: text.clone() });
                    } else {
                        sh.notes.remove(&key);
                    }
                    sh.notes_dirty = true;
                }
                SheetMetaKind::ThreadChange { row, col, before, after, before_note, legacy_note } => {
                    let key = CellRef::new(*row, *col);
                    let summary = notes.get(&(*si, (*row, *col)))
                        .map_or_else(|| sh.notes.contains_key(&key), |&(_, present)| present);
                    if !apply_thread_change(sh, key, before.as_deref(), before_note.as_deref(), after.as_deref(), legacy_note.as_deref(), summary) { return false; }
                }
                _ => unreachable!(),
            }
            dirty.insert(*si);
            true
        });
        for si in dirty { sheets[si].bump_display_style_revision(); }
        syncs
    }

    fn apply_history(&mut self, sheets: &mut [Sheet], redo: bool, skipped: &mut usize) -> Vec<(usize, crate::sync::SheetMetaKind)> {
        self.apply_rich_history(sheets, redo, skipped, None);
        self.apply_other_history(sheets, redo, skipped)
    }

    fn apply_rich_history(
        &mut self, sheets: &mut [Sheet], redo: bool, skipped: &mut usize,
        checked: Option<&HashSet<(usize, (u32, u32))>>,
    ) {
        self.vm.retain(|&(si, pos, before, after)| {
            if checked.is_some_and(|skip| skip.contains(&(si, pos))) {
                *skipped += 1;
                return false;
            }
            let Some(sheet) = sheets.get_mut(si) else { *skipped += 1; return false };
            Self::apply_vm(sheet, pos, if redo { after } else { before });
            true
        });
        self.rich.retain(|(si,pos,before,after)| {
            let Some(sheet) = sheets.get_mut(*si) else { *skipped += 1; return false };
            let (expected, target) = if redo { (before,after) } else { (after,before) };
            let current = sheet.rich.get(pos);
            // Writing the restored cell removes its former text runs when the text changes.
            let conflict = match checked {
                Some(conflicts) => conflicts.contains(&(*si, *pos)),
                None => current.is_some() && current != expected.as_ref() && current != target.as_ref(),
            };
            if conflict {
                *skipped += 1; return false;
            }
            if let Some(runs) = target && !sheet.value_ref(pos.0,pos.1).as_str()
                .is_some_and(|s| runs.iter().flat_map(|run| run.text.bytes()).eq(s.bytes())) {
                *skipped += 1; return false;
            }
            if current != target.as_ref() {
                Self::set_reordered_runs(sheet,*pos,target);
                sheet.bump_display_style_revision();
            }
            true
        });
    }

    fn apply_other_history(&mut self, sheets: &mut [Sheet], redo: bool, skipped: &mut usize) -> Vec<(usize, crate::sync::SheetMetaKind)> {
        use crate::sync::SheetMetaKind;
        // Room reorders with links use a single conditional workbook transaction.
        // Local history retains the complete OOXML link, including its rectangular span.
        self.links.retain(|(si, pos, before, after)| {
            let Some(sheet) = sheets.get_mut(*si) else { *skipped += 1; return false };
            let (expected, target) = if redo { (before, after) } else { (after, before) };
            if sheet.hyperlinks.get(pos) != expected.as_ref() { *skipped += 1; return false; }
            Self::set_link(sheet, *pos, target);
            sheet.bump_display_style_revision();
            true
        });
        let syncs = self.apply(sheets, redo);
        let applied: std::collections::HashSet<_> = syncs.iter().filter_map(|(sheet, kind)| match kind {
            SheetMetaKind::Note { row, col, .. } | SheetMetaKind::ThreadChange { row, col, .. } => Some((*sheet, (*row, *col))),
            _ => None,
        }).collect();
        let mut conflicts = std::collections::HashSet::new();
        let mut keep = |sheet, pos| {
            if applied.contains(&(sheet, pos)) { return true; }
            conflicts.insert((sheet, pos));
            false
        };
        self.threads.retain(|(sheet, pos, _, _)| keep(*sheet, *pos));
        self.notes.retain(|(sheet, pos, _, _)| keep(*sheet, *pos));
        *skipped += conflicts.len();
        syncs
    }
}

fn plain_note_matches(sh: &Sheet, key: CellRef, source: Option<&crate::notes::Note>) -> bool {
    !sh.threads.contains_key(&key) && sh.notes.get(&key) == source
}

fn apply_thread_change(
    sh: &mut Sheet, key: CellRef, before: Option<&crate::notes::ThreadedComment>,
    before_note: Option<&crate::notes::Note>, after: Option<&crate::notes::ThreadedComment>, legacy_note: Option<&crate::notes::Note>,
    target_has_summary: bool,
) -> bool {
    if !crate::notes::traditional_baseline_matches(sh.threads.get(&key), sh.notes.get(&key), before, before_note, after, legacy_note) {
        return false;
    }
    let Ok(merged) = crate::notes::merge_thread_change(sh.threads.get(&key), before, after) else { return false; };
    if let Some(tc) = merged {
        // Imported threads may have no traditional summary. Restore that representation on
        // exact replay, but derive a fresh summary whenever a concurrent reply was retained.
        if target_has_summary || Some(&tc) != after { sh.notes.insert(key, tc.summary_note()); }
        else { sh.notes.remove(&key); }
        sh.threads.insert(key, tc);
    } else {
        sh.threads.remove(&key);
        if let Some(note) = legacy_note { sh.notes.insert(key, note.clone()); } else { sh.notes.remove(&key); }
    }
    sh.notes_dirty = true;
    sh.threads_dirty = true;
    true

}

/// 轻量级工作表元数据改动（列宽/行高/隐藏行列/批注/线程批注/忽略错误/条件格式）：无需整表快照，支持单人及协作模式一键撤销。
#[derive(Clone, Debug, Default)]
pub struct MetaEdit {
    pub sheet: usize,
    /// Manual row (true) or column (false) page breaks before and after a drag.
    pub page_breaks: Option<(bool, Vec<u32>, Vec<u32>)>,
    pub col_widths: Vec<(u32, Option<f32>, Option<f32>)>,
    pub row_heights: Vec<(u32, Option<f32>, Option<f32>)>,
    /// Optional per-row `auto_row_heights` ownership before/after for reversible manual <-> auto transitions.
    pub row_height_auto: Vec<(u32, bool, bool)>,
    pub hidden_rows_user: Vec<(u32, bool, bool)>,
    pub hidden_cols: Vec<(u32, bool, bool)>,
    pub notes: Vec<((u32, u32), Option<crate::notes::Note>, Option<crate::notes::Note>)>,
    pub threads: Vec<(
        (u32, u32),
        Option<crate::notes::ThreadedComment>,
        Option<crate::notes::ThreadedComment>,
    )>,
    pub ignored_errors: Vec<((u32, u32), bool, bool)>,
    pub cf: Option<(crate::cf::CfSheet, crate::cf::CfSheet)>,
    pub filter: Option<(
        Option<crate::sort_filter::Filter>,
        Option<crate::sort_filter::Filter>,
        crate::layout::HiddenIndices,
        crate::layout::HiddenIndices,
    )>,
    /// When present, the filter delta addresses this ListObject only.
    pub filter_table: Option<(String, (u32, u32, u32, u32))>,
    /// When true (or when `fb == fa` without `filter_table`/`tables`), the filter
    /// delta records explicit worksheet `hidden_rows` (in-place Advanced Filter,
    /// Reapply Filter, or clearing an in-place Advanced Filter).
    pub filter_hidden_explicit: bool,
    /// Explicit `(before_in_place_adv, after_in_place_adv)` flags for worksheet
    /// filter replay so Undo/Redo restores `Sheet::in_place_advanced_filter` directly
    /// without misclassifying stale Table filters or losing AdvFilter state over tables.
    pub filter_adv_flags: Option<(bool, bool)>,
    pub tables: Option<(Vec<crate::table::Table>, Vec<crate::table::Table>)>,
    pub outline: Option<(
        crate::model::CellMetadata<u32, u8>,
        crate::model::CellMetadata<u32, u8>,
        crate::model::CellMetadata<u32, u8>,
        crate::model::CellMetadata<u32, u8>,
    )>,
    pub rich: Vec<(
        (u32, u32),
        Cell,
        Cell,
        Option<Vec<crate::richtext::RichRun>>,
        Option<Vec<crate::richtext::RichRun>>,
    )>,
    pub dv: Option<(Vec<crate::dv::DataValidation>, Vec<crate::dv::DataValidation>)>,
    pub hyperlinks: Vec<(
        (u32, u32),
        Option<crate::hyperlinks::Hyperlink>,
        Option<crate::hyperlinks::Hyperlink>,
    )>,
    pub sparklines: Option<(Vec<crate::sparkline::Sparkline>, Vec<crate::sparkline::Sparkline>)>,
    pub names: Option<(
        Vec<(String, Option<usize>, String)>,
        Vec<(String, Option<usize>, String)>,
    )>,
    /// Gen 6 peer-equality reversible metadata edits (`PageSetup`, `Outline`, `Sparklines`,
    /// `TabColor`, `Scenarios`, `IgnoredErrors`, `CalcSettings`).
    pub kinds: Vec<crate::sync::SheetMetaKind>,
    /// Multi-sheet batch tab-color changes `(sheet_idx, sheet_identity, before, after)`
    /// committed as a single 1-step Undo/Redo entry with Gen-6 `TabColor` sync.
    pub batch_tab_colors: Vec<(usize, u64, Option<[u8; 3]>, Option<[u8; 3]>)>,
}

impl MetaEdit {
    fn is_sheet_filter_edit(&self) -> bool {
        self.filter.is_some() && self.filter_table.is_none() && self.tables.is_none()
    }

    fn is_explicit_hidden_filter(&self) -> bool {
        self.is_sheet_filter_edit()
            && (self.filter_hidden_explicit
                || self.filter.as_ref().is_some_and(|(fb, fa, ..)| fb == fa))
    }

    fn filter_matches(&self, sheets: &[Sheet], redo: bool) -> bool {
        if let Some((before, after)) = &self.tables {
            let Some(sh) = sheets.get(self.sheet) else { return false };
            let (old, new) = if redo { (before, after) } else { (after, before) };
            // Removing a newly created table must not discard a later peer's filter.
            for table in old.iter().filter(|t| !new.iter().any(|n| n.name == t.name)) {
                if let Some(range) = table.filter_range() {
                    let primary = self.filter.as_ref().and_then(|(a,b,..)| if redo { a.as_ref() } else { b.as_ref() });
                    let expected = primary.filter(|f| f.range == range).or(table.filter.as_deref());
                    if sh.filter_for_range(range) != expected { return false; }
                }
            }
        }
        if let Some((name, range)) = &self.filter_table {
            let Some((before, after, ..)) = &self.filter else { return false };
            let expected = if redo { before } else { after };
            return sheets.get(self.sheet).is_some_and(|sh| {
                sh.tables.iter().any(|t| t.name == *name && t.filter_range() == Some(*range))
                    && sh.filter_for_range(*range) == expected.as_ref()
            });
        }
        if self.is_sheet_filter_edit() {
            let Some((fb, fa, hb, ha)) = &self.filter else { return false };
            let (expected_filter, target_filter) = if redo { (fb, fa) } else { (fa, fb) };
            let expected_hidden = if redo { hb } else { ha };
            return sheets.get(self.sheet).is_some_and(|sh| {
                if sh.ordinary_filter() != expected_filter.as_ref() {
                    return false;
                }
                if target_filter.as_ref().is_some_and(|f| sh.overlaps_any_table(f.range)) {
                    return false;
                }
                if self.is_explicit_hidden_filter() && sh.hidden_rows != *expected_hidden {
                    return false;
                }
                true
            });
        }
        true
    }

    fn kinds_match(&self, wb: &Workbook, redo: bool) -> bool {
        for k in &self.kinds {
            let step = if redo {
                k.clone()
            } else {
                let Some(inv) = k.inverted() else {
                    continue;
                };
                inv
            };
            let target_sheet = if step.is_workbook_level() {
                0
            } else {
                self.sheet
            };
            if wb.sheet_meta_admission(target_sheet, &step).is_err() {
                return false;
            }
        }
        for &(si, sid, before, after) in &self.batch_tab_colors {
            let Some(sh) = wb.sheets.get(si) else {
                return false;
            };
            if sh.identity != sid {
                return false;
            }
            let (from, to) = if redo { (before, after) } else { (after, before) };
            let kind = crate::sync::SheetMetaKind::TabColor { before: from, after: to };
            if wb.sheet_meta_admission(si, &kind).is_err() {
                return false;
            }
        }
        true
    }

    pub fn is_empty(&self) -> bool {
        self.page_breaks.is_none() && self.col_widths.is_empty()
            && self.row_heights.is_empty()
            && self.row_height_auto.is_empty()
            && self.hidden_rows_user.is_empty()
            && self.hidden_cols.is_empty()
            && self.notes.is_empty()
            && self.threads.is_empty()
            && self.ignored_errors.is_empty()
            && self.cf.is_none()
            && self.filter.is_none()
            && self.tables.is_none()
            && self.outline.is_none()
            && self.rich.is_empty()
            && self.dv.is_none()
            && self.hyperlinks.is_empty()
            && self.sparklines.is_none()
            && self.names.is_none()
            && self.kinds.is_empty()
            && self.batch_tab_colors.is_empty()
    }

    pub(crate) fn apply_with_guard(
        &mut self,
        sheets: &mut [Sheet],
        redo: bool,
        guard: &mut impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> (
        Vec<(usize, crate::sync::SheetMetaKind)>,
        Vec<(usize, u32, u32)>,
        std::collections::HashSet<usize>,
        usize,
    ) {
        use crate::sync::SheetMetaKind;
        let mut syncs = Vec::new();
        let mut rich_touched = Vec::new();
        let mut rich_skipped = std::collections::HashSet::new();
        for &(si, sid, before, after) in &self.batch_tab_colors {
            if let Some(target_sh) = sheets.get_mut(si)
                && target_sh.identity == sid
            {
                let (from, to) = if redo { (before, after) } else { (after, before) };
                target_sh.tab_color = to;
                target_sh.tab_color_dirty = true;
                syncs.push((si, SheetMetaKind::TabColor { before: from, after: to }));
            }
        }
        let Some(sh) = sheets.get_mut(self.sheet) else {
            return (syncs, rich_touched, rich_skipped, 0);
        };
        if let Some((horizontal, before, after)) = &self.page_breaks {
            let before_page = Box::new(sh.page.clone());
            let target = if *horizontal { &mut sh.page.row_breaks } else { &mut sh.page.col_breaks };
            target.clone_from(if redo { after } else { before });
            sh.page_dirty = true;
            let after_page = Box::new(sh.page.clone());
            if before_page != after_page {
                syncs.push((
                    self.sheet,
                    SheetMetaKind::PageSetup {
                        before: before_page,
                        after: after_page,
                    },
                ));
            }
        }
        if !self.col_widths.is_empty() {
            let def = sh.cols.default_size();
            let mut items = Vec::with_capacity(self.col_widths.len());
            for &(c, before, after) in &self.col_widths {
                let target = if redo { after } else { before };
                let w = target.unwrap_or(def);
                sh.cols.set(c, w);
                items.push((c, w));
            }
            sh.layout_dirty = true;
            sh.bump_display_style_revision();
            syncs.push((self.sheet, SheetMetaKind::ColWidths(items)));
        }
        if !self.row_heights.is_empty() || !self.row_height_auto.is_empty() {
            let def = sh.rows.default_size();
            let mut touched_rows =
                Vec::with_capacity(self.row_heights.len() + self.row_height_auto.len());
            for &(r, before, after) in &self.row_heights {
                let target = if redo { after } else { before };
                let h = target.unwrap_or(def);
                sh.rows.set(r, h);
                if sh.rows.custom_size_at(r).is_none() {
                    sh.auto_row_heights.remove(&r);
                }
                touched_rows.push(r);
            }
            for &(r, before_auto, after_auto) in &self.row_height_auto {
                let auto = if redo { after_auto } else { before_auto };
                if auto && sh.rows.custom_size_at(r).is_some() {
                    sh.auto_row_heights.insert(r);
                } else {
                    sh.auto_row_heights.remove(&r);
                }
                touched_rows.push(r);
            }
            touched_rows.sort_unstable();
            touched_rows.dedup();
            let items: Vec<(u32, f32, bool)> = touched_rows
                .into_iter()
                .map(|r| (r, sh.rows.size(r), sh.auto_row_heights.contains(&r)))
                .collect();
            sh.layout_dirty = true;
            sh.bump_display_style_revision();
            syncs.push((self.sheet, SheetMetaKind::RowHeightsAuto(items)));
        }
        if !self.hidden_rows_user.is_empty() {
            let mut items = Vec::with_capacity(self.hidden_rows_user.len());
            for &(r, before, after) in &self.hidden_rows_user {
                let hide = if redo { after } else { before };
                if hide {
                    sh.hidden_rows_user.insert(r);
                } else {
                    sh.hidden_rows_user.remove(&r);
                }
                items.push((r, hide));
            }
            sh.layout_dirty = true;
            sh.bump_display_style_revision();
            syncs.push((self.sheet, SheetMetaKind::HiddenRows(items)));
        }
        if !self.hidden_cols.is_empty() {
            let mut items = Vec::with_capacity(self.hidden_cols.len());
            for &(c, before, after) in &self.hidden_cols {
                let hide = if redo { after } else { before };
                if hide {
                    sh.hidden_cols.insert(c);
                } else {
                    sh.hidden_cols.remove(&c);
                }
                items.push((c, hide));
            }
            sh.layout_dirty = true;
            sh.bump_display_style_revision();
            syncs.push((self.sheet, SheetMetaKind::HiddenCols(items)));
        }
        let thread_cells: std::collections::HashSet<_> = self.threads.iter().map(|(pos, _, _)| *pos).collect();
        let mut conflicted = std::collections::HashSet::new();
        if !self.notes.is_empty() {
            let mut applied_plain = false;
            for (pos, before, after) in &self.notes {
                // A threaded comment and its legacy summary must change together.
                if thread_cells.contains(pos) { continue; }
                let cref = CellRef::new(pos.0, pos.1);
                let (source, target) = if redo { (before, after) } else { (after, before) };
                if !plain_note_matches(sh, cref, source.as_ref()) {
                    conflicted.insert(*pos);
                    continue;
                }
                applied_plain = true;
                match target {
                    Some(n) => {
                        sh.notes.insert(cref, n.clone());
                        syncs.push((
                            self.sheet,
                            SheetMetaKind::Note {
                                row: pos.0,
                                col: pos.1,
                                author: n.author.clone(),
                                text: Some(n.text.clone()),
                            },
                        ));
                    }
                    None => {
                        sh.notes.remove(&cref);
                        syncs.push((
                            self.sheet,
                            SheetMetaKind::Note {
                                row: pos.0,
                                col: pos.1,
                                author: String::new(),
                                text: None,
                            },
                        ));
                    }
                }
            }
            if applied_plain {
                sh.notes_dirty = true;
                sh.bump_display_style_revision();
            }
        }
        if !self.threads.is_empty() {
            let note_targets: std::collections::HashMap<_, _> = self.notes.iter()
                .map(|(pos, before, after)| (*pos, if redo { (before, after) } else { (after, before) })).collect();
            for (pos, before, after) in &self.threads {
                let (source, target) = if redo { (before, after) } else { (after, before) };
                let key = CellRef::new(pos.0, pos.1);
                let notes = note_targets.get(pos);
                let before_note = source.is_none().then(|| notes.and_then(|(n, _)| n.as_ref()).cloned()).flatten();
                let legacy_note = target.is_none().then(|| notes.and_then(|(_, n)| n.as_ref()).cloned()).flatten();
                let summary = notes.map_or_else(|| sh.notes.contains_key(&key), |(_, n)| n.is_some());
                if !apply_thread_change(sh, key, source.as_ref(), before_note.as_ref(), target.as_ref(), legacy_note.as_ref(), summary) {
                    conflicted.insert(*pos);
                    continue;
                }
                sh.bump_display_style_revision();
                syncs.push((self.sheet, SheetMetaKind::ThreadChange {
                    row: pos.0,
                    col: pos.1,
                    before: source.clone().map(Box::new),
                    after: target.clone().map(Box::new),
                    before_note: before_note.map(Box::new),
                    legacy_note: legacy_note.map(Box::new),
                }));
            }
        }
        if !conflicted.is_empty() {
            self.threads.retain(|(pos, _, _)| !conflicted.contains(pos));
            self.notes.retain(|(pos, _, _)| !conflicted.contains(pos));
        }
        if !self.ignored_errors.is_empty() {
            let mut items = Vec::with_capacity(self.ignored_errors.len());
            for &(pos, before, after) in &self.ignored_errors {
                let ig = if redo { after } else { before };
                if ig {
                    sh.ignored_errors.insert(pos);
                } else {
                    sh.ignored_errors.remove(&pos);
                }
                items.push((pos.0, pos.1, ig));
            }
            sh.ignored_errors_dirty = true;
            sh.bump_display_style_revision();
            syncs.push((self.sheet, SheetMetaKind::IgnoredErrors(items)));
        }
        if let Some((before, after)) = &self.cf {
            sh.cf = if redo { after.clone() } else { before.clone() };
            sh.cf_dirty = true;
            sh.bump_display_style_revision();
        }
        // A table-style edit or creating a second table records the table list.
        // Keep live criteria for surviving tables, even when the legacy slot moved.
        let surviving = self.tables.as_ref().map(|(a, b)| {
            let target = if redo { b } else { a };
            target.iter().filter_map(|t| {
                let range = t.filter_range()?;
                let old = sh.tables.iter().find(|old| old.name == t.name && old.filter_range() == Some(range))?;
                Some((old.name.clone(), range, sh.filter_for_range(range).cloned()))
            }).collect::<Vec<_>>()
        });
        if let Some((fb, fa, hb, ha)) = &self.filter {
            let (old, new) = if redo { (fb, fa) } else { (fa, fb) };
            if let Some((name, range)) = &self.filter_table {
                if sh.set_table_filter(name, *range, new.clone()) {
                    syncs.push((self.sheet, SheetMetaKind::table_filter(
                        name, *range, old.as_ref(), new.as_ref(),
                    )));
                }
                sh.hidden_rows = if redo { ha.clone() } else { hb.clone() };
                sh.filter_dirty = true;
                sh.bump_display_style_revision();
            } else if self.tables.is_none() {
                let (old_h, new_h) = if redo { (hb, ha) } else { (ha, hb) };
                let explicit_hidden = self.is_explicit_hidden_filter();
                if sh.set_ordinary_filter(new.clone()) {
                    sh.hidden_rows = new_h.clone();
                    if explicit_hidden {
                        syncs.push((
                            self.sheet,
                            SheetMetaKind::sheet_filter_with_hidden(
                                old.as_ref(),
                                new.as_ref(),
                                Some(old_h),
                                Some(new_h),
                            )
                            .with_after_adv(
                                self.filter_adv_flags.map(|(b, a)| if redo { a } else { b }),
                            ),
                        ));
                    } else {
                        syncs.push((
                            self.sheet,
                            SheetMetaKind::sheet_filter(old.as_ref(), new.as_ref()),
                        ));
                    }
                }
            } else {
                sh.filter = new.clone();
                syncs.push((self.sheet, SheetMetaKind::AutoFilter {
                    range: sh.filter.as_ref().map(|f| f.range),
                }));
                sh.hidden_rows = if redo { ha.clone() } else { hb.clone() };
                sh.filter_dirty = true;
                sh.layout_dirty = true;
                sh.bump_display_style_revision();
            }
            if let Some((before_adv, after_adv)) = self.filter_adv_flags {
                sh.in_place_advanced_filter = if redo { after_adv } else { before_adv };
            }
        }
        if let Some((tb, ta)) = &self.tables {
            sh.tables = if redo { ta.clone() } else { tb.clone() };
            for (name, range, filter) in surviving.unwrap_or_default() {
                if sh.filter_for_range(range) != filter.as_ref() {
                    sh.set_table_filter(&name, range, filter);
                }
            }
            sh.tables_dirty = true;
            sh.bump_display_style_revision();
        }
        if let Some((rb, ra, cb, ca)) = &self.outline {
            let before_state = Box::new(crate::sync::OutlineState::capture(sh));
            sh.row_levels = if redo { ra.clone() } else { rb.clone() };
            sh.col_levels = if redo { ca.clone() } else { cb.clone() };
            sh.layout_dirty = true;
            sh.bump_display_style_revision();
            let after_state = Box::new(crate::sync::OutlineState::capture(sh));
            if before_state != after_state {
                syncs.push((
                    self.sheet,
                    SheetMetaKind::Outline {
                        before: before_state,
                        after: after_state,
                    },
                ));
            }
        }
        if !self.rich.is_empty() {
            let mut any_rich_applied = false;
            for (idx, (pos, before_cell, after_cell, before_runs, after_runs)) in
                self.rich.iter().enumerate()
            {
                let cur = sh.authored_input(pos.0, pos.1).map(|c| c.into_owned()).unwrap_or_default();
                let expected_cell = if redo { before_cell } else { after_cell };
                if !guard(self.sheet, pos.0, pos.1, &cur) || !cur.same_input(expected_cell) {
                    rich_skipped.insert(idx);
                    continue;
                }
                let target_cell = if redo { after_cell } else { before_cell };
                let target_runs = if redo { after_runs } else { before_runs };
                sh.set(pos.0, pos.1, target_cell.clone());
                match target_runs {
                    Some(runs) if !runs.is_empty() => {
                        sh.rich.insert(*pos, runs.clone());
                    }
                    _ => {
                        sh.rich.remove(pos);
                    }
                }
                rich_touched.push((self.sheet, pos.0, pos.1));
                any_rich_applied = true;
            }
            if any_rich_applied {
                sh.rich_dirty = true;
                sh.bump_display_style_revision();
            }
        }
        if let Some((before, after)) = &self.dv {
            sh.dv = if redo { after.clone() } else { before.clone() };
            sh.dv_dirty = true;
            sh.bump_display_style_revision();
        }
        if !self.hyperlinks.is_empty() {
            for (pos, before, after) in &self.hyperlinks {
                let target = if redo { after } else { before };
                match target {
                    Some(link) => {
                        sh.hyperlinks.insert(*pos, link.clone());
                        let url = if !link.target.is_empty() {
                            link.target.clone()
                        } else if !link.location.is_empty() {
                            format!("#{}", link.location)
                        } else {
                            String::new()
                        };
                        syncs.push((
                            self.sheet,
                            SheetMetaKind::Hyperlink {
                                row: pos.0,
                                col: pos.1,
                                target: Some(url),
                                tooltip: link.tooltip.clone(),
                            },
                        ));
                    }
                    None => {
                        sh.hyperlinks.remove(pos);
                        syncs.push((
                            self.sheet,
                            SheetMetaKind::Hyperlink {
                                row: pos.0,
                                col: pos.1,
                                target: None,
                                tooltip: String::new(),
                            },
                        ));
                    }
                }
            }
            sh.hyperlinks_dirty = true;
            sh.bump_display_style_revision();
        }
        if let Some((before, after)) = &self.sparklines {
            let before_canon = crate::peer_meta::canonical_sparklines(&sh.sparklines);
            let next_canon = crate::peer_meta::canonical_sparklines(if redo { after } else { before });
            sh.sparklines = next_canon.clone();
            sh.sparklines_dirty = true;
            sh.bump_display_style_revision();
            if before_canon != next_canon {
                syncs.push((
                    self.sheet,
                    SheetMetaKind::Sparklines {
                        before: before_canon,
                        after: next_canon,
                    },
                ));
            }
        }
        for k in &self.kinds {
            let step = if redo {
                k.clone()
            } else {
                let Some(inv) = k.inverted() else {
                    continue;
                };
                inv
            };
            match &step {
                SheetMetaKind::PageSetup { after, .. } => {
                    sh.page = (**after).clone();
                    sh.page_dirty = true;
                    sh.bump_display_style_revision();
                    syncs.push((self.sheet, step));
                }
                SheetMetaKind::Outline { after, .. } => {
                    let prev = crate::sync::OutlineState::capture(sh);
                    let next = after.canonical();
                    if prev.row_levels != next.row_levels || prev.col_levels != next.col_levels {
                        sh.row_levels = next.row_levels.iter().copied().collect();
                        sh.col_levels = next.col_levels.iter().copied().collect();
                        sh.layout_dirty = true;
                    }
                    if prev.summary_below != next.summary_below
                        || prev.summary_right != next.summary_right
                        || prev.symbols != next.symbols
                    {
                        sh.outline_summary_below = next.summary_below;
                        sh.outline_summary_right = next.summary_right;
                        sh.outline_symbols = next.symbols;
                        sh.outline_pr_dirty = true;
                    }
                    sh.bump_display_style_revision();
                    syncs.push((self.sheet, step));
                }
                SheetMetaKind::Sparklines { after, .. } => {
                    sh.sparklines = crate::peer_meta::canonical_sparklines(after);
                    sh.sparklines_dirty = true;
                    sh.bump_display_style_revision();
                    syncs.push((self.sheet, step));
                }
                SheetMetaKind::TabColor { after, .. } => {
                    sh.tab_color = *after;
                    sh.tab_color_dirty = true;
                    syncs.push((self.sheet, step));
                }
                SheetMetaKind::Scenarios { after, .. } => {
                    sh.scenarios =
                        crate::scenarios::portable_records(&sh.scenarios, &after.scenarios);
                    sh.scenario_settings.current = after.current;
                    sh.scenario_settings.show = after.show;
                    sh.scenario_settings.sqref.clone_from(&after.sqref);
                    sh.scenarios_dirty = true;
                    syncs.push((self.sheet, step));
                }
                SheetMetaKind::IgnoredErrors(items) => {
                    for &(r, c, ig) in items {
                        if ig {
                            sh.ignored_errors.insert((r, c));
                        } else {
                            sh.ignored_errors.remove(&(r, c));
                        }
                    }
                    sh.ignored_errors_dirty = true;
                    sh.bump_display_style_revision();
                    syncs.push((self.sheet, step));
                }
                SheetMetaKind::CalcSettings { .. }
                | SheetMetaKind::ExternalSources { .. } => {
                    // Applied at workbook level in `undo_workbook`/`redo_workbook`.
                    syncs.push((0, step));
                }
                SheetMetaKind::LegacyArrays { after, .. } => {
                    crate::peer_meta::install_legacy_arrays_on_sheet(sh, after);
                    syncs.push((self.sheet, step));
                }
                _ => {}
            }
        }
        (syncs, rich_touched, rich_skipped, conflicted.len())
    }
}

/// 数组公式登记（Ctrl+Shift+Enter）的前后快照：用于单步撤销/重做 CSE 数组范围。
#[derive(Clone, Debug)]
pub struct ArrayEdit {
    pub sheet: usize,
    pub before: Vec<(CellRef, (u32, u32, u32, u32))>,
    pub after: Vec<(CellRef, (u32, u32, u32, u32))>,
}

impl ArrayEdit {
    /// Plan replacing all enclosed fixed arrays with one new CSE or TABLE area.
    /// The caller captures cell history first and installs after writing results.
    pub fn plan_registration(
        sheet: usize,
        sh: &Sheet,
        rect: crate::transfer::Rect,
    ) -> Result<Self, &'static str> {
        let (r, c, end_r, end_c) = rect;
        if r > end_r
            || c > end_c
            || end_r >= crate::sync::MAX_ROWS
            || end_c >= crate::sync::MAX_COLS
        {
            return Err("数组公式范围无效");
        }
        let mut plan = Self::plan_overwrite(sheet, sh, &[], &[rect])?.unwrap_or_else(|| Self {
            sheet,
            before: sh.arrays.clone(),
            after: sh.arrays.clone(),
        });
        plan.after.push((CellRef::new(r, c), rect));
        plan.after
            .sort_unstable_by_key(|&(a, bounds)| (a.row, a.col, bounds));
        if crate::peer_meta::canonical_legacy_arrays(&plan.before) == plan.after {
            plan.after.clone_from(&plan.before);
        }
        Ok(plan)
    }

    /// Re-entering an uncalculated array can leave the entire write unchanged.
    /// Match the stored cache as well as the input. A calculated result, another
    /// owner, or anything else that clear_cells_rect would retire needs history.
    pub fn matches_pending_cse(
        &self,
        sh: &Sheet,
        rect: crate::transfer::Rect,
        cell: &Cell,
    ) -> bool {
        let (r, c, bottom, right) = rect;
        let anchor = CellRef::new(r, c);
        if self.before != self.after
            || !self.after.contains(&(anchor, rect))
            || cell.formula.is_none()
            || sh.authored_input(r, c).as_deref() != Some(cell)
            || sh.iter_rect_views(rect).any(|(p, _)| p != anchor)
        {
            return false;
        }
        let in_area = |y, x| (r..=bottom).contains(&y) && (c..=right).contains(&x);
        let inside = |k: &CellRef| in_area(k.row, k.col);
        !sh.rich.keys().any(|&(y, x)| in_area(y, x))
            && !sh.rich_vm.keys().any(inside)
            && !sh.overwritten_vm.keys().any(inside)
            && !sh.declared_dynamic_formulas.iter().any(inside)
            && !sh.spill_shapes.iter().any(|(key, &shape)| {
                inside(key) && (*key != anchor || shape != (bottom - r + 1, right - c + 1))
            })
            && !sh.spilled.iter().any(inside)
    }

    /// Install a Ctrl+Shift+Enter edit planned by plan_registration.
    /// Candidate validation and the live commit share this order. In
    /// particular, an unchanged dynamic expression still changes owner.
    pub fn write_cse(&self, sh: &mut Sheet, rect: crate::transfer::Rect, cell: Cell) {
        debug_assert!(self.after.contains(&(CellRef::new(rect.0, rect.1), rect)));
        debug_assert!(cell.formula.is_some());
        sh.clear_cells_rect(rect.0, rect.1, rect.2, rect.3);
        sh.set(rect.0, rect.1, cell);
        self.install(sh);
    }

    /// A write owns the complete input footprint, including explicit blanks
    /// and equal values. Call this before mutating cells, never on a delta.
    pub fn plan_overwrite(
        sheet: usize,
        sh: &Sheet,
        points: &[(u32, u32)],
        rects: &[crate::transfer::Rect],
    ) -> Result<Option<Self>, &'static str> {
        Self::plan_transfer(sheet, sh, points, rects, None)
    }

    /// Move the arrays fully inside the source as units. A partial source
    /// cannot be made whole by overlapping the destination with it.
    pub fn plan_move(
        sheet: usize,
        sh: &Sheet,
        source: crate::transfer::Rect,
        target: crate::transfer::Rect,
    ) -> Result<Option<Self>, &'static str> {
        if source.2.checked_sub(source.0) != target.2.checked_sub(target.0)
            || source.3.checked_sub(source.1) != target.3.checked_sub(target.1)
            || source.0 > source.2 || source.1 > source.3
            || target.2 >= crate::sync::MAX_ROWS || target.3 >= crate::sync::MAX_COLS
        {
            return Err("数组移动范围无效");
        }
        Self::plan_transfer(sheet, sh, &[], &[target], Some(source))
    }

    /// Move whole fixed arrays to another sheet. Validate each side before the
    /// first cell changes, including destination arrays that will be retired.
    pub fn plan_between_sheets(
        source_sheet: usize,
        source: &Sheet,
        src: crate::transfer::Rect,
        target_sheet: usize,
        target: &Sheet,
        dst: crate::transfer::Rect,
    ) -> Result<Vec<Self>, &'static str> {
        if source_sheet == target_sheet {
            return Ok(Self::plan_move(source_sheet, source, src, dst)?.into_iter().collect());
        }
        let remove = Self::plan_overwrite(source_sheet, source, &[], &[src])?;
        let overwrite = Self::plan_overwrite(target_sheet, target, &[], &[dst])?;
        let Some(remove) = remove else {
            return Ok(overwrite.into_iter().collect());
        };
        if src.2.checked_sub(src.0) != dst.2.checked_sub(dst.0)
            || src.3.checked_sub(src.1) != dst.3.checked_sub(dst.1)
            || src.0 > src.2 || src.1 > src.3
            || dst.2 >= crate::sync::MAX_ROWS || dst.3 >= crate::sync::MAX_COLS
        {
            return Err("数组移动范围无效");
        }
        let mut put = overwrite.unwrap_or_else(|| Self {
            sheet: target_sheet,
            before: target.arrays.clone(),
            after: target.arrays.clone(),
        });
        let retained: HashSet<_> = remove.after.iter().copied().collect();
        for &(anchor, rect) in &remove.before {
            if !retained.contains(&(anchor, rect)) {
                put.after.push(Self::translate(anchor, rect, src, dst)?);
            }
        }
        put.after = crate::peer_meta::canonical_legacy_arrays(&put.after);
        let mut changes = vec![remove];
        if crate::peer_meta::canonical_legacy_arrays(&put.before) != put.after {
            changes.push(put);
        }
        Ok(changes)
    }

    fn translate(
        anchor: CellRef,
        rect: crate::transfer::Rect,
        src: crate::transfer::Rect,
        dst: crate::transfer::Rect,
    ) -> Result<(CellRef, crate::transfer::Rect), &'static str> {
        if !(src.0..=src.2).contains(&anchor.row) || !(src.1..=src.3).contains(&anchor.col) {
            return Err("数组公式锚点超出移动范围");
        }
        let row = |r: u32| dst.0 + (r - src.0);
        let col = |c: u32| dst.1 + (c - src.1);
        Ok((
            CellRef::new(row(anchor.row), col(anchor.col)),
            (row(rect.0), col(rect.1), row(rect.2), col(rect.3)),
        ))
    }

    /// Preserve cached tails for manual calculation. Copy only cells that still
    /// belonged to a transferred array when the operation began.
    pub(crate) fn move_cached_results(
        before: &Sheet,
        sh: &mut Sheet,
        (r1, c1, r2, c2): crate::transfer::Rect,
        (nr1, nc1): (u32, u32),
    ) {
        let moved = |r: u32, c: u32| CellRef::new(nr1 + (r - r1), nc1 + (c - c1));
        for &(anchor, (top, left, bottom, right)) in &before.arrays {
            if top < r1 || left < c1 || bottom > r2 || right > c2 {
                continue;
            }
            let dest = moved(anchor.row, anchor.col);
            if let Some(&shape) = before.spill_shapes.get(&anchor) {
                sh.spill_shapes.insert(dest, shape);
            }
            for (key, cell) in before.iter_rect((top, left, bottom, right)) {
                if before.spilled.contains(&key) {
                    let k = moved(key.row, key.col);
                    sh.set(k.row, k.col, cell.into_owned());
                    sh.spilled.insert(k);
                }
            }
        }
    }

    fn plan_transfer(
        sheet: usize,
        sh: &Sheet,
        points: &[(u32, u32)],
        rects: &[crate::transfer::Rect],
        source: Option<crate::transfer::Rect>,
    ) -> Result<Option<Self>, &'static str> {
        use crate::transfer::{RegionCoverage, region_coverage};
        if sh.arrays.is_empty() || (points.is_empty() && rects.is_empty()) {
            return Ok(None);
        }
        let targets: Vec<_> = sh.arrays.iter().map(|&(_, rect)| rect).collect();
        let writes = region_coverage(&targets, points, rects);
        let reads = source.map(|rect| region_coverage(&targets, &[], &[rect]));
        let mut after = Vec::new();
        let mut changed = false;
        for (i, &(anchor, rect)) in sh.arrays.iter().enumerate() {
            if let (Some(src), Some(hits)) = (source, &reads) {
                match hits[i] {
                    RegionCoverage::Partial => return Err("不能只移动数组公式的一部分"),
                    RegionCoverage::Full => {
                        after.push(Self::translate(anchor, rect, src, rects[0])?);
                        changed = true;
                        continue;
                    }
                    RegionCoverage::Disjoint => {}
                }
            }
            match writes[i] {
                RegionCoverage::Partial => return Err("不能只修改数组公式的一部分"),
                RegionCoverage::Full => changed = true,
                RegionCoverage::Disjoint => after.push((anchor, rect)),
            }
        }
        if !changed { return Ok(None); }
        let after = crate::peer_meta::canonical_legacy_arrays(&after);
        if crate::peer_meta::canonical_legacy_arrays(&sh.arrays) == after {
            return Ok(None);
        }
        Ok(Some(Self { sheet, before: sh.arrays.clone(), after }))
    }

    /// Call once, after the approved inputs are in place and before the
    /// history snapshot or conditional room patch is built.
    pub fn install(&self, sh: &mut Sheet) {
        crate::peer_meta::install_legacy_arrays_on_sheet(sh, &self.after);
    }

    fn apply(&self, sheets: &mut [Sheet], redo: bool, touched: &mut Vec<(usize, u32, u32)>) {
        let Some(sheet) = sheets.get_mut(self.sheet) else {
            return;
        };
        let target = if redo { &self.after } else { &self.before };
        let old: HashSet<_> = self.before.iter().copied().collect();
        let new: HashSet<_> = self.after.iter().copied().collect();
        for &(anchor, (r1, c1, r2, c2)) in old.symmetric_difference(&new) {
            touched.push((self.sheet, anchor.row, anchor.col));
            if (u64::from(r1.abs_diff(r2)) + 1)
                .saturating_mul(u64::from(c1.abs_diff(c2)) + 1) <= 4_096
            {
                for r in r1.min(r2)..=r1.max(r2) {
                    for c in c1.min(c2)..=c1.max(c2) {
                        touched.push((self.sheet, r, c));
                    }
                }
            }
        }
        crate::peer_meta::install_legacy_arrays_on_sheet(sheet, target);
    }
}

#[derive(Clone, Debug)]
pub struct PivotChartData {
    pub sheet_id: u64,
    pub chart_id: u64,
    pub before: (String, Vec<crate::charts::Series>, String),
    pub after: (String, Vec<crate::charts::Series>, String),
}

#[derive(Clone, Debug)]
pub struct PivotMoveEdit {
    pub references: MoveReferences,
    pub annotations: NoteUndoEdit,
}

/// 一等公民数据透视表撤销/重做记录（支持新建表、改字段、刷新、样式切换、删除，不清空历史撤销栈）
#[derive(Clone, Debug)]
pub struct PivotUndoEdit {
    pub relocation: Option<Box<PivotMoveEdit>>,
    pub target_sheet: usize,
    /// 新建透视报表工作表的最终位置与内容；按工作表顺序记录以支持批量筛选页。
    pub inserted_sheets: Vec<(usize, Sheet)>,
    /// 目标表受影响单元格（含样式）的精确前后差异
    pub deltas: Vec<CellDelta>,
    /// 自动列宽变更
    pub col_widths: Vec<(u32, Option<f32>, Option<f32>)>,
    pub linked_charts: Vec<PivotChartData>,
    pub pivots_before: Vec<crate::pivot_engine::PivotTableModel>,
    pub pivots_after: Vec<crate::pivot_engine::PivotTableModel>,
    pub removed_before: Vec<String>,
    pub removed_after: Vec<String>,
}

impl Workbook {
    /// Takes back a pivot edit that never became an undo step.
    pub fn revert_pivot_edit(&mut self, mut edit: PivotUndoEdit) {
        let focus = (edit.target_sheet, 0, 0);
        edit.apply(self, "", focus, false);
    }

    /// Puts back the record and the merged cells of an external report that was not deleted
    /// after all.
    pub fn restore_external_pivot(
        &mut self,
        sheet: usize,
        pivot: crate::pivot_parse::external::ExternalPivot,
        merges: Vec<(u32, u32, u32, u32)>,
    ) {
        self.sheet_mut(sheet).merge_ranges(merges);
        self.external_pivots.push(pivot);
    }
}

impl PivotUndoEdit {
    pub(crate) fn apply(
        &mut self,
        wb: &mut Workbook,
        label: &str,
        focus: (usize, u32, u32),
        redo: bool,
    ) -> Applied {
        let mut touched = Vec::new();
        let mut style_changes = Vec::new();
        let (recorded, new_reports) = if redo { (&self.pivots_before,&self.pivots_after) } else { (&self.pivots_after,&self.pivots_before) };
        // An automatic refresh is not an undo step, so a report can be larger than this entry
        // recorded. Its extra cells belong to no delta and have to be cleared here.
        for live in &wb.pivots {
            let Some(old) = recorded.iter().find(|p| p.id == live.id && p.target_sheet == live.target_sheet) else { continue };
            if old.rect == live.rect || new_reports.iter().any(|p| p == old) {
                continue;
            }
            let Some(sheet) = wb.sheets.get_mut(live.target_sheet) else { continue };
            for (r1, c1, r2, c2) in crate::cf::subtract_rect(&[live.rect], old.rect) {
                let cells: Vec<_> = sheet.iter_rect_views((r1, c1, r2, c2)).map(|(pos, _)| (live.target_sheet, pos.row, pos.col)).collect();
                sheet.clear_cells_rect(r1, c1, r2, c2);
                sheet.set_style_rect(r1, c1, r2, c2, 0);
                style_changes.extend(cells.iter().copied());
                touched.extend(cells);
            }
        }
        // Merged labels follow the report as it is now, not as it was recorded.
        let current: Vec<_> = recorded.iter()
            .map(|old| wb.pivots.iter().find(|p| p.id == old.id && p.target_sheet == old.target_sheet).unwrap_or(old).clone())
            .collect();
        let old_reports = &current;
        let differs = |p: &crate::pivot_engine::PivotTableModel, others: &[crate::pivot_engine::PivotTableModel]| {
            !p.last_meta.label_merges.is_empty() && !others.iter().any(|q| p.id == q.id && p.target_sheet == q.target_sheet
                && p.anchor == q.anchor && p.last_meta.label_merges == q.last_meta.label_merges)
        };
        for p in old_reports.iter().filter(|p| differs(p,new_reports)) {
            if let Some(sheet) = wb.sheets.get_mut(p.target_sheet) { p.last_meta.remove_label_merges(sheet); }
        }
        if redo {
            for (index, sheet) in &self.inserted_sheets {
                crate::sheet_ops::insert_sheet(wb, *index, sheet.clone());
            }
        } else {
            for (index, inserted) in self.inserted_sheets.iter().rev() {
                if !wb.sheets.get(*index).is_some_and(|s| s.identity == inserted.identity) { continue; }
                wb.sheets.remove(*index);
                crate::sheet_ops::shift_removed_sheet_indices(wb, *index);
                wb.bump_coord_epoch();
            }
        }
        for p in new_reports.iter().filter(|p| differs(p,old_reports)) {
            if let Some(sheet) = wb.sheets.get_mut(p.target_sheet) { sheet.merge_ranges(p.last_meta.label_merge_ranges()); }
        }
        // A move can clear one sheet, populate another and redirect formulas on other sheets.
        // When a new sheet is inserted it already contains the destination cells.
        let mut replay = |d: &CellDelta| {
            if let Some(sh) = wb.sheets.get_mut(d.sheet) {
                d.replay(sh, redo, &mut style_changes);
                touched.push((d.sheet, d.row, d.col));
            }
        };
        if redo {
            self.deltas.iter().for_each(&mut replay);
        } else {
            self.deltas.iter().rev().for_each(&mut replay);
        }
        if self.inserted_sheets.is_empty() && let Some(sh) = wb.sheets.get_mut(self.target_sheet) {
            if !self.col_widths.is_empty() {
                let def = sh.cols.default_size();
                for &(c, before, after) in &self.col_widths {
                    let target = if redo { after } else { before };
                    sh.cols.set(c, target.unwrap_or(def));
                }
                sh.layout_dirty = true;
            }
            sh.styles_dirty = true;
            sh.bump_display_style_revision();
        }
        for change in &self.linked_charts {
            if let Some(sheet) = wb.sheets.iter_mut().find(|s| s.identity == change.sheet_id)
                && let Some(chart) = sheet.charts.iter_mut().find(|c| c.uid.raw() == change.chart_id)
            {
                let (range, series, link) = if redo { &change.after } else { &change.before };
                chart.pivot_source.clone_from(link);
                chart.source_range.clone_from(range);
                chart.series.clone_from(series);
                chart.content_dirty = true;
                sheet.charts_dirty = true;
            }
        }
        if let Some(moved) = &mut self.relocation {
            moved.references.replay(wb, redo);
            moved.annotations.apply(&mut wb.sheets, redo);
            for (si, pos, before, after) in &moved.annotations.links {
                if let Some(sheet) = wb.sheets.get_mut(*si) {
                    NoteUndoEdit::set_link(sheet, *pos, if redo { after } else { before });
                }
            }
        }
        // Reports this entry did not change keep what a later refresh gave them.
        let mut live = std::mem::take(&mut wb.pivots);
        wb.pivots = new_reports.iter().map(|p| {
            let untouched = recorded.iter().any(|old| old == p);
            match live.iter().position(|l| untouched && l.id == p.id && l.target_sheet == p.target_sheet) {
                Some(i) => live.swap_remove(i),
                None => p.clone(),
            }
        }).collect();
        let (expected, target) = if redo {
            (&self.removed_before, &self.removed_after)
        } else {
            (&self.removed_after, &self.removed_before)
        };
        let stripped = replay_removed_parts(&mut wb.pivots_removed_parts, expected, target);
        mark_stripped_pivots_modified(&mut wb.pivots, &stripped);
        if self.inserted_sheets.is_empty() {
            // GETPIVOTDATA watches the pivot's previous output rect. Undo/Redo of a filter,
            // refresh, or cross-sheet move may change items or footprint without modifying any
            // cell inside the previously watched rect, so seed anchors of all changed pivots.
            let mut push_anchor = |p: &crate::pivot_engine::PivotTableModel| {
                if p.target_sheet < wb.sheets.len() {
                    touched.push((p.target_sheet, p.anchor.0, p.anchor.1));
                    if (p.rect.0, p.rect.1) != p.anchor {
                        touched.push((p.target_sheet, p.rect.0, p.rect.1));
                    }
                }
            };
            for (old_rec, old_live) in recorded.iter().zip(old_reports.iter()) {
                if !new_reports.iter().any(|q| q == old_rec) {
                    push_anchor(old_rec);
                    if old_live.target_sheet != old_rec.target_sheet
                        || old_live.anchor != old_rec.anchor
                        || old_live.rect != old_rec.rect
                    {
                        push_anchor(old_live);
                    }
                }
            }
            for new_p in new_reports {
                if !recorded.iter().any(|old| old == new_p) {
                    push_anchor(new_p);
                }
            }
            touched.sort_unstable();
            touched.dedup();
        }
        wb.dirty = true;
        let total_touched = touched.len();
        let focus = if redo {
            if let Some(&(ins_idx, _)) = self.inserted_sheets.first() {
                let anchor = wb
                    .pivots
                    .iter()
                    .rev()
                    .find(|p| p.target_sheet == ins_idx)
                    .map(|p| p.anchor)
                    .unwrap_or((0, 0));
                (ins_idx, anchor.0, anchor.1)
            } else if self.pivots_after.len() > self.pivots_before.len() {
                wb.pivots
                    .iter()
                    .rev()
                    .find(|p| !self.pivots_before.iter().any(|old| old.id == p.id))
                    .map(|p| (p.target_sheet, p.anchor.0, p.anchor.1))
                    .unwrap_or(focus)
            } else {
                self.pivots_after.iter().find(|p| self.pivots_before.iter().any(|before|
                    before.id == p.id && (p.target_sheet, p.anchor) != (before.target_sheet, before.anchor)))
                    .map(|p| (p.target_sheet, p.anchor.0, p.anchor.1)).unwrap_or(focus)
            }
        } else {
            focus
        };
        Applied {
            touched,
            style_changes,
            label: label.to_owned(),
            focus,
            skipped: 0,
            structural: !self.inserted_sheets.is_empty(),
            coord_changed: !self.inserted_sheets.is_empty(),
            refresh_sizes: None,
            merge_changes: Vec::new(),
            merge_conflict: false,
            total_touched,
            recalc_journal: None,
            style_only: false,
        }
    }
}

pub const COW_BATCH_THRESHOLD: usize = 16_384;

/// 一等公民图表撤销/重做记录（覆盖插入、编辑、拖拽/缩放、行列互换、克隆与删除，绝不清空历史撤销栈）
#[derive(Clone, Debug)]
pub struct ChartUndoEdit {
    pub sheet: usize,
    pub charts_before: crate::model::SharedList<crate::charts::Chart>,
    pub charts_after: crate::model::SharedList<crate::charts::Chart>,
    pub deleted_before: Vec<(String, String)>,
    pub deleted_after: Vec<(String, String)>,
}

type ChartPartPair = (String, String);

/// A saved drawing and its content flag belong to the latest adopted part, not to an old
/// history snapshot. Compact actions pass only their touched charts, never clone other series.
fn reconcile_chart_history<'a>(
    sh: &mut Sheet,
    origins: &crate::xlsx::SheetOrigins,
    outgoing: impl Iterator<Item = (&'a crate::charts::Chart, Option<&'a crate::charts::Chart>)>,
    changed: impl Iterator<Item = usize>,
    deletion: Option<(&'a [ChartPartPair], &'a [ChartPartPair])>,
) {
    use std::collections::HashMap;
    let (source, target) = deletion.unwrap_or_default();
    let source: HashSet<_> = source.iter().collect();
    let order: HashMap<_, _> = target.iter().enumerate().map(|(i, pair)| (pair, i)).collect();
    // Replay explicit queue changes only. A shared marker may already have been
    // retired by a save receipt, and unrelated pending removals must survive.
    let mut added: HashSet<_> = target.iter()
        .filter(|p| !source.contains(*p))
        .map(|(d, p)| (d.as_str(), p.as_str()))
        .collect();
    let mut previous = HashMap::new();
    let mut removed = Vec::new();
    for (ch, recorded) in outgoing {
        // A chart in the history snapshot may now own a different file part.
        // The live removal below is authoritative for that chart.
        if !added.is_empty() && let Some(old) = recorded {
            added.remove(&(old.drawing.as_str(), old.part.as_str()));
        }
        if ch.uid.raw() != 0 {
            previous
                .entry(ch.uid.raw())
                .and_modify(|v| *v = None)
                .or_insert(Some(ch));
        }
        if !ch.drawing.is_empty() && !ch.part.is_empty() {
            removed.push((ch.drawing.clone(), ch.part.clone()));
        }
    }
    let mut seen = HashSet::new();
    for ch in sh.charts.iter() {
        if !seen.insert(ch.uid.raw()) {
            previous.remove(&ch.uid.raw());
        }
    }
    let mut reassigned = HashSet::new();
    for i in changed {
        let Some(next) = sh.charts.get(i) else {
            continue;
        };
        if let Some(Some(prev)) = previous.get(&next.uid.raw()).copied()
            && next.uid.older_than(prev.uid)
            && !prev.drawing.is_empty()
            && !prev.part.is_empty()
        {
            let dirty = prev.content_dirty || !prev.same_saved_content(next);
            let next = &mut sh.charts[i];
            next.uid = prev.uid;
            next.part.clone_from(&prev.part);
            next.drawing.clone_from(&prev.drawing);
            next.content_dirty = dirty;
        }
        if origins.chart_reassigned(sh.identity, &sh.charts[i]) {
            let part = crate::xlsx::SheetOrigins::detach_chart(&mut sh.charts[i]);
            reassigned.insert(part);
        }
    }
    let occupied: HashSet<_> = sh.charts.iter().map(|ch| ch.part.as_str()).collect();
    sh.deleted_charts.retain(|pair| {
        !occupied.contains(pair.1.as_str())
            && (reassigned.contains(&pair.1) || !source.contains(pair) || order.contains_key(pair))
    });
    removed.extend(added.into_iter().map(|(d, p)| (d.to_owned(), p.to_owned())));
    let mut queued: HashSet<_> = sh.deleted_charts.iter().cloned().collect();
    for pair in removed {
        if !occupied.contains(pair.1.as_str()) && queued.insert(pair.clone()) {
            sh.deleted_charts.push(pair);
        }
    }
    if !order.is_empty() {
        sh.deleted_charts
            .sort_by_key(|x| order.get(x).copied().unwrap_or(usize::MAX));
    }
}

impl ChartUndoEdit {
    pub(crate) fn apply(
        &self,
        wb: &mut Workbook,
        label: &str,
        focus: (usize, u32, u32),
        redo: bool,
    ) -> Applied {
        if let Some(sh) = wb.sheets.get_mut(self.sheet) {
            let (recorded, desired, from, to) = if redo {
                (&self.charts_before, &self.charts_after, &self.deleted_before, &self.deleted_after)
            } else {
                (&self.charts_after, &self.charts_before, &self.deleted_after, &self.deleted_before)
            };
            let previous = std::mem::replace(&mut sh.charts, desired.clone());
            let outgoing = previous.iter().enumerate().map(|(i, ch)| (ch, recorded.get(i)));
            reconcile_chart_history(
                sh, &wb.package_revision.sheet_origins, outgoing, 0..desired.len(),
                Some((from.as_slice(), to.as_slice())),
            );
            sh.charts_dirty = true;
        }
        wb.dirty = true;
        Applied {
            touched: Vec::new(),
            style_changes: Vec::new(),
            label: label.to_owned(),
            focus,
            skipped: 0,
            structural: false,
            coord_changed: false,
            refresh_sizes: None,
            merge_changes: Vec::new(),
            merge_conflict: false,
            total_touched: 0,
            recalc_journal: None,
            style_only: false,
        }
    }
}

/// 同一工作表上图表、浮动图片与形状的组合改动（如「定位 → 对象」后一次删除全部对象），
/// 作为一个撤销步骤整体回退。图片删除引起的 `chart.picture_depth` 变化已含在 `charts` 前后快照中，
/// 因此 `pictures.chart_depths` 恒为空。
#[derive(Clone, Debug)]
pub struct CanvasUndoEdit {
    pub sheet: usize,
    pub charts: Option<ChartUndoEdit>,
    pub pictures: Option<PictureEdit>,
    pub shapes: Option<ShapeEdit>,
}

impl CanvasUndoEdit {
    pub fn is_empty(&self) -> bool {
        self.charts.is_none() && self.pictures.is_none() && self.shapes.is_none()
    }

    pub(crate) fn apply(
        &self,
        wb: &mut Workbook,
        label: &str,
        focus: (usize, u32, u32),
        redo: bool,
    ) -> Applied {
        if let Some(charts) = &self.charts {
            charts.apply(wb, label, focus, redo);
        }
        if let Some(sh) = wb.sheets.get_mut(self.sheet) {
            if let Some(pics) = &self.pictures {
                sh.pictures = if redo { pics.after.clone() } else { pics.before.clone() };
                sh.pictures_dirty = true;
            }
            if let Some(shapes) = &self.shapes {
                sh.textboxes = if redo { shapes.after.clone() } else { shapes.before.clone() };
                sh.textboxes_dirty = true;
            }
        }
        wb.dirty = true;
        Applied {
            touched: Vec::new(),
            style_changes: Vec::new(),
            label: label.to_owned(),
            focus,
            skipped: 0,
            structural: false,
            coord_changed: false,
            refresh_sizes: None,
            merge_changes: Vec::new(),
            merge_conflict: false,
            total_touched: 0,
            recalc_journal: None,
            style_only: false,
        }
    }

    fn payload_bytes(&self) -> usize {
        let mut bytes = 512;
        if let Some(edit) = &self.charts {
            bytes += edit.charts_before.iter().map(chart_heap_bytes).sum::<usize>();
            if !edit.charts_before.ptr_eq(&edit.charts_after) {
                bytes += edit.charts_after.iter().map(chart_heap_bytes).sum::<usize>();
            }
        }
        if let Some(edit) = &self.pictures {
            bytes += edit.before.iter().chain(&edit.after).map(|p|
                std::mem::size_of_val(p) + p.data.as_ref().map_or(0, |data| data.len())).sum::<usize>();
        }
        if let Some(edit) = &self.shapes {
            bytes += edit.before.iter().chain(&edit.after).map(|shape|
                std::mem::size_of_val(shape) + shape.text.len() + shape.name.len()).sum::<usize>();
        }
        bytes
    }
}

/// Lossless columnar compaction for large single-sheet `PivotUndoEdit::deltas` (`> 256` unique cells).
/// Preserves every `CellDelta` field (value, formula, before/after style, dynamic flags) bit-for-bit
/// while storing numeric cells at ~8 B/cell instead of ~112 B/`CellDelta` (8–10x smaller in RAM).
struct CompactCellDeltas {
    sheet: usize,
    before_cells: crate::store::Store,
    after_cells: crate::store::Store,
    before_styles: crate::store::CellStyles,
    after_styles: crate::store::CellStyles,
    coords: crate::model::CellJournal,
    dynamic_tracked: crate::model::CellSet<CellRef>,
    before_dynamic: crate::model::CellSet<CellRef>,
    after_dynamic: crate::model::CellSet<CellRef>,
    payload_bytes: usize,
}

impl CompactCellDeltas {
    fn from_deltas(deltas: &[CellDelta]) -> Option<Self> {
        if deltas.len() <= 256 {
            return None;
        }
        let sheet = deltas.first()?.sheet;
        if deltas.iter().any(|d| d.sheet != sheet) {
            return None;
        }
        let mut coords = crate::model::CellJournal::default();
        for d in deltas {
            if !coords.insert(CellRef::new(d.row, d.col)) {
                return None; // Preserve duplicate coordinates verbatim without compaction.
            }
        }
        let mut before_cells = crate::store::Store::default();
        let mut after_cells = crate::store::Store::default();
        let mut before_styles = crate::store::CellStyles::default();
        let mut after_styles = crate::store::CellStyles::default();
        let mut dynamic_tracked = crate::model::CellSet::default();
        let mut before_dynamic = crate::model::CellSet::default();
        let mut after_dynamic = crate::model::CellSet::default();
        let mut arcs = ArcHeapCounter::default();
        for d in deltas {
            let key = CellRef::new(d.row, d.col);
            arcs.add_cell_pair(&d.before, &d.after);
            if !d.before.is_blank() {
                before_cells.set(d.row, d.col, d.before.clone());
            }
            if !d.after.is_blank() {
                after_cells.set(d.row, d.col, d.after.clone());
            }
            if d.before_style != 0 {
                before_styles.insert(key, d.before_style);
            }
            if d.after_style != 0 {
                after_styles.insert(key, d.after_style);
            }
            if let Some((bd, ad)) = d.dynamic {
                dynamic_tracked.insert(key);
                if bd {
                    before_dynamic.insert(key);
                }
                if ad {
                    after_dynamic.insert(key);
                }
            }
        }
        let payload_bytes = before_cells.unique_payload_bytes()
            + after_cells.unique_payload_bytes()
            + before_styles.payload_bytes()
            + after_styles.payload_bytes()
            + coords.payload_bytes()
            + arcs.bytes();
        Some(Self {
            sheet,
            before_cells,
            after_cells,
            before_styles,
            after_styles,
            coords,
            dynamic_tracked,
            before_dynamic,
            after_dynamic,
            payload_bytes,
        })
    }

    fn into_deltas(self) -> Vec<CellDelta> {
        let mut out = Vec::with_capacity(self.coords.len());
        let has_dyn = !self.dynamic_tracked.is_empty();
        for key in self.coords.iter() {
            let before = self
                .before_cells
                .get_view(key.row, key.col)
                .map(|v| v.to_cow().into_owned())
                .unwrap_or_default();
            let after = self
                .after_cells
                .get_view(key.row, key.col)
                .map(|v| v.to_cow().into_owned())
                .unwrap_or_default();
            let before_style = self.before_styles.get(&key).copied().unwrap_or(0);
            let after_style = self.after_styles.get(&key).copied().unwrap_or(0);
            let dynamic = if has_dyn && self.dynamic_tracked.contains(&key) {
                Some((
                    self.before_dynamic.contains(&key),
                    self.after_dynamic.contains(&key),
                ))
            } else {
                None
            };
            out.push(CellDelta {
                sheet: self.sheet,
                row: key.row,
                col: key.col,
                before,
                after,
                before_style,
                after_style,
                dynamic,
            });
        }
        out
    }
}

enum CompactPivotDeltas {
    Compact(CompactCellDeltas),
    Raw(Vec<CellDelta>),
}

/// Buried `TxDelta::Pivot` entry compacted in RAM: columnar cell deltas + `Arc`-deduplicated
/// `PivotTableModel` snapshots across consecutive pivot operations. Always inflated lazily back
/// to `Entry::Tx(TxDelta::Pivot)` when uncovered at the top of `done` or `undone`, preserving
/// `peek_pivot_undo` and 100% lossless undo/redo fidelity.
struct CompactPivotAction {
    label: String,
    focus: (usize, u32, u32),
    by_site: u32,
    relocation: Option<Box<PivotMoveEdit>>,
    target_sheet: usize,
    inserted_sheets: Vec<(usize, Sheet)>,
    deltas: CompactPivotDeltas,
    col_widths: Vec<(u32, Option<f32>, Option<f32>)>,
    linked_charts: Vec<PivotChartData>,
    pivots_before: Vec<std::sync::Arc<crate::pivot_engine::PivotTableModel>>,
    pivots_after: Vec<std::sync::Arc<crate::pivot_engine::PivotTableModel>>,
    removed_before: Vec<String>,
    removed_after: Vec<String>,
}

impl CompactPivotAction {
    fn from_tx_action(
        action: TxAction,
        edit: PivotUndoEdit,
        reuse_pool: &[std::sync::Arc<crate::pivot_engine::PivotTableModel>],
    ) -> (Self, usize) {
        let mut pool: Vec<std::sync::Arc<crate::pivot_engine::PivotTableModel>> =
            reuse_pool.to_vec();
        let mut intern_pivot = |m: crate::pivot_engine::PivotTableModel| -> std::sync::Arc<crate::pivot_engine::PivotTableModel> {
            if let Some(existing) = pool.iter().find(|p| ***p == m) {
                return std::sync::Arc::clone(existing);
            }
            let arc = std::sync::Arc::new(m);
            pool.push(std::sync::Arc::clone(&arc));
            arc
        };
        let mut pivots_before = Vec::with_capacity(edit.pivots_before.len());
        for p in edit.pivots_before {
            pivots_before.push(intern_pivot(p));
        }
        let mut pivots_after = Vec::with_capacity(edit.pivots_after.len());
        for p in edit.pivots_after {
            pivots_after.push(intern_pivot(p));
        }
        // Physical RAM shares identical PivotTableModels via `Arc`, while logical budget
        // conservatively accounts for each entry's pivot references so FIFO eviction of an
        // older entry never undercounts retained models in newer entries.
        let pivot_budget_bytes: usize = pivots_before
            .iter()
            .chain(&pivots_after)
            .map(|a| a.heap_bytes())
            .sum();
        let (deltas, delta_bytes) = if let Some(compact) = CompactCellDeltas::from_deltas(&edit.deltas) {
            let b = compact.payload_bytes;
            (CompactPivotDeltas::Compact(compact), b)
        } else {
            let mut raw = edit.deltas;
            raw.shrink_to_fit();
            let mut arcs = ArcHeapCounter::default();
            for d in &raw {
                arcs.add_cell_pair(&d.before, &d.after);
            }
            let b = raw.capacity() * std::mem::size_of::<CellDelta>() + arcs.bytes();
            (CompactPivotDeltas::Raw(raw), b)
        };
        let mut col_widths = edit.col_widths;
        col_widths.shrink_to_fit();
        let mut linked_charts = edit.linked_charts;
        linked_charts.shrink_to_fit();
        let mut inserted_sheets = edit.inserted_sheets;
        inserted_sheets.shrink_to_fit();
        let mut removed_before = edit.removed_before;
        removed_before.shrink_to_fit();
        let mut removed_after = edit.removed_after;
        removed_after.shrink_to_fit();
        let bytes = 512
            + delta_bytes
            + pivot_budget_bytes
            + inserted_sheets
                .iter()
                .map(|(_, s)| s.allocated_bytes() + 1024)
                .sum::<usize>()
            + removed_before
                .iter()
                .chain(&removed_after)
                .map(|s| std::mem::size_of::<String>() + s.capacity())
                .sum::<usize>()
            + edit
                .relocation
                .as_ref()
                .map_or(0, |m| m.references.bytes() + m.annotations.payload_bytes())
            + col_widths.capacity() * std::mem::size_of::<(u32, Option<f32>, Option<f32>)>()
            + linked_charts
                .iter()
                .flat_map(|c| c.before.1.iter().chain(&c.after.1))
                .map(|s| {
                    256 + 8 * (s.vals.len() + s.xv.len() + s.sizes.len())
                        + s.cats.iter().map(|v| 24 + v.len()).sum::<usize>()
                })
                .sum::<usize>();
        (
            Self {
                label: action.label,
                focus: action.focus,
                by_site: action.by_site,
                relocation: edit.relocation,
                target_sheet: edit.target_sheet,
                inserted_sheets,
                deltas,
                col_widths,
                linked_charts,
                pivots_before,
                pivots_after,
                removed_before,
                removed_after,
            },
            bytes,
        )
    }

    fn into_tx_action(self) -> TxAction {
        let deltas = match self.deltas {
            CompactPivotDeltas::Compact(c) => c.into_deltas(),
            CompactPivotDeltas::Raw(r) => r,
        };
        let pivots_before: Vec<_> = self
            .pivots_before
            .into_iter()
            .map(|a| std::sync::Arc::try_unwrap(a).unwrap_or_else(|a| (*a).clone()))
            .collect();
        let pivots_after: Vec<_> = self
            .pivots_after
            .into_iter()
            .map(|a| std::sync::Arc::try_unwrap(a).unwrap_or_else(|a| (*a).clone()))
            .collect();
        TxAction {
            label: self.label,
            focus: self.focus,
            by_site: self.by_site,
            retired_spills: Vec::new(),
            delta: crate::tx::TxDelta::Pivot(Box::new(PivotUndoEdit {
                relocation: self.relocation,
                target_sheet: self.target_sheet,
                inserted_sheets: self.inserted_sheets,
                deltas,
                col_widths: self.col_widths,
                linked_charts: self.linked_charts,
                pivots_before,
                pivots_after,
                removed_before: self.removed_before,
                removed_after: self.removed_after,
            })),
        }
    }
}

fn textbox_heap_bytes(tb: &crate::textbox::TextBox) -> usize {
    std::mem::size_of::<crate::textbox::TextBox>() + tb.text.capacity() + tb.name.capacity()
}

fn chart_heap_bytes(ch: &crate::charts::Chart) -> usize {
    let series_b: usize = ch
        .series
        .iter()
        .map(|s| {
            std::mem::size_of::<crate::charts::Series>()
                + s.name.capacity()
                + s.name_ref.capacity()
                + s.cat_ref.capacity()
                + s.val_ref.capacity()
                + s.size_ref.capacity()
                + s.vals.capacity() * std::mem::size_of::<f64>()
                + s.xv.capacity() * std::mem::size_of::<f64>()
                + s.sizes.capacity() * std::mem::size_of::<f64>()
                + s.cats.capacity() * std::mem::size_of::<String>()
                + s.cats.iter().map(String::capacity).sum::<usize>()
        })
        .sum();
    std::mem::size_of::<crate::charts::Chart>()
        + ch.title.capacity()
        + ch.legend_pos.capacity()
        + ch.part.capacity()
        + ch.drawing.capacity()
        + ch.radar_style.capacity()
        + series_b
}

enum ShapeDiffKind {
    Replace(Vec<(usize, crate::textbox::TextBox, crate::textbox::TextBox)>),
    Append(crate::textbox::TextBox),
    Pop(crate::textbox::TextBox),
}

/// Compact diff representation for pure shape-only `Action`s (avoids cloning all 24x2 `TextBox`es
/// on every shape drag/resize/recolor across long sessions).
struct ShapeDiffAction {
    label: String,
    focus: (usize, u32, u32),
    by_site: u32,
    sheet: usize,
    kind: ShapeDiffKind,
}

impl ShapeDiffAction {
    fn from_action(action: &Action) -> Option<(Self, usize)> {
        if !action.deltas.is_empty()
            || action.snap_before.is_some()
            || action.snap_after.is_some()
            || action.merges.is_some()
            || action.pictures.is_some()
            || action.refresh_sizes.is_some()
        {
            return None;
        }
        let sh = action.shapes.as_ref()?;
        let (kind, bytes) = if sh.before.len() == sh.after.len() {
            let diffs: Vec<(usize, crate::textbox::TextBox, crate::textbox::TextBox)> = sh
                .before
                .iter()
                .zip(&sh.after)
                .enumerate()
                .filter(|(_, (b, a))| b != a)
                .map(|(i, (b, a))| (i, b.clone(), a.clone()))
                .collect();
            if diffs.is_empty() || diffs.len() * 2 >= sh.before.len() + sh.after.len() {
                return None;
            }
            let bytes: usize = 64
                + diffs
                    .iter()
                    .map(|(_, b, a)| {
                        std::mem::size_of::<usize>() + textbox_heap_bytes(b) + textbox_heap_bytes(a)
                    })
                    .sum::<usize>();
            (ShapeDiffKind::Replace(diffs), bytes)
        } else if sh.before.len() + 1 == sh.after.len() && sh.after[..sh.before.len()] == sh.before[..] {
            let added = sh.after.last()?.clone();
            let bytes = 64 + textbox_heap_bytes(&added);
            (ShapeDiffKind::Append(added), bytes)
        } else if sh.after.len() + 1 == sh.before.len() && sh.before[..sh.after.len()] == sh.after[..] {
            let removed = sh.before.last()?.clone();
            let bytes = 64 + textbox_heap_bytes(&removed);
            (ShapeDiffKind::Pop(removed), bytes)
        } else {
            return None;
        };
        Some((
            Self {
                label: action.label.clone(),
                focus: action.focus,
                by_site: action.by_site,
                sheet: sh.sheet,
                kind,
            },
            bytes,
        ))
    }

    fn apply(&self, sheets: &mut [Sheet], redo: bool) -> Applied {
        if let Some(sheet) = sheets.get_mut(self.sheet) {
            match &self.kind {
                ShapeDiffKind::Replace(diffs) => {
                    for (idx, before, after) in diffs {
                        if let Some(slot) = sheet.textboxes.get_mut(*idx) {
                            *slot = if redo { after.clone() } else { before.clone() };
                        }
                    }
                }
                ShapeDiffKind::Append(tb) => {
                    if redo {
                        sheet.textboxes.push(tb.clone());
                    } else {
                        sheet.textboxes.pop();
                    }
                }
                ShapeDiffKind::Pop(tb) => {
                    if redo {
                        sheet.textboxes.pop();
                    } else {
                        sheet.textboxes.push(tb.clone());
                    }
                }
            }
            sheet.textboxes_dirty = true;
        }
        Applied {
            touched: Vec::new(),
            label: self.label.clone(),
            focus: self.focus,
            skipped: 0,
            structural: false,
            coord_changed: false,
            refresh_sizes: None,
            style_changes: Vec::new(),
            merge_changes: Vec::new(),
            merge_conflict: false,
            total_touched: 0,
            recalc_journal: None,
            style_only: false,
        }
    }
}

enum ChartDiffKind {
    Replace(Vec<(usize, crate::charts::Chart, crate::charts::Chart)>),
    Append(crate::charts::Chart),
    Pop(crate::charts::Chart),
}

/// Compact diff representation for `TxDelta::Chart` (stores only changed/appended/removed charts
/// instead of cloning all untouched charts and their cached `Series` arrays on every chart edit).
struct ChartDiffAction {
    label: String,
    focus: (usize, u32, u32),
    by_site: u32,
    sheet: usize,
    kind: ChartDiffKind,
    deleted: Option<(Vec<(String, String)>, Vec<(String, String)>)>,
}

impl ChartDiffAction {
    fn from_edit(
        label: String,
        focus: (usize, u32, u32),
        by_site: u32,
        edit: &ChartUndoEdit,
    ) -> Option<(Self, usize)> {
        let b = edit.charts_before.as_slice();
        let a = edit.charts_after.as_slice();
        let (kind, mut bytes) = if b.len() == a.len() {
            let diffs: Vec<(usize, crate::charts::Chart, crate::charts::Chart)> = b
                .iter()
                .zip(a)
                .enumerate()
                .filter(|(_, (cb, ca))| cb != ca)
                .map(|(i, (cb, ca))| (i, cb.clone(), ca.clone()))
                .collect();
            if diffs.is_empty() || diffs.len() * 2 >= b.len() + a.len() {
                return None;
            }
            let sz: usize = 128
                + diffs
                    .iter()
                    .map(|(_, cb, ca)| std::mem::size_of::<usize>() + chart_heap_bytes(cb) + chart_heap_bytes(ca))
                    .sum::<usize>();
            (ChartDiffKind::Replace(diffs), sz)
        } else if b.len() + 1 == a.len() && a[..b.len()] == b[..] {
            let added = a.last()?.clone();
            let sz = 128 + chart_heap_bytes(&added);
            (ChartDiffKind::Append(added), sz)
        } else if a.len() + 1 == b.len() && b[..a.len()] == a[..] {
            let removed = b.last()?.clone();
            let sz = 128 + chart_heap_bytes(&removed);
            (ChartDiffKind::Pop(removed), sz)
        } else {
            return None;
        };
        let deleted = if edit.deleted_before != edit.deleted_after {
            bytes += edit
                .deleted_before
                .iter()
                .chain(&edit.deleted_after)
                .map(|(x, y)| 48 + x.len() + y.len())
                .sum::<usize>();
            Some((edit.deleted_before.clone(), edit.deleted_after.clone()))
        } else {
            None
        };
        Some((
            Self {
                label,
                focus,
                by_site,
                sheet: edit.sheet,
                kind,
                deleted,
            },
            bytes,
        ))
    }

    fn apply(&self, wb: &mut Workbook, redo: bool) -> Applied {
        if let Some(sh) = wb.sheets.get_mut(self.sheet) {
            let mut previous = Vec::new();
            let mut changed = Vec::new();
            match &self.kind {
                ChartDiffKind::Replace(diffs) => {
                    for (idx, cb, ca) in diffs {
                        if let Some(slot) = sh.charts.get_mut(*idx) {
                            let (source, target) = if redo { (cb, ca) } else { (ca, cb) };
                            previous.push((std::mem::replace(slot, target.clone()), source));
                            changed.push(*idx);
                        }
                    }
                }
                ChartDiffKind::Append(ch) | ChartDiffKind::Pop(ch) => {
                    if matches!(&self.kind, ChartDiffKind::Append(_)) == redo {
                        changed.push(sh.charts.len());
                        sh.charts.push(ch.clone());
                    } else if let Some(value) = sh.charts.pop() {
                        previous.push((value, ch));
                    }
                }
            }
            let deletion = self.deleted.as_ref().map(|(db, da)| {
                let (from, to) = if redo { (db, da) } else { (da, db) };
                (from.as_slice(), to.as_slice())
            });
            let outgoing = previous.iter().map(|(ch, source)| (ch, Some(*source)));
            reconcile_chart_history(
                sh, &wb.package_revision.sheet_origins, outgoing, changed.into_iter(), deletion,
            );
            sh.charts_dirty = true;
        }
        wb.dirty = true;
        Applied {
            touched: Vec::new(),
            style_changes: Vec::new(),
            label: self.label.clone(),
            focus: self.focus,
            skipped: 0,
            structural: false,
            coord_changed: false,
            refresh_sizes: None,
            merge_changes: Vec::new(),
            merge_conflict: false,
            total_touched: 0,
            recalc_journal: None,
            style_only: false,
        }
    }
}

fn was_inherited(before: &[(usize, crate::model::CellJournal)], d: &CellDelta) -> bool {
    d.before_style != d.after_style && before.iter().any(|(si, mask)| {
        *si == d.sheet && mask.contains(&CellRef::new(d.row, d.col))
    })
}

struct CellsEntry {
    action: Action,
    inherited_before: Vec<(usize, crate::model::CellJournal)>,
    permutation: Option<crate::data_tools::LinePermutation>,
    arrays: Vec<ArrayEdit>,
    notes: Option<NoteUndoEdit>,
}

enum Entry {
    Cells(EntryStamp, Box<CellsEntry>),
    Tx(EntryStamp, Box<TxAction>),
    CompactPivot(EntryStamp, Box<CompactPivotAction>),
    ShapeDiff(EntryStamp, Box<ShapeDiffAction>),
    ChartDiff(EntryStamp, Box<ChartDiffAction>),
    CowBatch(EntryStamp, Box<CowBatchAction>),
    NumericSort(EntryStamp, Box<NumericSortAction>),
}

#[cfg(test)]
pub(crate) fn entry_size_diagnostics() -> Vec<(&'static str, usize)> {
    vec![
        ("Entry", std::mem::size_of::<Entry>()),
        ("EntryStamp", std::mem::size_of::<EntryStamp>()),
        ("CellsEntry", std::mem::size_of::<CellsEntry>()),
        ("Action", std::mem::size_of::<Action>()),
        ("TxAction", std::mem::size_of::<TxAction>()),
        ("TxDelta", std::mem::size_of::<crate::tx::TxDelta>()),
        ("NumericSortAction", std::mem::size_of::<NumericSortAction>()),
    ]
}

/// 一步可撤销动作的概况：动作名、位置、涉及格数；只改一格时附带前后内容。
#[derive(Clone, Debug)]
pub struct StepInfo {
    pub id: u64,
    pub label: String,
    pub sheet: usize,
    /// 涉及单元格的外接矩形；图表、改表名等不针对单元格的动作为 `None`
    pub area: Option<MergeRect>,
    pub cells: u64,
    pub single: Option<(Cell, Cell)>,
}

/// 外接矩形累加器；只统计首个涉及的工作表，格数按全部工作表合计。
#[derive(Default)]
struct StepArea {
    sheet: Option<usize>,
    area: Option<MergeRect>,
    cells: u64,
}

impl StepArea {
    fn add(&mut self, sheet: usize, r: MergeRect, cells: u64) {
        self.cells += cells;
        if *self.sheet.get_or_insert(sheet) == sheet {
            self.area = Some(self.area.map_or(r, |a| {
                (a.0.min(r.0), a.1.min(r.1), a.2.max(r.2), a.3.max(r.3))
            }));
        }
    }

    fn add_deltas<'a>(&mut self, deltas: impl IntoIterator<Item = &'a CellDelta>) {
        for d in deltas {
            self.add(d.sheet, (d.row, d.col, d.row, d.col), 1);
        }
    }

    fn add_merges(&mut self, edit: &MergeEdit) {
        for s in &edit.sheets {
            for &r in s.added.iter().chain(&s.removed) {
                self.add(s.sheet, r, u64::from(r.2 - r.0 + 1) * u64::from(r.3 - r.1 + 1));
            }
        }
    }
}

impl Entry {
    fn step_info(&self) -> StepInfo {
        use crate::tx::TxDelta;
        let mut acc = StepArea::default();
        let mut single: Option<&CellDelta> = None;
        let focus = match self {
            Self::Cells(_, c) => {
                acc.add_deltas(&c.action.deltas);
                single = c.action.deltas.first();
                if acc.cells == 0 && let Some(m) = &c.action.merges {
                    acc.add_merges(m);
                }
                c.action.focus
            }
            Self::Tx(_, a) => {
                match &a.delta {
                    TxDelta::CellBatch { deltas, rich, .. } => {
                        acc.add_deltas(deltas.iter());
                        single = deltas.first();
                        if deltas.is_empty() {
                            for d in rich {
                                acc.add(d.sheet, (d.row, d.col, d.row, d.col), 1);
                            }
                        }
                    }
                    TxDelta::SparseShift { deltas, .. } => {
                        acc.add_deltas(deltas.iter());
                    }
                    TxDelta::DataTable { deltas, rich, .. } => {
                        acc.add_deltas(deltas.iter());
                        if deltas.is_empty() {
                            for d in rich {
                                acc.add(d.sheet, (d.row, d.col, d.row, d.col), 1);
                            }
                        }
                    }
                    _ => {}
                }
                a.focus
            }
            Self::CowBatch(_, a) => {
                for part in a.iter_sheets() {
                    let n = part.all_mask.len().saturating_sub(part.excluded.len()) as u64;
                    if let Some(r) = part.all_mask.bounds().filter(|_| n > 0) {
                        acc.add(part.sheet, r, n);
                    }
                }
                if acc.cells == 0 && let Some(m) = &a.merges {
                    acc.add_merges(m);
                }
                a.focus
            }
            Self::NumericSort(_, a) => {
                let (sheet, region) = (a.sort.sheet(), a.sort.region());
                let (r1, c1, r2, c2) = region;
                acc.add(sheet, region, u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1));
                a.focus
            }
            Self::CompactPivot(_, a) => a.focus,
            Self::ShapeDiff(_, a) => (a.sheet, a.focus.1, a.focus.2),
            Self::ChartDiff(_, a) => (a.sheet, a.focus.1, a.focus.2),
        };
        StepInfo {
            id: self.id(),
            label: self.label().to_string(),
            sheet: acc.sheet.unwrap_or(focus.0),
            area: acc.area,
            cells: acc.cells,
            single: single.filter(|_| acc.cells == 1).map(|d| (d.before.clone(), d.after.clone())),
        }
    }

    fn cells(
        stamp: EntryStamp,
        action: Action,
        permutation: Option<crate::data_tools::LinePermutation>,
        arrays: Option<ArrayEdit>,
        notes: Option<NoteUndoEdit>,
    ) -> Self {
        Self::cells_with_arrays(
            stamp,
            action,
            permutation,
            arrays.into_iter().collect(),
            notes,
        )
    }

    fn cells_with_arrays(
        stamp: EntryStamp,
        action: Action,
        permutation: Option<crate::data_tools::LinePermutation>,
        arrays: Vec<ArrayEdit>,
        notes: Option<NoteUndoEdit>,
    ) -> Self {
        Self::Cells(
            stamp,
            Box::new(CellsEntry {
                inherited_before: Vec::new(),
                action,
                permutation,
                arrays,
                notes,
            }),
        )
    }

    fn id(&self) -> u64 { self.stamp().id }

    fn stamp(&self) -> &EntryStamp {
        match self {
            Self::Cells(s, _)
            | Self::Tx(s, _)
            | Self::CompactPivot(s, _)
            | Self::ShapeDiff(s, _)
            | Self::ChartDiff(s, _)
            | Self::CowBatch(s, _)
            | Self::NumericSort(s, _) => s,
        }
    }

    fn stamp_mut(&mut self) -> &mut EntryStamp {
        match self {
            Self::Cells(s, _)
            | Self::Tx(s, _)
            | Self::CompactPivot(s, _)
            | Self::ShapeDiff(s, _)
            | Self::ChartDiff(s, _)
            | Self::CowBatch(s, _)
            | Self::NumericSort(s, _) => s,
        }
    }

    /// A DISPIMG batch owns its formulas and bytes together. Refuse stale input,
    /// style or image identities before ordinary per-cell replay can skip a subset.
    fn image_replay_matches(
        &self, wb: &Workbook, redo: bool, guard: &mut impl FnMut(usize,u32,u32,&Cell) -> bool,
    ) -> bool {
        let Some(images) = self.stamp().added_images.as_deref() else { return true };
        let images_ok = images.iter().all(|(id, asset)| match wb.cell_images.get(id) {
            Some(current) => current == asset,
            None => redo,
        });
        if !images_ok {
            return false;
        }
        match self {
            Self::Tx(_, tx) => {
                let crate::tx::TxDelta::CellBatch {
                    deltas, sheet_ids, rich, overwritten_spills, inherited_before, vm, arrays,
                } = &tx.delta else {
                    return true;
                };
                sheet_ids.iter().all(|(i, id)| wb.sheets.get(*i).is_some_and(|s| s.identity == *id))
                    && vm_conflicts(vm, &wb.sheets, redo).is_empty()
                    && arrays.iter().all(|arr| {
                        let before_c = crate::peer_meta::canonical_legacy_arrays(&arr.before);
                        let after_c = crate::peer_meta::canonical_legacy_arrays(&arr.after);
                        if before_c == after_c {
                            return true;
                        }
                        let expected = if redo { &before_c } else { &after_c };
                        wb.sheets.get(arr.sheet).is_some_and(|sh| {
                            crate::peer_meta::canonical_legacy_arrays(&sh.arrays) == *expected
                        })
                    })
                    && deltas.iter().all(|d| {
                        let Some(sh) = wb.sheets.get(d.sheet) else { return false };
                        let key = CellRef::new(d.row, d.col);
                        let spill = overwritten_spills.binary_search(&(d.sheet, d.row, d.col)).is_ok();
                        let inherited = inherited_before.iter().any(|(si, mask)| *si == d.sheet && mask.contains(&key));
                        (!spill || sh.spilled.contains(&key) == redo)
                            && (!inherited || sh.explicit_style_of(d.row, d.col).is_none() == redo)
                            && d.can_replay_with_spill(sh, redo, redo && spill, guard)
                    })
                    && rich.iter().all(|d| {
                        let Some(sh) = wb.sheets.get(d.sheet) else { return false };
                        let runs = if redo { &d.before_runs } else { &d.after_runs };
                        sh.rich.get(&(d.row, d.col)) == runs.as_ref()
                    })
            }
            Self::CowBatch(_, batch) => batch.matches_image_replay(wb, redo, guard),
            _ => true, // Legacy object actions have their own replay guards.
        }
    }

    /// Moving workbook references and their cells is one edit. Check the entire
    /// input before undoing the first cell or removing the history entry.
    fn can_replay_move(&self, wb: &Workbook, redo: bool, guard: &mut impl FnMut(usize,u32,u32,&Cell) -> bool) -> bool {
        // A later manual pin may look identical to the original inherited
        // style. Redo must not silently overwrite that intervening edit.
        if redo
            && let Self::Cells(_, cells) = self
            && !cells.inherited_before.is_empty()
            && cells.action.deltas.iter().any(|d| {
                was_inherited(&cells.inherited_before, d)
                    && wb
                        .sheets
                        .get(d.sheet)
                        .is_none_or(|s| s.explicit_style_of(d.row, d.col).is_some())
            })
        {
            return false;
        }
        let Some(refs) = &self.stamp().move_refs else { return true };
        let Self::Cells(_, cell_entry) = self else { return false };
        if refs.has_paste_results() && cell_entry.notes.as_ref()
            .is_some_and(|n| !vm_conflicts(&n.vm, &wb.sheets, redo).is_empty())
        {
            return false;
        }
        refs.matches(wb, redo)
            && refs.allows_paste_results(wb, redo, &cell_entry.action.deltas, guard)
            && cell_entry.action.deltas.iter().all(|d|
                wb.sheets.get(d.sheet).is_some_and(|sh| d.can_replay(sh,redo,guard)))
    }

    fn simple_cells(&self) -> Option<Box<dyn Iterator<Item = (usize, u32, u32)> + '_>> {
        if self.stamp().link_source.is_some() { return None; }
        if self.stamp().move_refs.is_some() { return None; }
        if self.stamp().row_heights.is_some() { return None; }
        match self {
            Self::Cells(_, c)
                if c.arrays.is_empty()
                    && c.notes.is_none()
                    && c.action.snap_before.is_none()
                    && c.action.snap_after.is_none()
                    && c.action.merges.is_none()
                    && c.action.shapes.is_none()
                    && c.action.pictures.is_none()
                    && c.action.refresh_sizes.is_none() =>
            {
                Some(Box::new(c.action.deltas.iter().map(|d| (d.sheet, d.row, d.col))))
            }
            Self::Tx(_, tx) => match &tx.delta {
                crate::tx::TxDelta::CellBatch { deltas, rich, arrays, .. }
                    if arrays.is_empty() =>
                {
                    Some(Box::new(deltas.iter().map(|d| (d.sheet, d.row, d.col))
                        .chain(rich.iter().map(|d| (d.sheet, d.row, d.col)))))
                }
                _ => None,
            },
            Self::CowBatch(_, a)
                if a.row_style_deltas.is_empty()
                    && a.col_style_deltas.is_empty()
                    && a.merges.is_none()
                    && a.dv.is_none()
                    && a.paste_widths.is_none()
                    && a.notes.is_none()
                    && a.refresh_sizes.is_none()
                    && a.iter_sheets().all(|p| p.arrays.is_none()) =>
            {
                Some(Box::new(a.iter_sheets().flat_map(|part| {
                    let sheet = part.sheet;
                    part.all_mask
                        .iter()
                        .filter(|k| !part.excluded.contains(k))
                        .map(move |k| (sheet, k.row, k.col))
                        .chain(part.cell_rich.iter().map(|rd| (rd.sheet, rd.row, rd.col)))
                })))
            }
            Self::NumericSort(_, a) if a.notes.is_none() => Some(Box::new(a.sort.deltas().map(|d| (d.sheet, d.row, d.col)))),
            _ => None,
        }
    }

    fn label(&self) -> &str {
        match self {
            Self::Tx(_, a) => &a.label,
            Self::CompactPivot(_, a) => &a.label,
            Self::ShapeDiff(_, a) => &a.label,
            Self::ChartDiff(_, a) => &a.label,
            Self::Cells(_, c) => &c.action.label,
            Self::CowBatch(_, a) => &a.label,
            Self::NumericSort(_, a) => &a.label,
        }
    }
    fn by_site(&self) -> u32 {
        match self {
            Self::Tx(_, a) => a.by_site,
            Self::CompactPivot(_, a) => a.by_site,
            Self::ShapeDiff(_, a) => a.by_site,
            Self::ChartDiff(_, a) => a.by_site,
            Self::Cells(_, c) => c.action.by_site,
            Self::CowBatch(_, a) => a.by_site,
            Self::NumericSort(_, a) => a.by_site,
        }
    }
}

// Direct O(N) structural in-memory byte-size estimators for undo history budgeting
// (zero `serde_json` serialization on the UI thread).

#[inline]
pub(crate) fn estimate_cell_style_bytes(s: &crate::style::CellStyle) -> usize {
    std::mem::size_of::<crate::style::CellStyle>()
        + s.font.len()
        + s.format.len()
        + s.diagonal.as_ref().map_or(0, |d| d.style.len())
}

#[inline]
pub(crate) fn estimate_note_bytes(n: &crate::notes::Note) -> usize {
    std::mem::size_of::<crate::notes::Note>() + n.text.len() + n.author.len()
}

#[inline]
pub(crate) fn estimate_thread_bytes(t: &crate::notes::ThreadedComment) -> usize {
    std::mem::size_of::<crate::notes::ThreadedComment>()
        + t.entries.capacity() * std::mem::size_of::<crate::notes::ThreadEntry>()
        + t.entries
            .iter()
            .map(|e| e.id.len() + e.author.len() + e.timestamp.len() + e.text.len())
            .sum::<usize>()
}

#[inline]
pub(crate) fn estimate_hyperlink_bytes(h: &crate::hyperlinks::Hyperlink) -> usize {
    std::mem::size_of::<crate::hyperlinks::Hyperlink>()
        + h.target.len()
        + h.location.len()
        + h.tooltip.len()
        + h.attributes.capacity() * std::mem::size_of::<(String, String)>()
        + h.attributes
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>()
}

#[inline]
pub(crate) fn estimate_sparkline_bytes(sp: &crate::sparkline::Sparkline) -> usize {
    std::mem::size_of::<crate::sparkline::Sparkline>()
        + sp.source_sheet.as_ref().map_or(0, String::len)
}

#[inline]
pub(crate) fn estimate_dv_bytes(dv: &crate::dv::DataValidation) -> usize {
    std::mem::size_of::<crate::dv::DataValidation>()
        + dv.ranges.capacity() * std::mem::size_of::<(u32, u32, u32, u32)>()
        + dv.f1.len()
        + dv.f2.len()
        + dv.error_title.len()
        + dv.error_msg.len()
        + dv.prompt_title.len()
        + dv.prompt_msg.len()
}

#[inline]
pub(crate) fn estimate_dv_slice_bytes(dvs: &[crate::dv::DataValidation]) -> usize {
    dvs.iter().map(estimate_dv_bytes).sum()
}

#[inline]
fn estimate_dxf_bytes(d: &crate::cf::Dxf) -> usize {
    std::mem::size_of::<crate::cf::Dxf>()
        + d.font.as_ref().map_or(0, String::len)
        + d.num_fmt.as_ref().map_or(0, String::len)
        + d.border.as_ref().map_or(0, |b| {
            b.sides
                .iter()
                .flatten()
                .map(|(s, _)| s.len())
                .sum::<usize>()
        })
}

#[inline]
fn estimate_cf_rule_bytes(rule: &crate::cf::CfRule) -> usize {
    use crate::cf::CfKind;
    std::mem::size_of::<crate::cf::CfRule>()
        + match &rule.kind {
            CfKind::CellIs { a, b, .. } => a.len() + b.len(),
            CfKind::Text { contains, .. } => contains.len(),
            CfKind::TextMatch { text, .. } => text.len(),
            CfKind::Expr { formula, .. } => formula.len(),
            CfKind::Scale { points } => {
                points.capacity() * std::mem::size_of::<(crate::cf::Cfvo, [u8; 3])>()
                    + points.iter().map(|(v, _)| v.formula.len()).sum::<usize>()
            }
            CfKind::Bar { min, max, .. } => min.formula.len() + max.formula.len(),
            CfKind::IconSet { set, thresholds, .. } => {
                set.len()
                    + thresholds.capacity() * std::mem::size_of::<crate::cf::Cfvo>()
                    + thresholds.iter().map(|v| v.formula.len()).sum::<usize>()
            }
            CfKind::TimePeriod { .. }
            | CfKind::Blanks { .. }
            | CfKind::Errors { .. }
            | CfKind::Dup { .. }
            | CfKind::Top { .. }
            | CfKind::Avg { .. } => 0,
        }
}

#[inline]
pub(crate) fn estimate_cf_block_bytes(block: &crate::cf::CfBlock) -> usize {
    std::mem::size_of::<crate::cf::CfBlock>()
        + block.ranges.capacity() * std::mem::size_of::<(u32, u32, u32, u32)>()
        + block.rules.capacity().saturating_sub(block.rules.len())
            * std::mem::size_of::<crate::cf::CfRule>()
        + block.rules.iter().map(estimate_cf_rule_bytes).sum::<usize>()
}

#[inline]
pub(crate) fn estimate_cf_sheet_bytes(cf: &crate::cf::CfSheet) -> usize {
    std::mem::size_of::<crate::cf::CfSheet>()
        + cf.blocks.capacity().saturating_sub(cf.blocks.len())
            * std::mem::size_of::<crate::cf::CfBlock>()
        + cf.blocks.iter().map(estimate_cf_block_bytes).sum::<usize>()
        + cf.dxfs.capacity().saturating_sub(cf.dxfs.len())
            * std::mem::size_of::<crate::cf::Dxf>()
        + cf.dxfs.iter().map(estimate_dxf_bytes).sum::<usize>()
}

fn estimate_filter_bytes(f: &crate::sort_filter::Filter) -> usize {
    use std::mem::size_of;
    let mut total = size_of::<crate::sort_filter::Filter>();
    for (_, vals) in f.allows.iter() {
        total = total
            .saturating_add(size_of::<(u32, std::collections::HashSet<String>)>())
            .saturating_add(vals.capacity() * size_of::<String>());
        for s in vals {
            total = total.saturating_add(s.len());
        }
    }
    total = total.saturating_add(
        f.criteria.capacity() * size_of::<(u32, crate::sort_filter::Criterion)>(),
    );
    for cr in f.criteria.values() {
        total = total
            .saturating_add(cr.val.len())
            .saturating_add(cr.val2.as_ref().map_or(0, String::len))
            .saturating_add(cr.second.as_ref().map_or(0, |(_, _, v)| v.len()));
    }
    total = total.saturating_add(
        f.date_groups.capacity() * size_of::<(u32, Vec<crate::sort_filter::DateGroupItem>)>(),
    );
    for dg in f.date_groups.values() {
        total = total.saturating_add(dg.capacity() * size_of::<crate::sort_filter::DateGroupItem>());
    }
    total = total
        .saturating_add(
            f.color_filters.capacity() * size_of::<(u32, crate::sort_filter::ColorFilter)>(),
        )
        .saturating_add(
            f.multi_color_filters.capacity()
                * size_of::<(u32, Vec<crate::sort_filter::ColorFilter>)>(),
        );
    for mc in f.multi_color_filters.values() {
        total = total.saturating_add(mc.capacity() * size_of::<crate::sort_filter::ColorFilter>());
    }
    total
        .saturating_add(
            f.top_filters.capacity() * size_of::<(u32, crate::sort_filter::TopFilter)>(),
        )
        .saturating_add(
            f.dynamic_filters.capacity() * size_of::<(u32, crate::sort_filter::DynamicFilter)>(),
        )
}

#[inline]
pub(crate) fn estimate_table_bytes(t: &crate::table::Table) -> usize {
    use std::mem::size_of;
    size_of::<crate::table::Table>()
        + t.name.len()
        + t.display.len()
        + t.columns.capacity() * size_of::<String>()
        + t.columns.iter().map(String::len).sum::<usize>()
        + t.column_ids.capacity() * size_of::<u32>()
        + t.style_name.len()
        + t.totals_fns.capacity() * size_of::<String>()
        + t.totals_fns.iter().map(String::len).sum::<usize>()
        + t.calculated_columns
            .iter()
            .map(|(k, v)| size_of::<(String, String)>() + k.len() + v.len())
            .sum::<usize>()
        + t.filter.as_deref().map_or(0, estimate_filter_bytes)
}

fn estimate_page_setup_bytes(p: &crate::page::PageSetup) -> usize {
    std::mem::size_of::<crate::page::PageSetup>()
        + p.header.len()
        + p.footer.len()
        + p.first_header.len()
        + p.first_footer.len()
        + p.even_header.len()
        + p.even_footer.len()
        + p.watermark.text.len()
        + (p.col_breaks.capacity() + p.row_breaks.capacity()) * std::mem::size_of::<u32>()
}

fn estimate_protected_range_bytes(pr: &crate::protection::ProtectedRange) -> usize {
    std::mem::size_of::<crate::protection::ProtectedRange>()
        + pr.title.len()
        + pr.security_descriptor.len()
        + pr.sqref.capacity() * std::mem::size_of::<(u32, u32, u32, u32)>()
        + pr.algorithm.len()
        + pr.hash.len()
        + pr.salt.len()
}

fn estimate_portable_pivot_bytes(p: &crate::pivot_sync::PortablePivotModel) -> usize {
    use std::mem::size_of;
    let opt_str = |s: &Option<String>| s.as_ref().map_or(0, String::len);
    let paths = |v: &[Vec<String>]| -> usize {
        v.len() * size_of::<Vec<String>>()
            + v.iter()
                .map(|path| {
                    path.capacity() * size_of::<String>()
                        + path.iter().map(String::len).sum::<usize>()
                })
                .sum::<usize>()
    };
    size_of::<crate::pivot_sync::PortablePivotModel>()
        + p.name.len()
        + p.source_sheet.len()
        + p.slicer_display_sheets.capacity() * size_of::<Option<String>>()
        + p.slicer_display_sheets
            .iter()
            .flatten()
            .map(String::len)
            .sum::<usize>()
        + opt_str(&p.imported_part)
        + opt_str(&p.imported_cache)
        + opt_str(&p.source_name)
        + p.label_merges.capacity() * size_of::<crate::merges::MergeRect>()
        + opt_str(&p.preserved_formats_xml)
        + opt_str(&p.preserved_cf_xml)
        + opt_str(&p.preserved_chart_formats_xml)
        + p.options.data_caption.len()
        + opt_str(&p.options.grand_total_caption)
        + p.options.empty_cell_text.len()
        + opt_str(&p.options.error_cell_text)
        + opt_str(&p.options.style_name)
        + p.options.alt_title.len()
        + p.options.alt_desc.len()
        + paths(&p.options.collapsed_rows)
        + paths(&p.options.collapsed_cols)
        + p.options
            .slicer_filters
            .values()
            .map(|v| v.capacity() * size_of::<String>() + v.iter().map(String::len).sum::<usize>())
            .sum::<usize>()
        + p.options.cell_style_overrides.len()
            * (size_of::<crate::pivot_engine::PivotStyleKey>()
                + size_of::<crate::style::CellStyle>()
                + 64)
        + p.spec.rows.capacity() * size_of::<crate::pivot_multi::AxisField>()
        + p.spec.cols.capacity() * size_of::<crate::pivot_multi::AxisField>()
        + p.spec.values.capacity() * size_of::<crate::pivot_multi::ValueField>()
        + p.spec.filters.capacity() * size_of::<crate::pivot_multi::FilterField>()
}

#[inline]
fn estimate_portable_axis_cell_bytes(c: &crate::tx::PortableAxisCell) -> usize {
    std::mem::size_of::<crate::tx::PortableAxisCell>() + c.value.estimated_bytes()
}

fn estimate_structural_undo_delta_bytes(u: &crate::tx::PortableStructuralUndoDelta) -> usize {
    use std::mem::size_of;
    size_of::<crate::tx::PortableStructuralUndoDelta>()
        + u.restored_cells
            .capacity()
            .saturating_sub(u.restored_cells.len())
            * size_of::<crate::tx::PortableAxisCell>()
        + u.restored_cells
            .iter()
            .map(estimate_portable_axis_cell_bytes)
            .sum::<usize>()
        + u.formula_guards.capacity() * size_of::<crate::tx::FormulaGuard>()
        + u.formula_guards
            .iter()
            .map(|g| g.before.estimated_bytes() + g.after.estimated_bytes())
            .sum::<usize>()
        + u.notes.capacity() * size_of::<((u32, u32), Option<crate::notes::Note>)>()
        + u.notes
            .iter()
            .filter_map(|(_, n)| n.as_ref())
            .map(estimate_note_bytes)
            .sum::<usize>()
        + u.threads.capacity() * size_of::<((u32, u32), Option<crate::notes::ThreadedComment>)>()
        + u.threads
            .iter()
            .filter_map(|(_, t)| t.as_ref())
            .map(estimate_thread_bytes)
            .sum::<usize>()
        + u.rich.capacity() * size_of::<((u32, u32), Option<Vec<crate::richtext::RichRun>>)>()
        + u.rich
            .iter()
            .map(|(_, r)| estimate_rich_runs_opt_bytes(r))
            .sum::<usize>()
        + u.hyperlinks.capacity() * size_of::<(usize, (u32, u32), Option<crate::hyperlinks::Hyperlink>)>()
        + u.hyperlinks
            .iter()
            .filter_map(|(_, _, h)| h.as_ref())
            .map(estimate_hyperlink_bytes)
            .sum::<usize>()
        + u.ignored_errors.capacity() * size_of::<((u32, u32), bool)>()
        + u.declared_dynamic.capacity() * size_of::<((u32, u32), bool)>()
        + (u.row_sizes.capacity() + u.col_sizes.capacity()) * size_of::<(u32, u32, Option<f32>)>()
        + (u.row_styles.capacity() + u.col_styles.capacity()) * size_of::<(u32, Option<u16>)>()
        + u.hidden_rows
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<(u32, u32)>())
        + u.hidden_rows_user
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<(u32, u32)>())
        + u.hidden_cols
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<(u32, u32)>())
        + (u.row_levels.capacity() + u.col_levels.capacity()) * size_of::<(u32, u32, Option<u8>)>()
        + u.merges
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<(u32, u32, u32, u32)>())
        + u.merge_deltas.capacity() * size_of::<((u32, u32, u32, u32), bool)>()
        + u.cf
            .iter()
            .map(|(_, c)| size_of::<(usize, crate::cf::CfSheet)>() + estimate_cf_sheet_bytes(c))
            .sum::<usize>()
        + u.dv
            .iter()
            .map(|(_, d)| {
                size_of::<(usize, Vec<crate::dv::DataValidation>)>() + estimate_dv_slice_bytes(d)
            })
            .sum::<usize>()
        + u.tables
            .as_ref()
            .map_or(0, |ts| ts.iter().map(estimate_table_bytes).sum())
        + u.filter
            .as_ref()
            .and_then(Option::as_ref)
            .map_or(0, crate::cell_shift_patch::OverlayFilter::estimated_bytes)
        + u.page.as_deref().map_or(0, estimate_page_setup_bytes)
        + u.arrays
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<((u32, u32), (u32, u32, u32, u32))>())
        + u.scenarios.as_deref().map_or(0, |sc| {
            size_of::<crate::sync::ScenarioState>()
                + sc.sqref.as_ref().map_or(0, String::len)
                + sc.scenarios
                    .iter()
                    .map(|s| {
                        size_of::<crate::cell_shift_patch::PortableScenario>()
                            + s.name.len()
                            + s.comment.len()
                            + s.user.as_ref().map_or(0, String::len)
                            + s.cells.capacity() * size_of::<((u32, u32), String)>()
                            + s.cells.iter().map(|(_, v)| v.len()).sum::<usize>()
                            + s.input_properties
                                .iter()
                                .map(|(_, props)| {
                                    props.capacity() * size_of::<(String, String)>()
                                        + props.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>()
                                })
                                .sum::<usize>()
                    })
                    .sum::<usize>()
        })
        + u.protected_ranges
            .as_ref()
            .map_or(0, |prs| prs.iter().map(estimate_protected_range_bytes).sum())
        + u.sparklines
            .iter()
            .map(|(_, sp)| {
                size_of::<(usize, Vec<crate::sparkline::Sparkline>)>()
                    + sp.iter().map(estimate_sparkline_bytes).sum::<usize>()
            })
            .sum::<usize>()
        + u.charts
            .iter()
            .map(|(_, _, ch, _)| {
                size_of::<(usize, usize, crate::cell_shift_patch::ChartRefsSnapshot, (u32, u32, u32, u32))>()
                    + ch.estimated_bytes()
            })
            .sum::<usize>()
        + u.pictures.capacity() * size_of::<(usize, (u32, u32, u32, u32), [i64; 4])>()
        + u.textboxes.capacity() * size_of::<(usize, (u32, i64, u32, i64), (u32, i64, u32, i64))>()
        + u.textbox_links.capacity() * size_of::<(usize, usize, String)>()
        + u.textbox_links.iter().map(|(_, _, l)| l.len()).sum::<usize>()
        + u.foreign_anchors.capacity()
            * size_of::<(usize, (u32, i64, u32, i64), Option<(u32, i64, u32, i64)>)>()
        + u.display_shapes.capacity()
            * size_of::<(usize, (u32, i64, u32, i64), (u32, i64, u32, i64))>()
        + u.names.as_ref().map_or(0, |ns| {
            ns.capacity() * size_of::<(String, Option<usize>, String)>()
                + ns.iter().map(|(n, _, f)| n.len() + f.len()).sum::<usize>()
        })
        + u.sources
            .iter()
            .map(|(n, g)| size_of::<(String, crate::cell_shift_patch::SourceGeometry)>() + n.len() + g.estimated_bytes())
            .sum::<usize>()
        + u.pivots.as_deref().map_or(0, |pv| {
            pv.models.iter().map(estimate_portable_pivot_bytes).sum::<usize>()
                + pv.removed_parts.capacity() * size_of::<String>()
                + pv.removed_parts.iter().map(String::len).sum::<usize>()
                + pv.shifts.capacity() * size_of::<(String, u8, u32, u32, bool)>()
                + pv.shifts.iter().map(|(s, ..)| s.len()).sum::<usize>()
        })
        + u.biff8_row_ops
            .as_ref()
            .map_or(0, |ops| ops.capacity() * size_of::<crate::model::BiffRowOp>())
}

fn estimate_portable_textbox_bytes(tb: &crate::canvas_sync::PortableTextBox) -> usize {
    std::mem::size_of::<crate::canvas_sync::PortableTextBox>()
        + tb.name.len()
        + tb.text.len()
        + tb.textlink.len()
        + tb.macro_name.len()
        + tb.imported_guides
            .as_ref()
            .map_or(0, |g| g.preset.len() + g.av_lst.len())
}

fn estimate_portable_chart_bytes(ch: &crate::canvas_sync::PortableChart) -> usize {
    use std::mem::size_of;
    let series_bytes: usize = ch
        .series
        .iter()
        .map(|s| {
            size_of::<crate::pivot_sync::PortableChartSeries>()
                + s.name.len()
                + s.name_ref.len()
                + s.cat_ref.len()
                + s.val_ref.len()
                + s.size_ref.len()
                + s.cats.capacity() * size_of::<String>()
                + s.cats.iter().map(String::len).sum::<usize>()
                + (s.vals.capacity() + s.xv.capacity() + s.sizes.capacity())
                    * size_of::<Option<f64>>()
                + s.trendlines.capacity() * size_of::<crate::charts::Trendline>()
                + s.point_colors.capacity() * size_of::<(usize, [u8; 3])>()
                + s.raw_custom_err_bars.capacity() * size_of::<String>()
                + s.raw_custom_err_bars.iter().map(String::len).sum::<usize>()
                + s.raw_dpts.capacity() * size_of::<String>()
                + s.raw_dpts.iter().map(String::len).sum::<usize>()
                + s.raw_dlbls.capacity() * size_of::<String>()
                + s.raw_dlbls.iter().map(String::len).sum::<usize>()
                + s.raw_dlbls_ext.len()
                + s.raw_ser_ext.len()
        })
        .sum();
    size_of::<crate::canvas_sync::PortableChart>()
        + ch.title.len()
        + ch.title_ref.len()
        + ch.extra_refs.capacity() * size_of::<String>()
        + ch.extra_refs.iter().map(String::len).sum::<usize>()
        + ch.legend_pos.len()
        + ch.part.len()
        + ch.drawing.len()
        + ch.radar_style.len()
        + ch.axis_x.len()
        + ch.axis_y.len()
        + ch.y_fmt.len()
        + ch.subtitle.len()
        + ch.source_range.len()
        + ch.pivot_source.len()
        + ch.ref_lines.capacity() * size_of::<crate::charts::ReferenceLine>()
        + ch.ref_lines.iter().map(|r| r.label.len()).sum::<usize>()
        + series_bytes
}

fn estimate_canvas_objects_patch_bytes(p: &crate::tx::CanvasObjectsPatch) -> usize {
    use std::mem::size_of;
    let sheets_bytes: usize = p
        .canvas_sheets
        .iter()
        .map(|cs| {
            let tb = cs.textboxes.as_ref().map_or(0, |d| {
                size_of::<crate::canvas_sync::CanvasTextBoxDiff>()
                    + d.before.iter().map(estimate_portable_textbox_bytes).sum::<usize>()
                    + d.after.iter().map(estimate_portable_textbox_bytes).sum::<usize>()
                    + d.survivor_map.capacity() * size_of::<Option<usize>>()
            });
            let ch = cs.charts.as_ref().map_or(0, |d| {
                size_of::<crate::canvas_sync::CanvasChartDiff>()
                    + d.before.iter().map(estimate_portable_chart_bytes).sum::<usize>()
                    + d.after.iter().map(estimate_portable_chart_bytes).sum::<usize>()
                    + (d.deleted_before.capacity() + d.deleted_after.capacity())
                        * size_of::<(String, String)>()
                    + d.deleted_before
                        .iter()
                        .chain(&d.deleted_after)
                        .map(|(a, b)| a.len() + b.len())
                        .sum::<usize>()
                    + d.survivor_map.capacity() * size_of::<Option<usize>>()
            });
            let pic = cs.pictures.as_ref().map_or(0, |d| {
                size_of::<crate::canvas_sync::CanvasPictureDiff>()
                    + (d.before.capacity() + d.after.capacity())
                        * size_of::<crate::canvas_sync::PortablePictureMeta>()
                    + d.before
                        .iter()
                        .chain(&d.after)
                        .map(|m| m.part.len() + m.ext.len() + m.name.len())
                        .sum::<usize>()
                    + d.survivor_map.capacity() * size_of::<Option<usize>>()
                    + d.chart_depths.capacity() * size_of::<crate::canvas_sync::ChartDepthChange>()
                    + d.chart_depths.iter().map(|c| c.chart_part.len()).sum::<usize>()
            });
            size_of::<crate::canvas_sync::CanvasSheetPatch>() + tb + ch + pic
        })
        .sum();
    let assets_bytes: usize = p
        .picture_assets
        .iter()
        .map(|(k, v)| size_of::<(String, String)>() + k.len() + v.len())
        .sum();
    let embed_bytes = p.cell_embed.as_ref().map_or(0, |e| {
        size_of::<crate::canvas_sync::CanvasCellEmbed>()
            + e.before.estimated_bytes()
            + e.after.estimated_bytes()
            + estimate_rich_runs_opt_bytes(&e.before_rich)
            + e.image_id.len()
            + e.image_asset.data.len()
            + e.image_asset.alt.len()
            + e.image_asset.ext.len()
    });
    size_of::<crate::tx::CanvasObjectsPatch>()
        + p.label.len()
        + p.sheet_names.capacity() * size_of::<(usize, String)>()
        + p.sheet_names.iter().map(|(_, n)| n.len()).sum::<usize>()
        + sheets_bytes
        + assets_bytes
        + embed_bytes
        + p.cell_release.as_ref().map_or(0, crate::canvas_sync::CanvasCellRelease::estimated_bytes)
}

pub(crate) fn estimate_table_patch_bytes(p: &crate::tx::TablePatch) -> usize {
    use std::mem::size_of;
    let sheet_tables_bytes: usize = p
        .sheet_tables
        .iter()
        .map(|st| {
            size_of::<crate::tx::TableSheetState>()
                + st.before_tables.iter().map(estimate_table_bytes).sum::<usize>()
                + st.after_tables.iter().map(estimate_table_bytes).sum::<usize>()
        })
        .sum();
    let cells_bytes: usize = p
        .cells
        .capacity()
        .saturating_sub(p.cells.len())
        * size_of::<crate::cell_shift_patch::ShiftCell>()
        + p.cells
            .iter()
            .map(crate::cell_shift_patch::ShiftCell::estimated_bytes)
            .sum::<usize>();
    let rich_bytes: usize = p.rich.capacity() * size_of::<crate::tx::TableRichDelta>()
        + p.rich
            .iter()
            .map(|r| estimate_rich_runs_opt_bytes(&r.before) + estimate_rich_runs_opt_bytes(&r.after))
            .sum::<usize>();
    size_of::<crate::tx::TablePatch>()
        + p.sheet_names.capacity() * size_of::<(usize, String)>()
        + p.sheet_names.iter().map(|(_, n)| n.len()).sum::<usize>()
        + sheet_tables_bytes
        + p.before_filter
            .as_ref()
            .map_or(0, crate::cell_shift_patch::OverlayFilter::estimated_bytes)
        + p.after_filter
            .as_ref()
            .map_or(0, crate::cell_shift_patch::OverlayFilter::estimated_bytes)
        + cells_bytes
        + rich_bytes
        + p.table_name.len()
        + p.label.len()
}

fn estimate_sheet_tab_patch_bytes(p: &crate::tx::SheetTabPatch) -> usize {
    use crate::tx::SheetTabOp;
    use std::mem::size_of;
    let ops_bytes: usize = p
        .ops
        .iter()
        .map(|op| {
            size_of::<SheetTabOp>()
                + match op {
                    SheetTabOp::Insert { sheet, .. } => {
                        let s = sheet.as_ref();
                        size_of::<crate::tx::PortableNewSheet>()
                            + s.name.len()
                            + s.style_palette.capacity()
                                * size_of::<(crate::style::CellStyle, bool)>()
                            + s.style_palette
                                .iter()
                                .map(|(st, _)| estimate_cell_style_bytes(st))
                                .sum::<usize>()
                            + s.cells.capacity() * size_of::<crate::tx::PortableSheetCell>()
                            + s.cells
                                .iter()
                                .map(|c| {
                                    c.value.text_payload_len()
                                        + match &c.value {
                                            crate::sync::ValueWire::Error(e) => e.len(),
                                            _ => 0,
                                        }
                                        + c.formula.as_ref().map_or(0, String::len)
                                        + estimate_rich_runs_opt_bytes(&c.rich)
                                        + c.hyperlink
                                            .as_ref()
                                            .map_or(0, estimate_hyperlink_bytes)
                                        + c.note.as_ref().map_or(0, estimate_note_bytes)
                                        + c.thread.as_ref().map_or(0, estimate_thread_bytes)
                                })
                                .sum::<usize>()
                            + (s.col_widths.capacity() + s.row_heights.capacity())
                                * size_of::<(u32, f32)>()
                            + s.merges.capacity() * size_of::<(u32, u32, u32, u32)>()
                            + s.filter.as_ref().map_or(
                                0,
                                crate::cell_shift_patch::OverlayFilter::estimated_bytes,
                            )
                            + s.cell_images
                                .iter()
                                .map(|(id, asset)| {
                                    size_of::<(String, crate::cell_images::CellImage)>()
                                        + id.len()
                                        + asset.data.len()
                                        + asset.alt.len()
                                        + asset.ext.len()
                                })
                                .sum::<usize>()
                    }
                    SheetTabOp::Rename { old_name, new_name, .. } => old_name.len() + new_name.len(),
                    SheetTabOp::Delete { name, .. } => name.len(),
                    SheetTabOp::Move { .. } => 0,
                    SheetTabOp::Duplicate { from_name, new_name, .. } => {
                        from_name.len() + new_name.len()
                    }
                    SheetTabOp::Visibility { name, .. } => name.len(),
                }
        })
        .sum();
    size_of::<crate::tx::SheetTabPatch>()
        + (p.base_sheets.capacity() + p.after_sheets.capacity()) * size_of::<String>()
        + p.base_sheets
            .iter()
            .chain(&p.after_sheets)
            .map(String::len)
            .sum::<usize>()
        + ops_bytes
}

pub(crate) fn estimate_tx_patch_bytes(patch: &crate::tx::TxPatch) -> usize {
    use crate::tx::TxPatch;
    use std::mem::size_of;
    match patch {
        TxPatch::ConditionalPaste(p) => p.estimated_bytes(),
        TxPatch::CellShift(p) => p.estimated_bytes(),
        TxPatch::AxisPermute(p) => {
            size_of::<crate::tx::AxisPermutePatch>()
                + p.sheet_names.capacity() * size_of::<(usize, String)>()
                + p.sheet_names.iter().map(|(_, n)| n.len()).sum::<usize>()
        }
        TxPatch::DefinedNames(p) => {
            size_of::<crate::tx::DefinedNamesPatch>()
                + p.sheet_names.capacity() * size_of::<(usize, String)>()
                + p.sheet_names.iter().map(|(_, n)| n.len()).sum::<usize>()
                + (p.before.capacity() + p.after.capacity())
                    * size_of::<(String, Option<usize>, String)>()
                + p.before
                    .iter()
                    .chain(&p.after)
                    .map(|(n, _, f)| n.len() + f.len())
                    .sum::<usize>()
        }
        TxPatch::SheetTab(p) => estimate_sheet_tab_patch_bytes(p),
        TxPatch::CanvasObjects(p) => estimate_canvas_objects_patch_bytes(p),
        TxPatch::Table(p) => estimate_table_patch_bytes(p),
        TxPatch::DeleteRowIntervals(p) => {
            size_of::<crate::tx::DeleteRowIntervalsPatch>()
                + p.sheet_names.capacity() * size_of::<(usize, String)>()
                + p.sheet_names.iter().map(|(_, n)| n.len()).sum::<usize>()
                + p.delete_row_intervals.capacity() * size_of::<(u32, u32)>()
                + p.label.len()
        }
        TxPatch::AxisStructural(p) => {
            size_of::<crate::tx::AxisStructuralPatch>()
                + p.sheet_names.capacity() * size_of::<(usize, String)>()
                + p.sheet_names.iter().map(|(_, n)| n.len()).sum::<usize>()
                + p.label.len()
                + p.style_palette.capacity()
                    * size_of::<(crate::style::CellStyle, crate::cell_shift_patch::StyleExtras)>()
                + p.style_palette
                    .iter()
                    .map(|(st, ex)| estimate_cell_style_bytes(st) + ex.estimated_bytes())
                    .sum::<usize>()
                + p.forward_cells
                    .capacity()
                    .saturating_sub(p.forward_cells.len())
                    * size_of::<crate::tx::PortableAxisCell>()
                + p.forward_cells
                    .iter()
                    .map(estimate_portable_axis_cell_bytes)
                    .sum::<usize>()
                + estimate_structural_undo_delta_bytes(&p.undo)
        }
        TxPatch::DeleteBandRows(p) => {
            size_of::<crate::tx::DeleteBandRowsPatch>()
                + p.sheet_names.iter().map(|(_, n)| size_of::<(usize, String)>() + n.len()).sum::<usize>()
                + p.bands.iter().map(|b| size_of_val(b) + size_of_val(&b.rows[..])).sum::<usize>()
                + p.removed_vm.len() * size_of::<(u32, u32, u32)>()
                + p.label.len()
                + p.style_palette
                    .iter()
                    .map(|(st, ex)| estimate_cell_style_bytes(st) + ex.estimated_bytes())
                    .sum::<usize>()
                + p.undo.as_deref().map_or(0, estimate_structural_undo_delta_bytes)
        }
        TxPatch::Subtotal(p) => {
            size_of::<crate::tx::SubtotalPatch>()
                + p.sheet_names.capacity() * size_of::<(usize, String)>()
                + p.sheet_names.iter().map(|(_, n)| n.len()).sum::<usize>()
                + p.delete_intervals.capacity() * size_of::<(u32, u32)>()
                + p.insert_positions.capacity() * size_of::<u32>()
                + p.style_palette.capacity()
                    * size_of::<(crate::style::CellStyle, crate::cell_shift_patch::StyleExtras)>()
                + p.style_palette
                    .iter()
                    .map(|(st, ex)| estimate_cell_style_bytes(st) + ex.estimated_bytes())
                    .sum::<usize>()
                + p.written_cells
                    .capacity()
                    .saturating_sub(p.written_cells.len())
                    * size_of::<crate::tx::PortableAxisCell>()
                + p.written_cells
                    .iter()
                    .map(estimate_portable_axis_cell_bytes)
                    .sum::<usize>()
                + p.after_row_levels.capacity() * size_of::<(u32, u32, Option<u8>)>()
                + p.after_row_breaks
                    .as_ref()
                    .map_or(0, |b| b.capacity() * size_of::<u32>())
                + estimate_structural_undo_delta_bytes(&p.undo)
        }
    }
}

/// Unified reversible transaction undo entry backing sparse shifts, compressed
/// structural history, collaborative room patches, and sheet-tab operations.
struct TxAction {
    label: String,
    focus: (usize, u32, u32),
    by_site: u32,
    retired_spills: Vec<crate::tx::RetiredSpill>,
    delta: crate::tx::TxDelta,
}

impl TxAction {
    /// Clearing one end of a sparse shift while skipping the other can destroy data.
    /// Check all cells and rewritten formulas before replaying either end.
    fn apply_sparse_shift(
        &self,
        sheets: &mut [Sheet],
        redo: bool,
        mut guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<Applied> {
        let crate::tx::TxDelta::SparseShift {
            deltas,
            sheet_ids,
            focus_sheet,
            manual_ray,
        } = &self.delta
        else {
            return None;
        };
        let mut applied = Applied {
            touched: Vec::new(),
            label: self.label.clone(),
            focus: self.focus,
            skipped: 0,
            structural: false,
            coord_changed: true,
            refresh_sizes: None,
            style_changes: Vec::new(),
            merge_changes: Vec::new(),
            merge_conflict: false,
            total_touched: 0,
            recalc_journal: None,
            style_only: false,
        };
        if sheet_ids
            .iter()
            .any(|&(idx, id)| sheets.get(idx).is_none_or(|sheet| sheet.identity != id))
            || deltas
                .iter()
                .any(|d| !d.can_replay(&sheets[d.sheet], redo, &mut guard))
        {
            applied.skipped = deltas.len();
            return Some(applied);
        }
        for delta in deltas.iter() {
            delta.replay(&mut sheets[delta.sheet], redo, &mut applied.style_changes);
            // Only a manual movement owns equal-input cache changes. Formatting
            // history and ordinary automatic recalculation keep their current results.
            if delta.sheet == *focus_sheet
                && delta.before.formula.is_some()
                && delta.before.formula == delta.after.formula
                && manual_ray.is_some_and(|(r1, c1, r2, c2)| {
                    (r1..=r2).contains(&delta.row) && (c1..=c2).contains(&delta.col)
                })
                && !undo_values_eq(&delta.before.value, &delta.after.value)
            {
                let target = if redo { &delta.after } else { &delta.before };
                sheets[delta.sheet].set_formula_cache(delta.row, delta.col, target.value.clone());
            }
            applied.touched.push((delta.sheet, delta.row, delta.col));
        }
        applied.total_touched = applied.touched.len();
        if let Some(sh) = sheets.get_mut(*focus_sheet) {
            sh.coordinates_shifted();
        }
        Some(applied)
    }

    fn apply_cell_batch(
        &mut self,
        sheets: &mut [Sheet],
        redo: bool,
        guard: &mut impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<(Applied, bool, bool, Vec<(usize, crate::sync::SheetMetaKind)>, bool)> {
        let crate::tx::TxDelta::CellBatch {
            deltas,
            sheet_ids,
            rich,
            overwritten_spills,
            inherited_before,
            vm,
            arrays,
        } = &mut self.delta
        else {
            return None;
        };
        let mut touched = Vec::with_capacity(deltas.len());
        // These sets only reconcile side metadata with partially replayed cells.
        // Ordinary batches already have an ordered touched list.
        let binding_conflicts = vm_conflicts(vm, sheets, redo);
        let track_applied = !vm.is_empty() || !rich.is_empty() || !overwritten_spills.is_empty() || !inherited_before.is_empty();
        let mut style_changes = Vec::new();
        let mut touched_spilled = false;
        let mut any_input_changed = false;
        let mut excluded = std::collections::HashSet::new();
        let mut applied_coords = std::collections::HashSet::new();
        let mut skipped_coords = std::collections::HashSet::new();
        let id_matches = |sheet_idx: usize, sh: &Sheet| -> bool {
            sheet_ids
                .iter()
                .find(|&&(idx, _)| idx == sheet_idx)
                .is_none_or(|&(_, id)| sh.identity == id)
        };
        let was_inherited = |d: &CellDelta| was_inherited(inherited_before, d);
        let rich_by_coord: std::collections::HashMap<(usize, u32, u32), usize> = rich
            .iter()
            .enumerate()
            .map(|(idx, rd)| ((rd.sheet, rd.row, rd.col), idx))
            .collect();
        let rich_matches_expected = |si: usize, sheet: &Sheet, r: u32, c: u32| -> bool {
            if !binding_conflicts.is_empty() && binding_conflicts.contains(&(si, (r, c))) {
                return false;
            }
            let Some(&ri) = rich_by_coord.get(&(si, r, c)) else {
                return true;
            };
            let rd = &rich[ri];
            let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
            sheet.rich.get(&(r, c)) == expected_runs.as_ref()
        };

        let changed_arrays: Vec<usize> = arrays
            .iter()
            .enumerate()
            .filter_map(|(ai, arr)| {
                let b = crate::peer_meta::canonical_legacy_arrays(&arr.before);
                let a = crate::peer_meta::canonical_legacy_arrays(&arr.after);
                (b != a).then_some(ai)
            })
            .collect();
        // An anchor can retire every generated tail as a side effect of set().
        // Decide ownership, conflicts and the caller's guard on one pre-state.
        let mut groups = std::collections::HashMap::<_, RetiredMask>::new();
        for owner in &self.retired_spills {
            groups
                .entry(owner.sheet)
                .or_default()
                .add(owner.anchor, owner.shape);
        }
        let owned = |d: &CellDelta| {
            !groups.is_empty()
                && groups
                    .get(&d.sheet)
                    .is_some_and(|mask| mask.cells.contains(&CellRef::new(d.row, d.col)))
        };
        let mut array_sheets = std::collections::HashSet::with_capacity(changed_arrays.len());
        if !changed_arrays.is_empty() || !groups.is_empty() {
            let mut array_conflict = self.retired_spills.iter().any(|owner| {
                sheets.get(owner.sheet).is_none_or(|sh| {
                    sh.spill_shapes.get(&owner.anchor).copied() != redo.then_some(owner.shape)
                })
            });
            for &ai in &changed_arrays {
                let arr = &arrays[ai];
                array_sheets.insert(arr.sheet);
                let Some(sh) = sheets.get(arr.sheet).filter(|s| id_matches(arr.sheet, s)) else {
                    array_conflict = true;
                    break;
                };
                let expected = if redo {
                    crate::peer_meta::canonical_legacy_arrays(&arr.before)
                } else {
                    crate::peer_meta::canonical_legacy_arrays(&arr.after)
                };
                if crate::peer_meta::canonical_legacy_arrays(&sh.arrays) != expected {
                    array_conflict = true;
                    break;
                }
            }
            // A formerly dynamic group must not turn a peer's new fixed
            // declaration into part of this history entry.
            array_conflict |= groups.iter().any(|(si, mask)| {
                !array_sheets.contains(si) && sheets.get(*si).is_some_and(|sh| {
                    mask.intersects_fixed(sh)
                })
            });
            if array_conflict {
                return Some((
                    Applied {
                        touched: Vec::new(),
                        style_changes: Vec::new(),
                        label: self.label.clone(),
                        focus: self.focus,
                        skipped: deltas.len().max(1),
                        structural: false,
                        coord_changed: false,
                        refresh_sizes: None,
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched: 0,
                        recalc_journal: None,
                        style_only: false,
                    },
                    true,
                    false,
                    Vec::new(),
                    true,
                ));
            }
            // Preserve the existing whole-sheet precheck for changed CSE
            // registries. Dynamic groups require just their own members.
            let mut precheck_skipped = 0usize;
            let mut delta_coords_on_arr = std::collections::HashSet::new();
            let blank_guard = Cell::default();
            for d in deltas.iter() {
                let protected = owned(d);
                if !array_sheets.contains(&d.sheet) && !protected {
                    continue;
                }
                delta_coords_on_arr.insert((d.sheet, d.row, d.col));
                let Some(sheet) = sheets.get(d.sheet) else {
                    precheck_skipped += 1;
                    continue;
                };
                let live_spill = sheet.spilled.contains(&CellRef::new(d.row, d.col));
                let was_spill = overwritten_spills.binary_search(&(d.sheet, d.row, d.col)).is_ok();
                if protected && (live_spill != (redo && was_spill)
                    || sheet.is_declared_dynamic_formula(d.row, d.col)
                        != d.dynamic.is_some_and(|(b, a)| if redo { b } else { a }))
                {
                    precheck_skipped += 1;
                    continue;
                }
                let is_cse_tail = redo
                    && !protected
                    && live_spill
                    && changed_arrays
                        .iter()
                        .any(|&ai| arrays[ai].sheet == d.sheet && is_cse_array_tail(&arrays[ai].before, d.row, d.col));
                let ok = if redo {
                    id_matches(d.sheet, sheet)
                        && !(was_spill && !live_spill)
                        && !(was_inherited(d) && sheet.explicit_style_of(d.row, d.col).is_some())
                        && rich_matches_expected(d.sheet, sheet, d.row, d.col)
                        && if is_cse_tail {
                            !sheet.rich.contains_key(&(d.row, d.col))
                                && (d.before_style == d.after_style
                                    || sheet.style_of(d.row, d.col) == d.before_style)
                                && guard(d.sheet, d.row, d.col, &blank_guard)
                        } else {
                            d.can_replay_with_spill(sheet, true, was_spill, guard)
                        }
                } else {
                    id_matches(d.sheet, sheet)
                        && !(was_spill && live_spill)
                        && !(was_inherited(d) && sheet.explicit_style_of(d.row, d.col).is_none())
                        && rich_matches_expected(d.sheet, sheet, d.row, d.col)
                        && d.can_replay(sheet, false, guard)
                };
                if !ok {
                    precheck_skipped += 1;
                }
            }
            let blank = Cell::default();
            for rd in rich.iter() {
                if !array_sheets.contains(&rd.sheet) {
                    continue;
                }
                if delta_coords_on_arr.contains(&(rd.sheet, rd.row, rd.col)) {
                    continue;
                }
                let Some(sheet) = sheets.get(rd.sheet) else {
                    precheck_skipped += 1;
                    continue;
                };
                let cur_cell = sheet.authored_input(rd.row, rd.col);
                let cur_cell = cur_cell.as_deref().unwrap_or(&blank);
                let expected_cell = if redo { &rd.before_cell } else { &rd.after_cell };
                let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
                if !id_matches(rd.sheet, sheet)
                    || !cur_cell.same_input(expected_cell)
                    || sheet.rich.get(&(rd.row, rd.col)) != expected_runs.as_ref()
                    || !guard(rd.sheet, rd.row, rd.col, cur_cell)
                {
                    precheck_skipped += 1;
                }
            }
            if precheck_skipped > 0 {
                return Some((
                    Applied {
                        touched: Vec::new(),
                        style_changes: Vec::new(),
                        label: self.label.clone(),
                        focus: self.focus,
                        skipped: precheck_skipped,
                        structural: false,
                        coord_changed: false,
                        refresh_sizes: None,
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched: 0,
                        recalc_journal: None,
                        style_only: false,
                    },
                    true,
                    false,
                    Vec::new(),
                    true,
                ));
            }
        }

        if redo {
            let blank_guard = Cell::default();
            for (i, d) in deltas.iter().enumerate() {
                let Some(sheet) = sheets.get_mut(d.sheet) else {
                    excluded.insert(i);
                    skipped_coords.insert((d.sheet, d.row, d.col));
                    continue;
                };
                let live_spill = sheet.spilled.contains(&CellRef::new(d.row, d.col));
                let was_spill = overwritten_spills.binary_search(&(d.sheet, d.row, d.col)).is_ok();
                let frozen = owned(d) || array_sheets.contains(&d.sheet);
                let manual_blank_spill_redo = !frozen && was_spill
                    && !live_spill
                    && sheet.get(d.row, d.col).is_none_or(|c| c.is_blank())
                    && sheet_spill_tail_is_orphaned(sheet, d.row, d.col);
                let is_cse_tail = !was_spill && live_spill
                    && changed_arrays
                        .iter()
                        .any(|&ai| arrays[ai].sheet == d.sheet && is_cse_array_tail(&arrays[ai].before, d.row, d.col));
                let can_replay_cell = if frozen {
                    true
                } else if is_cse_tail {
                    !sheet.rich.contains_key(&(d.row, d.col))
                        && (d.before_style == d.after_style
                            || sheet.style_of(d.row, d.col) == d.before_style)
                        && guard(d.sheet, d.row, d.col, &blank_guard)
                } else {
                    d.can_replay_with_spill(sheet, true, was_spill, guard)
                };
                if !frozen && (!id_matches(d.sheet, sheet)
                    || (was_spill && !live_spill && !manual_blank_spill_redo)
                    // An intervening explicit pin can have the same ID as the inherited style.
                    || (was_inherited(d) && sheet.explicit_style_of(d.row, d.col).is_some())
                    || !rich_matches_expected(d.sheet, sheet, d.row, d.col)
                    || !can_replay_cell)
                {
                    excluded.insert(i);
                    skipped_coords.insert((d.sheet, d.row, d.col));
                    continue;
                }
                if live_spill || was_spill {
                    touched_spilled = true;
                }
                if crate::tx::delta_changes_input(d, was_spill) {
                    any_input_changed = true;
                }
                d.replay_with_spill(
                    sheet,
                    true,
                    (was_spill || is_cse_tail).then_some(false),
                    false,
                    &mut style_changes,
                );
                if track_applied {
                    applied_coords.insert((d.sheet, d.row, d.col));
                }
                touched.push((d.sheet, d.row, d.col));
            }
        } else {
            for (i, d) in deltas.iter().enumerate().rev() {
                let Some(sheet) = sheets.get_mut(d.sheet) else {
                    excluded.insert(i);
                    skipped_coords.insert((d.sheet, d.row, d.col));
                    continue;
                };
                let live_spill = sheet.spilled.contains(&CellRef::new(d.row, d.col));
                let was_spill = overwritten_spills.binary_search(&(d.sheet, d.row, d.col)).is_ok();
                let restoring = owned(d);
                if !restoring && !array_sheets.contains(&d.sheet) && (!id_matches(d.sheet, sheet)
                    || (was_spill && live_spill)
                    || (was_inherited(d) && sheet.explicit_style_of(d.row, d.col).is_none())
                    || !rich_matches_expected(d.sheet, sheet, d.row, d.col)
                    || !d.can_replay(sheet, false, guard))
                {
                    excluded.insert(i);
                    skipped_coords.insert((d.sheet, d.row, d.col));
                    continue;
                }
                if live_spill || was_spill {
                    touched_spilled = true;
                }
                if crate::tx::delta_changes_input(d, was_spill) {
                    any_input_changed = true;
                }
                if was_spill && !restoring && sheet_spill_tail_is_orphaned(sheet, d.row, d.col) {
                    // Anchor is blocked (`#SPILL!` / `(0,0)`) or shrunk (e.g. manual calc):
                    // restore blank rather than resurrecting an orphan spilled value.
                    sheet.restore_cell_from_history(d.row, d.col, Some(Cell::default()), Some(false));
                    if d.before_style != d.after_style {
                        if was_inherited(d) {
                            sheet.set_explicit_style(d.row, d.col, None);
                        } else {
                            sheet.set_style(d.row, d.col, d.before_style);
                        }
                        style_changes.push((d.sheet, d.row, d.col));
                    }
                    if let Some((before_dyn, _)) = d.dynamic {
                        sheet.set_dynamic_formula_declaration(d.row, d.col, before_dyn);
                    }
                } else {
                    d.replay_with_spill(sheet, false, was_spill.then_some(true), was_inherited(d), &mut style_changes);
                }
                if track_applied {
                    applied_coords.insert((d.sheet, d.row, d.col));
                }
                touched.push((d.sheet, d.row, d.col));
            }
        }

        // Restore/clear `RichRun`s AFTER `delta.replay` (which calls `Sheet::set` and strips runs).
        vm.retain(|&(si, pos, before, after)| {
            if !applied_coords.contains(&(si, pos.0, pos.1)) { return false; }
            NoteUndoEdit::apply_vm(&mut sheets[si], pos, if redo { after } else { before });
            true
        });
        let mut excluded_rich = std::collections::HashSet::new();
        let mut standalone_rich_skipped = 0usize;
        let mut changed_sheets = std::collections::HashSet::new();
        for (ri, rd) in rich.iter().enumerate() {
            let sheet_idx = rd.sheet;
            let Some(sheet) = sheets.get_mut(sheet_idx) else {
                excluded_rich.insert(ri);
                if !skipped_coords.contains(&(sheet_idx, rd.row, rd.col)) { standalone_rich_skipped += 1; }
                continue;
            };
            let (r, c) = (rd.row, rd.col);
            if skipped_coords.contains(&(sheet_idx, r, c)) {
                excluded_rich.insert(ri);
                continue;
            }
            if !applied_coords.contains(&(sheet_idx, r, c)) {
                let blank = Cell::default();
                let cur_cell = sheet.authored_input(r, c);
                let cur_cell = cur_cell.as_deref().unwrap_or(&blank);
                let expected_cell = if redo { &rd.before_cell } else { &rd.after_cell };
                let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
                if !id_matches(sheet_idx, sheet)
                    || !cur_cell.same_input(expected_cell)
                    || sheet.rich.get(&(r, c)) != expected_runs.as_ref()
                    || !guard(sheet_idx, r, c, cur_cell)
                {
                    excluded_rich.insert(ri);
                    standalone_rich_skipped += 1;
                    continue;
                }
                touched.push((sheet_idx, r, c));
            }
            let target_runs = if redo { &rd.after_runs } else { &rd.before_runs };
            let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
            match target_runs {
                Some(runs) if !runs.is_empty() => {
                    if sheet.rich.get(&(r, c)) != Some(runs) {
                        sheet.rich.insert((r, c), runs.clone());
                        changed_sheets.insert(sheet_idx);
                    }
                }
                _ => {
                    if sheet.rich.remove(&(r, c)).is_some() || expected_runs.is_some() {
                        changed_sheets.insert(sheet_idx);
                    }
                }
            }
        }
        for si in changed_sheets {
            sheets[si].rich_dirty = true;
            sheets[si].bump_display_style_revision();
        }

        let mut meta_sync = Vec::new();
        if !changed_arrays.is_empty() {
            for &ai in &changed_arrays {
                let arr = &arrays[ai];
                let before_arr = sheets.get(arr.sheet).map(|s| s.arrays.clone());
                arr.apply(sheets, redo, &mut touched);
                touched_spilled = true;
                if let Some(b) = before_arr
                    && let Some(after) = sheets.get(arr.sheet).map(|s| s.arrays.clone())
                {
                    let cb = crate::peer_meta::canonical_legacy_arrays(&b);
                    let ca = crate::peer_meta::canonical_legacy_arrays(&after);
                    if cb != ca {
                        meta_sync.push((
                            arr.sheet,
                            crate::sync::SheetMetaKind::LegacyArrays {
                                before: cb,
                                after: ca,
                            },
                        ));
                    }
                }
            }
        }

        let skipped = excluded.len() + standalone_rich_skipped;
        if !redo {
            for owner in &self.retired_spills {
                sheets[owner.sheet]
                    .spill_shapes
                    .insert(owner.anchor, owner.shape);
            }
        }
        if !excluded.is_empty() {
            overwritten_spills.retain(|pos| applied_coords.contains(pos));
            for (si, mask) in inherited_before {
                mask.retain(|pos| applied_coords.contains(&(*si, pos.row, pos.col)));
            }
            let mut i = 0usize;
            std::sync::Arc::make_mut(deltas).retain(|_| {
                let keep = !excluded.contains(&i);
                i += 1;
                keep
            });
        }
        if !excluded_rich.is_empty() {
            let mut i = 0usize;
            rich.retain(|_| {
                let keep = !excluded_rich.contains(&i);
                i += 1;
                keep
            });
        }
        let total_touched = touched.len();
        let style_only = !any_input_changed && !touched_spilled && rich.is_empty() && changed_arrays.is_empty();
        let applied = Applied {
            touched,
            style_changes,
            label: self.label.clone(),
            focus: self.focus,
            skipped,
            structural: false,
            coord_changed: false,
            refresh_sizes: None,
            merge_changes: Vec::new(),
            merge_conflict: false,
            total_touched,
            recalc_journal: None,
            style_only,
        };
        Some((
            applied,
            !deltas.is_empty() || !rich.is_empty() || !changed_arrays.is_empty(),
            touched_spilled,
            meta_sync,
            false,
        ))
    }

    fn apply_meta(
        &mut self,
        sheets: &mut [Sheet],
        redo: bool,
        guard: &mut impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<(Applied, bool, Vec<(usize, crate::sync::SheetMetaKind)>, bool)> {
        let crate::tx::TxDelta::Meta(edit) = &mut self.delta else {
            return None;
        };
        let (syncs, touched, rich_skipped, thread_conflicts) =
            edit.apply_with_guard(sheets, redo, guard);
        let skipped = rich_skipped.len() + thread_conflicts;
        if skipped > 0 {
            let mut i = 0usize;
            edit.rich.retain(|_| {
                let keep = !rich_skipped.contains(&i);
                i += 1;
                keep
            });
        }
        let needs_recalc = edit.filter.is_some() || !edit.hidden_rows_user.is_empty();
        let total_touched = touched.len();
        let applied = Applied {
            touched,
            label: self.label.clone(),
            focus: self.focus,
            skipped,
            structural: false,
            coord_changed: false,
            refresh_sizes: None,
            style_changes: Vec::new(),
            merge_changes: Vec::new(),
            merge_conflict: false,
            total_touched,
            recalc_journal: None,
            style_only: false,
        };
        Some((applied, !edit.is_empty(), syncs, needs_recalc))
    }

    fn apply_workbook(&mut self, wb: &mut Workbook, redo: bool, full_touched: bool) -> Option<(Applied, bool)> {
        use crate::tx::{SheetTabChange, TxDelta};
        match &mut self.delta {
            TxDelta::Structure(history) => {
                let (before, after) = history.snapshots()?;
                let (touched, total_touched) = if redo {
                    restore_structure(wb, after, before, full_touched)?
                } else {
                    restore_structure(wb, before, after, full_touched)?
                };
                wb.bump_coord_epoch();
                Some((
                    Applied {
                        touched,
                        label: self.label.clone(),
                        focus: self.focus,
                        skipped: 0,
                        structural: true,
                        coord_changed: true,
                        refresh_sizes: None,
                        style_changes: Vec::new(),
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched,
                        recalc_journal: None,
                        style_only: false,
                    },
                    false,
                ))
            }
            TxDelta::SheetTab {
                index,
                identity,
                previous_focus,
                change,
            } => {
                let mut focus = *previous_focus;
                match change {
                    SheetTabChange::Rename {
                        before,
                        after,
                        references,
                    } => {
                        let (expected, restored) = if redo { (before, after) } else { (after, before) };
                        let sheet = wb.sheets.get(*index)?;
                        if sheet.identity != *identity
                            || sheet.name != *expected
                            || !references.restore(wb, *index, restored, redo)
                        {
                            return None;
                        }
                    }
                    SheetTabChange::Append { removed } if redo => {
                        if wb.sheets.len() != *index
                            || wb.sheets.iter().any(|s| {
                                s.identity == *identity
                                    || removed
                                        .as_ref()
                                        .is_some_and(|r| r.name.eq_ignore_ascii_case(&s.name))
                            })
                        {
                            return None;
                        }
                        wb.sheets.push(*removed.take()?);
                        wb.bump_coord_epoch();
                        focus = (*index, 0, 0);
                    }
                    SheetTabChange::Append { removed } => {
                        if *index == 0
                            || wb.sheets.len() != *index + 1
                            || wb.sheets[*index].identity != *identity
                            || wb.names.iter().any(|(_, scope, _)| *scope == Some(*index))
                            || wb.pivots.iter().any(|p| p.target_sheet == *index)
                        {
                            return None;
                        }
                        *removed = wb.sheets.pop().map(Box::new);
                        wb.calc_pending_sheets.remove(index);
                        wb.bump_coord_epoch();
                    }
                    SheetTabChange::AppendMany { identities, removed } if redo => {
                        if wb.sheets.len() != *index
                            || removed.len() != identities.len()
                            || !crate::sheet_ops::can_append_sheets(wb, removed)
                        {
                            return None;
                        }
                        wb.sheets.append(removed);
                        wb.bump_coord_epoch();
                        focus = (*index, 0, 0);
                    }
                    SheetTabChange::AppendMany { identities, removed } => {
                        if *index == 0
                            || wb.sheets.len() != *index + identities.len()
                            || !wb.sheets[*index..]
                                .iter()
                                .map(|s| s.identity)
                                .eq(identities.iter().copied())
                            || wb.names.iter().any(|(_, scope, _)| scope.is_some_and(|i| i >= *index))
                            || wb.pivots.iter().any(|p| p.target_sheet >= *index)
                        {
                            return None;
                        }
                        *removed = wb.sheets.split_off(*index);
                        wb.calc_pending_sheets.retain(|i| i < index);
                        wb.bump_coord_epoch();
                    }
                    SheetTabChange::Insert { removed, pivots } if redo => {
                        if *index > wb.sheets.len()
                            || !removed
                                .as_ref()
                                .is_some_and(|sh| crate::sheet_ops::valid_name(wb, None, &sh.name))
                        {
                            return None;
                        }
                        let sh = *removed.take()?;
                        if !crate::sheet_ops::insert_sheet(wb, *index, sh) {
                            return None;
                        }
                        crate::sheet_ops::restore_sheet_pivots(wb, *index, pivots);
                        focus = (*index, 0, 0);
                    }
                    SheetTabChange::Insert { removed, pivots } => {
                        if wb.sheets.len() <= 1
                            || *index >= wb.sheets.len()
                            || wb.sheets[*index].identity != *identity
                        {
                            return None;
                        }
                        let rec = crate::sheet_ops::delete_with_history(wb, *index)?;
                        *removed = Some(Box::new(rec.sheet));
                        *pivots = rec.pivots;
                        wb.calc_pending_sheets.remove(index);
                    }
                    SheetTabChange::Replace {
                        other,
                        other_identity,
                    } => {
                        let expected_id = if redo { *other_identity } else { *identity };
                        let Some(live) = wb.sheets.get_mut(*index) else {
                            return None;
                        };
                        if live.identity != expected_id {
                            return None;
                        }
                        if let (Some(part), Some(_)) = (&live.source_part, &other.source_part) {
                            // Saved since the swap: that part now holds the other version, so
                            // the incoming sheet must not be written as a difference to it.
                            other.source_part = Some(part.clone());
                            other.source_needs_dom_repair = false;
                            other.saved_cells = None;
                            other.source_cells = None;
                            crate::xlsx::rewrite_shared_sheet(other);
                        }
                        std::mem::swap(live, other.as_mut());
                        wb.calc_pending_sheets.remove(index);
                        wb.bump_coord_epoch();
                        focus = if redo {
                            (*index, 0, 0)
                        } else {
                            *previous_focus
                        };
                    }
                    SheetTabChange::Delete {
                        sheet,
                        local_names,
                        references,
                        pivots,
                    } if redo => {
                        if wb.sheets.len() <= 1
                            || *index >= wb.sheets.len()
                            || wb.sheets[*index].identity != *identity
                        {
                            return None;
                        }
                        let rec = crate::sheet_ops::delete_with_history(wb, *index)?;
                        *sheet = Some(Box::new(rec.sheet));
                        *local_names = rec.local_names;
                        *references = rec.references;
                        *pivots = rec.pivots;
                        focus = ((*index).min(wb.sheets.len() - 1), 0, 0);
                    }
                    SheetTabChange::Delete {
                        sheet,
                        local_names,
                        references,
                        pivots,
                    } => {
                        if *index > wb.sheets.len()
                            || !sheet
                                .as_ref()
                                .is_some_and(|sh| crate::sheet_ops::valid_name(wb, None, &sh.name))
                        {
                            return None;
                        }
                        let sh = *sheet.take()?;
                        if !crate::sheet_ops::restore_deleted_sheet(
                            wb,
                            *index,
                            sh,
                            local_names,
                            references,
                            pivots,
                        ) {
                            return None;
                        }
                        focus = (*index, previous_focus.1, previous_focus.2);
                    }
                    SheetTabChange::DeleteMany { steps } if redo => {
                        if wb.sheets.len() <= steps.len() {
                            return None;
                        }
                        let mut sim_vis: Vec<(u64, bool)> = wb
                            .sheets
                            .iter()
                            .map(|s| (s.identity, !s.is_hidden()))
                            .collect();
                        for step in steps.iter() {
                            if step.index >= sim_vis.len()
                                || sim_vis[step.index].0 != step.identity
                            {
                                return None;
                            }
                            sim_vis.remove(step.index);
                        }
                        if !sim_vis.iter().any(|&(_, vis)| vis) {
                            return None;
                        }
                        for step in steps.iter_mut() {
                            let rec = crate::sheet_ops::delete_with_history(wb, step.index)?;
                            step.sheet = Some(Box::new(rec.sheet));
                            step.local_names = rec.local_names;
                            step.references = rec.references;
                            step.pivots = rec.pivots;
                        }
                        let fallback = wb.sheets.iter().position(|s| !s.is_hidden()).unwrap_or(0);
                        focus = (fallback, 0, 0);
                    }
                    SheetTabChange::DeleteMany { steps } => {
                        let mut planned_names: HashSet<String> = wb
                            .sheets
                            .iter()
                            .map(|s| s.name.to_ascii_lowercase())
                            .collect();
                        let mut sim_len = wb.sheets.len();
                        for step in steps.iter().rev() {
                            let Some(sh) = step.sheet.as_deref() else {
                                return None;
                            };
                            if step.index > sim_len
                                || !crate::sheet_ops::valid_name(wb, None, &sh.name)
                                || !planned_names.insert(sh.name.to_ascii_lowercase())
                            {
                                return None;
                            }
                            sim_len += 1;
                        }
                        for step in steps.iter_mut().rev() {
                            let sh = *step.sheet.take()?;
                            if !crate::sheet_ops::restore_deleted_sheet(
                                wb,
                                step.index,
                                sh,
                                &step.local_names,
                                &step.references,
                                &mut step.pivots,
                            ) {
                                return None;
                            }
                        }
                        focus = *previous_focus;
                    }
                    SheetTabChange::DuplicateMany { steps } if redo => {
                        let mut planned_names: HashSet<String> = wb
                            .sheets
                            .iter()
                            .map(|s| s.name.to_ascii_lowercase())
                            .collect();
                        let mut sim_len = wb.sheets.len();
                        for step in steps.iter() {
                            let Some(sh) = step.removed.as_deref() else {
                                return None;
                            };
                            if step.index > sim_len
                                || !crate::sheet_ops::valid_name(wb, None, &sh.name)
                                || !planned_names.insert(sh.name.to_ascii_lowercase())
                            {
                                return None;
                            }
                            sim_len += 1;
                        }
                        for step in steps.iter_mut() {
                            let sh = *step.removed.take()?;
                            if !crate::sheet_ops::insert_sheet(wb, step.index, sh) {
                                return None;
                            }
                            crate::sheet_ops::restore_sheet_pivots(wb, step.index, &mut step.pivots);
                        }
                        focus = (*index, 0, 0);
                    }
                    SheetTabChange::DuplicateMany { steps } => {
                        if wb.sheets.len() <= steps.len() {
                            return None;
                        }
                        let mut sim_vis: Vec<(u64, bool)> = wb
                            .sheets
                            .iter()
                            .map(|s| (s.identity, !s.is_hidden()))
                            .collect();
                        for step in steps.iter().rev() {
                            if step.index >= sim_vis.len()
                                || sim_vis[step.index].0 != step.identity
                            {
                                return None;
                            }
                            sim_vis.remove(step.index);
                        }
                        if !sim_vis.iter().any(|&(_, vis)| vis) {
                            return None;
                        }
                        for step in steps.iter_mut().rev() {
                            let rec = crate::sheet_ops::delete_with_history(wb, step.index)?;
                            step.removed = Some(Box::new(rec.sheet));
                            step.pivots = rec.pivots;
                            wb.calc_pending_sheets.remove(&step.index);
                        }
                        focus = *previous_focus;
                    }
                    SheetTabChange::Move { from, to } => {
                        let (src, dst) = if redo { (*from, *to) } else { (*to, *from) };
                        if src >= wb.sheets.len()
                            || dst >= wb.sheets.len()
                            || wb.sheets[src].identity != *identity
                        {
                            return None;
                        }
                        if !crate::sheet_ops::reorder_sheet(wb, src, dst) {
                            return None;
                        }
                        focus = (dst, previous_focus.1, previous_focus.2);
                    }
                    SheetTabChange::Visibility { before, after } => {
                        let target_vis = if redo { *after } else { *before };
                        let expected_vis = if redo { *before } else { *after };
                        let sheet = wb.sheets.get(*index)?;
                        if sheet.identity != *identity || sheet.visibility() != expected_vis {
                            return None;
                        }
                        if !crate::sheet_ops::set_sheet_visibility(wb, *index, target_vis) {
                            return None;
                        }
                        focus = if target_vis == crate::model::SheetVisibility::Visible {
                            (*index, previous_focus.1, previous_focus.2)
                        } else {
                            wb.sheets
                                .iter()
                                .enumerate()
                                .position(|(k, s)| k != *index && !s.is_hidden())
                                .map_or(focus, |next| (next, 0, 0))
                        };
                    }
                }
                wb.dirty = true;
                Some((
                    Applied {
                        touched: Vec::new(),
                        label: self.label.clone(),
                        focus,
                        skipped: 0,
                        structural: true,
                        coord_changed: true,
                        refresh_sizes: None,
                        style_changes: Vec::new(),
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched: 0,
                        recalc_journal: None,
                        style_only: false,
                    },
                    false,
                ))
            }
            TxDelta::Chart(edit) => Some((edit.apply(wb, &self.label, self.focus, redo), false)),
            TxDelta::Canvas(edit) => Some((edit.apply(wb, &self.label, self.focus, redo), false)),
            TxDelta::Pivot(edit) => {
                let changed_names = edit.relocation.as_ref().is_some_and(|m| m.references.names_changed());
                Some((edit.apply(wb, &self.label, self.focus, redo), changed_names))
            }
            TxDelta::DefinedNames { before, after } => {
                let (expected, target) = if redo { (before, after) } else { (after, before) };
                if wb.names != *expected {
                    return None;
                }
                wb.names = target.clone();
                wb.names_dirty = true;
                wb.dirty = true;
                Some((
                    Applied {
                        touched: Vec::new(),
                        style_changes: Vec::new(),
                        label: self.label.clone(),
                        focus: self.focus,
                        skipped: 0,
                        structural: false,
                        coord_changed: false,
                        refresh_sizes: None,
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched: 0,
                        recalc_journal: None,
                        style_only: false,
                    },
                    true,
                ))
            }
            TxDelta::Table { patch, sheet_ids } => {
                if sheet_ids
                    .iter()
                    .any(|&(idx, id)| wb.sheets.get(idx).is_none_or(|s| s.identity != id))
                    || !patch.matches(wb, redo)
                    || patch.check_protection_and_conflicts(wb, redo).is_err()
                {
                    return None;
                }
                let deltas = patch.apply_committed_with_deltas(wb, redo, true)?;
                let mut touched = Vec::with_capacity(deltas.len());
                let mut style_changes = Vec::new();
                for d in &deltas {
                    touched.push((d.sheet, d.row, d.col));
                    if d.before_style != d.after_style {
                        style_changes.push((d.sheet, d.row, d.col));
                    }
                }
                let total_touched = touched.len();
                let needs_recalc = patch.needs_recalc();
                let any_input = patch.cells().iter().any(|c| c.changes_input());
                let style_only = !needs_recalc && !any_input && patch.rich.is_empty();
                Some((
                    Applied {
                        touched,
                        style_changes,
                        label: self.label.clone(),
                        focus: self.focus,
                        skipped: 0,
                        structural: false,
                        coord_changed: false,
                        refresh_sizes: None,
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched,
                        recalc_journal: None,
                        style_only,
                    },
                    needs_recalc,
                ))
            }
            TxDelta::ImageBatch(edit) => {
                let res = edit.apply(wb, redo)?;
                let total_touched = res.touched.len();
                Some((
                    Applied {
                        touched: res.touched,
                        style_changes: res.style_changes,
                        label: self.label.clone(),
                        focus: self.focus,
                        skipped: 0,
                        structural: false,
                        coord_changed: false,
                        refresh_sizes: None,
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched,
                        recalc_journal: None,
                        style_only: false,
                    },
                    res.needs_recalc,
                ))
            }
            TxDelta::WorkbookSlim(edit) => {
                let res = crate::workbook_slim::replay_slim(edit, wb, redo)?;
                Some((
                    Applied {
                        touched: Vec::new(),
                        style_changes: Vec::new(),
                        label: self.label.clone(),
                        focus: self.focus,
                        skipped: 0,
                        structural: false,
                        coord_changed: false,
                        refresh_sizes: None,
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched: 0,
                        recalc_journal: None,
                        style_only: res.style_only,
                    },
                    res.names_changed,
                ))
            }
            TxDelta::CascadeValidation(edit) => {
                let fx = edit.replay(wb, redo).ok()?;
                let touched: Vec<(usize, u32, u32)> = fx
                    .revision_deltas
                    .iter()
                    .map(|d| (d.sheet, d.row, d.col))
                    .collect();
                let total_touched = touched.len();
                Some((
                    Applied {
                        touched,
                        style_changes: Vec::new(),
                        label: self.label.clone(),
                        focus: fx.new_focus.unwrap_or(self.focus),
                        skipped: 0,
                        structural: fx.structural,
                        coord_changed: fx.coord_changed,
                        refresh_sizes: None,
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched,
                        recalc_journal: None,
                        style_only: false,
                    },
                    true,
                ))
            }
            TxDelta::DiagonalHeader(edit) => {
                let (si, cell_changed) = edit.replay(wb, redo).ok()?;
                edit.sheet = si;
                let touched = vec![(si, edit.anchor.0, edit.anchor.1)];
                Some((
                    Applied {
                        touched: touched.clone(),
                        style_changes: touched,
                        label: self.label.clone(),
                        focus: (si, edit.anchor.0, edit.anchor.1),
                        skipped: 0,
                        structural: false,
                        coord_changed: false,
                        refresh_sizes: None,
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched: 1,
                        recalc_journal: None,
                        style_only: !cell_changed,
                    },
                    cell_changed,
                ))
            }
            TxDelta::FileSharing(edit) => {
                edit.replay(wb, redo);
                Some((
                    Applied {
                        touched: Vec::new(),
                        style_changes: Vec::new(),
                        label: self.label.clone(),
                        focus: self.focus,
                        skipped: 0,
                        structural: false,
                        coord_changed: false,
                        refresh_sizes: None,
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched: 0,
                        recalc_journal: None,
                        style_only: false,
                    },
                    false,
                ))
            }
            TxDelta::SparseShift { .. }
            | TxDelta::RoomPatch { .. }
            | TxDelta::Meta(_)
            | TxDelta::CellBatch { .. }
            | TxDelta::CowBatch(_)
            | TxDelta::DataTable { .. }
            | TxDelta::BreakLink(_) => None,
        }
    }

    pub(crate) fn apply_data_table(
        &mut self,
        sheets: &mut [Sheet],
        redo: bool,
        guard: &mut impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<(Applied, bool, Option<(usize, crate::sync::SheetMetaKind)>, bool)> {
        let crate::tx::TxDelta::DataTable {
            sheet,
            sheet_id,
            deltas,
            rich,
            arrays,
        } = &mut self.delta
        else {
            return None;
        };
        let si = *sheet;
        let expected_id = *sheet_id;
        let Some(target_sh) = sheets.get(si).filter(|sh| sh.identity == expected_id) else {
            return Some((
                Applied {
                    touched: Vec::new(),
                    label: self.label.clone(),
                    focus: self.focus,
                    skipped: deltas.len().max(rich.len()).max(1),
                    structural: false,
                    coord_changed: false,
                    refresh_sizes: None,
                    style_changes: Vec::new(),
                    merge_changes: Vec::new(),
                    merge_conflict: false,
                    total_touched: 0,
                    recalc_journal: None,
                    style_only: false,
                },
                true,
                None,
                true,
            ));
        };
        let rich_by_coord: std::collections::HashMap<(usize, u32, u32), usize> = rich
            .iter()
            .enumerate()
            .map(|(idx, rd)| ((rd.sheet, rd.row, rd.col), idx))
            .collect();
        let rich_matches_expected = |sh: &Sheet, s: usize, r: u32, c: u32| -> bool {
            let Some(&ri) = rich_by_coord.get(&(s, r, c)) else {
                return true;
            };
            let rd = &rich[ri];
            let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
            sh.rich.get(&(r, c)) == expected_runs.as_ref()
        };
        let before_canonical = crate::peer_meta::canonical_legacy_arrays(&arrays.before);
        let after_canonical = crate::peer_meta::canonical_legacy_arrays(&arrays.after);
        let arrays_changed = before_canonical != after_canonical;
        if arrays_changed {
            let expected_arrays = if redo { &before_canonical } else { &after_canonical };
            let cur_canonical = crate::peer_meta::canonical_legacy_arrays(&target_sh.arrays);
            if cur_canonical != *expected_arrays {
                // Another peer modified sheet.arrays (e.g., added/changed a CSE array).
                // Refuse atomically before mutating cells and leave the entry intact on its stack.
                return Some((
                    Applied {
                        touched: Vec::new(),
                        label: self.label.clone(),
                        focus: self.focus,
                        skipped: deltas.len().max(rich.len()).max(1),
                        structural: false,
                        coord_changed: false,
                        refresh_sizes: None,
                        style_changes: Vec::new(),
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched: 0,
                        recalc_journal: None,
                        style_only: false,
                    },
                    true,
                    None,
                    true,
                ));
            }
            // Pre-check all cell deltas and rich deltas in a single guard pass before mutating
            // any cell so a partial conflict cannot leave a zombie sheet.arrays entry or drop history.
            let mut precheck_skipped = 0usize;
            let mut delta_coords = std::collections::HashSet::with_capacity(deltas.len());
            if redo {
                for d in deltas.iter() {
                    delta_coords.insert((d.sheet, d.row, d.col));
                    let ok = sheets.get(d.sheet).is_some_and(|sh| {
                        sh.identity == expected_id
                            && rich_matches_expected(sh, d.sheet, d.row, d.col)
                            && d.can_replay(sh, true, guard)
                    });
                    if !ok {
                        precheck_skipped += 1;
                    }
                }
            } else {
                for d in deltas.iter().rev() {
                    delta_coords.insert((d.sheet, d.row, d.col));
                    let ok = sheets.get(d.sheet).is_some_and(|sh| {
                        sh.identity == expected_id
                            && rich_matches_expected(sh, d.sheet, d.row, d.col)
                            && d.can_replay(sh, false, guard)
                    });
                    if !ok {
                        precheck_skipped += 1;
                    }
                }
            }
            let blank = Cell::default();
            for rd in rich.iter() {
                if delta_coords.contains(&(rd.sheet, rd.row, rd.col)) {
                    continue;
                }
                let ok = sheets.get(rd.sheet).is_some_and(|sh| {
                    let cur_cell = sh.authored_input(rd.row, rd.col);
                    let cur_cell = cur_cell.as_deref().unwrap_or(&blank);
                    let expected_cell = if redo { &rd.before_cell } else { &rd.after_cell };
                    let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
                    sh.identity == expected_id
                        && cur_cell.same_input(expected_cell)
                        && sh.rich.get(&(rd.row, rd.col)) == expected_runs.as_ref()
                        && guard(rd.sheet, rd.row, rd.col, cur_cell)
                });
                if !ok {
                    precheck_skipped += 1;
                }
            }
            if precheck_skipped > 0 {
                return Some((
                    Applied {
                        touched: Vec::new(),
                        label: self.label.clone(),
                        focus: self.focus,
                        skipped: precheck_skipped,
                        structural: false,
                        coord_changed: false,
                        refresh_sizes: None,
                        style_changes: Vec::new(),
                        merge_changes: Vec::new(),
                        merge_conflict: false,
                        total_touched: 0,
                        recalc_journal: None,
                        style_only: false,
                    },
                    true,
                    None,
                    true,
                ));
            }
        }
        let mut touched = Vec::with_capacity(deltas.len());
        let mut style_changes = Vec::new();
        let mut excluded = std::collections::HashSet::new();
        let mut applied_coords = std::collections::HashSet::new();
        let mut skipped_coords = std::collections::HashSet::new();
        if arrays_changed {
            if redo {
                for d in deltas.iter() {
                    let sh = &mut sheets[d.sheet];
                    d.replay(sh, true, &mut style_changes);
                    applied_coords.insert((d.sheet, d.row, d.col));
                    touched.push((d.sheet, d.row, d.col));
                }
            } else {
                for d in deltas.iter().rev() {
                    let sh = &mut sheets[d.sheet];
                    d.replay(sh, false, &mut style_changes);
                    applied_coords.insert((d.sheet, d.row, d.col));
                    touched.push((d.sheet, d.row, d.col));
                }
            }
        } else if redo {
            for (i, d) in deltas.iter().enumerate() {
                let Some(sh) = sheets.get_mut(d.sheet) else {
                    excluded.insert(i);
                    skipped_coords.insert((d.sheet, d.row, d.col));
                    continue;
                };
                if sh.identity != expected_id
                    || !rich_matches_expected(sh, d.sheet, d.row, d.col)
                    || !d.can_replay(sh, true, guard)
                {
                    excluded.insert(i);
                    skipped_coords.insert((d.sheet, d.row, d.col));
                    continue;
                }
                d.replay(sh, true, &mut style_changes);
                applied_coords.insert((d.sheet, d.row, d.col));
                touched.push((d.sheet, d.row, d.col));
            }
        } else {
            for (i, d) in deltas.iter().enumerate().rev() {
                let Some(sh) = sheets.get_mut(d.sheet) else {
                    excluded.insert(i);
                    skipped_coords.insert((d.sheet, d.row, d.col));
                    continue;
                };
                if sh.identity != expected_id
                    || !rich_matches_expected(sh, d.sheet, d.row, d.col)
                    || !d.can_replay(sh, false, guard)
                {
                    excluded.insert(i);
                    skipped_coords.insert((d.sheet, d.row, d.col));
                    continue;
                }
                d.replay(sh, false, &mut style_changes);
                applied_coords.insert((d.sheet, d.row, d.col));
                touched.push((d.sheet, d.row, d.col));
            }
        }

        // Replay `rich` AFTER `delta.replay` (`Sheet::set` strips rich runs).
        let mut excluded_rich = std::collections::HashSet::new();
        let mut standalone_rich_skipped = 0usize;
        let mut rich_dirty_sheets = std::collections::HashSet::new();
        let blank = Cell::default();
        for (ri, rd) in rich.iter().enumerate() {
            let Some(sh) = sheets.get_mut(rd.sheet) else {
                excluded_rich.insert(ri);
                if !skipped_coords.contains(&(rd.sheet, rd.row, rd.col)) {
                    standalone_rich_skipped += 1;
                }
                continue;
            };
            if skipped_coords.contains(&(rd.sheet, rd.row, rd.col)) {
                excluded_rich.insert(ri);
                continue;
            }
            if !applied_coords.contains(&(rd.sheet, rd.row, rd.col)) {
                let cur_cell = sh.authored_input(rd.row, rd.col);
                let cur_cell = cur_cell.as_deref().unwrap_or(&blank);
                let expected_cell = if redo { &rd.before_cell } else { &rd.after_cell };
                let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
                if sh.identity != expected_id
                    || !cur_cell.same_input(expected_cell)
                    || sh.rich.get(&(rd.row, rd.col)) != expected_runs.as_ref()
                    || !guard(rd.sheet, rd.row, rd.col, cur_cell)
                {
                    excluded_rich.insert(ri);
                    standalone_rich_skipped += 1;
                    continue;
                }
                touched.push((rd.sheet, rd.row, rd.col));
            }
            let target_runs = if redo { &rd.after_runs } else { &rd.before_runs };
            let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
            match target_runs {
                Some(runs) if !runs.is_empty() => {
                    if sh.rich.get(&(rd.row, rd.col)) != Some(runs) {
                        sh.rich.insert((rd.row, rd.col), runs.clone());
                        rich_dirty_sheets.insert(rd.sheet);
                    }
                }
                _ => {
                    if sh.rich.remove(&(rd.row, rd.col)).is_some() || expected_runs.is_some() {
                        rich_dirty_sheets.insert(rd.sheet);
                    }
                }
            }
        }
        for r_si in rich_dirty_sheets {
            sheets[r_si].rich_dirty = true;
            sheets[r_si].bump_display_style_revision();
        }

        let skipped = excluded.len() + standalone_rich_skipped;
        let array_sync = if skipped == 0 && arrays_changed {
            let before_arr = sheets.get(arrays.sheet).map(|s| s.arrays.clone());
            arrays.apply(sheets, redo, &mut touched);
            before_arr.and_then(|b| {
                let after = sheets.get(arrays.sheet)?.arrays.clone();
                let cb = crate::peer_meta::canonical_legacy_arrays(&b);
                let ca = crate::peer_meta::canonical_legacy_arrays(&after);
                (cb != ca).then_some((
                    arrays.sheet,
                    crate::sync::SheetMetaKind::LegacyArrays {
                        before: cb,
                        after: ca,
                    },
                ))
            })
        } else {
            None
        };
        if !excluded.is_empty() {
            let mut next = Vec::with_capacity(deltas.len().saturating_sub(excluded.len()));
            for (i, d) in deltas.iter().enumerate() {
                if !excluded.contains(&i) {
                    next.push(d.clone());
                }
            }
            *deltas = std::sync::Arc::new(next);
        }
        if !excluded_rich.is_empty() {
            let mut i = 0usize;
            rich.retain(|_| {
                let keep = !excluded_rich.contains(&i);
                i += 1;
                keep
            });
        }
        let keep = !deltas.is_empty() || !rich.is_empty() || (skipped == 0 && arrays_changed);
        let total_touched = touched.len();
        Some((
            Applied {
                touched,
                label: self.label.clone(),
                focus: self.focus,
                skipped,
                structural: false,
                coord_changed: false,
                refresh_sizes: None,
                style_changes,
                merge_changes: Vec::new(),
                merge_conflict: false,
                total_touched,
                recalc_journal: None,
                style_only: false,
            },
            keep,
            array_sync,
            false,
        ))
    }
}

#[inline]
pub(crate) fn effective_snapshot_style(
    styles: &crate::store::CellStyles,
    row_styles: &crate::model::AxisStyles,
    col_styles: &crate::model::AxisStyles,
    r: u32,
    c: u32,
) -> u16 {
    if let Some(&id) = styles.get(&CellRef::new(r, c)) {
        return id;
    }
    if !row_styles.is_empty()
        && let Some(&id) = row_styles.get(&r)
    {
        return id;
    }
    if !col_styles.is_empty()
        && let Some(&id) = col_styles.get(&c)
    {
        return id;
    }
    0
}

/// Pre-diffed CoW batch undo record built on a worker or caller thread with accurate forked-page accounting.
pub struct PreparedCowBatch {
    action: Box<CowBatchAction>,
    bytes: usize,
}

impl std::fmt::Debug for PreparedCowBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedCowBatch")
            .field("sheet", &self.action.sheet)
            .field("label", &self.action.label)
            .field("changed_count", &self.changed_count())
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl PreparedCowBatch {
    pub fn from_sheets(
        label: impl Into<String>,
        sheet_idx: usize,
        before: &Sheet,
        after: &Sheet,
        focus: (usize, u32, u32),
        by_site: u32,
    ) -> Option<Self> {
        Self::from_sheets_with(label, sheet_idx, before, after, focus, by_site, None)
    }

    pub fn from_sheets_with_col_widths(
        label: impl Into<String>,
        sheet_idx: usize,
        before: &Sheet,
        after: &Sheet,
        focus: (usize, u32, u32),
        by_site: u32,
        col_widths: Vec<(u32, Option<f32>, Option<f32>)>,
    ) -> Option<Self> {
        let (mut action, mut bytes) = CowBatchAction::from_sheets_with(
            label.into(),
            sheet_idx,
            before,
            after,
            focus,
            by_site,
            None,
        )?;
        if !col_widths.is_empty() {
            bytes += std::mem::size_of::<MetaEdit>()
                + col_widths.capacity() * std::mem::size_of::<(u32, Option<f32>, Option<f32>)>();
            action.paste_widths = Some(Box::new(MetaEdit {
                sheet: sheet_idx,
                col_widths,
                ..Default::default()
            }));
        }
        Some(Self {
            action: Box::new(action),
            bytes,
        })
    }

    fn into_entry_parts(self) -> (Box<CowBatchAction>, usize) {
        (self.action, self.bytes)
    }

    pub fn from_sheets_with(
        label: impl Into<String>,
        sheet_idx: usize,
        before: &Sheet,
        after: &Sheet,
        focus: (usize, u32, u32),
        by_site: u32,
        refresh_sizes: Option<(Vec<(String, u32, u32)>, Vec<(String, u32, u32)>)>,
    ) -> Option<Self> {
        let (action, bytes) = CowBatchAction::from_sheets_with(
            label.into(),
            sheet_idx,
            before,
            after,
            focus,
            by_site,
            refresh_sizes,
        )?;
        Some(Self {
            action: Box::new(action),
            bytes,
        })
    }

    pub fn changed_count(&self) -> usize {
        self.action.all_mask.len()
            + self.action.row_style_deltas.len()
            + self.action.col_style_deltas.len()
    }

    /// Number of cells whose value or formula changed (excluding pure style edits).
    pub fn cell_change_count(&self) -> usize {
        self.action.cell_mask.len()
    }

    /// Exact `(sheet, row, col)` keys of every cell whose value or formula changed.
    pub fn cell_change_keys(&self) -> Vec<(usize, u32, u32)> {
        let sheet = self.action.sheet;
        let mut keys = Vec::with_capacity(self.action.cell_mask.len());
        keys.extend(
            self.action
                .cell_mask
                .iter()
                .map(|k| (sheet, k.row, k.col)),
        );
        keys
    }

    pub fn payload_bytes(&self) -> usize {
        self.bytes
    }
}

// Each rectangle here was proved complete by RetiredSpill::capture. Its
// area is bounded by the number of actual edits. Keep page masks for O(1)
// membership even when thousands of independent owners were overwritten.
#[derive(Default)]
struct RetiredMask {
    cells: crate::model::CellJournal,
    rects: Vec<crate::transfer::Rect>,
}

impl RetiredMask {
    fn add(&mut self, anchor: CellRef, (h, w): (u32, u32)) {
        self.rects.push((
            anchor.row,
            anchor.col,
            anchor.row + h - 1,
            anchor.col + w - 1,
        ));
        for col in anchor.col..anchor.col + w {
            for row in anchor.row..anchor.row + h {
                self.cells.insert(CellRef::new(row, col));
            }
        }
    }

    fn intersects_fixed(&self, sheet: &Sheet) -> bool {
        use crate::transfer::{RegionCoverage, region_coverage};
        if sheet.arrays.is_empty() {
            return false;
        }
        let fixed: Vec<_> = sheet.arrays.iter().map(|&(_, rect)| rect).collect();
        region_coverage(&self.rects, &[], &fixed)
            .iter()
            .any(|&v| v != RegionCoverage::Disjoint)
    }
}

/// Snapshot edits can retire an anchor and its cached results together. Retain
/// only the affected shapes so replay never overwrites unrelated recalculations.
struct SpillShapeChange {
    anchor: CellRef,
    before: Option<(u32, u32)>,
    after: Option<(u32, u32)>,
}

impl SpillShapeChange {
    fn capture(before: &Sheet, after: &Sheet, cells: &crate::model::CellJournal) -> Vec<Self> {
        let (old, new) = (&before.spill_shapes, &after.spill_shapes);
        if old.ptr_eq(new) {
            return Vec::new();
        }
        old.keys().chain(new.keys().filter(|k| !old.contains_key(*k)))
            .filter(|k| cells.contains(k))
            .filter_map(|&anchor| {
                let before = old.get(&anchor).copied();
                let after = new.get(&anchor).copied();
                (before != after).then_some(Self { anchor, before, after })
            })
            .collect()
    }

    fn target(&self, redo: bool) -> Option<(u32, u32)> {
        if redo { self.after } else { self.before }
    }

    fn covers(&self, key: CellRef, redo: bool) -> bool {
        self.target(redo).is_some_and(|(h, w)| {
            key != self.anchor
                && key.row.checked_sub(self.anchor.row).is_some_and(|r| r < h)
                && key.col.checked_sub(self.anchor.col).is_some_and(|c| c < w)
        })
    }

    fn apply(&self, sheet: &mut Sheet, redo: bool) {
        if let Some(shape) = self.target(redo) {
            sheet.spill_shapes.insert(self.anchor, shape);
        } else {
            sheet.spill_shapes.remove(&self.anchor);
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum OwnerCheck {
    #[default]
    Now,
    Preview,
    Checked,
}

#[derive(Clone, Copy, Default)]
struct CowReplayPass<'a> {
    conflicts: Option<&'a HashSet<(usize, (u32, u32))>>,
    owners: OwnerCheck,
}

struct CowBatchAction {
    shape_changes: Vec<SpillShapeChange>,
    // Unchanged styles are normally dropped. A tail becoming an authored input
    // (or the reverse) still needs its effective style for the replay guard.
    spill_styles: std::collections::HashMap<CellRef, u16>,
    before_spilled: crate::model::CellSet<CellRef>,
    after_spilled: crate::model::CellSet<CellRef>,
    /// Before the batch or paste, these cells inherited their row/column format.
    inherited_before: crate::model::CellJournal,
    /// Per-cell rich-text deltas carried from `TxDelta::CellBatch`.
    cell_rich: Vec<crate::tx::CellRichDelta>,
    /// Additional per-sheet slices for multi-sheet `TxDelta::CellBatch` commits.
    extra_sheets: Vec<CowBatchAction>,
    blank_style_mask: crate::model::CellJournal,
    // Validate style-only snapshots without retaining the sheet's value store.
    style_only_versions: Option<(crate::store::CellVersion, crate::store::CellVersion)>,
    before_dynamic: crate::model::CellSet<CellRef>,
    after_dynamic: crate::model::CellSet<CellRef>,
    sheet: usize,
    snapshot_identity: u64,
    paste_widths: Option<Box<MetaEdit>>,
    from_snapshots: bool,
    /// For formatting-only snapshots we keep inputs at the affected rich cells
    /// instead of pinning the sheet's whole value store.
    rich_only_cells: std::collections::HashMap<CellRef, Cell>,
    before_cells: crate::store::Store,
    after_cells: crate::store::Store,
    before_styles: crate::store::CellStyles,
    after_styles: crate::store::CellStyles,
    before_row_styles: crate::model::AxisStyles,
    after_row_styles: crate::model::AxisStyles,
    before_col_styles: crate::model::AxisStyles,
    after_col_styles: crate::model::AxisStyles,
    row_style_deltas: Vec<(u32, u16, u16)>,
    col_style_deltas: Vec<(u32, u16, u16)>,
    cell_mask: crate::model::CellJournal,
    style_mask: crate::model::CellJournal,
    all_mask: crate::model::CellJournal,
    excluded: crate::model::CellJournal,
    merges: Option<MergeEdit>,
    arrays: Option<ArrayEdit>,
    cf: Option<(crate::cf::CfSheet, crate::cf::CfSheet)>,
    dv: Option<move_refs::PastedValidation>,
    tables: Option<Box<(Vec<crate::table::Table>, Vec<crate::table::Table>)>>,
    notes: Option<NoteUndoEdit>,
    refresh_sizes: Option<(Vec<(String, u32, u32)>, Vec<(String, u32, u32)>)>,
    label: String,
    focus: (usize, u32, u32),
    by_site: u32,
    permutation: Option<crate::data_tools::LinePermutation>,
}

#[inline]
pub(crate) fn estimate_rich_runs_bytes(runs: &[crate::richtext::RichRun]) -> usize {
    runs.len() * std::mem::size_of::<crate::richtext::RichRun>()
        + runs
            .iter()
            .map(|r| r.text.len() + r.font.as_ref().map_or(0, String::len))
            .sum::<usize>()
}

#[inline]
pub(crate) fn estimate_rich_runs_opt_bytes(runs: &Option<Vec<crate::richtext::RichRun>>) -> usize {
    runs.as_ref().map_or(0, |v| {
        v.capacity().saturating_sub(v.len()) * std::mem::size_of::<crate::richtext::RichRun>()
            + estimate_rich_runs_bytes(v)
    })
}

#[inline]
fn push_cell_to_slab(
    slab_opt: &mut Option<crate::store::ColSlab>,
    mask: &mut [u64; 4],
    len: &mut usize,
    hf: &mut bool,
    hqf: &mut bool,
    ro: u32,
    cell: &Cell,
) {
    let r = ro as usize;
    mask[r / 64] |= 1u64 << (r % 64);
    *len += 1;
    if let Some(f) = cell.formula.as_deref() {
        *hf = true;
        if f.contains('!') {
            *hqf = true;
        }
    }
    let slab = slab_opt.get_or_insert_with(|| {
        if cell.formula.is_some() {
            crate::store::ColSlab::new_mixed()
        } else if matches!(cell.value, crate::model::Value::Number(_)) {
            crate::store::ColSlab::new_numbers()
        } else {
            crate::store::ColSlab::new_values()
        }
    });
    slab.set(ro, cell.clone());
}

#[inline]
fn same_input_views(
    a: Option<crate::store::CellView<'_>>,
    b: Option<crate::store::CellView<'_>>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.same_input(&y),
        (Some(x), None) | (None, Some(x)) => x.is_blank(),
    }
}

fn slab_has_biff_text(slab: &crate::store::ColSlab) -> bool {
    match slab {
        crate::store::ColSlab::Numbers(_) => false,
        crate::store::ColSlab::Values(vs) => {
            let mut has = false;
            vs.for_each_occupied(|_, v| {
                if let crate::model::Value::Text(t) = v
                    && t.biff_text().is_some()
                {
                    has = true;
                }
            });
            has
        }
        crate::store::ColSlab::Mixed(cs) => {
            let mut has = false;
            cs.for_each_occupied(|_, c| {
                if c.biff_text().is_some() {
                    has = true;
                }
            });
            has
        }
    }
}

fn populate_cow_spill_styles(
    cow: &mut CowBatchAction,
    cow_bytes: &mut usize,
    deltas: &[CellDelta],
    before_sheet: Option<&Sheet>,
) -> Option<crate::model::CellSet<CellRef>> {
    let sheet = before_sheet?;
    if sheet.spilled.is_empty() {
        return None;
    }
    for d in deltas {
        let k = CellRef::new(d.row, d.col);
        if d.before.is_blank() && sheet.input_state(d.row, d.col).is_spill_tail() {
            cow.spill_styles.insert(k, d.before_style);
        }
    }
    *cow_bytes += cow.spill_styles.capacity() * std::mem::size_of::<(CellRef, u16)>();
    Some(sheet.spilled.clone())
}

impl CowBatchAction {
    fn from_action_with_notes(action: &Action, notes: Option<NoteUndoEdit>) -> Option<(Self, usize)> {
        if action.deltas.len() <= COW_BATCH_THRESHOLD
            || action.snap_before.is_some()
            || action.snap_after.is_some()
            || action.merges.is_some()
            || action.shapes.is_some()
            || action.pictures.is_some()
            || action.refresh_sizes.is_some()
        {
            return None;
        }
        Self::from_cell_deltas(
            &action.deltas,
            action.label.clone(),
            action.focus,
            action.by_site,
            0,
            notes,
        )
    }

    fn from_cell_deltas(
        deltas: &[CellDelta],
        label: String,
        focus: (usize, u32, u32),
        by_site: u32,
        snapshot_identity: u64,
        notes: Option<NoteUndoEdit>,
    ) -> Option<(Self, usize)> {
        if deltas.len() <= COW_BATCH_THRESHOLD {
            return None;
        }
        let sheet = deltas.first()?.sheet;
        if deltas.iter().any(|d| d.sheet != sheet) {
            return None;
        }
        if let Some(ref n) = notes {
            if n.notes.iter().any(|&(s, ..)| s != sheet) || n.threads.iter().any(|&(s, ..)| s != sheet) {
                return None;
            }
        }
        let mut arcs = ArcHeapCounter::default();
        let (batch, base_bytes) = Self::from_sheet_deltas(
            sheet,
            deltas,
            label,
            focus,
            by_site,
            snapshot_identity,
            notes,
            Default::default(),
            Default::default(),
            Vec::new(),
            &mut arcs,
        )?;
        Some((batch, base_bytes.saturating_add(arcs.bytes())))
    }

    fn set_site_if_zero(&mut self, site: u32) {
        if self.by_site == 0 {
            self.by_site = site;
        }
        for part in &mut self.extra_sheets {
            if part.by_site == 0 {
                part.by_site = site;
            }
        }
    }

    /// Precompress a large single-sheet or multi-sheet replacement `Action` into a unified
    /// `CowBatchAction` (using `extra_sheets` for cross-sheet batches and a single shared
    /// `ArcHeapCounter` across all sheets so repeated `Arc<str>` values are never double-billed).
    fn precompress_from_action(
        action: &Action,
        before: Option<&Workbook>,
    ) -> Option<PrecompressedReplacement> {
        if action.deltas.len() <= COW_BATCH_THRESHOLD
            || action.snap_before.is_some()
            || action.snap_after.is_some()
            || action.merges.is_some()
            || action.shapes.is_some()
            || action.pictures.is_some()
            || action.refresh_sizes.is_some()
        {
            return None;
        }
        let first_sheet = action.deltas.first()?.sheet;
        let single_sheet = action.deltas.iter().all(|d| d.sheet == first_sheet);
        let mut arcs = ArcHeapCounter::default();
        let mut captured_spilled = Vec::new();
        if single_sheet {
            let (mut cow, mut base_bytes) = Self::from_sheet_deltas(
                first_sheet,
                &action.deltas,
                action.label.clone(),
                action.focus,
                action.by_site,
                0,
                None,
                Default::default(),
                Default::default(),
                Vec::new(),
                &mut arcs,
            )?;
            if let Some(spilled) = populate_cow_spill_styles(
                &mut cow,
                &mut base_bytes,
                &action.deltas,
                before.and_then(|wb| wb.sheets.get(first_sheet)),
            ) {
                captured_spilled.push((first_sheet, spilled));
            }
            return Some(PrecompressedReplacement {
                cow: Box::new(cow),
                bytes: base_bytes.saturating_add(arcs.bytes()),
                captured_spilled,
            });
        }

        // Multi-sheet batch: zero-copy contiguous run detection first, fallback to per-sheet bucketing.
        let mut sheet_order: Vec<usize> = Vec::new();
        let mut contiguous_runs: Vec<(usize, usize, usize)> = Vec::new();
        let mut contiguous_ok = true;
        let mut seen_sheets = crate::sort_filter::FxHashSet::default();
        let mut pos = 0usize;
        while pos < action.deltas.len() {
            let si = action.deltas[pos].sheet;
            if !seen_sheets.insert(si) {
                contiguous_ok = false;
                break;
            }
            sheet_order.push(si);
            let mut end = pos + 1;
            while end < action.deltas.len() && action.deltas[end].sheet == si {
                end += 1;
            }
            contiguous_runs.push((si, pos, end));
            pos = end;
        }
        let mut bucketed: std::collections::HashMap<usize, Vec<CellDelta>> =
            std::collections::HashMap::new();
        if !contiguous_ok {
            sheet_order.clear();
            seen_sheets.clear();
            for d in &action.deltas {
                if seen_sheets.insert(d.sheet) {
                    sheet_order.push(d.sheet);
                }
                bucketed.entry(d.sheet).or_default().push(d.clone());
            }
        }

        let mut built: Vec<Self> = Vec::with_capacity(sheet_order.len());
        let mut total_base_bytes = 0usize;
        for si in sheet_order {
            let slice: &[CellDelta] = if contiguous_ok {
                contiguous_runs
                    .iter()
                    .find(|&&(s, _, _)| s == si)
                    .map_or(&[], |&(_, lo, hi)| &action.deltas[lo..hi])
            } else {
                bucketed.get(&si).map_or(&[], Vec::as_slice)
            };
            if let Some((mut part, mut part_bytes)) = Self::from_sheet_deltas(
                si,
                slice,
                action.label.clone(),
                action.focus,
                action.by_site,
                0,
                None,
                Default::default(),
                Default::default(),
                Vec::new(),
                &mut arcs,
            ) {
                if let Some(spilled) = populate_cow_spill_styles(
                    &mut part,
                    &mut part_bytes,
                    slice,
                    before.and_then(|wb| wb.sheets.get(si)),
                ) {
                    captured_spilled.push((si, spilled));
                }
                total_base_bytes = total_base_bytes.saturating_add(part_bytes);
                built.push(part);
            }
        }
        if built.is_empty() {
            return None;
        }
        let mut primary = built.remove(0);
        primary.extra_sheets = built;
        let extra_vec_bytes = primary.extra_sheets.capacity() * std::mem::size_of::<CowBatchAction>();
        let total = total_base_bytes
            .saturating_add(extra_vec_bytes)
            .saturating_add(arcs.bytes());
        Some(PrecompressedReplacement {
            cow: Box::new(primary),
            bytes: total,
            captured_spilled,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn from_tx_cell_batch(
        deltas: &[CellDelta],
        sheet_ids: &[(usize, u64)],
        rich: &[crate::tx::CellRichDelta],
        overwritten_spills: &[(usize, u32, u32)],
        inherited_before: &[(usize, crate::model::CellJournal)],
        arrays: &[ArrayEdit],
        label: String,
        focus: (usize, u32, u32),
        by_site: u32,
    ) -> Option<(Self, usize)> {
        if deltas.len() <= COW_BATCH_THRESHOLD {
            return None;
        }
        let array_for = |si: usize| -> Option<ArrayEdit> {
            arrays.iter().find(|a| a.sheet == si).cloned()
        };
        let sid_of = |si: usize| -> u64 {
            sheet_ids
                .iter()
                .find(|&&(idx, _)| idx == si)
                .map_or(0, |&(_, id)| id)
        };
        let spills_for = |si: usize| -> crate::model::CellSet<CellRef> {
            let mut set = crate::model::CellSet::default();
            for &(s, r, c) in overwritten_spills {
                if s == si {
                    set.insert(CellRef::new(r, c));
                }
            }
            set
        };
        let inherited_for = |si: usize| -> crate::model::CellJournal {
            let mut mask = crate::model::CellJournal::default();
            for (s, m) in inherited_before {
                if *s == si {
                    mask.union_from(m);
                }
            }
            mask
        };

        let first_sheet = deltas[0].sheet;
        let single_sheet = deltas.iter().all(|d| d.sheet == first_sheet)
            && rich.iter().all(|r| r.sheet == first_sheet)
            && arrays.iter().all(|a| a.sheet == first_sheet);
        if single_sheet {
            let mut arcs = ArcHeapCounter::default();
            let (mut batch, mut base_bytes) = Self::from_sheet_deltas(
                first_sheet,
                deltas,
                label,
                focus,
                by_site,
                sid_of(first_sheet),
                None,
                spills_for(first_sheet),
                inherited_for(first_sheet),
                rich.to_vec(),
                &mut arcs,
            )?;
            if let Some(arr) = array_for(first_sheet) {
                base_bytes = base_bytes.saturating_add((arr.before.len() + arr.after.len()) * 32);
                batch.arrays = Some(arr);
            }
            return Some((batch, base_bytes.saturating_add(arcs.bytes())));
        }

        // Multi-sheet batch: zero-copy contiguous run detection first, fallback to per-sheet bucketing.
        let mut sheet_order: Vec<usize> = Vec::new();
        let mut contiguous_runs: Vec<(usize, usize, usize)> = Vec::new();
        let mut contiguous_ok = true;
        let mut seen_sheets = crate::sort_filter::FxHashSet::default();
        let mut pos = 0usize;
        while pos < deltas.len() {
            let si = deltas[pos].sheet;
            if !seen_sheets.insert(si) {
                contiguous_ok = false;
                break;
            }
            sheet_order.push(si);
            let mut end = pos + 1;
            while end < deltas.len() && deltas[end].sheet == si {
                end += 1;
            }
            contiguous_runs.push((si, pos, end));
            pos = end;
        }
        let mut bucketed: std::collections::HashMap<usize, Vec<CellDelta>> =
            std::collections::HashMap::new();
        if !contiguous_ok {
            sheet_order.clear();
            seen_sheets.clear();
            for d in deltas {
                if seen_sheets.insert(d.sheet) {
                    sheet_order.push(d.sheet);
                }
                bucketed.entry(d.sheet).or_default().push(d.clone());
            }
        }
        for rd in rich {
            if seen_sheets.insert(rd.sheet) {
                sheet_order.push(rd.sheet);
            }
        }

        let mut arcs = ArcHeapCounter::default();
        let mut built: Vec<Self> = Vec::with_capacity(sheet_order.len());
        let mut total_base_bytes = 0usize;
        for si in sheet_order {
            let sheet_rich: Vec<crate::tx::CellRichDelta> = rich
                .iter()
                .filter(|rd| rd.sheet == si)
                .cloned()
                .collect();
            let slice: &[CellDelta] = if contiguous_ok {
                contiguous_runs
                    .iter()
                    .find(|&&(s, _, _)| s == si)
                    .map_or(&[], |&(_, lo, hi)| &deltas[lo..hi])
            } else {
                bucketed.get(&si).map_or(&[], Vec::as_slice)
            };
            if let Some((mut part, mut part_bytes)) = Self::from_sheet_deltas(
                si,
                slice,
                label.clone(),
                focus,
                by_site,
                sid_of(si),
                None,
                spills_for(si),
                inherited_for(si),
                sheet_rich,
                &mut arcs,
            ) {
                if let Some(arr) = array_for(si) {
                    part_bytes =
                        part_bytes.saturating_add((arr.before.len() + arr.after.len()) * 32);
                    part.arrays = Some(arr);
                }
                built.push(part);
                total_base_bytes = total_base_bytes.saturating_add(part_bytes);
            }
        }
        if built.is_empty() {
            return None;
        }
        let mut primary = built.remove(0);
        primary.extra_sheets = built;
        let extra_vec_bytes = primary.extra_sheets.capacity() * std::mem::size_of::<CowBatchAction>();
        let total = total_base_bytes
            .saturating_add(extra_vec_bytes)
            .saturating_add(arcs.bytes());
        Some((primary, total))
    }

    #[allow(clippy::too_many_arguments)]
    fn from_sheet_deltas(
        sheet: usize,
        deltas: &[CellDelta],
        label: String,
        focus: (usize, u32, u32),
        by_site: u32,
        snapshot_identity: u64,
        notes: Option<NoteUndoEdit>,
        overwritten_spills: crate::model::CellSet<CellRef>,
        inherited_before: crate::model::CellJournal,
        cell_rich: Vec<crate::tx::CellRichDelta>,
        arcs: &mut ArcHeapCounter,
    ) -> Option<(Self, usize)> {
        let mut before_cells = crate::store::Store::default();
        let mut after_cells = crate::store::Store::default();
        let mut before_styles = crate::store::CellStyles::default();
        let mut after_styles = crate::store::CellStyles::default();
        let mut cell_mask = crate::model::CellJournal::default();
        let mut style_mask = crate::model::CellJournal::default();
        let mut blank_style_mask = crate::model::CellJournal::default();
        let mut before_dynamic = crate::model::CellSet::default();
        let mut after_dynamic = crate::model::CellSet::default();
        let mut spill_styles = std::collections::HashMap::new();
        let mut before_spilled = crate::model::CellSet::default();

        let row_major = !deltas.is_empty()
            && deltas
                .windows(2)
                .all(|w| (w[0].row, w[0].col) < (w[1].row, w[1].col));
        let col_major = !deltas.is_empty()
            && !row_major
            && deltas
                .windows(2)
                .all(|w| (w[0].col, w[0].row) < (w[1].col, w[1].row));

        if row_major {
            let p_lo = deltas.first().unwrap().row / crate::store::PAGE_ROWS;
            let p_hi = deltas.last().unwrap().row / crate::store::PAGE_ROWS;
            if p_lo <= p_hi && p_hi.saturating_sub(p_lo) <= 8_192 {
                // Contiguous per-page parallel slab builder: zero BTreeMap lookups and zero
                // 500k intermediate `(ro, &Cell)` Vec allocations.
                let mut page_slices: Vec<(u32, usize, usize)> = Vec::new();
                let mut start = 0usize;
                while start < deltas.len() {
                    let pi = deltas[start].row / crate::store::PAGE_ROWS;
                    let next_page_row = u64::from(pi + 1) * u64::from(crate::store::PAGE_ROWS);
                    let end = start + deltas[start..].partition_point(|d| u64::from(d.row) < next_page_row);
                    page_slices.push((pi, start, end));
                    start = end;
                }

                struct PageColBuild {
                    col: u32,
                    before_slab: Option<crate::store::ColSlab>,
                    after_slab: Option<crate::store::ColSlab>,
                    before_len: usize,
                    after_len: usize,
                    before_mask: [u64; 4],
                    after_mask: [u64; 4],
                    before_hf: bool,
                    before_hqf: bool,
                    after_hf: bool,
                    after_hqf: bool,
                    cell_mask: [u64; 4],
                    style_mask: [u64; 4],
                    blank_style_mask: [u64; 4],
                }
                struct PageBuild {
                    pi: u32,
                    cols: Vec<PageColBuild>,
                    before_styles: Vec<(CellRef, u16)>,
                    after_styles: Vec<(CellRef, u16)>,
                    before_dynamic: Vec<CellRef>,
                    after_dynamic: Vec<CellRef>,
                    spill_styles: Vec<(CellRef, u16)>,
                    unique_arcs: Vec<(usize, usize)>,
                }

                let spills_ref = &overwritten_spills;
                let build_page = |pi: u32, slice: &[CellDelta]| -> PageBuild {
                    let mut cols: Vec<PageColBuild> = Vec::new();
                    let mut dense_col_idx = [u16::MAX; 256];
                    let mut sparse_col_idx: std::collections::HashMap<u32, usize> =
                        std::collections::HashMap::new();
                    let mut b_styles = Vec::new();
                    let mut a_styles = Vec::new();
                    let mut b_dyn = Vec::new();
                    let mut a_dyn = Vec::new();
                    let mut sp_styles = Vec::new();
                    let has_spills = !spills_ref.is_empty();

                    for d in slice {
                        let ro = d.row % crate::store::PAGE_ROWS;
                        let (old_dynamic, new_dynamic) = d.dynamic.unwrap_or_default();
                        let key = CellRef::new(d.row, d.col);
                        if old_dynamic {
                            b_dyn.push(key);
                        }
                        if new_dynamic {
                            a_dyn.push(key);
                        }
                        let was_spill = has_spills && spills_ref.contains(&key);
                        let cell_changed =
                            was_spill || old_dynamic != new_dynamic || !d.before.same_input(&d.after);
                        let style_changed = d.before_style != d.after_style;
                        if !cell_changed && !style_changed {
                            continue;
                        }
                        if was_spill {
                            sp_styles.push((key, d.before_style));
                        }
                        let slot_idx = if (d.col as usize) < 256 {
                            let cur = dense_col_idx[d.col as usize];
                            if cur != u16::MAX {
                                cur as usize
                            } else {
                                let idx = cols.len();
                                dense_col_idx[d.col as usize] = idx as u16;
                                cols.push(PageColBuild {
                                    col: d.col,
                                    before_slab: None,
                                    after_slab: None,
                                    before_len: 0,
                                    after_len: 0,
                                    before_mask: [0; 4],
                                    after_mask: [0; 4],
                                    before_hf: false,
                                    before_hqf: false,
                                    after_hf: false,
                                    after_hqf: false,
                                    cell_mask: [0; 4],
                                    style_mask: [0; 4],
                                    blank_style_mask: [0; 4],
                                });
                                idx
                            }
                        } else {
                            *sparse_col_idx.entry(d.col).or_insert_with(|| {
                                let idx = cols.len();
                                cols.push(PageColBuild {
                                    col: d.col,
                                    before_slab: None,
                                    after_slab: None,
                                    before_len: 0,
                                    after_len: 0,
                                    before_mask: [0; 4],
                                    after_mask: [0; 4],
                                    before_hf: false,
                                    before_hqf: false,
                                    after_hf: false,
                                    after_hqf: false,
                                    cell_mask: [0; 4],
                                    style_mask: [0; 4],
                                    blank_style_mask: [0; 4],
                                });
                                idx
                            })
                        };
                        let cb = &mut cols[slot_idx];
                        let w = (ro / 64) as usize;
                        let bit = 1u64 << (ro % 64);
                        if cell_changed {
                            if !d.before.is_blank() {
                                push_cell_to_slab(
                                    &mut cb.before_slab,
                                    &mut cb.before_mask,
                                    &mut cb.before_len,
                                    &mut cb.before_hf,
                                    &mut cb.before_hqf,
                                    ro,
                                    &d.before,
                                );
                            }
                            if !d.after.is_blank() {
                                push_cell_to_slab(
                                    &mut cb.after_slab,
                                    &mut cb.after_mask,
                                    &mut cb.after_len,
                                    &mut cb.after_hf,
                                    &mut cb.after_hqf,
                                    ro,
                                    &d.after,
                                );
                            }
                            cb.cell_mask[w] |= bit;
                            if !style_changed && d.before_style != 0 {
                                if d.before.is_blank() {
                                    b_styles.push((key, d.before_style));
                                }
                                if d.after.is_blank() {
                                    a_styles.push((key, d.after_style));
                                }
                            }
                        }
                        if style_changed {
                            b_styles.push((key, d.before_style));
                            a_styles.push((key, d.after_style));
                            cb.style_mask[w] |= bit;
                            if !cell_changed && d.before.is_blank() && d.after.is_blank() {
                                cb.blank_style_mask[w] |= bit;
                            }
                        }
                    }
                    let mut local_arcs = LocalArcSet::default();
                    for cb in &cols {
                        if let Some(ref s) = cb.before_slab {
                            local_arcs.add_slab(s);
                        }
                        if let Some(ref s) = cb.after_slab {
                            local_arcs.add_slab(s);
                        }
                    }
                    PageBuild {
                        pi,
                        cols,
                        before_styles: b_styles,
                        after_styles: a_styles,
                        before_dynamic: b_dyn,
                        after_dynamic: a_dyn,
                        spill_styles: sp_styles,
                        unique_arcs: local_arcs.entries,
                    }
                };

                let built_pages: Vec<PageBuild> = if page_slices.len() >= 4 {
                    let next = std::sync::atomic::AtomicUsize::new(0);
                    let out: Vec<std::sync::Mutex<Option<PageBuild>>> = (0..page_slices.len())
                        .map(|_| std::sync::Mutex::new(None))
                        .collect();
                    let deltas_ref = deltas;
                    crate::formula::pool::run_parallel(page_slices.len().min(8), |_| loop {
                        let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= page_slices.len() {
                            break;
                        }
                        let (pi, lo, hi) = page_slices[idx];
                        let pb = build_page(pi, &deltas_ref[lo..hi]);
                        *out[idx].lock().unwrap() = Some(pb);
                    });
                    out.into_iter()
                        .map(|m| m.into_inner().unwrap().expect("page built"))
                        .collect()
                } else {
                    page_slices
                        .iter()
                        .map(|&(pi, lo, hi)| build_page(pi, &deltas[lo..hi]))
                        .collect()
                };

                let n_pages = (p_hi - p_lo + 1) as usize;
                let mut before_cols_map: std::collections::BTreeMap<u32, crate::store::GatheredColumn> =
                    std::collections::BTreeMap::new();
                let mut after_cols_map: std::collections::BTreeMap<u32, crate::store::GatheredColumn> =
                    std::collections::BTreeMap::new();
                for pb in built_pages {
                    let page_slot = (pb.pi - p_lo) as usize;
                    for (ptr, len) in pb.unique_arcs {
                        arcs.add_ptr_len(ptr, len);
                    }
                    for (k, s) in pb.before_styles {
                        before_styles.insert(k, s);
                    }
                    for (k, s) in pb.after_styles {
                        after_styles.insert(k, s);
                    }
                    for k in pb.before_dynamic {
                        before_dynamic.insert(k);
                    }
                    for k in pb.after_dynamic {
                        after_dynamic.insert(k);
                    }
                    for (k, s) in pb.spill_styles {
                        before_spilled.insert(k);
                        spill_styles.insert(k, s);
                    }
                    for cb in pb.cols {
                        if cb.cell_mask != [0; 4] {
                            cell_mask.or_page_mask(pb.pi, cb.col, cb.cell_mask);
                        }
                        if cb.style_mask != [0; 4] {
                            style_mask.or_page_mask(pb.pi, cb.col, cb.style_mask);
                        }
                        if cb.blank_style_mask != [0; 4] {
                            blank_style_mask.or_page_mask(pb.pi, cb.col, cb.blank_style_mask);
                        }
                        if let Some(slab) = cb.before_slab {
                            let gc = before_cols_map.entry(cb.col).or_insert_with(|| {
                                crate::store::GatheredColumn {
                                    col: cb.col,
                                    slabs: (0..n_pages).map(|_| None).collect(),
                                    len_delta: 0,
                                    has_formula: false,
                                    has_qual_formula: false,
                                    vacated_masks: Vec::new(),
                                    occupied_masks: Vec::new(),
                                }
                            });
                            gc.len_delta += cb.before_len as isize;
                            gc.has_formula |= cb.before_hf;
                            gc.has_qual_formula |= cb.before_hqf;
                            gc.slabs[page_slot] = Some(crate::store::GatheredSlab {
                                cells: std::sync::Arc::new(slab),
                                row_mask: cb.before_mask,
                            });
                        }
                        if let Some(slab) = cb.after_slab {
                            let gc = after_cols_map.entry(cb.col).or_insert_with(|| {
                                crate::store::GatheredColumn {
                                    col: cb.col,
                                    slabs: (0..n_pages).map(|_| None).collect(),
                                    len_delta: 0,
                                    has_formula: false,
                                    has_qual_formula: false,
                                    vacated_masks: Vec::new(),
                                    occupied_masks: Vec::new(),
                                }
                            });
                            gc.len_delta += cb.after_len as isize;
                            gc.has_formula |= cb.after_hf;
                            gc.has_qual_formula |= cb.after_hqf;
                            gc.slabs[page_slot] = Some(crate::store::GatheredSlab {
                                cells: std::sync::Arc::new(slab),
                                row_mask: cb.after_mask,
                            });
                        }
                    }
                }
                if !before_cols_map.is_empty() {
                    let mut dummy = crate::model::CellJournal::default();
                    before_cells.install_gathered_columns(
                        p_lo,
                        p_hi,
                        before_cols_map.into_values().collect(),
                        &mut dummy,
                    );
                }
                if !after_cols_map.is_empty() {
                    let mut dummy = crate::model::CellJournal::default();
                    after_cells.install_gathered_columns(
                        p_lo,
                        p_hi,
                        after_cols_map.into_values().collect(),
                        &mut dummy,
                    );
                }
            } else {
                // Unreachable for valid Excel rows (`MAX_ROWS = 1_048_576` -> 4,096 pages),
                // kept as safe fallback for synthetic tests with > 2M-row spans.
                Self::ingest_general_deltas(
                    deltas,
                    &overwritten_spills,
                    &mut before_cells,
                    &mut after_cells,
                    &mut before_styles,
                    &mut after_styles,
                    &mut cell_mask,
                    &mut style_mask,
                    &mut blank_style_mask,
                    &mut before_dynamic,
                    &mut after_dynamic,
                    &mut before_spilled,
                    &mut spill_styles,
                    arcs,
                );
            }
        } else if col_major {
            // Parallel per-(column, page-run) slab builder with zero BTreeMap allocations:
            // partitions strictly ascending `(col, row)` deltas at page boundaries so every
            // `(col, pi)` slab is owned by exactly one worker and assembled in ascending `col` order.
            let mut col_slices: Vec<(u32, usize, usize)> = Vec::new();
            let mut pos = 0usize;
            while pos < deltas.len() {
                let col = deltas[pos].col;
                let end = pos + deltas[pos..].partition_point(|d| d.col == col);
                col_slices.push((col, pos, end));
                pos = end;
            }
            let mut p_lo = u32::MAX;
            let mut p_hi = 0u32;
            for &(_, lo, hi) in &col_slices {
                p_lo = p_lo.min(deltas[lo].row / crate::store::PAGE_ROWS);
                p_hi = p_hi.max(deltas[hi - 1].row / crate::store::PAGE_ROWS);
            }
            if p_lo <= p_hi && p_hi.saturating_sub(p_lo) <= 8_192 {
                let target_chunk_len = (deltas.len() / 32).clamp(2_048, 16_384);
                let mut chunks: Vec<(usize, u32, usize, usize)> =
                    Vec::with_capacity(col_slices.len());
                for (col_idx, &(col, c_lo, c_hi)) in col_slices.iter().enumerate() {
                    let mut start = c_lo;
                    while start < c_hi {
                        if c_hi - start <= target_chunk_len {
                            chunks.push((col_idx, col, start, c_hi));
                            break;
                        }
                        let approx_end = start + target_chunk_len;
                        let split_pi = deltas[approx_end - 1].row / crate::store::PAGE_ROWS;
                        let next_page_row =
                            u64::from(split_pi + 1) * u64::from(crate::store::PAGE_ROWS);
                        let end = start
                            + deltas[start..c_hi]
                                .partition_point(|d| u64::from(d.row) < next_page_row);
                        chunks.push((col_idx, col, start, end));
                        start = end;
                    }
                }

                struct ColPageBuild {
                    pi: u32,
                    before_slab: Option<crate::store::ColSlab>,
                    after_slab: Option<crate::store::ColSlab>,
                    before_len: usize,
                    after_len: usize,
                    before_mask: [u64; 4],
                    after_mask: [u64; 4],
                    before_hf: bool,
                    before_hqf: bool,
                    after_hf: bool,
                    after_hqf: bool,
                    cell_mask: [u64; 4],
                    style_mask: [u64; 4],
                    blank_style_mask: [u64; 4],
                }
                struct ColChunkBuild {
                    col_idx: usize,
                    col: u32,
                    pages: Vec<ColPageBuild>,
                    before_styles: Vec<(CellRef, u16)>,
                    after_styles: Vec<(CellRef, u16)>,
                    before_dynamic: Vec<CellRef>,
                    after_dynamic: Vec<CellRef>,
                    spill_styles: Vec<(CellRef, u16)>,
                    unique_arcs: Vec<(usize, usize)>,
                }

                let spills_ref = &overwritten_spills;
                let build_chunk = |col_idx: usize, col: u32, slice: &[CellDelta]| -> ColChunkBuild {
                    let mut pages: Vec<ColPageBuild> = Vec::new();
                    let mut b_styles = Vec::new();
                    let mut a_styles = Vec::new();
                    let mut b_dyn = Vec::new();
                    let mut a_dyn = Vec::new();
                    let mut sp_styles = Vec::new();
                    let mut local_arcs = LocalArcSet::default();
                    let has_spills = !spills_ref.is_empty();

                    let mut cur: Option<ColPageBuild> = None;
                    let flush_page = |cur: &mut Option<ColPageBuild>,
                                      pages: &mut Vec<ColPageBuild>,
                                      local_arcs: &mut LocalArcSet| {
                        if let Some(pb) = cur.take() {
                            if let Some(ref s) = pb.before_slab {
                                local_arcs.add_slab(s);
                            }
                            if let Some(ref s) = pb.after_slab {
                                local_arcs.add_slab(s);
                            }
                            pages.push(pb);
                        }
                    };

                    for d in slice {
                        let key = CellRef::new(d.row, d.col);
                        let (old_dynamic, new_dynamic) = d.dynamic.unwrap_or_default();
                        if old_dynamic {
                            b_dyn.push(key);
                        }
                        if new_dynamic {
                            a_dyn.push(key);
                        }
                        let was_spill = has_spills && spills_ref.contains(&key);
                        let cell_changed =
                            was_spill || old_dynamic != new_dynamic || !d.before.same_input(&d.after);
                        let style_changed = d.before_style != d.after_style;
                        if !cell_changed && !style_changed {
                            continue;
                        }
                        if was_spill {
                            sp_styles.push((key, d.before_style));
                        }
                        let pi = d.row / crate::store::PAGE_ROWS;
                        let ro = d.row % crate::store::PAGE_ROWS;
                        if cur.as_ref().is_none_or(|p| p.pi != pi) {
                            flush_page(&mut cur, &mut pages, &mut local_arcs);
                            cur = Some(ColPageBuild {
                                pi,
                                before_slab: None,
                                after_slab: None,
                                before_len: 0,
                                after_len: 0,
                                before_mask: [0; 4],
                                after_mask: [0; 4],
                                before_hf: false,
                                before_hqf: false,
                                after_hf: false,
                                after_hqf: false,
                                cell_mask: [0; 4],
                                style_mask: [0; 4],
                                blank_style_mask: [0; 4],
                            });
                        }
                        let pb = cur.as_mut().unwrap();
                        let w = (ro / 64) as usize;
                        let bit = 1u64 << (ro % 64);
                        if cell_changed {
                            if !d.before.is_blank() {
                                push_cell_to_slab(
                                    &mut pb.before_slab,
                                    &mut pb.before_mask,
                                    &mut pb.before_len,
                                    &mut pb.before_hf,
                                    &mut pb.before_hqf,
                                    ro,
                                    &d.before,
                                );
                            }
                            if !d.after.is_blank() {
                                push_cell_to_slab(
                                    &mut pb.after_slab,
                                    &mut pb.after_mask,
                                    &mut pb.after_len,
                                    &mut pb.after_hf,
                                    &mut pb.after_hqf,
                                    ro,
                                    &d.after,
                                );
                            }
                            pb.cell_mask[w] |= bit;
                            if !style_changed && d.before_style != 0 {
                                if d.before.is_blank() {
                                    b_styles.push((key, d.before_style));
                                }
                                if d.after.is_blank() {
                                    a_styles.push((key, d.after_style));
                                }
                            }
                        }
                        if style_changed {
                            b_styles.push((key, d.before_style));
                            a_styles.push((key, d.after_style));
                            pb.style_mask[w] |= bit;
                            if !cell_changed && d.before.is_blank() && d.after.is_blank() {
                                pb.blank_style_mask[w] |= bit;
                            }
                        }
                    }
                    flush_page(&mut cur, &mut pages, &mut local_arcs);
                    ColChunkBuild {
                        col_idx,
                        col,
                        pages,
                        before_styles: b_styles,
                        after_styles: a_styles,
                        before_dynamic: b_dyn,
                        after_dynamic: a_dyn,
                        spill_styles: sp_styles,
                        unique_arcs: local_arcs.entries,
                    }
                };

                let built_chunks: Vec<ColChunkBuild> =
                    if chunks.len() >= 2 && deltas.len() >= 4_096 {
                        let next = std::sync::atomic::AtomicUsize::new(0);
                        let out: Vec<std::sync::Mutex<Option<ColChunkBuild>>> = (0..chunks.len())
                            .map(|_| std::sync::Mutex::new(None))
                            .collect();
                        let deltas_ref = deltas;
                        crate::formula::pool::run_parallel(chunks.len().min(8), |_| loop {
                            let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if idx >= chunks.len() {
                                break;
                            }
                            let (col_idx, col, lo, hi) = chunks[idx];
                            let cb = build_chunk(col_idx, col, &deltas_ref[lo..hi]);
                            *out[idx].lock().unwrap() = Some(cb);
                        });
                        out.into_iter()
                            .map(|m| m.into_inner().unwrap().expect("col chunk built"))
                            .collect()
                    } else {
                        chunks
                            .iter()
                            .map(|&(col_idx, col, lo, hi)| build_chunk(col_idx, col, &deltas[lo..hi]))
                            .collect()
                    };

                let n_pages = (p_hi - p_lo + 1) as usize;
                let mut before_cols: Vec<Option<crate::store::GatheredColumn>> =
                    (0..col_slices.len()).map(|_| None).collect();
                let mut after_cols: Vec<Option<crate::store::GatheredColumn>> =
                    (0..col_slices.len()).map(|_| None).collect();

                for chunk in built_chunks {
                    for (ptr, len) in chunk.unique_arcs {
                        arcs.add_ptr_len(ptr, len);
                    }
                    for (k, s) in chunk.before_styles {
                        before_styles.insert(k, s);
                    }
                    for (k, s) in chunk.after_styles {
                        after_styles.insert(k, s);
                    }
                    for k in chunk.before_dynamic {
                        before_dynamic.insert(k);
                    }
                    for k in chunk.after_dynamic {
                        after_dynamic.insert(k);
                    }
                    for (k, s) in chunk.spill_styles {
                        before_spilled.insert(k);
                        spill_styles.insert(k, s);
                    }
                    for cp in chunk.pages {
                        let page_slot = (cp.pi - p_lo) as usize;
                        if cp.cell_mask != [0; 4] {
                            cell_mask.or_page_mask(cp.pi, chunk.col, cp.cell_mask);
                        }
                        if cp.style_mask != [0; 4] {
                            style_mask.or_page_mask(cp.pi, chunk.col, cp.style_mask);
                        }
                        if cp.blank_style_mask != [0; 4] {
                            blank_style_mask.or_page_mask(cp.pi, chunk.col, cp.blank_style_mask);
                        }
                        if let Some(slab) = cp.before_slab {
                            let gc = before_cols[chunk.col_idx].get_or_insert_with(|| {
                                crate::store::GatheredColumn {
                                    col: chunk.col,
                                    slabs: (0..n_pages).map(|_| None).collect(),
                                    len_delta: 0,
                                    has_formula: false,
                                    has_qual_formula: false,
                                    vacated_masks: Vec::new(),
                                    occupied_masks: Vec::new(),
                                }
                            });
                            gc.len_delta += cp.before_len as isize;
                            gc.has_formula |= cp.before_hf;
                            gc.has_qual_formula |= cp.before_hqf;
                            gc.slabs[page_slot] = Some(crate::store::GatheredSlab {
                                cells: std::sync::Arc::new(slab),
                                row_mask: cp.before_mask,
                            });
                        }
                        if let Some(slab) = cp.after_slab {
                            let gc = after_cols[chunk.col_idx].get_or_insert_with(|| {
                                crate::store::GatheredColumn {
                                    col: chunk.col,
                                    slabs: (0..n_pages).map(|_| None).collect(),
                                    len_delta: 0,
                                    has_formula: false,
                                    has_qual_formula: false,
                                    vacated_masks: Vec::new(),
                                    occupied_masks: Vec::new(),
                                }
                            });
                            gc.len_delta += cp.after_len as isize;
                            gc.has_formula |= cp.after_hf;
                            gc.has_qual_formula |= cp.after_hqf;
                            gc.slabs[page_slot] = Some(crate::store::GatheredSlab {
                                cells: std::sync::Arc::new(slab),
                                row_mask: cp.after_mask,
                            });
                        }
                    }
                }
                let before_gathered: Vec<_> = before_cols.into_iter().flatten().collect();
                if !before_gathered.is_empty() {
                    let mut dummy = crate::model::CellJournal::default();
                    before_cells.install_gathered_columns(p_lo, p_hi, before_gathered, &mut dummy);
                }
                let after_gathered: Vec<_> = after_cols.into_iter().flatten().collect();
                if !after_gathered.is_empty() {
                    let mut dummy = crate::model::CellJournal::default();
                    after_cells.install_gathered_columns(p_lo, p_hi, after_gathered, &mut dummy);
                }
            } else {
                Self::ingest_general_deltas(
                    deltas,
                    &overwritten_spills,
                    &mut before_cells,
                    &mut after_cells,
                    &mut before_styles,
                    &mut after_styles,
                    &mut cell_mask,
                    &mut style_mask,
                    &mut blank_style_mask,
                    &mut before_dynamic,
                    &mut after_dynamic,
                    &mut before_spilled,
                    &mut spill_styles,
                    arcs,
                );
            }
        } else if !deltas.is_empty() {
            Self::ingest_general_deltas(
                deltas,
                &overwritten_spills,
                &mut before_cells,
                &mut after_cells,
                &mut before_styles,
                &mut after_styles,
                &mut cell_mask,
                &mut style_mask,
                &mut blank_style_mask,
                &mut before_dynamic,
                &mut after_dynamic,
                &mut before_spilled,
                &mut spill_styles,
                arcs,
            );
        }

        let mut all_mask = cell_mask.clone();
        if !style_mask.is_empty() {
            all_mask.union_from(&style_mask);
        }
        if all_mask.is_empty() && cell_rich.is_empty() {
            return None;
        }
        let mut filtered_inherited = crate::model::CellJournal::default();
        if !inherited_before.is_empty() && !style_mask.is_empty() {
            for (&(pi, col), &inh_bits) in inherited_before.page_masks() {
                if let Some(&st_bits) = style_mask.page_masks().get(&(pi, col)) {
                    let bits = [
                        inh_bits[0] & st_bits[0],
                        inh_bits[1] & st_bits[1],
                        inh_bits[2] & st_bits[2],
                        inh_bits[3] & st_bits[3],
                    ];
                    if bits != [0; 4] {
                        filtered_inherited.or_page_mask(pi, col, bits);
                    }
                }
            }
        }

        let mut cell_rich_bytes =
            cell_rich.capacity() * std::mem::size_of::<crate::tx::CellRichDelta>();
        for rd in &cell_rich {
            arcs.add_cell_pair(&rd.before_cell, &rd.after_cell);
            cell_rich_bytes = cell_rich_bytes
                .saturating_add(estimate_rich_runs_opt_bytes(&rd.before_runs))
                .saturating_add(estimate_rich_runs_opt_bytes(&rd.after_runs));
        }
        let notes_bytes = notes.as_ref().map_or(0, NoteUndoEdit::payload_bytes);
        let spilled_bytes = before_spilled.capacity() * std::mem::size_of::<CellRef>()
            + spill_styles.capacity() * std::mem::size_of::<(CellRef, u16)>();
        let payload = before_cells.unique_payload_bytes()
            + after_cells.unique_payload_bytes()
            + (before_dynamic.capacity() + after_dynamic.capacity()) * std::mem::size_of::<CellRef>()
            + spilled_bytes
            + before_styles.payload_bytes()
            + after_styles.payload_bytes()
            + cell_mask.payload_bytes()
            + style_mask.payload_bytes()
            + blank_style_mask.payload_bytes()
            + all_mask.payload_bytes()
            + filtered_inherited.payload_bytes()
            + cell_rich_bytes
            + notes_bytes;
        Some((
            Self {
                sheet,
                snapshot_identity,
                paste_widths: None,
                from_snapshots: false,
                shape_changes: Vec::new(),
                spill_styles,
                before_spilled,
                after_spilled: Default::default(),
                inherited_before: filtered_inherited,
                cell_rich,
                extra_sheets: Vec::new(),
                style_only_versions: None,
                blank_style_mask,
                rich_only_cells: Default::default(),
                before_dynamic,
                after_dynamic,
                before_cells,
                after_cells,
                before_styles,
                after_styles,
                before_row_styles: Default::default(),
                after_row_styles: Default::default(),
                before_col_styles: Default::default(),
                after_col_styles: Default::default(),
                row_style_deltas: Vec::new(),
                col_style_deltas: Vec::new(),
                cell_mask,
                style_mask,
                all_mask,
                excluded: Default::default(),
                merges: None,
                arrays: None,
                cf: None,
                dv: None,
                tables: None,
                notes,
                refresh_sizes: None,
                label,
                focus,
                by_site,
                permutation: None,
            },
            payload,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_general_deltas(
        deltas: &[CellDelta],
        overwritten_spills: &crate::model::CellSet<CellRef>,
        before_cells: &mut crate::store::Store,
        after_cells: &mut crate::store::Store,
        before_styles: &mut crate::store::CellStyles,
        after_styles: &mut crate::store::CellStyles,
        cell_mask: &mut crate::model::CellJournal,
        style_mask: &mut crate::model::CellJournal,
        blank_style_mask: &mut crate::model::CellJournal,
        before_dynamic: &mut crate::model::CellSet<CellRef>,
        after_dynamic: &mut crate::model::CellSet<CellRef>,
        before_spilled: &mut crate::model::CellSet<CellRef>,
        spill_styles: &mut std::collections::HashMap<CellRef, u16>,
        arcs: &mut ArcHeapCounter,
    ) {
        // Replay in forward order so duplicate coordinates in `deltas` keep first `before` and last `after`
        // independently for content, style, dynamic declarations, and overwritten spills.
        let mut seen_dynamic = crate::model::CellJournal::default();
        let has_spills = !overwritten_spills.is_empty();
        for d in deltas {
            let key = CellRef::new(d.row, d.col);
            let mut dynamic_changed = false;
            if let Some((old_dynamic, new_dynamic)) = d.dynamic {
                let first_dynamic = seen_dynamic.insert(key);
                if first_dynamic && old_dynamic {
                    before_dynamic.insert(key);
                }
                if new_dynamic {
                    after_dynamic.insert(key);
                } else {
                    after_dynamic.remove_if_present(&key);
                }
                dynamic_changed = old_dynamic != new_dynamic;
            }
            let was_spill =
                has_spills && overwritten_spills.contains(&key) && before_spilled.insert(key);
            if was_spill {
                spill_styles.insert(key, d.before_style);
            }
            let had_cell = cell_mask.contains(&key);
            let cell_changed =
                was_spill || dynamic_changed || !d.before.same_input(&d.after) || had_cell;
            if cell_changed {
                let first_cell = !had_cell;
                if first_cell && !d.before.is_blank() {
                    before_cells.set(d.row, d.col, d.before.clone());
                }
                if d.after.is_blank() {
                    if !after_cells.is_empty() {
                        after_cells.remove(d.row, d.col);
                    }
                } else {
                    after_cells.set(d.row, d.col, d.after.clone());
                }
                if first_cell {
                    cell_mask.insert(key);
                }
                blank_style_mask.remove(&key);
                if d.before_style == d.after_style && !style_mask.contains(&key) {
                    if first_cell && d.before.is_blank() && d.before_style != 0 {
                        before_styles.insert(key, d.before_style);
                    }
                    if d.after.is_blank() && d.after_style != 0 {
                        after_styles.insert(key, d.after_style);
                    } else if !d.after.is_blank() {
                        after_styles.remove(&key);
                    }
                }
            }
            let had_style = style_mask.contains(&key);
            if d.before_style != d.after_style || had_style {
                if !had_style {
                    before_styles.insert(key, d.before_style);
                    style_mask.insert(key);
                }
                after_styles.insert(key, d.after_style);
                if !cell_changed && d.before.is_blank() && d.after.is_blank() {
                    blank_style_mask.insert(key);
                } else {
                    blank_style_mask.remove(&key);
                }
            }
        }
        // Account only finalized stored strings/formulas with DictText + Arc pointer deduplication.
        for (_, page) in before_cells.iter_pages() {
            for (_, slab) in page.cols.iter_entries() {
                arcs.add_slab(slab);
            }
        }
        for (_, page) in after_cells.iter_pages() {
            for (_, slab) in page.cols.iter_entries() {
                arcs.add_slab(slab);
            }
        }
    }

    // Normal recalculation can change the value of a tail without
    // changing its owner. A move which crosses its own old footprint can
    // also change the owner without changing the cached value.
    fn index_moved_tails(
        changes: &[SpillShapeChange],
        before: &Sheet,
        after: &Sheet,
        cells: &mut crate::model::CellJournal,
        styles: &mut std::collections::HashMap<CellRef, u16>,
    ) {
        if before.spilled.is_empty()
            || after.spilled.is_empty()
            || !changes
                .iter()
                .any(|g| g.before.is_none() && g.after.is_some())
        {
            return;
        }
        let bounds = |a: CellRef, (h, w): (u32, u32)| {
            (
                a.row,
                a.col,
                a.row.saturating_add(h.saturating_sub(1)),
                a.col.saturating_add(w.saturating_sub(1)),
            )
        };
        let mut left = crate::model::CellJournal::default();
        for change in changes {
            let (Some(shape), None) = (change.before, change.after) else { continue };
            for (k, _) in before.iter_rect(bounds(change.anchor, shape)) {
                if k != change.anchor && before.spilled.contains(&k) && after.spilled.contains(&k) {
                    left.insert(k);
                }
            }
        }
        if left.is_empty() {
            return;
        }
        for change in changes {
            let (None, Some(shape)) = (change.before, change.after) else { continue };
            for (k, _) in after.iter_rect(bounds(change.anchor, shape)) {
                if k != change.anchor && left.contains(&k) {
                    cells.insert(k);
                    styles.insert(k, before.style_of(k.row, k.col));
                }
            }
        }
    }

    // Once the old owner is gone, restore only the tails which changed
    // ownership. Never restore unrelated cells on the same source sheet.
    fn restore_moved_tails(&self, sheet: &mut Sheet, redo: bool) {
        if !self.from_snapshots
            || self.shape_changes.len() < 2
            || self.before_spilled.is_empty()
            || self.after_spilled.is_empty()
        {
            return;
        }
        let target = if redo {
            &self.after_cells
        } else {
            &self.before_cells
        };
        for k in self.cell_mask.iter() {
            if !self.before_spilled.contains(&k) || !self.after_spilled.contains(&k) {
                continue;
            }
            if sheet.spilled.contains(&k)
                && same_input_views(sheet.get_view(k.row, k.col), target.get_view(k.row, k.col))
            {
                continue;
            }
            let value = target
                .get(k.row, k.col)
                .map(|v| v.into_owned())
                .unwrap_or_default();
            sheet.restore_cell_from_history(k.row, k.col, Some(value), Some(true));
        }
    }

    fn from_sheets_with(
        label: String,
        sheet_idx: usize,
        before: &Sheet,
        after: &Sheet,
        focus: (usize, u32, u32),
        by_site: u32,
        refresh_sizes: Option<(Vec<(String, u32, u32)>, Vec<(String, u32, u32)>)>,
    ) -> Option<(Self, usize)> {
        let mut cell_mask = crate::model::CellJournal::default();
        let (forked_cell_bytes, _raw_diff_heap) = before
            .cells()
            .diff_into_journal(after.cells(), &mut cell_mask);
        if before.declared_dynamic_formulas != after.declared_dynamic_formulas {
            cell_mask.extend(before.declared_dynamic_formulas.symmetric_difference(&after.declared_dynamic_formulas).copied());
        }
        let mut spill_styles = std::collections::HashMap::new();
        if before.spilled != after.spilled {
            for &k in before.spilled.symmetric_difference(&after.spilled) {
                cell_mask.insert(k);
                let tail = if before.spilled.contains(&k) { before } else { after };
                spill_styles.insert(k, tail.style_of(k.row, k.col));
            }
        }
        // A recalc can change a tail's cached value without changing its input.
        // Replaying that cache as a cell edit would detach the tail from its anchor.
        if before.spilled.len().min(after.spilled.len()) < cell_mask.len() {
            for k in before.spilled.intersection(&after.spilled) {
                cell_mask.remove(k);
            }
        } else if !cell_mask.is_empty() {
            cell_mask.retain(|k| !before.spilled.contains(k) || !after.spilled.contains(k));
        }
        let shape_changes = SpillShapeChange::capture(before, after, &cell_mask);
        Self::index_moved_tails(&shape_changes, before, after, &mut cell_mask, &mut spill_styles);
        let mut style_mask = crate::model::CellJournal::default();
        before.styles.diff_into_journal(&after.styles, &mut style_mask);

        // Match compressed CellDelta history for blank formatting edits. Keep
        // the mask sparse and page-wise even when formatting a whole column.
        let mut blank_style_mask = crate::model::CellJournal::default();
        for (&(page, col), &styles) in style_mask.page_masks() {
            let present = before.cells().page(page).and_then(|p| p.cols.get(col))
                .map_or([0; 4], |slab| slab.row_mask());
            let changed = cell_mask.page_masks().get(&(page, col)).copied().unwrap_or_default();
            let blank = std::array::from_fn(|w| styles[w] & !present[w] & !changed[w]);
            blank_style_mask.or_page_mask(page, col, blank);
        }
        let style_only_versions = (cell_mask.is_empty() && !blank_style_mask.is_empty())
            .then(|| (before.cells().version.clone(), after.cells().version.clone()));

        let mut row_style_deltas = Vec::new();
        if before.row_styles != after.row_styles {
            before.row_styles.visit_diff_spans(&after.row_styles, |lo, hi, b, a| {
                let b_id = b.unwrap_or(0);
                let a_id = a.unwrap_or(0);
                if b_id != a_id {
                    row_style_deltas.extend((lo..=hi).map(|r| (r, b_id, a_id)));
                }
                std::ops::ControlFlow::Continue(())
            });
        }
        let mut col_style_deltas = Vec::new();
        if before.col_styles != after.col_styles {
            before.col_styles.visit_diff_spans(&after.col_styles, |lo, hi, b, a| {
                let b_id = b.unwrap_or(0);
                let a_id = a.unwrap_or(0);
                if b_id != a_id {
                    col_style_deltas.extend((lo..=hi).map(|c| (c, b_id, a_id)));
                }
                std::ops::ControlFlow::Continue(())
            });
        }
        let merges = if before.merges.revision() != after.merges.revision() {
            MergeEdit::between(sheet_idx, &before.merges, &after.merges)
        } else {
            None
        };
        let arrays = (before.arrays != after.arrays).then(|| ArrayEdit {
            sheet: sheet_idx,
            before: before.arrays.clone(),
            after: after.arrays.clone(),
        });
        let cf = (before.cf != after.cf).then(|| (before.cf.clone(), after.cf.clone()));
        let dv = (before.dv != after.dv)
            .then(|| move_refs::PastedValidation::new(after, before.dv.clone()));
        let tables = (before.tables != after.tables)
            .then(|| Box::new((before.tables.clone(), after.tables.clone())));
        let mut notes = NoteUndoEdit::between_sheet(sheet_idx, before, after);
        // The visible runs may be equal or absent on both sides (e.g. two
        // different pronunciations). A later edit to them must still prevent
        // replay of the associated BIFF literal. Numeric columns need no scan.
        for (&(page, col), mask) in cell_mask.page_masks() {
            let slabs = [before, after].map(|sh| sh.cells().page(page).and_then(|p| p.cols.get(col)));
            if slabs.iter().flatten().all(|slab| slab.is_numbers()) { continue; }
            for (word, &bits) in mask.iter().enumerate() {
                let mut bits = bits;
                while bits != 0 {
                    let offset = word as u32 * 64 + bits.trailing_zeros();
                    bits &= bits - 1;
                    if slabs.iter().flatten().any(|s| s.get_view(offset).and_then(|v| v.literal_text())
                        .is_some_and(|t| t.biff_text().is_some())) {
                        let pos = (page * crate::store::PAGE_ROWS + offset, col);
                        let (b, a) = (before.rich.get(&pos), after.rich.get(&pos));
                        if b == a {
                            notes.get_or_insert_with(NoteUndoEdit::default).rich
                                .push((sheet_idx, pos, b.cloned(), a.cloned()));
                        }
                    }
                }
            }
        }
        let mut all_mask = cell_mask.clone();
        all_mask.union_from(&style_mask);
        if all_mask.is_empty()
            && row_style_deltas.is_empty()
            && col_style_deltas.is_empty()
            && merges.is_none()
            && arrays.is_none()
            && cf.is_none()
            && dv.is_none()
            && tables.is_none()
            && notes.is_none()
            && refresh_sizes.is_none()
        {
            return None;
        }
        let (before_cells, after_cells) = if cell_mask.is_empty() {
            (Default::default(), Default::default())
        } else {
            (before.cells().clone(), after.cells().clone())
        };
        let mut arcs = ArcHeapCounter::default();
        if !cell_mask.is_empty() {
            arcs.add_store_diff(before.cells(), after.cells(), &cell_mask);
        }
        let mut rich_only_cells = std::collections::HashMap::new();
        let mut rich_cell_bytes = 0;
        if cell_mask.is_empty() {
            for (_, (r, c), ..) in notes.iter().flat_map(|n| &n.rich) {
                if let Some(cell) = before.authored_input(*r, *c) {
                    arcs.add_cell(&cell);
                    rich_only_cells.insert(CellRef::new(*r, *c), cell.into_owned());
                }
            }
            rich_cell_bytes += rich_only_cells.capacity() * std::mem::size_of::<(CellRef, Cell)>();
        }
        let diff_heap = arcs.bytes();
        let has_any_style_change = !style_mask.is_empty()
            || !row_style_deltas.is_empty()
            || !col_style_deltas.is_empty();
        let (
            before_styles,
            after_styles,
            before_row_styles,
            after_row_styles,
            before_col_styles,
            after_col_styles,
            forked_style_bytes,
        ) = if !has_any_style_change {
            (
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                0,
            )
        } else {
            let (bs, as_, cell_bytes) = if style_mask.is_empty() {
                (Default::default(), Default::default(), 0)
            } else {
                (
                    before.styles.clone(),
                    after.styles.clone(),
                    before.styles.forked_payload_bytes(&after.styles),
                )
            };
            let axis_bytes = (if before.row_styles.ptr_eq(&after.row_styles) {
                0
            } else {
                before.row_styles.heap_bytes() + after.row_styles.heap_bytes()
            }) + (if before.col_styles.ptr_eq(&after.col_styles) {
                0
            } else {
                before.col_styles.heap_bytes() + after.col_styles.heap_bytes()
            });
            (
                bs,
                as_,
                before.row_styles.clone(),
                after.row_styles.clone(),
                before.col_styles.clone(),
                after.col_styles.clone(),
                cell_bytes + axis_bytes,
            )
        };
        let merges_bytes = merges.as_ref().map_or(0, |edit| {
            edit.sheets
                .iter()
                .map(|s| {
                    std::mem::size_of_val(s.added.as_slice())
                        + std::mem::size_of_val(s.removed.as_slice())
                })
                .sum()
        });
        let refresh_bytes = refresh_sizes.as_ref().map_or(0, |(b, a)| {
            (b.capacity() + a.capacity()) * std::mem::size_of::<(String, u32, u32)>()
                + b.iter().chain(a).map(|(s, _, _)| s.capacity()).sum::<usize>()
        });
        let notes_bytes = notes.as_ref().map_or(0, NoteUndoEdit::payload_bytes);
        let dynamic_bytes = if before.declared_dynamic_formulas.ptr_eq(&after.declared_dynamic_formulas) {
            0
        } else {
            (before.declared_dynamic_formulas.capacity() + after.declared_dynamic_formulas.capacity())
                * std::mem::size_of::<CellRef>()
        };
        let spilled_bytes = if before.spilled.ptr_eq(&after.spilled) {
            0
        } else {
            (before.spilled.capacity() + after.spilled.capacity()) * std::mem::size_of::<CellRef>()
        } + spill_styles.capacity() * std::mem::size_of::<(CellRef, u16)>();
        let tables_bytes = tables.as_ref().map_or(0, |pair| {
            (pair.0.capacity() + pair.1.capacity()) * std::mem::size_of::<crate::table::Table>()
                + pair
                    .0
                    .iter()
                    .chain(&pair.1)
                    .map(estimate_table_bytes)
                    .sum::<usize>()
        });
        let payload = forked_cell_bytes
            + shape_changes.capacity() * std::mem::size_of::<SpillShapeChange>()
            + dynamic_bytes
            + spilled_bytes
            + diff_heap
            + forked_style_bytes
            + (row_style_deltas.capacity() + col_style_deltas.capacity())
                * std::mem::size_of::<(u32, u16, u16)>()
            + cell_mask.payload_bytes()
            + style_mask.payload_bytes()
            + blank_style_mask.payload_bytes()
            + all_mask.payload_bytes()
            + merges_bytes
            + arrays
                .as_ref()
                .map_or(0, |a| (a.before.len() + a.after.len()) * 32)
            + dv.as_ref().map_or(0, move_refs::PastedValidation::bytes)
            + tables_bytes
            + notes_bytes
            + rich_cell_bytes
            + refresh_bytes;
        Some((
            Self {
                sheet: sheet_idx,
                snapshot_identity: after.identity,
                paste_widths: None,
                from_snapshots: true,
                shape_changes,
                spill_styles,
                before_spilled: before.spilled.clone(),
                after_spilled: after.spilled.clone(),
                inherited_before: Default::default(),
                cell_rich: Vec::new(),
                extra_sheets: Vec::new(),
                blank_style_mask,
                style_only_versions,
                rich_only_cells,
                before_dynamic: before.declared_dynamic_formulas.clone(),
                after_dynamic: after.declared_dynamic_formulas.clone(),
                before_cells,
                after_cells,
                before_styles,
                after_styles,
                before_row_styles,
                after_row_styles,
                before_col_styles,
                after_col_styles,
                row_style_deltas,
                col_style_deltas,
                cell_mask,
                style_mask,
                all_mask,
                excluded: Default::default(),
                merges,
                arrays,
                cf,
                dv,
                tables,
                notes,
                refresh_sizes,
                label,
                focus,
                by_site,
                permutation: None,
            },
            payload,
        ))
    }

    fn apply(
        &mut self,
        site: u32,
        stamp: &mut EntryStamp,
        sheets: &mut [Sheet],
        redo: bool,
        mut guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<(Applied, bool, Vec<(usize, crate::sync::SheetMetaKind)>, bool)> {
        if self.extra_sheets.is_empty()
            && self.notes.as_ref().is_none_or(|n| n.all_on_sheet(self.sheet))
        {
            return self.apply_single(site, stamp, sheets, redo, &mut guard, CowReplayPass::default());
        }
        let mut combined = Applied {
            touched: Vec::new(),
            style_changes: Vec::new(),
            label: self.label.clone(),
            focus: self.focus,
            skipped: 0,
            structural: false,
            coord_changed: false,
            refresh_sizes: None,
            merge_changes: Vec::new(),
            merge_conflict: false,
            total_touched: 0,
            recalc_journal: None,
            style_only: true,
        };
        let mut keep_any = false;
        let mut any_applied = false;
        let mut meta_sync = Vec::new();
        let mut touched_spilled = false;
        let mut merge_part = |part: Applied, keep: bool, syncs: Vec<(usize, crate::sync::SheetMetaKind)>, spilled: bool| {
            let part_active = part.total_touched > 0 || !part.merge_changes.is_empty() || !syncs.is_empty();
            combined.touched.extend(part.touched);
            combined.style_changes.extend(part.style_changes);
            combined.merge_changes.extend(part.merge_changes);
            combined.skipped += part.skipped;
            combined.total_touched += part.total_touched;
            if part_active {
                any_applied = true;
                combined.style_only &= part.style_only;
            }
            keep_any |= keep;
            meta_sync.extend(syncs);
            touched_spilled |= spilled;
        };
        let mut batch_notes = self.notes.take();
        let dead_sheets: HashSet<usize> = std::iter::once(&*self)
            .chain(&self.extra_sheets)
            .filter_map(|part| {
                let is_dead = sheets.get(part.sheet).is_none_or(|sh| {
                    !part.from_snapshots
                        && part.snapshot_identity != 0
                        && sh.identity != part.snapshot_identity
                });
                is_dead.then_some(part.sheet)
            })
            .collect();
        let mut batch_rich_conflicts: HashSet<(usize, (u32, u32))> = batch_notes
            .iter()
            .flat_map(|n| &n.rich)
            .filter(|(si, ..)| !dead_sheets.contains(si))
            .filter_map(|(si, pos, before, after)| {
                let expected = if redo { before } else { after };
                let matches = sheets
                    .get(*si)
                    .is_some_and(|sh| sh.rich.get(pos) == expected.as_ref());
                (!matches).then_some((*si, *pos))
            })
            .collect();
        if let Some(notes) = &batch_notes {
            batch_rich_conflicts.extend(vm_conflicts(&notes.vm, sheets, redo));
        }
        let extra_rc = (!batch_rich_conflicts.is_empty()).then_some(&batch_rich_conflicts);
        let sheet_part_bytes = |part: &CowBatchAction| -> usize {
            let mut rich_bytes =
                part.cell_rich.capacity() * std::mem::size_of::<crate::tx::CellRichDelta>();
            for rd in &part.cell_rich {
                rich_bytes = rich_bytes
                    .saturating_add(estimate_rich_runs_opt_bytes(&rd.before_runs))
                    .saturating_add(estimate_rich_runs_opt_bytes(&rd.after_runs));
            }
            part.before_cells.unique_payload_bytes()
                + part.after_cells.unique_payload_bytes()
                + (part.before_dynamic.capacity() + part.after_dynamic.capacity())
                    * std::mem::size_of::<CellRef>()
                + part.shape_changes.capacity() * std::mem::size_of::<SpillShapeChange>()
                + part.before_spilled.capacity() * std::mem::size_of::<CellRef>()
                + part.spill_styles.capacity() * std::mem::size_of::<(CellRef, u16)>()
                + part.before_styles.payload_bytes()
                + part.after_styles.payload_bytes()
                + part.all_mask.payload_bytes()
                + part.cell_mask.payload_bytes()
                + part.style_mask.payload_bytes()
                + part.blank_style_mask.payload_bytes()
                + part.excluded.payload_bytes()
                + part.inherited_before.payload_bytes()
                + rich_bytes
        };
        let self_pre_bytes = sheet_part_bytes(self);
        let self_pre_excl = self.excluded.payload_bytes();
        let extra_pre: Vec<(usize, usize)> = self
            .extra_sheets
            .iter()
            .map(|e| (sheet_part_bytes(e), e.excluded.payload_bytes()))
            .collect();
        let mut pass = CowReplayPass {
            conflicts: extra_rc,
            owners: OwnerCheck::Now,
        };
        // execute_cell_batches contributes at most one part per sheet. A
        // later owner conflict must not leave an earlier part installed.
        if !self.extra_sheets.is_empty()
            && self
                .iter_sheets()
                .any(|part| !part.from_snapshots && !part.shape_changes.is_empty())
        {
            let preview = CowReplayPass {
                owners: OwnerCheck::Preview,
                ..pass
            };
            let mut permitted = |part: &mut Self| {
                part.from_snapshots
                    || (part.shape_changes.is_empty() && part.arrays.is_none())
                    || part
                        .apply_single(site, stamp, sheets, redo, &mut guard, preview)
                        .is_some()
            };
            if !permitted(self) || !self.extra_sheets.iter_mut().all(permitted) {
                self.notes = batch_notes;
                return None;
            }
            pass.owners = OwnerCheck::Checked;
        }
        let mut failed_live_sheets = HashSet::new();
        let apply_result = if redo {
            let mut flags = Vec::with_capacity(self.extra_sheets.len());
            if let Some((part, sk, syncs, sp)) =
                self.apply_single(site, stamp, sheets, true, &mut guard, pass)
            {
                if !dead_sheets.contains(&self.sheet) && part.skipped > 0 && part.touched.is_empty() {
                    failed_live_sheets.insert(self.sheet);
                }
                merge_part(part, sk, syncs, sp);
                let mut ok = true;
                for extra in &mut self.extra_sheets {
                    if let Some((part, keep, syncs, sp)) =
                        extra.apply_single(site, stamp, sheets, true, &mut guard, pass)
                    {
                        if !dead_sheets.contains(&extra.sheet) && part.skipped > 0 && part.touched.is_empty() {
                            failed_live_sheets.insert(extra.sheet);
                        }
                        merge_part(part, keep, syncs, sp);
                        flags.push(keep);
                    } else {
                        ok = false;
                        break;
                    }
                }
                ok.then_some((sk, flags))
            } else {
                None
            }
        } else {
            let mut flags = vec![false; self.extra_sheets.len()];
            let mut ok = true;
            for idx in (0..self.extra_sheets.len()).rev() {
                if let Some((part, keep, syncs, sp)) =
                    self.extra_sheets[idx].apply_single(site, stamp, sheets, false, &mut guard, pass)
                {
                    let extra_si = self.extra_sheets[idx].sheet;
                    if !dead_sheets.contains(&extra_si) && part.skipped > 0 && part.touched.is_empty() {
                        failed_live_sheets.insert(extra_si);
                    }
                    merge_part(part, keep, syncs, sp);
                    flags[idx] = keep;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                if let Some((part, sk, syncs, sp)) =
                    self.apply_single(site, stamp, sheets, false, &mut guard, pass)
                {
                    if !dead_sheets.contains(&self.sheet) && part.skipped > 0 && part.touched.is_empty() {
                        failed_live_sheets.insert(self.sheet);
                    }
                    merge_part(part, sk, syncs, sp);
                    Some((sk, flags))
                } else {
                    None
                }
            } else {
                None
            }
        };
        let Some((self_keep, keep_flags)) = apply_result else {
            self.notes = batch_notes;
            return None;
        };
        if let Some(ref mut note_edit) = batch_notes {
            let prev_notes_bytes = note_edit.payload_bytes();
            if !dead_sheets.is_empty() {
                let before_notes = note_edit.notes.len();
                note_edit.notes.retain(|(si, ..)| !dead_sheets.contains(si));
                combined.skipped += before_notes - note_edit.notes.len();
                let before_threads = note_edit.threads.len();
                note_edit.threads.retain(|(si, ..)| !dead_sheets.contains(si));
                combined.skipped += before_threads - note_edit.threads.len();
                note_edit.vm.retain(|(si, ..)| !dead_sheets.contains(si));
                let before_links = note_edit.links.len();
                note_edit.links.retain(|(si, ..)| !dead_sheets.contains(si));
                combined.skipped += before_links - note_edit.links.len();
                note_edit.rich.retain(|(si, pos, ..)| {
                    if !dead_sheets.contains(si) {
                        return true;
                    }
                    let k = CellRef::new(pos.0, pos.1);
                    let covered_by_dead_mask = std::iter::once(&*self)
                        .chain(&self.extra_sheets)
                        .any(|part| {
                            part.sheet == *si
                                && part.all_mask.contains(&k)
                                && !part.excluded.contains(&k)
                        });
                    if !covered_by_dead_mask {
                        combined.skipped += 1;
                    }
                    false
                });
            }
            let kept = |si: usize, pos: (u32, u32)| {
                let k = CellRef::new(pos.0, pos.1);
                !std::iter::once(&*self)
                    .chain(&self.extra_sheets)
                    .any(|part| part.sheet == si && part.excluded.contains(&k))
            };
            note_edit.rich.retain(|(si, pos, ..)| kept(*si, *pos));
            note_edit.vm.retain(|(si, pos, ..)| kept(*si, *pos));
            let all_empty = std::iter::once(&*self)
                .chain(&self.extra_sheets)
                .all(|part| part.all_mask.is_empty());
            let replay_other = combined.skipped == 0
                || !combined.touched.is_empty()
                || all_empty
                || (failed_live_sheets.is_empty() && !dead_sheets.is_empty());
            note_edit.apply_rich_history(
                sheets,
                redo,
                &mut combined.skipped,
                Some(&batch_rich_conflicts),
            );
            if replay_other {
                let note_sync = note_edit.apply_other_history(sheets, redo, &mut combined.skipped);
                if !note_sync.is_empty() {
                    any_applied = true;
                    meta_sync.extend(note_sync);
                }
            }
            let after_notes_bytes = note_edit.payload_bytes();
            stamp.payload_bytes = stamp
                .payload_bytes
                .saturating_sub(prev_notes_bytes.saturating_sub(after_notes_bytes));
            combined.style_only = false;
            keep_any |= !note_edit.is_empty();
        }
        if !any_applied {
            combined.style_only = false;
        }
        let old_extra_cap = self.extra_sheets.capacity();
        let mut idx = 0usize;
        self.extra_sheets.retain(|extra| {
            let keep = keep_flags[idx];
            let (pre_bytes, pre_excl) = extra_pre[idx];
            idx += 1;
            if !keep {
                let dropped = pre_bytes.saturating_add(
                    extra.excluded.payload_bytes().saturating_sub(pre_excl),
                );
                stamp.payload_bytes = stamp.payload_bytes.saturating_sub(dropped);
            }
            keep
        });
        if self.extra_sheets.len() < extra_pre.len() {
            self.extra_sheets.shrink_to_fit();
            let shrunk_slots = old_extra_cap.saturating_sub(self.extra_sheets.capacity());
            stamp.payload_bytes = stamp
                .payload_bytes
                .saturating_sub(shrunk_slots * std::mem::size_of::<CowBatchAction>());
        }
        if !self_keep && !self.extra_sheets.is_empty() {
            let dropped_bytes = self_pre_bytes.saturating_add(
                self.excluded.payload_bytes().saturating_sub(self_pre_excl),
            );
            let prev_cap = self.extra_sheets.capacity();
            let mut remaining = std::mem::take(&mut self.extra_sheets);
            let mut promoted = remaining.remove(0);
            remaining.shrink_to_fit();
            let cap_delta = prev_cap.saturating_sub(remaining.capacity());
            stamp.payload_bytes = stamp
                .payload_bytes
                .saturating_sub(dropped_bytes)
                .saturating_sub(cap_delta * std::mem::size_of::<CowBatchAction>());
            promoted.label = std::mem::take(&mut self.label);
            promoted.focus = self.focus;
            promoted.by_site = self.by_site;
            promoted.extra_sheets = remaining;
            *self = promoted;
        } else if !self_keep && batch_notes.as_ref().is_some_and(|n| !n.is_empty()) {
            let dropped_bytes = self_pre_bytes.saturating_add(
                self.excluded.payload_bytes().saturating_sub(self_pre_excl),
            );
            stamp.payload_bytes = stamp.payload_bytes.saturating_sub(dropped_bytes);
            if let Some(ref note_edit) = batch_notes {
                let target_sheet = note_edit
                    .notes
                    .iter()
                    .map(|(si, ..)| *si)
                    .chain(note_edit.threads.iter().map(|(si, ..)| *si))
                    .chain(note_edit.links.iter().map(|(si, ..)| *si))
                    .chain(note_edit.rich.iter().map(|(si, ..)| *si))
                    .filter(|&si| si < sheets.len())
                    .min()
                    .unwrap_or(0);
                self.sheet = target_sheet;
            }
            self.snapshot_identity = 0;
            self.before_cells = Default::default();
            self.after_cells = Default::default();
            self.before_styles = Default::default();
            self.after_styles = Default::default();
            self.before_dynamic = Default::default();
            self.after_dynamic = Default::default();
            self.shape_changes = Vec::new();
            self.before_spilled = Default::default();
            self.after_spilled = Default::default();
            self.spill_styles = Default::default();
            self.all_mask = Default::default();
            self.cell_mask = Default::default();
            self.style_mask = Default::default();
            self.blank_style_mask = Default::default();
            self.excluded = Default::default();
            self.inherited_before = Default::default();
            self.cell_rich = Default::default();
            self.arrays = None;
        }
        self.notes = batch_notes.filter(|n| !n.is_empty());
        Some((combined, keep_any, meta_sync, touched_spilled))
    }

    fn apply_single(
        &mut self,
        site: u32,
        stamp: &mut EntryStamp,
        sheets: &mut [Sheet],
        redo: bool,
        guard: &mut impl FnMut(usize, u32, u32, &Cell) -> bool,
        pass: CowReplayPass<'_>,
    ) -> Option<(Applied, bool, Vec<(usize, crate::sync::SheetMetaKind)>, bool)> {
        let extra_rich_conflicts = pass.conflicts;
        let prev_excl_bytes = self.excluded.payload_bytes();
        let mut applied = Applied {
            touched: Vec::new(),
            style_changes: Vec::new(),
            label: self.label.clone(),
            focus: self.focus,
            skipped: 0,
            structural: false,
            coord_changed: false,
            refresh_sizes: None,
            merge_changes: Vec::new(),
            merge_conflict: false,
            total_touched: 0,
            recalc_journal: None,
            style_only: false,
        };
        let arrays_changed = self.arrays.as_ref().is_some_and(|arr| {
            crate::peer_meta::canonical_legacy_arrays(&arr.before)
                != crate::peer_meta::canonical_legacy_arrays(&arr.after)
        });
        let atomic_paste = self.dv.is_some() || self.paste_widths.is_some()
            || arrays_changed || (self.from_snapshots && !self.shape_changes.is_empty());
        let has_groups = !self.from_snapshots && !self.shape_changes.is_empty();
        let owner_cells = has_groups.then(|| {
            let mut mask = RetiredMask::default();
            for change in &self.shape_changes {
                if let Some(shape) = change.before {
                    mask.add(change.anchor, shape);
                }
            }
            mask
        });
        let standalone_rich_count = |all_mask: &crate::model::CellJournal,
                                     rich: &[crate::tx::CellRichDelta]|
         -> usize {
            rich.iter()
                .filter(|rd| !all_mask.contains(&CellRef::new(rd.row, rd.col)))
                .count()
        };
        let Some(sheet) = sheets.get(self.sheet) else {
            if atomic_paste || has_groups || pass.owners == OwnerCheck::Preview { return None; }
            applied.skipped = self.all_mask.len().saturating_sub(self.excluded.len())
                + standalone_rich_count(&self.all_mask, &self.cell_rich);
            self.cell_rich.clear();
            return Some((applied, false, Vec::new(), false));
        };
        if self.shape_changes.iter().any(|change| {
            sheet.spill_shapes.get(&change.anchor).copied() != change.target(!redo)
        }) {
            return None;
        }
        if !self.from_snapshots && self.snapshot_identity != 0 && sheet.identity != self.snapshot_identity {
            if atomic_paste || has_groups || pass.owners == OwnerCheck::Preview { return None; }
            applied.skipped = self.all_mask.len().saturating_sub(self.excluded.len())
                + standalone_rich_count(&self.all_mask, &self.cell_rich);
            self.cell_rich.clear();
            return Some((applied, false, Vec::new(), false));
        }
        if !arrays_changed && owner_cells.as_ref().is_some_and(|mask| {
            mask.intersects_fixed(sheet)
        }) {
            return None;
        }
        if let Some(arr) = &self.arrays
            && arrays_changed
        {
            let expected = if redo {
                crate::peer_meta::canonical_legacy_arrays(&arr.before)
            } else {
                crate::peer_meta::canonical_legacy_arrays(&arr.after)
            };
            if crate::peer_meta::canonical_legacy_arrays(&sheet.arrays) != expected {
                return None;
            }
        }
        if self.dv.as_ref().is_some_and(|dv| !dv.matches(sheet, redo))
            || (atomic_paste && self.cf.as_ref().is_some_and(|(before, after)| {
                &sheet.cf != if redo { before } else { after }
            }))
        {
            return None;
        }
        if let Some(widths) = &self.paste_widths {
            if sheet.identity != self.snapshot_identity || widths.col_widths.iter().any(|&(col, before, after)| {
                let expected = if redo { before } else { after };
                sheet.cols.size(col) != expected.unwrap_or_else(|| sheet.cols.default_size())
            }) {
                return None;
            }
            // Links and comments normally support partial replay. A paste with
            // widths must reject a conflict before changing any of its cells.
            if let Some(notes) = &self.notes {
                for (si, pos, before, after) in &notes.links {
                    if sheets.get(*si)?.hyperlinks.get(pos) != (if redo { before } else { after }).as_ref() {
                        return None;
                    }
                }
                for (si, (r, c), before, after) in &notes.notes {
                    if sheets.get(*si)?.notes.get(&CellRef::new(*r, *c)) != (if redo { before } else { after }).as_ref() {
                        return None;
                    }
                }
                for (si, (r, c), before, after) in &notes.threads {
                    if sheets.get(*si)?.threads.get(&CellRef::new(*r, *c)) != (if redo { before } else { after }).as_ref() {
                        return None;
                    }
                }
            }
        }
        let (
            exp_cells,
            tgt_cells,
            exp_styles,
            tgt_styles,
            exp_row_styles,
            tgt_row_styles,
            exp_col_styles,
            tgt_col_styles,
        ) = if redo {
            (
                &self.before_cells,
                &self.after_cells,
                &self.before_styles,
                &self.after_styles,
                &self.before_row_styles,
                &self.after_row_styles,
                &self.before_col_styles,
                &self.after_col_styles,
            )
        } else {
            (
                &self.after_cells,
                &self.before_cells,
                &self.after_styles,
                &self.before_styles,
                &self.after_row_styles,
                &self.before_row_styles,
                &self.after_col_styles,
                &self.before_col_styles,
            )
        };

        // True O(1) CoW snapshot swap in offline single-user mode (`site == 0 && self.by_site == 0`)
        // when neither cells nor styles have diverged since the snapshot was recorded.
        let (expected_dynamic, target_dynamic) = if redo {
            (&self.before_dynamic, &self.after_dynamic)
        } else {
            (&self.after_dynamic, &self.before_dynamic)
        };
        let (expected_spilled, target_spilled) = if redo {
            (&self.before_spilled, &self.after_spilled)
        } else {
            (&self.after_spilled, &self.before_spilled)
        };
        let tracks_declaration = |k: &CellRef| {
            self.from_snapshots || expected_dynamic.contains(k) || target_dynamic.contains(k)
        };
        // Sheet::set can install the source FONT projection while replaying a
        // literal. Guard the actual authored runs before any cell is changed.
        let blank = Cell::default();
        let mut local_rich_conflicts: HashSet<_> = if extra_rich_conflicts.is_some() {
            HashSet::new()
        } else {
            self.notes
                .iter()
                .flat_map(|n| &n.rich)
                .filter_map(|(si, pos, before, after)| {
                    let expected = if redo { before } else { after };
                    let matches = sheets.get(*si).is_some_and(|sh| {
                        if sh.rich.get(pos) != expected.as_ref() {
                            return false;
                        }
                        if !self.from_snapshots {
                            return true;
                        }
                        let input = if self.cell_mask.is_empty() {
                            self.rich_only_cells
                                .get(&CellRef::new(pos.0, pos.1))
                                .map(std::borrow::Cow::Borrowed)
                        } else {
                            exp_cells.get(pos.0, pos.1)
                        };
                        sh.authored_input(pos.0, pos.1)
                            .as_deref()
                            .unwrap_or(&blank)
                            .same_input(input.as_deref().unwrap_or(&blank))
                    });
                    (!matches).then_some((*si, *pos))
                })
                .collect()
        };
        if let Some(notes) = &self.notes {
            local_rich_conflicts.extend(vm_conflicts(&notes.vm, sheets, redo));
        }
        let rich_conflicts = extra_rich_conflicts.unwrap_or(&local_rich_conflicts);
        if !rich_conflicts.is_empty() {
            if atomic_paste { return None; }
            if self.merges.is_some() {
                applied.merge_conflict = true;
                return Some((applied, true, Vec::new(), false));
            }
        }
        let offline_untouched = site == 0
            && self.by_site == 0
            && self.from_snapshots
            // Width-bearing pastes must honor guard even on an untouched sheet.
            && self.paste_widths.is_none()
            && rich_conflicts.is_empty()
            && sheet.dynamic_formula_declarations() == expected_dynamic
            && sheet.spilled == *expected_spilled
            && self.spill_styles.iter().all(|(k, &style)| {
                !expected_spilled.contains(k)
                    || (sheet.style_of(k.row, k.col) == style && !sheet.rich.contains_key(&(k.row, k.col)))
            })
            && self.style_only_versions.as_ref().is_none_or(|(before, after)| {
                &sheet.cells().version == if redo { before } else { after }
            })
            && self.tables.as_ref().is_none_or(|pair| {
                &sheet.tables == if redo { &pair.0 } else { &pair.1 }
            })
            && self.excluded.is_empty()
            && (self.cell_mask.is_empty()
                || sheet.cells().version == exp_cells.version)
            && (self.style_mask.is_empty()
                || sheet.styles.version == exp_styles.version)
            && ((self.style_mask.is_empty() && self.row_style_deltas.is_empty())
                || sheet.row_styles == *exp_row_styles)
            && ((self.style_mask.is_empty() && self.col_style_deltas.is_empty())
                || sheet.col_styles == *exp_col_styles);
        if offline_untouched {
            // Store versions cannot certify a caller-provided per-cell guard.
            if !self.shape_changes.is_empty() {
                let blank = Cell::default();
                for k in self.all_mask.iter() {
                    let input = sheet.authored_input(k.row, k.col);
                    if !guard(self.sheet, k.row, k.col, input.as_deref().unwrap_or(&blank)) {
                        return None;
                    }
                }
            }
            if let Some(merge_edit) = &self.merges {
                let Some(changes) = merge_edit.apply(sheets, redo) else {
                    applied.merge_conflict = true;
                    return Some((applied, true, Vec::new(), false));
                };
                applied.merge_changes = changes;
            }
            let Some(sheet) = sheets.get_mut(self.sheet) else {
                return Some((applied, false, Vec::new(), false));
            };
            let mut touched_spilled = false;
            if !self.cell_mask.is_empty() {
                let dynamic_changed = sheet.declared_dynamic_formulas != *target_dynamic;
                if dynamic_changed {
                    let removed: Vec<_> = sheet
                        .declared_dynamic_formulas
                        .difference(target_dynamic)
                        .copied()
                        .collect();
                    for k in removed {
                        sheet.spill_shapes.remove(&k);
                    }
                    sheet.declared_dynamic_formulas = target_dynamic.clone();
                }
                for change in &self.shape_changes {
                    change.apply(sheet, redo);
                }
                let spilled_changed = sheet.spilled != *target_spilled;
                if spilled_changed {
                    let lost_spill = sheet.spilled.iter().any(|k| !target_spilled.contains(k));
                    sheet.spilled = target_spilled.clone();
                    if lost_spill {
                        sheet.spill_tail_overwritten = true;
                    }
                }
                touched_spilled = spilled_changed
                    || dynamic_changed
                    || !expected_spilled.is_empty()
                    || !target_spilled.is_empty();
                let had_formulas = sheet.has_formulas() || tgt_cells.has_formulas();
                *sheet.cells_mut() = tgt_cells.clone();
                if had_formulas {
                    sheet.bump_formula_revision();
                }
                let had_cleared = !sheet.cleared.is_empty();
                for (&(pi, col), &change_mask) in self.cell_mask.page_masks() {
                    let tgt_mask = tgt_cells
                        .page(pi)
                        .and_then(|p| p.cols.get(col))
                        .map_or([0; 4], |s| s.row_mask());
                    let vac = [
                        change_mask[0] & !tgt_mask[0],
                        change_mask[1] & !tgt_mask[1],
                        change_mask[2] & !tgt_mask[2],
                        change_mask[3] & !tgt_mask[3],
                    ];
                    if vac != [0; 4] {
                        sheet.cleared.or_page_mask(pi, col, vac);
                    }
                    if had_cleared {
                        let occ = [
                            change_mask[0] & tgt_mask[0],
                            change_mask[1] & tgt_mask[1],
                            change_mask[2] & tgt_mask[2],
                            change_mask[3] & tgt_mask[3],
                        ];
                        if occ != [0; 4] {
                            sheet.cleared.clear_page_mask(pi, col, occ);
                        }
                    }
                }
                if !sheet.loading {
                    sheet.edited = true;
                }
            }
            if !self.row_style_deltas.is_empty() {
                sheet.row_styles = tgt_row_styles.clone();
                sheet.bump_display_style_revision();
                if !sheet.loading {
                    sheet.edited = true;
                    sheet.styles_dirty = true;
                    sheet.row_styles_dirty = true;
                }
            }
            if !self.col_style_deltas.is_empty() {
                sheet.col_styles = tgt_col_styles.clone();
                sheet.bump_display_style_revision();
                if !sheet.loading {
                    sheet.edited = true;
                    sheet.styles_dirty = true;
                    sheet.col_styles_dirty = true;
                }
            }
            if !self.style_mask.is_empty() {
                sheet.styles = tgt_styles.clone();
                sheet.style_edits.union_from(&self.style_mask);
                sheet.bump_display_style_revision();
                if !sheet.loading {
                    sheet.edited = true;
                    sheet.styles_dirty = true;
                }
                let scap = self.style_mask.len().min(2_001);
                applied.style_changes = Vec::with_capacity(scap);
                for k in self.style_mask.iter().take(2_001) {
                    applied.style_changes.push((self.sheet, k.row, k.col));
                }
            }
            if let Some((before_cf, after_cf)) = &self.cf {
                sheet.cf = if redo { after_cf.clone() } else { before_cf.clone() };
                sheet.cf_dirty = true;
                sheet.bump_display_style_revision();
            }
            if let Some(dv) = &self.dv {
                dv.apply(sheet, redo);
            }
            if let Some(tables) = &self.tables {
                sheet.tables = if redo { tables.1.clone() } else { tables.0.clone() };
                sheet.tables_dirty = true;
                sheet.bump_display_style_revision();
                if !sheet.loading {
                    sheet.edited = true;
                }
            }
            let mut meta_sync = if let Some(ref mut note_edit) = self.notes {
                note_edit.apply_history(sheets, redo, &mut applied.skipped)
            } else {
                Vec::new()
            };
            let total = self.all_mask.len();
            applied.total_touched = total;
            let cap = total.min(2_001);
            applied.touched = Vec::with_capacity(cap);
            for k in self.all_mask.iter().take(2_001) {
                applied.touched.push((self.sheet, k.row, k.col));
            }
            if let Some(arr) = &self.arrays
                && arrays_changed
            {
                let before_arr = sheets.get(arr.sheet).map(|s| s.arrays.clone());
                arr.apply(sheets, redo, &mut applied.touched);
                applied.total_touched = applied.total_touched.max(applied.touched.len());
                touched_spilled = true;
                if let Some(b) = before_arr
                    && let Some(after) = sheets.get(arr.sheet).map(|s| s.arrays.clone())
                {
                    let cb = crate::peer_meta::canonical_legacy_arrays(&b);
                    let ca = crate::peer_meta::canonical_legacy_arrays(&after);
                    if cb != ca {
                        meta_sync.push((
                            arr.sheet,
                            crate::sync::SheetMetaKind::LegacyArrays {
                                before: cb,
                                after: ca,
                            },
                        ));
                    }
                }
            }
            self.restore_moved_tails(&mut sheets[self.sheet], redo);
            if !touched_spilled && self.tables.is_none() && !arrays_changed {
                applied.recalc_journal = Some((self.sheet, self.cell_mask.clone()));
            }
            applied.style_only = self.cell_mask.is_empty()
                && !touched_spilled
                && self.merges.is_none()
                && !arrays_changed
                && self.refresh_sizes.is_none()
                && self.notes.is_none()
                && self.dv.is_none()
                && self.tables.is_none()
                && self.paste_widths.is_none();
            applied.refresh_sizes = self
                .refresh_sizes
                .clone()
                .map(|(b, a)| if redo { a } else { b });
            return Some((applied, true, meta_sync, touched_spilled));
        }

        // Offline snapshots retain both sides of each explicit binding. Even when
        // the axis itself is unchanged, a later pin to its current ID is a new edit.
        let restore_explicit = site == 0 && self.from_snapshots;
        // 1) Validate per-cell changes before mutating inherited row/col styles or merges.
        let preview = pass.owners == OwnerCheck::Preview;
        let mut accepted: Vec<(CellRef, bool, bool)> = if preview {
            Vec::new()
        } else {
            Vec::with_capacity(self.all_mask.len().saturating_sub(self.excluded.len()))
        };
        let mut accepted_cell_slabs: Vec<(u32, u32, [u64; 4])> = Vec::new();
        let mut accepted_cell_count = 0usize;
        let mut newly_excluded: Vec<CellRef> = Vec::new();
        let track_any_dynamic = self.from_snapshots
            || !expected_dynamic.is_empty()
            || !target_dynamic.is_empty();
        let has_any_spill = !sheet.spilled.is_empty()
            || !expected_spilled.is_empty()
            || !target_spilled.is_empty();
        let has_blank_styles = !self.blank_style_mask.is_empty();
        let mut touched_spilled = false;
        let has_styles_in_batch = !self.style_mask.is_empty();
        let has_excl = !self.excluded.is_empty();
        let has_rich_conflicts = !rich_conflicts.is_empty();
        let has_inherited = !self.inherited_before.is_empty();
        let rich_by_coord: std::collections::HashMap<(u32, u32), usize> = if self.cell_rich.is_empty() {
            std::collections::HashMap::new()
        } else {
            self.cell_rich
                .iter()
                .enumerate()
                .map(|(idx, rd)| ((rd.row, rd.col), idx))
                .collect()
        };
        for (&(pi, col), &all_bits) in self.all_mask.page_masks() {
            let excl_bits = if has_excl {
                self.excluded
                    .page_masks()
                    .get(&(pi, col))
                    .copied()
                    .unwrap_or([0; 4])
            } else {
                [0; 4]
            };
            let active = [
                all_bits[0] & !excl_bits[0],
                all_bits[1] & !excl_bits[1],
                all_bits[2] & !excl_bits[2],
                all_bits[3] & !excl_bits[3],
            ];
            if active == [0; 4] {
                continue;
            }
            let cell_bits = if !has_styles_in_batch {
                all_bits
            } else {
                self.cell_mask
                    .page_masks()
                    .get(&(pi, col))
                    .copied()
                    .unwrap_or([0; 4])
            };
            let style_bits = if !has_styles_in_batch {
                [0; 4]
            } else {
                self.style_mask
                    .page_masks()
                    .get(&(pi, col))
                    .copied()
                    .unwrap_or([0; 4])
            };
            let sheet_slab = sheet.cells().page(pi).and_then(|p| p.cols.get(col));
            let exp_slab = exp_cells.page(pi).and_then(|p| p.cols.get(col));
            let base = pi * crate::store::PAGE_ROWS;
            let mut acc_cell_bits = [0u64; 4];
            for w in 0..4usize {
                let mut bits = active[w];
                while bits != 0 {
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    let bit = 1u64 << tz;
                    let ro = (w as u32) * 64 + tz;
                    let row = base + ro;
                    let k = CellRef::new(row, col);
                    let has_cell = (cell_bits[w] & bit) != 0;
                    let has_style = (style_bits[w] & bit) != 0;
                    let protected = owner_cells.as_ref().is_some_and(|mask| mask.cells.contains(&k));
                    let checked_together = protected || (!self.from_snapshots && arrays_changed);
                    if preview && !checked_together { continue; }
                    let live_is_spill = has_any_spill && sheet.spilled.contains(&k);
                    let exp_is_spill = expected_spilled.contains(&k);
                    let tgt_is_spill = target_spilled.contains(&k);
                    if protected
                        && (live_is_spill != exp_is_spill
                            || sheet.is_declared_dynamic_formula(row, col)
                                != expected_dynamic.contains(&k))
                    {
                        return None;
                    }
                    let raw_cur_view = sheet_slab.and_then(|s| s.get_view(ro));
                    let exp_view = has_cell.then(|| exp_slab.and_then(|s| s.get_view(ro))).flatten();
                    let ok_cell = if !has_cell {
                        if has_style
                            && (exp_is_spill
                                || (has_blank_styles && self.blank_style_mask.contains(&k)))
                        {
                            // Pure style edit on a previously spill/blank cell: recalc is allowed,
                            // while an authored literal/formula written by a peer is a genuine conflict.
                            live_is_spill || raw_cur_view.is_none_or(|v| v.is_blank())
                        } else {
                            true
                        }
                    } else if exp_is_spill {
                        let exp_style = if let Some(&s) = self.spill_styles.get(&k) {
                            s
                        } else {
                            effective_snapshot_style(
                                exp_styles,
                                exp_row_styles,
                                exp_col_styles,
                                row,
                                col,
                            )
                        };
                        let overwrote_spill_redo = redo && !tgt_is_spill;
                        let spill_val_ok = if overwrote_spill_redo {
                            (live_is_spill
                                || (raw_cur_view.is_none_or(|v| v.is_blank())
                                    && sheet_spill_tail_is_orphaned(sheet, row, col)))
                                && raw_cur_view.is_none_or(|v| !v.has_formula())
                                && exp_view.is_none_or(|v| !v.has_formula())
                        } else {
                            live_is_spill
                                && ((!self.from_snapshots && exp_view.is_none_or(|v| v.is_blank()))
                                    || same_input_views(raw_cur_view, exp_view))
                        };
                        spill_val_ok
                            && !sheet.rich.contains_key(&(row, col))
                            && (has_style || sheet.style_of(row, col) == exp_style)
                            && (!track_any_dynamic
                                || !tracks_declaration(&k)
                                || sheet.is_declared_dynamic_formula(row, col)
                                    == expected_dynamic.contains(&k))
                    } else if live_is_spill {
                        let is_cse_tail = redo
                            && arrays_changed
                            && self
                                .arrays
                                .as_ref()
                                .is_some_and(|a| is_cse_array_tail(&a.before, row, col));
                        if !self.from_snapshots && tgt_is_spill && !is_cse_tail {
                            false
                        } else {
                            let exp_is_blank = exp_view.is_none_or(|v| v.is_blank());
                            let exp_style = if let Some(&s) = self.spill_styles.get(&k) {
                                s
                            } else if has_style || !self.from_snapshots {
                                effective_snapshot_style(
                                    exp_styles,
                                    exp_row_styles,
                                    exp_col_styles,
                                    row,
                                    col,
                                )
                            } else {
                                sheet.style_of(row, col)
                            };
                            (exp_is_blank || is_cse_tail)
                                && !sheet.rich.contains_key(&(row, col))
                                && sheet.style_of(row, col) == exp_style
                                && (!track_any_dynamic
                                    || !tracks_declaration(&k)
                                    || !expected_dynamic.contains(&k))
                        }
                    } else {
                        same_input_views(raw_cur_view, exp_view)
                            && (!track_any_dynamic
                                || !tracks_declaration(&k)
                                || sheet.is_declared_dynamic_formula(row, col)
                                    == expected_dynamic.contains(&k))
                    };
                    let ok_style = !has_style || {
                        let expected_st = effective_snapshot_style(
                            exp_styles,
                            exp_row_styles,
                            exp_col_styles,
                            row,
                            col,
                        );
                        let inherited_ok = !has_inherited
                            || !self.inherited_before.contains(&k)
                            || (sheet.explicit_style_of(row, col).is_none() == redo);
                        sheet.style_of(row, col) == expected_st
                            && inherited_ok
                            && (!restore_explicit
                                || sheet.explicit_style_of(row, col) == exp_styles.get(&k).copied())
                    };
                    let cell_rich_ok = rich_by_coord.is_empty()
                        || rich_by_coord.get(&(row, col)).is_none_or(|&ri| {
                            let rd = &self.cell_rich[ri];
                            let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
                            if sheet.rich.get(&(row, col)) != expected_runs.as_ref() {
                                return false;
                            }
                            if !has_cell {
                                let expected_cell = if redo { &rd.before_cell } else { &rd.after_cell };
                                let cur_cell = sheet.authored_input(row, col);
                                if !cur_cell.as_deref().unwrap_or(&blank).same_input(expected_cell) {
                                    return false;
                                }
                            }
                            true
                        });
                    let cur_view_for_guard = if live_is_spill { None } else { raw_cur_view };
                    let guard_ok = if !ok_cell
                        || !ok_style
                        || !cell_rich_ok
                        || (has_rich_conflicts && rich_conflicts.contains(&(self.sheet, (row, col))))
                    {
                        false
                    } else if pass.owners == OwnerCheck::Checked && checked_together {
                        true
                    } else {
                        match cur_view_for_guard {
                            None => guard(self.sheet, row, col, &blank),
                            Some(crate::store::CellView::Cell(c)) => guard(self.sheet, row, col, c),
                            Some(crate::store::CellView::Number(n)) => {
                                let tmp = Cell {
                                    value: crate::model::Value::Number(n),
                                    formula: None,
                                };
                                guard(self.sheet, row, col, &tmp)
                            }
                            Some(crate::store::CellView::Value(v)) => {
                                let tmp = Cell {
                                    value: v.clone(),
                                    formula: None,
                                };
                                guard(self.sheet, row, col, &tmp)
                            }
                            Some(view @ crate::store::CellView::Shared { .. }) => {
                                let tmp = view.to_cell();
                                guard(self.sheet, row, col, &tmp)
                            }
                        }
                    };
                    if !guard_ok {
                        if atomic_paste || protected {
                            return None;
                        }
                        if self.merges.is_some() {
                            applied.merge_conflict = true;
                            return Some((applied, true, Vec::new(), false));
                        }
                        newly_excluded.push(k);
                        continue;
                    }
                    if preview { continue; }
                    if has_cell {
                        acc_cell_bits[w] |= bit;
                        accepted_cell_count += 1;
                        if live_is_spill || exp_is_spill || target_spilled.contains(&k) {
                            touched_spilled = true;
                        }
                    }
                    accepted.push((k, has_cell, has_style));
                }
            }
            if acc_cell_bits != [0; 4] {
                accepted_cell_slabs.push((pi, col, acc_cell_bits));
            }
        }

        // A range paste with metadata must replay its cell and axis edits together.
        if self.merges.is_some() || atomic_paste {
            let axis_ok = self.row_style_deltas.iter().all(|&(r, b_id, a_id)| {
                let exp = if redo { b_id } else { a_id };
                sheet.row_styles.get(&r).copied().unwrap_or(0) == exp
            }) && self.col_style_deltas.iter().all(|&(c, b_id, a_id)| {
                let exp = if redo { b_id } else { a_id };
                sheet.col_styles.get(&c).copied().unwrap_or(0) == exp
            });
            if !axis_ok {
                if atomic_paste { return None; }
                applied.merge_conflict = true;
                return Some((applied, true, Vec::new(), false));
            }
        }
        if preview {
            return Some((applied, true, Vec::new(), false));
        }
        if let Some(merge_edit) = &self.merges {
            let Some(changes) = merge_edit.apply(sheets, redo) else {
                applied.merge_conflict = true;
                return Some((applied, true, Vec::new(), false));
            };
            applied.merge_changes = changes;
        }

        if !newly_excluded.is_empty() {
            applied.skipped += newly_excluded.len();
            self.excluded.extend(newly_excluded);
            self.permutation = None;
        }

        let Some(sheet) = sheets.get_mut(self.sheet) else {
            return Some((applied, false, Vec::new(), false));
        };

        // 2) Replay inherited row/column styles first so explicit `set_style(r, c, 0)` overrides behave identically.
        let mut axis_replayed = false;
        self.row_style_deltas.retain(|&(r, b_id, a_id)| {
            let (exp, tgt) = if redo { (b_id, a_id) } else { (a_id, b_id) };
            if sheet.row_styles.get(&r).copied().unwrap_or(0) != exp {
                applied.skipped += 1;
                return false;
            }
            sheet.set_row_style(r, tgt);
            axis_replayed = true;
            for (k, _) in sheet.iter_rect((r, 0, r, u32::MAX)) {
                applied.touched.push((self.sheet, k.row, k.col));
                applied.style_changes.push((self.sheet, k.row, k.col));
            }
            true
        });
        self.col_style_deltas.retain(|&(c, b_id, a_id)| {
            let (exp, tgt) = if redo { (b_id, a_id) } else { (a_id, b_id) };
            if sheet.col_styles.get(&c).copied().unwrap_or(0) != exp {
                applied.skipped += 1;
                return false;
            }
            sheet.set_col_style(c, tgt);
            axis_replayed = true;
            let mut col_cells = Vec::new();
            sheet.cells().for_each_col_occupied_row(0, u32::MAX, c, |r| {
                col_cells.push(r);
                true
            });
            for r in col_cells {
                applied.touched.push((self.sheet, r, c));
                applied.style_changes.push((self.sheet, r, c));
            }
            true
        });

        // 3) Replay accepted cell & explicit style changes — use O(1) CoW snapshot swap when untouched!
        let can_fast_cells = !self.cell_mask.is_empty()
            && self.from_snapshots
            && self.excluded.is_empty()
            && applied.skipped == 0
            && sheet.cells().version == exp_cells.version
            && sheet.spilled == *expected_spilled
            && (redo
                || target_spilled
                    .iter()
                    .all(|k| !sheet_spill_tail_is_orphaned(sheet, k.row, k.col)));
        let can_fast_styles = !self.style_mask.is_empty()
            && self.from_snapshots
            && self.excluded.is_empty()
            && applied.skipped == 0
            && sheet.styles == *exp_styles;

        let mut bulk_cells_applied = can_fast_cells;
        if can_fast_cells {
            if sheet.spilled != *target_spilled {
                let lost_spill = sheet.spilled.iter().any(|k| !target_spilled.contains(k));
                sheet.spilled = target_spilled.clone();
                if lost_spill {
                    sheet.spill_tail_overwritten = true;
                }
            }
            let had_formulas = sheet.has_formulas() || tgt_cells.has_formulas();
            *sheet.cells_mut() = tgt_cells.clone();
            if had_formulas {
                sheet.bump_formula_revision();
            }
            let had_cleared = !sheet.cleared.is_empty();
            for (&(pi, col), &change_mask) in self.cell_mask.page_masks() {
                let tgt_mask = tgt_cells
                    .page(pi)
                    .and_then(|p| p.cols.get(col))
                    .map_or([0; 4], |s| s.row_mask());
                let vac = [
                    change_mask[0] & !tgt_mask[0],
                    change_mask[1] & !tgt_mask[1],
                    change_mask[2] & !tgt_mask[2],
                    change_mask[3] & !tgt_mask[3],
                ];
                if vac != [0; 4] {
                    sheet.cleared.or_page_mask(pi, col, vac);
                }
                if had_cleared {
                    let occ = [
                        change_mask[0] & tgt_mask[0],
                        change_mask[1] & tgt_mask[1],
                        change_mask[2] & tgt_mask[2],
                        change_mask[3] & tgt_mask[3],
                    ];
                    if occ != [0; 4] {
                        sheet.cleared.clear_page_mask(pi, col, occ);
                    }
                }
            }
            if !sheet.loading {
                sheet.edited = true;
            }
        } else if !accepted_cell_slabs.is_empty()
            && accepted_cell_count > 64
            && sheet.spilled.is_empty()
            && expected_spilled.is_empty()
            && target_spilled.is_empty()
            && sheet.rich.is_empty()
            && self.cell_rich.is_empty()
            && sheet.declared_dynamic_formulas.is_empty()
            && expected_dynamic.is_empty()
            && target_dynamic.is_empty()
        {
            let mut p_lo = u32::MAX;
            let mut p_hi = 0u32;
            for &(pi, _, _) in &accepted_cell_slabs {
                p_lo = p_lo.min(pi);
                p_hi = p_hi.max(pi);
            }
            if p_lo <= p_hi && p_hi.saturating_sub(p_lo) <= 8_192 {
                let mut by_col: std::collections::BTreeMap<u32, Vec<(u32, [u64; 4])>> =
                    std::collections::BTreeMap::new();
                let mut has_biff = false;
                for &(pi, col, acc_bits) in &accepted_cell_slabs {
                    if let Some(ts) = tgt_cells.page(pi).and_then(|p| p.cols.get(col))
                        && slab_has_biff_text(ts)
                    {
                        has_biff = true;
                        break;
                    }
                    by_col.entry(col).or_default().push((pi, acc_bits));
                }
                if !has_biff {
                    let n_pages = (p_hi - p_lo + 1) as usize;
                    let mut gathered_cols: Vec<crate::store::GatheredColumn> =
                        Vec::with_capacity(by_col.len());
                    for (col, page_ops) in by_col {
                        let mut slabs: Vec<Option<crate::store::GatheredSlab>> =
                            Vec::with_capacity(n_pages);
                        let mut has_formula = false;
                        let mut has_qual_formula = false;
                        for pi in p_lo..=p_hi {
                            let existing =
                                sheet.cells().page(pi).and_then(|p| p.cols.get(col)).cloned();
                            if let Some(ref s) = existing
                                && let crate::store::ColSlab::Mixed(m) = s.as_ref()
                                && m.has_formulas()
                            {
                                has_formula = true;
                                has_qual_formula = true;
                            }
                            slabs.push(existing.map(|s| {
                                let row_mask = s.row_mask();
                                crate::store::GatheredSlab { cells: s, row_mask }
                            }));
                        }
                        let mut len_delta = 0isize;
                        let mut vacated_masks: Vec<(u32, [u64; 4])> = Vec::new();
                        let mut occupied_masks: Vec<(u32, [u64; 4])> = Vec::new();
                        for (pi, acc_bits) in page_ops {
                            let idx = (pi - p_lo) as usize;
                            let old_slab = slabs[idx].as_ref().map(|g| &g.cells);
                            let old_mask = slabs[idx].as_ref().map_or([0; 4], |g| g.row_mask);
                            let old_cnt = old_slab.map_or(0, |s| s.occupied_count());
                            let tgt_slab = tgt_cells.page(pi).and_then(|p| p.cols.get(col));
                            let tgt_mask = tgt_slab.map_or([0; 4], |s| s.row_mask());

                            if tgt_slab.is_none()
                                && (old_mask[0] & !acc_bits[0]) == 0
                                && (old_mask[1] & !acc_bits[1]) == 0
                                && (old_mask[2] & !acc_bits[2]) == 0
                                && (old_mask[3] & !acc_bits[3]) == 0
                            {
                                if old_cnt > 0 {
                                    len_delta -= old_cnt as isize;
                                    vacated_masks.push((pi, old_mask));
                                }
                                slabs[idx] = None;
                                continue;
                            }
                            if old_slab.is_none()
                                && let Some(ts) = tgt_slab
                                && (tgt_mask[0] & !acc_bits[0]) == 0
                                && (tgt_mask[1] & !acc_bits[1]) == 0
                                && (tgt_mask[2] & !acc_bits[2]) == 0
                                && (tgt_mask[3] & !acc_bits[3]) == 0
                            {
                                let new_cnt = ts.occupied_count();
                                len_delta += new_cnt as isize;
                                if tgt_mask != [0; 4] {
                                    occupied_masks.push((pi, tgt_mask));
                                }
                                if let crate::store::ColSlab::Mixed(m) = ts.as_ref()
                                    && m.has_formulas()
                                {
                                    has_formula = true;
                                    has_qual_formula = true;
                                }
                                slabs[idx] = Some(crate::store::GatheredSlab {
                                    cells: std::sync::Arc::clone(ts),
                                    row_mask: tgt_mask,
                                });
                                continue;
                            }

                            let mut next_slab = match old_slab {
                                Some(s) => (**s).clone(),
                                None => match tgt_slab.map(std::sync::Arc::as_ref) {
                                    Some(crate::store::ColSlab::Values(_)) => {
                                        crate::store::ColSlab::new_values()
                                    }
                                    Some(crate::store::ColSlab::Mixed(_)) => {
                                        crate::store::ColSlab::new_mixed()
                                    }
                                    _ => crate::store::ColSlab::new_numbers(),
                                },
                            };
                            for w in 0..4usize {
                                let mut bits = acc_bits[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros();
                                    bits &= bits - 1;
                                    let ro = (w as u32) * 64 + tz;
                                    if let Some(view) = tgt_slab.and_then(|ts| ts.get_view(ro)) {
                                        next_slab.set(ro, view.to_cell());
                                    } else {
                                        next_slab.remove(ro);
                                    }
                                }
                            }
                            let new_mask = next_slab.row_mask();
                            let new_cnt = next_slab.occupied_count();
                            len_delta += new_cnt as isize - old_cnt as isize;
                            let vac = [
                                old_mask[0] & !new_mask[0],
                                old_mask[1] & !new_mask[1],
                                old_mask[2] & !new_mask[2],
                                old_mask[3] & !new_mask[3],
                            ];
                            if vac != [0; 4] {
                                vacated_masks.push((pi, vac));
                            }
                            let occ = [
                                new_mask[0] & acc_bits[0],
                                new_mask[1] & acc_bits[1],
                                new_mask[2] & acc_bits[2],
                                new_mask[3] & acc_bits[3],
                            ];
                            if occ != [0; 4] {
                                occupied_masks.push((pi, occ));
                            }
                            if next_slab.is_empty() {
                                slabs[idx] = None;
                            } else {
                                if let crate::store::ColSlab::Mixed(m) = &next_slab
                                    && m.has_formulas()
                                {
                                    has_formula = true;
                                    has_qual_formula = true;
                                }
                                slabs[idx] = Some(crate::store::GatheredSlab {
                                    cells: std::sync::Arc::new(next_slab),
                                    row_mask: new_mask,
                                });
                            }
                        }
                        gathered_cols.push(crate::store::GatheredColumn {
                            col,
                            slabs,
                            len_delta,
                            has_formula,
                            has_qual_formula,
                            vacated_masks,
                            occupied_masks,
                        });
                    }
                    let mut cleared = std::mem::take(&mut sheet.cleared);
                    sheet.cells_mut().install_gathered_columns(
                        p_lo,
                        p_hi,
                        gathered_cols,
                        &mut cleared,
                    );
                    sheet.cleared = cleared;
                    if !sheet.loading {
                        sheet.edited = true;
                    }
                    bulk_cells_applied = true;
                }
            }
        }
        if can_fast_styles {
            sheet.styles = tgt_styles.clone();
            sheet.style_edits.union_from(&self.style_mask);
            sheet.bump_display_style_revision();
            if !sheet.loading {
                sheet.edited = true;
                sheet.styles_dirty = true;
            }
        }

        if bulk_cells_applied && !has_styles_in_batch && !track_any_dynamic {
            applied.touched.reserve(accepted.len());
            for (k, _, _) in accepted {
                applied.touched.push((self.sheet, k.row, k.col));
            }
        } else {
            applied.touched.reserve(accepted.len());
            for (k, has_cell, has_style) in accepted {
                let moved_tail = self.from_snapshots && !self.shape_changes.is_empty()
                    && expected_spilled.contains(&k) && target_spilled.contains(&k);
                if has_cell && !bulk_cells_applied && !moved_tail {
                    let exp_sp = expected_spilled.contains(&k);
                    let tgt_sp = target_spilled.contains(&k);
                    let restore_spilled = if exp_sp != tgt_sp {
                        Some(tgt_sp)
                    } else if redo
                        && sheet.spilled.contains(&k)
                        && (!self.from_snapshots
                            || (arrays_changed
                                && self
                                    .arrays
                                    .as_ref()
                                    .is_some_and(|a| is_cse_array_tail(&a.before, k.row, k.col))))
                    {
                        Some(false)
                    } else {
                        None
                    };
                    if !redo
                        && restore_spilled == Some(true)
                        && !owner_cells.as_ref().is_some_and(|mask| mask.cells.contains(&k))
                        && sheet_spill_tail_is_orphaned(sheet, k.row, k.col)
                        && !(self.from_snapshots && self.shape_changes.iter().any(|change| change.covers(k, redo)))
                    {
                        sheet.restore_cell_from_history(
                            k.row,
                            k.col,
                            Some(Cell::default()),
                            Some(false),
                        );
                    } else {
                        let cell = if !self.from_snapshots
                            && restore_spilled == Some(true)
                            && same_input_views(
                                exp_cells.get_view(k.row, k.col),
                                tgt_cells.get_view(k.row, k.col),
                            )
                        {
                            None
                        } else {
                            Some(
                                tgt_cells
                                    .get(k.row, k.col)
                                    .map(|c| c.into_owned())
                                    .unwrap_or_default(),
                            )
                        };
                        sheet.restore_cell_from_history(k.row, k.col, cell, restore_spilled);
                    }
                }
                if has_cell && track_any_dynamic && tracks_declaration(&k) {
                    sheet.set_dynamic_formula_declaration(k.row, k.col, target_dynamic.contains(&k));
                }
                if has_style {
                    if !can_fast_styles && restore_explicit {
                        sheet.set_explicit_style(k.row, k.col, tgt_styles.get(&k).copied());
                    } else if !can_fast_styles {
                        if !redo && has_inherited && self.inherited_before.contains(&k) {
                            sheet.set_explicit_style(k.row, k.col, None);
                        } else {
                            let tgt_st = effective_snapshot_style(
                                tgt_styles,
                                tgt_row_styles,
                                tgt_col_styles,
                                k.row,
                                k.col,
                            );
                            sheet.set_style(k.row, k.col, tgt_st);
                        }
                    }
                    applied.style_changes.push((self.sheet, k.row, k.col));
                }
                applied.touched.push((self.sheet, k.row, k.col));
            }
        }
        for change in &self.shape_changes {
            change.apply(sheet, redo);
        }
        applied.total_touched = applied.touched.len();

        if axis_replayed {
            applied.touched.sort_unstable();
            applied.touched.dedup();
            applied.total_touched = applied.touched.len();
            applied.style_changes.sort_unstable();
            applied.style_changes.dedup();
        }
        if let Some((before_cf, after_cf)) = &self.cf {
            sheet.cf = if redo { after_cf.clone() } else { before_cf.clone() };
            sheet.cf_dirty = true;
            sheet.bump_display_style_revision();
        }
        if let Some(dv) = &self.dv {
            dv.apply(sheet, redo);
        }
        if let Some(tables) = &self.tables {
            let (expected, target) = if redo {
                (&tables.0, &tables.1)
            } else {
                (&tables.1, &tables.0)
            };
            if sheet.tables == *expected {
                sheet.tables = target.clone();
                sheet.tables_dirty = true;
                sheet.bump_display_style_revision();
                if !sheet.loading {
                    sheet.edited = true;
                }
            }
        }
        // An array change makes every masked cell/style and axis check atomic.
        // Later, an independent annotation or standalone run outside that mask
        // may be skipped. It cannot undo the cells we have already restored.
        let array_cells_replayed = applied.skipped == 0;
        if !self.cell_rich.is_empty() {
            let mut excluded_rich = std::collections::HashSet::new();
            let mut rich_changed = false;
            let mut standalone_touched = 0usize;
            for (ri, rd) in self.cell_rich.iter().enumerate() {
                let (r, c) = (rd.row, rd.col);
                let k = CellRef::new(r, c);
                if self.excluded.contains(&k) {
                    excluded_rich.insert(ri);
                    continue;
                }
                if !self.all_mask.contains(&k) {
                    let cur_cell = sheet.authored_input(r, c);
                    let cur_cell = cur_cell.as_deref().unwrap_or(&blank);
                    let expected_cell = if redo { &rd.before_cell } else { &rd.after_cell };
                    let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
                    if !cur_cell.same_input(expected_cell)
                        || sheet.rich.get(&(r, c)) != expected_runs.as_ref()
                        || !guard(self.sheet, r, c, cur_cell)
                    {
                        excluded_rich.insert(ri);
                        applied.skipped += 1;
                        continue;
                    }
                    applied.touched.push((self.sheet, r, c));
                    standalone_touched += 1;
                }
                let target_runs = if redo { &rd.after_runs } else { &rd.before_runs };
                let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
                match target_runs {
                    Some(runs) if !runs.is_empty() => {
                        if sheet.rich.get(&(r, c)) != Some(runs) {
                            sheet.rich.insert((r, c), runs.clone());
                            rich_changed = true;
                        }
                    }
                    _ => {
                        if sheet.rich.remove(&(r, c)).is_some() || expected_runs.is_some() {
                            rich_changed = true;
                        }
                    }
                }
            }
            if rich_changed {
                sheet.rich_dirty = true;
                sheet.bump_display_style_revision();
            }
            applied.total_touched += standalone_touched;
            if !excluded_rich.is_empty() {
                let mut i = 0usize;
                self.cell_rich.retain(|_| {
                    let keep_item = !excluded_rich.contains(&i);
                    i += 1;
                    keep_item
                });
            }
        }
        let mut meta_sync = if let Some(ref mut note_edit) = self.notes {
            // Coordinates already rejected by the cell/style CAS cannot have
            // their text runs reapplied independently or again on redo.
            note_edit.rich.retain(|(si, pos, ..)| *si != self.sheet
                || !self.excluded.contains(&CellRef::new(pos.0, pos.1)));
            note_edit.vm.retain(|(si, pos, ..)| *si != self.sheet
                || !self.excluded.contains(&CellRef::new(pos.0, pos.1)));
            let replay_other = applied.skipped == 0 || !applied.touched.is_empty() || self.all_mask.is_empty();
            note_edit.apply_rich_history(sheets, redo, &mut applied.skipped, Some(&rich_conflicts));
            if replay_other {
                note_edit.apply_other_history(sheets, redo, &mut applied.skipped)
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        if let Some(widths) = &mut self.paste_widths {
            meta_sync.extend(widths.apply_with_guard(sheets, redo, guard).0);
        }
        if let Some(arr) = &self.arrays
            && arrays_changed
            && array_cells_replayed
        {
            let before_arr = sheets.get(arr.sheet).map(|s| s.arrays.clone());
            arr.apply(sheets, redo, &mut applied.touched);
            applied.total_touched = applied.total_touched.max(applied.touched.len());
            touched_spilled = true;
            if let Some(b) = before_arr
                && let Some(after) = sheets.get(arr.sheet).map(|s| s.arrays.clone())
            {
                let cb = crate::peer_meta::canonical_legacy_arrays(&b);
                let ca = crate::peer_meta::canonical_legacy_arrays(&after);
                if cb != ca {
                    meta_sync.push((
                        arr.sheet,
                        crate::sync::SheetMetaKind::LegacyArrays {
                            before: cb,
                            after: ca,
                        },
                    ));
                }
            }
        }
        self.restore_moved_tails(&mut sheets[self.sheet], redo);
        applied.style_only = accepted_cell_count == 0
            && !touched_spilled
            && self.cell_mask.is_empty()
            && self.merges.is_none()
            && !arrays_changed
            && self.refresh_sizes.is_none()
            && self.notes.is_none()
            && self.cell_rich.is_empty()
            && self.dv.is_none()
            && self.paste_widths.is_none();
        applied.refresh_sizes = self
            .refresh_sizes
            .clone()
            .map(|(b, a)| if redo { a } else { b });
        stamp.payload_bytes = stamp
            .payload_bytes
            .saturating_add(self.excluded.payload_bytes().saturating_sub(prev_excl_bytes));
        let keep = self.excluded.len() < self.all_mask.len()
            || !self.row_style_deltas.is_empty()
            || !self.col_style_deltas.is_empty()
            || self.merges.is_some()
            || arrays_changed
            || self.cf.is_some()
            || self.dv.is_some()
            || self.paste_widths.is_some()
            || self.notes.as_ref().is_some_and(|notes| !notes.is_empty())
            || !self.cell_rich.is_empty()
            || self.refresh_sizes.is_some();
        Some((applied, keep, meta_sync, touched_spilled))
    }

    fn iter_sheets(&self) -> impl Iterator<Item = &CowBatchAction> {
        std::iter::once(self).chain(&self.extra_sheets)
    }

    /// Atomic pre-check for DISPIMG-owning CoW batches (matching `Entry::image_replay_matches`
    /// on `TxDelta::CellBatch`).
    fn matches_image_replay(
        &self,
        wb: &Workbook,
        redo: bool,
        guard: &mut impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> bool {
        let blank = Cell::default();
        for batch in self.iter_sheets() {
            let Some(sh) = wb.sheets.get(batch.sheet) else {
                return false;
            };
            if !batch.from_snapshots && batch.snapshot_identity != 0 && sh.identity != batch.snapshot_identity {
                return false;
            }
            let (exp_cells, exp_styles, exp_row_styles, exp_col_styles, expected_dynamic, expected_spilled, target_spilled) =
                if redo {
                    (
                        &batch.before_cells,
                        &batch.before_styles,
                        &batch.before_row_styles,
                        &batch.before_col_styles,
                        &batch.before_dynamic,
                        &batch.before_spilled,
                        &batch.after_spilled,
                    )
                } else {
                    (
                        &batch.after_cells,
                        &batch.after_styles,
                        &batch.after_row_styles,
                        &batch.after_col_styles,
                        &batch.after_dynamic,
                        &batch.after_spilled,
                        &batch.before_spilled,
                    )
                };
            let track_any_dynamic = batch.from_snapshots
                || !expected_dynamic.is_empty()
                || !batch.before_dynamic.is_empty()
                || !batch.after_dynamic.is_empty();
            let has_inherited = !batch.inherited_before.is_empty();
            for (&(pi, col), &all_bits) in batch.all_mask.page_masks() {
                let excl_bits = batch
                    .excluded
                    .page_masks()
                    .get(&(pi, col))
                    .copied()
                    .unwrap_or([0; 4]);
                let active = [
                    all_bits[0] & !excl_bits[0],
                    all_bits[1] & !excl_bits[1],
                    all_bits[2] & !excl_bits[2],
                    all_bits[3] & !excl_bits[3],
                ];
                if active == [0; 4] {
                    continue;
                }
                let cell_bits = batch.cell_mask.page_masks().get(&(pi, col)).copied().unwrap_or([0; 4]);
                let style_bits = batch.style_mask.page_masks().get(&(pi, col)).copied().unwrap_or([0; 4]);
                let sheet_slab = sh.cells().page(pi).and_then(|p| p.cols.get(col));
                let exp_slab = exp_cells.page(pi).and_then(|p| p.cols.get(col));
                let base = pi * crate::store::PAGE_ROWS;
                for w in 0..4usize {
                    let mut bits = active[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros();
                        bits &= bits - 1;
                        let bit = 1u64 << tz;
                        let ro = (w as u32) * 64 + tz;
                        let row = base + ro;
                        let k = CellRef::new(row, col);
                        let has_cell = (cell_bits[w] & bit) != 0;
                        let has_style = (style_bits[w] & bit) != 0;
                        let spill = !batch.from_snapshots
                            && batch.before_spilled.contains(&k)
                            && !batch.after_spilled.contains(&k);
                        let manual_blank_spill_redo = redo
                            && spill
                            && !sh.spilled.contains(&k)
                            && sheet_slab
                                .and_then(|s| s.get_view(ro))
                                .is_none_or(|v| v.is_blank())
                            && sheet_spill_tail_is_orphaned(sh, row, col);
                        if spill && sh.spilled.contains(&k) != redo && !manual_blank_spill_redo {
                            return false;
                        }
                        if has_style
                            && has_inherited
                            && batch.inherited_before.contains(&k)
                            && sh.explicit_style_of(row, col).is_none() != redo
                        {
                            return false;
                        }
                        let live_is_spill = sh.spilled.contains(&k);
                        let exp_is_spill = expected_spilled.contains(&k);
                        let tgt_is_spill = target_spilled.contains(&k);
                        let raw_cur_view = sheet_slab.and_then(|s| s.get_view(ro));
                        let exp_view = has_cell.then(|| exp_slab.and_then(|s| s.get_view(ro))).flatten();
                        let ok_cell = if !has_cell {
                            true
                        } else if exp_is_spill {
                            let exp_style = batch.spill_styles.get(&k).copied().unwrap_or_else(|| {
                                effective_snapshot_style(exp_styles, exp_row_styles, exp_col_styles, row, col)
                            });
                            let overwrote_spill_redo = redo && !tgt_is_spill;
                            let spill_val_ok = if overwrote_spill_redo {
                                (live_is_spill
                                    || (raw_cur_view.is_none_or(|v| v.is_blank())
                                        && sheet_spill_tail_is_orphaned(sh, row, col)))
                                    && raw_cur_view.is_none_or(|v| !v.has_formula())
                                    && exp_view.is_none_or(|v| !v.has_formula())
                            } else {
                                live_is_spill
                                    && (exp_view.is_none_or(|v| v.is_blank())
                                        || same_input_views(raw_cur_view, exp_view))
                            };
                            spill_val_ok
                                && !sh.rich.contains_key(&(row, col))
                                && (has_style || sh.style_of(row, col) == exp_style)
                        } else if live_is_spill {
                            !( !batch.from_snapshots && tgt_is_spill )
                                && exp_view.is_none_or(|v| v.is_blank())
                                && !sh.rich.contains_key(&(row, col))
                                && sh.style_of(row, col)
                                    == batch.spill_styles.get(&k).copied().unwrap_or_else(|| {
                                        effective_snapshot_style(exp_styles, exp_row_styles, exp_col_styles, row, col)
                                    })
                        } else {
                            same_input_views(raw_cur_view, exp_view)
                        };
                        let ok_dyn = !has_cell
                            || !track_any_dynamic
                            || !(batch.from_snapshots || batch.before_dynamic.contains(&k) || batch.after_dynamic.contains(&k))
                            || sh.is_declared_dynamic_formula(row, col) == expected_dynamic.contains(&k);
                        let ok_style = !has_style
                            || sh.style_of(row, col)
                                == effective_snapshot_style(exp_styles, exp_row_styles, exp_col_styles, row, col);
                        if !ok_cell || !ok_dyn || !ok_style {
                            return false;
                        }
                        let cur_view_for_guard = if live_is_spill { None } else { raw_cur_view };
                        let ok_guard = match cur_view_for_guard {
                            None => guard(batch.sheet, row, col, &blank),
                            Some(v) => {
                                let cow = v.to_cow();
                                guard(batch.sheet, row, col, cow.as_ref())
                            }
                        };
                        if !ok_guard {
                            return false;
                        }
                    }
                }
            }
            for rd in &batch.cell_rich {
                let expected_runs = if redo { &rd.before_runs } else { &rd.after_runs };
                if sh.rich.get(&(rd.row, rd.col)) != expected_runs.as_ref() {
                    return false;
                }
                let k = CellRef::new(rd.row, rd.col);
                if !batch.all_mask.contains(&k) {
                    let expected_cell = if redo { &rd.before_cell } else { &rd.after_cell };
                    let cur = sh.authored_input(rd.row, rd.col);
                    let cur = cur.as_deref().unwrap_or(&blank);
                    if !cur.same_input(expected_cell) || !guard(batch.sheet, rd.row, rd.col, cur) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Replay a CoW batch forward onto a draft workbook for `pending_local_image_redo`
    /// and resolve the unique destination sheet carrying `DISPIMG(` formulas.
    fn replay_onto_draft_for_image_redo(&self, draft: &mut Workbook) -> Result<usize, &'static str> {
        let mut destination: Option<usize> = None;
        for batch in self.iter_sheets() {
            let Some(sh) = draft.sheets.get_mut(batch.sheet) else {
                return Err("图片历史记录不完整");
            };
            let mut has_dispimg = false;
            for (&(pi, col), &all_bits) in batch.all_mask.page_masks() {
                let excl_bits = batch
                    .excluded
                    .page_masks()
                    .get(&(pi, col))
                    .copied()
                    .unwrap_or([0; 4]);
                let active = [
                    all_bits[0] & !excl_bits[0],
                    all_bits[1] & !excl_bits[1],
                    all_bits[2] & !excl_bits[2],
                    all_bits[3] & !excl_bits[3],
                ];
                if active == [0; 4] {
                    continue;
                }
                let cell_bits = batch.cell_mask.page_masks().get(&(pi, col)).copied().unwrap_or([0; 4]);
                let style_bits = batch.style_mask.page_masks().get(&(pi, col)).copied().unwrap_or([0; 4]);
                let base = pi * crate::store::PAGE_ROWS;
                for w in 0..4usize {
                    let mut bits = active[w];
                    while bits != 0 {
                        let tz = bits.trailing_zeros();
                        bits &= bits - 1;
                        let bit = 1u64 << tz;
                        let ro = (w as u32) * 64 + tz;
                        let row = base + ro;
                        let k = CellRef::new(row, col);
                        if (cell_bits[w] & bit) != 0 {
                            let cell = batch
                                .after_cells
                                .get(row, col)
                                .map(|c| c.into_owned())
                                .unwrap_or_default();
                            if cell.formula.as_deref().is_some_and(|f| f.contains("DISPIMG(")) {
                                has_dispimg = true;
                            }
                            let restore_spilled = batch.before_spilled.contains(&k).then_some(false);
                            sh.restore_cell_from_history(row, col, Some(cell), restore_spilled);
                            if batch.before_dynamic.contains(&k) || batch.after_dynamic.contains(&k) {
                                sh.set_dynamic_formula_declaration(row, col, batch.after_dynamic.contains(&k));
                            }
                        }
                        if (style_bits[w] & bit) != 0 {
                            let st = effective_snapshot_style(
                                &batch.after_styles,
                                &batch.after_row_styles,
                                &batch.after_col_styles,
                                row,
                                col,
                            );
                            sh.set_style(row, col, st);
                        }
                    }
                }
            }
            for rd in &batch.cell_rich {
                match &rd.after_runs {
                    Some(runs) if !runs.is_empty() => {
                        sh.rich.insert((rd.row, rd.col), runs.clone());
                    }
                    _ => {
                        sh.rich.remove(&(rd.row, rd.col));
                    }
                }
            }
            if has_dispimg {
                if let Some(prev) = destination
                    && prev != batch.sheet
                {
                    return Err("协作模式无法一次重做多个工作表中的嵌入图片，原修改已保留");
                }
                destination = Some(batch.sheet);
            }
        }
        destination.ok_or("图片历史记录不完整")
    }
}

struct NumericSortAction {
    excluded: std::collections::HashSet<(u32,u32)>,
    sort: crate::data_tools::CompactSort,
    notes: Option<NoteUndoEdit>,
    label: String,
    focus: (usize, u32, u32),
    by_site: u32,
}

#[inline]
fn cell_views_same_input(
    a: Option<crate::store::CellView<'_>>,
    b: Option<crate::store::CellView<'_>>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.same_input(&y),
        (Some(x), None) => !x.has_formula() && x.value().as_ref().is_empty(),
        (None, Some(y)) => !y.has_formula() && y.value().as_ref().is_empty(),
    }
}

#[inline]
fn cell_views_exact_eq(
    a: Option<crate::store::CellView<'_>>,
    b: Option<crate::store::CellView<'_>>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.same_cell(&y),
        (Some(x), None) => !x.has_formula() && x.value().as_ref().is_empty(),
        (None, Some(y)) => !y.has_formula() && y.value().as_ref().is_empty(),
    }
}

#[inline]
fn slab_read_view<'a>(
    slabs: &[Option<&'a crate::store::ColSlab>],
    p_lo: u32,
    row: u32,
) -> Option<crate::store::CellView<'a>> {
    let page_idx = (row / crate::store::PAGE_ROWS - p_lo) as usize;
    slabs[page_idx].and_then(|s| s.get_view(row % crate::store::PAGE_ROWS))
}

#[inline]
fn slab_read_plain_f64(
    slabs: &[Option<&crate::store::ColSlab>],
    p_lo: u32,
    row: u32,
) -> Option<f64> {
    let page_idx = (row / crate::store::PAGE_ROWS - p_lo) as usize;
    slabs[page_idx]?.get_f64_plain(row % crate::store::PAGE_ROWS)
}

struct StyleColCache<'a> {
    has_styles: bool,
    has_row_styles: bool,
    p_lo: u32,
    c1: u32,
    col_fbs: Vec<u16>,
    pages: Vec<Vec<Option<&'a crate::store::StyleColumn>>>,
    row_styles: &'a crate::model::AxisStyles,
}

impl<'a> StyleColCache<'a> {
    fn new(sheet: &'a Sheet, r1: u32, c1: u32, r2: u32, c2: u32) -> Self {
        let p_lo = r1 / crate::store::PAGE_ROWS;
        let p_hi = r2 / crate::store::PAGE_ROWS;
        let has_styles =
            !sheet.styles.is_empty() || !sheet.row_styles.is_empty() || !sheet.col_styles.is_empty();
        let has_row_styles = !sheet.row_styles.is_empty();
        let width = (c2 - c1 + 1) as usize;
        let mut col_fbs = Vec::new();
        let mut pages = Vec::new();
        if has_styles {
            col_fbs.reserve(width);
            pages.reserve(width);
            let n_pages = (p_hi - p_lo + 1) as usize;
            for c in c1..=c2 {
                col_fbs.push(sheet.col_styles.get(&c).copied().unwrap_or(0));
                let mut col_pages = Vec::with_capacity(n_pages);
                for pi in p_lo..=p_hi {
                    col_pages.push(sheet.styles.page_col(pi, c).map(std::sync::Arc::as_ref));
                }
                pages.push(col_pages);
            }
        }
        Self {
            has_styles,
            has_row_styles,
            p_lo,
            c1,
            col_fbs,
            pages,
            row_styles: &sheet.row_styles,
        }
    }

    #[inline]
    fn style_of(&self, row: u32, col: u32) -> u16 {
        if !self.has_styles {
            return 0;
        }
        let col_off = (col - self.c1) as usize;
        let page_idx = (row / crate::store::PAGE_ROWS - self.p_lo) as usize;
        let r_off = row % crate::store::PAGE_ROWS;
        if let Some(sc) = self.pages[col_off][page_idx]
            && let Some(&sid) = sc.get(r_off)
        {
            return sid;
        }
        if self.has_row_styles
            && let Some(&sid) = self.row_styles.get(&row)
        {
            return sid;
        }
        self.col_fbs[col_off]
    }
}

/// Restore styles on moved rows of `region` directly from `source` via page-level `StyleColumn`
/// installation, matching `CellDelta::replay` (`set_style` + `style_edits` + dirty flags).
fn restore_vertical_styles_from_source(
    source: &Sheet,
    sheet: &mut Sheet,
    region: (u32, u32, u32, u32),
    order: &[u32],
) {
    let has_styles = !source.styles.is_empty()
        || !source.row_styles.is_empty()
        || !source.col_styles.is_empty()
        || !sheet.styles.is_empty();
    if !has_styles {
        return;
    }
    let (r1, c1, r2, c2) = region;
    let p_lo = r1 / crate::store::PAGE_ROWS;
    let p_hi = r2 / crate::store::PAGE_ROWS;
    let n_pages = (p_hi - p_lo + 1) as usize;
    let has_row_styles = !sheet.row_styles.is_empty();
    let src_cache = StyleColCache::new(source, r1, c1, r2, c2);
    let mut any_style_changed = false;

    for col in c1..=c2 {
        let has_col_style = sheet.col_styles.contains_key(&col);
        let mut slabs = Vec::with_capacity(n_pages);
        let mut edits = Vec::new();
        let mut col_changed = false;
        for page_idx in 0..n_pages {
            let pi = p_lo + page_idx as u32;
            let base = pi * crate::store::PAGE_ROWS;
            let lo = r1.saturating_sub(base) as usize;
            let hi = (r2 - base).min(crate::store::PAGE_ROWS - 1) as usize;
            let mut dense = [None::<u16>; crate::store::PAGE_ROWS as usize];
            let old_sc = sheet.styles.page_col(pi, col);
            if let Some(osc) = old_sc {
                for r in 0..lo {
                    dense[r] = osc.get(r as u32).copied();
                }
                for r in (hi + 1)..crate::store::PAGE_ROWS as usize {
                    dense[r] = osc.get(r as u32).copied();
                }
            }
            let mut edit_mask = [0u64; 4];
            for r_off in lo..=hi {
                let dst_r = base + r_off as u32;
                let src_r = order[(dst_r - r1) as usize];
                if dst_r == src_r {
                    dense[r_off] = old_sc.and_then(|osc| osc.get(r_off as u32).copied());
                    continue;
                }
                let before_st = src_cache.style_of(dst_r, col);
                let after_st = src_cache.style_of(src_r, col);
                if before_st != after_st {
                    col_changed = true;
                    edit_mask[r_off / 64] |= 1u64 << (r_off % 64);
                    let explicit = (before_st != 0
                        || has_col_style
                        || (has_row_styles && sheet.row_styles.contains_key(&dst_r)))
                    .then_some(before_st);
                    dense[r_off] = explicit;
                } else {
                    dense[r_off] = old_sc.and_then(|osc| osc.get(r_off as u32).copied());
                }
            }
            slabs.push(crate::store::StyleColumn::from_dense(&dense));
            if edit_mask != [0; 4] {
                edits.push((pi, edit_mask));
            }
        }
        if col_changed {
            any_style_changed = true;
            sheet.styles.install_col_pages(col, p_lo, slabs);
            for (pi, mask) in edits {
                sheet.style_edits.or_page_mask(pi, col, mask);
            }
        }
    }
    if any_style_changed {
        sheet.bump_display_style_revision();
        if !sheet.loading {
            sheet.styles_dirty = true;
        }
    }
}

impl NumericSortAction {
    /// Columnar gather fast path for conflict-free offline sort undo/redo.
    /// Verifies CAS + `guard` invariants across `region` directly on column slabs before mutating
    /// anything; returns `None` on any conflict, spill, merge, or guard rejection so the caller
    /// falls back cleanly to per-cell delta replay.
    fn try_apply_columnar(
        &self,
        sheet: &mut Sheet,
        redo: bool,
        guard: &mut impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<(usize, Vec<(usize, u32, u32)>, Vec<(usize, u32, u32)>)> {
        const TOUCHED_CAP: usize = 2_001;
        if self.sort.moved_lines() == 0 {
            return Some((0, Vec::new(), Vec::new()));
        }
        let (region, horizontal, abs_order) = self.sort.permutation();
        let (r1, c1, r2, c2) = region;
        if r1 > r2 || c1 > c2 || abs_order.is_empty() {
            return Some((0, Vec::new(), Vec::new()));
        }
        if !sheet.spilled.is_empty()
            && sheet
                .spilled
                .iter()
                .any(|k| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
        {
            return None;
        }
        if !sheet.merges.is_empty()
            && sheet
                .merges
                .iter()
                .any(|&(mr1, mc1, mr2, mc2)| mr1 <= r2 && mr2 >= r1 && mc1 <= c2 && mc2 >= c1)
        {
            return None;
        }

        let p_lo = r1 / crate::store::PAGE_ROWS;
        let p_hi = r2 / crate::store::PAGE_ROWS;
        let width = (c2 - c1 + 1) as usize;
        let sheet_idx = self.sort.sheet();

        match &self.sort {
            crate::data_tools::CompactSort::Numeric(num_sort) => {
                if !sheet.declared_dynamic_formulas.is_empty()
                    && sheet
                        .declared_dynamic_formulas
                        .iter()
                        .any(|k| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
                {
                    return None;
                }
                let rows = (r2 - r1 + 1) as usize;
                let tau: Vec<u32> = if redo {
                    abs_order.clone()
                } else {
                    let mut inv = vec![0u32; rows];
                    for (dst, &src) in abs_order.iter().enumerate() {
                        inv[(src - r1) as usize] = r1 + dst as u32;
                    }
                    inv
                };

                let mut total_changed = 0usize;
                let mut sample_touched = Vec::new();
                let mut sample_style_changes = Vec::new();
                {
                    let col_slabs: Vec<Vec<Option<&crate::store::ColSlab>>> = (c1..=c2)
                        .map(|col| sheet.cells().col_page_slices(col, p_lo, p_hi))
                        .collect();
                    let style_cache = StyleColCache::new(sheet, r1, c1, r2, c2);

                    let check_unemitted = |r: u32, c: u32| -> bool {
                        let r_idx = (r - r1) as usize;
                        if abs_order[r_idx] == r {
                            return true;
                        }
                        let col_off = (c - c1) as usize;
                        let Some(cur_n) = slab_read_plain_f64(&col_slabs[col_off], p_lo, r) else {
                            return false;
                        };
                        let src_r = tau[r_idx];
                        let Some(src_n) = slab_read_plain_f64(&col_slabs[col_off], p_lo, src_r) else {
                            return false;
                        };
                        cur_n.to_bits() == src_n.to_bits()
                            && style_cache.style_of(r, c) == style_cache.style_of(src_r, c)
                    };

                    let mut cur_r = r1;
                    let mut cur_c = c1;
                    let advance_before = |cur_r: &mut u32, cur_c: &mut u32, tgt_r: u32, tgt_c: u32| -> bool {
                        while *cur_r < tgt_r || (*cur_r == tgt_r && *cur_c < tgt_c) {
                            let r_idx = (*cur_r - r1) as usize;
                            if abs_order[r_idx] == *cur_r {
                                *cur_r += 1;
                                *cur_c = c1;
                                continue;
                            }
                            let end_c = if *cur_r == tgt_r { tgt_c } else { c2 + 1 };
                            for c in *cur_c..end_c {
                                if !check_unemitted(*cur_r, c) {
                                    return false;
                                }
                            }
                            if *cur_r == tgt_r {
                                *cur_c = tgt_c;
                            } else {
                                *cur_r += 1;
                                *cur_c = c1;
                            }
                        }
                        true
                    };

                    for d in num_sort.deltas() {
                        if !advance_before(&mut cur_r, &mut cur_c, d.row, d.col) {
                            return None;
                        }
                        if cur_c == c2 {
                            cur_r += 1;
                            cur_c = c1;
                        } else {
                            cur_c += 1;
                        }
                        let col_off = (d.col - c1) as usize;
                        let exp_v = if redo { &d.before.value } else { &d.after.value };
                        let tgt_v = if redo { &d.after.value } else { &d.before.value };
                        let cur_n = slab_read_plain_f64(&col_slabs[col_off], p_lo, d.row)?;
                        if !crate::model::Value::Number(cur_n).same_stored_value(exp_v) {
                            return None;
                        }
                        let src_r = tau[(d.row - r1) as usize];
                        let src_n = slab_read_plain_f64(&col_slabs[col_off], p_lo, src_r)?;
                        if !crate::model::Value::Number(src_n).same_stored_value(tgt_v) {
                            return None;
                        }
                        let cur_st = style_cache.style_of(d.row, d.col);
                        let src_st = style_cache.style_of(src_r, d.col);
                        if d.before_style != d.after_style {
                            let exp_st = if redo { d.before_style } else { d.after_style };
                            let tgt_st = if redo { d.after_style } else { d.before_style };
                            if cur_st != exp_st || src_st != tgt_st {
                                return None;
                            }
                        } else if cur_st != src_st {
                            return None;
                        }
                        let cur_cell = Cell {
                            value: crate::model::Value::Number(cur_n),
                            formula: None,
                        };
                        if !guard(d.sheet, d.row, d.col, &cur_cell) {
                            return None;
                        }
                        total_changed += 1;
                        if sample_touched.len() < TOUCHED_CAP {
                            sample_touched.push((d.sheet, d.row, d.col));
                        }
                        if d.before_style != d.after_style && sample_style_changes.len() < TOUCHED_CAP {
                            sample_style_changes.push((d.sheet, d.row, d.col));
                        }
                    }
                    if !advance_before(&mut cur_r, &mut cur_c, r2 + 1, c1) {
                        return None;
                    }
                }

                if total_changed == 0 {
                    return Some((0, Vec::new(), Vec::new()));
                }
                let saved_notes = std::mem::take(&mut sheet.notes);
                let saved_threads = std::mem::take(&mut sheet.threads);
                let saved_links = std::mem::take(&mut sheet.hyperlinks);
                let saved_rich = std::mem::take(&mut sheet.rich);
                crate::data_tools::apply_line_permutation(sheet, region, tau, false);
                sheet.notes = saved_notes;
                sheet.threads = saved_threads;
                sheet.hyperlinks = saved_links;
                sheet.rich = saved_rich;
                Some((total_changed, sample_touched, sample_style_changes))
            }
            crate::data_tools::CompactSort::Mixed {
                source,
                order,
                ..
            } => {
                let any_formulas = source.cells().has_formulas() || sheet.cells().has_formulas();
                if horizontal && any_formulas && !redo {
                    return None;
                }
                let has_dynamic = !source.dynamic_formula_declarations().is_empty()
                    || !sheet.dynamic_formula_declarations().is_empty();
                let mut total_changed = 0usize;
                let mut sample_touched = Vec::new();
                let mut sample_style_changes = Vec::new();
                {
                    let cur_slabs: Vec<Vec<Option<&crate::store::ColSlab>>> = (c1..=c2)
                        .map(|col| sheet.cells().col_page_slices(col, p_lo, p_hi))
                        .collect();
                    let src_slabs: Vec<Vec<Option<&crate::store::ColSlab>>> = (c1..=c2)
                        .map(|col| source.cells().col_page_slices(col, p_lo, p_hi))
                        .collect();
                    let cur_styles = StyleColCache::new(sheet, r1, c1, r2, c2);
                    let src_styles = StyleColCache::new(source, r1, c1, r2, c2);
                    let mut fill_cache = any_formulas.then(crate::refs::FillFormulas::default);
                    let blank = Cell::default();
                    let first = if horizontal { c1 } else { r1 };
                    let (start, end) = if horizontal { (r1, r2) } else { (c1, c2) };

                    for (dst_off, &src_line) in order.iter().enumerate() {
                        let dst_line = first + dst_off as u32;
                        let moved = dst_line != src_line;
                        for offset in start..=end {
                            let (row, col) = if horizontal { (offset, dst_line) } else { (dst_line, offset) };
                            let (sr, sc) = if horizontal { (offset, src_line) } else { (src_line, offset) };
                            let col_off = (col - c1) as usize;
                            let cur_v = slab_read_view(&cur_slabs[col_off], p_lo, row);
                            let before_v = slab_read_view(&src_slabs[col_off], p_lo, row);
                            let cur_st = cur_styles.style_of(row, col);
                            let before_st = src_styles.style_of(row, col);
                            let cur_dyn = has_dynamic && sheet.is_declared_dynamic_formula(row, col);
                            let before_dyn = has_dynamic && source.is_declared_dynamic_formula(row, col);

                            if !moved {
                                if !cell_views_exact_eq(cur_v, before_v)
                                    || cur_st != before_st
                                    || cur_dyn != before_dyn
                                {
                                    return None;
                                }
                                continue;
                            }

                            let src_col_off = (sc - c1) as usize;
                            let src_v = slab_read_view(&src_slabs[src_col_off], p_lo, sr);
                            let after_st = src_styles.style_of(sr, sc);
                            let after_dyn = has_dynamic && source.is_declared_dynamic_formula(sr, sc);

                            let translated: Option<String> = src_v.and_then(|v| v.formula()).map(|formula| {
                                let shift = i64::from(dst_line) - i64::from(src_line);
                                let dr = if horizontal { 0 } else { shift };
                                let dc = if horizontal { shift } else { 0 };
                                if !formula.contains('!') {
                                    fill_cache
                                        .as_mut()
                                        .expect("fill_cache when formulas exist")
                                        .translate(formula, dr, dc)
                                } else {
                                    crate::refs::translate(formula, dr, dc, &source.name)
                                }
                            });

                            let cell_changed = if let Some(ref tf) = translated {
                                match (before_v, src_v) {
                                    (Some(bv), Some(sv)) => {
                                        bv.formula() != Some(tf.as_str())
                                            || bv.value().as_ref() != sv.value().as_ref()
                                    }
                                    _ => true,
                                }
                            } else {
                                !cell_views_exact_eq(before_v, src_v)
                            };
                            let style_changed = before_st != after_st;
                            let dyn_changed = before_dyn != after_dyn;
                            let is_delta = cell_changed || style_changed || dyn_changed;

                            let expected_st = if redo { before_st } else { after_st };
                            let expected_dyn = if redo { before_dyn } else { after_dyn };
                            if cur_st != expected_st || cur_dyn != expected_dyn {
                                return None;
                            }
                            let input_ok = if redo {
                                cell_views_same_input(cur_v, before_v)
                            } else if let Some(ref tf) = translated {
                                cur_v.and_then(|v| v.formula()) == Some(tf.as_str())
                            } else {
                                cell_views_same_input(cur_v, src_v)
                            };
                            if !input_ok {
                                return None;
                            }
                            if !is_delta && !cell_views_exact_eq(cur_v, before_v) {
                                return None;
                            }

                            if is_delta {
                                let owned_cell;
                                let guard_cell: &Cell = match cur_v {
                                    Some(crate::store::CellView::Cell(c)) => c,
                                    Some(v) => {
                                        owned_cell = v.to_cell();
                                        &owned_cell
                                    }
                                    None => &blank,
                                };
                                if !guard(sheet_idx, row, col, guard_cell) {
                                    return None;
                                }
                                total_changed += 1;
                                if sample_touched.len() < TOUCHED_CAP {
                                    sample_touched.push((sheet_idx, row, col));
                                }
                                if style_changed && sample_style_changes.len() < TOUCHED_CAP {
                                    sample_style_changes.push((sheet_idx, row, col));
                                }
                            }
                        }
                    }
                }

                if total_changed == 0 {
                    return Some((0, Vec::new(), Vec::new()));
                }
                let saved_notes = std::mem::take(&mut sheet.notes);
                let saved_threads = std::mem::take(&mut sheet.threads);
                let saved_links = std::mem::take(&mut sheet.hyperlinks);
                let saved_rich = std::mem::take(&mut sheet.rich);
                if redo {
                    let had_formulas = sheet.has_formulas() || source.has_formulas();
                    self.sort.apply_to_sheet(sheet);
                    if had_formulas {
                        sheet.bump_formula_revision();
                    }
                } else if !horizontal {
                    let had_formulas = sheet.has_formulas() || source.has_formulas();
                    let identity: Vec<u32> = (r1..=r2).collect();
                    let (cells, cleared) = sheet.cells_and_cleared_mut();
                    cells.gather_rows(source.cells(), region, &identity, &source.name, cleared);
                    if had_formulas {
                        sheet.bump_formula_revision();
                    }
                    restore_vertical_styles_from_source(source, sheet, region, order);
                    if has_dynamic {
                        for (dst_off, &src_r) in order.iter().enumerate() {
                            let dst_r = r1 + dst_off as u32;
                            if dst_r == src_r {
                                continue;
                            }
                            for col in c1..=c2 {
                                let before_dyn = source.is_declared_dynamic_formula(dst_r, col);
                                if sheet.is_declared_dynamic_formula(dst_r, col) != before_dyn {
                                    sheet.set_dynamic_formula_declaration(dst_r, col, before_dyn);
                                }
                            }
                        }
                    }
                    if !sheet.loading {
                        sheet.edited = true;
                    }
                } else {
                    let mut inv = vec![0u32; width];
                    for (dst, &src) in order.iter().enumerate() {
                        inv[(src - c1) as usize] = c1 + dst as u32;
                    }
                    crate::data_tools::apply_line_permutation(sheet, region, inv, true);
                }
                sheet.notes = saved_notes;
                sheet.threads = saved_threads;
                sheet.hyperlinks = saved_links;
                sheet.rich = saved_rich;
                Some((total_changed, sample_touched, sample_style_changes))
            }
        }
    }

    fn apply(
        &mut self,
        site: u32,
        stamp: &mut EntryStamp,
        sheets: &mut [Sheet],
        redo: bool,
        mut guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> (Applied, Vec<(usize, crate::sync::SheetMetaKind)>) {
        let previous_capacity = self.excluded.capacity();
        let mut applied = Applied {
            touched: Vec::new(), style_changes: Vec::new(), label: self.label.clone(), focus: self.focus,
            skipped: 0, structural: false, coord_changed: false, refresh_sizes: None, merge_changes: Vec::new(), merge_conflict: false,
            total_touched: 0,
            recalc_journal: None,
            style_only: false,
        };
        let mut used_columnar = false;
        if let Some(sheet) = sheets.get_mut(self.sort.sheet()) {
            if site == 0 && self.by_site == 0 && self.excluded.is_empty()
                && let Some((total_touched, sample_touched, sample_style_changes)) =
                    self.try_apply_columnar(sheet, redo, &mut guard)
            {
                applied.touched = sample_touched;
                applied.style_changes = sample_style_changes;
                applied.total_touched = total_touched;
                used_columnar = true;
            }
            if !used_columnar {
                let mut apply = |d: CellDelta| {
                    let key = (d.row,d.col);
                    if self.excluded.contains(&key) { return; }
                    if !d.can_replay(sheet, redo, &mut guard) {
                        self.excluded.insert(key);
                        applied.skipped += 1;
                        return;
                    }
                    d.replay(sheet, redo, &mut applied.style_changes);
                    applied.touched.push((d.sheet, d.row, d.col));
                };
                if redo { self.sort.deltas().for_each(&mut apply); }
                else { self.sort.deltas().rev().for_each(apply); }
            }
        }
        let meta_sync = if applied.skipped == 0 {
            if let Some(ref mut note_edit) = self.notes {
                note_edit.apply_history(sheets, redo, &mut applied.skipped)
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        if !used_columnar {
            applied.total_touched = applied.touched.len();
        }
        stamp.payload_bytes += (self.excluded.capacity() - previous_capacity) * (size_of::<(u32,u32)>() + 1);
        (applied, meta_sync)
    }
}

#[derive(Clone, Debug)]
struct ForeignReferences {
    sheet: usize,
    identity: u64,
    cells: Vec<(CellRef, Cell, bool)>,
    cf: Option<crate::cf::CfSheet>,
    dv: Option<Vec<crate::dv::DataValidation>>,
    tables: Option<Vec<crate::table::Table>>,
    charts: Option<crate::model::SharedList<crate::charts::Chart>>,
    textboxes: Option<Vec<crate::textbox::TextBox>>,
    sparklines: Option<Vec<crate::sparkline::Sparkline>>,
    hyperlinks: Option<crate::model::CellMetadata<(u32, u32), crate::hyperlinks::Hyperlink>>,
}

/// A structural edit owns one complete sheet, plus only the foreign formulas
/// and reference metadata that the edit changes. Unrelated sheets' value cells
/// are never copied. File paths and source-part identities remain live state.
#[derive(Clone, Debug)]
pub struct StructureSnapshot {
    sheet: usize,
    target: Sheet,
    compact: Option<structural_cells::CellHistory>,
    shift: crate::refs::Shift,
    movement: Option<crate::refs::AxisMove>,
    /// Column bands of a multi-band delete. `shift` spans them all, including untouched gaps.
    band_cols: Vec<(u32, u32)>,
    sources: Vec<crate::external::Source>,
    reference_uses: structure_refs::Uses,
    after_scan: Option<Box<structure_refs::AfterScanHint>>,
    foreign: Vec<ForeignReferences>,
    extra_sheets: Vec<(usize, Sheet)>,
    names: Vec<(String, Option<usize>, String)>,
    pivot_shifts: Vec<(String, u8, u32, u32, bool)>,
    biff8_row_ops: Vec<crate::model::BiffRowOp>,
    pivots: Vec<crate::pivot_engine::PivotTableModel>,
    external_pivots: Vec<crate::pivot_parse::external::ExternalPivot>,
    pivots_removed_parts: Vec<String>,
}

pub fn snapshot_structure(wb: &Workbook, sheet: usize, op: &crate::structural::Structural) -> StructureSnapshot {
    snapshot_with_mapping(wb, sheet, op.reference_shift(), None)
}

/// Capture the formulas and metadata affected by this partial row or column shift.
pub fn snapshot_cell_shift(wb: &Workbook, sheet: usize, op: &crate::structural::CellShift) -> StructureSnapshot {
    snapshot_with_mapping(wb, sheet, op.reference_shift(), None)
}

/// Ordinary cell/formula/style edits need only sparse cell deltas. Avoid cloning
/// sheet and workbook state when none of the metadata a partial shift can change exists.
pub fn snapshot_cell_shift_if_metadata(wb: &Workbook, sheet: usize, op: &crate::structural::CellShift) -> Option<StructureSnapshot> {
    crate::participant::CoordParticipant::any_cell_shift_metadata(wb, sheet)
        .then(|| snapshot_cell_shift(wb, sheet, op))
}

/// Shared cell history can also restore workbook bindings when a local ray moves them.
pub fn snapshot_cell_shift_if_bound(wb: &Workbook, sheet: usize, rect: (u32,u32,u32,u32), horizontal: bool, insert: bool) -> Option<StructureSnapshot> {
    let name = &wb.sheets.get(sheet)?.name;
    let overlaps_ray = |(r1, c1, r2, c2)| if horizontal {
        r1 <= rect.2 && rect.0 <= r2 && rect.1 <= c2
    } else {
        c1 <= rect.3 && rect.1 <= c2 && rect.0 <= r2
    };
    wb.sources.iter().any(|source| {
        !matches!(source.kind, crate::external::Kind::Unbound(_)) &&
        (source.target_sheet.as_ref().is_none_or(|s| s.eq_ignore_ascii_case(name)) && overlaps_ray(source.destination_rect())
            || matches!(&source.kind, crate::external::Kind::Internal { sheet, rect } if sheet.eq_ignore_ascii_case(name) && overlaps_ray(*rect)))
    }).then(|| {
        let direction = if horizontal { crate::cells::Shift::Horizontal } else { crate::cells::Shift::Vertical };
        snapshot_cell_shift(wb, sheet, &crate::structural::CellShift::new(rect, direction, insert))
    })
}

/// The drop line uses the original grid coordinates, just like move_rows_wb / move_cols_wb.
pub fn snapshot_axis_move(wb: &Workbook, sheet: usize, axis: crate::refs::Axis, from: u32, n: u32, drop: u32) -> Option<StructureSnapshot> {
    wb.sheets.get(sheet)?;
    let movement = crate::refs::AxisMove::from_drop(axis, from, n, drop)?;
    Some(snapshot_axis_permute(wb, sheet, movement))
}

pub(crate) fn snapshot_axis_permute(wb: &Workbook, sheet: usize, movement: crate::refs::AxisMove) -> StructureSnapshot {
    // Compression stores cell differences against the original coordinates. Foreign
    // references are captured using the actual forward/inverse permutation.
    snapshot_with_mapping(wb, sheet, crate::refs::Shift { axis: movement.axis, ..Default::default() }, Some(movement))
}

fn snapshot_with_mapping(wb: &Workbook, sheet: usize, shift: crate::refs::Shift, movement: Option<crate::refs::AxisMove>) -> StructureSnapshot {
    let target = wb.sheets[sheet].clone();
    let (reference_uses, foreign, after_scan) =
        structure_refs::collect_with_foreign_and_after_hint(wb, sheet, &shift, movement);
    StructureSnapshot {
        sheet,
        target,
        compact: None,
        shift,
        movement,
        band_cols: Vec::new(),
        sources: wb.sources.clone(),
        reference_uses,
        after_scan,
        foreign,
        extra_sheets: Vec::new(),
        names: wb.names.clone(),
        pivot_shifts: wb.pivot_shifts.clone(),
        biff8_row_ops: wb.biff8_row_ops.clone(),
        pivots: wb.pivots.clone(),
        external_pivots: wb.external_pivots.clone(),
        pivots_removed_parts: wb.pivots_removed_parts.clone(),
    }
}

impl StructureSnapshot {
    /// Snapshot an additional full sheet modified atomically by this structural edit
    /// (e.g. clearing source rows/columns on another sheet during cross-sheet cut-insert).
    pub fn include_extra_sheet(&mut self, wb: &Workbook, sheet_idx: usize) {
        if sheet_idx == self.sheet
            || self.extra_sheets.iter().any(|(i, _)| *i == sheet_idx)
        {
            return;
        }
        if let Some(sh) = wb.sheets.get(sheet_idx) {
            self.extra_sheets.push((sheet_idx, sh.clone()));
        }
    }

    pub(crate) fn set_band_cols(&mut self, cols: Vec<(u32, u32)>) {
        self.band_cols = cols;
    }

    fn band_shifts(&self) -> Vec<crate::refs::Shift> {
        if self.band_cols.is_empty() {
            return vec![self.shift.clone()];
        }
        self.band_cols
            .iter()
            .map(|&cols| crate::refs::Shift { col_filter: Some(cols), ..self.shift.clone() })
            .collect()
    }

    /// A subsequent cut can update foreign chart and formula references outside the inserted axis.
    pub fn include_foreign_move_changes(&mut self, original: &Workbook, updated: &Workbook) {
        for (index, (old, new)) in original.sheets.iter().zip(&updated.sheets).enumerate() {
            if index == self.sheet { continue; }
            let cells: Vec<_> = old.changed_cells(new).chain(new.changed_cells(old))
                .collect::<std::collections::BTreeSet<_>>().into_iter()
                .filter_map(|key| {
                    let state = old.input_state(key.row, key.col);
                    let is_formula = state.is_formula();
                    let declared_dynamic = state.declared_dynamic;
                    let cell = state.input?;
                    (is_formula && cell.formula.as_deref() != new.formula_of(key.row, key.col))
                        .then(|| (key, cell.into_owned(), declared_dynamic))
                }).collect();
            let charts_changed = !chart_refs_match(&old.charts, &new.charts, false);
            let textboxes_changed =
                !crate::participant::textbox_links_match(&old.textboxes, &new.textboxes);
            let hyperlinks_changed = old.hyperlinks != new.hyperlinks;
            let tables_changed = old.tables != new.tables;
            if cells.is_empty()
                && !charts_changed
                && !textboxes_changed
                && !hyperlinks_changed
                && !tables_changed
            {
                continue;
            }
            let scope = if let Some(i) = self.foreign.iter().position(|s| s.sheet == index) {
                &mut self.foreign[i]
            } else {
                self.foreign.push(ForeignReferences { sheet: index, identity: old.identity,
                    cells: Vec::new(), cf: None, dv: None, tables: None, charts: None, textboxes: None, sparklines: None, hyperlinks: None });
                self.foreign.last_mut().unwrap()
            };
            let known: HashSet<_> = scope.cells.iter().map(|(k, _, _)| *k).collect();
            scope.cells.extend(cells.into_iter().filter(|(k, _, _)| !known.contains(k)));
            if tables_changed { scope.tables = Some(old.tables.clone()); }
            if charts_changed { scope.charts = Some(old.charts.clone()); }
            if textboxes_changed { scope.textboxes = Some(old.textboxes.clone()); }
            if hyperlinks_changed { scope.hyperlinks = Some(old.hyperlinks.clone()); }
        }
    }

    /// The original positions include formulas whose new text contains only #REF!.
    pub fn foreign_formula_positions(&self) -> impl Iterator<Item = (usize, Vec<(u32, u32)>)> + '_ {
        self.foreign.iter().filter(|scope| !scope.cells.is_empty()).map(|scope| {
            (scope.sheet, scope.cells.iter().map(|(key, _, _)| (key.row, key.col)).collect())
        })
    }

    pub(crate) fn foreign_sheets(&self) -> Vec<usize> {
        let mut out: Vec<usize> = self
            .foreign
            .iter()
            .map(|scope| scope.sheet)
            .chain(self.extra_sheets.iter().map(|(si, _)| *si))
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    pub(crate) fn names_changed(&self, wb: &Workbook) -> bool {
        self.names != wb.names
    }

    /// Cell deltas already cover values, formulas and styles. A partial shift
    /// needs structural history only if it also changed other workbook state.
    pub fn cell_shift_changed_metadata(&self, wb: &Workbook) -> bool {
        let mut foreign_cf_changed = false;
        let mut foreign_dv_changed = false;
        let mut foreign_tables_changed = false;
        let mut foreign_charts_changed = false;
        let mut foreign_textboxes_changed = false;
        let mut foreign_sparklines_changed = false;
        let mut foreign_hyperlinks_changed = false;
        for scope in &self.foreign {
            let sheet = &wb.sheets[scope.sheet];
            foreign_cf_changed |= scope.cf.as_ref().is_some_and(|cf| *cf != sheet.cf);
            foreign_dv_changed |= scope.dv.as_ref().is_some_and(|dv| *dv != sheet.dv);
            foreign_tables_changed |= scope.tables.as_ref().is_some_and(|tb| *tb != sheet.tables);
            foreign_charts_changed |= scope
                .charts
                .as_ref()
                .is_some_and(|ch| !crate::participant::chart_refs_match(&sheet.charts, ch, false));
            foreign_textboxes_changed |= scope
                .textboxes
                .as_ref()
                .is_some_and(|tbs| !crate::participant::textbox_links_match(&sheet.textboxes, tbs));
            foreign_sparklines_changed |= scope
                .sparklines
                .as_ref()
                .is_some_and(|sp| *sp != sheet.sparklines);
            foreign_hyperlinks_changed |= scope
                .hyperlinks
                .as_ref()
                .is_some_and(|hl| *hl != sheet.hyperlinks);
        }
        let view = crate::participant::CellShiftMetaDiffView {
            target_before: &self.target,
            target_after: &wb.sheets[self.sheet],
            names_before: &self.names,
            sources_before: &self.sources,
            wb_after: wb,
            foreign_cf_changed,
            foreign_dv_changed,
            foreign_tables_changed,
            foreign_charts_changed,
            foreign_textboxes_changed,
            foreign_sparklines_changed,
            foreign_hyperlinks_changed,
        };
        crate::participant::CoordParticipant::any_cell_shift_metadata_changed(&view)
    }

    pub fn detached_source(&self, wb: &Workbook) -> bool {
        self.sources.iter().zip(&wb.sources).any(|(old, new)| {
            !matches!(old.kind, crate::external::Kind::Unbound(_))
                && matches!(new.kind, crate::external::Kind::Unbound(_))
        })
    }

    fn storage_shift(&self) -> crate::refs::Shift {
        // The cell-store compressor models complete axes. A band shift is stored
        // as exceptions at the original coordinates, keeping cells outside the band intact.
        if self.shift.row_filter.is_some() || self.shift.col_filter.is_some() {
            // An identity mapping starts past the grid, so the compressor can skip
            // shared unchanged pages and restoration need not remap their cells.
            return crate::refs::Shift { at: crate::sync::MAX_ROWS, ..Default::default() };
        }
        self.shift.clone()
    }

    /// Capture the same locations after applying the structural edit. In
    /// particular, a deleted reference is now #REF! and cannot be rediscovered
    /// by running the original reference matcher against the new workbook.
    pub fn capture_after(&self, wb: &Workbook) -> Self {
        let mut shift = self.shift.clone();
        // Subtotals can insert multiple rows; the first actual insertion is
        // the first boundary any later reference can cross.
        if let Some(journal) = wb.pivot_shifts.strip_prefix(self.pivot_shifts.as_slice()) {
            if let Some(first) = journal.iter().map(|entry| entry.2).min() { shift.at = first; }
        }
        shift.delete = !shift.delete;
        let movement = self.movement.map(crate::refs::AxisMove::inverse);
        let foreign: Vec<ForeignReferences> = self.foreign.iter().map(|scope| {
            let sheet = &wb.sheets[scope.sheet];
            ForeignReferences {
                sheet: scope.sheet,
                identity: sheet.identity,
                cells: scope
                    .cells
                    .iter()
                    .map(|(key, _, _)| {
                        let state = sheet.input_state(key.row, key.col);
                        (
                            *key,
                            state.input.map(|c| c.into_owned()).unwrap_or_default(),
                            state.declared_dynamic,
                        )
                    })
                    .collect(),
                cf: scope.cf.as_ref().map(|_| sheet.cf.clone()),
                dv: scope.dv.as_ref().map(|_| sheet.dv.clone()),
                tables: scope.tables.as_ref().map(|_| sheet.tables.clone()),
                charts: scope.charts.as_ref().map(|_| sheet.charts.clone()),
                textboxes: scope.textboxes.as_ref().map(|_| sheet.textboxes.clone()),
                sparklines: scope.sparklines.as_ref().map(|_| sheet.sparklines.clone()),
                hyperlinks: scope.hyperlinks.as_ref().map(|_| sheet.hyperlinks.clone()),
            }
        }).collect();
        let reference_uses = structure_refs::collect_after_merged(
            wb,
            self.sheet,
            &self.shift,
            &shift,
            movement,
            &foreign,
            self.after_scan.as_deref(),
        );
        Self {
            sheet: self.sheet,
            target: wb.sheets[self.sheet].clone(),
            compact: None,
            reference_uses,
            after_scan: None,
            movement,
            band_cols: self.band_cols.clone(),
            sources: wb.sources.clone(),
            shift,
            foreign,
            extra_sheets: self
                .extra_sheets
                .iter()
                .filter_map(|(si, _)| wb.sheets.get(*si).map(|sh| (*si, sh.clone())))
                .collect(),
            names: wb.names.clone(),
            pivot_shifts: wb.pivot_shifts.clone(),
            biff8_row_ops: wb.biff8_row_ops.clone(),
            pivots: wb.pivots.clone(),
            external_pivots: wb.external_pivots.clone(),
            pivots_removed_parts: wb.pivots_removed_parts.clone(),
        }
    }
}

fn chart_refs_match(
    current: &[crate::charts::Chart],
    expected: &[crate::charts::Chart],
    check_anchor: bool,
) -> bool {
    crate::participant::chart_refs_match(current, expected, check_anchor)
}

/// A row/column operation only changes series references, `source_range`,
/// title/axis/extra references, and (on the target sheet) the chart anchor.
/// Retain the live chart's presentation, cached values and save journal when
/// changing them back.
fn restored_charts(
    current: &crate::model::SharedList<crate::charts::Chart>,
    desired: &crate::model::SharedList<crate::charts::Chart>,
    restore_anchor: bool,
) -> crate::model::SharedList<crate::charts::Chart> {
    if current.ptr_eq(desired) || chart_refs_match(current, desired, restore_anchor) {
        return current.clone();
    }
    let mut restored = current.clone();
    for (chart, desired) in restored.iter_mut().zip(desired.iter()) {
        if restore_anchor && chart.anchor != desired.anchor {
            chart.anchor = desired.anchor;
        }
        if chart.source_range != desired.source_range {
            chart.source_range.clone_from(&desired.source_range);
        }
        if chart.hidden_categories != desired.hidden_categories {
            chart.hidden_categories.clone_from(&desired.hidden_categories);
            chart.content_dirty = true;
        }
        for (from, to) in [
            (&mut chart.title_ref, &desired.title_ref),
            (&mut chart.x_axis.title_ref, &desired.x_axis.title_ref),
            (&mut chart.y_axis.title_ref, &desired.y_axis.title_ref),
            (&mut chart.y2_axis.title_ref, &desired.y2_axis.title_ref),
        ] {
            if from != to {
                chart.ref_fixes.push((from.clone(), to.clone()));
                from.clone_from(to);
            }
        }
        if chart.extra_refs != desired.extra_refs {
            for (from, to) in chart.extra_refs.iter_mut().zip(&desired.extra_refs) {
                if from != to {
                    chart.ref_fixes.push((from.clone(), to.clone()));
                    from.clone_from(to);
                }
            }
            if chart.extra_refs.len() != desired.extra_refs.len() {
                chart.extra_refs.clone_from(&desired.extra_refs);
            }
        }
        for (series, dest) in chart.series.iter_mut().zip(&desired.series) {
            for (from, to) in [
                (&mut series.name_ref, &dest.name_ref),
                (&mut series.cat_ref, &dest.cat_ref),
                (&mut series.val_ref, &dest.val_ref),
                (&mut series.size_ref, &dest.size_ref),
            ] {
                if from != to {
                    chart.ref_fixes.push((from.clone(), to.clone()));
                    from.clone_from(to);
                }
            }
            if series.raw_custom_err_bars != dest.raw_custom_err_bars {
                for (old_eb, new_eb) in series
                    .raw_custom_err_bars
                    .iter()
                    .zip(&dest.raw_custom_err_bars)
                {
                    crate::charts::push_xml_fragment_ref_fixes(
                        &mut chart.ref_fixes,
                        old_eb,
                        new_eb,
                        "numRef",
                    );
                }
                series
                    .raw_custom_err_bars
                    .clone_from(&dest.raw_custom_err_bars);
            }
            if series.raw_ser_ext != dest.raw_ser_ext {
                if series.raw_ser_ext.contains("datalabelsRange")
                    || dest.raw_ser_ext.contains("datalabelsRange")
                {
                    crate::charts::push_xml_fragment_ref_fixes(
                        &mut chart.ref_fixes,
                        &series.raw_ser_ext,
                        &dest.raw_ser_ext,
                        "datalabelsRange",
                    );
                }
                series.raw_ser_ext.clone_from(&dest.raw_ser_ext);
            }
        }
    }
    restored
}

fn restored_foreign_textboxes(
    current: &[crate::textbox::TextBox],
    desired: &[crate::textbox::TextBox],
) -> Vec<crate::textbox::TextBox> {
    if crate::participant::textbox_links_match(current, desired) {
        return current.to_vec();
    }
    let mut restored = current.to_vec();
    for (tb, dest) in restored.iter_mut().zip(desired.iter()) {
        if tb.textlink != dest.textlink {
            tb.textlink.clone_from(&dest.textlink);
        }
    }
    restored
}

fn same_input(a: Option<&Cell>, b: Option<&Cell>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same_input(b),
        (None, None) => true,
        _ => false,
    }
}

/// Recalculation can replace formula caches and create or remove spill tails.
/// A literal written into a previous tail, even the same value, is user input.
fn sheet_inputs_match(a: &Sheet, b: &Sheet) -> bool {
    if a.cell_version() == b.cell_version() && a.spilled == b.spilled { return true; }
    a.changed_cells(b).chain(b.changed_cells(a)).chain(a.spilled.symmetric_difference(&b.spilled).copied())
        .all(|k| {
            // OOXML CSE tails can already contain cached numbers before their
            // first calculation registers them as spill output.
            let legacy_cache = a.spilled.contains(&k) && !b.spilled.contains(&k)
                && b.arrays.iter().any(|&(anchor, (r1, c1, r2, c2))| {
                    anchor != k && !b.spill_shapes.contains_key(&anchor)
                        && (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col)
                }) && b.formula_of(k.row, k.col).is_none();
            let ia = a.authored_input(k.row, k.col);
            let ib = b.authored_input(k.row, k.col);
            legacy_cache || same_input(ia.as_deref(), ib.as_deref())
        })
}

fn sheet_styles_match(a: &Sheet, b: &Sheet) -> bool {
    if a.styles == b.styles {
        return true;
    }
    if a.row_styles != b.row_styles || a.col_styles != b.col_styles {
        return false;
    }
    let mut diff = crate::model::CellJournal::default();
    a.styles.diff_into_journal(&b.styles, &mut diff);
    diff.iter()
        .all(|k| a.style_of(k.row, k.col) == b.style_of(k.row, k.col))
}

fn target_matches(a: &Sheet, b: &Sheet) -> bool {
    a.rich_vm == b.rich_vm && target_content_matches(a, b)
}

// On the primary sheet, restore_structure reconciles lost bindings with the
// recorded transform. Extra sheets have no such map and remain exact.
fn target_content_matches(a: &Sheet, b: &Sheet) -> bool {
    a.identity == b.identity && a.name == b.name && a.arrays == b.arrays
        && a.declared_dynamic_formulas == b.declared_dynamic_formulas
        && a.tables == b.tables && a.pictures == b.pictures && a.merges == b.merges
        && a.cols == b.cols && a.rows == b.rows
        && a.col_styles == b.col_styles && a.row_styles == b.row_styles
        && sheet_styles_match(a, b)
        && a.cf == b.cf && a.dv == b.dv && a.freeze == b.freeze
        && a.filter == b.filter && a.hidden_rows == b.hidden_rows && a.hidden_rows_user == b.hidden_rows_user && a.auto_row_heights == b.auto_row_heights
        && a.hidden_cols == b.hidden_cols && a.scenarios == b.scenarios && a.scenario_settings == b.scenario_settings && a.ignored_errors == b.ignored_errors
        && a.outline_summary_below == b.outline_summary_below && a.outline_summary_right == b.outline_summary_right
        && a.outline_symbols == b.outline_symbols && a.row_levels == b.row_levels && a.col_levels == b.col_levels
        && a.page == b.page && chart_refs_match(&a.charts, &b.charts, true) && a.tab_color == b.tab_color
        && a.protection == b.protection && a.protected_ranges == b.protected_ranges
        && a.rich == b.rich && a.hyperlinks == b.hyperlinks
        && a.sparklines == b.sparklines && a.textboxes == b.textboxes
        && a.display_shapes == b.display_shapes && a.foreign_anchors == b.foreign_anchors
        && a.hidden == b.hidden && a.very_hidden == b.very_hidden
}

impl StructureSnapshot {
    fn matches_live(&self, wb: &Workbook, desired: &Self) -> bool {
        wb.sheets.get(self.sheet).is_some_and(|s| target_content_matches(s, &self.target) &&
            self.compact.as_ref().map_or_else(|| sheet_inputs_match(s,&self.target),
                |history| history.matches(s,&self.target)))
            && (wb.biff8_source.is_some()
                || self.pivot_shifts == desired.pivot_shifts
                || wb.pivot_shifts == self.pivot_shifts)
            // 保存只改写部件归属并清空已落盘的 `pivots_removed_parts`，不算实时改动。
            // 后者由 `replay_removed_parts` 按差异合并，不要求与快照相同。
            && (self.pivots == desired.pivots
                || (wb.pivots.len() == self.pivots.len()
                    && wb.pivots.iter().zip(&self.pivots).all(|(live, p)| live.same_definition(p))))
            && (self.external_pivots == desired.external_pivots || wb.external_pivots == self.external_pivots)
            && self.foreign.iter().all(|expected| {
                let Some(sheet) = wb.sheets.get(expected.sheet) else { return false };
                sheet.identity == expected.identity
                    && expected.cells.iter().all(|(k, cell, declared_dynamic)| {
                        let state = sheet.input_state(k.row, k.col);
                        same_input(state.input.as_deref(), (!cell.is_blank()).then_some(cell))
                            && state.declared_dynamic == *declared_dynamic
                    })
                    && expected.cf.as_ref().is_none_or(|cf| &sheet.cf == cf)
                    && expected.dv.as_ref().is_none_or(|dv| &sheet.dv == dv)
                    && expected.tables.as_ref().is_none_or(|tb| &sheet.tables == tb)
                    && expected.charts.as_ref().is_none_or(|ch| chart_refs_match(&sheet.charts, ch, false))
                    && expected.textboxes.as_ref().is_none_or(|tbs| crate::participant::textbox_links_match(&sheet.textboxes, tbs))
                    && expected.sparklines.as_ref().is_none_or(|sp| &sheet.sparklines == sp)
                    && expected.hyperlinks.as_ref().is_none_or(|hl| &sheet.hyperlinks == hl)
            })
            && self.extra_sheets.iter().all(|(si, expected_sh)| {
                wb.sheets.get(*si).is_some_and(|live| {
                    target_matches(live, expected_sh) && sheet_inputs_match(live, expected_sh)
                })
            })
            && {
                // The before snapshot of a subtotal used the earliest possible
                // boundary; its after snapshot knows the actual first insertion.
                let mut shift = self.shift.clone();
                shift.at = shift.at.max(desired.shift.at);
                self.reference_uses.covers(wb, self.sheet, &shift, self.movement)
            }
    }
}

type DefinedName = (String, Option<usize>, String);

/// Structural edits rewrite a definition's formula in place. Other definitions
/// can be created, deleted or reordered while the entry is in history.
fn changed_names(current: &[DefinedName], expected: &[DefinedName], desired: &[DefinedName]) -> Option<Vec<(usize, usize)>> {
    if expected.len() != desired.len() { return None; }
    if expected == desired { return Some(Vec::new()); }
    let mut indexes = std::collections::HashMap::with_capacity(current.len());
    for (index, (name, scope, _)) in current.iter().enumerate() {
        indexes.entry((name, scope)).and_modify(|unique| *unique = None).or_insert(Some(index));
    }
    let mut updates = Vec::new();
    for (i, (old, new)) in expected.iter().zip(desired).enumerate() {
        if old == new { continue; }
        if old.0 != new.0 || old.1 != new.1 { return None; }
        let live_index = (*indexes.get(&(&old.0, &old.1))?)?;
        if current[live_index].2 != old.2 { return None; }
        updates.push((live_index, i));
    }
    Some(updates)
}

/// Replay a BIFF8 structural journal delta (`expected -> snap`) against a live workbook
/// journal whose committed prefix may have been drained by an intermediate save.
/// Cancels the last live entry only when it is the exact uncommitted inverse of the replay op;
/// otherwise appends the replay op relative to the latest saved disk baseline.
fn apply_biff8_journal_delta<T: PartialEq + Clone>(
    live: &mut Vec<T>,
    expected: &[T],
    snap: &[T],
    invert: impl Fn(&T) -> T,
) {
    if expected == snap {
        return;
    }
    let replay: Vec<T> = if let Some(added) = snap.strip_prefix(expected) {
        added.to_vec()
    } else if let Some(removed) = expected.strip_prefix(snap) {
        removed.iter().rev().map(&invert).collect()
    } else {
        let common = expected
            .iter()
            .zip(snap)
            .take_while(|(a, b)| a == b)
            .count();
        let mut ops: Vec<T> = expected[common..].iter().rev().map(&invert).collect();
        ops.extend(snap[common..].iter().cloned());
        ops
    };
    for op in replay {
        if live.last().is_some_and(|prev| *prev == invert(&op)) {
            live.pop();
        } else {
            live.push(op);
        }
    }
}

/// 与恢复已删工作表一致：部件已不在磁盘上时，下次保存必须重新生成。
fn mark_stripped_pivots_modified(
    pivots: &mut [crate::pivot_engine::PivotTableModel],
    stripped: &[String],
) {
    for pivot in pivots {
        if pivot.imported_part.as_ref().is_some_and(|part| stripped.contains(part)) {
            pivot.modified = true;
        }
    }
}

/// 把一次编辑对 `pivots_removed_parts` 的增减（`expected -> snap`）作用到实时清单。
/// 清单可能已被中间的保存清空，也可能多出保存回执补登的部件，因此不能整体覆盖。
/// 返回这次编辑登记过、但已被保存从磁盘剥离的部件。
fn replay_removed_parts(live: &mut Vec<String>, expected: &[String], snap: &[String]) -> Vec<String> {
    let mut stripped = Vec::new();
    for part in expected.iter().filter(|p| !snap.contains(p)) {
        match live.iter().position(|p| p == part) {
            Some(at) => { live.remove(at); }
            None => stripped.push(part.clone()),
        }
    }
    for part in snap.iter().filter(|p| !expected.contains(p)) {
        if !live.contains(part) {
            live.push(part.clone());
        }
    }
    stripped
}

/// Undo a removal of pivot parts, allowing for a save that already stripped them from disk.
pub(crate) fn restore_removed_pivot_parts(
    wb: &mut Workbook,
    expected: &[String],
    target: &[String],
) {
    let stripped = replay_removed_parts(&mut wb.pivots_removed_parts, expected, target);
    mark_stripped_pivots_modified(&mut wb.pivots, &stripped);
}

fn restore_structure(
    wb: &mut Workbook,
    snap: &StructureSnapshot,
    expected: &StructureSnapshot,
    full_touched: bool,
) -> Option<(Vec<(usize, u32, u32)>, usize)> {
    if !expected.matches_live(wb, snap) { return None; }
    let mut source_indexes = Vec::with_capacity(expected.sources.len());
    for source in &expected.sources {
        let mut matches = wb.sources.iter().enumerate().filter(|(_, s)| s.name == source.name);
        let (i, live) = matches.next()?;
        if live != source || matches.next().is_some() { return None; }
        source_indexes.push(i);
    }
    let names = changed_names(&wb.names, &expected.names, &snap.names)?;
    let current = wb.sheets.get(snap.sheet)?;
    let mut target = snap.target.clone();
    // Comments may arrive independently of undo history. Compare the thread and
    // its traditional note together, including coordinates vacated by this edit.
    let recorded = &expected.target;
    if current.rich_vm != recorded.rich_vm {
        // H14: detaching an image since an insertion must not resurrect it
        // on undo/redo. New and replaced images are edits even if both cells
        // still contain the same error. Never guess across compound mappings.
        if !expected.band_cols.is_empty() || expected.shift.at != snap.shift.at
            || current.rich_vm.len() >= recorded.rich_vm.len()
            || current.rich_vm.iter().any(|(k, vm)| recorded.rich_vm.get(k) != Some(vm))
        {
            return None;
        }
        let tx = crate::transform::CoordTransform::from_shift_and_move(
            snap.sheet, &expected.shift, expected.movement,
        );
        let back = crate::transform::CoordTransform::from_shift_and_move(
            snap.sheet, &snap.shift, snap.movement,
        );
        for (key, vm) in recorded.rich_vm.iter() {
            if current.rich_vm.contains_key(key) { continue; }
            let (r, c) = tx.map_cell(key.row, key.col)?;
            if back.map_cell(r, c) != Some((key.row, key.col))
                || target.rich_vm.get(&CellRef::new(r, c)) != Some(vm)
            {
                return None;
            }
            NoteUndoEdit::apply_vm(&mut target, (r, c), None);
        }
    }
    if current.notes != recorded.notes || current.threads != recorded.threads {
        let comment_keys: HashSet<_> = current.notes.keys().chain(recorded.notes.keys())
            .chain(current.threads.keys()).chain(recorded.threads.keys()).copied().collect();
        let tx = crate::transform::CoordTransform::from_shift_and_move(
            snap.sheet,
            &expected.shift,
            expected.movement,
        );
        for key in comment_keys {
            let live = (current.notes.get(&key), current.threads.get(&key));
            let before = (recorded.notes.get(&key), recorded.threads.get(&key));
            if live == before { continue; }
            let moves = tx.map_cell(key.row, key.col) != Some((key.row, key.col));
            if moves || before != (target.notes.get(&key), target.threads.get(&key)) {
                return None;
            }
            if let Some(note) = live.0 { target.notes.insert(key, note.clone()); }
            else { target.notes.remove(&key); }
            if let Some(thread) = live.1 { target.threads.insert(key, thread.clone()); }
            else { target.threads.remove(&key); }
        }
    }
    if let Some(history) = &snap.compact {
        target.replace_cell_store(history.restore(current,&expected.storage_shift())?);
    }
    let mut touched = Vec::new();
    // Saving may have assigned a part to a previously new sheet. Undo changes
    // its content, not its identity or the current save baseline.
    target.identity = current.identity;
    if target.coordinate_revision() != current.coordinate_revision()
        || target.coordinate_revision() != recorded.coordinate_revision()
    {
        target.coordinates_shifted();
    }
    target.audit_sheet_idx = current.audit_sheet_idx;
    target.source_part = current.source_part.clone();
    target.biff8_origin = current.biff8_origin;
    target.biff8_source_rich = current.biff8_source_rich.clone();
    target.biff8_imports.clone_from(&current.biff8_imports);
    target.source_needs_dom_repair = current.source_needs_dom_repair;
    target.saved_cells.clone_from(&current.saved_cells);
    target.source_cells.clone_from(&current.source_cells);
    target.deleted_charts.clone_from(&current.deleted_charts);
    target.zoom_scale = current.zoom_scale;
    target.show_gridlines = current.show_gridlines;
    target.show_headings = current.show_headings;
    target.view_dirty = current.view_dirty;
    let mut cleared = std::mem::take(&mut target.cleared);
    cleared.union_from(&current.cleared);
    const OFFLINE_TOUCHED_CAP: usize = 2_001;
    let offline_capped = !full_touched && current.cells().len().max(target.cells().len()) > 4_096;
    let mut total_touched = 0usize;
    if offline_capped {
        let had_clears = !cleared.is_empty();
        let cur_pages: Vec<(u32, &std::sync::Arc<crate::store::Page>)> =
            current.cells().iter_pages().collect();
        let tgt_pages: Vec<(u32, &std::sync::Arc<crate::store::Page>)> =
            target.cells().iter_pages().collect();
        let (mut i, mut j) = (0usize, 0usize);
        let mut handle_pair = |pi: u32,
                               pa: Option<&std::sync::Arc<crate::store::Page>>,
                               pb: Option<&std::sync::Arc<crate::store::Page>>| {
            if let (Some(a), Some(b)) = (pa, pb)
                && std::sync::Arc::ptr_eq(a, b)
            {
                return;
            }
            let base = pi * crate::store::PAGE_ROWS;
            let mut it_a = pa.into_iter().flat_map(|p| p.cols.iter_entries()).peekable();
            let mut it_b = pb.into_iter().flat_map(|p| p.cols.iter_entries()).peekable();
            loop {
                let (col, ca, cb) = match (it_a.peek(), it_b.peek()) {
                    (None, None) => break,
                    (Some(&(ca_col, _)), None) => {
                        let (_, sa) = it_a.next().unwrap();
                        (ca_col, Some(sa), None)
                    }
                    (None, Some(&(cb_col, _))) => {
                        let (_, sb) = it_b.next().unwrap();
                        (cb_col, None, Some(sb))
                    }
                    (Some(&(ca_col, _)), Some(&(cb_col, _))) => match ca_col.cmp(&cb_col) {
                        std::cmp::Ordering::Less => {
                            let (_, sa) = it_a.next().unwrap();
                            (ca_col, Some(sa), None)
                        }
                        std::cmp::Ordering::Greater => {
                            let (_, sb) = it_b.next().unwrap();
                            (cb_col, None, Some(sb))
                        }
                        std::cmp::Ordering::Equal => {
                            let (_, sa) = it_a.next().unwrap();
                            let (_, sb) = it_b.next().unwrap();
                            (ca_col, Some(sa), Some(sb))
                        }
                    },
                };
                if let (Some(xa), Some(xb)) = (ca, cb)
                    && std::sync::Arc::ptr_eq(xa, xb)
                {
                    continue;
                }
                let cur_mask = ca.map_or([0; 4], |s| s.row_mask());
                let tgt_mask = cb.map_or([0; 4], |s| s.row_mask());
                let vac = [
                    cur_mask[0] & !tgt_mask[0],
                    cur_mask[1] & !tgt_mask[1],
                    cur_mask[2] & !tgt_mask[2],
                    cur_mask[3] & !tgt_mask[3],
                ];
                if vac != [0; 4] {
                    cleared.or_page_mask(pi, col, vac);
                }
                // Match diff_both_sides even after the offline touched list fills:
                // restored occupied slots no longer represent pending deletions.
                if had_clears {
                    let restored = std::array::from_fn(|w| tgt_mask[w] & !cur_mask[w]);
                    cleared.clear_page_mask(pi, col, restored);
                }
                if touched.len() < OFFLINE_TOUCHED_CAP {
                    for w in 0..4usize {
                        let mut bits = cur_mask[w] | tgt_mask[w];
                        while bits != 0 {
                            let tz = bits.trailing_zeros();
                            bits &= bits - 1;
                            let ro = (w as u32) * 64 + tz;
                            let a_cell = ca.and_then(|s| s.get_view(ro));
                            let b_cell = cb.and_then(|s| s.get_view(ro));
                            let differs = match (a_cell, b_cell) {
                                (None, None) => false,
                                (Some(_), None) | (None, Some(_)) => true,
                                (Some(ac), Some(bc)) => !ac.same_cell(&bc),
                            };
                            if differs {
                                total_touched += 1;
                                if touched.len() < OFFLINE_TOUCHED_CAP {
                                    touched.push((snap.sheet, base + ro, col));
                                }
                            }
                        }
                    }
                } else {
                    let diff_hint = (0..4)
                        .map(|w| (cur_mask[w] ^ tgt_mask[w]).count_ones() as usize)
                        .sum::<usize>();
                    let union_cnt = (0..4)
                        .map(|w| (cur_mask[w] | tgt_mask[w]).count_ones() as usize)
                        .sum::<usize>();
                    total_touched += if diff_hint > 0 { diff_hint } else { union_cnt };
                }
            }
        };
        while i < cur_pages.len() || j < tgt_pages.len() {
            match (cur_pages.get(i), tgt_pages.get(j)) {
                (Some(&(pi_a, pa)), Some(&(pi_b, pb))) => match pi_a.cmp(&pi_b) {
                    std::cmp::Ordering::Less => {
                        handle_pair(pi_a, Some(pa), None);
                        i += 1;
                    }
                    std::cmp::Ordering::Greater => {
                        handle_pair(pi_b, None, Some(pb));
                        j += 1;
                    }
                    std::cmp::Ordering::Equal => {
                        handle_pair(pi_a, Some(pa), Some(pb));
                        i += 1;
                        j += 1;
                    }
                },
                (Some(&(pi_a, pa)), None) => {
                    handle_pair(pi_a, Some(pa), None);
                    i += 1;
                }
                (None, Some(&(pi_b, pb))) => {
                    handle_pair(pi_b, None, Some(pb));
                    j += 1;
                }
                (None, None) => break,
            }
        }
    } else {
        current
            .cells()
            .diff_both_sides(target.cells(), snap.sheet, &mut cleared, &mut touched);
        total_touched = touched.len();
    }
    target.cleared = cleared;
    target.style_edits.union_from(&current.style_edits);
    let mut style_diff = crate::model::CellJournal::default();
    current.styles.diff_into_journal(&target.styles, &mut style_diff);
    target.style_edits.union_from(&style_diff);
    if offline_capped {
        let style_n = style_diff.len();
        if style_n > 0 {
            total_touched = total_touched.max(style_n);
            if touched.len() < OFFLINE_TOUCHED_CAP {
                let rem = OFFLINE_TOUCHED_CAP - touched.len();
                touched.extend(style_diff.iter().take(rem).map(|k| (snap.sheet, k.row, k.col)));
            }
        }
    } else {
        touched.extend(style_diff.iter().map(|k| (snap.sheet, k.row, k.col)));
    }
    if current.row_styles != target.row_styles && (!offline_capped || touched.len() < OFFLINE_TOUCHED_CAP) {
        let mut changed_rows: Vec<u32> = current
            .row_styles
            .keys()
            .chain(target.row_styles.keys())
            .copied()
            .filter(|r| current.row_styles.get(r) != target.row_styles.get(r))
            .collect();
        changed_rows.sort_unstable();
        changed_rows.dedup();
        'rows: for r in changed_rows {
            for (k, _) in target.iter_rect((r, 0, r, u32::MAX)) {
                if target.style_of(k.row, k.col) != current.style_of(k.row, k.col) {
                    touched.push((snap.sheet, k.row, k.col));
                    if offline_capped && touched.len() >= OFFLINE_TOUCHED_CAP {
                        break 'rows;
                    }
                }
            }
        }
    }
    if current.col_styles != target.col_styles && (!offline_capped || touched.len() < OFFLINE_TOUCHED_CAP) {
        let mut changed_cols: Vec<u32> = current
            .col_styles
            .keys()
            .chain(target.col_styles.keys())
            .copied()
            .filter(|c| current.col_styles.get(c) != target.col_styles.get(c))
            .collect();
        changed_cols.sort_unstable();
        changed_cols.dedup();
        'cols: for c in changed_cols {
            let mut stop_cols = false;
            target.cells().for_each_col_occupied_row(0, u32::MAX, c, |r| {
                if target.style_of(r, c) != current.style_of(r, c) {
                    touched.push((snap.sheet, r, c));
                    if offline_capped && touched.len() >= OFFLINE_TOUCHED_CAP {
                        stop_cols = true;
                        return false;
                    }
                }
                true
            });
            if stop_cols {
                break 'cols;
            }
        }
    }
    target.charts = restored_charts(&current.charts, &target.charts, true);
    target.loading = false;
    target.edited = true;
    // The restored metadata must be written against today's package baseline,
    // including when the intermediate structural change was already saved.
    target.layout_dirty |= current.layout_dirty || target.rows != current.rows || target.cols != current.cols
        || target.hidden_rows != current.hidden_rows || target.hidden_rows_user != current.hidden_rows_user
        || target.auto_row_heights != current.auto_row_heights
        || target.hidden_cols != current.hidden_cols || target.row_levels != current.row_levels
        || target.col_levels != current.col_levels;
    target.pictures_dirty |= current.pictures_dirty || target.pictures != current.pictures;
    target.textboxes_dirty |= current.textboxes_dirty || target.textboxes != current.textboxes;
    target.foreign_anchors_dirty |=
        current.foreign_anchors_dirty || target.foreign_anchors != current.foreign_anchors;
    target.scenarios_dirty |= current.scenarios_dirty
        || target.scenarios != current.scenarios
        || target.scenario_settings != current.scenario_settings;
    target.ignored_errors_dirty |=
        current.ignored_errors_dirty || target.ignored_errors != current.ignored_errors;
    target.protected_ranges_dirty |=
        current.protected_ranges_dirty || target.protected_ranges != current.protected_ranges;
    target.outline_pr_dirty |= current.outline_pr_dirty
        || target.outline_summary_below != current.outline_summary_below
        || target.outline_summary_right != current.outline_summary_right
        || target.outline_symbols != current.outline_symbols;
    target.tab_color_dirty |= current.tab_color_dirty || target.tab_color != current.tab_color;
    target.protect_dirty |= current.protect_dirty || target.protection != current.protection;
    target.hidden_dirty |= current.hidden_dirty
        || target.hidden != current.hidden
        || target.very_hidden != current.very_hidden;
    target.rich_dirty |= current.rich_dirty || target.rich != current.rich;
    target.hyperlinks_dirty |= current.hyperlinks_dirty || target.hyperlinks != current.hyperlinks;
    target.tables_dirty |= current.tables_dirty || target.tables != current.tables;
    target.row_styles_dirty |= current.row_styles_dirty || target.row_styles != current.row_styles;
    target.col_styles_dirty |= current.col_styles_dirty || target.col_styles != current.col_styles;
    target.styles_dirty = !target.style_edits.is_empty()
        || target.row_styles_dirty
        || target.col_styles_dirty;
    target.merges_dirty = true;
    target.cf_dirty = true;
    target.dv_dirty = true;
    target.notes_dirty = true;
    target.threads_dirty |= current.threads_dirty || target.threads != current.threads;
    target.freeze_dirty = true;
    target.filter_dirty = true;
    target.page_dirty = true;
    target.charts_dirty = true;
    target.sparklines_dirty = true;
    wb.sheets[snap.sheet] = target;
    for (extra_si, extra_snap) in &snap.extra_sheets {
        let Some(live_extra) = wb.sheets.get(*extra_si) else {
            continue;
        };
        let mut restored = extra_snap.clone();
        restored.identity = live_extra.identity;
        restored.audit_sheet_idx = live_extra.audit_sheet_idx;
        restored.source_part = live_extra.source_part.clone();
        restored.biff8_origin = live_extra.biff8_origin;
        restored.biff8_source_rich = live_extra.biff8_source_rich.clone();
        restored.biff8_imports.clone_from(&live_extra.biff8_imports);
        restored.source_needs_dom_repair = live_extra.source_needs_dom_repair;
        restored.saved_cells.clone_from(&live_extra.saved_cells);
        restored.source_cells.clone_from(&live_extra.source_cells);
        restored.deleted_charts.clone_from(&live_extra.deleted_charts);
        restored.charts = restored_charts(&live_extra.charts, &restored.charts, true);
        restored.zoom_scale = live_extra.zoom_scale;
        restored.show_gridlines = live_extra.show_gridlines;
        restored.show_headings = live_extra.show_headings;
        restored.view_dirty = live_extra.view_dirty;
        let mut extra_cleared = std::mem::take(&mut restored.cleared);
        extra_cleared.union_from(&live_extra.cleared);
        live_extra
            .cells()
            .diff_both_sides(restored.cells(), *extra_si, &mut extra_cleared, &mut touched);
        restored.cleared = extra_cleared;
        restored.style_edits.union_from(&live_extra.style_edits);
        let mut extra_style_diff = crate::model::CellJournal::default();
        live_extra
            .styles
            .diff_into_journal(&restored.styles, &mut extra_style_diff);
        restored.style_edits.union_from(&extra_style_diff);
        restored.loading = false;
        restored.edited = true;
        restored.layout_dirty |= live_extra.layout_dirty
            || restored.rows != live_extra.rows
            || restored.cols != live_extra.cols
            || restored.hidden_rows != live_extra.hidden_rows
            || restored.hidden_rows_user != live_extra.hidden_rows_user
            || restored.auto_row_heights != live_extra.auto_row_heights
            || restored.hidden_cols != live_extra.hidden_cols
            || restored.row_levels != live_extra.row_levels
            || restored.col_levels != live_extra.col_levels;
        restored.pictures_dirty |=
            live_extra.pictures_dirty || restored.pictures != live_extra.pictures;
        restored.textboxes_dirty |=
            live_extra.textboxes_dirty || restored.textboxes != live_extra.textboxes;
        restored.foreign_anchors_dirty |= live_extra.foreign_anchors_dirty
            || restored.foreign_anchors != live_extra.foreign_anchors;
        restored.scenarios_dirty |= live_extra.scenarios_dirty
            || restored.scenarios != live_extra.scenarios
            || restored.scenario_settings != live_extra.scenario_settings;
        restored.ignored_errors_dirty |=
            live_extra.ignored_errors_dirty || restored.ignored_errors != live_extra.ignored_errors;
        restored.protected_ranges_dirty |= live_extra.protected_ranges_dirty
            || restored.protected_ranges != live_extra.protected_ranges;
        restored.outline_pr_dirty |= live_extra.outline_pr_dirty
            || restored.outline_summary_below != live_extra.outline_summary_below
            || restored.outline_summary_right != live_extra.outline_summary_right
            || restored.outline_symbols != live_extra.outline_symbols;
        restored.tab_color_dirty |=
            live_extra.tab_color_dirty || restored.tab_color != live_extra.tab_color;
        restored.protect_dirty |=
            live_extra.protect_dirty || restored.protection != live_extra.protection;
        restored.hidden_dirty |= live_extra.hidden_dirty
            || restored.hidden != live_extra.hidden
            || restored.very_hidden != live_extra.very_hidden;
        restored.rich_dirty |= live_extra.rich_dirty || restored.rich != live_extra.rich;
        restored.hyperlinks_dirty |=
            live_extra.hyperlinks_dirty || restored.hyperlinks != live_extra.hyperlinks;
        restored.tables_dirty |= live_extra.tables_dirty || restored.tables != live_extra.tables;
        restored.row_styles_dirty |=
            live_extra.row_styles_dirty || restored.row_styles != live_extra.row_styles;
        restored.col_styles_dirty |=
            live_extra.col_styles_dirty || restored.col_styles != live_extra.col_styles;
        restored.styles_dirty = !restored.style_edits.is_empty()
            || restored.row_styles_dirty
            || restored.col_styles_dirty;
        restored.merges_dirty |= live_extra.merges_dirty || restored.merges != live_extra.merges;
        restored.cf_dirty |= live_extra.cf_dirty || restored.cf != live_extra.cf;
        restored.dv_dirty |= live_extra.dv_dirty || restored.dv != live_extra.dv;
        restored.notes_dirty |= live_extra.notes_dirty || restored.notes != live_extra.notes;
        restored.threads_dirty |= live_extra.threads_dirty || restored.threads != live_extra.threads;
        restored.freeze_dirty |= live_extra.freeze_dirty || restored.freeze != live_extra.freeze;
        restored.filter_dirty |= live_extra.filter_dirty || restored.filter != live_extra.filter;
        restored.page_dirty |= live_extra.page_dirty || restored.page != live_extra.page;
        restored.charts_dirty |= live_extra.charts_dirty || restored.charts != live_extra.charts;
        restored.sparklines_dirty |=
            live_extra.sparklines_dirty || restored.sparklines != live_extra.sparklines;
        wb.sheets[*extra_si] = restored;
    }
    for foreign in &snap.foreign {
        let Some(sheet) = wb.sheets.get_mut(foreign.sheet) else { continue };
        for (key, cell, declared_dynamic) in &foreign.cells {
            sheet.set_with_dynamic_declaration(key.row, key.col, cell.clone(), *declared_dynamic);
            touched.push((foreign.sheet, key.row, key.col));
        }
        if let Some(cf) = &foreign.cf { sheet.cf = cf.clone(); sheet.cf_dirty = true; }
        if let Some(dv) = &foreign.dv { sheet.dv = dv.clone(); sheet.dv_dirty = true; }
        if let Some(tables) = &foreign.tables { sheet.tables = tables.clone(); sheet.tables_dirty = true; }
        if let Some(charts) = &foreign.charts {
            sheet.charts = restored_charts(&sheet.charts, charts, false);
            sheet.charts_dirty = true;
        }
        if let Some(textboxes) = &foreign.textboxes {
            sheet.textboxes = restored_foreign_textboxes(&sheet.textboxes, textboxes);
            sheet.textboxes_dirty = true;
        }
        if let Some(sparklines) = &foreign.sparklines {
            sheet.sparklines = sparklines.clone();
            sheet.sparklines_dirty = true;
        }
        if let Some(hyperlinks) = &foreign.hyperlinks {
            sheet.hyperlinks = hyperlinks.clone();
            sheet.hyperlinks_dirty = true;
        }
        sheet.edited = true;
    }
    wb.names_dirty |= !names.is_empty();
    for (live, restored) in names {
        wb.names[live].2.clone_from(&snap.names[restored].2);
    }
    for (i, desired) in source_indexes.into_iter().zip(&snap.sources) {
        wb.sources[i].clone_from(desired);
    }
    if wb.biff8_source.is_some() {
        apply_biff8_journal_delta(
            &mut wb.pivot_shifts,
            &expected.pivot_shifts,
            &snap.pivot_shifts,
            |(sheet, axis, at, n, delete)| (sheet.clone(), *axis, *at, *n, !*delete),
        );
        apply_biff8_journal_delta(
            &mut wb.biff8_row_ops,
            &expected.biff8_row_ops,
            &snap.biff8_row_ops,
            |op| op.invert(),
        );
    } else if expected.pivot_shifts != snap.pivot_shifts {
        wb.pivot_shifts.clone_from(&snap.pivot_shifts);
    }
    // A deleted source/field/output removes its refreshable definition. Restore
    // the full entry on undo; save keeps this session-owned list authoritative.
    if expected.pivots != snap.pivots {
        wb.pivots.clone_from(&snap.pivots);
    }
    if expected.external_pivots != snap.external_pivots {
        wb.external_pivots.clone_from(&snap.external_pivots);
    }
    let stripped = replay_removed_parts(
        &mut wb.pivots_removed_parts,
        &expected.pivots_removed_parts,
        &snap.pivots_removed_parts,
    );
    mark_stripped_pivots_modified(&mut wb.pivots, &stripped);
    wb.dirty = true;
    touched.sort_unstable();
    touched.dedup();
    let total = if offline_capped {
        total_touched.max(touched.len())
    } else {
        touched.len()
    };
    Some((touched, total))
}

/// A synchronous attempt can roll back by undoing just its own entries.
/// Keep the former redo entries owned by this stack but out of ordinary replay.
struct PendingLocalRedo {
    entries: Vec<Entry>,
    prefix: Vec<u64>,
    first_id: u64,
    before: u64,
    rolled_back_at: Option<u64>,
    bytes: u128,
}

/// The former top ID is process-unique. Do not retain this across a frame,
/// suspend a background job with it, or attach it to another workbook.
#[must_use = "finish the local attempt before returning to the event loop"]
pub struct LocalRedoAttempt(u64);

impl UndoStack {
    /// Only used for a synchronous compound edit which can roll back normally.
    /// Moving the vector preserves compact entries, images and group IDs.
    pub fn begin_local_redo_attempt(&mut self) -> Option<LocalRedoAttempt> {
        if self.site != 0 || self.pending_local_redo.is_some() {
            return None;
        }
        let top = self.undone.last()?.id();
        let bytes = self
            .undone
            .iter()
            .map(|e| e.stamp().payload_bytes as u128)
            .sum();
        self.pending_local_redo = Some(Box::new(PendingLocalRedo {
            prefix: self.done.iter().map(Entry::id).collect(),
            first_id: self.checkpoint(),
            before: self.recorded_steps,
            rolled_back_at: None,
            bytes,
            entries: std::mem::take(&mut self.undone),
        }));
        Some(LocalRedoAttempt(top))
    }

    /// Call only after rollback_internal_ai_commits fully undid and discarded
    /// the failed attempt. A later write or a partial rollback invalidates this.
    pub fn local_redo_attempt_reverted(&mut self, ids: &[u64]) {
        if self.site != 0 || ids.is_empty() || !self.undone.is_empty() {
            return;
        }
        let Some(old) = self.pending_local_redo.as_mut() else {
            return;
        };
        let count = self.recorded_steps.wrapping_sub(old.before);
        if count == ids.len() as u64
            && ids.iter().all(|id| *id >= old.first_id)
            && ids.windows(2).all(|pair| pair[0] < pair[1])
        {
            old.rolled_back_at = Some(self.recorded_steps);
        }
    }

    pub fn finish_local_redo_attempt(&mut self, attempt: LocalRedoAttempt, same_local_doc: bool) {
        if self
            .pending_local_redo
            .as_ref()
            .and_then(|p| p.entries.last())
            .map(Entry::id)
            != Some(attempt.0)
        {
            return;
        }
        let Some(old) = self.pending_local_redo.take() else {
            return;
        };
        if same_local_doc
            && self.site == 0
            && self.undone.is_empty()
            && (old.before == self.recorded_steps
                || old.rolled_back_at == Some(self.recorded_steps))
            && self
                .done
                .iter()
                .map(Entry::id)
                .eq(old.prefix.iter().copied())
        {
            self.undone = old.entries;
            self.enforce_budget(HISTORY_PAYLOAD_BUDGET, BudgetAnchor::UndoneTop);
        } else {
            Self::offload_drop_entries(old.entries);
        }
    }

    fn discard_pending_local_redo(&mut self) {
        if let Some(old) = self.pending_local_redo.take() {
            Self::offload_drop_entries(old.entries);
        }
    }
}

impl Default for UndoStack {
    fn default() -> Self {
        Self {
            done: TrackedEntries::default(),
            undone: Vec::new(),
            pending_local_redo: None,
            pending_compaction: false,
            limit: 200,
            site: 0,
            last_meta_sync: Vec::new(),
            last_needs_recalc: false,
            last_external_links_changed: false,
            last_filter_adv_explicit: false,
            last_atomic_refused: false,
            recorded_steps: 0,
        }
    }
}

impl UndoStack {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take_meta_sync(&mut self) -> Vec<(usize, crate::sync::SheetMetaKind)> {
        std::mem::take(&mut self.last_meta_sync)
    }

    pub fn has_pending_meta_sync(&self) -> bool {
        !self.last_meta_sync.is_empty()
    }

    pub fn take_needs_recalc(&mut self) -> bool {
        std::mem::take(&mut self.last_needs_recalc)
    }

    pub fn take_external_links_changed(&mut self) -> bool {
        std::mem::take(&mut self.last_external_links_changed)
    }

    pub fn last_break_link_converted(&self) -> Option<usize> {
        match self.done.last()? {
            Entry::Tx(_, tx) => match &tx.delta {
                crate::tx::TxDelta::BreakLink(edit) => Some(edit.converted),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn take_filter_adv_explicit(&mut self) -> bool {
        std::mem::take(&mut self.last_filter_adv_explicit)
    }

    pub fn take_atomic_refused(&mut self) -> bool {
        std::mem::take(&mut self.last_atomic_refused)
    }

    pub fn tag_recalc_filter_on_undo(&mut self) {
        if let Some(entry) = self.done.last_mut() {
            entry.stamp_mut().recalc_filter_on_undo = true;
        }
    }

    pub fn next_needs_filter_recalc(&self, redo: bool) -> bool {
        let entry = if redo { self.undone.last() } else { self.done.last() };
        self.next_is_sort(redo) || entry.is_some_and(|e| e.stamp().recalc_filter_on_undo)
    }

    pub fn next_filter_target_sheet(&self, redo: bool) -> Option<usize> {
        let entry = if redo { self.undone.last()? } else { self.done.last()? };
        match entry {
            Entry::Tx(_, tx) => match &tx.delta {
                crate::tx::TxDelta::Meta(edit)
                    if edit.filter_table.is_some() || edit.is_sheet_filter_edit() =>
                {
                    Some(edit.sheet)
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// 记一步。相同格子在一步里只记第一次（后写的 after 覆盖）
    /// 换站点（进/退协作房间）：历史属于上一个人，清掉
    pub fn set_site(&mut self, site: u32) {
        if site != self.site { self.clear(); }
        self.site = site;
    }

    fn collect_pivot_pool(stack: &[Entry]) -> Vec<std::sync::Arc<crate::pivot_engine::PivotTableModel>> {
        let mut pool = Vec::new();
        // Scan up to the 8 most recent buried CompactPivot entries for `Arc` reuse.
        let mut found = 0usize;
        for entry in stack.iter().rev() {
            if let Entry::CompactPivot(_, cp) = entry {
                for p in cp.pivots_after.iter().chain(&cp.pivots_before) {
                    if !pool.iter().any(|q| std::sync::Arc::ptr_eq(q, p)) {
                        pool.push(std::sync::Arc::clone(p));
                    }
                }
                found += 1;
                if found >= 8 {
                    break;
                }
            }
        }
        pool
    }

    fn compact_top_pivot_in(stack: &mut [Entry]) {
        let Some(last_idx) = stack.len().checked_sub(1) else {
            return;
        };
        let is_pivot = matches!(
            &stack[last_idx],
            Entry::Tx(_, tx) if matches!(tx.delta, crate::tx::TxDelta::Pivot(_))
        );
        if !is_pivot {
            return;
        }
        let reuse_pool = Self::collect_pivot_pool(&stack[..last_idx]);
        let placeholder = Entry::cells(
            next_entry(0),
            Action {
                label: String::new(),
                deltas: Vec::new(),
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            },
            None,
            None,
            None,
        );
        let old = std::mem::replace(&mut stack[last_idx], placeholder);
        if let Entry::Tx(mut stamp, mut tx_action) = old {
            let dummy_delta = crate::tx::TxDelta::DefinedNames {
                before: Vec::new(),
                after: Vec::new(),
            };
            let delta = std::mem::replace(&mut tx_action.delta, dummy_delta);
            if let crate::tx::TxDelta::Pivot(edit) = delta {
                let (compact, compact_bytes) =
                    CompactPivotAction::from_tx_action(*tx_action, *edit, &reuse_pool);
                stamp.payload_bytes = compact_bytes;
                stack[last_idx] = Entry::CompactPivot(stamp, Box::new(compact));
            }
        }
    }

    fn inflate_top_pivot_in(stack: &mut [Entry]) {
        let Some(last_idx) = stack.len().checked_sub(1) else {
            return;
        };
        if !matches!(&stack[last_idx], Entry::CompactPivot(_, _)) {
            return;
        }
        let placeholder = Entry::cells(
            next_entry(0),
            Action {
                label: String::new(),
                deltas: Vec::new(),
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            },
            None,
            None,
            None,
        );
        let old = std::mem::replace(&mut stack[last_idx], placeholder);
        if let Entry::CompactPivot(mut stamp, compact) = old {
            let tx_action = compact.into_tx_action();
            stamp.payload_bytes = Self::tx_delta_bytes_of(&tx_action.delta);
            stack[last_idx] = Entry::Tx(stamp, Box::new(tx_action));
        }
    }

    fn push_done(&mut self, entry: Entry) {
        Self::compact_top_pivot_in(self.done.as_mut_vec());
        self.done.push(entry);
        self.recorded_steps = self.recorded_steps.wrapping_add(1);
    }

    fn push_undone(&mut self, entry: Entry) {
        Self::compact_top_pivot_in(&mut self.undone);
        self.undone.push(entry);
    }

    fn pop_done(&mut self) -> Option<Entry> {
        let popped = self.done.pop()?;
        Self::inflate_top_pivot_in(self.done.as_mut_vec());
        Some(popped)
    }

    fn pop_undone(&mut self) -> Option<Entry> {
        let popped = self.undone.pop()?;
        Self::inflate_top_pivot_in(&mut self.undone);
        Some(popped)
    }

    pub fn push(&mut self, mut action: Action) {
        if action.is_empty() {
            return;
        }
        if action.by_site == 0 {
            action.by_site = self.site;
        }
        if let Some((cow, cow_bytes)) = CowBatchAction::from_action_with_notes(&action, None) {
            self.push_done(Entry::CowBatch(next_entry(cow_bytes), Box::new(cow)));
        } else if let Some((diff, diff_bytes)) = ShapeDiffAction::from_action(&action) {
            self.push_done(Entry::ShapeDiff(next_entry(diff_bytes), Box::new(diff)));
        } else {
            let bytes = action.payload_bytes();
            self.push_done(Entry::cells(next_entry(bytes), action, None, None, None));
        }
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
    }

    /// Push a unified transaction commit into history as `Entry::Tx`.
    ///
    /// Returns `0` without mutating the stack when `commit.delta.is_empty()`
    /// (e.g. a partial cell shift on an untouched band); otherwise returns the
    /// newly assigned non-zero entry ID (`>= 1`).
    pub fn push_tx(&mut self, mut commit: crate::tx::TxCommit) -> u64 {
        if !commit.should_record_undo() {
            return 0;
        }
        if commit.by_site == 0 {
            commit.by_site = self.site;
        }
        if let crate::tx::TxDelta::CowBatch(prepared) = commit.delta {
            let (mut action, bytes) = prepared.into_entry_parts();
            if action.by_site == 0 {
                action.by_site = commit.by_site;
            }
            let stamp = next_entry(bytes);
            let id = stamp.id;
            self.push_done(Entry::CowBatch(stamp, action));
            self.trim_history(HISTORY_PAYLOAD_BUDGET);
            return id;
        }
        if let crate::tx::TxDelta::CellBatch {
            ref deltas,
            ref sheet_ids,
            ref rich,
            ref overwritten_spills,
            ref inherited_before,
            ref vm,
            ref arrays,
        } = commit.delta
            && deltas.len() > COW_BATCH_THRESHOLD
            && let Some((mut cow, mut cow_bytes)) = CowBatchAction::from_tx_cell_batch(
                deltas,
                sheet_ids,
                rich,
                overwritten_spills,
                inherited_before,
                arrays,
                commit.label.clone(),
                commit.focus,
                commit.by_site,
            )
        {
            let retired = commit.changes.meta.retired_spills;
            if !retired.is_empty() {
                let mut by_sheet = std::collections::HashMap::<_, Vec<_>>::new();
                for group in retired {
                    by_sheet
                        .entry(group.sheet)
                        .or_default()
                        .push(SpillShapeChange {
                            anchor: group.anchor,
                            before: Some(group.shape),
                            after: None,
                        });
                }
                let mut attach = |part: &mut CowBatchAction| {
                    if let Some(shapes) = by_sheet.remove(&part.sheet) {
                        cow_bytes = cow_bytes
                            .saturating_add(shapes.capacity() * size_of::<SpillShapeChange>());
                        part.shape_changes = shapes;
                    }
                };
                attach(&mut cow);
                for part in &mut cow.extra_sheets {
                    attach(part);
                }
                debug_assert!(by_sheet.is_empty());
            }
            if !vm.is_empty() {
                cow_bytes = cow_bytes.saturating_add(std::mem::size_of_val(vm.as_slice()));
                cow.notes.get_or_insert_with(NoteUndoEdit::default).vm.clone_from(vm);
            }
            let stamp = next_entry(cow_bytes);
            let id = stamp.id;
            self.push_done(Entry::CowBatch(stamp, Box::new(cow)));
            self.trim_history(HISTORY_PAYLOAD_BUDGET);
            return id;
        }
        // Release Vec doubling slack immediately on retained transaction payloads.
        match &mut commit.delta {
            crate::tx::TxDelta::Pivot(edit) => {
                edit.deltas.shrink_to_fit();
                edit.col_widths.shrink_to_fit();
                edit.linked_charts.shrink_to_fit();
                edit.pivots_before.shrink_to_fit();
                edit.pivots_after.shrink_to_fit();
                edit.inserted_sheets.shrink_to_fit();
                edit.removed_before.shrink_to_fit();
                edit.removed_after.shrink_to_fit();
            }
            crate::tx::TxDelta::CellBatch { deltas, rich, arrays, .. } => {
                if let Some(v) = std::sync::Arc::get_mut(deltas) {
                    v.shrink_to_fit();
                }
                rich.shrink_to_fit();
                arrays.shrink_to_fit();
            }
            crate::tx::TxDelta::DataTable { deltas, rich, .. } => {
                if let Some(v) = std::sync::Arc::get_mut(deltas) {
                    v.shrink_to_fit();
                }
                rich.shrink_to_fit();
            }
            crate::tx::TxDelta::SparseShift { deltas, .. } => {
                if let Some(v) = std::sync::Arc::get_mut(deltas) {
                    v.shrink_to_fit();
                }
            }
            _ => {}
        }
        if let crate::tx::TxDelta::Chart(ref edit) = commit.delta
            && let Some((diff, diff_bytes)) =
                ChartDiffAction::from_edit(commit.label.clone(), commit.focus, commit.by_site, edit)
        {
            let stamp = next_entry(diff_bytes);
            let id = stamp.id;
            self.push_done(Entry::ChartDiff(stamp, Box::new(diff)));
            self.trim_history(HISTORY_PAYLOAD_BUDGET);
            return id;
        }
        let bytes = self.tx_delta_bytes(&commit.delta).saturating_add(
            commit.changes.meta.retired_spills.capacity() * size_of::<crate::tx::RetiredSpill>(),
        );
        if let crate::tx::TxDelta::Structure(history) = &commit.delta {
            self.pending_compaction |= history.is_pending();
        }
        let stamp = next_entry(bytes);
        let id = stamp.id;
        self.push_done(Entry::Tx(
            stamp,
            Box::new(TxAction {
                label: commit.label,
                focus: commit.focus,
                by_site: commit.by_site,
                retired_spills: commit.changes.meta.retired_spills,
                delta: commit.delta,
            }),
        ));
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
        id
    }

    fn tx_delta_bytes(&self, delta: &crate::tx::TxDelta) -> usize {
        Self::tx_delta_bytes_of(delta)
    }

    fn tx_delta_bytes_of(delta: &crate::tx::TxDelta) -> usize {
        use crate::tx::{SheetTabChange, TxDelta};
        match delta {
            TxDelta::SparseShift { deltas, .. } => {
                let mut arcs = ArcHeapCounter::default();
                for d in deltas.iter() {
                    arcs.add_cell_pair(&d.before, &d.after);
                }
                deltas.capacity() * std::mem::size_of::<CellDelta>() + arcs.bytes()
            }
            TxDelta::CellBatch { deltas, rich, overwritten_spills, inherited_before, vm, arrays, .. } => {
                let mut arcs = ArcHeapCounter::default();
                for d in deltas.iter() {
                    arcs.add_cell_pair(&d.before, &d.after);
                }
                let rich_bytes: usize = rich
                    .iter()
                    .map(|rd| {
                        arcs.add_cell_pair(&rd.before_cell, &rd.after_cell);
                        std::mem::size_of::<crate::tx::CellRichDelta>()
                            + estimate_rich_runs_opt_bytes(&rd.before_runs)
                            + estimate_rich_runs_opt_bytes(&rd.after_runs)
                    })
                    .sum();
                let arrays_bytes: usize = arrays
                    .iter()
                    .map(|a| (a.before.len() + a.after.len()) * 32)
                    .sum();
                deltas.capacity() * std::mem::size_of::<CellDelta>()
                    + arcs.bytes()
                    + rich_bytes
                    + arrays_bytes
                    + vm.capacity() * size_of::<VmChange>()
                    + overwritten_spills.capacity() * size_of::<(usize, u32, u32)>()
                    + inherited_before.iter().map(|(_, mask)| mask.payload_bytes()).sum::<usize>()
            }
            TxDelta::CowBatch(prepared) => prepared.payload_bytes(),
            TxDelta::DataTable { deltas, rich, arrays, .. } => {
                let mut arcs = ArcHeapCounter::default();
                for d in deltas.iter() {
                    arcs.add_cell_pair(&d.before, &d.after);
                }
                let rich_bytes: usize = rich
                    .iter()
                    .map(|rd| {
                        arcs.add_cell_pair(&rd.before_cell, &rd.after_cell);
                        std::mem::size_of::<crate::tx::CellRichDelta>()
                            + estimate_rich_runs_opt_bytes(&rd.before_runs)
                            + estimate_rich_runs_opt_bytes(&rd.after_runs)
                    })
                    .sum();
                deltas.capacity() * std::mem::size_of::<CellDelta>()
                    + arcs.bytes()
                    + rich_bytes
                    + (arrays.before.len() + arrays.after.len()) * 32
            }
            TxDelta::Structure(history) => history.initial_bytes,
            TxDelta::RoomPatch { patch, .. } => estimate_tx_patch_bytes(patch),
            TxDelta::SheetTab { change, .. } => match change {
                SheetTabChange::Rename {
                    before,
                    after,
                    references,
                } => before.len() + after.len() + references.payload_bytes(),
                SheetTabChange::Delete {
                    sheet, references, ..
                } => {
                    sheet.as_ref().map_or(0, |s| s.allocated_bytes() + 1024)
                        + references.payload_bytes()
                }
                SheetTabChange::DeleteMany { steps } => steps
                    .iter()
                    .map(|step| {
                        step.sheet.as_ref().map_or(0, |s| s.allocated_bytes() + 1024)
                            + step.references.payload_bytes()
                    })
                    .sum(),
                SheetTabChange::DuplicateMany { steps } => steps
                    .iter()
                    .map(|step| step.removed.as_ref().map_or(0, |s| s.allocated_bytes() + 1024))
                    .sum(),
                SheetTabChange::AppendMany { identities, removed } => {
                    identities.len() * 8 + removed.iter().map(Sheet::allocated_bytes).sum::<usize>()
                }
                SheetTabChange::Replace { other, .. } => other.allocated_bytes() + 1024,
                SheetTabChange::Append { .. }
                | SheetTabChange::Insert { .. }
                | SheetTabChange::Move { .. }
                | SheetTabChange::Visibility { .. } => 0,
            },
            TxDelta::Meta(edit) => {
                128
                    + edit.col_widths.len() * 16
                    + edit.row_heights.len() * 16
                    + edit.hidden_rows_user.len() * 8
                    + edit.hidden_cols.len() * 8
                    + edit.notes.len() * 96
                    + edit.threads.len() * 128
                    + edit.ignored_errors.len() * 12
                    + edit.rich.len() * 64
                    + edit.hyperlinks.len() * 96
                    + edit.kinds.len() * 256
                    + edit.batch_tab_colors.len() * 32
            }
            TxDelta::Chart(edit) => {
                let b_bytes: usize = edit.charts_before.iter().map(chart_heap_bytes).sum();
                let a_bytes: usize = if edit.charts_before.ptr_eq(&edit.charts_after) {
                    0
                } else {
                    edit.charts_after.iter().map(chart_heap_bytes).sum()
                };
                512 + b_bytes + a_bytes
            }
            TxDelta::Canvas(edit) => edit.payload_bytes(),
            TxDelta::Pivot(edit) => {
                let mut arcs = ArcHeapCounter::default();
                for d in &edit.deltas {
                    arcs.add_cell_pair(&d.before, &d.after);
                }
                512
                    + edit.deltas.capacity() * std::mem::size_of::<CellDelta>()
                    + arcs.bytes()
                    + edit
                        .pivots_before
                        .iter()
                        .chain(&edit.pivots_after)
                        .map(crate::pivot_engine::PivotTableModel::heap_bytes)
                        .sum::<usize>()
                    + edit
                        .inserted_sheets
                        .iter()
                        .map(|(_, s)| s.allocated_bytes() + 1024)
                        .sum::<usize>()
                    + edit
                        .removed_before
                        .iter()
                        .chain(&edit.removed_after)
                        .map(|s| std::mem::size_of::<String>() + s.capacity())
                        .sum::<usize>()
                    + edit.relocation.as_ref().map_or(0, |m| {
                        m.references.bytes() + m.annotations.payload_bytes()
                    })
                    + edit.col_widths.capacity() * std::mem::size_of::<(u32, Option<f32>, Option<f32>)>()
                    + edit
                        .linked_charts
                        .iter()
                        .flat_map(|c| c.before.1.iter().chain(&c.after.1))
                        .map(|s| {
                            256 + 8 * (s.vals.len() + s.xv.len() + s.sizes.len())
                                + s.cats.iter().map(|v| 24 + v.len()).sum::<usize>()
                        })
                        .sum::<usize>()
            }
            TxDelta::DefinedNames { before, after } => before
                .iter()
                .chain(after)
                .map(|(n, _, f)| {
                    std::mem::size_of::<(String, Option<usize>, String)>() + n.len() + f.len()
                })
                .sum(),
            TxDelta::Table { patch, .. } => estimate_table_patch_bytes(patch),
            TxDelta::ImageBatch(edit) => edit.payload_bytes(),
            TxDelta::WorkbookSlim(edit) => crate::workbook_slim::slim_undo_payload_bytes(edit),
            TxDelta::CascadeValidation(edit) => edit.payload_bytes(),
            TxDelta::DiagonalHeader(edit) => edit.payload_bytes(),
            TxDelta::BreakLink(edit) => edit.payload_bytes(),
            TxDelta::FileSharing(edit) => edit.payload_bytes(),
        }
    }

    fn push_tx_delta(
        &mut self,
        label: String,
        focus: (usize, u32, u32),
        delta: crate::tx::TxDelta,
    ) -> u64 {
        let structural = delta.is_structural();
        let effects = crate::tx::TxEffects {
            recalc: crate::tx::RecalcScope::Full,
            invalidate_deps: true,
            invalidate_render_caches: true,
            coord_changed: true,
            structural,
            detached_sources: false,
            revision_deltas: Default::default(),
            touched_sheets: Vec::new(),
            new_focus: None,
            external_ref_changes: Vec::new(),
        };
        self.push_tx(crate::tx::TxCommit::from_delta(
            label, focus, delta, effects, self.site,
        ))
    }

    /// One partial shift may span sheets, but it must replay as a single move.
    pub fn push_cell_shift(&mut self, label: &str, mut deltas: Vec<CellDelta>, focus: (usize, u32, u32), sheets: &[Sheet]) {
        if deltas.is_empty() { return; }
        let mut indices: Vec<_> = deltas.chunk_by(|a, b| a.sheet == b.sheet).map(|group| group[0].sheet).collect();
        indices.push(focus.0);
        indices.sort_unstable();
        indices.dedup();
        let sheet_ids = indices.into_iter().map(|idx| (idx, sheets[idx].identity)).collect();
        deltas.shrink_to_fit();
        self.push_tx_delta(
            label.to_owned(),
            focus,
            crate::tx::TxDelta::SparseShift {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids,
                focus_sheet: focus.0,
                manual_ray: None,
            },
        );
    }

    pub fn push_with_arrays(&mut self, mut action: Action, arrays: Option<ArrayEdit>) {
        if action.is_empty() && arrays.is_none() {
            return;
        }
        if action.by_site == 0 {
            action.by_site = self.site;
        }
        let bytes = action.payload_bytes();
        self.push_done(Entry::cells(next_entry(bytes), action, None, arrays, None));
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
    }

    pub fn push_with_notes(&mut self, action: Action, notes: Option<NoteUndoEdit>) {
        self.push_with_move_references(action, notes, MoveReferences::default());
    }

    pub fn push_with_move_references(&mut self, mut action: Action, notes: Option<NoteUndoEdit>, mut refs: MoveReferences) {
        let notes = notes.filter(|n| !n.is_empty());
        if action.is_empty() && notes.is_none() && refs.is_empty() {
            return;
        }
        if action.by_site == 0 {
            action.by_site = self.site;
        }
        // The regular cell history owns the declarations. The reference
        // stamp remains reserved for formula / validation / link rewrites.
        let arrays = std::mem::take(&mut refs.array_edits);
        let before = std::mem::take(&mut refs.inherited_before);
        let mut inherited = Vec::new();
        for (si, mask) in before {
            let mut changes = crate::model::CellJournal::default();
            for d in &action.deltas {
                if d.sheet == si && d.before_style != d.after_style {
                    let key = CellRef::new(d.row, d.col);
                    if mask.contains(&key) {
                        changes.insert(key);
                    }
                }
            }
            if !changes.is_empty() {
                inherited.push((si, changes));
            }
        }
        let inheritance_bytes = inherited.iter().map(|(_, mask)| mask.payload_bytes()).sum::<usize>();
        let array_bytes: usize = arrays.iter().map(|a| (a.before.len() + a.after.len()) * 32).sum();
        if refs.is_empty()
            && arrays.len() <= 1
            && arrays.first().is_none_or(|a| action.deltas.first().is_some_and(|d| d.sheet == a.sheet))
            && let Some((mut cow, cow_bytes)) = CowBatchAction::from_action_with_notes(&action, notes.clone())
        {
            cow.arrays = arrays.into_iter().next();
            // from_action_with_notes requires every delta to be on one sheet.
            if let Some((_, mask)) = inherited.pop() {
                cow.inherited_before = mask;
            }
            self.push_done(Entry::CowBatch(
                next_entry(cow_bytes + array_bytes + inheritance_bytes),
                Box::new(cow),
            ));
        } else if refs.is_empty() && arrays.is_empty() && notes.is_none()
            && let Some((diff, diff_bytes)) = ShapeDiffAction::from_action(&action)
        {
            self.push_done(Entry::ShapeDiff(next_entry(diff_bytes), Box::new(diff)));
        } else {
            let bytes = action.payload_bytes() + notes.as_ref().map_or(0, NoteUndoEdit::payload_bytes) + array_bytes;
            let mut entry = Entry::cells_with_arrays(
                next_entry(bytes + inheritance_bytes),
                action,
                None,
                arrays,
                notes,
            );
            if let Entry::Cells(_, cells) = &mut entry {
                cells.inherited_before = inherited;
            }
            self.push_done(entry);
        }
        if !refs.is_empty() {
            let stamp = self.done.last_mut().unwrap().stamp_mut();
            stamp.payload_bytes += refs.bytes();
            stamp.move_refs = Some(Box::new(refs));
        }
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
    }

    /// Becoming host starts a new ownership history. An undone, unpublished local
    /// image can be proposed as a fresh room edit after an explicit Redo; its old
    /// action cannot directly mutate the shared workbook. Preserve only the leading
    /// contiguous image redos so unrelated edits are never skipped.
    pub fn begin_host_history(&mut self, site: u32) {
        if self.site != 0 || site == 0 {
            self.set_site(site);
            return;
        }
        let keep = self.undone.iter().rev().take_while(|entry|entry.stamp().added_images.is_some()).count();
        let images = self.undone.split_off(self.undone.len() - keep);
        self.set_site(site);
        self.undone = images;
    }

    pub fn pending_local_image_redo(
        &self, wb: &Workbook,
    ) -> Option<Result<(u64, crate::cell_shift_patch::ConditionalPastePatch), &'static str>> {
        let entry = self.undone.last()?;
        let images = entry.stamp().added_images.as_deref()?;
        if !matches!(
            entry,
            Entry::Tx(_, tx) if matches!(tx.delta, crate::tx::TxDelta::CellBatch { .. })
        ) && !matches!(entry, Entry::CowBatch(_, _)) {
            return Some(Err("图片历史记录不完整"));
        }
        if !entry.image_replay_matches(wb, true, &mut |_, _, _, _| true) {
            return Some(Err("原单元格已发生变化，未重做图片"));
        }
        let mut draft = wb.clone();
        entry.stamp().replay_image(&mut draft, true);
        let destination = match entry {
            Entry::Tx(_, tx) => {
                let crate::tx::TxDelta::CellBatch {
                    deltas, overwritten_spills, ..
                } = &tx.delta else { unreachable!() };
                let mut style_changes = Vec::new();
                for d in deltas.iter() {
                    let spill = overwritten_spills.binary_search(&(d.sheet, d.row, d.col)).is_ok();
                    d.replay_with_spill(draft.sheet_mut(d.sheet), true, spill.then_some(false), false, &mut style_changes);
                }
                let mut sheets = deltas.iter().filter(|d| d.after.formula.as_deref()
                    .is_some_and(|f| f.contains("DISPIMG("))).map(|d| d.sheet);
                let Some(dest) = sheets.next() else { return Some(Err("图片历史记录不完整")) };
                if sheets.any(|si| si != dest) {
                    return Some(Err("协作模式无法一次重做多个工作表中的嵌入图片，原修改已保留"));
                }
                dest
            }
            Entry::CowBatch(_, batch) => match batch.replay_onto_draft_for_image_redo(&mut draft) {
                Ok(dest) => dest,
                Err(msg) => return Some(Err(msg)),
            },
            _ => unreachable!(),
        };
        let patch = crate::cell_shift_patch::ConditionalPastePatch::between(wb, &draft, destination, false, false);
        Some(match patch {
            Some(p) if {
                let keys: std::collections::BTreeSet<_> = p.image_assets().map(|(id, _)| id).collect();
                images.keys().all(|id| keys.contains(id))
            } => Ok((entry.id(), p)),
            _ => Err("无法完整同步图片重做，原修改已保留"),
        })
    }

    /// Convert a locally undone insertion to its first authenticated room receipt.
    /// Pending approval leaves history intact, while the next undo uses the same receipt as peers.
    pub fn commit_local_image_redo(&mut self, entry: u64, transaction: u64, patch: std::sync::Arc<crate::tx::TxPatch>, wb: &Workbook) -> bool {
        if self.top_redo_id()!=Some(entry) { return false; }
        self.pop_undone();
        let future=std::mem::take(&mut self.undone);
        self.push_room_tx_patch(transaction,patch,wb);
        if let Some(accepted) = self.done.last_mut() { accepted.stamp_mut().id = entry; }
        self.undone=future;
        self.enforce_budget(HISTORY_PAYLOAD_BUDGET, BudgetAnchor::DoneTop);
        true
    }

    pub fn attach_added_image(&mut self, entry_id: u64, id: String, asset: crate::cell_images::CellImage) {
        self.attach_added_images(entry_id, [(id, asset)].into_iter().collect());
    }

    /// Attach only assets first introduced by this transaction. Sharing an Arc with
    /// the live gallery keeps redo cheap, while still charging the history budget.
    pub fn attach_added_images(&mut self, entry_id: u64, images: crate::cell_images::Assets) {
        if images.is_empty() { return; }
        if let Some(entry) = self.done.last_mut().filter(|entry| entry.id() == entry_id) {
            let stamp = entry.stamp_mut();
            let added = stamp.added_images.get_or_insert_with(Default::default);
            for (id, asset) in images {
                if !added.contains_key(&id) {
                    stamp.payload_bytes += id.len() + asset.data.len() + asset.alt.len() + asset.ext.len();
                    added.insert(id, asset);
                }
            }
            self.trim_history(HISTORY_PAYLOAD_BUDGET);
        }
    }

    /// Resolve the receipt by transaction ID, even if an unrelated edit was
    /// recorded between the room acknowledgement and the next UI poll.
    pub fn room_tx_undo_id(&self, transaction: u64) -> Option<u64> {
        self.done.iter().rev().find_map(|entry| match entry {
            Entry::Tx(stamp, tx) => match &tx.delta {
                crate::tx::TxDelta::RoomPatch { transaction: id, .. } if *id == transaction => Some(stamp.id),
                _ => None,
            },
            _ => None,
        })
    }

    /// Attach automatic row-height changes (e.g. from Wrap Text toggle, multi-line typing, or paste)
    /// to a freshly committed history entry so Undo/Redo reverts both the edit and row heights together.
    pub fn attach_row_heights(
        &mut self,
        entry_id: u64,
        sheet: usize,
        sheet_id: u64,
        changes: Vec<RowHeightChange>,
    ) -> bool {
        if changes.is_empty() {
            return false;
        }
        let Some(entry) = self.done.last_mut() else {
            return false;
        };
        if entry.id() != entry_id {
            return false;
        }
        let mut seen = HashSet::new();
        if changes.iter().any(|ch| {
            ch.row >= crate::sync::MAX_ROWS
                || !seen.insert(ch.row)
                || ch.before.into_iter().chain(ch.after).any(|h| !h.is_finite() || h < 0.0)
        }) {
            return false;
        }
        let stamp = entry.stamp_mut();
        match &mut stamp.row_heights {
            Some(existing) if existing.sheet == sheet && existing.sheet_id == sheet_id => {
                let extra = changes.len() * size_of::<RowHeightChange>();
                for ch in changes {
                    if let Some(prev) = existing.changes.iter_mut().find(|p| p.row == ch.row) {
                        prev.after = ch.after;
                        prev.after_auto = ch.after_auto;
                    } else {
                        existing.changes.push(ch);
                    }
                }
                stamp.payload_bytes += extra;
            }
            Some(_) => return false,
            None => {
                stamp.payload_bytes += size_of::<RowHeightSidecar>()
                    + changes.capacity() * size_of::<RowHeightChange>();
                stamp.row_heights = Some(Box::new(RowHeightSidecar {
                    sheet,
                    sheet_id,
                    changes,
                    hidden_rows_user: Vec::new(),
                }));
            }
        }
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
        true
    }

    /// Attach manual hidden-row (`hidden_rows_user`) permutations (e.g. from Remove Duplicates)
    /// to a freshly committed history entry so Undo/Redo restores both cells and row visibility together.
    pub fn attach_hidden_rows_user(
        &mut self,
        entry_id: u64,
        sheet: usize,
        sheet_id: u64,
        hidden_rows_user: Vec<(u32, bool, bool)>,
    ) -> bool {
        if hidden_rows_user.is_empty() {
            return false;
        }
        let Some(entry) = self.done.last_mut() else {
            return false;
        };
        if entry.id() != entry_id {
            return false;
        }
        let mut seen = HashSet::new();
        if hidden_rows_user
            .iter()
            .any(|&(row, before, after)| row >= crate::sync::MAX_ROWS || before == after || !seen.insert(row))
        {
            return false;
        }
        let stamp = entry.stamp_mut();
        match &mut stamp.row_heights {
            Some(existing) if existing.sheet == sheet && existing.sheet_id == sheet_id => {
                let extra = hidden_rows_user.len() * size_of::<(u32, bool, bool)>();
                for (row, before, after) in hidden_rows_user {
                    if let Some(prev) = existing.hidden_rows_user.iter_mut().find(|p| p.0 == row) {
                        prev.2 = after;
                    } else {
                        existing.hidden_rows_user.push((row, before, after));
                    }
                }
                existing.hidden_rows_user.retain(|&(_, b, a)| b != a);
                stamp.payload_bytes += extra;
            }
            Some(_) => return false,
            None => {
                stamp.payload_bytes += size_of::<RowHeightSidecar>()
                    + hidden_rows_user.capacity() * size_of::<(u32, bool, bool)>();
                stamp.row_heights = Some(Box::new(RowHeightSidecar {
                    sheet,
                    sheet_id,
                    changes: Vec::new(),
                    hidden_rows_user,
                }));
            }
        }
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
        true
    }

    /// Attach changed source-column widths to the freshly recorded paste. A stale
    /// ID, another sheet, or an unrelated history kind must never receive them.
    pub fn attach_column_widths(
        &mut self,
        entry_id: u64,
        sheet: usize,
        widths: Vec<(u32, Option<f32>, Option<f32>)>,
    ) -> bool {
        let Some(Entry::CowBatch(stamp, action)) = self.done.last_mut() else { return false };
        if stamp.id != entry_id || action.sheet != sheet || !action.from_snapshots
            || !action.extra_sheets.is_empty()
            || action.paste_widths.is_some() || !action.excluded.is_empty() || widths.is_empty()
        {
            return false;
        }
        let mut seen = HashSet::new();
        if widths.iter().any(|&(col, before, after)| {
            col >= crate::sync::MAX_COLS || !seen.insert(col)
                || before.into_iter().chain(after).any(|w| !w.is_finite() || w < 0.0)
        }) {
            return false;
        }
        stamp.payload_bytes += size_of::<MetaEdit>()
            + widths.capacity() * size_of::<(u32, Option<f32>, Option<f32>)>();
        action.paste_widths = Some(Box::new(MetaEdit { sheet, col_widths: widths, ..Default::default() }));
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
        true
    }

    pub fn attach_notes_to_last(&mut self, edit: NoteUndoEdit) {
        if edit.is_empty() {
            return;
        }
        let add_bytes = edit.payload_bytes();
        match self.done.last_mut() {
            Some(Entry::Tx(stamp, tx)) if !edit.vm.is_empty() && edit.rich.is_empty()
                && edit.notes.is_empty() && edit.threads.is_empty() && edit.links.is_empty() =>
            {
                let crate::tx::TxDelta::CellBatch { vm, .. } = &mut tx.delta else { return };
                let before = vm.capacity();
                vm.extend(edit.vm);
                stamp.payload_bytes += (vm.capacity() - before) * size_of::<VmChange>();
            }
            Some(Entry::Cells(stamp, cell_entry)) => {
                stamp.payload_bytes += add_bytes;
                match &mut cell_entry.notes {
                    Some(existing) => existing.extend(edit),
                    None => cell_entry.notes = Some(edit),
                }
            }
            Some(Entry::CowBatch(stamp, action)) => {
                stamp.payload_bytes += add_bytes;
                match &mut action.notes {
                    Some(existing) => existing.extend(edit),
                    None => action.notes = Some(edit),
                }
            }
            Some(Entry::NumericSort(stamp, action)) => {
                stamp.payload_bytes += add_bytes;
                match &mut action.notes {
                    Some(existing) => existing.extend(edit),
                    None => action.notes = Some(edit),
                }
            }
            _ => return,
        }
        self.enforce_budget(HISTORY_PAYLOAD_BUDGET, BudgetAnchor::DoneTop);
    }

    /// Register the binding in the same history entry as its imported cells.
    /// Identical formulas can still create a new binding with no cell deltas.
    pub fn record_link_registration(&mut self, prior: Option<u64>, focus: (usize, u32, u32), source: crate::external::Source) {
        if self.top_undo_id() == prior {
            let action = Action {
                label: "从另一张表取数".into(), deltas: Vec::new(), focus, by_site: self.site,
                snap_before: None, snap_after: None, shapes: None, pictures: None, merges: None, refresh_sizes: None,
            };
            self.push_done(Entry::cells(next_entry(0), action, None, None, None));
        }
        let stamp = self.done.last_mut().unwrap().stamp_mut();
        stamp.payload_bytes += size_of::<crate::external::Source>() + source.to_name_text().len();
        stamp.link_source = Some(Box::new(source));
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
    }

    pub fn push_prepared(&mut self, mut prepared: PreparedAction) {
        let arrays = std::mem::take(&mut prepared.3);
        self.push_prepared_inner(prepared, None, None, arrays);
    }

    /// Preserve the identity of matched formula results across history compression.
    pub fn push_prepared_replacement(&mut self, mut prepared: PreparedAction, before: &Workbook) {
        let arrays = std::mem::take(&mut prepared.3);
        self.push_prepared_inner(prepared, Some(before), None, arrays);
    }

    pub fn push_prepared_replacement_with_notes(
        &mut self,
        mut prepared: PreparedAction,
        before: &Workbook,
        notes: Option<NoteUndoEdit>,
    ) {
        let arrays = std::mem::take(&mut prepared.3);
        self.push_prepared_replacement_with_notes_and_arrays(prepared, before, notes, arrays);
    }

    pub fn push_prepared_replacement_with_notes_and_arrays(
        &mut self,
        mut prepared: PreparedAction,
        before: &Workbook,
        notes: Option<NoteUndoEdit>,
        mut arrays: Vec<ArrayEdit>,
    ) {
        arrays.extend(std::mem::take(&mut prepared.3));
        let notes = notes.filter(|n| !n.is_empty());
        let arrays: Vec<ArrayEdit> = arrays
            .into_iter()
            .filter(|a| {
                crate::peer_meta::canonical_legacy_arrays(&a.before)
                    != crate::peer_meta::canonical_legacy_arrays(&a.after)
            })
            .collect();
        if let Some(PrecompressedReplacement {
            mut cow,
            bytes,
            captured_spilled,
        }) = prepared.2.take()
        {
            let spilled_ok = cow.iter_sheets().all(|part| {
                before.sheets.get(part.sheet).is_some_and(|sh| {
                    sh.spilled.is_empty()
                        || captured_spilled
                            .iter()
                            .any(|(si, cap)| *si == part.sheet && cap.ptr_eq(&sh.spilled))
                })
            });
            let notes_ok = !cow.extra_sheets.is_empty()
                || notes.as_ref().is_none_or(|n| {
                    n.notes.iter().all(|&(si, ..)| si == cow.sheet)
                        && n.threads.iter().all(|&(si, ..)| si == cow.sheet)
                });
            let mut arr_sheets = HashSet::new();
            let arrays_ok = arrays.iter().all(|arr| {
                arr_sheets.insert(arr.sheet)
                    && cow.iter_sheets().any(|part| part.sheet == arr.sheet)
            });
            if spilled_ok && notes_ok && arrays_ok {
                // Site and rich text are authoritative only after live access checks.
                cow.set_site_if_zero(self.site);
                let mut arrays_bytes = 0usize;
                for arr in arrays {
                    arrays_bytes = arrays_bytes
                        .saturating_add((arr.before.len() + arr.after.len()) * 32);
                    if cow.sheet == arr.sheet {
                        cow.arrays = Some(arr);
                    } else if let Some(extra) =
                        cow.extra_sheets.iter_mut().find(|e| e.sheet == arr.sheet)
                    {
                        extra.arrays = Some(arr);
                    }
                }
                let notes_bytes = notes.as_ref().map_or(0, NoteUndoEdit::payload_bytes);
                cow.notes = notes;
                let total = bytes.saturating_add(notes_bytes).saturating_add(arrays_bytes);
                self.push_done(Entry::CowBatch(next_entry(total), cow));
                self.trim_history(HISTORY_PAYLOAD_BUDGET);
                // Releasing hundreds of thousands of text references can stall a frame.
                // If spawning fails the closure simply drops its buffer on this thread.
                let _ = std::thread::Builder::new()
                    .name("replace-history-drop".into())
                    .spawn(move || drop(prepared));
                return;
            }
        }
        self.push_prepared_inner(prepared, Some(before), notes, arrays);
    }

    fn push_prepared_inner(
        &mut self,
        PreparedAction(action, bytes, _, mut extra_arrays): PreparedAction,
        before: Option<&Workbook>,
        notes: Option<NoteUndoEdit>,
        mut arrays: Vec<ArrayEdit>,
    ) {
        arrays.append(&mut extra_arrays);
        let notes = notes.filter(|n| !n.is_empty());
        let arrays: Vec<ArrayEdit> = arrays
            .into_iter()
            .filter(|a| {
                crate::peer_meta::canonical_legacy_arrays(&a.before)
                    != crate::peer_meta::canonical_legacy_arrays(&a.after)
            })
            .collect();
        if action.is_empty() && notes.is_none() && arrays.is_empty() {
            return;
        }
        let arrays_bytes: usize = arrays
            .iter()
            .map(|a| (a.before.len() + a.after.len()) * 32)
            .sum();
        // 记下是谁做的：协作时撤销只退自己的
        let mut action = action;
        if action.by_site == 0 {
            action.by_site = self.site;
        }
        let mut offload_action = false;
        if let Some(PrecompressedReplacement {
            mut cow,
            bytes: cow_bytes,
            ..
        }) = CowBatchAction::precompress_from_action(&action, before)
        {
            let notes_ok = !cow.extra_sheets.is_empty()
                || notes.as_ref().is_none_or(|n| {
                    n.notes.iter().all(|&(si, ..)| si == cow.sheet)
                        && n.threads.iter().all(|&(si, ..)| si == cow.sheet)
                });
            let mut arr_sheets = HashSet::new();
            let arrays_ok = arrays.iter().all(|arr| {
                arr_sheets.insert(arr.sheet)
                    && cow.iter_sheets().any(|part| part.sheet == arr.sheet)
            });
            if notes_ok && arrays_ok {
                cow.set_site_if_zero(self.site);
                for arr in arrays {
                    if cow.sheet == arr.sheet {
                        cow.arrays = Some(arr);
                    } else if let Some(extra) =
                        cow.extra_sheets.iter_mut().find(|e| e.sheet == arr.sheet)
                    {
                        extra.arrays = Some(arr);
                    }
                }
                let notes_bytes = notes.as_ref().map_or(0, NoteUndoEdit::payload_bytes);
                cow.notes = notes;
                self.push_done(Entry::CowBatch(
                    next_entry(
                        cow_bytes
                            .saturating_add(notes_bytes)
                            .saturating_add(arrays_bytes),
                    ),
                    cow,
                ));
                offload_action = true;
            } else {
                let total_bytes = bytes
                    + notes.as_ref().map_or(0, NoteUndoEdit::payload_bytes)
                    + arrays_bytes;
                self.push_done(Entry::cells_with_arrays(
                    next_entry(total_bytes),
                    action,
                    None,
                    arrays,
                    notes,
                ));
                self.trim_history(HISTORY_PAYLOAD_BUDGET);
                return;
            }
        } else if notes.is_none()
            && arrays.is_empty()
            && let Some((diff, diff_bytes)) = ShapeDiffAction::from_action(&action)
        {
            self.push_done(Entry::ShapeDiff(next_entry(diff_bytes), Box::new(diff)));
        } else {
            let total_bytes = bytes
                + notes.as_ref().map_or(0, NoteUndoEdit::payload_bytes)
                + arrays_bytes;
            self.push_done(Entry::cells_with_arrays(
                next_entry(total_bytes),
                action,
                None,
                arrays,
                notes,
            ));
            self.trim_history(HISTORY_PAYLOAD_BUDGET);
            return;
        }
        // 新动作让「重做」失效
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
        if offload_action && bytes >= Self::ASYNC_DROP_BYTES {
            let _ = std::thread::Builder::new()
                .name("replace-history-drop".into())
                .spawn(move || drop(action));
        }
    }

    /// Record a large single-sheet batch directly from `before` and `after` CoW `Sheet` snapshots
    /// without constructing a per-cell `Vec<CellDelta>`.
    pub fn push_cow_batch(
        &mut self,
        label: impl Into<String>,
        sheet_idx: usize,
        before: &Sheet,
        after: &Sheet,
        focus: (usize, u32, u32),
    ) {
        self.push_cow_batch_with(label, sheet_idx, before, after, focus, None);
    }

    pub fn push_cow_batch_with(
        &mut self,
        label: impl Into<String>,
        sheet_idx: usize,
        before: &Sheet,
        after: &Sheet,
        focus: (usize, u32, u32),
        refresh_sizes: Option<(Vec<(String, u32, u32)>, Vec<(String, u32, u32)>)>,
    ) {
        if let Some(batch) = PreparedCowBatch::from_sheets_with(
            label,
            sheet_idx,
            before,
            after,
            focus,
            self.site,
            refresh_sizes,
        ) {
            self.push_prepared_cow_batch(batch);
        }
    }

    /// Keep each sheet’s sparse axis defaults and exact style masks in one
    /// history entry. A no-op on the active sheet must not mask a changed sibling.
    pub fn commit_grouped_styles(
        &mut self,
        label: &str,
        before: &[(usize, Sheet)],
        after: &crate::Workbook,
        focus: (usize, u32, u32),
    ) -> Option<(u64, crate::tx::TxEffects)> {
        let mut changed = Vec::new();
        let mut bytes = 0usize;
        let mut parts = Vec::new();
        for (si, sheet) in before {
            if let Some((part, size)) = CowBatchAction::from_sheets_with(
                label.into(),
                *si,
                sheet,
                &after.sheets[*si],
                focus,
                self.site,
                None,
            ) {
                changed.push(*si);
                bytes = bytes.saturating_add(size);
                parts.push(part);
            }
        }
        if !parts.is_empty() {
            let mut action = Box::new(parts.remove(0));
            if !parts.is_empty() {
                bytes =
                    bytes.saturating_add(parts.capacity() * std::mem::size_of::<CowBatchAction>());
                action.extra_sheets = parts;
            }
            self.push_prepared_cow_batch(PreparedCowBatch { action, bytes });
        }
        let id = self.top_undo_id().filter(|_| !changed.is_empty())?;
        let recalc = if after.precision_as_displayed {
            crate::tx::RecalcScope::Full
        } else {
            crate::tx::RecalcScope::None
        };
        let effects = crate::tx::TxEffects {
            invalidate_deps: after.precision_as_displayed,
            recalc,
            touched_sheets: changed,
            ..Default::default()
        };
        Some((id, effects))
    }

    /// Push a `PreparedCowBatch` whose CoW diff and forked-page accounting were built off-thread.
    pub fn push_prepared_cow_batch(&mut self, mut batch: PreparedCowBatch) {
        if batch.action.by_site == 0 {
            batch.action.by_site = self.site;
        }
        self.push_done(Entry::CowBatch(next_entry(batch.bytes), batch.action));
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
    }

    const ASYNC_DROP_BYTES: usize = 512 * 1024;

    fn offload_drop_entries(entries: Vec<Entry>) {
        if entries.is_empty() {
            return;
        }
        let bytes: usize = entries
            .iter()
            .map(|e| e.stamp().payload_bytes)
            .fold(0usize, usize::saturating_add);
        if bytes >= Self::ASYNC_DROP_BYTES {
            let _ = std::thread::Builder::new()
                .name("undo-history-drop".into())
                .spawn(move || drop(entries));
        }
    }

    fn drain_with_offload(stack: &mut Vec<Entry>, count: usize) {
        if count == 0 {
            return;
        }
        let bytes: usize = stack[..count]
            .iter()
            .map(|e| e.stamp().payload_bytes)
            .fold(0usize, usize::saturating_add);
        if bytes >= Self::ASYNC_DROP_BYTES {
            let dropped: Vec<Entry> = stack.drain(..count).collect();
            Self::offload_drop_entries(dropped);
        } else {
            stack.drain(..count);
        }
    }

    /// Keep the newest operation undoable even when one very large edit exceeds the budget.
    fn trim_history(&mut self, budget: usize) {
        if !self.undone.is_empty() {
            let dropped = std::mem::take(&mut self.undone);
            Self::offload_drop_entries(dropped);
        }
        self.settle_compaction(false);
        self.enforce_budget(budget, BudgetAnchor::DoneTop);
    }

    /// The worker releases the raw snapshots as soon as compression finishes.
    /// Apply its exact retained size to the existing history position on the UI thread.
    pub fn poll_compaction(&mut self) -> bool {
        if self.settle_compaction(false) {
            self.enforce_budget(HISTORY_PAYLOAD_BUDGET, BudgetAnchor::DoneTop);
        }
        self.pending_compaction
    }

    fn settle_compaction(&mut self, wait: bool) -> bool {
        if !self.pending_compaction { return false; }
        self.pending_compaction = false;
        let mut completed = false;
        for entry in self.done.iter_mut() {
            if let Entry::Tx(stamp, action) = entry
                && let crate::tx::TxDelta::Structure(history) = &mut action.delta
            {
                if let Some(bytes) = history.settle(wait) {
                    stamp.payload_bytes = bytes;
                    completed = true;
                }
                self.pending_compaction |= history.is_pending();
            }
        }
        completed
    }

    fn settle_before_replay(&mut self, anchor: BudgetAnchor) {
        // Complete accounting before moving entries across the undo/redo boundary.
        if self.settle_compaction(true) {
            self.enforce_budget(HISTORY_PAYLOAD_BUDGET, anchor);
        }
    }

    /// Retained bytes across undo, redo and a temporarily held redo branch.
    pub fn total_payload_bytes(&self) -> usize {
        let held = self
            .pending_local_redo
            .as_ref()
            .map_or(0, |p| p.bytes.min(usize::MAX as u128) as usize);
        self.done
            .iter()
            .chain(&self.undone)
            .fold(held, |acc, e| acc.saturating_add(e.stamp().payload_bytes))
    }

    /// Enforce entry-count `limit` and combined `done_bytes + undone_bytes <= budget`.
    /// Evicts oldest `done[0]` / furthest `undone[0]` first while preserving both active
    /// stack tops (`done.last()` / `undone.last()`) whenever possible, and always retains
    /// the single active `anchor` entry even if that one operation exceeds `budget`.
    fn enforce_budget(&mut self, budget: usize, anchor: BudgetAnchor) {
        let limit = if self.limit == 0 { 200 } else { self.limit };
        if self.done.len() > limit {
            let excess = self.done.len() - limit;
            Self::drain_with_offload(self.done.as_mut_vec(), excess);
        }
        if self.undone.len() > limit {
            let excess = self.undone.len() - limit;
            Self::drain_with_offload(&mut self.undone, excess);
        }
        let mut total: u128 = self
            .done
            .iter()
            .chain(&self.undone)
            .map(|e| u128::from(e.stamp().payload_bytes as u64))
            .sum();
        let cap = u128::from(budget as u64);
        // History limits still win. A provisional redo branch may not
        // displace current history or survive an accounting overflow.
        if self.pending_local_redo.as_ref().is_some_and(|old| {
            old.entries.len().saturating_add(self.undone.len()) > limit
                || (total > 0 && total.saturating_add(old.bytes) > cap)
        }) {
            self.discard_pending_local_redo();
        }
        if total <= cap {
            return;
        }
        let mut drop_done = 0usize;
        let mut drop_undone = 0usize;
        while total > cap {
            let done_rem = self.done.len() - drop_done;
            let undone_rem = self.undone.len() - drop_undone;
            match anchor {
                BudgetAnchor::DoneTop => {
                    if undone_rem > 1 {
                        total -= u128::from(self.undone[drop_undone].stamp().payload_bytes as u64);
                        drop_undone += 1;
                    } else if done_rem > 1 {
                        total -= u128::from(self.done[drop_done].stamp().payload_bytes as u64);
                        drop_done += 1;
                    } else if done_rem == 1 && undone_rem == 1 {
                        drop_undone += 1;
                        break;
                    } else {
                        break;
                    }
                }
                BudgetAnchor::UndoneTop => {
                    if done_rem > 1 {
                        total -= u128::from(self.done[drop_done].stamp().payload_bytes as u64);
                        drop_done += 1;
                    } else if undone_rem > 1 {
                        total -= u128::from(self.undone[drop_undone].stamp().payload_bytes as u64);
                        drop_undone += 1;
                    } else if done_rem == 1 && undone_rem == 1 {
                        drop_done += 1;
                        break;
                    } else {
                        break;
                    }
                }
            }
        }
        if drop_done > 0 {
            Self::drain_with_offload(self.done.as_mut_vec(), drop_done);
        }
        if drop_undone > 0 {
            Self::drain_with_offload(&mut self.undone, drop_undone);
        }
    }

    fn commit_undo_entry(&mut self, entry: Option<Entry>) {
        let anchor = if let Some(e) = entry {
            self.push_undone(e);
            BudgetAnchor::UndoneTop
        } else {
            BudgetAnchor::DoneTop
        };
        self.enforce_budget(HISTORY_PAYLOAD_BUDGET, anchor);
    }

    fn commit_redo_entry(&mut self, entry: Option<Entry>) {
        let anchor = if let Some(e) = entry {
            self.push_done(e);
            BudgetAnchor::DoneTop
        } else {
            BudgetAnchor::UndoneTop
        };
        self.enforce_budget(HISTORY_PAYLOAD_BUDGET, anchor);
    }

    pub fn can_undo(&self) -> bool {
        !self.done.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.undone.is_empty()
    }

    /// 当前撤销栈顶条目的全局唯一 ID（用于审计未提交结构/格式事件与 Ctrl+Z/Ctrl+Y 精确同步）
    pub fn top_undo_id(&self) -> Option<u64> {
        self.done.last().map(Entry::id)
    }

    /// If the latest committed undo entry is a `WorkbookSlim` transaction, return its summary.
    pub fn last_workbook_slim_summary(
        &self,
    ) -> Option<crate::workbook_slim::SlimExecutionSummary> {
        let Entry::Tx(_, tx) = self.done.last()? else {
            return None;
        };
        match &tx.delta {
            crate::tx::TxDelta::WorkbookSlim(u) => Some(u.summary.clone()),
            _ => None,
        }
    }

    /// Local object history can replace the layer order without changing the number of
    /// shapes or pictures. Only snapshot the affected selection for those entries.
    pub fn next_canvas_layers(&self, redo: bool, sheet: usize) -> (bool, bool) {
        match if redo { self.undone.last() } else { self.done.last() } {
            Some(Entry::ShapeDiff(_, diff)) => (diff.sheet == sheet, false),
            Some(Entry::Cells(_, cells)) => (
                cells.action.shapes.as_ref().is_some_and(|s| s.sheet == sheet),
                cells.action.pictures.as_ref().is_some_and(|s| s.sheet == sheet),
            ),
            _ => (false, false),
        }
    }

    /// Returns true if the next undo (`redo == false`) or redo (`redo == true`) entry
    /// mutates workbook picture/cell-image payloads and should invalidate GPU image caches.
    pub fn next_touches_media(&self, redo: bool) -> bool {
        let stack: &[Entry] = if redo { &self.undone } else { &self.done };
        let Some(top) = stack.last() else {
            return false;
        };
        let is_media = |entry: &Entry| {
            matches!(
                entry,
                Entry::Tx(_, tx)
                    if matches!(
                        tx.delta,
                        crate::tx::TxDelta::WorkbookSlim(_) | crate::tx::TxDelta::ImageBatch(_)
                    )
            )
        };
        let gid = top.stamp().group_id;
        if gid == 0 {
            return is_media(top);
        }
        stack
            .iter()
            .rev()
            .take_while(|e| e.stamp().group_id == gid)
            .any(is_media)
    }

    /// If the top undo entry is a CoW batch with at most `max_keys` cell changes,
    /// returns the changed `(sheet, row, col)` keys (empty vec if only non-cell metadata/styles
    /// changed). Returns `None` if the top entry is not a CoW batch or exceeds `max_keys`.
    pub fn top_cow_batch_recalc_keys(&self, max_keys: usize) -> Option<Vec<(usize, u32, u32)>> {
        let Entry::CowBatch(_, action) = self.done.last()? else {
            return None;
        };
        let total: usize = action.iter_sheets().map(|part| part.cell_mask.len()).sum();
        if total > max_keys {
            return None;
        }
        let mut keys = Vec::with_capacity(total);
        for part in action.iter_sheets() {
            let si = part.sheet;
            keys.extend(part.cell_mask.iter().map(|k| (si, k.row, k.col)));
        }
        Some(keys)
    }

    /// 当前重做栈顶条目的全局唯一 ID
    pub fn top_redo_id(&self) -> Option<u64> {
        self.undone.last().map(Entry::id)
    }

    pub fn push_meta(
        &mut self,
        label: impl Into<String>,
        focus: (usize, u32, u32),
        edit: MetaEdit,
    ) {
        self.push_tx(crate::tx::TxCommit::from_meta(label, focus, edit));
    }

    pub fn push_pivot_edit(
        &mut self,
        label: impl Into<String>,
        focus: (usize, u32, u32),
        edit: PivotUndoEdit,
    ) {
        self.push_tx(crate::tx::TxCommit::from_pivot(label, focus, edit));
    }

    /// 把跨表联动改写的 `CellDelta` 合并到最近一条 `Entry::Cells` 撤销记录中，
    /// 让移动单元格及其跨表公式同步改写成为单步原子 Undo。
    pub fn extend_last_deltas(&mut self, extra: Vec<CellDelta>) {
        if extra.is_empty() {
            return;
        }
        if let Some(Entry::Cells(stamp, cell_entry)) = self.done.last_mut() {
            let action = &mut cell_entry.action;
            let mut arcs = ArcHeapCounter::default();
            for d in &extra {
                arcs.add_cell_pair(&d.before, &d.after);
            }
            let add_bytes = extra.len() * std::mem::size_of::<CellDelta>() + arcs.bytes();
            stamp.payload_bytes = stamp.payload_bytes.saturating_add(add_bytes);
            action.deltas.extend(extra);
            self.enforce_budget(HISTORY_PAYLOAD_BUDGET, BudgetAnchor::DoneTop);
        }
    }

    pub fn undo_labels(&self, limit: usize) -> Vec<String> {
        self.done
            .iter()
            .rev()
            .take(limit)
            .map(|e| e.label().to_string())
            .collect()
    }

    /// A peer's last value write says nothing about ownership of a later format edit.
    /// Only exclude genuinely style-only coordinates: a same-value spill overwrite,
    /// declaration change or rich-text edit still needs the normal input guard.
    pub fn next_style_only_cells(&self, redo: bool) -> ReplayStyles {
        let entry = if redo { self.undone.last() } else { self.done.last() };
        let mut result = ReplayStyles::default();
        let Some(entry) = entry else { return result };
        if entry.stamp().move_refs.is_some() {
            return result;
        }
        let (deltas, rich, spills): (&[CellDelta], &[crate::tx::CellRichDelta], &[_]) = match entry {
            Entry::Tx(_, tx) => match &tx.delta {
                crate::tx::TxDelta::CellBatch { deltas, rich, overwritten_spills, arrays, .. }
                    if arrays.is_empty() =>
                {
                    (deltas, rich, overwritten_spills)
                }
                _ => return result,
            },
            Entry::Cells(_, c)
                if c.permutation.is_none()
                    && c.arrays.is_empty()
                    && c.notes.is_none()
                    && c.action.merges.is_none()
                    && c.action.snap_before.is_none()
                    && c.action.snap_after.is_none()
                    && c.action.pictures.is_none()
                    && c.action.shapes.is_none()
                    && c.action.refresh_sizes.is_none() =>
            {
                (&c.action.deltas, &[], &[])
            }
            Entry::CowBatch(_, a) if a.permutation.is_none() && a.merges.is_none()
                && a.notes.is_none() && a.dv.is_none() && a.cf.is_none()
                && a.iter_sheets().all(|p| p.arrays.is_none()) => {
                // Keep page bitmaps shared even for a million-cell format action.
                for part in a.iter_sheets() {
                    if !part.style_mask.is_empty() {
                        result.styles.insert(part.sheet, part.style_mask.clone());
                    }
                    if !part.cell_mask.is_empty() || !part.cell_rich.is_empty() {
                        let mut inputs = part.cell_mask.clone();
                        for rd in &part.cell_rich {
                            inputs.insert(CellRef::new(rd.row, rd.col));
                        }
                        result.inputs.insert(part.sheet, inputs);
                    }
                }
                return result;
            }
            _ => return result,
        };
        for d in deltas {
            if d.before_style != d.after_style && !crate::tx::delta_changes_input(
                d, spills.binary_search(&(d.sheet, d.row, d.col)).is_ok(),
            ) {
                result.styles.entry(d.sheet).or_default().insert(CellRef::new(d.row, d.col));
            }
        }
        for rd in rich {
            if let Some(keys) = result.styles.get_mut(&rd.sheet) {
                keys.remove(&CellRef::new(rd.row, rd.col));
            }
        }
        result
    }

    pub fn next_is_cell_shift(&self, redo: bool) -> bool {
        matches!(
            if redo { self.undone.last() } else { self.done.last() },
            Some(Entry::Tx(_, tx)) if matches!(tx.delta, crate::tx::TxDelta::SparseShift { .. })
        )
    }

    pub fn next_is_pivot(&self, redo: bool) -> bool {
        matches!(
            if redo { self.undone.last() } else { self.done.last() },
            Some(Entry::Tx(_, tx)) if matches!(tx.delta, crate::tx::TxDelta::Pivot(_))
        )
    }

    pub fn peek_pivot_undo(&self, redo: bool) -> Option<(&str, &PivotUndoEdit)> {
        let entry = if redo { self.undone.last() } else { self.done.last() };
        match entry? {
            Entry::Tx(_, tx) => match &tx.delta {
                crate::tx::TxDelta::Pivot(edit) => Some((tx.label.as_str(), edit)),
                _ => None,
            },
            _ => None,
        }
    }

    /// Room history advances only after the host commits a replay of this exact transaction.
    pub fn push_room_cell_shift(&mut self, transaction: u64, patch: std::sync::Arc<crate::cell_shift_patch::CellShiftPatch>, wb: &Workbook) {
        let tx_patch = std::sync::Arc::new(crate::tx::TxPatch::from_cell_shift((*patch).clone()));
        self.push_room_tx_patch(transaction, tx_patch, wb);
    }

    /// Push a generalized collaborative `TxPatch` into unified `Entry::Tx` room history.
    pub fn push_room_tx_patch(
        &mut self,
        transaction: u64,
        patch: std::sync::Arc<crate::tx::TxPatch>,
        wb: &Workbook,
    ) -> u64 {
        let sheet_ids = patch
            .referenced_sheets()
            .into_iter()
            .filter_map(|i| wb.sheets.get(i).map(|s| (i, s.identity)))
            .collect();
        let label = patch.label().to_owned();
        let focus = match &*patch {
            crate::tx::TxPatch::CellShift(p) => (p.target_sheet(), p.rect.0, p.rect.1),
            crate::tx::TxPatch::AxisPermute(p) => {
                if p.horizontal {
                    (p.sheet, 0, p.at)
                } else {
                    (p.sheet, p.at, 0)
                }
            }
            crate::tx::TxPatch::ConditionalPaste(p) => p.cells.iter().find(|c|c.sheet==p.destination)
                .map_or((p.destination,0,0),|c|(c.sheet,c.row,c.col)),
            crate::tx::TxPatch::DefinedNames(p) => (p.target_sheet(), 0, 0),
            crate::tx::TxPatch::SheetTab(p) => (p.target_sheet(), 0, 0),
            crate::tx::TxPatch::CanvasObjects(p) => p
                .cell_coords()
                .first()
                .copied()
                .unwrap_or((p.target_sheet(), 0, 0)),
            crate::tx::TxPatch::Table(p) => (p.target_sheet(), p.affected_range.0, p.affected_range.1),
            crate::tx::TxPatch::DeleteRowIntervals(p) => (p.target_sheet(), p.min_start_row(), 0),
            crate::tx::TxPatch::AxisStructural(p) => match p.op() {
                crate::structural::Structural::InsertRows { at, .. }
                | crate::structural::Structural::DeleteRows { at, .. } => (p.target_sheet(), *at, 0),
                crate::structural::Structural::InsertCols { at, .. }
                | crate::structural::Structural::DeleteCols { at, .. } => (p.target_sheet(), 0, *at),
            },
            crate::tx::TxPatch::Subtotal(p) => {
                let r = p.intent.region();
                (p.target_sheet(), r.0, r.1)
            }
            crate::tx::TxPatch::DeleteBandRows(p) => {
                let (row, col) = p.first_cell();
                (p.target_sheet(), row, col)
            }
        };
        self.push_tx_delta(
            label,
            focus,
            crate::tx::TxDelta::RoomPatch {
                transaction,
                patch,
                sheet_ids,
                ownership_conflict: false,
            },
        )
    }

    pub fn next_room_cell_shift(&self, redo: bool) -> Option<(u64, std::sync::Arc<crate::cell_shift_patch::CellShiftPatch>)> {
        let (tx, patch) = self.next_room_tx_patch(redo)?;
        let cs = patch.as_cell_shift()?;
        Some((tx, std::sync::Arc::new(cs.clone())))
    }

    pub fn peek_room_cell_shift(&self, redo: bool) -> Option<(u64, std::sync::Arc<crate::cell_shift_patch::CellShiftPatch>)> {
        self.next_room_cell_shift(redo)
    }

    pub fn next_room_tx_patch(&self, redo: bool) -> Option<(u64, std::sync::Arc<crate::tx::TxPatch>)> {
        let entry = if redo { self.undone.last() } else { self.done.last() };
        let Entry::Tx(_, tx) = entry? else {
            return None;
        };
        let crate::tx::TxDelta::RoomPatch { transaction, patch, .. } = &tx.delta else {
            return None;
        };
        Some((*transaction, patch.clone()))
    }

    pub fn peek_room_tx_patch(&self, redo: bool) -> Option<(u64, std::sync::Arc<crate::tx::TxPatch>)> {
        self.next_room_tx_patch(redo)
    }

    pub fn room_shift_history_matches(&self, wb: &Workbook, redo: bool, offline: bool) -> bool {
        let entry = if redo { self.undone.last() } else { self.done.last() };
        let Some(Entry::Tx(_, tx)) = entry else {
            return false;
        };
        let crate::tx::TxDelta::RoomPatch {
            patch,
            sheet_ids,
            ownership_conflict,
            ..
        } = &tx.delta else {
            return false;
        };
        (!offline || !*ownership_conflict)
            && if matches!(
                &**patch,
                crate::tx::TxPatch::SheetTab(_) | crate::tx::TxPatch::DeleteRowIntervals(_)
            ) {
                patch.matches(wb, redo)
            } else if matches!(
                &**patch,
                crate::tx::TxPatch::CanvasObjects(_)
                    | crate::tx::TxPatch::Table(_)
                    | crate::tx::TxPatch::AxisStructural(_)
                    | crate::tx::TxPatch::Subtotal(_)
                    | crate::tx::TxPatch::DeleteBandRows(_)
            ) {
                sheet_ids
                    .iter()
                    .all(|&(i, id)| wb.sheets.get(i).is_some_and(|s| s.identity == id))
                    && patch.matches(wb, redo)
            } else {
                sheet_ids
                    .iter()
                    .all(|&(i, id)| wb.sheets.get(i).is_some_and(|s| s.identity == id))
            }
    }

    /// The replica's authorship map is discarded on leaving a room. Keep the
    /// conflict decision with its local history, including same-value writes.
    pub fn preserve_room_shift_ownership(&mut self, peer: &crate::sync::Peer) {
        for entry in self.done.iter_mut().chain(&mut self.undone) {
            if let Entry::Tx(_, action) = entry
                && let crate::tx::TxDelta::RoomPatch {
                    patch,
                    ownership_conflict,
                    ..
                } = &mut action.delta
            {
                if let Some(cs) = patch.as_cell_shift() {
                    let site = action.by_site;
                    *ownership_conflict = cs.cells.iter().any(|c| {
                        peer.cells
                            .get(&(c.sheet, c.row, c.col))
                            .is_some_and(|op| op.site != site)
                    });
                } else if let Some(co) = patch.as_canvas_objects()
                    && let coords = co.cell_coords()
                    && !coords.is_empty()
                {
                    let site = action.by_site;
                    *ownership_conflict = coords
                        .iter()
                        .any(|coord| peer.cells.get(coord).is_some_and(|op| op.site != site));
                } else if let Some(tb) = patch.as_table() {
                    let site = action.by_site;
                    *ownership_conflict = tb.cells().iter().any(|c| {
                        peer.cells
                            .get(&(c.sheet, c.row, c.col))
                            .is_some_and(|op| op.site != site)
                    });
                } else if let Some(ax) = patch.as_axis_structural() {
                    let site = action.by_site;
                    *ownership_conflict = ax.affected_band_cells_for_undo_lww().iter().any(|coord| {
                        peer.cells
                            .get(coord)
                            .is_some_and(|op| op.site != site)
                    }) || peer.cells.iter().any(|(&(s, r, c), op)| {
                        ax.in_inserted_slice(s, r, c) && op.site != site
                    });
                } else if let Some(sub) = patch.as_subtotal() {
                    let site = action.by_site;
                    *ownership_conflict = sub.written_cells.iter().filter(|c| c.changes_input).any(|c| {
                        peer.cells
                            .get(&(c.sheet, c.row, c.col))
                            .is_some_and(|op| op.site != site)
                    }) || peer.cells.iter().any(|(&(s, r, _), op)| {
                        sub.in_inserted_rows(s, r) && op.site != site
                    });
                }
            }
        }
    }

    pub fn confirm_room_cell_shift(&mut self, transaction: u64, redo: bool) -> bool {
        self.confirm_room_tx_patch(transaction, redo)
    }

    pub fn confirm_room_tx_patch(&mut self, transaction: u64, redo: bool) -> bool {
        let (from, to) = if redo {
            (&mut self.undone, self.done.as_mut_vec())
        } else {
            (self.done.as_mut_vec(), &mut self.undone)
        };
        if !matches!(
            from.last(),
            Some(Entry::Tx(_, tx)) if matches!(tx.delta, crate::tx::TxDelta::RoomPatch { transaction: tx_id, .. } if tx_id == transaction)
        ) {
            return false;
        }
        let popped = from.pop().expect("verified history entry");
        Self::inflate_top_pivot_in(from);
        Self::compact_top_pivot_in(to);
        to.push(popped);
        self.enforce_budget(
            HISTORY_PAYLOAD_BUDGET,
            if redo { BudgetAnchor::DoneTop } else { BudgetAnchor::UndoneTop },
        );
        true
    }

    pub fn redo_labels(&self, limit: usize) -> Vec<String> {
        self.undone
            .iter()
            .rev()
            .take(limit)
            .map(|e| e.label().to_string())
            .collect()
    }

    pub fn undo_label(&self) -> Option<&str> {
        self.done.last().map(Entry::label)
    }

    pub fn redo_label(&self) -> Option<&str> {
        self.undone.last().map(Entry::label)
    }

    pub fn depth(&self) -> (usize, usize) {
        (self.done.len(), self.undone.len())
    }

    /// Monotonic revision token for the `done` stack plus active collaboration `site`.
    /// Any mutation to `done` advances the revision, letting UI caches memoize `can_group_undo`.
    #[inline]
    pub fn done_revision(&self) -> (u64, u32) {
        (self.done.rev(), self.site)
    }

    /// Mark a synchronous edit so its undo records can be identified even if
    /// the history limit evicts old records or another workbook is activated.
    ///
    /// Entry ids are shared by every open workbook, so this value also moves when another
    /// workbook records a step. Only pass it to `ids_since` and the like. To find out whether
    /// this workbook changed, compare [`Self::recorded_steps`].
    pub fn checkpoint(&self) -> u64 {
        NEXT_ENTRY.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Advances whenever this stack records or redoes a step, and never because of another
    /// workbook, history trimming or compaction.
    pub fn recorded_steps(&self) -> u64 {
        self.recorded_steps
    }

    /// `checkpoint` 之后新增动作的概况，供操作记录使用。没有新动作时只比较栈顶编号。
    pub fn steps_since(&self, checkpoint: u64) -> Vec<StepInfo> {
        let fresh = self.done.iter().rev().take_while(|e| e.id() >= checkpoint).count();
        self.done[self.done.len() - fresh..].iter().map(Entry::step_info).collect()
    }

    /// 仍在撤销或重做栈中的某一步的概况。
    pub fn step_info(&self, id: u64) -> Option<StepInfo> {
        self.undone
            .iter()
            .rev()
            .chain(self.done.iter().rev())
            .find(|e| e.id() == id)
            .map(Entry::step_info)
    }

    pub fn ids_since(&self, checkpoint: u64) -> Vec<u64> {
        self.done.iter().map(Entry::id).filter(|id| *id >= checkpoint).collect()
    }

    /// Tag all entries created since `checkpoint` with a shared non-zero group ID
    /// when 2 or more entries were recorded, so offline `Ctrl+Z` / `Ctrl+Y` steps
    /// the entire multi-category commit atomically while preserving individual IDs.
    pub fn tag_group_since(&mut self, checkpoint: u64) -> Option<u32> {
        let count = self.done.iter().filter(|e| e.id() >= checkpoint).count();
        if count < 2 {
            return None;
        }
        let gid = next_group_id_raw();
        for entry in self.done.as_mut_vec().iter_mut() {
            if entry.id() >= checkpoint {
                entry.stamp_mut().group_id = gid;
            }
        }
        Some(gid)
    }

    /// Tag the specified entry IDs currently on the undo stack with a shared non-zero
    /// group ID when 2 or more matching entries exist.
    pub fn tag_group_ids(&mut self, ids: &[u64]) -> Option<u32> {
        if ids.len() < 2 {
            return None;
        }
        let wanted: HashSet<u64> = ids.iter().copied().collect();
        let count = self.done.iter().filter(|e| wanted.contains(&e.id())).count();
        if count < 2 {
            return None;
        }
        let gid = next_group_id_raw();
        for entry in self.done.as_mut_vec().iter_mut() {
            if wanted.contains(&entry.id()) {
                entry.stamp_mut().group_id = gid;
            }
        }
        Some(gid)
    }

    /// Return the non-zero group ID of the top entry on the undo (`redo == false`)
    /// or redo (`redo == true`) stack, if it belongs to a multi-entry atomic group.
    pub fn next_group_id(&self, redo: bool) -> Option<u32> {
        let top = if redo {
            self.undone.last()
        } else {
            self.done.last()
        };
        top.and_then(|e| {
            let gid = e.stamp().group_id;
            (gid != 0).then_some(gid)
        })
    }

    /// Remove specific aborted entry IDs from the redo stack (e.g. after internal
    /// rollback of a failed compound commit) so `Ctrl+Y` cannot resurrect them.
    pub fn discard_redo_entries_by_ids(&mut self, ids: &[u64]) {
        if ids.is_empty() || self.undone.is_empty() {
            return;
        }
        let wanted: HashSet<u64> = ids.iter().copied().collect();
        let before = self.undone.len();
        self.undone.retain(|e| !wanted.contains(&e.id()));
        if self.undone.len() != before {
            Self::inflate_top_pivot_in(&mut self.undone);
        }
    }

    /// Read-only check mirroring `prepare_group_undo`: returns `true` iff every id in `ids`
    /// is still present on the undo stack and commutes with every newer unselected action.
    pub fn can_group_undo(&self, ids: &[u64]) -> bool {
        let Some(first) = ids.first().and_then(|id| self.done.iter().position(|e| e.id() == *id)) else {
            return false;
        };
        let wanted: HashSet<_> = ids.iter().copied().collect();
        let suffix = &self.done[first..];
        let mut later_cells = HashSet::new();
        let mut has_later_edit = false;
        let mut structural_barrier = false;
        let mut found = 0;
        for entry in suffix.iter().rev() {
            if wanted.contains(&entry.id()) {
                found += 1;
                if self.site != 0 && entry.by_site() != 0 && self.site != entry.by_site() {
                    return false;
                }
                if has_later_edit && (structural_barrier || entry.simple_cells().is_none_or(|mut keys|
                    keys.any(|key| later_cells.contains(&key)))) {
                    return false;
                }
            } else {
                has_later_edit = true;
                if !structural_barrier {
                    match entry.simple_cells() {
                        Some(keys) => later_cells.extend(keys),
                        None => structural_barrier = true,
                    }
                }
            }
        }
        found == ids.len()
    }

    /// Move a complete group to the top only if it commutes with every newer
    /// unselected action. A structural edit or an overlapping cell is a barrier.
    pub fn prepare_group_undo(&mut self, ids: &[u64]) -> bool {
        if !self.can_group_undo(ids) {
            return false;
        }
        let Some(first) = ids.first().and_then(|id| self.done.iter().position(|e| e.id() == *id)) else {
            return false;
        };
        let wanted: HashSet<_> = ids.iter().copied().collect();
        self.done[first..].sort_by_key(|entry| wanted.contains(&entry.id()));
        Self::inflate_top_pivot_in(self.done.as_mut_vec());
        self.enforce_budget(HISTORY_PAYLOAD_BUDGET, BudgetAnchor::DoneTop);
        true
    }

    pub fn track_sort(&mut self, first_ts: u64, replay: Option<bool>) {
        match replay {
            None => if let Some(entry) = self.done.last_mut() { entry.stamp_mut().sort_created = Some(first_ts); },
            Some(redo) => {
                let (from, to): (&[Entry], &mut [Entry]) = if redo {
                    (&self.undone, &mut *self.done)
                } else {
                    (&self.done, &mut self.undone)
                };
                if let Some(entry) = to.last_mut() {
                    entry.stamp_mut().sort_replay = Some((first_ts,redo,from.last().map(Entry::id)));
                }
            }
        }
    }

    pub fn reject_sort(&mut self, first_ts: u64) {
        let mut modified_anchor = None;
        for (anchor, stack) in [
            (BudgetAnchor::DoneTop, self.done.as_mut_vec()),
            (BudgetAnchor::UndoneTop, &mut self.undone),
        ] {
            if let Some(i) = stack.iter().position(|e| e.stamp().sort_created == Some(first_ts)) {
                stack.remove(i);
                Self::inflate_top_pivot_in(stack);
                modified_anchor = Some(anchor);
                break;
            }
        }
        if let Some(anchor) = modified_anchor {
            self.enforce_budget(HISTORY_PAYLOAD_BUDGET, anchor);
            return;
        }
        for redo in [false,true] {
            let (from, to) = if redo {
                (self.done.as_mut_vec(), &mut self.undone)
            } else {
                (&mut self.undone, self.done.as_mut_vec())
            };
            if let Some(index) = from.iter().position(|e| e.stamp().sort_replay.is_some_and(|(ts,r,_)| ts == first_ts && r == redo)) {
                let mut entry = from.remove(index);
                Self::inflate_top_pivot_in(from);
                let (_,_,previous) = entry.stamp_mut().sort_replay.take().unwrap();
                let at = previous.and_then(|id| to.iter().position(|e| e.id()==id)).map_or(0, |i| i+1);
                if at == to.len() {
                    Self::compact_top_pivot_in(to);
                }
                to.insert(at,entry);
                Self::inflate_top_pivot_in(to);
                self.enforce_budget(
                    HISTORY_PAYLOAD_BUDGET,
                    if redo { BudgetAnchor::UndoneTop } else { BudgetAnchor::DoneTop },
                );
                return;
            }
        }
    }

    /// Called immediately after recording the nonempty cell action for a sort.
    pub fn tag_sorted_cells(&mut self, order: crate::data_tools::LinePermutation) {
        match self.done.last_mut() {
            Some(Entry::Cells(stamp, cell_entry)) => {
                stamp.payload_bytes += order.2.capacity() * size_of::<u32>();
                cell_entry.permutation = Some(order);
                self.trim_history(HISTORY_PAYLOAD_BUDGET);
            }
            Some(Entry::CowBatch(stamp, action)) if action.extra_sheets.is_empty() => {
                stamp.payload_bytes += order.2.capacity() * size_of::<u32>();
                action.permutation = Some(order);
                self.trim_history(HISTORY_PAYLOAD_BUDGET);
            }
            _ => {}
        }
    }

    /// Check a collaborative undo before applying any cell or metadata in the entry.
    pub fn next_thread_sync_error(&self, redo: bool, supports_changes: bool) -> Option<&'static str> {
        let check = |before: &Option<crate::notes::ThreadedComment>, after: &Option<crate::notes::ThreadedComment>| {
            if !supports_changes { Some("此操作会更改批注会话，请先升级协作宿主再重试") }
            else if !crate::sync::thread_snapshots_fit(before.iter().chain(after)) { Some("批注会话过长，本次更改超出协作同步上限") }
            else { None }
        };
        let entry = if redo { self.undone.last()? } else { self.done.last()? };
        let notes = match entry {
            Entry::Cells(_, c) => &c.notes,
            Entry::CowBatch(_, action) => &action.notes,
            Entry::NumericSort(_, action) => &action.notes,
            Entry::Tx(_, tx) => match &tx.delta {
                crate::tx::TxDelta::Meta(edit) => {
                    return edit.threads.iter().find_map(|(_, before, after)| check(before, after));
                }
                _ => return None,
            },
            _ => return None,
        };
        notes.as_ref()?.threads.iter().find_map(|(_, _, before, after)| check(before, after))
    }

    /// Offline history only needs to know whether to refresh filter visibility.
    /// Avoid copying or inverting the permutation of a large sort.
    pub fn next_is_sort(&self, redo: bool) -> bool {
        let entry = if redo { self.undone.last() } else { self.done.last() };
        match entry {
            Some(Entry::Cells(_, c)) => c.permutation.is_some(),
            Some(Entry::NumericSort(_, _)) => true,
            Some(Entry::CowBatch(_, action)) => action.permutation.is_some(),
            _ => false,
        }
    }

    pub fn next_sort_permutation(&self, redo: bool) -> Option<crate::data_tools::LinePermutation> {
        let entry = if redo { self.undone.last()? } else { self.done.last()? };
        let (region, horizontal, mut order) = match entry {
            Entry::Cells(_, c) => c.permutation.clone()?,
            Entry::CowBatch(_, a) if a.excluded.is_empty() => a.permutation.clone()?,
            Entry::NumericSort(_, a) if a.excluded.is_empty() => a.sort.permutation(),
            _ => return None,
        };
        if !redo {
            let first = if horizontal {region.1} else {region.0};
            let mut inverse = vec![0; order.len()];
            for (dst, src) in order.into_iter().enumerate() { inverse[(src-first) as usize] = first+dst as u32; }
            order = inverse;
        }
        Some((region,horizontal,order))
    }

    pub fn next_undo_id(&self) -> Option<u64> {
        self.done.last().map(Entry::id)
    }

    pub fn push_chart_edit(
        &mut self,
        label: impl Into<String>,
        focus: (usize, u32, u32),
        edit: ChartUndoEdit,
    ) {
        self.push_tx(crate::tx::TxCommit::from_chart(label, focus, edit));
    }

    pub fn undo_is_structure(&self) -> bool {
        matches!(self.done.last(), Some(Entry::ChartDiff(..)))
            || matches!(self.done.last(), Some(Entry::Tx(_, action)) if action.delta.is_structural())
    }

    pub fn redo_is_structure(&self) -> bool {
        matches!(self.undone.last(), Some(Entry::ChartDiff(..)))
            || matches!(self.undone.last(), Some(Entry::Tx(_, action)) if action.delta.is_structural())
    }

    pub fn record_appended_sheet(&mut self, wb: &Workbook, previous_focus: (usize, u32, u32)) {
        let index = wb.sheets.len() - 1;
        self.push_sheet_tab(index, wb.sheets[index].identity, previous_focus, "新建工作表",
            crate::tx::SheetTabChange::Append { removed: None });
    }

    pub fn record_inserted_sheet(&mut self, wb: &Workbook, index: usize, label: &str, previous_focus: (usize, u32, u32)) {
        if let Some(sh) = wb.sheets.get(index) {
            self.push_sheet_tab(index, sh.identity, previous_focus, label,
                crate::tx::SheetTabChange::Insert { removed: None, pivots: Default::default() });
        }
    }

    pub fn delete_sheet(&mut self, wb: &mut Workbook, index: usize, previous_focus: (usize, u32, u32)) -> bool {
        let Some(rec) = crate::sheet_ops::delete_with_history(wb, index) else {
            return false;
        };
        let identity = rec.sheet.identity;
        self.push_sheet_tab(
            index,
            identity,
            previous_focus,
            "删除工作表",
            crate::tx::SheetTabChange::Delete {
                sheet: Some(Box::new(rec.sheet)),
                local_names: rec.local_names,
                references: rec.references,
                pivots: rec.pivots,
            },
        );
        true
    }

    pub fn move_sheet(&mut self, wb: &mut Workbook, from: usize, to: usize, previous_focus: (usize, u32, u32)) -> bool {
        let Some(identity) = wb.sheets.get(from).map(|s| s.identity) else {
            return false;
        };
        if !crate::sheet_ops::reorder_sheet(wb, from, to) {
            return false;
        }
        self.push_sheet_tab(
            to,
            identity,
            previous_focus,
            "移动工作表",
            crate::tx::SheetTabChange::Move { from, to },
        );
        true
    }

    pub fn rename_sheet(&mut self, wb: &mut Workbook, index: usize, name: &str, focus: (usize, u32, u32)) -> bool {
        let Some(sheet) = wb.sheets.get(index) else { return false };
        let before = sheet.name.clone();
        let identity = sheet.identity;
        let Some(references) = crate::sheet_ops::rename_with_history(wb, index, name) else { return false };
        self.push_sheet_tab(index, identity, focus, "重命名工作表",
            crate::tx::SheetTabChange::Rename { before, after: wb.sheets[index].name.clone(), references });
        true
    }

    fn push_sheet_tab(
        &mut self,
        index: usize,
        identity: u64,
        previous_focus: (usize, u32, u32),
        label: &str,
        change: crate::tx::SheetTabChange,
    ) {
        self.push_tx_delta(
            label.into(),
            previous_focus,
            crate::tx::TxDelta::SheetTab {
                index,
                identity,
                previous_focus,
                change,
            },
        );
    }

    pub fn push_structure(&mut self, label: impl Into<String>, before: StructureSnapshot, after: StructureSnapshot, focus: (usize, u32, u32)) {
        let history = crate::tx::StructureHistory::record(before, after);
        self.push_tx_delta(label.into(), focus, crate::tx::TxDelta::Structure(history));
    }

    pub fn push_numeric_sort(&mut self, label: &str, sort: crate::data_tools::NumericSort, focus: (usize, u32, u32)) {
        self.push_compact_sort(label, crate::data_tools::CompactSort::Numeric(sort), focus);
    }

    pub fn push_compact_sort(&mut self, label: &str, sort: crate::data_tools::CompactSort, focus: (usize, u32, u32)) {
        self.push_compact_sort_with_notes(label, sort, None, focus);
    }

    pub fn push_compact_sort_with_notes(
        &mut self,
        label: &str,
        sort: crate::data_tools::CompactSort,
        notes: Option<NoteUndoEdit>,
        focus: (usize, u32, u32),
    ) {
        let notes = notes.filter(|n| !n.is_empty());
        let stamp = next_entry(sort.bytes() + notes.as_ref().map_or(0, NoteUndoEdit::payload_bytes));
        self.push_done(Entry::NumericSort(stamp, Box::new(NumericSortAction {
            sort, notes, label: label.into(), focus, by_site: self.site, excluded: Default::default(),
        })));
        self.trim_history(HISTORY_PAYLOAD_BUDGET);
    }

    pub fn next_changes_table_filter(&self, redo: bool) -> bool {
        let next = if redo { self.undone.last() } else { self.done.last() };
        matches!(
            next,
            Some(Entry::Tx(_, tx))
                if matches!(&tx.delta, crate::tx::TxDelta::Meta(edit) if edit.filter_table.is_some())
        )
    }

    pub fn next_changes_sheet_filter(&self, redo: bool) -> bool {
        let next = if redo { self.undone.last() } else { self.done.last() };
        matches!(
            next,
            Some(Entry::Tx(_, tx))
                if matches!(&tx.delta, crate::tx::TxDelta::Meta(edit) if edit.is_sheet_filter_edit())
        )
    }

    pub fn next_changes_peer_eq_meta(&self, redo: bool) -> bool {
        let next = if redo { self.undone.last() } else { self.done.last() };
        match next {
            Some(Entry::Cells(_, cells)) => !cells.arrays.is_empty(),
            Some(Entry::CowBatch(_, batch)) => batch.iter_sheets().any(|part| part.arrays.is_some()),
            Some(Entry::Tx(_, tx)) => match &tx.delta {
                crate::tx::TxDelta::CellBatch { arrays, .. } => !arrays.is_empty(),
                crate::tx::TxDelta::DataTable { arrays, .. } => arrays.before != arrays.after,
                crate::tx::TxDelta::BreakLink(_) | crate::tx::TxDelta::FileSharing(_) => true,
                crate::tx::TxDelta::Meta(edit) => {
                    !edit.kinds.is_empty()
                        || !edit.batch_tab_colors.is_empty()
                        || edit.page_breaks.is_some()
                        || !edit.ignored_errors.is_empty()
                        || edit.outline.is_some()
                        || edit.sparklines.is_some()
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Replaying the next entry rewrites names or rules that rooms do not receive with a link edit.
    pub fn next_break_link_changes_rules(&self, redo: bool) -> bool {
        let next = if redo { self.undone.last() } else { self.done.last() };
        matches!(
            next,
            Some(Entry::Tx(_, tx))
                if matches!(&tx.delta, crate::tx::TxDelta::BreakLink(edit) if edit.changes_names_or_rules())
        )
    }

    pub fn next_changes_gen6_meta(&self, redo: bool) -> bool {
        self.next_changes_sheet_filter(redo) || self.next_changes_peer_eq_meta(redo)
    }

    fn apply_workbook_meta_syncs(&mut self, wb: &mut Workbook) {
        let mut calc_needs_recalc = false;
        for (_, kind) in &self.last_meta_sync {
            match kind {
                crate::sync::SheetMetaKind::CalcSettings { before, after } => {
                    if wb.install_calc_settings(after)
                        && wb.meta_kind_needs_recalc(&crate::sync::SheetMetaKind::CalcSettings {
                            before: before.clone(),
                            after: after.clone(),
                        })
                    {
                        calc_needs_recalc = true;
                    }
                }
                crate::sync::SheetMetaKind::ExternalSources { after, .. } => {
                    if wb.sources != *after {
                        wb.sources.clone_from(after);
                    }
                }
                crate::sync::SheetMetaKind::LegacyArrays { .. } => {
                    calc_needs_recalc |= !wb.calc_manual;
                }
                _ => {}
            }
        }
        self.last_needs_recalc |= calc_needs_recalc;
    }

    pub fn next_changes_conditional_formats(&self, redo: bool) -> bool {
        let next = if redo { self.undone.last() } else { self.done.last() };
        match next {
            Some(Entry::CowBatch(_, batch)) => batch.cf.is_some(),
            Some(Entry::Tx(_, tx)) => matches!(&tx.delta, crate::tx::TxDelta::Meta(edit) if edit.cf.is_some()),
            Some(entry) => entry.stamp().move_refs.as_ref().is_some_and(|r| r.changes_conditional_formats()),
            None => false,
        }
    }

    pub fn next_moves_references(&self, redo: bool) -> bool {
        (if redo { self.undone.last() } else { self.done.last() })
            .is_some_and(|entry| entry.stamp().move_refs.is_some())
    }

    pub fn next_changes_pasted_validation(&self, redo: bool) -> bool {
        match if redo { self.undone.last() } else { self.done.last() } {
            Some(Entry::CowBatch(_, batch)) => batch.dv.is_some(),
            Some(entry) => entry.stamp().move_refs.as_ref().is_some_and(|r| r.changes_pasted_validation()),
            None => false,
        }
    }

    fn rebuild_filter_visibility(&self, wb: &mut Workbook) {
        // Whole-sheet hidden snapshots predate independent edits to other tables.
        // Re-evaluate against the current cells and styles, including overlapping rows.
        // Explicit hidden-row frames (in-place Advanced Filter / Reapply) carry
        // `after_hidden: Some(_)` and retain their exact restored intervals.
        for (si, change) in &self.last_meta_sync {
            let needs_rebuild = wb.sheets.get(*si).is_some_and(|sh| {
                matches!(change, crate::sync::SheetMetaKind::TableFilter { .. })
                    || matches!(
                        change,
                        crate::sync::SheetMetaKind::SheetFilter { after_hidden: None, .. }
                    )
                    || (matches!(change, crate::sync::SheetMetaKind::AutoFilter { .. })
                        && !sh.tables.is_empty())
            });
            if needs_rebuild {
                let hidden = wb.filtered_rows_for_sheet(*si);
                if let Some(sh) = wb.sheets.get_mut(*si) {
                    sh.hidden_rows = hidden;
                }
            }
        }
    }

    /// Atomically verify sheet protection (`SheetProtection`, `ProtectedRange`, `ProtOp`) and
    /// workbook structure/window protection (`WorkbookProtection`) against the top undo/redo
    /// entry's actual target sheet(s) BEFORE popping or mutating anything.
    pub fn check_next_protection(
        &mut self,
        wb: &Workbook,
        redo: bool,
        range_allowed: impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
    ) -> Result<(), String> {
        use crate::protection::ProtOp;
        use crate::sync::SheetMetaKind;
        use crate::tx::TxDelta;

        self.settle_before_replay(if redo {
            BudgetAnchor::UndoneTop
        } else {
            BudgetAnchor::DoneTop
        });
        let Some(entry) = (if redo { self.undone.last() } else { self.done.last() }) else {
            return Ok(());
        };

        let cell_locked = |si: usize, r: u32, c: u32| -> bool {
            let Some(sh) = wb.sheets.get(si) else {
                return false;
            };
            prot_cell_locked(wb, sh, r, c, &range_allowed)
        };
        let check_locked_cell = |si: usize, r: u32, c: u32, what: &str| -> Result<(), String> {
            if cell_locked(si, r, c) {
                let name = wb.sheets.get(si).map_or("", |s| s.name.as_str());
                return Err(format!("工作表「{name}」受保护，不能{what}"));
            }
            Ok(())
        };
        let check_locked_rect =
            |si: usize, rect: (u32, u32, u32, u32), what: &str| -> Result<(), String> {
                if let Some(sh) = wb.sheets.get(si)
                    && prot_rect_has_locked(wb, sh, rect, &range_allowed)
                {
                    return Err(format!("工作表「{}」受保护，不能{what}", sh.name));
                }
                Ok(())
            };
        let check_delta = |d: &CellDelta, was_spill: bool| -> Result<(), String> {
            if let Some(sh) = wb.sheets.get(d.sheet)
                && sh.protection.as_ref().is_some_and(|p| p.sheet)
            {
                let changes_content = !d.before.same_input(&d.after)
                    || d.dynamic.is_some_and(|(a, b)| a != b)
                    || was_spill;
                if d.before_style != d.after_style {
                    // Content edits on unlocked cells (e.g. typing a date, %, 'text, Alt+Enter)
                    // may auto-format without `FormatCells`; pure style edits and locked-cell
                    // formatting must enforce `FormatCells`.
                    // Typing `15%` over 0.15 keeps the value and only sets the number format.
                    let before_st = wb.styles.get(d.before_style);
                    let after_st = wb.styles.get(d.after_style);
                    let typed_format = !d.after.is_blank() && {
                        let mut same = after_st.clone();
                        same.format.clone_from(&before_st.format);
                        same.wrap = before_st.wrap;
                        same == *before_st
                    };
                    if !(changes_content || typed_format) || prot_cell_locked(wb, sh, d.row, d.col, &range_allowed) {
                        check_sheet_op(wb, d.sheet, ProtOp::FormatCells, "设置单元格格式")?;
                    }
                    if before_st.locked != after_st.locked || before_st.hidden != after_st.hidden {
                        return Err(format!("工作表「{}」受保护，不能更改单元格保护属性", sh.name));
                    }
                }
                if changes_content && prot_cell_locked(wb, sh, d.row, d.col, &range_allowed) {
                    return Err(format!("工作表「{}」受保护，不能编辑锁定单元格", sh.name));
                }
            }
            Ok(())
        };
        let check_rich_delta = |rd: &crate::tx::CellRichDelta| -> Result<(), String> {
            if let Some(sh) = wb.sheets.get(rd.sheet)
                && sh.protection.as_ref().is_some_and(|p| p.sheet)
            {
                let runs_changed = rd.before_runs != rd.after_runs;
                let input_changed = !rd.before_cell.same_input(&rd.after_cell);
                if (runs_changed || input_changed)
                    && prot_cell_locked(wb, sh, rd.row, rd.col, &range_allowed)
                {
                    return Err(format!("工作表「{}」受保护，不能编辑锁定单元格", sh.name));
                }
            }
            Ok(())
        };
        let check_merge_edit = |m: &MergeEdit| -> Result<(), String> {
            for diff in &m.sheets {
                check_sheet_op(wb, diff.sheet, ProtOp::FormatCells, "合并或取消合并单元格")?;
                for &rect in diff.added.iter().chain(&diff.removed) {
                    check_locked_rect(diff.sheet, rect, "修改锁定单元格的合并区域")?;
                }
            }
            Ok(())
        };
        let check_array_edit = |arr: &ArrayEdit| -> Result<(), String> {
            if crate::peer_meta::canonical_legacy_arrays(&arr.before)
                == crate::peer_meta::canonical_legacy_arrays(&arr.after)
            {
                return Ok(());
            }
            for rect in changed_array_rects(&arr.before, &arr.after) {
                check_locked_rect(arr.sheet, rect, "修改锁定单元格的数组公式")?;
            }
            Ok(())
        };
        // Names, chart references and rule formulas only follow the moved cells, so just rules
        // that were themselves pasted or cut need the permission their forward edit needed.
        let check_move_refs = |refs: &MoveReferences| -> Result<(), String> {
            for (si, rect) in refs.pasted_result_rects() {
                check_locked_rect(si, rect, "还原数组公式结果")?;
            }
            let sheet_of = |id: u64| wb.sheets.iter().position(|s| s.identity == id);
            for si in refs.sheets_with_pasted_cf().filter_map(sheet_of) {
                check_sheet_op(wb, si, ProtOp::FormatCells, "更改条件格式")?;
            }
            for si in refs.sheets_with_pasted_dv().filter_map(sheet_of) {
                if wb.sheets[si].protection.as_ref().is_some_and(|p| p.sheet) {
                    return Err(format!(
                        "工作表「{}」受保护，不能更改数据验证",
                        wb.sheets[si].name
                    ));
                }
            }
            Ok(())
        };

        match entry {
            Entry::Cells(stamp, c) => {
                let mut touched_sheets: Vec<usize> = c.action.deltas.iter().map(|d| d.sheet).collect();
                if touched_sheets.is_empty() {
                    touched_sheets.push(c.action.focus.0);
                }
                touched_sheets.sort_unstable();
                touched_sheets.dedup();
                if stamp.added_images.is_some() {
                    for &si in &touched_sheets {
                        check_sheet_op(wb, si, ProtOp::EditObjects, "编辑单元格图片")?;
                    }
                }
                if let Some(refs) = &stamp.move_refs {
                    check_move_refs(refs)?;
                }
                if let Some(snap) = if redo { &c.action.snap_after } else { &c.action.snap_before }
                    && let Some(sh) = wb.sheets.get(snap.sheet)
                    && sh.protection.as_ref().is_some_and(|p| p.sheet)
                {
                    return Err(format!("工作表「{}」受保护，无法还原整表快照", sh.name));
                }
                if let Some(p) = &c.action.pictures {
                    check_sheet_op(wb, p.sheet, ProtOp::EditObjects, "编辑图片")?;
                }
                if let Some(s) = &c.action.shapes {
                    check_sheet_op(wb, s.sheet, ProtOp::EditObjects, "编辑形状")?;
                }
                if let Some(m) = &c.action.merges {
                    check_merge_edit(m)?;
                }
                if let Some((region, _, _)) = c.permutation {
                    for &si in &touched_sheets {
                        check_sheet_op(wb, si, ProtOp::Sort, "排序")?;
                        check_locked_rect(si, region, "排序锁定单元格")?;
                    }
                }
                for arr in &c.arrays {
                    check_array_edit(arr)?;
                }
                for d in &c.action.deltas {
                    check_delta(d, false)?;
                }
                if let Some(notes) = &c.notes {
                    check_notes_protection(wb, notes, &range_allowed)?;
                }
            }
            Entry::CowBatch(stamp, action) => {
                for part in action.iter_sheets() {
                    let si = part.sheet;
                    if stamp.added_images.is_some() {
                        check_sheet_op(wb, si, ProtOp::EditObjects, "编辑单元格图片")?;
                    }
                    if let Some(notes) = &part.notes {
                        check_notes_protection(wb, notes, &range_allowed)?;
                    }
                    if let Some(m) = &part.merges {
                        check_merge_edit(m)?;
                    }
                    if let Some(arr) = &part.arrays {
                        check_array_edit(arr)?;
                    }
                    let Some(sh) = wb.sheets.get(si) else {
                        continue;
                    };
                    if !sh.protection.as_ref().is_some_and(|p| p.sheet) {
                        continue;
                    }
                    if part.dv.is_some() {
                        return Err(format!("工作表「{}」受保护，不能更改数据验证", sh.name));
                    }
                    if part.tables.is_some() {
                        return Err(format!("工作表「{}」受保护，不能修改表格", sh.name));
                    }
                    if part.cf.is_some() {
                        check_sheet_op(wb, si, ProtOp::FormatCells, "更改条件格式")?;
                    }
                    if part.paste_widths.is_some() {
                        check_sheet_op(wb, si, ProtOp::FormatColumns, "更改列宽")?;
                    }
                    if !part.row_style_deltas.is_empty() {
                        check_sheet_op(wb, si, ProtOp::FormatCells, "设置单元格格式")?;
                        check_sheet_op(wb, si, ProtOp::FormatRows, "设置行格式")?;
                        for &(_, b, a) in &part.row_style_deltas {
                            let bs = wb.styles.get(b);
                            let as_ = wb.styles.get(a);
                            if bs.locked != as_.locked || bs.hidden != as_.hidden {
                                return Err(format!("工作表「{}」受保护，不能更改行保护属性", sh.name));
                            }
                        }
                    }
                    if !part.col_style_deltas.is_empty() {
                        check_sheet_op(wb, si, ProtOp::FormatCells, "设置单元格格式")?;
                        check_sheet_op(wb, si, ProtOp::FormatColumns, "设置列格式")?;
                        for &(_, b, a) in &part.col_style_deltas {
                            let bs = wb.styles.get(b);
                            let as_ = wb.styles.get(a);
                            if bs.locked != as_.locked || bs.hidden != as_.hidden {
                                return Err(format!("工作表「{}」受保护，不能更改列保护属性", sh.name));
                            }
                        }
                    }
                    if !part.style_mask.is_empty() {
                        let formats_allowed =
                            check_sheet_op(wb, si, ProtOp::FormatCells, "设置单元格格式");
                        for k in part.style_mask.iter() {
                            if part.excluded.contains(&k) {
                                continue;
                            }
                            if formats_allowed.is_err()
                                && (!part.cell_mask.contains(&k)
                                    || prot_cell_locked(wb, sh, k.row, k.col, &range_allowed))
                            {
                                return formats_allowed;
                            }
                            let bs = effective_snapshot_style(
                                &part.before_styles,
                                &part.before_row_styles,
                                &part.before_col_styles,
                                k.row,
                                k.col,
                            );
                            let as_ = effective_snapshot_style(
                                &part.after_styles,
                                &part.after_row_styles,
                                &part.after_col_styles,
                                k.row,
                                k.col,
                            );
                            let b_st = wb.styles.get(bs);
                            let a_st = wb.styles.get(as_);
                            if b_st.locked != a_st.locked || b_st.hidden != a_st.hidden {
                                return Err(format!("工作表「{}」受保护，不能更改单元格保护属性", sh.name));
                            }
                        }
                    }
                    if let Some((region, _, _)) = part.permutation {
                        check_sheet_op(wb, si, ProtOp::Sort, "排序")?;
                        check_locked_rect(si, region, "排序锁定单元格")?;
                    }
                    if !part.cell_mask.is_empty() {
                        for k in part.cell_mask.iter() {
                            if part.excluded.contains(&k) {
                                continue;
                            }
                            if prot_cell_locked(wb, sh, k.row, k.col, &range_allowed) {
                                return Err(format!("工作表「{}」受保护，不能编辑锁定单元格", sh.name));
                            }
                        }
                    }
                    for rd in &part.cell_rich {
                        check_rich_delta(rd)?;
                    }
                }
            }
            Entry::NumericSort(_, action) => {
                let si = action.sort.sheet();
                check_sheet_op(wb, si, ProtOp::Sort, "排序")?;
                check_locked_rect(si, action.sort.region(), "排序锁定单元格")?;
                if let Some(notes) = &action.notes {
                    check_notes_protection(wb, notes, &range_allowed)?;
                }
            }
            Entry::ShapeDiff(_, diff) => {
                check_sheet_op(wb, diff.sheet, ProtOp::EditObjects, "编辑形状")?;
            }
            Entry::ChartDiff(_, diff) => {
                check_sheet_op(wb, diff.sheet, ProtOp::EditObjects, "编辑图表")?;
            }
            Entry::CompactPivot(_, cp) => {
                if !cp.inserted_sheets.is_empty() {
                    check_wb_structure_unlocked(wb, "增删透视表工作表")?;
                }
                let inserted_set: HashSet<usize> =
                    cp.inserted_sheets.iter().map(|(i, _)| *i).collect();
                let mut pivot_sheets = std::collections::BTreeSet::new();
                if cp.inserted_sheets.is_empty() {
                    pivot_sheets.insert(cp.target_sheet);
                }
                match &cp.deltas {
                    CompactPivotDeltas::Compact(c) => {
                        if !inserted_set.contains(&c.sheet) {
                            pivot_sheets.insert(c.sheet);
                        }
                    }
                    CompactPivotDeltas::Raw(raw) => {
                        for d in raw {
                            if !inserted_set.contains(&d.sheet) {
                                pivot_sheets.insert(d.sheet);
                            }
                        }
                    }
                }
                for si in pivot_sheets {
                    check_sheet_op(wb, si, ProtOp::PivotTables, "操作数据透视表")?;
                }
                for lc in &cp.linked_charts {
                    if let Some(si) = wb.sheets.iter().position(|s| s.identity == lc.sheet_id) {
                        check_sheet_op(wb, si, ProtOp::EditObjects, "编辑透视图")?;
                    }
                }
                if let Some(reloc) = &cp.relocation {
                    check_move_refs(&reloc.references)?;
                    check_notes_protection(wb, &reloc.annotations, &range_allowed)?;
                }
            }
            Entry::Tx(stamp, tx) => match &tx.delta {
                TxDelta::CellBatch {
                    deltas,
                    rich,
                    overwritten_spills,
                    arrays,
                    ..
                } => {
                    if stamp.added_images.is_some() {
                        let mut img_sheets: Vec<usize> = deltas.iter().map(|d| d.sheet).collect();
                        if img_sheets.is_empty() {
                            img_sheets.push(tx.focus.0);
                        }
                        img_sheets.sort_unstable();
                        img_sheets.dedup();
                        for si in img_sheets {
                            check_sheet_op(wb, si, ProtOp::EditObjects, "编辑单元格图片")?;
                        }
                    }
                    for arr in arrays {
                        check_array_edit(arr)?;
                    }
                    for d in deltas.iter() {
                        let was_spill = overwritten_spills
                            .binary_search(&(d.sheet, d.row, d.col))
                            .is_ok();
                        check_delta(d, was_spill)?;
                    }
                    for rd in rich {
                        check_rich_delta(rd)?;
                    }
                }
                TxDelta::SparseShift { deltas, focus_sheet, .. } => {
                    // Other sheets only have references rewritten. On the shifted sheet the
                    // forward check saw the original styles: inserted and vacated cells
                    // fall back to the locked default afterwards.
                    if let Some(sh) = wb.sheets.get(*focus_sheet)
                        && sh.protection.as_ref().is_some_and(|p| p.sheet)
                        && deltas.iter().any(|d| {
                            d.sheet == *focus_sheet
                                && wb.styles.get(d.before_style).locked
                                && !prot_range_allows(sh, d.row, d.col, &range_allowed)
                        })
                    {
                        return Err(format!("工作表「{}」受保护，不能移动锁定单元格", sh.name));
                    }
                }
                TxDelta::DataTable { deltas, rich, arrays, .. } => {
                    check_array_edit(arrays)?;
                    for d in deltas.iter() {
                        check_delta(d, false)?;
                    }
                    for rd in rich {
                        check_rich_delta(rd)?;
                    }
                }
                TxDelta::Meta(edit) => {
                    if !edit.batch_tab_colors.is_empty() {
                        check_wb_structure_unlocked(wb, "更改工作表标签颜色")?;
                    }
                    let si = edit.sheet;
                    if let Some(sh) = wb.sheets.get(si)
                        && sh.protection.as_ref().is_some_and(|p| p.sheet)
                    {
                        if edit.page_breaks.is_some() {
                            return Err(format!("工作表「{}」受保护，不能更改分页符", sh.name));
                        }
                        if !edit.col_widths.is_empty() || !edit.hidden_cols.is_empty() {
                            check_sheet_op(wb, si, ProtOp::FormatColumns, "设置列格式")?;
                        }
                        if !edit.row_heights.is_empty()
                            || !edit.row_height_auto.is_empty()
                            || !edit.hidden_rows_user.is_empty()
                        {
                            check_sheet_op(wb, si, ProtOp::FormatRows, "设置行格式")?;
                        }
                        if let Some((rb, ra, cb, ca)) = &edit.outline {
                            if rb != ra {
                                check_sheet_op(wb, si, ProtOp::FormatRows, "更改行分级显示")?;
                            }
                            if cb != ca {
                                check_sheet_op(wb, si, ProtOp::FormatColumns, "更改列分级显示")?;
                            }
                        }
                        for &((r, c), ..) in &edit.notes {
                            check_locked_cell(si, r, c, "编辑锁定单元格的批注")?;
                        }
                        for &((r, c), ..) in &edit.threads {
                            check_locked_cell(si, r, c, "编辑锁定单元格的批注会话")?;
                        }
                        for &((r, c), ..) in &edit.ignored_errors {
                            check_locked_cell(si, r, c, "更改锁定单元格的错误忽略状态")?;
                        }
                        if edit.cf.is_some() {
                            check_sheet_op(wb, si, ProtOp::FormatCells, "更改条件格式")?;
                        }
                        if edit.filter.is_some() || edit.filter_table.is_some() {
                            check_sheet_op(wb, si, ProtOp::AutoFilter, "使用自动筛选")?;
                        }
                        if edit.tables.is_some() {
                            return Err(format!("工作表「{}」受保护，不能修改表格", sh.name));
                        }
                        if edit.dv.is_some() {
                            return Err(format!("工作表「{}」受保护，不能更改数据验证", sh.name));
                        }
                        if edit.sparklines.is_some() {
                            check_sheet_op(wb, si, ProtOp::EditObjects, "编辑迷你图")?;
                        }
                        for ((r, c), bc, ac, br, ar) in &edit.rich {
                            if !bc.same_input(ac) || br != ar {
                                check_locked_cell(si, *r, *c, "编辑锁定单元格")?;
                            }
                        }
                        for ((r, c), before, after) in &edit.hyperlinks {
                            check_locked_cell(si, *r, *c, "编辑锁定单元格的超链接")?;
                            for link in before.iter().chain(after) {
                                check_locked_rect(si, link.rect((*r, *c)), "编辑锁定单元格的超链接")?;
                            }
                        }
                    }
                    for k in &edit.kinds {
                        match k {
                            SheetMetaKind::TabColor { .. } => {
                                check_wb_structure_unlocked(wb, "更改工作表标签颜色")?;
                            }
                            SheetMetaKind::Freeze(_) => {
                                if wb.protection.as_ref().is_some_and(|p| p.lock_windows) {
                                    return Err("工作簿窗口受保护，不能更改冻结窗格".into());
                                }
                            }
                            SheetMetaKind::PageSetup { .. } => {
                                if let Some(sh) = wb.sheets.get(si)
                                    && sh.protection.as_ref().is_some_and(|p| p.sheet)
                                {
                                    return Err(format!("工作表「{}」受保护，不能更改页面设置", sh.name));
                                }
                            }
                            SheetMetaKind::ColWidths(_) | SheetMetaKind::HiddenCols(_) => {
                                check_sheet_op(wb, si, ProtOp::FormatColumns, "设置列格式")?;
                            }
                            SheetMetaKind::RowHeights(_)
                            | SheetMetaKind::RowHeightsAuto(_)
                            | SheetMetaKind::HiddenRows(_) => {
                                check_sheet_op(wb, si, ProtOp::FormatRows, "设置行格式")?;
                            }
                            SheetMetaKind::AutoFilter { .. }
                            | SheetMetaKind::SheetFilter { .. }
                            | SheetMetaKind::TableFilter { .. } => {
                                check_sheet_op(wb, si, ProtOp::AutoFilter, "使用自动筛选")?;
                            }
                            SheetMetaKind::Sparklines { .. } => {
                                check_sheet_op(wb, si, ProtOp::EditObjects, "编辑迷你图")?;
                            }
                            SheetMetaKind::Scenarios { .. } => {
                                check_sheet_op(wb, si, ProtOp::EditScenarios, "编辑方案")?;
                            }
                            SheetMetaKind::Outline { before, after } => {
                                if let Some(sh) = wb.sheets.get(si)
                                    && let Some(p) = sh.protection.as_ref().filter(|p| p.sheet)
                                {
                                    if before.row_levels != after.row_levels
                                        && !p.can(ProtOp::FormatRows)
                                    {
                                        return Err(format!("工作表「{}」受保护，不能更改行分级显示", sh.name));
                                    }
                                    if before.col_levels != after.col_levels
                                        && !p.can(ProtOp::FormatColumns)
                                    {
                                        return Err(format!("工作表「{}」受保护，不能更改列分级显示", sh.name));
                                    }
                                    let pr_changed = before.summary_below != after.summary_below
                                        || before.summary_right != after.summary_right
                                        || before.symbols != after.symbols;
                                    if pr_changed
                                        && !p.can(ProtOp::FormatRows)
                                        && !p.can(ProtOp::FormatColumns)
                                    {
                                        return Err(format!("工作表「{}」受保护，不能更改分级显示设置", sh.name));
                                    }
                                }
                            }
                            SheetMetaKind::Note { row, col, .. }
                            | SheetMetaKind::ThreadChange { row, col, .. } => {
                                check_locked_cell(si, *row, *col, "编辑锁定单元格的批注")?;
                            }
                            SheetMetaKind::IgnoredErrors(items) => {
                                for &(r, c, _) in items {
                                    check_locked_cell(si, r, c, "更改锁定单元格的错误忽略状态")?;
                                }
                            }
                            SheetMetaKind::LegacyArrays { before, after } => {
                                for rect in changed_array_rects(before, after) {
                                    check_locked_rect(si, rect, "修改锁定单元格的数组公式")?;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                TxDelta::Structure(history) => {
                    if let Some((before, after)) = history.snapshots() {
                        let history_before = before;
                        let (expected, desired) = if redo { (before, after) } else { (after, before) };
                        let si = desired.sheet;
                        if let Some(sh) = wb.sheets.get(si)
                            && sh.protection.as_ref().is_some_and(|p| p.sheet)
                        {
                            if let Some(mv) = expected.movement {
                                let lo = mv.from.min(mv.at);
                                let hi = mv
                                    .from
                                    .saturating_add(mv.n)
                                    .max(mv.at.saturating_add(mv.n))
                                    .saturating_sub(1);
                                match mv.axis {
                                    crate::refs::Axis::Row => {
                                        check_sheet_op(wb, si, ProtOp::InsertRows, "移动行")?;
                                        check_sheet_op(wb, si, ProtOp::DeleteRows, "移动行")?;
                                        check_locked_rect(
                                            si,
                                            (lo, 0, hi, crate::sync::MAX_COLS - 1),
                                            "移动包含锁定单元格的行",
                                        )?;
                                    }
                                    crate::refs::Axis::Col => {
                                        check_sheet_op(wb, si, ProtOp::InsertColumns, "移动列")?;
                                        check_sheet_op(wb, si, ProtOp::DeleteColumns, "移动列")?;
                                        check_locked_rect(
                                            si,
                                            (0, lo, crate::sync::MAX_ROWS - 1, hi),
                                            "移动包含锁定单元格的列",
                                        )?;
                                    }
                                }
                            } else if expected.shift.row_filter.is_some()
                                || expected.shift.col_filter.is_some()
                            {
                                // Merges, rules, tables and objects travel with the cells.
                                let original = &history_before.target;
                                for shift in history_before.band_shifts() {
                                    let ray = shift_ray(sh, original, &shift);
                                    if prot_rect_has_locked_in(wb, sh, original, ray, &range_allowed)
                                    {
                                        return Err(format!(
                                            "工作表「{}」受保护，不能移动锁定单元格",
                                            sh.name
                                        ));
                                    }
                                }
                            } else {
                                // The permission of the original edit also covers reversing it.
                                match (history_before.shift.axis, history_before.shift.delete) {
                                    (crate::refs::Axis::Row, false) => {
                                        check_sheet_op(wb, si, ProtOp::InsertRows, "插入行")?;
                                    }
                                    (crate::refs::Axis::Row, true) => {
                                        check_sheet_op(wb, si, ProtOp::DeleteRows, "删除行")?;
                                    }
                                    (crate::refs::Axis::Col, false) => {
                                        check_sheet_op(wb, si, ProtOp::InsertColumns, "插入列")?;
                                    }
                                    (crate::refs::Axis::Col, true) => {
                                        check_sheet_op(wb, si, ProtOp::DeleteColumns, "删除列")?;
                                    }
                                }
                            }
                        }
                        for (extra_si, desired_extra) in &desired.extra_sheets {
                            if let Some(live_extra) = wb.sheets.get(*extra_si)
                                && live_extra.protection.as_ref().is_some_and(|p| p.sheet)
                            {
                                let changed = !target_matches(live_extra, desired_extra)
                                    || !sheet_inputs_match(live_extra, desired_extra);
                                if changed {
                                    return Err(format!(
                                        "工作表「{}」受保护，无法还原关联结构改动",
                                        live_extra.name
                                    ));
                                }
                            }
                        }
                        // `foreign`, `names` and `pivots` hold references that follow the edit.
                    }
                }
                TxDelta::SheetTab {
                    index,
                    identity,
                    change,
                    ..
                } => {
                    check_wb_structure_unlocked(wb, "修改工作表结构")?;
                    if let crate::tx::SheetTabChange::Replace { other_identity, .. } = change {
                        let expected_id = if redo { *other_identity } else { *identity };
                        let target = wb
                            .sheets
                            .iter()
                            .find(|s| s.identity == expected_id)
                            .or_else(|| wb.sheets.get(*index));
                        if let Some(sh) = target
                            && sh.protection.as_ref().is_some_and(|p| p.sheet)
                        {
                            return Err(format!("工作表「{}」受保护，不能替换内容", sh.name));
                        }
                    }
                }
                TxDelta::Chart(edit) => {
                    check_sheet_op(wb, edit.sheet, ProtOp::EditObjects, "编辑图表")?;
                }
                TxDelta::Canvas(edit) => {
                    check_sheet_op(wb, edit.sheet, ProtOp::EditObjects, "编辑对象")?;
                }
                TxDelta::Pivot(edit) => {
                    if !edit.inserted_sheets.is_empty() {
                        check_wb_structure_unlocked(wb, "增删透视表工作表")?;
                    }
                    let inserted_set: HashSet<usize> =
                        edit.inserted_sheets.iter().map(|(i, _)| *i).collect();
                    let mut pivot_sheets = std::collections::BTreeSet::new();
                    if edit.inserted_sheets.is_empty() {
                        pivot_sheets.insert(edit.target_sheet);
                    }
                    for d in &edit.deltas {
                        if !inserted_set.contains(&d.sheet) {
                            pivot_sheets.insert(d.sheet);
                        }
                    }
                    for p in edit.pivots_before.iter().chain(&edit.pivots_after) {
                        let in_b = edit.pivots_before.iter().any(|x| x == p);
                        let in_a = edit.pivots_after.iter().any(|x| x == p);
                        if in_b != in_a && !inserted_set.contains(&p.target_sheet) {
                            pivot_sheets.insert(p.target_sheet);
                        }
                    }
                    for si in pivot_sheets {
                        check_sheet_op(wb, si, ProtOp::PivotTables, "操作数据透视表")?;
                    }
                    for lc in &edit.linked_charts {
                        if let Some(si) = wb.sheets.iter().position(|s| s.identity == lc.sheet_id) {
                            check_sheet_op(wb, si, ProtOp::EditObjects, "编辑透视图")?;
                        }
                    }
                    if let Some(reloc) = &edit.relocation {
                        check_move_refs(&reloc.references)?;
                        check_notes_protection(wb, &reloc.annotations, &range_allowed)?;
                    }
                }
                // Defining a name needs no structure permission, so neither does undoing it.
                TxDelta::DefinedNames { .. } => {}
                TxDelta::Table { patch, .. } => {
                    patch.check_protection_and_conflicts(wb, redo)?;
                }
                TxDelta::ImageBatch(edit) => {
                    let si = wb
                        .sheets
                        .iter()
                        .position(|s| s.identity == edit.sheet_id)
                        .unwrap_or(edit.sheet);
                    if !edit.added_images.is_empty()
                        || !edit.retired_images.is_empty()
                        || edit.pictures.is_some()
                    {
                        check_sheet_op(wb, si, ProtOp::EditObjects, "编辑图片")?;
                    }
                    if !edit.row_heights.is_empty() {
                        check_sheet_op(wb, si, ProtOp::FormatRows, "调整行高")?;
                    }
                    for d in &edit.cell_deltas {
                        check_delta(d, false)?;
                    }
                }
                TxDelta::WorkbookSlim(edit) => {
                    for s in &edit.sheets {
                        let Some(sh) = wb.sheets.get(s.sheet) else {
                            continue;
                        };
                        if sh.identity != s.sheet_identity
                            || !sh.protection.as_ref().is_some_and(|p| p.sheet)
                        {
                            continue;
                        }
                        if s.styles.is_some() {
                            check_sheet_op(wb, s.sheet, ProtOp::FormatCells, "设置单元格格式")?;
                        }
                        if s.row_styles.is_some() {
                            check_sheet_op(wb, s.sheet, ProtOp::FormatCells, "设置单元格格式")?;
                            check_sheet_op(wb, s.sheet, ProtOp::FormatRows, "设置行格式")?;
                        }
                        if s.col_styles.is_some() {
                            check_sheet_op(wb, s.sheet, ProtOp::FormatCells, "设置单元格格式")?;
                            check_sheet_op(wb, s.sheet, ProtOp::FormatColumns, "设置列格式")?;
                        }
                        if s.rows.is_some() || s.auto_row_heights.is_some() {
                            check_sheet_op(wb, s.sheet, ProtOp::FormatRows, "设置行格式")?;
                        }
                        if s.cols.is_some() {
                            check_sheet_op(wb, s.sheet, ProtOp::FormatColumns, "设置列格式")?;
                        }
                        if s.pictures.is_some() {
                            check_sheet_op(wb, s.sheet, ProtOp::EditObjects, "编辑图片")?;
                        }
                    }
                }
                TxDelta::CascadeValidation(edit) => {
                    if let Some(sh) = wb
                        .sheets
                        .iter()
                        .find(|s| s.identity == edit.target_sheet_id)
                        && sh.protection.as_ref().is_some_and(|p| p.sheet)
                    {
                        return Err(format!("工作表「{}」受保护，不能更改数据验证", sh.name));
                    }
                    match &edit.helper {
                        crate::cascade_dv::CascadeHelperUndo::AppendedSheet { .. } => {
                            check_wb_structure_unlocked(wb, "增删工作表")?;
                        }
                        crate::cascade_dv::CascadeHelperUndo::AreaCells {
                            sheet,
                            sheet_id,
                            deltas,
                            ..
                        } => {
                            let live_si = wb
                                .sheets
                                .iter()
                                .position(|s| s.identity == *sheet_id)
                                .unwrap_or(*sheet);
                            if let Some(hsh) = wb.sheets.get(live_si)
                                && hsh.protection.as_ref().is_some_and(|p| p.sheet)
                            {
                                return Err(format!(
                                    "工作表「{}」受保护，不能更改辅助区域",
                                    hsh.name
                                ));
                            }
                            for d in deltas.iter() {
                                if d.sheet == live_si {
                                    check_delta(d, false)?;
                                } else {
                                    let mut remapped = d.clone();
                                    remapped.sheet = live_si;
                                    check_delta(&remapped, false)?;
                                }
                            }
                        }
                    }
                }
                TxDelta::DiagonalHeader(edit) => {
                    if let Some(si) = wb.sheets.iter().position(|s| s.identity == edit.sheet_id)
                        && let Some(sh) = wb.sheets.get(si)
                        && sh.protection.as_ref().is_some_and(|p| p.sheet)
                    {
                        let (r, c) = edit.anchor;
                        if edit.cell_change.is_some() || edit.dynamic_change.is_some() {
                            check_locked_cell(si, r, c, "编辑锁定单元格")?;
                        }
                        if edit.style_before != Some(edit.style_after)
                            || edit.rich_before != edit.rich_after
                        {
                            check_sheet_op(wb, si, ProtOp::FormatCells, "设置单元格格式")?;
                            let before_sid = edit.style_before.unwrap_or_else(|| {
                                sh.row_styles
                                    .get(&r)
                                    .or_else(|| sh.col_styles.get(&c))
                                    .copied()
                                    .unwrap_or(0)
                            });
                            let before_st = wb.styles.get(before_sid);
                            let after_st = wb.styles.get(edit.style_after);
                            if before_st.locked != after_st.locked
                                || before_st.hidden != after_st.hidden
                            {
                                return Err(format!("工作表「{}」受保护，不能更改单元格保护属性", sh.name));
                            }
                        }
                        if edit.col_width.is_some() {
                            check_sheet_op(wb, si, ProtOp::FormatColumns, "调整列宽")?;
                        }
                        if edit.row_height.is_some() {
                            check_sheet_op(wb, si, ProtOp::FormatRows, "调整行高")?;
                        }
                        if edit.textboxes.is_some() {
                            check_sheet_op(wb, si, ProtOp::EditObjects, "编辑对象")?;
                        }
                    }
                }
                TxDelta::BreakLink(edit) => {
                    // Same rule as breaking the link: every rewritten formula and frozen
                    // spill tail must be writable on its own sheet.
                    for (si, r, c) in edit.touched_coords() {
                        check_locked_cell(si, r, c, "编辑锁定单元格")?;
                    }
                }
                TxDelta::RoomPatch { .. }
                | TxDelta::CowBatch(_)
                | TxDelta::FileSharing(_) => {}
            },
        }
        Ok(())
    }

    /// Read-only check for transient collaborative edit-lock conflicts on the top undo/redo
    /// entry. Returns `Some((sheet, row, col))` WITHOUT popping or mutating the history stack
    /// so callers can refuse transiently and keep the entry intact for retry once the peer
    /// releases its lock.
    pub fn next_transient_lock_conflict(
        &self,
        redo: bool,
        cell_locked: impl FnMut(usize, u32, u32) -> bool,
        rect_locked: impl FnMut(usize, (u32, u32, u32, u32)) -> Option<(u32, u32)>,
    ) -> Option<(usize, u32, u32)> {
        self.next_transient_lock_conflict_inner(None, redo, cell_locked, rect_locked)
    }

    /// Workbook-aware variant of [`Self::next_transient_lock_conflict`] that resolves
    /// identity-addressed deltas (such as [`TxDelta::DiagonalHeader`]) against current
    /// sheet positions after sheet insertions/reordering.
    pub fn next_transient_lock_conflict_in(
        &self,
        wb: &Workbook,
        redo: bool,
        cell_locked: impl FnMut(usize, u32, u32) -> bool,
        rect_locked: impl FnMut(usize, (u32, u32, u32, u32)) -> Option<(u32, u32)>,
    ) -> Option<(usize, u32, u32)> {
        self.next_transient_lock_conflict_inner(Some(wb), redo, cell_locked, rect_locked)
    }

    fn next_transient_lock_conflict_inner(
        &self,
        wb: Option<&Workbook>,
        redo: bool,
        mut cell_locked: impl FnMut(usize, u32, u32) -> bool,
        mut rect_locked: impl FnMut(usize, (u32, u32, u32, u32)) -> Option<(u32, u32)>,
    ) -> Option<(usize, u32, u32)> {
        use crate::tx::TxDelta;
        let entry = if redo { self.undone.last()? } else { self.done.last()? };
        let check_notes = |notes: &NoteUndoEdit,
                           cell_locked: &mut dyn FnMut(usize, u32, u32) -> bool,
                           rect_locked: &mut dyn FnMut(usize, (u32, u32, u32, u32)) -> Option<(u32, u32)>|
         -> Option<(usize, u32, u32)> {
            for &(si, (r, c), ..) in &notes.notes {
                if cell_locked(si, r, c) {
                    return Some((si, r, c));
                }
            }
            for &(si, (r, c), ..) in &notes.threads {
                if cell_locked(si, r, c) {
                    return Some((si, r, c));
                }
            }
            for (si, (r, c), before, after) in &notes.links {
                if cell_locked(*si, *r, *c) {
                    return Some((*si, *r, *c));
                }
                for link in before.iter().chain(after) {
                    if let Some((lr, lc)) = rect_locked(*si, link.rect((*r, *c))) {
                        return Some((*si, lr, lc));
                    }
                }
            }
            for &(si, (r, c), ..) in &notes.vm {
                if cell_locked(si, r, c) {
                    return Some((si, r, c));
                }
            }
            for &(si, (r, c), ..) in &notes.rich {
                if cell_locked(si, r, c) {
                    return Some((si, r, c));
                }
            }
            None
        };
        let check_merges = |m: &MergeEdit,
                            rect_locked: &mut dyn FnMut(usize, (u32, u32, u32, u32)) -> Option<(u32, u32)>|
         -> Option<(usize, u32, u32)> {
            for diff in &m.sheets {
                for &rect in diff.added.iter().chain(&diff.removed) {
                    if let Some((r, c)) = rect_locked(diff.sheet, rect) {
                        return Some((diff.sheet, r, c));
                    }
                }
            }
            None
        };
        let check_arrays = |arr: &ArrayEdit,
                            rect_locked: &mut dyn FnMut(usize, (u32, u32, u32, u32)) -> Option<(u32, u32)>|
         -> Option<(usize, u32, u32)> {
            if crate::peer_meta::canonical_legacy_arrays(&arr.before)
                == crate::peer_meta::canonical_legacy_arrays(&arr.after)
            {
                return None;
            }
            for rect in changed_array_rects(&arr.before, &arr.after) {
                if let Some((r, c)) = rect_locked(arr.sheet, rect) {
                    return Some((arr.sheet, r, c));
                }
            }
            None
        };

        match entry {
            Entry::Cells(_, c) => {
                for d in &c.action.deltas {
                    if cell_locked(d.sheet, d.row, d.col) {
                        return Some((d.sheet, d.row, d.col));
                    }
                }
                if let Some(m) = &c.action.merges
                    && let Some(hit) = check_merges(m, &mut rect_locked)
                {
                    return Some(hit);
                }
                if let Some((region, _, _)) = c.permutation
                    && let Some((r, col)) = rect_locked(c.action.focus.0, region)
                {
                    return Some((c.action.focus.0, r, col));
                }
                for arr in &c.arrays {
                    if let Some(hit) = check_arrays(arr, &mut rect_locked) {
                        return Some(hit);
                    }
                }
                if let Some(notes) = &c.notes
                    && let Some(hit) = check_notes(notes, &mut cell_locked, &mut rect_locked)
                {
                    return Some(hit);
                }
                if let Some(snap) = if redo { &c.action.snap_after } else { &c.action.snap_before }
                    && let Some((r, col)) = rect_locked(
                        snap.sheet,
                        (0, 0, crate::sync::MAX_ROWS - 1, crate::sync::MAX_COLS - 1),
                    )
                {
                    return Some((snap.sheet, r, col));
                }
                None
            }
            Entry::CowBatch(_, action) => {
                for part in action.iter_sheets() {
                    let si = part.sheet;
                    if let Some(bbox) = journal_bbox(&part.all_mask)
                        && let Some((lr, lc)) = rect_locked(si, bbox)
                    {
                        let k = CellRef::new(lr, lc);
                        if part.all_mask.contains(&k) && !part.excluded.contains(&k) {
                            return Some((si, lr, lc));
                        }
                        for cell in part.all_mask.iter() {
                            if !part.excluded.contains(&cell) && cell_locked(si, cell.row, cell.col)
                            {
                                return Some((si, cell.row, cell.col));
                            }
                        }
                    }
                    for rd in &part.cell_rich {
                        if cell_locked(rd.sheet, rd.row, rd.col) {
                            return Some((rd.sheet, rd.row, rd.col));
                        }
                    }
                    if let Some(m) = &part.merges
                        && let Some(hit) = check_merges(m, &mut rect_locked)
                    {
                        return Some(hit);
                    }
                    if let Some(arr) = &part.arrays
                        && let Some(hit) = check_arrays(arr, &mut rect_locked)
                    {
                        return Some(hit);
                    }
                    for &(r, _, _) in &part.row_style_deltas {
                        if let Some((lr, lc)) = rect_locked(si, (r, 0, r, crate::sync::MAX_COLS - 1))
                        {
                            return Some((si, lr, lc));
                        }
                    }
                    for &(c, _, _) in &part.col_style_deltas {
                        if let Some((lr, lc)) = rect_locked(si, (0, c, crate::sync::MAX_ROWS - 1, c))
                        {
                            return Some((si, lr, lc));
                        }
                    }
                    if let Some((region, _, _)) = part.permutation
                        && let Some((lr, lc)) = rect_locked(si, region)
                    {
                        return Some((si, lr, lc));
                    }
                    if let Some(notes) = &part.notes
                        && let Some(hit) = check_notes(notes, &mut cell_locked, &mut rect_locked)
                    {
                        return Some(hit);
                    }
                }
                None
            }
            Entry::NumericSort(_, action) => {
                let si = action.sort.sheet();
                if let Some((lr, lc)) = rect_locked(si, action.sort.region()) {
                    if !action.excluded.contains(&(lr, lc)) {
                        return Some((si, lr, lc));
                    }
                    for d in action.sort.deltas() {
                        if !action.excluded.contains(&(d.row, d.col))
                            && cell_locked(si, d.row, d.col)
                        {
                            return Some((si, d.row, d.col));
                        }
                    }
                }
                if let Some(notes) = &action.notes {
                    return check_notes(notes, &mut cell_locked, &mut rect_locked);
                }
                None
            }
            Entry::CompactPivot(_, cp) => {
                match &cp.deltas {
                    CompactPivotDeltas::Compact(c) => {
                        if let Some(bbox) = journal_bbox(&c.coords)
                            && let Some((lr, lc)) = rect_locked(c.sheet, bbox)
                        {
                            let k = CellRef::new(lr, lc);
                            if c.coords.contains(&k) {
                                return Some((c.sheet, lr, lc));
                            }
                            for cell in c.coords.iter() {
                                if cell_locked(c.sheet, cell.row, cell.col) {
                                    return Some((c.sheet, cell.row, cell.col));
                                }
                            }
                        }
                    }
                    CompactPivotDeltas::Raw(raw) => {
                        for d in raw {
                            if cell_locked(d.sheet, d.row, d.col) {
                                return Some((d.sheet, d.row, d.col));
                            }
                        }
                    }
                }
                if let Some(reloc) = &cp.relocation {
                    return check_notes(&reloc.annotations, &mut cell_locked, &mut rect_locked);
                }
                None
            }
            Entry::Tx(_, tx) => match &tx.delta {
                TxDelta::CellBatch {
                    deltas,
                    rich,
                    arrays,
                    ..
                } => {
                    for d in deltas.iter() {
                        if cell_locked(d.sheet, d.row, d.col) {
                            return Some((d.sheet, d.row, d.col));
                        }
                    }
                    for rd in rich {
                        if cell_locked(rd.sheet, rd.row, rd.col) {
                            return Some((rd.sheet, rd.row, rd.col));
                        }
                    }
                    for arr in arrays {
                        if let Some(hit) = check_arrays(arr, &mut rect_locked) {
                            return Some(hit);
                        }
                    }
                    None
                }
                TxDelta::SparseShift { deltas, .. } => deltas
                    .iter()
                    .find(|d| cell_locked(d.sheet, d.row, d.col))
                    .map(|d| (d.sheet, d.row, d.col)),
                TxDelta::DataTable {
                    deltas,
                    rich,
                    arrays,
                    ..
                } => {
                    for d in deltas.iter() {
                        if cell_locked(d.sheet, d.row, d.col) {
                            return Some((d.sheet, d.row, d.col));
                        }
                    }
                    for rd in rich {
                        if cell_locked(rd.sheet, rd.row, rd.col) {
                            return Some((rd.sheet, rd.row, rd.col));
                        }
                    }
                    check_arrays(arrays, &mut rect_locked)
                }
                TxDelta::Meta(edit) => {
                    let si = edit.sheet;
                    for &((r, c), ..) in &edit.notes {
                        if cell_locked(si, r, c) {
                            return Some((si, r, c));
                        }
                    }
                    for &((r, c), ..) in &edit.threads {
                        if cell_locked(si, r, c) {
                            return Some((si, r, c));
                        }
                    }
                    for &((r, c), ..) in &edit.rich {
                        if cell_locked(si, r, c) {
                            return Some((si, r, c));
                        }
                    }
                    for ((r, c), before, after) in &edit.hyperlinks {
                        if cell_locked(si, *r, *c) {
                            return Some((si, *r, *c));
                        }
                        for link in before.iter().chain(after) {
                            if let Some((lr, lc)) = rect_locked(si, link.rect((*r, *c))) {
                                return Some((si, lr, lc));
                            }
                        }
                    }
                    for &((r, c), ..) in &edit.ignored_errors {
                        if cell_locked(si, r, c) {
                            return Some((si, r, c));
                        }
                    }
                    None
                }
                TxDelta::Table { patch, .. } => {
                    for c in patch.cells() {
                        if cell_locked(c.sheet, c.row, c.col) {
                            return Some((c.sheet, c.row, c.col));
                        }
                    }
                    for r in &patch.rich {
                        if cell_locked(r.sheet, r.row, r.col) {
                            return Some((r.sheet, r.row, r.col));
                        }
                    }
                    None
                }
                TxDelta::ImageBatch(edit) => edit
                    .cell_deltas
                    .iter()
                    .find(|d| cell_locked(d.sheet, d.row, d.col))
                    .map(|d| (d.sheet, d.row, d.col)),
                TxDelta::DiagonalHeader(edit) => {
                    let si = wb
                        .and_then(|book| book.sheets.iter().position(|s| s.identity == edit.sheet_id))
                        .unwrap_or(edit.sheet);
                    let (r, c) = edit.anchor;
                    cell_locked(si, r, c).then_some((si, r, c))
                }
                TxDelta::CascadeValidation(edit) => match &edit.helper {
                    crate::cascade_dv::CascadeHelperUndo::AreaCells { deltas, .. } => deltas
                        .iter()
                        .find(|d| cell_locked(d.sheet, d.row, d.col))
                        .map(|d| (d.sheet, d.row, d.col)),
                    crate::cascade_dv::CascadeHelperUndo::AppendedSheet { .. } => None,
                },
                TxDelta::Pivot(edit) => {
                    for d in &edit.deltas {
                        if cell_locked(d.sheet, d.row, d.col) {
                            return Some((d.sheet, d.row, d.col));
                        }
                    }
                    if let Some(reloc) = &edit.relocation {
                        return check_notes(
                            &reloc.annotations,
                            &mut cell_locked,
                            &mut rect_locked,
                        );
                    }
                    None
                }
                TxDelta::BreakLink(edit) => edit
                    .touched_coords()
                    .into_iter()
                    .find(|&(si, r, c)| cell_locked(si, r, c)),
                TxDelta::Structure(_)
                | TxDelta::SheetTab { .. }
                | TxDelta::Chart(_)
                | TxDelta::Canvas(_)
                | TxDelta::DefinedNames { .. }
                | TxDelta::WorkbookSlim(_)
                | TxDelta::FileSharing(_)
                | TxDelta::RoomPatch { .. }
                | TxDelta::CowBatch(_) => None,
            },
            Entry::ShapeDiff(_, _) | Entry::ChartDiff(_, _) => None,
        }
    }

    pub fn undo_workbook(
        &mut self,
        wb: &mut Workbook,
        guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<Applied> {
        self.undo_workbook_inner(wb, true, |_, pr| !pr.has_password(), guard)
    }

    pub fn undo_workbook_with_access(
        &mut self,
        wb: &mut Workbook,
        range_allowed: impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
        guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<Applied> {
        self.undo_workbook_inner(wb, true, range_allowed, guard)
    }

    /// Protocol-level rollback for an unconfirmed local `TxCommit` rejected before
    /// host confirmation: skips user-facing sheet/workbook protection checks so
    /// already-validated local writes revert cleanly with zero residue.
    pub(crate) fn undo_workbook_unchecked(&mut self, wb: &mut Workbook) -> Option<Applied> {
        self.undo_workbook_inner(wb, false, |_, _| true, |_, _, _, _| true)
    }

    fn undo_workbook_inner(
        &mut self,
        wb: &mut Workbook,
        check_protection: bool,
        range_allowed: impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
        mut guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<Applied> {
        self.settle_before_replay(BudgetAnchor::DoneTop);
        self.last_meta_sync.clear();
        self.last_needs_recalc = false;
        self.last_external_links_changed = false;
        self.last_filter_adv_explicit = false;
        self.last_atomic_refused = false;
        if check_protection && self.check_next_protection(wb, false, &range_allowed).is_err() {
            return None;
        }
        if matches!(
            self.done.last(),
            Some(Entry::Tx(_, tx))
                if matches!(
                    tx.delta,
                    crate::tx::TxDelta::DefinedNames { .. }
                        | crate::tx::TxDelta::Table { .. }
                        | crate::tx::TxDelta::BreakLink(_)
                )
        ) {
            if self.done.last().is_some_and(|a| a.by_site() != 0 && self.site != 0 && a.by_site() != self.site) {
                return None;
            }
            if let Some(Entry::Tx(_, tx)) = self.done.last()
                && let crate::tx::TxDelta::BreakLink(edit) = &tx.delta
            {
                if !edit.matches_and_guards(wb, false, &mut guard) {
                    return None;
                }
                let prev_links = wb.links.clone();
                let prev_removed = wb.links_removed;
                let touched = edit.apply(wb, false);
                let total_touched = touched.len();
                let label = tx.label.clone();
                let focus = tx.focus;
                self.last_needs_recalc = true;
                self.last_external_links_changed = true;
                self.last_meta_sync.push((
                    0,
                    crate::sync::SheetMetaKind::ExternalLinks {
                        before: prev_links,
                        after: wb.links.clone(),
                        removed_before: prev_removed,
                        removed_after: wb.links_removed,
                    },
                ));
                let popped = self.pop_done()?;
                self.commit_undo_entry(Some(popped));
                return Some(Applied {
                    touched,
                    style_changes: Vec::new(),
                    label,
                    focus,
                    skipped: 0,
                    structural: false,
                    coord_changed: false,
                    refresh_sizes: None,
                    merge_changes: Vec::new(),
                    merge_conflict: false,
                    total_touched,
                    recalc_journal: None,
                    style_only: false,
                });
            }
            if let Some(Entry::Tx(_, tx)) = self.done.last()
                && let crate::tx::TxDelta::Table { patch, .. } = &tx.delta
            {
                let blank = Cell::default();
                for c in patch.cells() {
                    let sh = wb.sheets.get(c.sheet)?;
                    let live = sh.authored_input(c.row, c.col);
                    let cur = live.as_deref().unwrap_or(&blank);
                    if !guard(c.sheet, c.row, c.col, cur) {
                        return None;
                    }
                }
            }
            let Some(Entry::Tx(_, action)) = self.done.last_mut() else { unreachable!() };
            let (applied, needs_recalc) = action.apply_workbook(wb, false, self.site != 0)?;
            self.last_needs_recalc |= needs_recalc;
            let popped = self.pop_done()?;
            self.commit_undo_entry(Some(popped));
            return Some(applied);
        }
        if !self.undo_is_structure() {
            let mut pending_names_restore = None;
            if let Some(Entry::Tx(_, action)) = self.done.last()
                && let crate::tx::TxDelta::Meta(edit) = &action.delta
            {
                if edit.is_sheet_filter_edit()
                    && !edit.is_explicit_hidden_filter()
                    && wb.has_in_place_advanced_filter(edit.sheet)
                {
                    return None;
                }
                if (!edit.kinds.is_empty() || !edit.batch_tab_colors.is_empty())
                    && !edit.kinds_match(wb, false)
                {
                    return None;
                }
                if action.by_site == 0 || self.site == 0 || action.by_site == self.site {
                    if let Some((before_names, _)) = &edit.names {
                        pending_names_restore = Some(before_names.clone());
                    }
                }
            }
            if !self.done.last()?.stamp().link_matches(wb, false) { return None; }
            let entry = self.done.last()?;
            if !entry.can_replay_move(wb, false, &mut guard)
                || !entry.image_replay_matches(wb, false, &mut guard) { return None; }
            let entry_id = entry.id();
            let result = self.undo(&mut wb.sheets, guard)?;
            if let Some(before_names) = pending_names_restore {
                wb.names = before_names;
                wb.names_dirty = true;
                self.last_needs_recalc = true;
            }
            self.apply_workbook_meta_syncs(wb);
            self.rebuild_filter_visibility(wb);
            if result.coord_changed && (result.skipped == 0 || !result.touched.is_empty()) {
                wb.bump_coord_epoch();
            }
            if let Some(entry) = self.undone.last_mut().filter(|e| e.id() == entry_id) {
                let before_sources = wb.sources.clone();
                if result.skipped == 0 && !result.merge_conflict {
                    entry.stamp().replay_link(wb, false);
                    entry.stamp().replay_image(wb, false);
                    self.last_meta_sync.extend(entry.stamp().replay_row_heights(wb, false));
                } else {
                    entry.stamp_mut().link_source = None;
                }
                if let Some(sizes) = &result.refresh_sizes {
                    for (name, rows, cols) in sizes {
                        if let Some(src) = wb.sources.iter_mut().find(|s| &s.name == name) {
                            src.rows = *rows;
                            src.cols = *cols;
                        }
                    }
                }
                if wb.sources != before_sources {
                    self.last_meta_sync.push((
                        0,
                        crate::sync::SheetMetaKind::ExternalSources {
                            before: before_sources,
                            after: wb.sources.clone(),
                        },
                    ));
                }
                if !result.merge_conflict && let Some(refs) = &mut entry.stamp_mut().move_refs {
                    self.last_needs_recalc |= refs.replay(wb, false);
                }
            }
            return Some(result);
        }
        if self.done.last().is_some_and(|a| a.by_site() != 0 && self.site != 0 && a.by_site() != self.site) { return None; }
        if let Some(Entry::ChartDiff(_, diff)) = self.done.last() {
            let applied = diff.apply(wb, false);
            let popped = self.pop_done()?;
            self.commit_undo_entry(Some(popped));
            return Some(applied);
        }
        if let Some(Entry::Tx(_, action)) = self.done.last_mut() {
            if let crate::tx::TxDelta::DiagonalHeader(edit) = &action.delta {
                let si = wb.sheets.iter().position(|s| s.identity == edit.sheet_id)?;
                let (r, c) = edit.anchor;
                let blank = Cell::default();
                let live = wb.sheets[si].authored_input(r, c);
                let cur = live.as_deref().unwrap_or(&blank);
                if !guard(si, r, c, cur) {
                    return None;
                }
            }
            let (applied, needs_recalc) = action.apply_workbook(wb, false, self.site != 0)?;
            self.last_needs_recalc |= needs_recalc;
            let popped = self.pop_done()?;
            self.commit_undo_entry(Some(popped));
            return Some(applied);
        }
        None
    }

    pub fn redo_workbook(
        &mut self,
        wb: &mut Workbook,
        guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<Applied> {
        self.redo_workbook_with_access(wb, |_, pr| !pr.has_password(), guard)
    }

    pub fn redo_workbook_with_access(
        &mut self,
        wb: &mut Workbook,
        range_allowed: impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
        mut guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<Applied> {
        self.settle_before_replay(BudgetAnchor::UndoneTop);
        self.last_meta_sync.clear();
        self.last_needs_recalc = false;
        self.last_external_links_changed = false;
        self.last_filter_adv_explicit = false;
        self.last_atomic_refused = false;
        if self.check_next_protection(wb, true, &range_allowed).is_err() {
            return None;
        }
        if matches!(
            self.undone.last(),
            Some(Entry::Tx(_, tx))
                if matches!(
                    tx.delta,
                    crate::tx::TxDelta::DefinedNames { .. }
                        | crate::tx::TxDelta::Table { .. }
                        | crate::tx::TxDelta::BreakLink(_)
                )
        ) {
            if self.undone.last().is_some_and(|a| a.by_site() != 0 && self.site != 0 && a.by_site() != self.site) {
                return None;
            }
            if let Some(Entry::Tx(_, tx)) = self.undone.last()
                && let crate::tx::TxDelta::BreakLink(edit) = &tx.delta
            {
                if !edit.matches_and_guards(wb, true, &mut guard) {
                    return None;
                }
                let prev_links = wb.links.clone();
                let prev_removed = wb.links_removed;
                let touched = edit.apply(wb, true);
                let total_touched = touched.len();
                let label = tx.label.clone();
                let focus = tx.focus;
                self.last_needs_recalc = true;
                self.last_external_links_changed = true;
                self.last_meta_sync.push((
                    0,
                    crate::sync::SheetMetaKind::ExternalLinks {
                        before: prev_links,
                        after: wb.links.clone(),
                        removed_before: prev_removed,
                        removed_after: wb.links_removed,
                    },
                ));
                let popped = self.pop_undone()?;
                self.commit_redo_entry(Some(popped));
                return Some(Applied {
                    touched,
                    style_changes: Vec::new(),
                    label,
                    focus,
                    skipped: 0,
                    structural: false,
                    coord_changed: false,
                    refresh_sizes: None,
                    merge_changes: Vec::new(),
                    merge_conflict: false,
                    total_touched,
                    recalc_journal: None,
                    style_only: false,
                });
            }
            if let Some(Entry::Tx(_, tx)) = self.undone.last()
                && let crate::tx::TxDelta::Table { patch, .. } = &tx.delta
            {
                let blank = Cell::default();
                for c in patch.cells() {
                    let sh = wb.sheets.get(c.sheet)?;
                    let live = sh.authored_input(c.row, c.col);
                    let cur = live.as_deref().unwrap_or(&blank);
                    if !guard(c.sheet, c.row, c.col, cur) {
                        return None;
                    }
                }
            }
            let Some(Entry::Tx(_, action)) = self.undone.last_mut() else { unreachable!() };
            let (applied, needs_recalc) = action.apply_workbook(wb, true, self.site != 0)?;
            self.last_needs_recalc |= needs_recalc;
            let popped = self.pop_undone()?;
            self.commit_redo_entry(Some(popped));
            return Some(applied);
        }
        if !self.redo_is_structure() {
            let mut pending_names_restore = None;
            if let Some(Entry::Tx(_, action)) = self.undone.last()
                && let crate::tx::TxDelta::Meta(edit) = &action.delta
            {
                if edit.is_sheet_filter_edit()
                    && !edit.is_explicit_hidden_filter()
                    && wb.has_in_place_advanced_filter(edit.sheet)
                {
                    return None;
                }
                if (!edit.kinds.is_empty() || !edit.batch_tab_colors.is_empty())
                    && !edit.kinds_match(wb, true)
                {
                    return None;
                }
                if action.by_site == 0 || self.site == 0 || action.by_site == self.site {
                    if let Some((_, after_names)) = &edit.names {
                        pending_names_restore = Some(after_names.clone());
                    }
                }
            }
            if !self.undone.last()?.stamp().link_matches(wb, true) { return None; }
            let entry = self.undone.last()?;
            if !entry.can_replay_move(wb, true, &mut guard)
                || !entry.image_replay_matches(wb, true, &mut guard) { return None; }
            let entry_id = entry.id();
            let result = self.redo(&mut wb.sheets, guard)?;
            if let Some(after_names) = pending_names_restore {
                wb.names = after_names;
                wb.names_dirty = true;
                self.last_needs_recalc = true;
            }
            self.apply_workbook_meta_syncs(wb);
            self.rebuild_filter_visibility(wb);
            if result.coord_changed && (result.skipped == 0 || !result.touched.is_empty()) {
                wb.bump_coord_epoch();
            }
            if let Some(entry) = self.done.last_mut().filter(|e| e.id() == entry_id) {
                let before_sources = wb.sources.clone();
                if result.skipped == 0 && !result.merge_conflict {
                    entry.stamp().replay_link(wb, true);
                    entry.stamp().replay_image(wb, true);
                    self.last_meta_sync.extend(entry.stamp().replay_row_heights(wb, true));
                } else {
                    entry.stamp_mut().link_source = None;
                }
                if let Some(sizes) = &result.refresh_sizes {
                    for (name, rows, cols) in sizes {
                        if let Some(src) = wb.sources.iter_mut().find(|s| &s.name == name) {
                            src.rows = *rows;
                            src.cols = *cols;
                        }
                    }
                }
                if wb.sources != before_sources {
                    self.last_meta_sync.push((
                        0,
                        crate::sync::SheetMetaKind::ExternalSources {
                            before: before_sources,
                            after: wb.sources.clone(),
                        },
                    ));
                }
                if !result.merge_conflict && let Some(refs) = &mut entry.stamp_mut().move_refs {
                    self.last_needs_recalc |= refs.replay(wb, true);
                }
            }
            return Some(result);
        }
        if self.undone.last().is_some_and(|a| a.by_site() != 0 && self.site != 0 && a.by_site() != self.site) { return None; }
        if let Some(Entry::ChartDiff(_, diff)) = self.undone.last() {
            let applied = diff.apply(wb, true);
            let popped = self.pop_undone()?;
            self.commit_redo_entry(Some(popped));
            return Some(applied);
        }
        if let Some(Entry::Tx(_, action)) = self.undone.last_mut() {
            if let crate::tx::TxDelta::DiagonalHeader(edit) = &action.delta {
                let si = wb.sheets.iter().position(|s| s.identity == edit.sheet_id)?;
                let (r, c) = edit.anchor;
                let blank = Cell::default();
                let live = wb.sheets[si].authored_input(r, c);
                let cur = live.as_deref().unwrap_or(&blank);
                if !guard(si, r, c, cur) {
                    return None;
                }
            }
            let (applied, needs_recalc) = action.apply_workbook(wb, true, self.site != 0)?;
            self.last_needs_recalc |= needs_recalc;
            let popped = self.pop_undone()?;
            self.commit_redo_entry(Some(popped));
            return Some(applied);
        }
        None
    }

    /// 撤销一步。`guard` 返回 false 的格子会被跳过（协作时不覆盖别人的新改动）。
    pub fn undo(
        &mut self,
        sheets: &mut [Sheet],
        mut guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<Applied> {
        self.settle_before_replay(BudgetAnchor::DoneTop);
        if self.undo_is_structure()
            || matches!(
                self.done.last(),
                Some(Entry::Tx(_, tx))
                    if matches!(
                        tx.delta,
                        crate::tx::TxDelta::RoomPatch { .. }
                            | crate::tx::TxDelta::DefinedNames { .. }
                            | crate::tx::TxDelta::Table { .. }
                            | crate::tx::TxDelta::BreakLink(_)
                    )
            )
        {
            return None;
        }
        // 只撤自己的：栈顶不是我的动作就不动（也不丢，免得误删历史）
        if self
            .done
            .last()
            .map(|a| a.by_site() != 0 && self.site != 0 && a.by_site() != self.site)
            .unwrap_or(false)
        {
            return None;
        }
        let site = self.site;
        if let Some(Entry::Tx(_, action)) = self.done.last_mut() {
            match &action.delta {
                crate::tx::TxDelta::SparseShift { .. } => {
                    let applied = action.apply_sparse_shift(sheets, false, guard)?;
                    if applied.skipped == 0 {
                        let popped = self.pop_done()?;
                        self.commit_undo_entry(Some(popped));
                    }
                    return Some(applied);
                }
                crate::tx::TxDelta::CellBatch { .. } => {
                    let has_overwritten_spills = matches!(
                        &action.delta,
                        crate::tx::TxDelta::CellBatch { overwritten_spills, .. }
                            if !overwritten_spills.is_empty()
                    );
                    let (applied, keep, touched_spilled, meta_sync, atomic_refused) =
                        action.apply_cell_batch(sheets, false, &mut guard)?;
                    if atomic_refused {
                        self.last_atomic_refused = true;
                        return Some(applied);
                    }
                    if !meta_sync.is_empty() {
                        self.last_meta_sync.extend(meta_sync);
                        self.last_needs_recalc = true;
                    }
                    if (has_overwritten_spills || touched_spilled) && !applied.touched.is_empty() {
                        self.last_needs_recalc = true;
                    }
                    let entry = self.pop_done()?;
                    self.commit_undo_entry(keep.then_some(entry));
                    return Some(applied);
                }
                crate::tx::TxDelta::CowBatch(_) => return None,
                crate::tx::TxDelta::DataTable { .. } => {
                    let (applied, keep, array_sync, atomic_refused) =
                        action.apply_data_table(sheets, false, &mut guard)?;
                    if atomic_refused {
                        self.last_atomic_refused = true;
                        return Some(applied);
                    }
                    let changed_arrays = array_sync.is_some();
                    if let Some(sync) = array_sync {
                        self.last_meta_sync.push(sync);
                    }
                    if !applied.touched.is_empty() || changed_arrays {
                        self.last_needs_recalc = true;
                    }
                    let entry = self.pop_done()?;
                    self.commit_undo_entry(keep.then_some(entry));
                    return Some(applied);
                }
                crate::tx::TxDelta::Meta(edit) => {
                    // A peer may have changed this table since our action. Leave the
                    // history in place if its precondition no longer holds.
                    if !edit.filter_matches(sheets, false) { return None; }
                    let adv_explicit = edit.filter_adv_flags.is_some();
                    let mut entry = self.pop_done()?;
                    let Entry::Tx(_, ref mut action) = entry else { unreachable!() };
                    let (applied, keep, syncs, needs_recalc) =
                        action.apply_meta(sheets, false, &mut guard)?;
                    self.last_filter_adv_explicit = adv_explicit;
                    self.last_needs_recalc |= needs_recalc;
                    self.last_meta_sync = syncs;
                    self.commit_undo_entry(keep.then_some(entry));
                    return Some(applied);
                }
                _ => return None,
            }
        }
        if let Some(Entry::ShapeDiff(_, diff)) = self.done.last() {
            let applied = diff.apply(sheets, false);
            let entry = self.pop_done()?;
            self.commit_undo_entry(Some(entry));
            return Some(applied);
        }
        if let Some(Entry::NumericSort(stamp, action)) = self.done.last_mut() {
            let (applied, meta_sync) = action.apply(site, stamp, sheets, false, guard);
            self.last_meta_sync = meta_sync;
            let entry = self.pop_done()?;
            let keep = !applied.touched.is_empty() || !self.last_meta_sync.is_empty();
            self.commit_undo_entry(keep.then_some(entry));
            return Some(applied);
        }
        if let Some(Entry::CowBatch(stamp, action)) = self.done.last_mut() {
            let (applied, keep, meta_sync, touched_spilled) = action.apply(site, stamp, sheets, false, guard)?;
            if applied.merge_conflict {
                return Some(applied);
            }
            if touched_spilled && !applied.touched.is_empty() {
                self.last_needs_recalc = true;
            }
            self.last_meta_sync = meta_sync;
            let entry = self.pop_done()?;
            self.commit_undo_entry(keep.then_some(entry));
            return Some(applied);
        }
        let Entry::Cells(id, mut cell_entry) = self.pop_done()? else { unreachable!() };
        let CellsEntry { action, permutation, arrays, notes, inherited_before } = &mut *cell_entry;
        let mut touched = Vec::new();
        let mut skipped = 0;
        let mut merge_changes = Vec::new();
        let mut style_changes = Vec::new();
        if (action.pictures.is_some() || action.shapes.is_some())
            && action.deltas.is_empty()
            && action.merges.is_none()
            && action.snap_before.is_none()
            && arrays.is_empty()
            && notes.is_none()
        {
            if let Some(p) = action.pictures.clone() {
                if let Some(sheet) = sheets.get_mut(p.sheet) {
                    sheet.pictures = p.before;
                    for &(id, before, _) in &p.chart_depths {
                        if let Some(ch) = sheet.charts.iter_mut().find(|ch| ch.uid.raw() == id) {
                            ch.picture_depth = before;
                            sheet.charts_dirty = true;
                        }
                    }
                    sheet.pictures_dirty = true;
                }
            }
            if let Some(sh) = action.shapes.clone() {
                if let Some(sheet) = sheets.get_mut(sh.sheet) {
                    sheet.textboxes = sh.before;
                    sheet.textboxes_dirty = true;
                }
            }
            let applied = Applied {
                touched: Vec::new(),
                label: action.label.clone(),
                focus: action.focus,
                skipped: 0,
                structural: false,
                coord_changed: false,
                refresh_sizes: None,
                style_changes, merge_changes,
                merge_conflict: false,
                total_touched: 0,
                recalc_journal: None,
                style_only: false,
            };
            self.commit_undo_entry(Some(Entry::Cells(id, cell_entry)));
            return Some(applied);
        }
        let merged = action.merges.as_ref().map(|edit| {
            edit.apply_to_owned_cells(sheets, &action.deltas, &mut guard, false)
        });
        let merge_conflict = matches!(merged, Some(None));
        if let Some(Some(changes)) = merged { merge_changes = changes; }
        if merge_conflict {
            let label = action.label.clone();
            let focus = action.focus;
            self.push_done(Entry::Cells(id, cell_entry));
            self.enforce_budget(HISTORY_PAYLOAD_BUDGET, BudgetAnchor::DoneTop);
            return Some(Applied { touched, label, focus, skipped: 0, structural: false, coord_changed: false, refresh_sizes: None, style_changes, merge_changes, merge_conflict: true, total_touched: 0, recalc_journal: None, style_only: false });
        }
        if let Some(snap) = action.snap_before.clone() {
            if let Some(sheet) = sheets.get_mut(snap.sheet) {
                restore_sheet(sheet, &snap);
            }
            touched.extend(snap.cells.iter().map(|(r, c, _, _)| (snap.sheet, *r, *c)));
            let total_touched = touched.len();
            let applied = Applied {
                touched,
                label: action.label.clone(),
                focus: action.focus,
                skipped,
                structural: true,
                coord_changed: true,
                refresh_sizes: action.refresh_sizes.clone().map(|(b, _)| b),
                style_changes, merge_changes,
                merge_conflict: false,
                total_touched,
                recalc_journal: None,
                style_only: false,
            };
            self.commit_undo_entry(Some(Entry::Cells(id, cell_entry)));
            return Some(applied);
        }
        let binding_conflicts = notes.as_ref()
            .map(|note| vm_conflicts(&note.vm, sheets, false))
            .unwrap_or_default();
        let changed_arrays: Vec<usize> = arrays
            .iter()
            .enumerate()
            .filter_map(|(ai, arr)| {
                (crate::peer_meta::canonical_legacy_arrays(&arr.before)
                    != crate::peer_meta::canonical_legacy_arrays(&arr.after))
                .then_some(ai)
            })
            .collect();
        if !changed_arrays.is_empty() {
            let mut arr_sheets = std::collections::HashSet::with_capacity(changed_arrays.len());
            let mut arr_conflict = binding_conflicts.iter().any(|(s, _)|
                changed_arrays.iter().any(|&ai| arrays[ai].sheet == *s));
            for &ai in &changed_arrays {
                let arr = &arrays[ai];
                arr_sheets.insert(arr.sheet);
                let expected = crate::peer_meta::canonical_legacy_arrays(&arr.after);
                if sheets
                    .get(arr.sheet)
                    .is_none_or(|sh| crate::peer_meta::canonical_legacy_arrays(&sh.arrays) != expected)
                {
                    arr_conflict = true;
                    break;
                }
            }
            if !arr_conflict {
                for d in action.deltas.iter().rev() {
                    if !arr_sheets.contains(&d.sheet) {
                        continue;
                    }
                    if sheets
                        .get(d.sheet)
                        .is_none_or(|sh| action.merges.is_none() && !d.can_replay(sh, false, &mut guard))
                    {
                        arr_conflict = true;
                        break;
                    }
                }
            }
            if arr_conflict {
                let label = action.label.clone();
                let focus = action.focus;
                let skipped_cnt = action.deltas.len().max(1);
                self.push_done(Entry::Cells(id, cell_entry));
                self.enforce_budget(HISTORY_PAYLOAD_BUDGET, BudgetAnchor::DoneTop);
                self.last_atomic_refused = true;
                return Some(Applied {
                    touched: Vec::new(),
                    label,
                    focus,
                    skipped: skipped_cnt,
                    structural: false,
                    coord_changed: false,
                    refresh_sizes: None,
                    style_changes: Vec::new(),
                    merge_changes: Vec::new(),
                    merge_conflict: false,
                    total_touched: 0,
                    recalc_journal: None,
                    style_only: false,
                });
            }
        }
        let mut excluded = std::collections::HashSet::new();
        let mut touched_spilled = false;
        let mut any_input_changed = false;
        for (i, d) in action.deltas.iter().enumerate().rev() {
            if !binding_conflicts.is_empty() && binding_conflicts.contains(&(d.sheet, (d.row, d.col))) {
                excluded.insert(i);
                continue;
            }
            let Some(sheet) = sheets.get_mut(d.sheet) else { excluded.insert(i); continue };
            if action.merges.is_none() && !d.can_replay(sheet, false, &mut guard) {
                excluded.insert(i);
                continue;
            }
            if sheet.input_state(d.row, d.col).is_spill_tail() || d.dynamic.is_some() {
                touched_spilled = true;
            }
            if crate::tx::delta_changes_input(d, false) {
                any_input_changed = true;
            }
            d.replay_with_spill(
                sheet, false, None, was_inherited(inherited_before, d), &mut style_changes,
            );
            touched.push((d.sheet,d.row,d.col));
        }
        if touched_spilled && !touched.is_empty() {
            self.last_needs_recalc = true;
        }
        let mut array_syncs = Vec::new();
        for &ai in &changed_arrays {
            let arr = &arrays[ai];
            let before = sheets.get(arr.sheet).map(|s| s.arrays.clone());
            arr.apply(sheets, false, &mut touched);
            if let Some(b) = before
                && let Some(after) = sheets.get(arr.sheet).map(|s| s.arrays.clone())
            {
                let cb = crate::peer_meta::canonical_legacy_arrays(&b);
                let ca = crate::peer_meta::canonical_legacy_arrays(&after);
                if cb != ca {
                    array_syncs.push((
                        arr.sheet,
                        crate::sync::SheetMetaKind::LegacyArrays {
                            before: cb,
                            after: ca,
                        },
                    ));
                }
            }
        }
        skipped = excluded.len();
        if skipped == 0 || !touched.is_empty() || action.deltas.is_empty() {
            if let Some(p) = action.pictures.clone() {
                if let Some(sheet) = sheets.get_mut(p.sheet) {
                    sheet.pictures = p.before;
                    for &(cid, before, _) in &p.chart_depths {
                        if let Some(ch) = sheet.charts.iter_mut().find(|ch| ch.uid.raw() == cid) {
                            ch.picture_depth = before;
                            sheet.charts_dirty = true;
                        }
                    }
                    sheet.pictures_dirty = true;
                }
            }
            if let Some(sh) = action.shapes.clone() {
                if let Some(sheet) = sheets.get_mut(sh.sheet) {
                    sheet.textboxes = sh.before;
                    sheet.textboxes_dirty = true;
                }
            }
        }
        if let Some(note_edit) = notes.as_mut() {
            if skipped == 0 || !touched.is_empty() || action.deltas.is_empty() {
                note_edit.exclude_skipped_vm(&action.deltas, &excluded, &binding_conflicts);
                self.last_meta_sync = note_edit.apply_history(sheets, false, &mut skipped);
            }
        }
        if !array_syncs.is_empty() {
            self.last_meta_sync.extend(array_syncs);
            self.last_needs_recalc = true;
        }
        if skipped != 0 {
            let mut i = 0;
            action.deltas.retain(|_| { let keep = !excluded.contains(&i); i += 1; keep });
            *permutation = None;
        }
        let total_touched = touched.len();
        let has_notes = notes.as_ref().is_some_and(|n| !n.is_empty());
        let style_only = !any_input_changed
            && !touched_spilled
            && action.merges.is_none()
            && changed_arrays.is_empty()
            && !has_notes
            && action.pictures.is_none()
            && action.shapes.is_none()
            && action.refresh_sizes.is_none()
            && id.move_refs.is_none()
            && id.link_source.is_none();
        let applied = Applied {
            touched,
            label: action.label.clone(),
            focus: action.focus,
            skipped,
            structural: false,
            coord_changed: false,
            refresh_sizes: action.refresh_sizes.clone().map(|(b, _)| b),
            style_changes, merge_changes,
            merge_conflict: false,
            total_touched,
            recalc_journal: None,
            style_only,
        };
        let keep = !action.is_empty()
            || !changed_arrays.is_empty()
            || has_notes
            || id.move_refs.is_some()
            || id.link_source.is_some();
        self.commit_undo_entry(keep.then_some(Entry::Cells(id, cell_entry)));
        Some(applied)
    }

    /// 重做一步
    pub fn redo(
        &mut self,
        sheets: &mut [Sheet],
        mut guard: impl FnMut(usize, u32, u32, &Cell) -> bool,
    ) -> Option<Applied> {
        self.settle_before_replay(BudgetAnchor::UndoneTop);
        if self.redo_is_structure()
            || matches!(
                self.undone.last(),
                Some(Entry::Tx(_, tx))
                    if matches!(
                        tx.delta,
                        crate::tx::TxDelta::RoomPatch { .. }
                            | crate::tx::TxDelta::DefinedNames { .. }
                            | crate::tx::TxDelta::Table { .. }
                            | crate::tx::TxDelta::BreakLink(_)
                    )
            )
        {
            return None;
        }
        if self
            .undone
            .last()
            .map(|a| a.by_site() != 0 && self.site != 0 && a.by_site() != self.site)
            .unwrap_or(false)
        {
            return None;
        }
        let site = self.site;
        if let Some(Entry::Tx(_, action)) = self.undone.last_mut() {
            match &action.delta {
                crate::tx::TxDelta::SparseShift { .. } => {
                    let applied = action.apply_sparse_shift(sheets, true, guard)?;
                    if applied.skipped == 0 {
                        let popped = self.pop_undone()?;
                        self.commit_redo_entry(Some(popped));
                    }
                    return Some(applied);
                }
                crate::tx::TxDelta::CellBatch { .. } => {
                    let has_overwritten_spills = matches!(
                        &action.delta,
                        crate::tx::TxDelta::CellBatch { overwritten_spills, .. }
                            if !overwritten_spills.is_empty()
                    );
                    let (applied, keep, touched_spilled, meta_sync, atomic_refused) =
                        action.apply_cell_batch(sheets, true, &mut guard)?;
                    if atomic_refused {
                        self.last_atomic_refused = true;
                        return Some(applied);
                    }
                    if !meta_sync.is_empty() {
                        self.last_meta_sync.extend(meta_sync);
                        self.last_needs_recalc = true;
                    }
                    if (has_overwritten_spills || touched_spilled) && !applied.touched.is_empty() {
                        self.last_needs_recalc = true;
                    }
                    let entry = self.pop_undone()?;
                    self.commit_redo_entry(keep.then_some(entry));
                    return Some(applied);
                }
                crate::tx::TxDelta::CowBatch(_) => return None,
                crate::tx::TxDelta::DataTable { .. } => {
                    let (applied, keep, array_sync, atomic_refused) =
                        action.apply_data_table(sheets, true, &mut guard)?;
                    if atomic_refused {
                        self.last_atomic_refused = true;
                        return Some(applied);
                    }
                    let changed_arrays = array_sync.is_some();
                    if let Some(sync) = array_sync {
                        self.last_meta_sync.push(sync);
                    }
                    if !applied.touched.is_empty() || changed_arrays {
                        self.last_needs_recalc = true;
                    }
                    let entry = self.pop_undone()?;
                    self.commit_redo_entry(keep.then_some(entry));
                    return Some(applied);
                }
                crate::tx::TxDelta::Meta(edit) => {
                    // A peer may have changed this table since our action. Leave the
                    // history in place if its precondition no longer holds.
                    if !edit.filter_matches(sheets, true) { return None; }
                    let adv_explicit = edit.filter_adv_flags.is_some();
                    let mut entry = self.pop_undone()?;
                    let Entry::Tx(_, ref mut action) = entry else { unreachable!() };
                    let (applied, keep, syncs, needs_recalc) =
                        action.apply_meta(sheets, true, &mut guard)?;
                    self.last_filter_adv_explicit = adv_explicit;
                    self.last_needs_recalc |= needs_recalc;
                    self.last_meta_sync = syncs;
                    self.commit_redo_entry(keep.then_some(entry));
                    return Some(applied);
                }
                _ => return None,
            }
        }
        if let Some(Entry::ShapeDiff(_, diff)) = self.undone.last() {
            let applied = diff.apply(sheets, true);
            let entry = self.pop_undone()?;
            self.commit_redo_entry(Some(entry));
            return Some(applied);
        }
        if let Some(Entry::NumericSort(stamp, action)) = self.undone.last_mut() {
            let (applied, meta_sync) = action.apply(site, stamp, sheets, true, guard);
            self.last_meta_sync = meta_sync;
            let entry = self.pop_undone()?;
            let keep = !applied.touched.is_empty() || !self.last_meta_sync.is_empty();
            self.commit_redo_entry(keep.then_some(entry));
            return Some(applied);
        }
        if let Some(Entry::CowBatch(stamp, action)) = self.undone.last_mut() {
            let (applied, keep, meta_sync, touched_spilled) = action.apply(site, stamp, sheets, true, guard)?;
            if applied.merge_conflict {
                return Some(applied);
            }
            if touched_spilled && !applied.touched.is_empty() {
                self.last_needs_recalc = true;
            }
            self.last_meta_sync = meta_sync;
            let entry = self.pop_undone()?;
            self.commit_redo_entry(keep.then_some(entry));
            return Some(applied);
        }
        let Entry::Cells(id, mut cell_entry) = self.pop_undone()? else { unreachable!() };
        let CellsEntry { action, permutation, arrays, notes, inherited_before } = &mut *cell_entry;
        let mut touched = Vec::new();
        let mut skipped = 0;
        let mut merge_changes = Vec::new();
        let mut style_changes = Vec::new();
        if (action.pictures.is_some() || action.shapes.is_some())
            && action.deltas.is_empty()
            && action.merges.is_none()
            && action.snap_after.is_none()
            && arrays.is_empty()
            && notes.is_none()
        {
            if let Some(p) = action.pictures.clone() {
                if let Some(sheet) = sheets.get_mut(p.sheet) {
                    sheet.pictures = p.after;
                    for &(id, _, after) in &p.chart_depths {
                        if let Some(ch) = sheet.charts.iter_mut().find(|ch| ch.uid.raw() == id) {
                            ch.picture_depth = after;
                            sheet.charts_dirty = true;
                        }
                    }
                    sheet.pictures_dirty = true;
                }
            }
            if let Some(sh) = action.shapes.clone() {
                if let Some(sheet) = sheets.get_mut(sh.sheet) {
                    sheet.textboxes = sh.after;
                    sheet.textboxes_dirty = true;
                }
            }
            let applied = Applied {
                touched: Vec::new(),
                label: action.label.clone(),
                focus: action.focus,
                skipped: 0,
                structural: false,
                coord_changed: false,
                refresh_sizes: action.refresh_sizes.clone().map(|(_, a)| a),
                style_changes, merge_changes,
                merge_conflict: false,
                total_touched: 0,
                recalc_journal: None,
                style_only: false,
            };
            self.commit_redo_entry(Some(Entry::Cells(id, cell_entry)));
            return Some(applied);
        }
        let merged = action.merges.as_ref().map(|edit| {
            edit.apply_to_owned_cells(sheets, &action.deltas, &mut guard, true)
        });
        let merge_conflict = matches!(merged, Some(None));
        if let Some(Some(changes)) = merged { merge_changes = changes; }
        if merge_conflict {
            let label = action.label.clone();
            let focus = action.focus;
            self.push_undone(Entry::Cells(id, cell_entry));
            self.enforce_budget(HISTORY_PAYLOAD_BUDGET, BudgetAnchor::UndoneTop);
            return Some(Applied { touched, label, focus, skipped: 0, structural: false, coord_changed: false, refresh_sizes: None, style_changes, merge_changes, merge_conflict: true, total_touched: 0, recalc_journal: None, style_only: false });
        }
        if let Some(snap) = action.snap_after.clone() {
            if let Some(sheet) = sheets.get_mut(snap.sheet) {
                restore_sheet(sheet, &snap);
            }
            touched.extend(snap.cells.iter().map(|(r, c, _, _)| (snap.sheet, *r, *c)));
            let total_touched = touched.len();
            let applied = Applied {
                touched,
                label: action.label.clone(),
                focus: action.focus,
                skipped,
                structural: true,
                coord_changed: true,
                refresh_sizes: action.refresh_sizes.clone().map(|(_, a)| a),
                style_changes, merge_changes,
                merge_conflict: false,
                total_touched,
                recalc_journal: None,
                style_only: false,
            };
            self.commit_redo_entry(Some(Entry::Cells(id, cell_entry)));
            return Some(applied);
        }
        let binding_conflicts = notes.as_ref()
            .map(|note| vm_conflicts(&note.vm, sheets, true))
            .unwrap_or_default();
        let changed_arrays: Vec<usize> = arrays
            .iter()
            .enumerate()
            .filter_map(|(ai, arr)| {
                (crate::peer_meta::canonical_legacy_arrays(&arr.before)
                    != crate::peer_meta::canonical_legacy_arrays(&arr.after))
                .then_some(ai)
            })
            .collect();
        if !changed_arrays.is_empty() {
            let mut arr_sheets = std::collections::HashSet::with_capacity(changed_arrays.len());
            let mut arr_conflict = binding_conflicts.iter().any(|(s, _)|
                changed_arrays.iter().any(|&ai| arrays[ai].sheet == *s));
            for &ai in &changed_arrays {
                let arr = &arrays[ai];
                arr_sheets.insert(arr.sheet);
                let expected = crate::peer_meta::canonical_legacy_arrays(&arr.before);
                if sheets
                    .get(arr.sheet)
                    .is_none_or(|sh| crate::peer_meta::canonical_legacy_arrays(&sh.arrays) != expected)
                {
                    arr_conflict = true;
                    break;
                }
            }
            if !arr_conflict {
                let blank_guard = Cell::default();
                for d in action.deltas.iter() {
                    if !arr_sheets.contains(&d.sheet) {
                        continue;
                    }
                    let ok = sheets.get(d.sheet).is_some_and(|sh| {
                        if action.merges.is_some() {
                            return true;
                        }
                        let live_spill = sh.spilled.contains(&CellRef::new(d.row, d.col));
                        let is_cse_tail = live_spill
                            && changed_arrays.iter().any(|&ai| {
                                arrays[ai].sheet == d.sheet
                                    && is_cse_array_tail(&arrays[ai].before, d.row, d.col)
                            });
                        if is_cse_tail {
                            !sh.rich.contains_key(&(d.row, d.col))
                                && (d.before_style == d.after_style
                                    || sh.style_of(d.row, d.col) == d.before_style)
                                && guard(d.sheet, d.row, d.col, &blank_guard)
                        } else {
                            d.can_replay(sh, true, &mut guard)
                        }
                    });
                    if !ok {
                        arr_conflict = true;
                        break;
                    }
                }
            }
            if arr_conflict {
                let label = action.label.clone();
                let focus = action.focus;
                let skipped_cnt = action.deltas.len().max(1);
                self.push_undone(Entry::Cells(id, cell_entry));
                self.enforce_budget(HISTORY_PAYLOAD_BUDGET, BudgetAnchor::UndoneTop);
                self.last_atomic_refused = true;
                return Some(Applied {
                    touched: Vec::new(),
                    label,
                    focus,
                    skipped: skipped_cnt,
                    structural: false,
                    coord_changed: false,
                    refresh_sizes: None,
                    style_changes: Vec::new(),
                    merge_changes: Vec::new(),
                    merge_conflict: false,
                    total_touched: 0,
                    recalc_journal: None,
                    style_only: false,
                });
            }
        }
        let mut excluded = std::collections::HashSet::new();
        let mut touched_spilled = false;
        let mut any_input_changed = false;
        let blank_guard = Cell::default();
        for (i, d) in action.deltas.iter().enumerate() {
            if !binding_conflicts.is_empty() && binding_conflicts.contains(&(d.sheet, (d.row, d.col))) {
                excluded.insert(i);
                continue;
            }
            let Some(sheet) = sheets.get_mut(d.sheet) else { excluded.insert(i); continue };
            let live_spill = sheet.spilled.contains(&CellRef::new(d.row, d.col));
            let is_cse_tail = live_spill
                && changed_arrays.iter().any(|&ai| {
                    arrays[ai].sheet == d.sheet
                        && is_cse_array_tail(&arrays[ai].before, d.row, d.col)
                });
            let can_replay_cell = if was_inherited(inherited_before, d)
                && sheet.explicit_style_of(d.row, d.col).is_some()
            {
                false
            } else if action.merges.is_some() {
                true
            } else if is_cse_tail {
                !sheet.rich.contains_key(&(d.row, d.col))
                    && (d.before_style == d.after_style
                        || sheet.style_of(d.row, d.col) == d.before_style)
                    && guard(d.sheet, d.row, d.col, &blank_guard)
            } else {
                d.can_replay(sheet, true, &mut guard)
            };
            if !can_replay_cell {
                excluded.insert(i);
                continue;
            }
            if live_spill || d.dynamic.is_some() {
                touched_spilled = true;
            }
            if crate::tx::delta_changes_input(d, false) {
                any_input_changed = true;
            }
            d.replay_with_spill(
                sheet,
                true,
                is_cse_tail.then_some(false),
                false,
                &mut style_changes,
            );
            touched.push((d.sheet,d.row,d.col));
        }
        if touched_spilled && !touched.is_empty() {
            self.last_needs_recalc = true;
        }
        let mut array_syncs = Vec::new();
        for &ai in &changed_arrays {
            let arr = &arrays[ai];
            let before = sheets.get(arr.sheet).map(|s| s.arrays.clone());
            arr.apply(sheets, true, &mut touched);
            if let Some(b) = before
                && let Some(after) = sheets.get(arr.sheet).map(|s| s.arrays.clone())
            {
                let cb = crate::peer_meta::canonical_legacy_arrays(&b);
                let ca = crate::peer_meta::canonical_legacy_arrays(&after);
                if cb != ca {
                    array_syncs.push((
                        arr.sheet,
                        crate::sync::SheetMetaKind::LegacyArrays {
                            before: cb,
                            after: ca,
                        },
                    ));
                }
            }
        }
        skipped = excluded.len();
        if skipped == 0 || !touched.is_empty() || action.deltas.is_empty() {
            if let Some(p) = action.pictures.clone() {
                if let Some(sheet) = sheets.get_mut(p.sheet) {
                    sheet.pictures = p.after;
                    for &(cid, _, after) in &p.chart_depths {
                        if let Some(ch) = sheet.charts.iter_mut().find(|ch| ch.uid.raw() == cid) {
                            ch.picture_depth = after;
                            sheet.charts_dirty = true;
                        }
                    }
                    sheet.pictures_dirty = true;
                }
            }
            if let Some(sh) = action.shapes.clone() {
                if let Some(sheet) = sheets.get_mut(sh.sheet) {
                    sheet.textboxes = sh.after;
                    sheet.textboxes_dirty = true;
                }
            }
        }
        if let Some(note_edit) = notes.as_mut() {
            if skipped == 0 || !touched.is_empty() || action.deltas.is_empty() {
                note_edit.exclude_skipped_vm(&action.deltas, &excluded, &binding_conflicts);
                self.last_meta_sync = note_edit.apply_history(sheets, true, &mut skipped);
            }
        }
        if !array_syncs.is_empty() {
            self.last_meta_sync.extend(array_syncs);
            self.last_needs_recalc = true;
        }
        if skipped != 0 {
            let mut i = 0;
            action.deltas.retain(|_| { let keep = !excluded.contains(&i); i += 1; keep });
            *permutation = None;
        }
        let total_touched = touched.len();
        let has_notes = notes.as_ref().is_some_and(|n| !n.is_empty());
        let style_only = !any_input_changed
            && !touched_spilled
            && action.merges.is_none()
            && changed_arrays.is_empty()
            && !has_notes
            && action.pictures.is_none()
            && action.shapes.is_none()
            && action.refresh_sizes.is_none()
            && id.move_refs.is_none()
            && id.link_source.is_none();
        let applied = Applied {
            touched,
            label: action.label.clone(),
            focus: action.focus,
            skipped,
            structural: false,
            coord_changed: false,
            refresh_sizes: action.refresh_sizes.clone().map(|(_, after)| after),
            style_changes, merge_changes,
            merge_conflict: false,
            total_touched,
            recalc_journal: None,
            style_only,
        };
        let keep = !action.is_empty()
            || !changed_arrays.is_empty()
            || has_notes
            || id.move_refs.is_some()
            || id.link_source.is_some();
        self.commit_redo_entry(keep.then_some(Entry::Cells(id, cell_entry)));
        Some(applied)
    }

    pub fn clear(&mut self) {
        self.discard_pending_local_redo();
        self.pending_compaction = false;
        self.last_filter_adv_explicit = false;
        self.last_atomic_refused = false;
        self.done.clear();
        self.undone.clear();
    }
}

#[inline]
fn is_cse_array_tail(
    arrays: &[(CellRef, (u32, u32, u32, u32))],
    row: u32,
    col: u32,
) -> bool {
    let k = CellRef::new(row, col);
    arrays.iter().any(|&(anchor, (r1, c1, r2, c2))| {
        anchor != k && row >= r1 && row <= r2 && col >= c1 && col <= c2
    })
}

#[inline]
fn prot_cell_locked(
    wb: &Workbook,
    sh: &Sheet,
    r: u32,
    c: u32,
    range_allowed: &impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
) -> bool {
    prot_cell_locked_in(wb, sh, sh, r, c, range_allowed)
}

/// Protection of `sh` applied to the cell styles of `styled`, an earlier state of the same sheet.
#[inline]
fn prot_cell_locked_in(
    wb: &Workbook,
    sh: &Sheet,
    styled: &Sheet,
    r: u32,
    c: u32,
    range_allowed: &impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
) -> bool {
    sh.protection.as_ref().is_some_and(|p| p.sheet)
        && wb.styles.get(styled.style_of(r, c)).locked
        && !prot_range_allows(sh, r, c, range_allowed)
}

fn prot_range_allows(
    sh: &Sheet,
    r: u32,
    c: u32,
    range_allowed: &impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
) -> bool {
    sh.protected_ranges
        .iter()
        .any(|pr| pr.contains(r, c) && range_allowed(sh.identity, pr))
}

/// Array regions present on only one side. The lists hold every array of the sheet.
fn changed_array_rects<K: Copy + Eq + std::hash::Hash>(
    before: &[(K, (u32, u32, u32, u32))],
    after: &[(K, (u32, u32, u32, u32))],
) -> Vec<(u32, u32, u32, u32)> {
    let old: HashSet<_> = before.iter().copied().collect();
    let new: HashSet<_> = after.iter().copied().collect();
    old.symmetric_difference(&new).map(|&(_, rect)| rect).collect()
}

/// Cells a partial shift passes over: the inserted or deleted block and what lies beyond it.
fn shift_ray(live: &Sheet, original: &Sheet, shift: &crate::refs::Shift) -> (u32, u32, u32, u32) {
    let end = shift.at.saturating_add(shift.n.saturating_sub(1));
    if let Some((r1, r2)) = shift.row_filter {
        let area = (r1, shift.at, r2, crate::sync::MAX_COLS - 1);
        let cells = live.iter_rect_views(area).map(|(k, _)| k.col);
        let styles = original.styles.iter_rect(area).map(|(k, _)| k.col);
        let last = cells.chain(styles).max().map_or(end, |c| c.max(end));
        (r1, shift.at, r2, last.min(crate::sync::MAX_COLS - 1))
    } else {
        let (c1, c2) = shift.col_filter.unwrap_or((0, crate::sync::MAX_COLS - 1));
        let area = (shift.at, c1, crate::sync::MAX_ROWS - 1, c2);
        let cells = live.iter_rect_views(area).map(|(k, _)| k.row);
        let styles = original.styles.iter_rect(area).map(|(k, _)| k.row);
        let last = cells.chain(styles).max().map_or(end, |r| r.max(end));
        (shift.at, c1, last.min(crate::sync::MAX_ROWS - 1), c2)
    }
}

fn prot_rect_has_locked(
    wb: &Workbook,
    sh: &Sheet,
    rect: (u32, u32, u32, u32),
    range_allowed: &impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
) -> bool {
    prot_rect_has_locked_in(wb, sh, sh, rect, range_allowed)
}

fn prot_rect_has_locked_in(
    wb: &Workbook,
    sh: &Sheet,
    styled: &Sheet,
    rect: (u32, u32, u32, u32),
    range_allowed: &impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
) -> bool {
    if !sh.protection.as_ref().is_some_and(|p| p.sheet) {
        return false;
    }
    let (r1, c1, r2, c2) = (
        rect.0.min(rect.2),
        rect.1.min(rect.3),
        rect.0.max(rect.2),
        rect.1.max(rect.3),
    );
    if sh.protected_ranges.iter().any(|pr| {
        range_allowed(sh.identity, pr)
            && pr.sqref.iter().any(|&(a, b, d, e)| {
                a.min(d) <= r1 && a.max(d) >= r2 && b.min(e) <= c1 && b.max(e) >= c2
            })
    }) {
        return false;
    }
    if prot_cell_locked_in(wb, sh, styled, r1, c1, range_allowed)
        || prot_cell_locked_in(wb, sh, styled, r2, c2, range_allowed)
    {
        return true;
    }
    let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
    if area <= 65_536 {
        for r in r1..=r2 {
            for c in c1..=c2 {
                if prot_cell_locked_in(wb, sh, styled, r, c, range_allowed) {
                    return true;
                }
            }
        }
        return false;
    }
    if styled.styles.iter_rect((r1, c1, r2, c2)).any(|(k, sid)| {
        wb.styles.get(sid).locked && prot_cell_locked_in(wb, sh, styled, k.row, k.col, range_allowed)
    }) {
        return true;
    }
    let default_locked = wb.styles.get(0).locked;
    let all_cols_unlocked = (c1..=c2).all(|c| {
        styled
            .col_styles
            .get(&c)
            .is_some_and(|&sid| !wb.styles.get(sid).locked)
    });
    if all_cols_unlocked {
        for sp in styled.row_styles.spans_in_range(r1, r2) {
            if !wb.styles.get(sp.style_id).locked {
                continue;
            }
            for r in sp.start.max(r1)..=sp.end.min(r2) {
                for c in c1..=c2 {
                    if prot_cell_locked_in(wb, sh, styled, r, c, range_allowed) {
                        return true;
                    }
                }
            }
        }
        return false;
    }
    for r in r1..=r2 {
        let row_locked = styled
            .row_styles
            .get(&r)
            .map_or(default_locked, |&sid| wb.styles.get(sid).locked);
        if row_locked {
            if prot_cell_locked_in(wb, sh, styled, r, c1, range_allowed)
                || prot_cell_locked_in(wb, sh, styled, r, c2, range_allowed)
            {
                return true;
            }
            for c in (c1 + 1)..c2 {
                if prot_cell_locked_in(wb, sh, styled, r, c, range_allowed) {
                    return true;
                }
            }
        } else if styled.row_styles.get(&r).is_none() {
            for (&c, &csid) in styled.col_styles.iter() {
                if c >= c1
                    && c <= c2
                    && wb.styles.get(csid).locked
                    && prot_cell_locked_in(wb, sh, styled, r, c, range_allowed)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn check_sheet_op(
    wb: &Workbook,
    si: usize,
    op: crate::protection::ProtOp,
    what: &str,
) -> Result<(), String> {
    let Some(sh) = wb.sheets.get(si) else {
        return Ok(());
    };
    if let Some(p) = &sh.protection
        && p.sheet
        && !p.can(op)
    {
        return Err(format!("工作表「{}」受保护，不能{what}", sh.name));
    }
    Ok(())
}

fn check_wb_structure_unlocked(wb: &Workbook, what: &str) -> Result<(), String> {
    if wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
        return Err(format!("工作簿结构受保护，不能{what}"));
    }
    Ok(())
}

fn check_notes_protection(
    wb: &Workbook,
    notes: &NoteUndoEdit,
    range_allowed: &impl Fn(u64, &crate::protection::ProtectedRange) -> bool,
) -> Result<(), String> {
    for &(si, (r, c), before, after) in &notes.vm {
        if before != after && let Some(sh) = wb.sheets.get(si)
            && prot_cell_locked(wb, sh, r, c, range_allowed)
        {
            return Err(format!("工作表「{}」受保护，不能编辑锁定单元格的图片", sh.name));
        }
    }
    for (si, (r, c), before, after) in &notes.notes {
        if before == after {
            continue;
        }
        if let Some(sh) = wb.sheets.get(*si)
            && prot_cell_locked(wb, sh, *r, *c, range_allowed)
        {
            return Err(format!("工作表「{}」受保护，不能编辑锁定单元格的批注", sh.name));
        }
    }
    for (si, (r, c), before, after) in &notes.threads {
        if before == after {
            continue;
        }
        if let Some(sh) = wb.sheets.get(*si)
            && prot_cell_locked(wb, sh, *r, *c, range_allowed)
        {
            return Err(format!("工作表「{}」受保护，不能编辑锁定单元格的批注会话", sh.name));
        }
    }
    for (si, (r, c), before, after) in &notes.links {
        if before == after {
            continue;
        }
        if let Some(sh) = wb.sheets.get(*si) {
            if prot_cell_locked(wb, sh, *r, *c, range_allowed) {
                return Err(format!("工作表「{}」受保护，不能编辑锁定单元格的超链接", sh.name));
            }
            for link in before.iter().chain(after) {
                if prot_rect_has_locked(wb, sh, link.rect((*r, *c)), range_allowed) {
                    return Err(format!("工作表「{}」受保护，不能编辑锁定单元格的超链接", sh.name));
                }
            }
        }
    }
    for (si, (r, c), before, after) in &notes.rich {
        if before == after {
            continue;
        }
        if let Some(sh) = wb.sheets.get(*si)
            && prot_cell_locked(wb, sh, *r, *c, range_allowed)
        {
            return Err(format!("工作表「{}」受保护，不能编辑锁定单元格", sh.name));
        }
    }
    Ok(())
}

fn journal_bbox(j: &crate::model::CellJournal) -> Option<(u32, u32, u32, u32)> {
    let mut r1 = u32::MAX;
    let mut c1 = u32::MAX;
    let mut r2 = 0u32;
    let mut c2 = 0u32;
    let mut any = false;
    for (&(pi, col), &bits) in j.page_masks() {
        if bits == [0; 4] {
            continue;
        }
        any = true;
        let base = pi * crate::store::PAGE_ROWS;
        let first_w = bits.iter().position(|&b| b != 0).unwrap();
        let last_w = bits.iter().rposition(|&b| b != 0).unwrap();
        let lo = base + (first_w as u32) * 64 + bits[first_w].trailing_zeros();
        let hi = base + (last_w as u32) * 64 + (63 - bits[last_w].leading_zeros());
        r1 = r1.min(lo);
        r2 = r2.max(hi);
        c1 = c1.min(col);
        c2 = c2.max(col);
    }
    any.then_some((r1, c1, r2, c2))
}

/// 收集一组格子的当前真实作者输入状态，供构造 Action 用。
/// 统一经 `Sheet::input_state` 采集（派生溢出尾格记为空白输入，不泄露计算缓存）；
/// `after` 延迟到 `finish` 中填充，避免在 `capture` 阶段把每个单元格白白深拷贝两遍。
pub fn capture(sheet: &Sheet, sheet_idx: usize, keys: &[(u32, u32)]) -> Vec<CellDelta> {
    let has_styles = !sheet.styles.is_empty()
        || !sheet.row_styles.is_empty()
        || !sheet.col_styles.is_empty();
    let has_dyn = !sheet.declared_dynamic_formulas.is_empty();
    if sheet.is_empty() && !has_styles && !has_dyn {
        let mut out = Vec::with_capacity(keys.len());
        for &(r, c) in keys {
            out.push(CellDelta {
                dynamic: None,
                sheet: sheet_idx,
                row: r,
                col: c,
                before: Cell::default(),
                after: Cell::default(),
                before_style: 0,
                after_style: 0,
            });
        }
        return out;
    }
    if sheet.spilled.is_empty() && !has_dyn {
        let cells = sheet.cells();
        let mut cached_pi = u32::MAX;
        let mut cached_page: Option<&std::sync::Arc<crate::store::Page>> = None;
        let mut out = Vec::with_capacity(keys.len());
        for &(r, c) in keys {
            let pi = r / crate::store::PAGE_ROWS;
            if pi != cached_pi {
                cached_pi = pi;
                cached_page = cells.page(pi);
            }
            let before = match cached_page
                .and_then(|p| p.cols.get(c))
                .and_then(|s| s.get_view(r % crate::store::PAGE_ROWS))
            {
                None => Cell::default(),
                Some(crate::store::CellView::Number(n)) => Cell {
                    value: crate::model::Value::Number(n),
                    formula: None,
                },
                Some(crate::store::CellView::Value(v)) => Cell {
                    value: v.clone(),
                    formula: None,
                },
                Some(crate::store::CellView::Cell(cell)) => cell.clone(),
                Some(view @ crate::store::CellView::Shared { .. }) => view.to_cell(),
            };
            let before_style = if has_styles { sheet.style_of(r, c) } else { 0 };
            out.push(CellDelta {
                dynamic: None,
                sheet: sheet_idx,
                row: r,
                col: c,
                before,
                after: Cell::default(),
                before_style,
                after_style: 0,
            });
        }
        return out;
    }
    keys.iter()
        .map(|&(r, c)| {
            let state = sheet.input_state(r, c);
            CellDelta {
                dynamic: state.declared_dynamic.then_some((true, false)),
                sheet: sheet_idx,
                row: r,
                col: c,
                before: state.input.map(|cell| cell.into_owned()).unwrap_or_default(),
                after: Cell::default(),
                before_style: if has_styles { sheet.style_of(r, c) } else { 0 },
                after_style: 0,
            }
        })
        .collect()
}

pub(crate) fn capture_with(
    sheet: &Sheet, sheet_idx: usize, keys: &[(u32, u32)],
    read: impl Fn(&Sheet, u32, u32) -> Option<std::borrow::Cow<'_, Cell>>,
) -> Vec<CellDelta> {
    keys.iter()
        .map(|(r, c)| CellDelta {
            dynamic: sheet.is_declared_dynamic_formula(*r,*c).then_some((true,false)),
            sheet: sheet_idx,
            row: *r,
            col: *c,
            before: read(sheet, *r, *c).map(|c| c.into_owned()).unwrap_or_default(),
            after: Cell::default(),
            before_style: sheet.style_of(*r, *c),
            after_style: 0,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Value, Workbook};

    #[test]
    fn merge_diff_batch_preserves_order_duplicates_and_atomic_conflicts() {
        for n in [31u32, 32, 33, 10_000] {
            let mut sheets = [Sheet::new("Blocks")];
            let blocks: Vec<_> = (0..n).map(|r| (r, 1, r, 2)).collect();
            let edit = MergeEdit::between(0, &[], &blocks).unwrap();
            let other = (0, 5, n, 5);
            sheets[0].merges.push(other);
            let changes = edit.apply(&mut sheets, true).unwrap();
            assert_eq!(changes.len(), blocks.len());
            assert_eq!(sheets[0].merges[0], other);
            assert_eq!(&sheets[0].merges[1..], &blocks);
            let revision = sheets[0].merges.revision();
            assert!(edit.apply(&mut sheets, true).unwrap().is_empty());
            assert_eq!(sheets[0].merges.revision(), revision);
            assert_eq!(edit.apply(&mut sheets, false).unwrap().len(), blocks.len());
            assert_eq!(sheets[0].merges, vec![other]);
            assert!(edit.apply(&mut sheets, false).is_none());
            let conflict = (n - 1, 2, n - 1, 3);
            sheets[0].merges.push(conflict);
            assert!(edit.apply(&mut sheets, true).is_none());
            assert_eq!(sheets[0].merges, vec![other, conflict]);
            let mut overlapping = blocks.clone();
            overlapping.push(conflict);
            assert!(plan_merge_diff(&sheets[0], &overlapping, &[conflict]).is_none());
            assert!(plan_merge_diff(&sheets[0], &blocks, &[conflict, conflict]).is_none());
        }
        // An entire paste can occupy a single 16-row conflict bucket.
        let wide: Vec<_> = (16..32).flat_map(|r| {
            (0..12_000).step_by(2).map(move |c| (r, c, r, c + 1))
        }).collect();
        let mut sh = Sheet::new("Wide");
        sh.merges = wide[..48_000].to_vec().into();
        let (next, changes) = plan_merge_diff(&sh, &wide[48_000..], &[]).unwrap();
        assert_eq!(&next[..], &wide);
        assert_eq!(changes.len(), 48_000);
        sh.merges.push((24, 11_999, 24, 12_000));
        assert!(plan_merge_diff(&sh, &wide[48_000..], &[]).is_none());
        sh.merges = vec![(0, 1, 2, 3), (2, 3, 4, 4)].into();
        assert!(plan_merge_diff(&sh, &wide[..33], &[]).is_some());
        let mut edge = wide[..33].to_vec();
        edge.push((4, 4, 16, 4));
        assert!(!crate::merges::are_disjoint(&edge));
        edge.pop();
        edge.push((4, 4, 15, 4));
        assert!(crate::merges::are_disjoint(&edge));
        assert!(plan_merge_diff(&sh, &edge, &[]).is_none());
    }

    #[test]
    fn matching_text_with_different_readings_is_an_undoable_edit() {
        use crate::biff_text::{BiffPhonetics, BiffText, TextFonts};
        use crate::model::CellText;
        let body = [220, 0, 0, 0, 0xff, 0x7f, 0x90, 1, 0, 0, 0, 2, 0x86, 0, 1, 0, b'A'];
        let mut fonts = TextFonts::default();
        fonts.observe(0x31, &body);
        let mut reading = |unit: u16| {
            let bytes = [1u16, 12, 0, 0, 0, 1, 1, unit]
                .into_iter().flat_map(u16::to_le_bytes).collect();
            let source = BiffText {
                runs: Vec::new(),
                projection: Vec::new(),
                phonetics: Some(BiffPhonetics::read(bytes, &[0x65e5], &mut fonts).unwrap()),
            };
            Cell { value: Value::Text(CellText::with_biff_text("日".into(), source.into())), formula: None }
        };
        let first = reading('ひ' as u16);
        let second = reading('に' as u16);
        let plain = Cell { value: second.value.without_character_formatting(), formula: None };
        let mut sheet = Sheet::new("Readings");
        sheet.set(0, 0, first.clone());
        for (old, new) in [(&first, &second), (&second, &plain)] {
            let before = capture(&sheet, 0, &[(0, 0)]);
            sheet.set(0, 0, new.clone());
            let edits = finish(before, &sheet);
            assert_eq!(edits.len(), 1);
            assert!(edits[0].before.same_input(old));
            assert!(edits[0].after.same_input(new));
            assert!(!edits[0].before.same_input(&edits[0].after));
        }
    }

    fn wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        wb
    }

    fn edit(wb: &mut Workbook, r: u32, c: u32, v: f64) -> Action {
        let before = wb.sheets[0].get(r, c).map(|c| c.into_owned()).unwrap();
        let bs = wb.sheets[0].style_of(r, c);
        wb.sheets[0].set(r, c, Cell { value: Value::Number(v), formula: None });
        let after = wb.sheets[0].get(r, c).map(|c| c.into_owned()).unwrap();
        Action {
            label: "编辑".into(),
            merges: None,
            snap_before: None,
            snap_after: None,
            by_site: 0,
            pictures: None,
            shapes: None,
            deltas: vec![CellDelta {
                dynamic: None,
                sheet: 0,
                row: r,
                col: c,
                before,
                after,
                before_style: bs,
                after_style: bs,
            }],
            focus: (0, r, c),
            refresh_sizes: None,
        }
    }

    #[test]
    fn undo_redo_single_cell() {
        let mut wb = wb();
        let mut st = UndoStack::new();
        st.push(edit(&mut wb, 0, 0, 42.0));
        assert_eq!(wb.sheets[0].get(0, 0).unwrap().value.display(), "42");
        let a = st.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert_eq!(a.label, "编辑");
        assert_eq!(wb.sheets[0].get(0, 0).unwrap().value.display(), "1");
        assert!(!st.can_undo());
        assert!(st.can_redo());
        st.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert_eq!(wb.sheets[0].get(0, 0).unwrap().value.display(), "42");
    }

    #[test]
    fn value_only_undo_keeps_changed_inherited_format_and_omits_style_broadcast() {
        let mut wb = wb();
        let mut st = UndoStack::new();
        wb.sheets[0].col_styles.insert(0, 1);
        st.push(edit(&mut wb, 0, 0, 42.0));
        wb.sheets[0].col_styles.insert(0, 2);
        let undone = st.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert_eq!(undone.touched, [(0, 0, 0)]);
        assert!(undone.style_changes.is_empty());
        let redone = st.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(redone.style_changes.is_empty());
        assert_eq!(wb.sheets[0].style_of(0, 0), 2);
        assert_eq!(wb.sheets[0].explicit_style_of(0, 0), None);
    }

    #[test]
    fn axis_insertion_history_cost_is_independent_of_the_moved_cell_count() {
        let mut wb = wb();
        let mut stack = UndoStack::new();
        stack.push(edit(&mut wb,0,0,13.));
        for r in 1..12000 { wb.sheets[0].set(r,0,Cell {value:Value::Number(r as f64),formula:None}); }
        let op = crate::structural::Structural::InsertRows {at:1,n:1};
        let before = snapshot_structure(&wb,0,&op);
        crate::structural::apply_structural_wb(&mut wb,0,&op);
        let after = before.capture_after(&wb);
        stack.push_structure("insert",before,after,(0,0,0));
        assert!(stack.done.last().unwrap().stamp().payload_bytes < 4096);
        stack.trim_history(4096);
        assert_eq!(stack.done.len(),2);
        stack.undo_workbook(&mut wb,|_,_,_,_| true).unwrap();
        assert_eq!(wb.sheets[0].value(11999,0), Value::Number(11999.));
        stack.undo_workbook(&mut wb,|_,_,_,_| true).unwrap();
        assert_ne!(wb.sheets[0].value(0,0), Value::Number(13.));
    }

    #[test]
    fn history_budget_evicts_old_edits_and_keeps_the_latest_undoable() {
        let mut wb = wb();
        let mut history = UndoStack::new();
        for value in [2.0, 3.0, 4.0] {
            history.push(edit(&mut wb, 0, 0, value));
        }
        let cost = history.done.last().unwrap().stamp().payload_bytes;
        history.trim_history(cost * 2);
        assert_eq!(history.done.len(), 2);
        history.trim_history(0);
        assert_eq!(history.done.len(), 1);
        history.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(3.0));
        history.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(4.0));
    }

    #[test]
    fn new_action_clears_redo() {
        let mut wb = wb();
        let mut st = UndoStack::new();
        st.push(edit(&mut wb, 0, 0, 2.0));
        st.undo(&mut wb.sheets, |_, _, _, _| true);
        assert!(st.can_redo());
        st.push(edit(&mut wb, 0, 0, 3.0));
        assert!(!st.can_redo(), "新动作应该清掉重做栈");
    }

    #[test]
    fn sheet_tab_history_replays_even_when_it_has_no_cell_deltas() {
        let mut wb = wb();
        let mut stack = UndoStack::new();
        wb.sheets.push(Sheet::new("Added"));
        stack.record_appended_sheet(&wb, (0,0,0));
        assert!(stack.rename_sheet(&mut wb,1,"Report",(1,0,0)));
        for expected in [2,1] {
            assert!(stack.undo_workbook(&mut wb,|_,_,_,_| true).is_some());
            assert_eq!(wb.sheets.len(),expected);
        }
        for expected in ["Added","Report"] {
            assert!(stack.redo_workbook(&mut wb,|_,_,_,_| true).is_some());
            assert_eq!(wb.sheet(1).name,expected);
        }
    }

    #[test]
    fn guard_skips_cells_changed_by_others() {
        let mut wb = wb();
        let mut st = UndoStack::new();
        // 一次改两格
        let mut act = edit(&mut wb, 0, 0, 10.0);
        act.deltas.push(CellDelta {
            dynamic: None,
            sheet: 0,
            row: 0,
            col: 1,
            before: Cell { value: Value::Empty, formula: None },
            after: Cell { value: Value::Number(99.0), formula: None },
            before_style: 0,
            after_style: 0,
        });
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(99.0), formula: None });
        st.push(act);
        // 别人把 (0,1) 改成了 123
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(123.0), formula: None });
        let applied = st
            .undo(&mut wb.sheets, |_, _, c, cur| {
                if c == 1 {
                    cur.value.display() == "99"
                } else {
                    true
                }
            })
            .unwrap();
        assert_eq!(applied.skipped, 1, "被改过的那格要跳过");
        assert_eq!(wb.sheets[0].get(0, 0).unwrap().value.display(), "1");
        assert_eq!(wb.sheets[0].get(0, 1).unwrap().value.display(), "123", "不能盖掉别人的值");
    }

    #[test]
    fn limit_drops_oldest() {
        let mut wb = wb();
        let mut st = UndoStack::new();
        st.limit = 3;
        for i in 1..=5 {
            st.push(edit(&mut wb, 0, 0, i as f64));
        }
        assert_eq!(st.depth().0, 3);
    }

    #[test]
    fn cow_batch_handles_over_500k_paste_uniform_styles_merges_and_undo_redo() {
        let mut wb = wb();
        let sh = &mut wb.sheets[0];
        // Pre-populate an untouched page to prove forked-page accounting excludes untouched pages.
        for r in 0..1024u32 {
            sh.set(r, 20, Cell { value: crate::model::Value::Number(r as f64), formula: None });
        }
        let before = sh.clone();
        // Paste 520,000 cells (65,000 rows x 8 cols) + uniform style + merge.
        for r in 0..65_000u32 {
            for c in 0..8u32 {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: crate::model::Value::Number((r * 8 + c) as f64),
                        formula: None,
                    },
                );
            }
        }
        sh.set_style_rect(0, 0, 64_999, 7, 5);
        sh.merge_range(0, 10, 1, 11);
        let batch = PreparedCowBatch::from_sheets("粘贴 52 万格", 0, &before, sh, (0, 0, 0), 0)
            .expect("non-empty batch");
        assert_eq!(batch.changed_count(), 520_000);
        assert!(batch.payload_bytes() < 64 * 1024 * 1024, "payload={}", batch.payload_bytes());

        let mut st = UndoStack::new();
        st.push_prepared_cow_batch(batch);
        assert!(st.can_undo());

        let base_len = before.len();
        let t_undo = std::time::Instant::now();
        let undone = st.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        let undo_ms = t_undo.elapsed().as_secs_f64() * 1000.0;
        assert!(!undone.merge_conflict);
        assert_eq!(undone.touched_count(), 520_000);
        assert!(undone.touched.len() > 2_000);
        assert!(undo_ms < 25.0, "520k CoW undo must be O(1) fast swap, took {undo_ms:.2} ms");
        assert_eq!(wb.sheets[0].len(), base_len);
        assert!(wb.sheets[0].styles.is_empty());
        assert!(wb.sheets[0].merges.is_empty());
        assert_eq!(wb.sheets[0].get(500, 20).unwrap().value, crate::model::Value::Number(500.0));

        let t_redo = std::time::Instant::now();
        let redone = st.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        let redo_ms = t_redo.elapsed().as_secs_f64() * 1000.0;
        assert!(!redone.merge_conflict);
        assert_eq!(redone.touched_count(), 520_000);
        assert!(redone.touched.len() > 2_000);
        assert!(redo_ms < 25.0, "520k CoW redo must be O(1) fast swap, took {redo_ms:.2} ms");
        assert_eq!(wb.sheets[0].len(), 520_000 + 1024);
        assert_eq!(wb.sheets[0].style_of(12_345, 3), 5);
        assert!(wb.sheets[0].styles.uniform_page_count() >= 2000);
        assert_eq!(wb.sheets[0].merges.as_slice(), &[(0, 10, 1, 11)]);
    }

    #[test]
    fn delete_row_intervals_wb_integrates_with_structural_undo_redo_and_compaction() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "数据".into();
        for r in 0..40u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: crate::model::Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
            wb.sheets[0].set(
                r,
                1,
                Cell {
                    value: crate::model::Value::Number(0.0),
                    formula: Some(format!("=A{}+SUM($A$2:$A$35)", r + 1).into()),
                },
            );
            if r % 2 == 0 {
                wb.sheets[0].set_style(r, 0, 3);
            }
        }
        wb.sheets[0].hidden_rows = vec![(4, 6), (12, 15)].into();
        let mut summary = Sheet::new("汇总");
        summary.set(
            0,
            0,
            Cell {
                value: crate::model::Value::Number(0.0),
                formula: Some("=SUM(数据!A2:A36)+数据!A18".into()),
            },
        );
        wb.sheets.push(summary);
        let original = wb.clone();

        let intervals = wb.sheets[0].visible_row_intervals(2, 18);
        assert_eq!(intervals, vec![(2, 3), (7, 11), (16, 18)]);
        let min_at = intervals[0].0;
        let total_deleted: u32 = intervals.iter().map(|&(a, b)| b - a + 1).sum();
        let op = crate::structural::Structural::DeleteRows {
            at: min_at,
            n: total_deleted,
        };
        let before = snapshot_structure(&wb, 0, &op);
        crate::structural::delete_row_intervals_wb(&mut wb, 0, &intervals);
        let after = before.capture_after(&wb);
        let expected_after = wb.clone();

        let mut stack = UndoStack::new();
        stack.push_structure("删除可见行", before, after, (0, min_at, 0));

        let undone = stack.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert!(undone.structural);
        for r in 0..40u32 {
            assert_eq!(wb.sheets[0].get(r, 0), original.sheets[0].get(r, 0));
            assert_eq!(wb.sheets[0].get(r, 1), original.sheets[0].get(r, 1));
            assert_eq!(wb.sheets[0].style_of(r, 0), original.sheets[0].style_of(r, 0));
        }
        assert_eq!(wb.sheets[0].hidden_rows.intervals(), original.sheets[0].hidden_rows.intervals());
        assert_eq!(wb.sheets[1].get(0, 0), original.sheets[1].get(0, 0));

        let redone = stack.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert!(redone.structural);
        for r in 0..40u32 {
            assert_eq!(wb.sheets[0].get(r, 0), expected_after.sheets[0].get(r, 0));
            assert_eq!(wb.sheets[0].get(r, 1), expected_after.sheets[0].get(r, 1));
            assert_eq!(wb.sheets[0].style_of(r, 0), expected_after.sheets[0].style_of(r, 0));
        }
        assert_eq!(wb.sheets[1].get(0, 0), expected_after.sheets[1].get(0, 0));
    }

    #[test]
    fn pending_local_redo_charges_budget_and_requires_full_rollback_on_the_same_stack() {
        for mode in [
            "noop",
            "rollback",
            "partial",
            "new_edit",
            "budget",
            "site",
            "different",
            "history_limit",
        ] {
            let mut w = wb();
            // edit() captures an existing input.
            for row in 1..=3 {
                w.sheets[0].set(
                    row,
                    0,
                    Cell {
                        value: crate::Value::Number(row as f64),
                        formula: None,
                    },
                );
            }
            let mut h = UndoStack::new();
            h.push(edit(&mut w, 0, 0, 10.0));
            h.push(edit(&mut w, 1, 0, 123.0));
            let prior = h.top_undo_id().unwrap();
            assert!(h.undo(&mut w.sheets, |_, _, _, _| true).is_some());
            assert_eq!(h.top_redo_id(), Some(prior));
            let before = h.total_payload_bytes();
            assert!(before > 0);
            let key = h.begin_local_redo_attempt().unwrap();
            assert!(h.begin_local_redo_attempt().is_none());
            assert!(!h.can_redo());
            assert_eq!(h.total_payload_bytes(), before);
            match mode {
                "noop" => {}
                "site" => {
                    h.set_site(2);
                    h.set_site(0);
                }
                _ => {
                    if mode == "history_limit" {
                        h.limit = 1;
                    }
                    h.push(edit(&mut w, 2, 0, 8.0));
                    let step = h.top_undo_id().unwrap();
                    assert!(h.total_payload_bytes() > before || mode == "history_limit");
                    if mode == "budget" {
                        h.enforce_budget(0, BudgetAnchor::DoneTop);
                        assert!(h.pending_local_redo.is_none());
                        assert_eq!(h.top_undo_id(), Some(step));
                    }
                    assert!(h.undo(&mut w.sheets, |_, _, _, _| true).is_some());
                    h.discard_redo_entries_by_ids(&[step]);
                    if mode != "partial" {
                        h.local_redo_attempt_reverted(&[step]);
                    }
                    if mode == "new_edit" {
                        h.push(edit(&mut w, 3, 0, 99.0));
                    }
                }
            }
            h.finish_local_redo_attempt(key, mode != "different");
            assert!(h.pending_local_redo.is_none(), "{mode}");
            if matches!(mode, "noop" | "rollback") {
                assert_eq!(h.top_redo_id(), Some(prior), "{mode}");
                assert_eq!(h.total_payload_bytes(), before);
                assert!(h.redo(&mut w.sheets, |_, _, _, _| true).is_some());
                assert_eq!(w.sheet(0).value(1, 0), crate::Value::Number(123.0));
            } else {
                assert!(!h.can_redo(), "{mode}");
            }
        }
    }

    #[test]
    fn equal_note_and_thread_summary_preserve_the_traditional_side_of_replay() {
        use crate::notes::{ThreadEntry, ThreadedComment};
        let key = CellRef::new(4, 0);
        let thread = ThreadedComment {
            r: key.row,
            c: key.col,
            resolved: false,
            entries: vec![ThreadEntry {
                id: "{00231111-7788-4466-9988-444422221111}".into(),
                author: "demo".into(),
                timestamp: "2026-01-02T00:00:00Z".into(),
                text: "winner".into(),
            }],
        };
        let summary = thread.summary_note();
        let mut plain = wb();
        plain.sheets[0].notes.insert(key, summary.clone());
        let mut discussion = plain.clone();
        discussion.sheets[0].threads.insert(key, thread.clone());
        for reverse in [false, true] {
            let (before, after) = if reverse {
                (&discussion, &plain)
            } else {
                (&plain, &discussion)
            };
            let edit = NoteUndoEdit::between_sheet(0, &before.sheets[0], &after.sheets[0]).unwrap();
            let mut live = after.clone();
            for redo in [false, true] {
                let sync = edit.apply(&mut live.sheets, redo);
                assert_eq!(sync.len(), 1);
                let expected = if redo { after } else { before };
                assert_eq!(live.sheets[0].notes, expected.sheets[0].notes);
                assert_eq!(live.sheets[0].threads, expected.sheets[0].threads);
            }
            let mut stale = plain.clone();
            let mut replacement = summary.clone();
            replacement.text = "edited later".into();
            stale.sheets[0].notes.insert(key, replacement.clone());
            assert!(edit.apply(&mut stale.sheets, !reverse).is_empty());
            assert_eq!(stale.sheets[0].notes.get(&key), Some(&replacement));
            assert!(stale.sheets[0].threads.is_empty());
        }
    }

    #[test]
    fn recorded_steps_follow_only_their_own_stack() {
        let mut wb = wb();
        let mut stack = UndoStack::new();
        let mut other = UndoStack::new();
        stack.limit = 1;

        other.push(edit(&mut wb, 0, 0, 5.0));
        assert_eq!((stack.recorded_steps(), other.recorded_steps()), (0, 1));

        // A step that pushes an older one out of a full history still counts.
        stack.push(edit(&mut wb, 0, 0, 6.0));
        stack.push(edit(&mut wb, 0, 0, 7.0));
        assert_eq!((stack.depth(), stack.recorded_steps()), ((1, 0), 2));

        // Clearing the history does not bring back an earlier value.
        stack.clear();
        assert_eq!(stack.recorded_steps(), 2);

        stack.push(edit(&mut wb, 0, 0, 8.0));
        assert!(stack.undo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert!(stack.redo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert_eq!((stack.recorded_steps(), other.recorded_steps()), (4, 1));
    }

    #[test]
    fn done_revision_advances_on_every_done_mutation_and_site_change() {
        let mut wb = wb();
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(2.0), formula: None });
        wb.sheets[0].set(0, 2, Cell { value: Value::Number(3.0), formula: None });
        wb.sheets[0].set(0, 3, Cell { value: Value::Number(4.0), formula: None });
        let mut stack = UndoStack::new();
        assert_eq!(stack.done_revision(), (0, 0));

        // 1) Push advances done_revision monotonically; read-only queries never bump it.
        let cp1 = stack.checkpoint();
        stack.push(edit(&mut wb, 0, 0, 10.0));
        let ids1 = stack.ids_since(cp1);
        let r1 = stack.done_revision();
        assert!(r1.0 > 0 && r1.1 == 0);

        let cp2 = stack.checkpoint();
        stack.push(edit(&mut wb, 0, 1, 20.0));
        let ids2 = stack.ids_since(cp2);
        let r2 = stack.done_revision();
        assert!(r2.0 > r1.0);

        assert!(stack.can_group_undo(&ids1));
        assert!(stack.can_group_undo(&ids2));
        assert_eq!(
            stack.done_revision(),
            r2,
            "read-only can_group_undo/ids_since queries must not mutate done_revision"
        );

        // 2) Reordering via prepare_group_undo mutates `done` and must advance rev.
        assert!(stack.prepare_group_undo(&ids1));
        let r_prep = stack.done_revision();
        assert!(r_prep.0 > r2.0, "prepare_group_undo must bump done_revision");

        // 3) Undo and redo each advance done_revision monotonically.
        assert!(stack.undo(&mut wb.sheets, |_, _, _, _| true).is_some());
        let r_undo = stack.done_revision();
        assert!(r_undo.0 > r_prep.0);
        assert!(!stack.can_group_undo(&ids1));

        assert!(stack.redo(&mut wb.sheets, |_, _, _, _| true).is_some());
        let r_redo = stack.done_revision();
        assert!(r_redo.0 > r_undo.0);
        assert!(stack.can_group_undo(&ids1));

        // 4) Structural barrier blocks earlier actions even when followed by additional simple edits.
        let op = crate::structural::Structural::InsertRows { at: 5, n: 1 };
        let before = snapshot_structure(&wb, 0, &op);
        let after = before.capture_after(&wb);
        stack.push_structure("插入行", before, after, (0, 5, 0));
        stack.push(edit(&mut wb, 0, 3, 40.0));
        assert!(
            !stack.can_group_undo(&ids1),
            "structural barrier must block earlier group undo even after later simple edits"
        );

        // 5) set_site changes the site component of done_revision, clears prior history, and enforces ownership.
        let r_before_site = stack.done_revision();
        stack.set_site(2);
        let r_site2 = stack.done_revision();
        assert!(r_site2.0 > r_before_site.0, "set_site must advance done_revision");
        assert_eq!(r_site2.1, 2);
        assert!(!stack.can_group_undo(&ids1));

        let mut foreign_action = edit(&mut wb, 0, 2, 30.0);
        foreign_action.by_site = 1;
        let cp_foreign = stack.checkpoint();
        stack.push(foreign_action);
        let ids_foreign = stack.ids_since(cp_foreign);
        assert!(
            !stack.can_group_undo(&ids_foreign),
            "site 2 must not group-undo an entry owned by site 1"
        );

        let cp_own = stack.checkpoint();
        stack.push(edit(&mut wb, 0, 3, 50.0));
        let ids_own = stack.ids_since(cp_own);
        assert!(
            stack.can_group_undo(&ids_own),
            "site 2 must group-undo its own action"
        );

        // 6) clear() advances done_revision so any cached checks invalidate.
        let r_before_clear = stack.done_revision();
        stack.clear();
        assert!(
            stack.done_revision().0 > r_before_clear.0,
            "clear() must advance done_revision"
        );
    }
}

pub(crate) fn undo_values_eq(a: &crate::model::Value, b: &crate::model::Value) -> bool {
    use crate::model::Value;
    match (a, b) {
        (Value::Empty, Value::Empty) => true,
        (Value::Number(x), Value::Number(y)) => x == y || (x.is_nan() && y.is_nan()),
        (Value::Text(x), Value::Text(y)) => x.same_stored_value(y),
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Error(x), Value::Error(y)) => x == y,
        _ => false,
    }
}

/// 把 capture 出来的「体检表」补上 after（统一按 `Sheet::authored_input` 读取真实作者输入），
/// 并去掉没变化的格子（零字符串格式化分配）
pub fn finish(mut deltas: Vec<CellDelta>, sheet: &Sheet) -> Vec<CellDelta> {
    if sheet.spilled.is_empty() && sheet.declared_dynamic_formulas.is_empty() {
        let has_styles = !sheet.styles.is_empty()
            || !sheet.row_styles.is_empty()
            || !sheet.col_styles.is_empty();
        let cells = sheet.cells();
        let mut cached_pi = u32::MAX;
        let mut cached_page: Option<&std::sync::Arc<crate::store::Page>> = None;
        deltas.retain_mut(|d| {
            let pi = d.row / crate::store::PAGE_ROWS;
            if pi != cached_pi {
                cached_pi = pi;
                cached_page = cells.page(pi);
            }
            d.after = match cached_page
                .and_then(|p| p.cols.get(d.col))
                .and_then(|s| s.get_view(d.row % crate::store::PAGE_ROWS))
            {
                None => Cell::default(),
                Some(crate::store::CellView::Number(n)) => Cell {
                    value: crate::model::Value::Number(n),
                    formula: None,
                },
                Some(crate::store::CellView::Value(v)) => Cell {
                    value: v.clone(),
                    formula: None,
                },
                Some(crate::store::CellView::Cell(cell)) => cell.clone(),
                Some(view @ crate::store::CellView::Shared { .. }) => view.to_cell(),
            };
            d.after_style = if has_styles {
                sheet.style_of(d.row, d.col)
            } else {
                0
            };
            let before = d.dynamic.is_some_and(|(b, _)| b);
            d.dynamic = before.then_some((true, false));
            before
                || d.before_style != d.after_style
                || d.before.formula != d.after.formula
                || !undo_values_eq(&d.before.value, &d.after.value)
        });
        return deltas;
    }
    finish_with_metadata(deltas, sheet, Sheet::authored_input, |_| false)
}

pub(crate) fn finish_with_metadata(
    mut deltas: Vec<CellDelta>, sheet: &Sheet,
    read: impl Fn(&Sheet, u32, u32) -> Option<std::borrow::Cow<'_, Cell>>,
    metadata_changed: impl Fn(&CellDelta) -> bool,
) -> Vec<CellDelta> {
    deltas.retain_mut(|d| {
        d.after = read(sheet, d.row, d.col).map(|c| c.into_owned()).unwrap_or_default();
        d.after_style = sheet.style_of(d.row, d.col);
        let before = d.dynamic.is_some_and(|(before,_)| before);
        let after = sheet.is_declared_dynamic_formula(d.row,d.col);
        d.dynamic = (before || after).then_some((before,after));
        !undo_values_eq(&d.before.value, &d.after.value)
            || metadata_changed(d)
            || before != after
            || d.before.formula != d.after.formula
            || d.before_style != d.after_style
    });
    deltas
}

/// 单次稠密坐标展开上限：防止任何遗漏边界检查的调用方在全选（171 亿格）时直接触发 137 GB OOM 崩溃。
pub const MAX_DENSE_RECT_KEYS: usize = 500_000;

/// 一块矩形里的全部坐标（受 `MAX_DENSE_RECT_KEYS` 安全兜底保护）
pub fn rect_keys(r1: u32, c1: u32, r2: u32, c2: u32) -> Vec<(u32, u32)> {
    if r2 < r1 || c2 < c1 {
        return Vec::new();
    }
    let rows = (r2 - r1) as usize + 1;
    let cols = (c2 - c1) as usize + 1;
    let cap = rows.saturating_mul(cols).min(MAX_DENSE_RECT_KEYS);
    let mut v = Vec::with_capacity(cap);
    'outer: for r in r1..=r2 {
        for c in c1..=c2 {
            if v.len() >= MAX_DENSE_RECT_KEYS {
                break 'outer;
            }
            v.push((r, c));
        }
    }
    v
}

/// 稀疏矩形坐标收集：小区域（<= 20 万格）返回稠密坐标，超大区域仅收集实际非空或带样式的坐标。
pub fn sparse_rect_keys(sheet: &Sheet, r1: u32, c1: u32, r2: u32, c2: u32) -> Vec<(u32, u32)> {
    if r2 < r1 || c2 < c1 {
        return Vec::new();
    }
    let area = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
    if area <= 200_000 {
        return rect_keys(r1, c1, r2, c2);
    }
    let rect = (r1, c1, r2, c2);
    let mut keys: Vec<(u32, u32)> = sheet.iter_rect(rect).map(|(k, _)| (k.row, k.col)).collect();
    keys.extend(sheet.styles.iter_rect(rect).map(|(k, _)| (k.row, k.col)));
    keys.sort_unstable();
    keys.dedup();
    keys
}

#[cfg(test)]
mod array_edit_tests {
    use super::*;
    use crate::model::{Cell, Value, Workbook};

    #[test]
    fn array_edit_undo_and_redo_restore_cse_range_and_cells() {
        let mut wb = Workbook::new_blank();
        let mut undo = UndoStack::new();
        let before_arrays = wb.sheet(0).arrays.clone();
        let keys = vec![(0u32, 0u32), (1, 0)];
        let txn = capture(&wb.sheets[0], 0, &keys);
        {
            let sh = wb.sheet_mut(0);
            sh.arrays.push((CellRef::new(0, 0), (0, 0, 1, 0)));
            sh.set(0, 0, Cell { value: Value::Number(2.0), formula: Some("=1+1".into()) });
            sh.set(1, 0, Cell { value: Value::Number(2.0), formula: Some("=1+1".into()) });
        }
        let after_arrays = wb.sheet(0).arrays.clone();
        let deltas = finish(txn, &wb.sheets[0]);
        undo.push_with_arrays(
            Action {
                label: "数组公式".into(),
                deltas,
                merges: None,
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            Some(ArrayEdit {
                sheet: 0,
                before: before_arrays,
                after: after_arrays,
            }),
        );

        assert_eq!(wb.sheet(0).arrays.len(), 1);
        assert!(undo.undo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert!(wb.sheet(0).arrays.is_empty());
        assert_eq!(wb.sheet(0).value(0, 0), Value::Empty);

        assert!(undo.redo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheet(0).arrays.len(), 1);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(2.0));
        assert_eq!(wb.sheet(0).value(1, 0), Value::Number(2.0));
    }

    #[test]
    fn cow_pasted_validation_on_empty_cells_has_undo_and_redo() {
        let mut wb = Workbook::new_blank();
        let before = wb.sheet(0).clone();
        let rule = crate::dv::DataValidation {
            ranges: vec![(1, 3, 9000, 3)],
            kind: crate::dv::DvKind::List,
            f1: "\"yes,no\"".into(),
            ..Default::default()
        };
        wb.sheet_mut(0).dv.push(rule.clone());
        let mut undo = UndoStack::new();
        undo.push_cow_batch("Paste", 0, &before, wb.sheet(0), (0, 1, 3));
        assert!(undo.next_changes_pasted_validation(false));
        undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert!(wb.sheet(0).dv.is_empty());
        assert!(wb.sheet(0).dv_dirty);
        assert!(undo.next_changes_pasted_validation(true));
        undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(wb.sheet(0).dv, [rule]);
        assert_eq!(wb.sheet(0).value(1, 3), Value::Empty);
    }

    #[test]
    fn cow_pasted_validation_conflicts_preserve_cells_rules_and_history() {
        let mut wb = Workbook::new_blank();
        let before = wb.sheet(0).clone();
        let rule = crate::dv::DataValidation {
            ranges: vec![(0, 0, 3, 0)],
            kind: crate::dv::DvKind::List,
            f1: "\"one,two\"".into(),
            ..Default::default()
        };
        let number = |value| Cell { value: Value::Number(value), formula: None };
        wb.sheet_mut(0).dv.push(rule.clone());
        wb.sheet_mut(0).set(0, 0, number(1.0));
        let mut undo = UndoStack::new();
        undo.push_cow_batch("Paste", 0, &before, wb.sheet(0), (0, 0, 0));
        let id = undo.top_undo_id().unwrap();

        wb.sheet_mut(0).dv[0].show_dropdown = !rule.show_dropdown;
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(1.0));
        assert_ne!(wb.sheet(0).dv[0].show_dropdown, rule.show_dropdown);
        assert_eq!(undo.top_undo_id(), Some(id));

        wb.sheet_mut(0).dv[0] = rule.clone();
        wb.sheet_mut(0).set(0, 0, number(2.0));
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
        assert_eq!(wb.sheet(0).dv, [rule]);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(2.0));
        assert_eq!(undo.top_undo_id(), Some(id));

        wb.sheet_mut(0).set(0, 0, number(1.0));
        undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert!(wb.sheet(0).dv.is_empty());
        assert_eq!(wb.sheet(0).value(0, 0), Value::Empty);
        wb.sheet_mut(0).protection = Some(Default::default());
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_none());
        assert_eq!(undo.top_redo_id(), Some(id));
        assert_eq!(wb.sheet(0).value(0, 0), Value::Empty);
        assert!(wb.sheet(0).dv.is_empty());
    }

    #[test]
    fn set_formula_cache_and_cow_batch_undo_preserve_concurrent_cache_updates() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Number(2.0), formula: Some("=1+1".into()) });
            sh.set(1, 1, Cell { value: Value::Number(5.0), formula: None }); // MixedSlab non-formula cell
            sh.set(0, 2, Cell { value: Value::Text("hi".into()), formula: None }); // ValuesSlab non-formula cell
        }
        // Non-formula set_formula_cache must advance input_version across Numbers/Mixed/Values slabs.
        let iv_before = wb.sheet(0).cells().input_version.clone();
        wb.sheet_mut(0).cells_mut().set_formula_cache(0, 0, Value::Number(11.0));
        assert_ne!(wb.sheet(0).cells().input_version, iv_before);

        let iv_mixed = wb.sheet(0).cells().input_version.clone();
        wb.sheet_mut(0).cells_mut().set_formula_cache(1, 1, Value::Number(6.0));
        assert_ne!(wb.sheet(0).cells().input_version, iv_mixed);

        let iv_text = wb.sheet(0).cells().input_version.clone();
        wb.sheet_mut(0).cells_mut().set_formula_cache(0, 2, Value::Text("bye".into()));
        assert_ne!(wb.sheet(0).cells().input_version, iv_text);

        // Clearing a non-formula cell via set_formula_cache(Empty) must decrement len and advance input_version.
        let len_before = wb.sheet(0).cells().len();
        let iv_blank = wb.sheet(0).cells().input_version.clone();
        wb.sheet_mut(0).cells_mut().set_formula_cache(0, 2, Value::Empty);
        assert_eq!(wb.sheet(0).cells().len(), len_before - 1);
        assert_ne!(wb.sheet(0).cells().input_version, iv_blank);

        // Record a snapshot-backed CowBatchAction editing only (0, 0).
        let before = wb.sheets[0].clone();
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(20.0), formula: None });
        let mut undo = UndoStack::new();
        undo.push_cow_batch("edit", 0, &before, &wb.sheets[0], (0, 0, 0));

        // Update unrelated formula cell (0, 1)'s cached value before undo.
        let iv_mid = wb.sheet(0).cells().input_version.clone();
        wb.sheet_mut(0).cells_mut().set_formula_cache(0, 1, Value::Number(99.0));
        assert_eq!(wb.sheet(0).cells().input_version, iv_mid);

        // Undo must revert (0, 0) to 11.0 WITHOUT clobbering (0, 1)'s updated cache 99.0.
        assert!(undo.undo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(11.0));
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(99.0));

        // Update unrelated formula cell (0, 1)'s cached value again before redo.
        wb.sheet_mut(0).cells_mut().set_formula_cache(0, 1, Value::Number(123.0));
        assert!(undo.redo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(20.0));
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(123.0));
    }

    #[test]
    fn undo_redo_combined_pictures_and_shapes_action_restores_both() {
        let mut wb = Workbook::new_blank();
        let pic = crate::pic::Picture {
            rect: (0, 0, 2, 2),
            part: "xl/media/image1.png".into(),
            ext: "png".into(),
            name: "图片 1".into(),
            ..Default::default()
        };
        let tb = crate::textbox::TextBox {
            id: 1,
            name: "文本框 1".into(),
            text: "说明".into(),
            ..Default::default()
        };
        wb.sheets[0].pictures.push(pic.clone());
        wb.sheets[0].textboxes.push(tb.clone());
        let before_pics = wb.sheets[0].pictures.clone();
        let before_tbs = wb.sheets[0].textboxes.clone();
        wb.sheets[0].pictures.clear();
        wb.sheets[0].textboxes.clear();

        let mut undo = UndoStack::new();
        undo.push(Action {
            label: "删除图片及文本框".into(),
            merges: None,
            deltas: Vec::new(),
            focus: (0, 0, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            pictures: Some(PictureEdit {
                sheet: 0,
                before: before_pics,
                after: Vec::new(),
                chart_depths: Vec::new(),
            }),
            shapes: Some(ShapeEdit {
                sheet: 0,
                before: before_tbs,
                after: Vec::new(),
            }),
            refresh_sizes: None,
        });

        assert!(undo.undo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].pictures.len(), 1, "撤销必须同时恢复图片");
        assert_eq!(wb.sheets[0].textboxes.len(), 1, "撤销必须同时恢复文本框");
        assert!(wb.sheets[0].pictures_dirty && wb.sheets[0].textboxes_dirty);

        assert!(undo.redo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert!(wb.sheets[0].pictures.is_empty(), "重做必须同时删除图片");
        assert!(wb.sheets[0].textboxes.is_empty(), "重做必须同时删除文本框");
    }

    #[test]
    fn cow_batch_axis_style_only_undo_redo_reverts_cleanly_and_marks_style_only() {
        // 1) Pure axis-style edit with ZERO explicit styled cells (select-all 16,384 col_styles).
        let mut wb = Workbook::new_blank();
        let bold = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let before = wb.sheet(0).clone();
        wb.sheet_mut(0).set_col_styles_batch((0..16_384u32).map(|c| (c, bold)), 16_384);

        let mut undo = UndoStack::new();
        undo.push_cow_batch("设置格式", 0, &before, wb.sheet(0), (0, 0, 0));
        assert_eq!(undo.depth(), (1, 0));

        let undone = undo.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(undone.style_only, "axis-style CowBatch undo must be style_only");
        assert!(
            undone.recalc_journal.as_ref().is_some_and(|(_, j)| j.is_empty()),
            "offline untouched axis-style undo must take O(1) fast-swap with empty recalc_journal"
        );
        assert!(wb.sheet(0).col_styles.is_empty());
        assert!(wb.sheet(0).col_styles_dirty);

        let redone = undo.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(redone.style_only);
        assert_eq!(wb.sheet(0).col_styles.len(), 16_384);
        assert_eq!(wb.sheet(0).style_of(500_000, 123), bold);

        // 2) Combined row_styles + col_styles + explicit styles (including explicit 0 override).
        let italic = wb.styles.intern(crate::style::CellStyle {
            italic: true,
            ..Default::default()
        });
        let before2 = wb.sheet(0).clone();
        wb.sheet_mut(0).set_row_style(5, italic);
        wb.sheet_mut(0).set_style(5, 2, 0);
        wb.sheet_mut(0).set_style(10, 2, italic);
        undo.push_cow_batch("设置格式", 0, &before2, wb.sheet(0), (0, 5, 2));

        let u2 = undo.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(u2.style_only);
        assert!(wb.sheet(0).row_styles.is_empty());
        assert_eq!(wb.sheet(0).explicit_style_of(5, 2), None);
        assert_eq!(wb.sheet(0).explicit_style_of(10, 2), None);
        assert_eq!(wb.sheet(0).style_of(5, 2), bold);

        let r2 = undo.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(r2.style_only);
        assert_eq!(wb.sheet(0).row_styles.get(&5), Some(&italic));
        assert_eq!(wb.sheet(0).explicit_style_of(5, 2), Some(0));
        assert_eq!(wb.sheet(0).explicit_style_of(10, 2), Some(italic));
    }

    #[test]
    fn cow_batch_axis_styles_uses_compressed_heap_bytes_for_500k_rows() {
        let mut wb = Workbook::new_blank();
        let bold = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let italic = wb.styles.intern(crate::style::CellStyle {
            italic: true,
            ..Default::default()
        });
        wb.sheet_mut(0).row_styles.set_range(0, 499_999, bold);
        assert_eq!(wb.sheet(0).row_styles.len(), 500_000);
        assert_eq!(wb.sheet(0).row_styles.span_count(), 1);

        let before = wb.sheet(0).clone();
        wb.sheet_mut(0).set_row_style(0, italic);
        let prepared = PreparedCowBatch::from_sheets("设置格式", 0, &before, wb.sheet(0), (0, 0, 0), 0)
            .expect("single-row style change on 500k styled sheet");
        assert_eq!(prepared.changed_count(), 1);
        assert!(
            prepared.payload_bytes() < 4_096,
            "compressed 500k-row AxisStyles must bill heap_bytes(), not len() * 16 (got {} bytes)",
            prepared.payload_bytes()
        );

        let mut undo = UndoStack::new();
        undo.push_prepared_cow_batch(prepared);
        assert!(undo.undo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheet(0).row_styles.get(&0), Some(&bold));
        assert_eq!(wb.sheet(0).row_styles.get(&499_999), Some(&bold));
        assert!(undo.redo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheet(0).row_styles.get(&0), Some(&italic));
        assert_eq!(wb.sheet(0).row_styles.get(&499_999), Some(&bold));
    }

    #[test]
    fn arc_heap_counter_shared_formula_slab_zero_materialization_and_single_template_billing() {
        let mut wb = Workbook::new_blank();
        let tpl = std::sync::Arc::new(crate::refs::SharedFormulaTemplate::compile("A1*2+B1"));
        let shared_text = crate::model::CellText::from("repeated-cached-text-payload-".repeat(32));
        let override_text = crate::model::CellText::from("single-override-value-payload");
        let override_formula: std::sync::Arc<str> = std::sync::Arc::from("=SUM($A$1:$A$10)");
        let rows = 2_048u32; // 8 pages of 256 rows each

        {
            let sh = wb.sheet_mut(0);
            for r in 0..rows {
                sh.set_loaded_shared_formula(
                    r,
                    1,
                    Value::Number(f64::from(r) * 2.0),
                    std::sync::Arc::clone(&tpl),
                    r as i32,
                    0,
                );
                sh.set_loaded_shared_formula(
                    r,
                    2,
                    Value::Text(shared_text.clone()),
                    std::sync::Arc::clone(&tpl),
                    r as i32,
                    0,
                );
            }
            sh.set(
                10,
                1,
                Cell {
                    value: Value::Text(override_text.clone()),
                    formula: Some(std::sync::Arc::clone(&override_formula)),
                },
            );
        }

        let assert_no_materialized_shared = |sheet: &Sheet, context: &str| {
            let mut saw_shared = false;
            for (_, page) in sheet.cells().iter_pages() {
                for (_, slab) in page.cols.iter_entries() {
                    if let crate::store::ColSlab::Mixed(ms) = slab.as_ref()
                        && let crate::store::MixedSlabRepr::Shared(sh) = &ms.repr
                    {
                        saw_shared = true;
                        assert!(
                            !sh.has_materialized_formulas(),
                            "{context}: SharedFormulaSlab::formula_cache must stay unmaterialized"
                        );
                    }
                }
            }
            assert!(saw_shared, "{context}: expected SharedFormulaSlab pages");
        };
        assert_no_materialized_shared(wb.sheet(0), "initial load");

        // 1) Direct ArcHeapCounter & LocalArcSet accounting across all 16 Shared slabs (4,096 rows):
        //    must bill `tpl` ONCE, `shared_text` ONCE, and `override` ONCE with zero materialization.
        let expected_bytes =
            tpl.payload_bytes() + shared_text.len() + override_text.len() + override_formula.len();
        let mut arcs = ArcHeapCounter::default();
        let mut local = LocalArcSet::default();
        for (_, page) in wb.sheet(0).cells().iter_pages() {
            for (_, slab) in page.cols.iter_entries() {
                arcs.add_slab(slab);
                local.add_slab(slab);
            }
        }
        let mut merged_local = ArcHeapCounter::default();
        for (ptr, len) in local.entries {
            merged_local.add_ptr_len(ptr, len);
        }
        assert_eq!(arcs.bytes(), expected_bytes);
        assert_eq!(merged_local.bytes(), expected_bytes);
        assert_no_materialized_shared(wb.sheet(0), "after ArcHeapCounter + LocalArcSet");

        // 2) Full CowBatchAction diff over all 2,048 shared-formula rows (clearing col 1):
        //    must stay zero-materialization on `before` and bill `tpl` once, not 2,048×.
        let before = wb.sheet(0).clone();
        for r in 0..rows {
            wb.sheet_mut(0).set(r, 1, Cell::default());
        }
        let prepared =
            PreparedCowBatch::from_sheets("清除", 0, &before, wb.sheet(0), (0, 0, 1), 0)
                .expect("clearing 2048 shared rows");
        assert_no_materialized_shared(&before, "after CowBatchAction::from_sheets_with");
        assert!(
            prepared.payload_bytes() < 64 * 1024,
            "clearing 2,048 shared rows must not bill 2,048× rendered formulas (got {} bytes)",
            prepared.payload_bytes()
        );

        let mut undo = UndoStack::new();
        undo.push_prepared_cow_batch(prepared);
        assert!(undo.undo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert_no_materialized_shared(wb.sheet(0), "after undo restore");
        assert!(
            wb.sheet(0)
                .formula_ref_of(1_000, 1)
                .is_some_and(|fr| fr.matches_str("=A1001*2+B1001"))
        );
        assert!(undo.redo(&mut wb.sheets, |_, _, _, _| true).is_some());
        assert!(!wb.sheet(0).contains(1_000, 1));
    }

    #[test]
    fn action_and_cell_batch_set_style_only_accurately() {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        let bold = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });

        let mut undo = UndoStack::new();
        // Pure-style Action
        let txn = capture(wb.sheet(0), 0, &[(0, 0)]);
        wb.sheet_mut(0).set_style(0, 0, bold);
        let deltas = finish(txn, wb.sheet(0));
        undo.push(Action {
            label: "设置格式".into(),
            deltas,
            focus: (0, 0, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
        let u = undo.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(u.style_only);
        let r = undo.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(r.style_only);

        // Value + style Action must NOT be style_only
        let txn2 = capture(wb.sheet(0), 0, &[(0, 0)]);
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(99.0), formula: None });
        wb.sheet_mut(0).set_style(0, 0, 0);
        let deltas2 = finish(txn2, wb.sheet(0));
        undo.push(Action {
            label: "编辑".into(),
            deltas: deltas2,
            focus: (0, 0, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
        let u2 = undo.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(!u2.style_only);
        let r2 = undo.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(!r2.style_only);

        // Pure-style TxDelta::CellBatch must be style_only
        let txn3 = capture(wb.sheet(0), 0, &[(0, 0)]);
        wb.sheet_mut(0).set_style(0, 0, bold);
        let deltas3 = finish(txn3, wb.sheet(0));
        let commit = crate::tx::TxCommit::from_cell_batch(
            "设置格式",
            (0, 0, 0),
            deltas3,
            vec![(0, wb.sheet(0).identity)],
            Vec::new(),
            Vec::new(),
            false,
        );
        undo.push_tx(commit);
        let u3 = undo.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(u3.style_only);
        let r3 = undo.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
        assert!(r3.style_only);
    }

    #[test]
    fn tx_delta_pivot_counts_cell_text_and_model_heap_bytes_and_evicts_over_budget() {
        use std::sync::Arc;
        let mut undo = UndoStack::new();
        let mut deltas = Vec::with_capacity(16);
        for r in 0..16u32 {
            // Distinct 64 KiB Arc<str> allocations so deduplicated heap accounting
            // genuinely reflects 16 * 2 * 64 KiB = 2 MiB of distinct cell text heap.
            let before_text: Arc<str> = Arc::from(format!("b{r:02}{}", "x".repeat(64 * 1024 - 3)));
            let after_text: Arc<str> = Arc::from(format!("a{r:02}{}", "y".repeat(64 * 1024 - 3)));
            deltas.push(CellDelta {
                dynamic: None,
                sheet: 0,
                row: r,
                col: 0,
                before: Cell {
                    value: Value::Text(before_text.into()),
                    formula: None,
                },
                after: Cell {
                    value: Value::Text(after_text.into()),
                    formula: None,
                },
                before_style: 0,
                after_style: 0,
            });
        }
        let spec = crate::pivot_multi::PivotSpec2 {
            source: (0, 0, 10, 2),
            rows: Vec::new(),
            cols: Vec::new(),
            values: Vec::new(),
            filters: Vec::new(),
            layout: crate::pivot_multi::PivotLayout::default(),
        };
        let mut pivot = crate::pivot_engine::PivotTableModel::new(
            "Pivot1".into(),
            "Data".into(),
            None,
            0,
            (0, 0),
            spec,
        );
        pivot.last_meta.written_style_ids = vec![1u16; 1024 * 1024]; // 2 MiB
        let edit = PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: Vec::new(),
            deltas,
            col_widths: Vec::new(),
            linked_charts: Vec::new(),
            pivots_before: vec![pivot.clone()],
            pivots_after: vec![pivot],
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        let bytes = undo.tx_delta_bytes(&crate::tx::TxDelta::Pivot(Box::new(edit.clone())));
        // 16 deltas * 2 * 64 KiB (~2 MiB) + 2 pivots * ~2 MiB (~4 MiB) >= 6 MiB
        assert!(
            bytes >= 6 * 1024 * 1024,
            "Pivot undo bytes must include cell text heap and PivotTableModel heap, got {bytes}"
        );

        // Push enough heavy Pivot edits to exceed HISTORY_PAYLOAD_BUDGET (256 MiB)
        // well before hitting UndoStack's entry limit (200).
        for _ in 0..60 {
            undo.push_tx_delta(
                "刷新透视表".into(),
                (0, 0, 0),
                crate::tx::TxDelta::Pivot(Box::new(edit.clone())),
            );
        }
        assert!(
            undo.done.len() < 60,
            "Pivot undo history should be trimmed by HISTORY_PAYLOAD_BUDGET, got {} entries",
            undo.done.len()
        );
        assert!(
            !undo.done.is_empty(),
            "at least the latest pivot undo entry must be retained"
        );
    }

    #[test]
    fn long_session_pivot_shape_chart_compaction_reduces_footprint_and_preserves_top_invariants() {
        let mut wb = Workbook::new_blank();
        let mut undo = UndoStack::new();

        // Seed 24 shapes and 4 heavy charts on sheet 0
        for i in 0..24u32 {
            let mut tb = crate::textbox::TextBox::default();
            tb.id = i + 2;
            tb.name = format!("Shape {i}");
            tb.text = format!("Payload text for shape #{i} {}", "A".repeat(256));
            wb.sheets[0].textboxes.push(tb);
        }
        for i in 0..4usize {
            let mut ch = crate::charts::Chart::default();
            ch.title = format!("Chart {i}");
            ch.series.push(crate::charts::Series {
                name: format!("S{i}"),
                cats: (0..250).map(|k| format!("Cat-{k}")).collect(),
                vals: (0..250).map(|k| k as f64 * 1.5).collect(),
                ..Default::default()
            });
            wb.sheets[0].charts.push(ch);
        }

        let spec = crate::pivot_multi::PivotSpec2 {
            source: (0, 0, 1000, 3),
            rows: Vec::new(),
            cols: Vec::new(),
            values: Vec::new(),
            filters: Vec::new(),
            layout: crate::pivot_multi::PivotLayout::default(),
        };
        let mut base_pivot = crate::pivot_engine::PivotTableModel::new(
            "PivotA".into(),
            "Sheet1".into(),
            None,
            0,
            (0, 0),
            spec,
        );
        base_pivot.last_meta.written_style_ids = vec![2u16; 16_384];
        wb.pivots.push(base_pivot.clone());

        let initial_wb_shapes = wb.sheets[0].textboxes.clone();
        let initial_wb_charts = wb.sheets[0].charts.clone();

        // 1) Push 6 heavy pivot refreshes (each touching 1,000 cells + sharing unchanged base_pivot)
        let mut raw_pivot_delta_bytes = 0usize;
        for step in 0..6u32 {
            let mut deltas = Vec::with_capacity(1_000);
            for r in 0..1_000u32 {
                let before = wb.sheets[0].get(r, 0).map(|c| c.into_owned()).unwrap_or_default();
                let after = Cell {
                    value: Value::Number((step * 1000 + r) as f64),
                    formula: (r == 1 || r == 2).then(|| format!("=1+{}", step * 10 + r).into()),
                };
                let dyn_flag = match r {
                    0 => Some((false, false)),
                    1 => Some((false, true)),
                    2 => Some((true, false)),
                    _ => None,
                };
                wb.sheets[0].set(r, 0, after.clone());
                if let Some((_, ad)) = dyn_flag {
                    wb.sheets[0].set_dynamic_formula_declaration(r, 0, ad);
                }
                deltas.push(CellDelta {
                    sheet: 0,
                    row: r,
                    col: 0,
                    before,
                    after,
                    before_style: 0,
                    after_style: if r % 10 == 0 { 1 } else { 0 },
                    dynamic: dyn_flag,
                });
            }
            raw_pivot_delta_bytes += deltas.len() * std::mem::size_of::<CellDelta>();
            let edit = PivotUndoEdit {
                relocation: None,
                target_sheet: 0,
                inserted_sheets: Vec::new(),
                deltas,
                col_widths: Vec::new(),
                linked_charts: Vec::new(),
                pivots_before: vec![base_pivot.clone()],
                pivots_after: vec![base_pivot.clone()],
                removed_before: Vec::new(),
                removed_after: Vec::new(),
            };
            undo.push_tx_delta(
                format!("Pivot #{step}"),
                (0, 0, 0),
                crate::tx::TxDelta::Pivot(Box::new(edit)),
            );
            // Invariant: top of done is ALWAYS inflated so peek_pivot_undo works!
            assert!(undo.peek_pivot_undo(false).is_some());
        }

        // Buried pivot entries 0..5 must be compacted with Arc sharing and compact cell stores!
        let mut compacted_pivot_delta_bytes = 0usize;
        let mut first_arc: Option<std::sync::Arc<crate::pivot_engine::PivotTableModel>> = None;
        for entry in &undo.done[..5] {
            let Entry::CompactPivot(_, cp) = entry else {
                panic!("buried pivot entry must be compacted");
            };
            let CompactPivotDeltas::Compact(ref cd) = cp.deltas else {
                panic!("1,000-cell pivot deltas must use CompactCellDeltas");
            };
            compacted_pivot_delta_bytes += cd.payload_bytes;
            assert!(std::sync::Arc::ptr_eq(&cp.pivots_before[0], &cp.pivots_after[0]));
            if let Some(ref first) = first_arc {
                assert!(
                    std::sync::Arc::ptr_eq(first, &cp.pivots_after[0]),
                    "identical PivotTableModel across consecutive buried pivot ops must share Arc"
                );
            } else {
                first_arc = Some(std::sync::Arc::clone(&cp.pivots_after[0]));
            }
        }
        assert!(
            compacted_pivot_delta_bytes * 2 < raw_pivot_delta_bytes,
            "compacted pivot deltas ({compacted_pivot_delta_bytes}B) must be >2x smaller than raw ({raw_pivot_delta_bytes}B)"
        );

        // 2) Push 60 shape edits on 24 shapes (Replace + Append + Pop)
        let mut naive_shape_bytes = 0usize;
        let mut diff_shape_bytes = 0usize;
        for i in 0..60usize {
            let before = wb.sheets[0].textboxes.clone();
            if i == 58 {
                let mut added = crate::textbox::TextBox::default();
                added.id = 999;
                added.name = "Appended".into();
                wb.sheets[0].textboxes.push(added);
            } else if i == 59 {
                wb.sheets[0].textboxes.pop();
            } else {
                let idx = i % 24;
                wb.sheets[0].textboxes[idx].from.1 += 9525;
            }
            let after = wb.sheets[0].textboxes.clone();
            let act = Action {
                label: format!("Shape {i}"),
                deltas: Vec::new(),
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: Some(ShapeEdit { sheet: 0, before, after }),
                pictures: None,
                merges: None,
                refresh_sizes: None,
            };
            naive_shape_bytes += act.payload_bytes();
            undo.push(act);
            assert!(matches!(undo.done.last(), Some(Entry::ShapeDiff(..))));
            diff_shape_bytes += undo.done.last().unwrap().stamp().payload_bytes;
        }
        assert!(
            diff_shape_bytes * 8 < naive_shape_bytes,
            "ShapeDiffAction ({diff_shape_bytes}B) must be >8x smaller than full ShapeEdit cloning ({naive_shape_bytes}B)"
        );

        // 3) Push 4 chart edits on 4 heavy charts
        let mut naive_chart_bytes = 0usize;
        let mut diff_chart_bytes = 0usize;
        for i in 0..4usize {
            let before = wb.sheets[0].charts.clone();
            wb.sheets[0].charts[i].title = format!("Updated Chart {i}");
            let after = wb.sheets[0].charts.clone();
            let edit = ChartUndoEdit {
                sheet: 0,
                charts_before: before,
                charts_after: after,
                deleted_before: Vec::new(),
                deleted_after: Vec::new(),
            };
            naive_chart_bytes += UndoStack::tx_delta_bytes_of(&crate::tx::TxDelta::Chart(Box::new(edit.clone())));
            undo.push_chart_edit(format!("Chart {i}"), (0, 0, 0), edit);
            assert!(matches!(undo.done.last(), Some(Entry::ChartDiff(..))));
            diff_chart_bytes += undo.done.last().unwrap().stamp().payload_bytes;
        }
        assert!(
            diff_chart_bytes * 3 < naive_chart_bytes,
            "ChartDiffAction ({diff_chart_bytes}B) must be >3x smaller than full ChartUndoEdit ({naive_chart_bytes}B)"
        );

        let final_shapes = wb.sheets[0].textboxes.clone();
        let final_charts = wb.sheets[0].charts.clone();
        let total_ops = undo.done.len();
        assert_eq!(total_ops, 70);

        // Undo all 70 steps and verify top-of-stack pivot inflation + bit-exact restoration
        for step in (0..total_ops).rev() {
            if step < 6 {
                assert!(
                    undo.peek_pivot_undo(false).is_some(),
                    "uncovered pivot step {step} must be lazily inflated before undo"
                );
            }
            let applied = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo succeeds");
            assert!(!applied.label.is_empty());
        }
        assert_eq!(wb.sheets[0].textboxes, initial_wb_shapes);
        assert_eq!(wb.sheets[0].charts, initial_wb_charts);
        assert!(wb.sheets[0].get(0, 0).is_none());
        assert!(!wb.sheets[0].is_declared_dynamic_formula(1, 0));

        // Redo all 70 steps and verify top-of-stack pivot inflation on undone stack
        for step in 0..total_ops {
            if step < 6 {
                assert!(
                    undo.peek_pivot_undo(true).is_some(),
                    "uncovered pivot step {step} must be lazily inflated before redo"
                );
            }
            let applied = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo succeeds");
            assert!(!applied.label.is_empty());
        }
        assert_eq!(wb.sheets[0].textboxes, final_shapes);
        assert_eq!(wb.sheets[0].charts, final_charts);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(5000.0));
        assert_eq!(wb.sheets[0].value(999, 0), Value::Number(5999.0));
        assert!(wb.sheets[0].is_declared_dynamic_formula(1, 0));
        assert!(!wb.sheets[0].is_declared_dynamic_formula(2, 0));
    }

    #[test]
    fn push_tx_large_cell_batch_compresses_to_cow_batch_and_respects_sheet_id() {
        let mut wb = Workbook::new_blank();
        let mut undo = UndoStack::new();
        let sid = wb.sheets[0].identity;
        let count = (COW_BATCH_THRESHOLD + 512) as u32;
        let mut deltas = Vec::with_capacity(count as usize);
        for r in 0..count {
            let after = Cell { value: Value::Number(r as f64), formula: None };
            wb.sheets[0].set(r, 0, after.clone());
            deltas.push(CellDelta {
                sheet: 0,
                row: r,
                col: 0,
                before: Cell::default(),
                after,
                before_style: 0,
                after_style: 0,
                dynamic: None,
            });
        }
        let commit = crate::tx::TxCommit::from_delta(
            "大批量写入",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids: vec![(0, sid)],
                rich: Vec::new(),
                overwritten_spills: Vec::new(),
                inherited_before: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        );
        let id = undo.push_tx(commit);
        assert!(id > 0);
        assert!(
            matches!(undo.done.last(), Some(Entry::CowBatch(_, _))),
            "large pure CellBatch must compress into Entry::CowBatch"
        );
        // Undo & redo round-trip
        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        assert_eq!(undone.skipped, 0);
        assert!(wb.sheets[0].get(0, 0).is_none());
        assert!(wb.sheets[0].get(count - 1, 0).is_none());
        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo ok");
        assert_eq!(redone.skipped, 0);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(0.0));
        assert_eq!(wb.sheets[0].value(count - 1, 0), Value::Number((count - 1) as f64));

        // Sheet identity mismatch must reject replay (matching TxAction::apply_cell_batch).
        wb.sheets[0].identity = sid.wrapping_add(999);
        let skipped = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("skipped report");
        assert_eq!(skipped.skipped, count as usize);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(0.0));
    }

    #[test]
    fn numeric_sort_undo_redo_columnar_gather_preserves_values_styles_row_heights_and_has_formulas() {
        use crate::data_tools::CompactSort;
        use crate::model::Value;

        // 25,000 rows x 5 cols = 125,000 cells (> 100,000 NumericSort threshold)
        let rows = 25_000u32;
        let cols = 5u32;
        let mut sh = Sheet::new("NumSort");
        for r in 0..rows {
            let key = ((r.wrapping_mul(2654435761)) % rows) as f64;
            sh.set(r, 0, Cell { value: Value::Number(key), formula: None });
            for c in 1..cols {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: Value::Number((r * 10 + c) as f64),
                        formula: None,
                    },
                );
            }
            if r % 7 == 0 {
                sh.set_style(r, 2, 3);
            }
        }
        sh.rows.set(10, 36.0);
        sh.rows.set(12_345, 42.5);
        assert!(!sh.cells().has_formulas());

        let original = sh.clone();
        let region = (0, 0, rows - 1, cols - 1);
        let sort = CompactSort::plan(&sh, 0, region, 0, true, false)
            .expect("plan ok")
            .expect("numeric CompactSort");
        assert!(matches!(sort, CompactSort::Numeric(_)));
        let forward_changed = sort.apply_to_sheet(&mut sh);
        assert!(forward_changed > 0);
        let sorted_snap = sh.clone();

        let mut undo = UndoStack::new();
        undo.push_compact_sort("排序", sort, (0, 0, 0));
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sh;

        // Undo via columnar gather
        let t0 = std::time::Instant::now();
        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        let undo_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(undone.skipped, 0);
        assert_eq!(undone.touched_count(), forward_changed);
        assert!(!wb.sheets[0].cells().has_formulas());
        assert_eq!(wb.sheets[0].used_bounds(), original.used_bounds());
        assert_eq!(wb.sheets[0].rows.size(10), 36.0);
        assert_eq!(wb.sheets[0].rows.size(12_345), 42.5);
        for &r in &[0u32, 1, 7, 100, 12_345, rows - 1] {
            for c in 0..cols {
                assert_eq!(wb.sheets[0].value(r, c), original.value(r, c), "undo mismatch ({r},{c})");
                assert_eq!(wb.sheets[0].style_of(r, c), original.style_of(r, c), "undo style ({r},{c})");
            }
        }

        // Redo via columnar gather
        let t1 = std::time::Instant::now();
        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo ok");
        let redo_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(redone.skipped, 0);
        assert_eq!(redone.touched_count(), forward_changed);
        assert!(!wb.sheets[0].cells().has_formulas());
        assert_eq!(wb.sheets[0].used_bounds(), sorted_snap.used_bounds());
        assert_eq!(wb.sheets[0].rows.size(10), 36.0);
        assert_eq!(wb.sheets[0].rows.size(12_345), 42.5);
        for &r in &[0u32, 1, 7, 100, 12_345, rows - 1] {
            for c in 0..cols {
                assert_eq!(wb.sheets[0].value(r, c), sorted_snap.value(r, c), "redo mismatch ({r},{c})");
                assert_eq!(wb.sheets[0].style_of(r, c), sorted_snap.style_of(r, c), "redo style ({r},{c})");
            }
        }
        eprintln!("[perf] NumericSort 125k cells: undo={undo_ms:.2}ms redo={redo_ms:.2}ms");
    }

    #[test]
    fn mixed_sort_undo_redo_columnar_gather_handles_formulas_styles_dynamic_and_conflicts() {
        use crate::data_tools::CompactSort;
        use crate::model::Value;

        // 1) Conflict-free Mixed sort with DictText, numbers, relative formulas (including one that
        // shifts toward row 0 -> #REF! on forward sort and must restore verbatim on undo!), styles,
        // custom row heights, and dynamic formula declarations.
        let mut sh = Sheet::new("MixedSort");
        let rows = 12u32;
        let depts = ["Sales", "Ops", "Eng"];
        for r in 0..rows {
            let key = (rows - 1 - r) as f64;
            sh.set(r, 0, Cell { value: Value::Number(key), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(depts[(r as usize) % 3].into()), formula: None });
            sh.set(
                r,
                2,
                Cell {
                    value: Value::Number(r as f64),
                    formula: Some(format!("=A{}+$A$1", r + 1).into()),
                },
            );
            sh.set(r, 3, Cell { value: Value::Number(10.0), formula: None });
            if r % 2 == 0 {
                sh.set_style(r, 1, 5);
            }
        }
        // Row 10 references A2 (offset -8); when moved to row 1 (shift -9), row becomes < 0 -> #REF!
        sh.set(10, 2, Cell { value: Value::Number(99.0), formula: Some("=A2".into()) });
        sh.set_with_dynamic_declaration(
            3,
            3,
            Cell { value: Value::Number(1.0), formula: Some("=SEQUENCE(1)".into()) },
            true,
        );
        sh.rows.set(5, 29.0);

        let original = sh.clone();
        let region = (0, 0, rows - 1, 3);
        let sort = CompactSort::plan_with_min_area(&sh, 0, region, 0, true, false, 0)
            .expect("plan ok")
            .expect("mixed CompactSort");
        assert!(matches!(sort, CompactSort::Mixed { .. }));
        let expected_changed = sort.deltas().count();
        assert_eq!(sort.apply_to_sheet(&mut sh), expected_changed);
        let sorted_snap = sh.clone();
        assert!(sh.cells().has_formulas());
        assert_eq!(sh.formula_of(1, 2), Some("=#REF!"));

        let mut undo = UndoStack::new();
        undo.push_compact_sort("混合排序", sort, (0, 0, 0));
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sh;

        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        assert_eq!(undone.skipped, 0);
        assert_eq!(undone.touched_count(), expected_changed);
        assert_eq!(wb.sheets[0].formula_of(10, 2), Some("=A2"), "undo must restore pre-clamp formula verbatim");
        assert_eq!(wb.sheets[0].rows.size(5), 29.0);
        assert_eq!(wb.sheets[0].used_bounds(), original.used_bounds());
        assert_eq!(wb.sheets[0].cells().has_formulas(), original.cells().has_formulas());
        assert_eq!(
            wb.sheets[0].dynamic_formula_declarations(),
            original.dynamic_formula_declarations()
        );
        for r in 0..rows {
            for c in 0..4 {
                assert_eq!(wb.sheets[0].get(r, c), original.get(r, c), "undo cell ({r},{c})");
                assert_eq!(wb.sheets[0].style_of(r, c), original.style_of(r, c), "undo style ({r},{c})");
            }
        }

        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo ok");
        assert_eq!(redone.skipped, 0);
        assert_eq!(redone.touched_count(), expected_changed);
        assert_eq!(wb.sheets[0].formula_of(1, 2), Some("=#REF!"));
        for r in 0..rows {
            for c in 0..4 {
                assert_eq!(wb.sheets[0].get(r, c), sorted_snap.get(r, c), "redo cell ({r},{c})");
                assert_eq!(wb.sheets[0].style_of(r, c), sorted_snap.style_of(r, c), "redo style ({r},{c})");
            }
        }

        // 2) External edit on a non-emitted equal-value cell (col 3 = 10.0 on rows 0 & 11)
        // AND an external edit on a moved cell (0, 0) must fall back to per-cell replay
        // without overwriting either external edit!
        wb.sheets[0].set(0, 3, Cell { value: Value::Number(999.0), formula: None });
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(-555.0), formula: None });
        let partial = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("partial undo");
        assert_eq!(partial.skipped, 1, "only the externally edited delta (0,0) is skipped");
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(-555.0), "external edit preserved");
        assert_eq!(wb.sheets[0].value(0, 3), Value::Number(999.0), "equal-value external edit preserved");
        assert_eq!(wb.sheets[0].value(11, 3), Value::Number(10.0), "partner equal-value cell untouched");
        assert_eq!(wb.sheets[0].value(1, 0), original.value(1, 0), "unaffected cells reverted");
    }

    #[test]
    fn numeric_sort_undo_conflict_on_equal_value_cycle_falls_back_cleanly() {
        use crate::data_tools::NumericSort;
        use crate::model::Value;

        // 3-cycle where col 1 has [10, 10, 20] -> one cell is non-emitted; editing it post-sort
        // must be caught by our cycle check and fall back to per-cell replay without shifting 999.
        let mut sh = Sheet::new("Cycle");
        let rows = [
            (3.0, 10.0),
            (1.0, 10.0),
            (2.0, 20.0),
        ];
        for (r, &(k, v)) in rows.iter().enumerate() {
            sh.set(r as u32, 0, Cell { value: Value::Number(k), formula: None });
            sh.set(r as u32, 1, Cell { value: Value::Number(v), formula: None });
        }
        let sort = NumericSort::plan_with_min_area(&sh, 0, (0, 0, 2, 1), 0, true, 0)
            .expect("plan")
            .expect("numeric sort");
        sort.apply_to_sheet(&mut sh);
        // Sorted rows: (1, 10), (2, 20), (3, 10). Row 0 col 1 had before=10, after=10 -> non-emitted.
        let mut undo = UndoStack::new();
        undo.push_numeric_sort("sort", sort, (0, 0, 0));
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sh;

        // Externally edit non-emitted (0, 1) to 999.
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(999.0), formula: None });
        let res = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo");
        assert_eq!(res.skipped, 0);
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(999.0), "external edit at (0,1) must stay at (0,1)");
        assert_eq!(wb.sheets[0].value(1, 1), Value::Number(10.0));
        assert_eq!(wb.sheets[0].value(2, 1), Value::Number(20.0));
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(3.0));
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(1.0));
        assert_eq!(wb.sheets[0].value(2, 0), Value::Number(2.0));
    }

    #[test]
    fn mixed_sort_vertical_undo_preserves_stationary_formula_updated_cache_via_fallback() {
        use crate::data_tools::CompactSort;
        use crate::model::Value;

        // Row 0 stays stationary (key 1.0) while rows 1 & 2 swap (keys 3.0 & 2.0).
        // Row 0 col 1 is a formula referencing an external cell whose cached value updates
        // post-sort; vertical Mixed undo must detect the updated cached value on the stationary
        // row and fall back to per-cell replay so it never overwrites the fresh cache with stale
        // pre-sort cache from `source`.
        let mut sh = Sheet::new("StationaryFormula");
        sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        sh.set(0, 1, Cell { value: Value::Number(100.0), formula: Some("=E1*10".into()) });
        sh.set(1, 0, Cell { value: Value::Number(3.0), formula: None });
        sh.set(1, 1, Cell { value: Value::Text("row1".into()), formula: None });
        sh.set(2, 0, Cell { value: Value::Number(2.0), formula: None });
        sh.set(2, 1, Cell { value: Value::Text("row2".into()), formula: None });

        let sort = CompactSort::plan_with_min_area(&sh, 0, (0, 0, 2, 1), 0, true, false, 0)
            .expect("plan ok")
            .expect("mixed sort");
        assert!(matches!(sort, CompactSort::Mixed { .. }));
        sort.apply_to_sheet(&mut sh);
        // Simulate recalc updating stationary formula row 0's cached value after sort.
        sh.cells_mut().set_formula_cache(0, 1, Value::Number(250.0));

        let mut undo = UndoStack::new();
        undo.push_compact_sort("排序", sort, (0, 0, 0));
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sh;

        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        assert_eq!(undone.skipped, 0);
        // Moved rows reverted cleanly:
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(3.0));
        assert_eq!(wb.sheets[0].value(1, 1), Value::Text("row1".into()));
        assert_eq!(wb.sheets[0].value(2, 0), Value::Number(2.0));
        assert_eq!(wb.sheets[0].value(2, 1), Value::Text("row2".into()));
        // Stationary formula row 0 keeps its post-sort updated cached value (250.0, NOT stale 100.0):
        assert_eq!(wb.sheets[0].formula_of(0, 1), Some("=E1*10"));
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(250.0));
    }

    // -------------------------------------------------------------------------
    // Problem 3 fixes regression tests (3a-1, 3a-2, 3b, 3c, 3d)
    // -------------------------------------------------------------------------

    #[test]
    fn push_tx_large_batch_with_inherited_before_uses_cow_batch_and_roundtrips() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].row_styles.insert(0, 3);
        wb.sheets[0].col_styles.insert(1, 4);
        let sid = wb.sheets[0].identity;
        let count = (COW_BATCH_THRESHOLD + 616) as u32; // 17,000 > 16,384

        let mut deltas = Vec::with_capacity(count as usize);
        let mut inherited = crate::model::CellJournal::default();
        for r in 0..count {
            let col = if r == 5 { 1 } else { 0 };
            let before_style = wb.sheets[0].style_of(r, col);
            let is_inherited = wb.sheets[0].explicit_style_of(r, col).is_none() && before_style != 0;
            let after_style = if is_inherited { 7 } else { before_style };
            let after = Cell {
                value: Value::Number(f64::from(r + 1)),
                formula: None,
            };
            wb.sheets[0].set(r, col, after.clone());
            if after_style != before_style {
                wb.sheets[0].set_style(r, col, after_style);
                if is_inherited {
                    inherited.insert(CellRef::new(r, col));
                }
            }
            deltas.push(CellDelta {
                sheet: 0,
                row: r,
                col,
                before: Cell::default(),
                after,
                before_style,
                after_style,
                dynamic: None,
            });
        }
        assert!(inherited.contains(&CellRef::new(0, 0)));
        assert!(inherited.contains(&CellRef::new(5, 1)));

        let mut undo = UndoStack::new();
        let commit = crate::tx::TxCommit::from_delta(
            "large inherited style batch",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids: vec![(0, sid)],
                rich: Vec::new(),
                overwritten_spills: Vec::new(),
                inherited_before: vec![(0, inherited)],
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        );
        undo.push_tx(commit);
        assert!(
            matches!(undo.done.last(), Some(Entry::CowBatch(_, _))),
            "large batch with inherited_before must compress into Entry::CowBatch"
        );

        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        assert_eq!(undone.skipped, 0);
        assert_eq!(wb.sheets[0].explicit_style_of(0, 0), None);
        assert_eq!(wb.sheets[0].style_of(0, 0), 3);
        assert_eq!(wb.sheets[0].explicit_style_of(5, 1), None);
        assert_eq!(wb.sheets[0].style_of(5, 1), 4);
        assert!(wb.sheets[0].get(0, 0).is_none());

        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo ok");
        assert_eq!(redone.skipped, 0);
        assert_eq!(wb.sheets[0].explicit_style_of(0, 0), Some(7));
        assert_eq!(wb.sheets[0].explicit_style_of(5, 1), Some(7));
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(1.0));

        // Undo again, then explicitly pin (0, 0) to its inherited style 3; redo must
        // detect the explicit-vs-inherited CAS mismatch and skip (0, 0) while applying the rest.
        undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo 2");
        wb.sheets[0].set_style(0, 0, 3);
        assert_eq!(wb.sheets[0].explicit_style_of(0, 0), Some(3));
        let conflict_redo = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("conflict redo");
        assert_eq!(conflict_redo.skipped, 1);
        assert_eq!(wb.sheets[0].explicit_style_of(0, 0), Some(3));
        assert!(wb.sheets[0].get(0, 0).is_none());
        assert_eq!(wb.sheets[0].explicit_style_of(5, 1), Some(7));
        assert_eq!(wb.sheets[0].value(5, 1), Value::Number(6.0));
    }

    #[test]
    fn push_tx_large_batch_with_rich_text_uses_cow_batch_and_roundtrips() {
        use crate::richtext::RichRun;

        let mut wb = Workbook::new_blank();
        let sid = wb.sheets[0].identity;
        let count = (COW_BATCH_THRESHOLD + 616) as u32;

        // Cell-attached rich cell at (0, 0) + standalone rich-only cell at (25_000, 0).
        let before_cell_0 = Cell { value: Value::Text("old".into()), formula: None };
        let after_cell_0 = Cell { value: Value::Text("new".into()), formula: None };
        let before_runs_0 = vec![RichRun::plain("old")];
        let mut bold_new = RichRun::plain("new");
        bold_new.bold = true;
        let after_runs_0 = vec![bold_new];

        let standalone_row = 25_000u32;
        let standalone_cell = Cell { value: Value::Text("keep".into()), formula: None };
        let mut standalone_after_run = RichRun::plain("keep");
        standalone_after_run.italic = true;
        let standalone_after_runs = vec![standalone_after_run];

        wb.sheets[0].set(standalone_row, 0, standalone_cell.clone());
        wb.sheets[0].rich.insert((standalone_row, 0), standalone_after_runs.clone());

        let mut deltas = Vec::with_capacity(count as usize);
        for r in 0..count {
            let (before, after) = if r == 0 {
                (before_cell_0.clone(), after_cell_0.clone())
            } else {
                (
                    Cell::default(),
                    Cell { value: Value::Number(f64::from(r)), formula: None },
                )
            };
            wb.sheets[0].set(r, 0, after.clone());
            deltas.push(CellDelta {
                sheet: 0,
                row: r,
                col: 0,
                before,
                after,
                before_style: 0,
                after_style: 0,
                dynamic: None,
            });
        }
        wb.sheets[0].rich.insert((0, 0), after_runs_0.clone());

        let rich = vec![
            crate::tx::CellRichDelta {
                sheet: 0,
                row: 0,
                col: 0,
                before_cell: before_cell_0.clone(),
                after_cell: after_cell_0.clone(),
                before_runs: Some(before_runs_0.clone()),
                after_runs: Some(after_runs_0.clone()),
            },
            crate::tx::CellRichDelta {
                sheet: 0,
                row: standalone_row,
                col: 0,
                before_cell: standalone_cell.clone(),
                after_cell: standalone_cell.clone(),
                before_runs: None,
                after_runs: Some(standalone_after_runs.clone()),
            },
        ];

        let mut undo = UndoStack::new();
        let commit = crate::tx::TxCommit::from_delta(
            "large rich batch",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids: vec![(0, sid)],
                rich,
                overwritten_spills: Vec::new(),
                inherited_before: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        );
        undo.push_tx(commit);
        assert!(
            matches!(undo.done.last(), Some(Entry::CowBatch(_, _))),
            "large batch with rich deltas must compress into Entry::CowBatch"
        );

        wb.sheets[0].rich_dirty = false;
        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        assert_eq!(undone.skipped, 0);
        assert_eq!(wb.sheets[0].rich.get(&(0, 0)), Some(&before_runs_0));
        assert_eq!(wb.sheets[0].rich.get(&(standalone_row, 0)), None);
        assert!(wb.sheets[0].rich_dirty);

        wb.sheets[0].rich_dirty = false;
        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo ok");
        assert_eq!(redone.skipped, 0);
        assert_eq!(wb.sheets[0].rich.get(&(0, 0)), Some(&after_runs_0));
        assert_eq!(wb.sheets[0].rich.get(&(standalone_row, 0)), Some(&standalone_after_runs));
        assert!(wb.sheets[0].rich_dirty);

        // Mutate standalone rich runs before undo -> standalone rich delta must be skipped.
        let external_runs = vec![RichRun::plain("peer")];
        wb.sheets[0].rich.insert((standalone_row, 0), external_runs.clone());
        let conflict = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("conflict undo");
        assert_eq!(conflict.skipped, 1);
        assert_eq!(wb.sheets[0].rich.get(&(standalone_row, 0)), Some(&external_runs));
        assert_eq!(wb.sheets[0].rich.get(&(0, 0)), Some(&before_runs_0));
    }

    #[test]
    fn push_tx_large_batch_with_overwritten_spills_uses_cow_batch_and_roundtrips() {
        let mut wb = Workbook::new_blank();
        let sid = wb.sheets[0].identity;
        let count = (COW_BATCH_THRESHOLD + 616) as u32;

        let mut deltas = Vec::with_capacity(count as usize);
        let mut overwritten_spills = Vec::new();
        for r in 0..count {
            if r == 2 {
                // Same-value spill overwrite: before was spilled 42.0, after is authored 42.0.
                let cell = Cell { value: Value::Number(42.0), formula: None };
                wb.sheets[0].set(r, 0, cell.clone());
                overwritten_spills.push((0, r, 0));
                deltas.push(CellDelta {
                    sheet: 0,
                    row: r,
                    col: 0,
                    before: cell.clone(),
                    after: cell,
                    before_style: 0,
                    after_style: 0,
                    dynamic: None,
                });
            } else if r == 3 {
                // Value-changing spill overwrite: before was blank (spill tail), after is 99.0.
                let after = Cell { value: Value::Number(99.0), formula: None };
                wb.sheets[0].set(r, 0, after.clone());
                overwritten_spills.push((0, r, 0));
                deltas.push(CellDelta {
                    sheet: 0,
                    row: r,
                    col: 0,
                    before: Cell::default(),
                    after,
                    before_style: 0,
                    after_style: 0,
                    dynamic: None,
                });
            } else {
                let after = Cell { value: Value::Number(f64::from(r)), formula: None };
                wb.sheets[0].set(r, 0, after.clone());
                deltas.push(CellDelta {
                    sheet: 0,
                    row: r,
                    col: 0,
                    before: Cell::default(),
                    after,
                    before_style: 0,
                    after_style: 0,
                    dynamic: None,
                });
            }
        }

        let mut undo = UndoStack::new();
        let commit = crate::tx::TxCommit::from_delta(
            "large spill overwrite",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids: vec![(0, sid)],
                rich: Vec::new(),
                overwritten_spills,
                inherited_before: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        );
        undo.push_tx(commit);
        assert!(
            matches!(undo.done.last(), Some(Entry::CowBatch(_, _))),
            "large batch with overwritten_spills must compress into Entry::CowBatch"
        );

        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        assert_eq!(undone.skipped, 0);
        assert!(undo.last_needs_recalc);
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(2, 0)));
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(3, 0)));
        assert!(wb.sheets[0].get(3, 0).is_none());

        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo ok");
        assert_eq!(redone.skipped, 0);
        assert!(undo.last_needs_recalc);
        assert!(!wb.sheets[0].spilled.contains(&CellRef::new(2, 0)));
        assert!(!wb.sheets[0].spilled.contains(&CellRef::new(3, 0)));
        assert_eq!(wb.sheets[0].value(2, 0), Value::Number(42.0));
        assert_eq!(wb.sheets[0].value(3, 0), Value::Number(99.0));
    }

    #[test]
    fn push_tx_large_multisheet_batch_uses_cow_batch_and_roundtrips() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Sheet2"));
        wb.sheets.push(Sheet::new("Sheet3"));
        let sids: Vec<(usize, u64)> = wb.sheets.iter().enumerate().map(|(i, s)| (i, s.identity)).collect();
        let per_sheet = 6_000u32; // 18,000 total > 16,384

        let mut deltas = Vec::with_capacity((per_sheet * 3) as usize);
        // Interleave sheets to exercise multi-sheet grouping path as well.
        for r in 0..per_sheet {
            for si in 0..3usize {
                let after = Cell {
                    value: Value::Number(f64::from(r * 10 + si as u32)),
                    formula: None,
                };
                wb.sheets[si].set(r, 0, after.clone());
                deltas.push(CellDelta {
                    sheet: si,
                    row: r,
                    col: 0,
                    before: Cell::default(),
                    after,
                    before_style: 0,
                    after_style: 0,
                    dynamic: None,
                });
            }
        }

        let mut undo = UndoStack::new();
        let commit = crate::tx::TxCommit::from_delta(
            "large multisheet batch",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids: sids.clone(),
                rich: Vec::new(),
                overwritten_spills: Vec::new(),
                inherited_before: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        );
        undo.push_tx(commit);
        match undo.done.last() {
            Some(Entry::CowBatch(_, cow)) => assert_eq!(cow.extra_sheets.len(), 2),
            other => panic!("expected multi-sheet Entry::CowBatch, got {:?}", other.map(Entry::label)),
        }

        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        assert_eq!(undone.skipped, 0);
        for si in 0..3 {
            assert!(wb.sheets[si].get(0, 0).is_none());
            assert!(wb.sheets[si].get(per_sheet - 1, 0).is_none());
        }

        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo ok");
        assert_eq!(redone.skipped, 0);
        for si in 0..3 {
            assert_eq!(wb.sheets[si].value(0, 0), Value::Number(si as f64));
            assert_eq!(
                wb.sheets[si].value(per_sheet - 1, 0),
                Value::Number(f64::from((per_sheet - 1) * 10 + si as u32))
            );
        }

        // Changing sheet 1 identity skips only sheet 1 while reverting sheets 0 and 2.
        wb.sheets[1].identity = sids[1].1.wrapping_add(777);
        let partial = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("partial undo");
        assert_eq!(partial.skipped, per_sheet as usize);
        assert!(wb.sheets[0].get(0, 0).is_none());
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(1.0));
        assert!(wb.sheets[2].get(0, 0).is_none());
    }

    #[test]
    fn push_tx_large_dispimg_batch_uses_cow_batch_and_supports_image_redo() {
        let mut wb = Workbook::new_blank();
        let sid = wb.sheets[0].identity;
        let count = (COW_BATCH_THRESHOLD + 616) as u32;
        let img_id = "ID_LARGE_BATCH_IMG".to_string();
        let asset = crate::cell_images::CellImage {
            data: std::sync::Arc::new(vec![0x89, 0x50, 0x4E, 0x47, 1, 2, 3, 4]),
            ext: "png".into(),
            alt: "logo".into(),
            width: 1,
            height: 1,
        };
        wb.cell_images.insert(img_id.clone(), asset.clone());
        wb.cell_image_catalog.insert(img_id.clone());

        let dispimg_cell = Cell {
            value: Value::Empty,
            formula: Some(format!("=_xlfn.DISPIMG(\"{img_id}\",1)").into()),
        };
        let mut deltas = Vec::with_capacity(count as usize);
        for r in 0..count {
            let after = if r == 0 {
                dispimg_cell.clone()
            } else {
                Cell { value: Value::Number(f64::from(r)), formula: None }
            };
            wb.sheets[0].set(r, 0, after.clone());
            deltas.push(CellDelta {
                sheet: 0,
                row: r,
                col: 0,
                before: Cell::default(),
                after,
                before_style: 0,
                after_style: 0,
                dynamic: None,
            });
        }

        let mut undo = UndoStack::new();
        let entry_id = undo.push_tx(crate::tx::TxCommit::from_delta(
            "large dispimg batch",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids: vec![(0, sid)],
                rich: Vec::new(),
                overwritten_spills: Vec::new(),
                inherited_before: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        ));
        undo.attach_added_image(entry_id, img_id.clone(), asset);
        assert!(
            matches!(undo.done.last(), Some(Entry::CowBatch(_, _))),
            "large DISPIMG batch must compress into Entry::CowBatch"
        );

        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        assert_eq!(undone.skipped, 0);
        assert!(!wb.cell_images.contains_key(&img_id));
        assert!(wb.sheets[0].get(0, 0).is_none());

        let pending = undo
            .pending_local_image_redo(&wb)
            .expect("pending local image redo")
            .expect("valid image redo patch");
        assert_eq!(pending.0, entry_id);
        assert!(pending.1.image_assets().any(|(id, _)| *id == img_id));

        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo ok");
        assert_eq!(redone.skipped, 0);
        assert!(wb.cell_images.contains_key(&img_id));
        assert_eq!(
            wb.sheets[0].formula_of(0, 0),
            Some("=_xlfn.DISPIMG(\"ID_LARGE_BATCH_IMG\",1)")
        );
    }

    #[test]
    fn cow_batch_col_major_parallel_matches_row_major_exactly() {
        let rows = 4_000u32;
        let cols = 6u32; // 24,000 cells across 16 pages x 6 cols -> exercises parallel col_major path
        let shared_text: std::sync::Arc<str> = std::sync::Arc::from("SharedDepartmentLabel");

        let make_delta = |r: u32, c: u32| -> CellDelta {
            let before = if r % 11 == 0 {
                Cell { value: Value::Number(f64::from(r + c)), formula: None }
            } else {
                Cell::default()
            };
            let after = match c {
                0 | 1 => Cell { value: Value::Number(f64::from(r * 10 + c)), formula: None },
                2 => Cell { value: Value::Text(std::sync::Arc::clone(&shared_text).into()), formula: None },
                3 => Cell { value: Value::Text(format!("row-{r}").into()), formula: None },
                4 => Cell {
                    value: Value::Number(f64::from(r)),
                    formula: Some(format!("=A{}+B{}", r + 1, r + 1).into()),
                },
                _ => Cell { value: Value::Bool(r % 2 == 0), formula: None },
            };
            let dynamic = if c == 4 && r % 50 == 0 { Some((false, true)) } else { None };
            CellDelta {
                sheet: 0,
                row: r,
                col: c,
                before,
                after,
                before_style: if r % 5 == 0 { 1 } else { 0 },
                after_style: if r % 3 == 0 { 2 } else { 0 },
                dynamic,
            }
        };

        let mut row_major = Vec::with_capacity((rows * cols) as usize);
        for r in 0..rows {
            for c in 0..cols {
                row_major.push(make_delta(r, c));
            }
        }
        let mut col_major = Vec::with_capacity((rows * cols) as usize);
        for c in 0..cols {
            for r in 0..rows {
                col_major.push(make_delta(r, c));
            }
        }

        let (cow_rm, bytes_rm) = CowBatchAction::from_tx_cell_batch(
            &row_major,
            &[(0, 42)],
            &[],
            &[],
            &[],
            &[],
            "rm".into(),
            (0, 0, 0),
            0,
        )
        .expect("row_major cow batch");
        let (cow_cm, bytes_cm) = CowBatchAction::from_tx_cell_batch(
            &col_major,
            &[(0, 42)],
            &[],
            &[],
            &[],
            &[],
            "cm".into(),
            (0, 0, 0),
            0,
        )
        .expect("col_major cow batch");

        assert_eq!(cow_cm.all_mask, cow_rm.all_mask);
        assert_eq!(cow_cm.cell_mask, cow_rm.cell_mask);
        assert_eq!(cow_cm.style_mask, cow_rm.style_mask);
        assert_eq!(cow_cm.before_styles, cow_rm.before_styles);
        assert_eq!(cow_cm.after_styles, cow_rm.after_styles);
        assert_eq!(cow_cm.before_dynamic, cow_rm.before_dynamic);
        assert_eq!(cow_cm.after_dynamic, cow_rm.after_dynamic);
        assert_eq!(cow_cm.before_cells.len(), cow_rm.before_cells.len());
        assert_eq!(cow_cm.after_cells.len(), cow_rm.after_cells.len());
        assert!(cow_cm.before_cells.iter().eq(cow_rm.before_cells.iter()));
        assert!(cow_cm.after_cells.iter().eq(cow_rm.after_cells.iter()));
        assert_eq!(bytes_cm, bytes_rm);

        // Verify undo + redo produce identical sheets for both builds.
        let mut wb_rm = Workbook::new_blank();
        let mut wb_cm = Workbook::new_blank();
        wb_rm.sheets[0].identity = 42;
        wb_cm.sheets[0].identity = 42;
        for d in &row_major {
            wb_rm.sheets[0].set(d.row, d.col, d.after.clone());
            wb_cm.sheets[0].set(d.row, d.col, d.after.clone());
            if d.after_style != 0 {
                wb_rm.sheets[0].set_style(d.row, d.col, d.after_style);
                wb_cm.sheets[0].set_style(d.row, d.col, d.after_style);
            }
            if d.dynamic == Some((false, true)) {
                wb_rm.sheets[0].declared_dynamic_formulas.insert(CellRef::new(d.row, d.col));
                wb_cm.sheets[0].declared_dynamic_formulas.insert(CellRef::new(d.row, d.col));
            }
        }
        let mut u_rm = UndoStack::new();
        let mut u_cm = UndoStack::new();
        u_rm.push_done(Entry::CowBatch(next_entry(bytes_rm), Box::new(cow_rm)));
        u_cm.push_done(Entry::CowBatch(next_entry(bytes_cm), Box::new(cow_cm)));

        u_rm.undo_workbook(&mut wb_rm, |_, _, _, _| true).unwrap();
        u_cm.undo_workbook(&mut wb_cm, |_, _, _, _| true).unwrap();
        assert!(wb_cm.sheets[0].iter().eq(wb_rm.sheets[0].iter()));
        assert_eq!(wb_cm.sheets[0].styles, wb_rm.sheets[0].styles);
        assert_eq!(wb_cm.sheets[0].declared_dynamic_formulas, wb_rm.sheets[0].declared_dynamic_formulas);

        u_rm.redo_workbook(&mut wb_rm, |_, _, _, _| true).unwrap();
        u_cm.redo_workbook(&mut wb_cm, |_, _, _, _| true).unwrap();
        assert!(wb_cm.sheets[0].iter().eq(wb_rm.sheets[0].iter()));
        assert_eq!(wb_cm.sheets[0].styles, wb_rm.sheets[0].styles);
        assert_eq!(wb_cm.sheets[0].declared_dynamic_formulas, wb_rm.sheets[0].declared_dynamic_formulas);
    }

    #[test]
    fn history_budget_enforced_across_done_and_undone_on_all_escape_paths() {
        let dummy_entry = |bytes: usize, label: &str| -> Entry {
            Entry::cells(
                next_entry(bytes),
                Action {
                    label: label.into(),
                    deltas: Vec::new(),
                    focus: (0, 0, 0),
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    shapes: None,
                    pictures: None,
                    merges: None,
                    refresh_sizes: None,
                },
                None,
                None,
                None,
            )
        };

        // 1) Eviction priority: drops furthest undone[0] / oldest done[0] first while preserving
        // active tops, and drops non-anchor sole entry only when done.len()==1 && undone.len()==1.
        let mut stack = UndoStack::new();
        stack.done.push(dummy_entry(40, "d0"));
        stack.done.push(dummy_entry(40, "d1"));
        stack.undone.push(dummy_entry(40, "u0"));
        stack.undone.push(dummy_entry(40, "u1"));
        stack.enforce_budget(100, BudgetAnchor::DoneTop);
        assert!(stack.total_payload_bytes() <= 100);
        assert_eq!(stack.done.last().map(Entry::label), Some("d1"));
        assert_eq!(stack.undone.last().map(Entry::label), Some("u1"));
        assert_eq!(stack.depth(), (1, 1));

        // Now push both sole entries over budget: DoneTop keeps done.last(), drops undone[0].
        stack.done[0].stamp_mut().payload_bytes = 70;
        stack.undone[0].stamp_mut().payload_bytes = 70;
        stack.enforce_budget(100, BudgetAnchor::DoneTop);
        assert_eq!(stack.depth(), (1, 0));
        assert_eq!(stack.done.last().map(Entry::label), Some("d1"));

        // Symmetric check with UndoneTop anchor.
        stack.undone.push(dummy_entry(70, "u_top"));
        stack.enforce_budget(100, BudgetAnchor::UndoneTop);
        assert_eq!(stack.depth(), (0, 1));
        assert_eq!(stack.undone.last().map(Entry::label), Some("u_top"));

        // 2) commit_local_image_redo restores `undone` and must enforce combined budget <= 256 MiB.
        let mut wb = Workbook::new_blank();
        let mut stack = UndoStack::new();
        stack.done.push(dummy_entry(150 * 1024 * 1024, "done_heavy"));
        stack.undone.push(dummy_entry(150 * 1024 * 1024, "undone_future"));
        let top_redo = dummy_entry(1024, "redo_img");
        let top_redo_id = top_redo.id();
        stack.undone.push(top_redo);
        let patch = std::sync::Arc::new(crate::tx::TxPatch::DefinedNames(
            crate::tx::DefinedNamesPatch {
                sheet_names: Vec::new(),
                before: Vec::new(),
                after: vec![("ImgMark".into(), None, "=1".into())],
            },
        ));
        assert!(stack.commit_local_image_redo(top_redo_id, 99, patch, &wb));
        assert!(
            stack.total_payload_bytes() <= HISTORY_PAYLOAD_BUDGET,
            "commit_local_image_redo must enforce done+undone <= 256 MiB, got {}",
            stack.total_payload_bytes()
        );
        assert_eq!(stack.top_undo_id(), Some(top_redo_id));

        // 3) attach_notes_to_last and extend_last_deltas must enforce done+undone <= 256 MiB.
        let mut stack = UndoStack::new();
        stack.done.push(dummy_entry(180 * 1024 * 1024, "d_big"));
        stack.undone.push(dummy_entry(70 * 1024 * 1024, "u_big"));
        // Currently 250 MiB <= 256 MiB. Adding 10 MiB of notes pushes to 260 MiB -> must trim!
        let big_note_text = "N".repeat(10 * 1024 * 1024);
        stack.attach_notes_to_last(NoteUndoEdit {
            notes: vec![(
                0,
                (0, 0),
                None,
                Some(crate::notes::Note { r: 0, c: 0, text: big_note_text, author: "a".into() }),
            )],
            ..Default::default()
        });
        assert!(
            stack.total_payload_bytes() <= HISTORY_PAYLOAD_BUDGET,
            "attach_notes_to_last must enforce done+undone <= 256 MiB, got {}",
            stack.total_payload_bytes()
        );

        let mut stack = UndoStack::new();
        stack.done.push(dummy_entry(180 * 1024 * 1024, "d_big"));
        stack.undone.push(dummy_entry(70 * 1024 * 1024, "u_big"));
        let extra = vec![CellDelta {
            sheet: 0,
            row: 0,
            col: 0,
            before: Cell::default(),
            after: Cell { value: Value::Text("E".repeat(10 * 1024 * 1024).into()), formula: None },
            before_style: 0,
            after_style: 0,
            dynamic: None,
        }];
        stack.extend_last_deltas(extra);
        assert!(
            stack.total_payload_bytes() <= HISTORY_PAYLOAD_BUDGET,
            "extend_last_deltas must enforce done+undone <= 256 MiB, got {}",
            stack.total_payload_bytes()
        );

        // 4) undo_workbook with CompactPivot inflation on done while undone keeps popped Pivot inflated.
        let make_heavy_pivot = |tag: &str| -> PivotUndoEdit {
            let spec = crate::pivot_multi::PivotSpec2 {
                source: (0, 0, 10, 1),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: crate::pivot_multi::PivotLayout::default(),
            };
            let mut p1 = crate::pivot_engine::PivotTableModel::new(
                format!("P_{tag}_a"),
                "Sheet1".into(),
                None,
                0,
                (0, 0),
                spec.clone(),
            );
            p1.last_meta.written_style_ids = vec![1u16; 40 * 1024 * 1024]; // 80 MiB
            let mut p2 = crate::pivot_engine::PivotTableModel::new(
                format!("P_{tag}_b"),
                "Sheet1".into(),
                None,
                0,
                (0, 0),
                spec,
            );
            p2.last_meta.written_style_ids = vec![2u16; 40 * 1024 * 1024]; // 80 MiB (total 160 MiB inflated!)
            PivotUndoEdit {
                relocation: None,
                target_sheet: 0,
                inserted_sheets: Vec::new(),
                deltas: Vec::new(),
                col_widths: Vec::new(),
                linked_charts: Vec::new(),
                pivots_before: vec![p1],
                pivots_after: vec![p2],
                removed_before: Vec::new(),
                removed_after: Vec::new(),
            }
        };
        let mut stack = UndoStack::new();
        let p_old = make_heavy_pivot("old");
        let p_new = make_heavy_pivot("new");
        // Push two distinct 160 MiB pivots: p_old compacts when p_new is pushed.
        stack.push_pivot_edit("p1", (0, 0, 0), p_old);
        // Compacted p_old shares nothing with p_new; shrink its accounted size to simulate a
        // compacted pivot whose re-inflation on pop_done pushes done + undone over 256 MiB!
        stack.done[0].stamp_mut().payload_bytes = 2 * 1024 * 1024;
        let p_new_entry = Entry::Tx(
            next_entry(160 * 1024 * 1024),
            Box::new(TxAction {
                label: "p2".into(),
                focus: (0, 0, 0),
                by_site: 0,
                retired_spills: Vec::new(),
                delta: crate::tx::TxDelta::Pivot(Box::new(p_new)),
            }),
        );
        stack.push_done(p_new_entry);
        // Now done[0] is CompactPivot (compacted, 160 MiB when inflated) and done[1] is Tx(Pivot, 160 MiB).
        assert!(matches!(stack.done[0], Entry::CompactPivot(_, _)));
        assert!(matches!(stack.done[1], Entry::Tx(_, _)));
        // Undo p2: pop_done inflates done[0] to ~160 MiB while p2 (160 MiB) lands on undone ->
        // combined 320 MiB > 256 MiB, so enforce_budget must evict done[0] and keep undone top <= 256 MiB!
        let _ = stack.undo_workbook(&mut wb, |_, _, _, _| true).expect("pivot undo ok");
        assert!(
            stack.total_payload_bytes() <= HISTORY_PAYLOAD_BUDGET,
            "pivot inflation across undo must stay <= 256 MiB, got {}",
            stack.total_payload_bytes()
        );
        assert_eq!(stack.undone.len(), 1);

        // 5) poll_compaction settling a pending structural entry while `undone` is populated.
        let mut struct_wb = Workbook::new_blank();
        for row in 0..=16_500u32 {
            struct_wb.sheets[0].set(
                row,
                0,
                Cell { value: Value::Number(f64::from(row)), formula: None },
            );
        }
        let op = crate::structural::Structural::DeleteRows { at: 0, n: 100 };
        let snap_before = snapshot_structure(&struct_wb, 0, &op);
        crate::structural::apply_structural_wb(&mut struct_wb, 0, &op);
        let snap_after = snap_before.capture_after(&struct_wb);
        let mut comp_stack = UndoStack::new();
        comp_stack.push_structure("del", snap_before, snap_after, (0, 0, 0));
        // Simulate an already-populated `undone` stack near the 256 MiB budget when compaction finishes.
        comp_stack.undone.push(dummy_entry(HISTORY_PAYLOAD_BUDGET - 64, "u_old"));
        comp_stack.undone.push(dummy_entry(HISTORY_PAYLOAD_BUDGET - 64, "u_near"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while comp_stack.poll_compaction() {
            assert!(std::time::Instant::now() < deadline, "compaction timed out");
            std::thread::yield_now();
        }
        assert!(
            comp_stack.total_payload_bytes() <= HISTORY_PAYLOAD_BUDGET,
            "poll_compaction must enforce done+undone <= 256 MiB, got {}",
            comp_stack.total_payload_bytes()
        );

        // 6) CowBatch `excluded` growth during partial undo when done+undone approaches 256 MiB.
        let mut cow_wb = Workbook::new_blank();
        let mut before_cow = cow_wb.sheets[0].clone();
        let mut after_cow = cow_wb.sheets[0].clone();
        for r in 0..1_024u32 {
            before_cow.set(r, 0, Cell { value: Value::Number(f64::from(r)), formula: None });
            after_cow.set(r, 0, Cell { value: Value::Number(f64::from(r + 10_000)), formula: None });
        }
        cow_wb.sheets[0] = after_cow.clone();
        let mut cow_stack = UndoStack::new();
        cow_stack.push_cow_batch("batch", 0, &before_cow, &after_cow, (0, 0, 0));
        let cow_initial = cow_stack.done[0].stamp().payload_bytes;
        // Fill `undone` so remaining headroom is smaller than the excluded CellJournal growth!
        cow_stack.undone.push(dummy_entry(HISTORY_PAYLOAD_BUDGET - cow_initial - 16, "u_full"));
        // Reject half the cells via guard so `excluded` grows during undo -> must enforce budget!
        let _ = cow_stack.undo_workbook(&mut cow_wb, |_, r, _, _| r % 2 == 0).expect("partial cow undo");
        assert!(
            cow_stack.total_payload_bytes() <= HISTORY_PAYLOAD_BUDGET,
            "CowBatch excluded growth on undo must stay <= 256 MiB, got {}",
            cow_stack.total_payload_bytes()
        );
    }

    #[test]
    fn arc_str_dedup_prevents_repeat_and_double_billing_across_undo_paths() {
        use std::sync::Arc;

        let shared_text: Arc<str> = Arc::from("T".repeat(300));
        let shared_formula: Arc<str> = Arc::from(format!("=\"{}\"", "F".repeat(200)));
        let n = 50_000usize;

        // 1) Action::payload_bytes on 50k style-only cells sharing one 300B text + 200B formula.
        let mut deltas = Vec::with_capacity(n);
        for r in 0..n as u32 {
            let cell = Cell {
                value: Value::Text(Arc::clone(&shared_text).into()),
                formula: Some(Arc::clone(&shared_formula)),
            };
            deltas.push(CellDelta {
                sheet: 0,
                row: r,
                col: 0,
                before: cell.clone(),
                after: cell,
                before_style: 0,
                after_style: 2,
                dynamic: None,
            });
        }
        let action = Action {
            label: "style".into(),
            deltas: deltas.clone(),
            focus: (0, 0, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        };
        let raw_struct = action.deltas.capacity() * std::mem::size_of::<CellDelta>();
        let action_heap = action.payload_bytes() - raw_struct;
        assert!(
            action_heap < 4_096,
            "50k shared Arc<str> cells must bill ~500 B heap (not 50 MB), got {action_heap}"
        );

        // 2) CowBatchAction::from_tx_cell_batch on the same 50k style-only cells.
        let (_, cow_bytes) = CowBatchAction::from_tx_cell_batch(
            &deltas,
            &[(0, 1)],
            &[],
            &[],
            &[],
            &[],
            "style".into(),
            (0, 0, 0),
            0,
        )
        .expect("cow batch");
        assert!(
            cow_bytes < 4 * 1024 * 1024,
            "50k style-only CowBatch with shared Arc<str> should be compact, got {cow_bytes}"
        );

        // 3) CowBatchAction::from_sheets_with on 50k cells sharing one 300B Arc<str> (DictText).
        let before_sh = Sheet::new("Before");
        let mut after_sh = before_sh.clone();
        for r in 0..n as u32 {
            after_sh.set(
                r,
                0,
                Cell {
                    value: Value::Text(Arc::clone(&shared_text).into()),
                    formula: None,
                },
            );
        }
        let prepared = PreparedCowBatch::from_sheets_with(
            "bulk text",
            0,
            &before_sh,
            &after_sh,
            (0, 0, 0),
            0,
            None,
        )
        .expect("prepared cow batch");
        assert!(
            prepared.bytes < 2 * 1024 * 1024,
            "50k shared-string from_sheets_with must dedup Arc<str>/DictText (not 15+ MB), got {}",
            prepared.bytes
        );

        // 4) TxDelta::CellBatch + SparseShift + CompactCellDeltas + extend_last_deltas with 64 KiB Arc.
        let big_shared: Arc<str> = Arc::from("S".repeat(64 * 1024));
        let shared_deltas: Vec<CellDelta> = (0..500u32)
            .map(|r| {
                let c = Cell { value: Value::Text(Arc::clone(&big_shared).into()), formula: None };
                CellDelta {
                    sheet: 0,
                    row: r,
                    col: 0,
                    before: c.clone(),
                    after: c,
                    before_style: 0,
                    after_style: 1,
                    dynamic: None,
                }
            })
            .collect();
        let tx_batch_bytes = UndoStack::tx_delta_bytes_of(&crate::tx::TxDelta::CellBatch {
            deltas: Arc::new(shared_deltas.clone()),
            sheet_ids: vec![(0, 1)],
            rich: Vec::new(),
            overwritten_spills: Vec::new(),
            inherited_before: Vec::new(),
            vm: Vec::new(),
            arrays: Vec::new(),
        });
        assert!(
            tx_batch_bytes < 512 * 1024,
            "500 deltas sharing one 64 KiB Arc must bill ~64 KiB (not 64 MiB), got {tx_batch_bytes}"
        );
        let compact = CompactCellDeltas::from_deltas(&shared_deltas).expect("compact deltas");
        assert!(
            compact.payload_bytes < 512 * 1024,
            "CompactCellDeltas must dedup shared Arc<str>, got {}",
            compact.payload_bytes
        );
        let mut undo = UndoStack::new();
        undo.push(Action {
            label: "seed".into(),
            deltas: vec![CellDelta {
                sheet: 0,
                row: 999,
                col: 0,
                before: Cell::default(),
                after: Cell { value: Value::Number(1.0), formula: None },
                before_style: 0,
                after_style: 0,
                dynamic: None,
            }],
            focus: (0, 999, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
        let before_ext = undo.total_payload_bytes();
        undo.extend_last_deltas(shared_deltas);
        let ext_delta = undo.total_payload_bytes() - before_ext;
        assert!(
            ext_delta < 512 * 1024,
            "extend_last_deltas must dedup shared Arc<str>, got {ext_delta}"
        );

        // 5) End-to-end non-eviction regression: 500k shared-string style-only edit must NOT
        // prematurely evict prior history (previously billed 500k * 2 * 300 B = 300 MB > 256 MiB!).
        let mut wb = Workbook::new_blank();
        let mut big_before = Sheet::new("Big");
        for r in 0..500_000u32 {
            big_before.set(
                r,
                0,
                Cell {
                    value: Value::Text(Arc::clone(&shared_text).into()),
                    formula: None,
                },
            );
        }
        let mut big_after = big_before.clone();
        big_after.styles.insert_rect(0, 0, 499_999, 0, 5);
        wb.sheets[0] = big_after.clone();
        let mut hist = UndoStack::new();
        hist.push(Action {
            label: "prior_edit".into(),
            deltas: vec![CellDelta {
                sheet: 0,
                row: 0,
                col: 1,
                before: Cell::default(),
                after: Cell { value: Value::Number(7.0), formula: None },
                before_style: 0,
                after_style: 0,
                dynamic: None,
            }],
            focus: (0, 0, 1),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
        hist.push_cow_batch("style_500k", 0, &big_before, &big_after, (0, 0, 0));
        assert_eq!(
            hist.depth().0,
            2,
            "500k shared-string style-only edit must NOT prematurely evict prior history"
        );
        assert!(
            hist.total_payload_bytes() < 32 * 1024 * 1024,
            "500k shared-string style-only edit payload must stay well below 32 MiB, got {}",
            hist.total_payload_bytes()
        );
    }

    #[test]
    fn direct_structural_byte_estimators_cover_patches_tables_and_move_refs() {
        use std::sync::Arc;

        // 1) TxDelta::RoomPatch across multiple TxPatch variants
        let dn_small = crate::tx::TxPatch::DefinedNames(crate::tx::DefinedNamesPatch {
            sheet_names: vec![(0, "Sheet1".into())],
            before: Vec::new(),
            after: vec![("A".into(), Some(0), "=Sheet1!$A$1".into())],
        });
        let dn_large = crate::tx::TxPatch::DefinedNames(crate::tx::DefinedNamesPatch {
            sheet_names: vec![(0, "Sheet1".into())],
            before: Vec::new(),
            after: (0..20)
                .map(|i| (format!("Name_{i}"), Some(0), format!("=SUM(Sheet1!$A$1:$A${})", i + 10)))
                .collect(),
        });
        let dn_small_b = UndoStack::tx_delta_bytes_of(&crate::tx::TxDelta::RoomPatch {
            transaction: 1,
            patch: Arc::new(dn_small),
            sheet_ids: vec![(0, 1)],
            ownership_conflict: false,
        });
        let dn_large_b = UndoStack::tx_delta_bytes_of(&crate::tx::TxDelta::RoomPatch {
            transaction: 2,
            patch: Arc::new(dn_large),
            sheet_ids: vec![(0, 1)],
            ownership_conflict: false,
        });
        assert!(dn_small_b > 0 && dn_large_b > dn_small_b);

        let perm_b = estimate_tx_patch_bytes(&crate::tx::TxPatch::AxisPermute(
            crate::tx::AxisPermutePatch {
                sheet: 0,
                sheet_names: vec![(0, "Sheet1".into())],
                horizontal: false,
                from: 0,
                n: 2,
                at: 5,
            },
        ));
        assert!(perm_b > 0);

        let del_b = estimate_tx_patch_bytes(&crate::tx::TxPatch::DeleteRowIntervals(
            crate::tx::DeleteRowIntervalsPatch {
                sheet: 0,
                sheet_names: vec![(0, "Sheet1".into())],
                delete_row_intervals: vec![(1, 3), (7, 10)],
                label: "删除行".into(),
            },
        ));
        assert!(del_b > 0);

        let tab_b = estimate_tx_patch_bytes(&crate::tx::TxPatch::SheetTab(
            crate::tx::SheetTabPatch {
                base_sheets: vec!["Sheet1".into()],
                after_sheets: vec!["Sheet1".into(), "Report".into()],
                ops: vec![crate::tx::SheetTabOp::Insert {
                    index: 1,
                    sheet: Box::new(crate::tx::PortableNewSheet::blank("Report")),
                }],
            },
        ));
        assert!(tab_b > 0);

        // 2) TxDelta::Table and TxPatch::Table
        let mut wb = Workbook::new_blank();
        for r in 0..4u32 {
            for c in 0..3u32 {
                wb.sheets[0].set(
                    r,
                    c,
                    Cell {
                        value: if r == 0 {
                            Value::Text(format!("Col{c}").into())
                        } else {
                            Value::Number(f64::from(r * 10 + c))
                        },
                        formula: None,
                    },
                );
            }
        }
        let table_patch = crate::tx::TablePatch::prepare(
            &wb,
            &crate::tx::TableIntent::MakeTable {
                sheet: 0,
                range: (0, 0, 3, 2),
                style_name: Some("TableStyleMedium2".into()),
                paint_cells: true,
            },
        )
        .expect("table patch");
        let table_patch_arc = Arc::new(table_patch);
        let table_delta_b = UndoStack::tx_delta_bytes_of(&crate::tx::TxDelta::Table {
            patch: Arc::clone(&table_patch_arc),
            sheet_ids: vec![(0, wb.sheets[0].identity)],
        });
        let table_room_b = estimate_tx_patch_bytes(&crate::tx::TxPatch::from_table((*table_patch_arc).clone()));
        assert!(table_delta_b > 0 && table_room_b > 0);
        // Verify larger table (more painted cells) estimates strictly more bytes.
        let mut wb_big_tbl = Workbook::new_blank();
        for r in 0..20u32 {
            for c in 0..5u32 {
                wb_big_tbl.sheets[0].set(
                    r,
                    c,
                    Cell {
                        value: if r == 0 {
                            Value::Text(format!("Col{c}").into())
                        } else {
                            Value::Number(f64::from(r * 10 + c))
                        },
                        formula: None,
                    },
                );
            }
        }
        let big_table_patch = crate::tx::TablePatch::prepare(
            &wb_big_tbl,
            &crate::tx::TableIntent::MakeTable {
                sheet: 0,
                range: (0, 0, 19, 4),
                style_name: Some("TableStyleMedium2".into()),
                paint_cells: true,
            },
        )
        .expect("big table patch");
        let big_table_b = estimate_table_patch_bytes(&big_table_patch);
        assert!(big_table_b > table_room_b);

        // Additional TxPatch variants: CellShift, ConditionalPaste, CanvasObjects, AxisStructural, Subtotal.
        let cs_patch = crate::cell_shift_patch::CellShiftPatch::prepare(
            &wb,
            0,
            crate::structural::CellShift::new((0, 0, 1, 1), crate::cells::Shift::Vertical, true),
        )
        .expect("cell shift patch");
        assert!(estimate_tx_patch_bytes(&crate::tx::TxPatch::from_cell_shift(cs_patch)) > 0);

        let mut wb_after_paste = wb.clone();
        wb_after_paste.sheets[0].set(5, 0, Cell { value: Value::Text("pasted".into()), formula: None });
        let cp_patch = crate::cell_shift_patch::ConditionalPastePatch::between(&wb, &wb_after_paste, 0, false, false)
            .expect("conditional paste patch");
        assert!(estimate_tx_patch_bytes(&crate::tx::TxPatch::ConditionalPaste(Box::new(cp_patch))) > 0);

        let mut tb_after = wb.sheets[0].textboxes.to_vec();
        tb_after.push(crate::textbox::TextBox {
            id: 2,
            name: "Box1".into(),
            text: "Hello canvas".into(),
            ..Default::default()
        });
        let co_patch = crate::tx::CanvasObjectsPatch::prepare_textboxes(&wb, 0, &tb_after, "新增形状")
            .expect("canvas objects patch");
        assert!(estimate_tx_patch_bytes(&crate::tx::TxPatch::from_canvas_objects(co_patch)) > 0);

        let ax_patch = crate::tx::AxisStructuralPatch::prepare(
            &wb,
            0,
            crate::structural::Structural::InsertRows { at: 1, n: 2 },
        )
        .expect("axis structural patch");
        assert!(estimate_tx_patch_bytes(&crate::tx::TxPatch::from_axis_structural(ax_patch)) > 0);

        // 3) PastedValidation + MoveReferences + TxDelta::Pivot relocation
        let mut sh = Sheet::new("MoveRef");
        let dv_before = Vec::new();
        sh.dv.push(crate::dv::DataValidation {
            ranges: vec![(0, 0, 10, 0)],
            kind: crate::dv::DvKind::Whole,
            op: crate::dv::DvOp::Between,
            f1: "1".into(),
            f2: "100".into(),
            allow_blank: true,
            show_dropdown: true,
            multi_select: false,
            pill_style: false,
            option_colors: Vec::new(),
            cascade_clear: false,
            error_style: crate::dv::DvStyle::Stop,
            show_error: true,
            show_prompt: false,
            error_title: "Invalid".into(),
            error_msg: "Out of range".into(),
            prompt_title: String::new(),
            prompt_msg: String::new(),
        });
        let mut refs = MoveReferences::default();
        let b0 = refs.bytes();
        refs.record_pasted_dv(&sh, dv_before);
        let b1 = refs.bytes();
        assert!(b1 > b0, "adding PastedValidation must increase MoveReferences::bytes");

        let cf_before = crate::cf::CfSheet::default();
        sh.cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(0, 0, 5, 5)],
            rules: vec![crate::cf::CfRule {
                kind: crate::cf::CfKind::Expr { formula: "=A1>10".into(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        sh.cf.dxfs.push(crate::cf::Dxf {
            bold: true,
            fill: Some([255, 240, 200]),
            ..Default::default()
        });
        refs.record_pasted_cf(&sh, cf_before);
        let b2 = refs.bytes();
        assert!(b2 > b1, "adding CfSheet must increase MoveReferences::bytes");

        let t_before = crate::table::Table {
            name: "Table1".into(),
            display: "Table1".into(),
            range: (0, 0, 5, 2),
            columns: vec!["A".into(), "B".into(), "C".into()],
            ..Default::default()
        };
        let mut t_after = t_before.clone();
        t_after.range = (0, 0, 6, 2);
        refs.record_table(sh.identity, t_before, t_after, false);
        let b3 = refs.bytes();
        assert!(b3 > b2, "adding Table must increase MoveReferences::bytes");

        let mut wb_rich = Workbook::new_blank();
        wb_rich.sheets[0].set(0, 0, Cell { value: Value::Text("hello".into()), formula: None });
        refs.install_cut_rich(
            &mut wb_rich,
            vec![crate::tx::CellRichDelta {
                sheet: 0,
                row: 0,
                col: 0,
                before_cell: Cell::default(),
                after_cell: Cell::default(),
                before_runs: None,
                after_runs: Some(vec![crate::richtext::RichRun::plain("hello")]),
            }],
        );
        let b4 = refs.bytes();
        assert!(b4 > b3, "adding cut_rich must increase MoveReferences::bytes");

        let pivot_reloc = PivotUndoEdit {
            relocation: Some(Box::new(PivotMoveEdit {
                references: refs,
                annotations: NoteUndoEdit::default(),
            })),
            target_sheet: 0,
            inserted_sheets: Vec::new(),
            deltas: Vec::new(),
            col_widths: Vec::new(),
            linked_charts: Vec::new(),
            pivots_before: Vec::new(),
            pivots_after: Vec::new(),
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        let pivot_reloc_bytes =
            UndoStack::tx_delta_bytes_of(&crate::tx::TxDelta::Pivot(Box::new(pivot_reloc)));
        assert!(pivot_reloc_bytes >= b4 + 512);
    }

    #[test]
    fn review_fix1_settle_before_replay_on_redo_and_reject_sort_preserve_undone_top() {
        let dummy_cell_entry = |bytes: usize, label: &str, row: u32, val: f64| -> Entry {
            Entry::cells(
                next_entry(bytes),
                Action {
                    label: label.into(),
                    deltas: vec![CellDelta {
                        sheet: 0,
                        row,
                        col: 0,
                        before: Cell::default(),
                        after: Cell { value: Value::Number(val), formula: None },
                        before_style: 0,
                        after_style: 0,
                        dynamic: None,
                    }],
                    focus: (0, row, 0),
                    by_site: 0,
                    snap_before: None,
                    snap_after: None,
                    shapes: None,
                    pictures: None,
                    merges: None,
                    refresh_sizes: None,
                },
                None,
                None,
                None,
            )
        };

        // A) Redo with pending compaction on `done[0]` + near-budget entry on `undone[0]`:
        // `settle_before_replay(BudgetAnchor::UndoneTop)` must evict `done[0]` and keep `undone[0]`
        // so `redo_workbook` replays it instead of returning `None`.
        let mut struct_wb = Workbook::new_blank();
        for row in 0..=16_500u32 {
            struct_wb.sheets[0].set(
                row,
                0,
                Cell { value: Value::Number(f64::from(row)), formula: None },
            );
        }
        let op = crate::structural::Structural::DeleteRows { at: 0, n: 100 };
        let snap_before = snapshot_structure(&struct_wb, 0, &op);
        crate::structural::apply_structural_wb(&mut struct_wb, 0, &op);
        let snap_after = snap_before.capture_after(&struct_wb);

        let mut stack = UndoStack::new();
        stack.push_structure("del-rows", snap_before, snap_after, (0, 0, 0));
        assert!(stack.pending_compaction, "expected background compaction to be pending");
        let redo_row = 20_000u32;
        stack.undone.push(dummy_cell_entry(HISTORY_PAYLOAD_BUDGET - 64, "u_redo", redo_row, 777.0));
        let applied = stack
            .redo_workbook(&mut struct_wb, |_, _, _, _| true)
            .expect("redo_workbook must preserve undone top when settling compaction");
        assert_eq!(applied.label, "u_redo");
        assert_eq!(
            struct_wb.sheets[0].get(redo_row, 0).expect("redone cell").value,
            Value::Number(777.0)
        );
        assert!(stack.total_payload_bytes() <= HISTORY_PAYLOAD_BUDGET);

        // B) `reject_sort` removing a `sort_created` entry from `undone` under budget pressure
        // must anchor on `BudgetAnchor::UndoneTop` (evicting `done`, preserving surviving `undone` top).
        let mut stack_b = UndoStack::new();
        stack_b.done.push(dummy_cell_entry(HISTORY_PAYLOAD_BUDGET - 128, "d_old", 0, 1.0));
        let mut kept_undone = dummy_cell_entry(1024, "u_keep", 1, 2.0);
        // Simulate inflation / already-over-budget surviving undone top once sort_created is removed.
        kept_undone.stamp_mut().payload_bytes = 2048;
        let mut created_on_undone = dummy_cell_entry(64, "u_sort_created", 2, 3.0);
        created_on_undone.stamp_mut().sort_created = Some(999);
        stack_b.undone.push(kept_undone);
        stack_b.undone.push(created_on_undone);
        stack_b.reject_sort(999);
        assert_eq!(stack_b.redo_label(), Some("u_keep"));
        assert!(stack_b.done.is_empty(), "done should be evicted before undone top");
        assert!(stack_b.total_payload_bytes() <= HISTORY_PAYLOAD_BUDGET);

        // C) `reject_sort` restoring a rejected `redo` (`sort_replay.1 == true`) from `done` back to
        // `undone` must anchor on `BudgetAnchor::UndoneTop` so the restored entry is NOT evicted.
        let mut stack_c = UndoStack::new();
        stack_c.done.push(dummy_cell_entry(HISTORY_PAYLOAD_BUDGET - 128, "d_old", 0, 1.0));
        let mut rejected_redo = dummy_cell_entry(4096, "replayed_sort", 1, 2.0);
        rejected_redo.stamp_mut().sort_replay = Some((1234, true, None));
        stack_c.done.push(rejected_redo);
        stack_c.reject_sort(1234);
        assert_eq!(
            stack_c.redo_label(),
            Some("replayed_sort"),
            "reject_sort(redo=true) must keep the entry restored onto undone"
        );
        assert!(stack_c.done.is_empty(), "old done entry should be evicted to fit restored undone top");
        assert!(stack_c.total_payload_bytes() <= HISTORY_PAYLOAD_BUDGET);
    }

    #[test]
    fn review_fix2_multisheet_cow_batch_promotes_surviving_sheet_when_primary_dies() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Sheet2"));
        wb.sheets[0].identity = 101;
        wb.sheets[1].identity = 202;

        let per_sheet = (COW_BATCH_THRESHOLD / 2) + 256;
        let mut deltas = Vec::with_capacity(per_sheet * 2);
        for si in 0..2usize {
            for r in 0..per_sheet as u32 {
                wb.sheets[si].set_style(r, 0, 4);
                deltas.push(CellDelta {
                    sheet: si,
                    row: r,
                    col: 0,
                    before: Cell::default(),
                    after: Cell::default(),
                    before_style: 0,
                    after_style: 4,
                    dynamic: None,
                });
            }
        }

        let mut stack = UndoStack::new();
        stack.push_tx(crate::tx::TxCommit::from_delta(
            "multi-style",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids: vec![(0, 101), (1, 202)],
                overwritten_spills: Vec::new(),
                inherited_before: Vec::new(),
                rich: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        ));
        match stack.done.last() {
            Some(Entry::CowBatch(_, cow)) => {
                assert_eq!(cow.sheet, 0);
                assert_eq!(cow.extra_sheets.len(), 1);
                assert_eq!(cow.extra_sheets[0].sheet, 1);
            }
            other => panic!("expected multi-sheet CowBatch, got {:?}", other.map(Entry::label)),
        }
        let initial_bytes = stack.total_payload_bytes();

        // Replace sheet 0 identity so primary sheet 0 is dead while sheet 1 survives.
        wb.sheets[0].identity = 9999;

        let undone = stack
            .undo_workbook(&mut wb, |_, _, _, _| true)
            .expect("undo should still replay surviving sheet 1");
        assert_eq!(undone.skipped, per_sheet);
        assert_eq!(undone.total_touched, per_sheet);
        assert!(
            undone.style_only,
            "dead skipped primary sheet must not poison surviving sheet's style_only flag"
        );
        assert_eq!(wb.sheets[1].style_of(0, 0), 0);
        assert_eq!(wb.sheets[1].style_of(per_sheet as u32 - 1, 0), 0);
        match stack.undone.last() {
            Some(Entry::CowBatch(_, cow)) => {
                assert_eq!(cow.sheet, 1, "surviving sheet 1 must be promoted into primary slot");
                assert!(cow.extra_sheets.is_empty(), "extra_sheets must be empty after promotion");
            }
            other => panic!("expected promoted CowBatch on undone, got {:?}", other.map(Entry::label)),
        }
        let after_prune_bytes = stack.total_payload_bytes();
        assert!(
            after_prune_bytes < initial_bytes,
            "dropping dead primary sheet must reduce accounted bytes ({after_prune_bytes} < {initial_bytes})"
        );

        let redone = stack
            .redo_workbook(&mut wb, |_, _, _, _| true)
            .expect("redo of promoted sheet 1 should succeed");
        assert_eq!(redone.skipped, 0);
        assert_eq!(redone.total_touched, per_sheet);
        assert!(redone.style_only);
        assert_eq!(wb.sheets[1].style_of(0, 0), 4);
        assert_eq!(wb.sheets[1].style_of(per_sheet as u32 - 1, 0), 4);
    }

    #[test]
    fn review_fix3_duplicate_deltas_returning_to_inherited_style_id_still_unpin_on_undo() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].identity = 77;
        wb.sheets[0].row_styles.insert(0, 3);
        assert_eq!(wb.sheets[0].explicit_style_of(0, 0), None);
        assert_eq!(wb.sheets[0].style_of(0, 0), 3);

        // Non-unique delta order: (0,0) transitions inherited 3 -> explicit 7 -> explicit 3.
        // Net before_style == after_style == 3, yet (0,0) is now explicitly pinned to Some(3).
        let mut deltas = Vec::with_capacity(COW_BATCH_THRESHOLD + 16);
        deltas.push(CellDelta {
            sheet: 0,
            row: 0,
            col: 0,
            before: Cell::default(),
            after: Cell::default(),
            before_style: 3,
            after_style: 7,
            dynamic: None,
        });
        for r in 1..=(COW_BATCH_THRESHOLD as u32 + 8) {
            let cell = Cell { value: Value::Number(f64::from(r)), formula: None };
            wb.sheets[0].set(r, 0, cell.clone());
            deltas.push(CellDelta {
                sheet: 0,
                row: r,
                col: 0,
                before: Cell::default(),
                after: cell,
                before_style: 0,
                after_style: 0,
                dynamic: None,
            });
        }
        deltas.push(CellDelta {
            sheet: 0,
            row: 0,
            col: 0,
            before: Cell::default(),
            after: Cell::default(),
            before_style: 7,
            after_style: 3,
            dynamic: None,
        });
        wb.sheets[0].set_style(0, 0, 3);
        assert_eq!(wb.sheets[0].explicit_style_of(0, 0), Some(3));

        let mut inh_journal = crate::model::CellJournal::default();
        inh_journal.insert(CellRef::new(0, 0));
        let mut stack = UndoStack::new();
        stack.push_tx(crate::tx::TxCommit::from_delta(
            "dup-inherited-style",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids: vec![(0, 77)],
                overwritten_spills: Vec::new(),
                inherited_before: vec![(0, inh_journal)],
                rich: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        ));
        assert!(matches!(stack.done.last(), Some(Entry::CowBatch(_, _))));

        stack.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        assert_eq!(
            wb.sheets[0].explicit_style_of(0, 0),
            None,
            "undo must restore inherited style (None) even when duplicate deltas ended on the inherited style id"
        );
        assert_eq!(wb.sheets[0].style_of(0, 0), 3);

        stack.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo ok");
        assert_eq!(wb.sheets[0].explicit_style_of(0, 0), Some(3));
    }

    #[test]
    fn review_fix5_matches_image_replay_snapshot_batch_with_unchanged_spill() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].identity = 55;
        let mut before = wb.sheets[0].clone();
        before.set(1, 0, Cell { value: Value::Number(42.0), formula: None });
        before.spilled.insert(CellRef::new(1, 0));

        let mut after = before.clone();
        after.set(
            0,
            0,
            Cell { value: Value::Text("img".into()), formula: Some("=DISPIMG(\"ID_1\", 1)".into()) },
        );
        // Cell (1, 0) changes cached spill value while remaining spilled in BOTH before and after snapshots.
        after.set(1, 0, Cell { value: Value::Number(99.0), formula: None });
        after.spilled.insert(CellRef::new(1, 0));
        wb.sheets[0] = after.clone();

        let prepared = PreparedCowBatch::from_sheets("snap-dispimg", 0, &before, &after, (0, 0, 0), 0)
            .expect("snapshot cow batch");
        assert!(prepared.action.from_snapshots);
        assert!(prepared.action.before_spilled.contains(&CellRef::new(1, 0)));
        assert!(prepared.action.after_spilled.contains(&CellRef::new(1, 0)));
        assert!(
            prepared.action.matches_image_replay(&wb, false, &mut |_, _, _, _| true),
            "snapshot CowBatch with unchanged spill cell must not fail matches_image_replay"
        );
    }

    #[test]
    fn review_fix6_multisheet_batch_notes_dead_sheets_isolation_and_rich_conflict_cas() {
        // Case A: Both cell sheets (0 & 1) are replaced with unrelated sheets (different identity),
        // while `batch_notes` has entries targeting dead sheets 0 & 1 AND surviving sheet 2.
        // Undo must isolate replaced sheets 0 & 1, revert sheet 2's note, repoint `self.sheet`/`snapshot_identity`,
        // free cell/mask capacities, and allow subsequent redo on sheet 2 to succeed.
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Sheet2"));
        wb.sheets.push(Sheet::new("Sheet3"));
        wb.sheets[0].identity = 101;
        wb.sheets[1].identity = 202;
        wb.sheets[2].identity = 303;

        let per_sheet = (COW_BATCH_THRESHOLD / 2) + 128;
        let mut deltas = Vec::with_capacity(per_sheet * 2);
        for si in 0..2usize {
            for r in 0..per_sheet as u32 {
                let after = Cell { value: Value::Number(f64::from(r + 1)), formula: None };
                wb.sheets[si].set(r, 0, after.clone());
                deltas.push(CellDelta {
                    sheet: si,
                    row: r,
                    col: 0,
                    before: Cell::default(),
                    after,
                    before_style: 0,
                    after_style: 0,
                    dynamic: None,
                });
            }
        }
        let s0_note = crate::notes::Note { r: 0, c: 0, text: "s0-note".into(), author: "u".into() };
        let s1_link = crate::hyperlinks::Hyperlink {
            target: "https://example.invalid/old".into(),
            external: true,
            ..Default::default()
        };
        let s2_note = crate::notes::Note { r: 0, c: 0, text: "s2-note".into(), author: "u".into() };
        wb.sheets[0].notes.insert(CellRef::new(0, 0), s0_note.clone());
        wb.sheets[1].hyperlinks.insert((0, 0), s1_link.clone());
        wb.sheets[2].notes.insert(CellRef::new(0, 0), s2_note.clone());

        let mut stack = UndoStack::new();
        stack.push_tx(crate::tx::TxCommit::from_delta(
            "multi-with-notes",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids: vec![(0, 101), (1, 202)],
                overwritten_spills: Vec::new(),
                inherited_before: Vec::new(),
                rich: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        ));
        stack.attach_notes_to_last(NoteUndoEdit {
            notes: vec![
                (0, (0, 0), None, Some(s0_note.clone())),
                (2, (0, 0), None, Some(s2_note.clone())),
            ],
            links: vec![(1, (0, 0), None, Some(s1_link.clone()))],
            ..Default::default()
        });
        let initial_bytes = stack.total_payload_bytes();

        // Replace sheets 0 & 1 with unrelated sheets keeping identical note/link content at (0,0);
        // dead-sheet identity filtering must prevent batch_notes from mutating either replacement sheet.
        wb.sheets[0].identity = 9991;
        wb.sheets[1].identity = 9992;

        let undone = stack
            .undo_workbook(&mut wb, |_, _, _, _| true)
            .expect("undo should still replay surviving sheet 2 note");
        assert_eq!(
            wb.sheets[0].notes.get(&CellRef::new(0, 0)),
            Some(&s0_note),
            "replaced sheet 0 note must NOT be mutated"
        );
        assert_eq!(
            wb.sheets[1].hyperlinks.get(&(0, 0)),
            Some(&s1_link),
            "replaced sheet 1 hyperlink must NOT be mutated"
        );
        assert_eq!(
            wb.sheets[2].notes.get(&CellRef::new(0, 0)),
            None,
            "surviving sheet 2 note must be undone"
        );
        assert!(undone.skipped >= per_sheet * 2 + 2);
        match stack.undone.last() {
            Some(Entry::CowBatch(_, cow)) => {
                assert_eq!(cow.sheet, 2, "must repoint self.sheet to surviving sheet 2");
                assert_eq!(cow.snapshot_identity, 0, "must clear stale dead snapshot_identity");
                assert!(cow.extra_sheets.is_empty());
                assert!(cow.all_mask.is_empty());
                assert_eq!(cow.before_dynamic.capacity(), 0);
                assert_eq!(cow.cell_rich.capacity(), 0);
            }
            other => panic!("expected surviving notes-only CowBatch on undone, got {:?}", other.map(Entry::label)),
        }
        assert!(stack.total_payload_bytes() < initial_bytes);

        // Redo must succeed through `apply_single` and restore sheet 2's note while leaving sheets 0 & 1 untouched.
        let _redone = stack
            .redo_workbook(&mut wb, |_, _, _, _| true)
            .expect("redo of surviving sheet 2 batch_notes must succeed");
        assert_eq!(wb.sheets[2].notes.get(&CellRef::new(0, 0)), Some(&s2_note));
        assert_eq!(wb.sheets[0].notes.get(&CellRef::new(0, 0)), Some(&s0_note));
        assert_eq!(wb.sheets[1].hyperlinks.get(&(0, 0)), Some(&s1_link));

        // Case B: Pre-mutation `rich_conflicts` CAS on multi-sheet `batch_notes.rich` must block
        // cell mutation when a peer modified rich runs on sheet 1 while leaving cell text unchanged.
        let mut wb2 = Workbook::new_blank();
        wb2.sheets.push(Sheet::new("Sheet2"));
        wb2.sheets[0].identity = 401;
        wb2.sheets[1].identity = 402;
        let mut deltas2 = Vec::with_capacity(per_sheet * 2);
        for si in 0..2usize {
            for r in 0..per_sheet as u32 {
                let before = if r == 0 {
                    Cell { value: Value::Text(format!("old-{si}").into()), formula: None }
                } else {
                    Cell::default()
                };
                let after = if r == 0 {
                    Cell { value: Value::Text(format!("new-{si}").into()), formula: None }
                } else {
                    Cell { value: Value::Number(f64::from(r)), formula: None }
                };
                wb2.sheets[si].set(r, 0, after.clone());
                deltas2.push(CellDelta {
                    sheet: si,
                    row: r,
                    col: 0,
                    before,
                    after,
                    before_style: 0,
                    after_style: 0,
                    dynamic: None,
                });
            }
        }
        let expected_rich = vec![crate::richtext::RichRun::plain("new-1")];
        let peer_rich = vec![crate::richtext::RichRun::plain("peer-edited")];
        wb2.sheets[1].rich.insert((0, 0), expected_rich.clone());

        let mut stack2 = UndoStack::new();
        stack2.push_tx(crate::tx::TxCommit::from_delta(
            "multi-rich-cas",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas2),
                sheet_ids: vec![(0, 401), (1, 402)],
                overwritten_spills: Vec::new(),
                inherited_before: Vec::new(),
                rich: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        ));
        stack2.attach_notes_to_last(NoteUndoEdit {
            rich: vec![(1, (0, 0), None, Some(expected_rich))],
            ..Default::default()
        });

        // Concurrent peer modifies only rich runs at sheet 1 (0, 0); text stays "new-1".
        wb2.sheets[1].rich.insert((0, 0), peer_rich.clone());

        let u2 = stack2
            .undo_workbook(&mut wb2, |_, _, _, _| true)
            .expect("partial undo ok");
        assert_eq!(u2.skipped, 1, "exactly the rich-conflicted cell must be skipped");
        assert_eq!(
            wb2.sheets[1].get(0, 0).expect("cell untouched").value,
            Value::Text("new-1".into()),
            "pre-mutation rich_conflicts CAS must prevent mutating sheet 1 (0, 0) cell value"
        );
        assert_eq!(
            wb2.sheets[1].rich.get(&(0, 0)),
            Some(&peer_rich),
            "peer rich runs at sheet 1 (0, 0) must remain intact"
        );
        assert_eq!(
            wb2.sheets[0].get(0, 0).expect("sheet 0 undone").value,
            Value::Text("old-0".into()),
            "non-conflicting sheet 0 cell must still undo cleanly"
        );
    }

    #[test]
    fn precompressed_spill_and_multi_sheet_cow_batch_roundtrip_and_trim_offload() {
        use crate::model::Value;

        // 1) Single-sheet > COW_BATCH_THRESHOLD with dynamic spill tails precompresses off-thread
        //    and commits directly into Entry::CowBatch preserving spill_styles.
        {
            let mut wb = Workbook::new_blank();
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(1.0), formula: Some("=SEQUENCE(3)".into()) });
            sh.set(1, 0, Cell { value: Value::Number(2.0), formula: None });
            sh.spilled.insert(CellRef::new(1, 0));
            sh.set_style(1, 0, 3);
            let total = COW_BATCH_THRESHOLD + 4;
            for r in 0..total as u32 {
                sh.set(r, 1, Cell { value: Value::Number(2.0), formula: None });
            }
            let before = wb.clone();
            let mut deltas = Vec::with_capacity(total + 1);
            deltas.push(CellDelta {
                dynamic: None,
                sheet: 0,
                row: 1,
                col: 0,
                before: Cell::default(),
                after: Cell { value: Value::Number(77.0), formula: None },
                before_style: 3,
                after_style: 3,
            });
            for r in 0..total as u32 {
                deltas.push(CellDelta {
                    dynamic: None,
                    sheet: 0,
                    row: r,
                    col: 1,
                    before: Cell { value: Value::Number(2.0), formula: None },
                    after: Cell { value: Value::Number(77.0), formula: None },
                    before_style: 0,
                    after_style: 0,
                });
            }
            deltas.sort_unstable_by_key(|d| (d.sheet, d.row, d.col));

            // Apply mutations to live sheet.
            wb.sheet_mut(0).spilled.remove(&CellRef::new(1, 0));
            wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(77.0), formula: None });
            for r in 0..total as u32 {
                wb.sheet_mut(0).set(r, 1, Cell { value: Value::Number(77.0), formula: None });
            }

            let mut prepared = Action {
                label: "全部替换".into(),
                deltas,
                focus: (0, 0, 1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            }
            .prepare();
            prepared.precompress_replacement_with_before(&before);
            assert!(prepared.has_precompressed());

            let mut undo = UndoStack::new();
            undo.push_prepared_replacement_with_notes(prepared, &before, None);
            assert!(matches!(undo.done.last(), Some(Entry::CowBatch(_, _))));

            let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo");
            assert_eq!(undone.skipped, 0);
            assert!(wb.sheet(0).authored_input(1, 0).is_none());
            assert_eq!(wb.sheet(0).value((total - 1) as u32, 1), Value::Number(2.0));

            let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo");
            assert_eq!(redone.skipped, 0);
            assert_eq!(wb.sheet(0).value(1, 0), Value::Number(77.0));
            assert_eq!(wb.sheet(0).value((total - 1) as u32, 1), Value::Number(77.0));
        }

        // 2) Multi-sheet > COW_BATCH_THRESHOLD precompresses into unified multi-sheet Entry::CowBatch
        //    (`extra_sheets`), exposes `top_cow_batch_recalc_keys`, handles partial conflict skip,
        //    and evicts cleanly via `enforce_budget` / `offload_drop_entries`.
        {
            let mut wb = Workbook::new_blank();
            wb.sheets.push(Sheet::new("Sheet2"));
            let s0_n = 10_000u32;
            let s1_n = 8_000u32;
            for r in 0..s0_n {
                wb.sheets[0].set(r, 0, Cell { value: Value::Text("old".into()), formula: None });
            }
            for r in 0..s1_n {
                wb.sheets[1].set(r, 0, Cell { value: Value::Text("old".into()), formula: None });
            }
            let before = wb.clone();
            let mut deltas = Vec::with_capacity((s0_n + s1_n) as usize);
            for r in 0..s0_n {
                deltas.push(CellDelta {
                    dynamic: None,
                    sheet: 0,
                    row: r,
                    col: 0,
                    before: Cell { value: Value::Text("old".into()), formula: None },
                    after: Cell { value: Value::Text("new".into()), formula: None },
                    before_style: 0,
                    after_style: 0,
                });
                wb.sheets[0].set(r, 0, Cell { value: Value::Text("new".into()), formula: None });
            }
            for r in 0..s1_n {
                deltas.push(CellDelta {
                    dynamic: None,
                    sheet: 1,
                    row: r,
                    col: 0,
                    before: Cell { value: Value::Text("old".into()), formula: None },
                    after: Cell { value: Value::Text("new".into()), formula: None },
                    before_style: 0,
                    after_style: 0,
                });
                wb.sheets[1].set(r, 0, Cell { value: Value::Text("new".into()), formula: None });
            }

            let mut prepared = Action {
                label: "全部替换".into(),
                deltas,
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            }
            .prepare();
            prepared.precompress_replacement_with_before(&before);
            assert!(prepared.has_precompressed());

            let mut undo = UndoStack::new();
            undo.limit = 1; // force enforce_budget eviction when a second action is pushed
            undo.push_prepared_replacement_with_notes(prepared, &before, None);
            match undo.done.last() {
                Some(Entry::CowBatch(_, cow)) => {
                    assert_eq!(cow.sheet, 0);
                    assert_eq!(cow.extra_sheets.len(), 1);
                    assert_eq!(cow.extra_sheets[0].sheet, 1);
                }
                _ => panic!("expected unified multi-sheet Entry::CowBatch"),
            }
            let recalc_keys = undo
                .top_cow_batch_recalc_keys((s0_n + s1_n) as usize)
                .expect("multi-sheet CowBatch must expose top_cow_batch_recalc_keys");
            assert_eq!(recalc_keys.len(), (s0_n + s1_n) as usize);

            // Externally edit one cell on Sheet2 -> partial conflict must skip only that cell.
            wb.sheets[1].set(5, 0, Cell { value: Value::Text("peer".into()), formula: None });
            let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo");
            assert_eq!(undone.skipped, 1);
            assert_eq!(wb.sheets[0].value(0, 0), Value::Text("old".into()));
            assert_eq!(wb.sheets[0].value(s0_n - 1, 0), Value::Text("old".into()));
            assert_eq!(wb.sheets[1].value(5, 0), Value::Text("peer".into()));
            assert_eq!(wb.sheets[1].value(s1_n - 1, 0), Value::Text("old".into()));

            // Redo restores all non-conflicting cells across both sheets.
            let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo");
            assert_eq!(redone.skipped, 0);
            assert_eq!(wb.sheets[0].value(s0_n - 1, 0), Value::Text("new".into()));
            assert_eq!(wb.sheets[1].value(5, 0), Value::Text("peer".into()));
            assert_eq!(wb.sheets[1].value(s1_n - 1, 0), Value::Text("new".into()));

            // Pushing a tiny action with limit=1 evicts the large CowBatch cleanly via enforce_budget/offload.
            undo.push(Action {
                label: "小改动".into(),
                deltas: vec![CellDelta {
                    dynamic: None,
                    sheet: 0,
                    row: 0,
                    col: 1,
                    before: Cell::default(),
                    after: Cell { value: Value::Number(1.0), formula: None },
                    before_style: 0,
                    after_style: 0,
                }],
                focus: (0, 0, 1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            });
            assert_eq!(undo.depth(), (1, 0));
        }
    }

    #[test]
    fn data_table_undo_redo_enforces_budget_and_roundtrips() {
        use crate::model::Value;

        let mut wb = Workbook::new_blank();
        let before_arrays = wb.sheets[0].arrays.clone();
        let commit = crate::tx::WorkbookTx::execute(
            &mut wb,
            crate::tx::TxIntent::DataTable {
                sheet: 0,
                out_rect: (1, 1, 1, 1),
                cells: vec![(
                    (1, 1),
                    Cell {
                        value: Value::Number(42.0),
                        formula: Some("=TABLE(A1,)".into()),
                    },
                )],
            },
            (0, 1, 1),
        )
        .expect("execute DataTable tx");
        let after_arrays = wb.sheets[0].arrays.clone();
        assert_ne!(before_arrays, after_arrays);

        let mut undo = UndoStack::new();
        undo.limit = 1;
        undo.push_tx(commit);
        // Manually inflate undone stack to verify commit_undo_entry enforces limit & budget.
        undo.undone.push(Entry::cells(
            next_entry(HISTORY_PAYLOAD_BUDGET),
            Action {
                label: "stale".into(),
                deltas: Vec::new(),
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            },
            None,
            None,
            None,
        ));
        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo data table");
        assert_eq!(undone.skipped, 0);
        assert_eq!(wb.sheets[0].arrays, before_arrays);
        assert_eq!(wb.sheets[0].value(1, 1), Value::Empty);
        assert_eq!(undo.depth(), (0, 1), "commit_undo_entry must enforce limit/budget on undone");
        assert!(
            undo.total_payload_bytes() < HISTORY_PAYLOAD_BUDGET,
            "oversized stale undone entry must be evicted by commit_undo_entry"
        );

        // Inflate done stack to verify commit_redo_entry enforces limit & budget too.
        undo.done.push(Entry::cells(
            next_entry(HISTORY_PAYLOAD_BUDGET),
            Action {
                label: "stale-done".into(),
                deltas: Vec::new(),
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            },
            None,
            None,
            None,
        ));
        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo data table");
        assert_eq!(redone.skipped, 0);
        assert_eq!(wb.sheets[0].arrays, after_arrays);
        assert_eq!(wb.sheets[0].value(1, 1), Value::Number(42.0));
        assert_eq!(undo.depth(), (1, 0), "commit_redo_entry must enforce limit/budget on done");
        assert!(
            undo.total_payload_bytes() < HISTORY_PAYLOAD_BUDGET,
            "oversized stale done entry must be evicted by commit_redo_entry"
        );
    }

    #[test]
    fn cow_batch_ingest_general_deltas_preserves_duplicate_coord_content_style_dynamic_and_spill() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].identity = 777;

        let c_num = |n: f64| Cell { value: Value::Number(n), formula: None };
        let c_dyn = |f: &str| Cell { value: Value::Empty, formula: Some(f.into()) };

        // Row 0: style-only (1 -> 2), then content-only (10 -> 20).
        // Row 1: content-only (30 -> 40), then style-only (3 -> 4).
        // Row 2: style-only (dynamic: None, 5 -> 6), then dynamic formula overwritten (Some((true, false)), "=SEQUENCE(2)" -> 99).
        // Row 3: dynamic formula set (Some((false, true)), 11 -> "=SEQUENCE(3)"), then style-only (dynamic: None, 7 -> 8).
        // Row 4: style-only on overwritten spill tail (9 -> 10), then overwrite spill tail (200 -> 55).
        // Row 5: overwrite spill tail (300 -> 66, style 11 -> 11), then style-only (11 -> 12).
        // Row 6: no-op delta, then content (70 -> 80) + style (13 -> 14), then second content (80 -> 90).
        // Plus padding rows (10..10 + COW_BATCH_THRESHOLD) to trigger Entry::CowBatch via push_tx.
        let mut deltas = Vec::with_capacity(COW_BATCH_THRESHOLD + 16);

        // Row 0 (final state on sheet: Num(20), style 2)
        wb.sheets[0].set(0, 0, c_num(20.0));
        wb.sheets[0].set_style(0, 0, 2);
        deltas.push(CellDelta {
            sheet: 0, row: 0, col: 0,
            before: c_num(10.0), after: c_num(10.0),
            before_style: 1, after_style: 2, dynamic: None,
        });
        deltas.push(CellDelta {
            sheet: 0, row: 0, col: 0,
            before: c_num(10.0), after: c_num(20.0),
            before_style: 2, after_style: 2, dynamic: None,
        });

        // Row 1 (final state on sheet: Num(40), style 4)
        wb.sheets[0].set(1, 0, c_num(40.0));
        wb.sheets[0].set_style(1, 0, 4);
        deltas.push(CellDelta {
            sheet: 0, row: 1, col: 0,
            before: c_num(30.0), after: c_num(40.0),
            before_style: 3, after_style: 3, dynamic: None,
        });
        deltas.push(CellDelta {
            sheet: 0, row: 1, col: 0,
            before: c_num(40.0), after: c_num(40.0),
            before_style: 3, after_style: 4, dynamic: None,
        });

        // Row 2 (final state on sheet: Num(99), style 6, dynamic = false)
        wb.sheets[0].set(2, 0, c_num(99.0));
        wb.sheets[0].set_style(2, 0, 6);
        wb.sheets[0].set_dynamic_formula_declaration(2, 0, false);
        deltas.push(CellDelta {
            sheet: 0, row: 2, col: 0,
            before: c_dyn("=SEQUENCE(2)"), after: c_dyn("=SEQUENCE(2)"),
            before_style: 5, after_style: 6, dynamic: None,
        });
        deltas.push(CellDelta {
            sheet: 0, row: 2, col: 0,
            before: c_dyn("=SEQUENCE(2)"), after: c_num(99.0),
            before_style: 6, after_style: 6, dynamic: Some((true, false)),
        });

        // Row 3 (final state on sheet: "=SEQUENCE(3)", style 8, dynamic = true)
        wb.sheets[0].set(3, 0, c_dyn("=SEQUENCE(3)"));
        wb.sheets[0].set_style(3, 0, 8);
        wb.sheets[0].set_dynamic_formula_declaration(3, 0, true);
        deltas.push(CellDelta {
            sheet: 0, row: 3, col: 0,
            before: c_num(11.0), after: c_dyn("=SEQUENCE(3)"),
            before_style: 7, after_style: 7, dynamic: Some((false, true)),
        });
        deltas.push(CellDelta {
            sheet: 0, row: 3, col: 0,
            before: c_dyn("=SEQUENCE(3)"), after: c_dyn("=SEQUENCE(3)"),
            before_style: 7, after_style: 8, dynamic: None,
        });

        // Row 4 (final state on sheet: Num(55), style 10, not spilled)
        wb.sheets[0].set(4, 0, c_num(55.0));
        wb.sheets[0].set_style(4, 0, 10);
        deltas.push(CellDelta {
            sheet: 0, row: 4, col: 0,
            before: c_num(200.0), after: c_num(200.0),
            before_style: 9, after_style: 10, dynamic: None,
        });
        deltas.push(CellDelta {
            sheet: 0, row: 4, col: 0,
            before: c_num(200.0), after: c_num(55.0),
            before_style: 10, after_style: 10, dynamic: None,
        });

        // Row 5 (final state on sheet: Num(66), style 12, not spilled)
        wb.sheets[0].set(5, 0, c_num(66.0));
        wb.sheets[0].set_style(5, 0, 12);
        deltas.push(CellDelta {
            sheet: 0, row: 5, col: 0,
            before: c_num(300.0), after: c_num(66.0),
            before_style: 11, after_style: 11, dynamic: None,
        });
        deltas.push(CellDelta {
            sheet: 0, row: 5, col: 0,
            before: c_num(66.0), after: c_num(66.0),
            before_style: 11, after_style: 12, dynamic: None,
        });

        // Row 6 (final state on sheet: Num(90), style 14)
        wb.sheets[0].set(6, 0, c_num(90.0));
        wb.sheets[0].set_style(6, 0, 14);
        deltas.push(CellDelta {
            sheet: 0, row: 6, col: 0,
            before: c_num(70.0), after: c_num(70.0),
            before_style: 13, after_style: 13, dynamic: None,
        });
        deltas.push(CellDelta {
            sheet: 0, row: 6, col: 0,
            before: c_num(70.0), after: c_num(80.0),
            before_style: 13, after_style: 14, dynamic: None,
        });
        deltas.push(CellDelta {
            sheet: 0, row: 6, col: 0,
            before: c_num(80.0), after: c_num(90.0),
            before_style: 14, after_style: 14, dynamic: None,
        });

        // Padding to exceed COW_BATCH_THRESHOLD (and duplicate coords ensure ingest_general_deltas runs).
        for i in 0..COW_BATCH_THRESHOLD as u32 {
            let r = 10 + i;
            wb.sheets[0].set(r, 0, c_num(f64::from(r)));
            deltas.push(CellDelta {
                sheet: 0, row: r, col: 0,
                before: Cell::default(), after: c_num(f64::from(r)),
                before_style: 0, after_style: 0, dynamic: None,
            });
        }

        let mut stack = UndoStack::new();
        stack.push_tx(crate::tx::TxCommit::from_delta(
            "dup-coord-cow",
            (0, 0, 0),
            crate::tx::TxDelta::CellBatch {
                deltas: std::sync::Arc::new(deltas),
                sheet_ids: vec![(0, 777)],
                overwritten_spills: vec![(0, 4, 0), (0, 5, 0)],
                inherited_before: Vec::new(),
                rich: Vec::new(),
                vm: Vec::new(),
                arrays: Vec::new(),
            },
            crate::tx::TxEffects::default(),
            0,
        ));
        assert!(
            matches!(stack.done.last(), Some(Entry::CowBatch(_, _))),
            "batch above COW_BATCH_THRESHOLD must compress via CowBatchAction::ingest_general_deltas"
        );

        // Undo must restore ALL original values, styles, dynamic flags, and spill markers without skipping.
        let undone = stack.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo ok");
        assert_eq!(undone.skipped, 0, "undo must not skip any duplicate-coord cell");

        assert_eq!(wb.sheets[0].get(0, 0).expect("row 0 restored").value, Value::Number(10.0));
        assert_eq!(wb.sheets[0].style_of(0, 0), 1);

        assert_eq!(wb.sheets[0].get(1, 0).expect("row 1 restored").value, Value::Number(30.0));
        assert_eq!(wb.sheets[0].style_of(1, 0), 3);

        assert_eq!(wb.sheets[0].formula_of(2, 0), Some("=SEQUENCE(2)"));
        assert_eq!(wb.sheets[0].style_of(2, 0), 5);
        assert!(wb.sheets[0].is_declared_dynamic_formula(2, 0), "row 2 dynamic must restore to true");

        assert_eq!(wb.sheets[0].get(3, 0).expect("row 3 restored").value, Value::Number(11.0));
        assert_eq!(wb.sheets[0].formula_of(3, 0), None);
        assert_eq!(wb.sheets[0].style_of(3, 0), 7);
        assert!(!wb.sheets[0].is_declared_dynamic_formula(3, 0), "row 3 dynamic must restore to false");

        assert_eq!(wb.sheets[0].get(4, 0).expect("row 4 restored").value, Value::Number(200.0));
        assert_eq!(wb.sheets[0].style_of(4, 0), 9);
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(4, 0)), "row 4 must restore spill marker");

        assert_eq!(wb.sheets[0].get(5, 0).expect("row 5 restored").value, Value::Number(300.0));
        assert_eq!(wb.sheets[0].style_of(5, 0), 11);
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(5, 0)), "row 5 must restore spill marker");

        assert_eq!(wb.sheets[0].get(6, 0).expect("row 6 restored").value, Value::Number(70.0));
        assert_eq!(wb.sheets[0].style_of(6, 0), 13);

        // Redo must restore ALL final values, styles, dynamic flags, and clear overwritten spills.
        let redone = stack.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo ok");
        assert_eq!(redone.skipped, 0, "redo must not skip any duplicate-coord cell");

        assert_eq!(wb.sheets[0].get(0, 0).expect("row 0 redone").value, Value::Number(20.0));
        assert_eq!(wb.sheets[0].style_of(0, 0), 2);

        assert_eq!(wb.sheets[0].get(1, 0).expect("row 1 redone").value, Value::Number(40.0));
        assert_eq!(wb.sheets[0].style_of(1, 0), 4);

        assert_eq!(wb.sheets[0].get(2, 0).expect("row 2 redone").value, Value::Number(99.0));
        assert_eq!(wb.sheets[0].style_of(2, 0), 6);
        assert!(!wb.sheets[0].is_declared_dynamic_formula(2, 0));

        assert_eq!(wb.sheets[0].formula_of(3, 0), Some("=SEQUENCE(3)"));
        assert_eq!(wb.sheets[0].style_of(3, 0), 8);
        assert!(wb.sheets[0].is_declared_dynamic_formula(3, 0), "row 3 dynamic must redo to true");

        assert_eq!(wb.sheets[0].get(4, 0).expect("row 4 redone").value, Value::Number(55.0));
        assert_eq!(wb.sheets[0].style_of(4, 0), 10);
        assert!(!wb.sheets[0].spilled.contains(&CellRef::new(4, 0)));

        assert_eq!(wb.sheets[0].get(5, 0).expect("row 5 redone").value, Value::Number(66.0));
        assert_eq!(wb.sheets[0].style_of(5, 0), 12);
        assert!(!wb.sheets[0].spilled.contains(&CellRef::new(5, 0)));

        assert_eq!(wb.sheets[0].get(6, 0).expect("row 6 redone").value, Value::Number(90.0));
        assert_eq!(wb.sheets[0].style_of(6, 0), 14);
    }

    #[test]
    fn data_table_undo_redo_preserves_peer_arrays_on_collab_conflict_and_sheet_mismatch() {
        use crate::model::Value;

        // 1) Total collab conflict + peer CSE array added: undo must NOT clobber peer's sheet.arrays
        //    or report touched cells or retain an empty entry.
        {
            let mut wb = Workbook::new_blank();
            let commit = crate::tx::WorkbookTx::execute(
                &mut wb,
                crate::tx::TxIntent::DataTable {
                    sheet: 0,
                    out_rect: (1, 1, 2, 2),
                    cells: vec![
                        ((1, 1), Cell { value: Value::Number(10.0), formula: Some("=TABLE(A1,)".into()) }),
                        ((2, 2), Cell { value: Value::Number(20.0), formula: Some("=TABLE(A1,)".into()) }),
                    ],
                },
                (0, 1, 1),
            )
            .expect("execute DataTable tx");
            let mut undo = UndoStack::new();
            undo.push_tx(commit);

            // Peer B overwrites both cells AND adds a separate CSE array F2:G4.
            wb.sheets[0].set(1, 1, Cell { value: Value::Number(999.0), formula: None });
            wb.sheets[0].set(2, 2, Cell { value: Value::Number(888.0), formula: None });
            let peer_array = (CellRef::new(1, 5), (1, 5, 3, 6));
            wb.sheets[0].arrays.push(peer_array);
            let arrays_before_undo = wb.sheets[0].arrays.clone();

            let undone = undo
                .undo_workbook(&mut wb, |_, _, _, _| true)
                .expect("conflict must return Applied with skipped count, not None");
            assert!(undone.skipped >= 2, "skipped={}", undone.skipped);
            assert!(undone.touched.is_empty(), "zero cells should be mutated on array conflict");
            assert_eq!(wb.sheets[0].arrays, arrays_before_undo, "peer CSE array must survive intact");
            assert_eq!(wb.sheets[0].value(1, 1), Value::Number(999.0));
            assert!(undo.take_atomic_refused(), "atomic refusal flag must be set");
            assert_eq!(undo.depth(), (1, 0), "conflicted atomic entry must stay intact on done stack");
        }

        // 2) Total cell conflict with matching sheet.arrays: arrays must still NOT be reverted.
        {
            let mut wb = Workbook::new_blank();
            let commit = crate::tx::WorkbookTx::execute(
                &mut wb,
                crate::tx::TxIntent::DataTable {
                    sheet: 0,
                    out_rect: (1, 1, 1, 1),
                    cells: vec![((1, 1), Cell { value: Value::Number(10.0), formula: Some("=TABLE(A1,)".into()) })],
                },
                (0, 1, 1),
            )
            .expect("execute DataTable tx");
            let mut undo = UndoStack::new();
            undo.push_tx(commit);

            wb.sheets[0].set(1, 1, Cell { value: Value::Text("peer".into()), formula: None });
            let arrays_before_undo = wb.sheets[0].arrays.clone();

            let undone = undo
                .undo_workbook(&mut wb, |_, _, _, _| true)
                .expect("cell conflict must return Applied");
            assert_eq!(undone.skipped, 1);
            assert!(undone.touched.is_empty());
            assert_eq!(wb.sheets[0].arrays, arrays_before_undo);
            assert!(undo.take_atomic_refused());
            assert_eq!(undo.depth(), (1, 0));
        }

        // 3) Sheet identity mismatch: returns Some(Applied { skipped }) and preserves entry on stack.
        {
            let mut wb = Workbook::new_blank();
            let commit = crate::tx::WorkbookTx::execute(
                &mut wb,
                crate::tx::TxIntent::DataTable {
                    sheet: 0,
                    out_rect: (1, 1, 1, 1),
                    cells: vec![((1, 1), Cell { value: Value::Number(10.0), formula: Some("=TABLE(A1,)".into()) })],
                },
                (0, 1, 1),
            )
            .expect("execute DataTable tx");
            let mut undo = UndoStack::new();
            undo.push_tx(commit);

            wb.sheets[0].identity = wb.sheets[0].identity.wrapping_add(1);
            let undone = undo
                .undo_workbook(&mut wb, |_, _, _, _| true)
                .expect("sheet mismatch must report Applied { skipped } rather than silently dropping with None");
            assert_eq!(undone.skipped, 1);
            assert!(undone.touched.is_empty());
            assert!(undo.take_atomic_refused());
            assert_eq!(undo.depth(), (1, 0));
        }

        // 4) Partial cell conflict when sheet.arrays changed: peer edits ONLY (2,2); undo MUST
        //    refuse atomically so (1,1) is untouched, no zombie sheet.arrays entry is left, and
        //    the entry stays intact on done stack (no poisoned redo entry).
        {
            let mut wb = Workbook::new_blank();
            let commit = crate::tx::WorkbookTx::execute(
                &mut wb,
                crate::tx::TxIntent::DataTable {
                    sheet: 0,
                    out_rect: (1, 1, 2, 2),
                    cells: vec![
                        ((1, 1), Cell { value: Value::Number(10.0), formula: Some("=TABLE(A1,)".into()) }),
                        ((2, 2), Cell { value: Value::Number(20.0), formula: Some("=TABLE(A1,)".into()) }),
                    ],
                },
                (0, 1, 1),
            )
            .expect("execute DataTable tx");
            let mut undo = UndoStack::new();
            undo.push_tx(commit);

            wb.sheets[0].set(2, 2, Cell { value: Value::Number(777.0), formula: None });
            let arrays_before_undo = wb.sheets[0].arrays.clone();

            let undone = undo
                .undo_workbook(&mut wb, |_, _, _, _| true)
                .expect("partial conflict must return Applied");
            assert_eq!(undone.skipped, 1);
            assert!(undone.touched.is_empty(), "zero cells must mutate on partial conflict when arrays changed");
            assert_eq!(wb.sheets[0].value(1, 1), Value::Number(10.0), "anchor cell must stay intact");
            assert_eq!(wb.sheets[0].value(2, 2), Value::Number(777.0), "peer cell must stay intact");
            assert_eq!(wb.sheets[0].arrays, arrays_before_undo, "sheet.arrays must stay intact");
            assert!(undo.take_atomic_refused());
            assert_eq!(undo.depth(), (1, 0), "entry must remain on done stack, not discarded or moved to undone");
        }

        // 5) Canonical-equal sheet.arrays (only reordered by retain+push): partial cell conflict
        //    reverts unconflicted (1,1) cleanly and preserves valid Redo.
        {
            let mut wb = Workbook::new_blank();
            wb.sheets[0].arrays.push((CellRef::new(1, 1), (1, 1, 2, 2)));
            wb.sheets[0].arrays.push((CellRef::new(5, 5), (5, 5, 6, 6)));
            wb.sheets[0].set(1, 1, Cell { value: Value::Number(1.0), formula: Some("=TABLE(,B1)".into()) });
            wb.sheets[0].set(2, 2, Cell { value: Value::Number(2.0), formula: Some("=TABLE(,B1)".into()) });
            let commit = crate::tx::WorkbookTx::execute(
                &mut wb,
                crate::tx::TxIntent::DataTable {
                    sheet: 0,
                    out_rect: (1, 1, 2, 2),
                    cells: vec![
                        ((1, 1), Cell { value: Value::Number(10.0), formula: Some("=TABLE(A1,)".into()) }),
                        ((2, 2), Cell { value: Value::Number(20.0), formula: Some("=TABLE(A1,)".into()) }),
                    ],
                },
                (0, 1, 1),
            )
            .expect("execute DataTable tx over existing out_rect");
            let mut undo = UndoStack::new();
            undo.push_tx(commit);

            // Peer edits only (2,2); canonical arrays did not change despite Vec reorder.
            wb.sheets[0].set(2, 2, Cell { value: Value::Number(999.0), formula: None });
            let undone = undo
                .undo_workbook(&mut wb, |_, _, _, _| true)
                .expect("partial undo succeeds when canonical arrays unchanged");
            assert_eq!(undone.skipped, 1);
            assert_eq!(undone.touched, vec![(0, 1, 1)]);
            assert_eq!(wb.sheets[0].value(1, 1), Value::Number(1.0));
            assert_eq!(wb.sheets[0].value(2, 2), Value::Number(999.0));
            assert_eq!(undo.depth(), (0, 1));

            let redone = undo
                .redo_workbook(&mut wb, |_, _, _, _| true)
                .expect("redo of surviving (1,1) delta succeeds");
            assert_eq!(redone.skipped, 0);
            assert_eq!(redone.touched, vec![(0, 1, 1)]);
            assert_eq!(wb.sheets[0].value(1, 1), Value::Number(10.0));
            assert_eq!(wb.sheets[0].value(2, 2), Value::Number(999.0));
            assert_eq!(undo.depth(), (1, 0));
        }
    }

    #[test]
    fn multisheet_cow_batch_surviving_live_sheet_notes_replay_after_promotion_and_sheet_delete() {
        use crate::model::Value;

        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Sheet2"));
        let s0_n = 10_000u32;
        let s1_n = 8_000u32;
        let before = wb.clone();
        let mut deltas = Vec::with_capacity((s0_n + s1_n) as usize);
        for r in 0..s0_n {
            deltas.push(CellDelta {
                dynamic: None,
                sheet: 0,
                row: r,
                col: 0,
                before: Cell::default(),
                after: Cell { value: Value::Number(1.0), formula: None },
                before_style: 0,
                after_style: 0,
            });
            wb.sheets[0].set(r, 0, Cell { value: Value::Number(1.0), formula: None });
        }
        for r in 0..s1_n {
            deltas.push(CellDelta {
                dynamic: None,
                sheet: 1,
                row: r,
                col: 0,
                before: Cell::default(),
                after: Cell { value: Value::Number(2.0), formula: None },
                before_style: 0,
                after_style: 0,
            });
            wb.sheets[1].set(r, 0, Cell { value: Value::Number(2.0), formula: None });
        }
        let note_after = crate::notes::Note {
            r: 0,
            c: 5,
            text: "sheet0-note".into(),
            author: "tester".into(),
        };
        wb.sheets[0].notes.insert(CellRef::new(0, 5), note_after.clone());
        let notes = NoteUndoEdit {
            notes: vec![(0, (0, 5), None, Some(note_after.clone()))],
            ..Default::default()
        };

        let mut prepared = Action {
            label: "多表替换".into(),
            deltas,
            focus: (0, 0, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        }
        .prepare();
        prepared.precompress_replacement_with_before(&before);
        let mut undo = UndoStack::new();
        undo.push_prepared_replacement_with_notes(prepared, &before, Some(notes));

        // Conflict ALL cells on Sheet 0 so Undo drops Sheet 0's cell part and promotes Sheet 1
        // into `*self` (`extra_sheets` becomes empty) while Sheet 0's note replays and remains in `self.notes`.
        for r in 0..s0_n {
            wb.sheets[0].set(r, 0, Cell { value: Value::Number(99.0), formula: None });
        }
        let undone = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo");
        assert_eq!(undone.skipped, s0_n as usize);
        assert!(wb.sheets[0].notes.get(&CellRef::new(0, 5)).is_none(), "Sheet 0 note must undo");
        assert_eq!(wb.sheets[1].value(0, 0), Value::Empty, "Sheet 1 cells must undo");

        // Now delete Sheet 1; Redo must STILL replay Sheet 0's surviving note instead of returning early.
        wb.sheets.pop();
        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo");
        assert_eq!(redone.skipped, s1_n as usize);
        assert_eq!(
            wb.sheets[0].notes.get(&CellRef::new(0, 5)),
            Some(&note_after),
            "surviving Sheet 0 note must replay even after promoted Sheet 1 is deleted"
        );
    }

    #[test]
    fn row_height_sidecar_single_step_undo_redo_and_meta_sync() {
        let mut wb = Workbook::new_blank();
        let sheet_id = wb.sheets[0].identity;
        let def_h = wb.sheets[0].rows.default_size();
        // Row 3 starts as an auto-grown row at 44px; row 2 starts at default height.
        let _ = wb.apply_row_height_changes(0, &[(3, 44.0, true)]);
        assert!(wb.sheets[0].auto_row_heights.contains(&3));

        // Record a single cell edit action and attach row height grow (row 2) + shrink (row 3).
        let after_cell = Cell { value: Value::Text("line1\nline2".into()), formula: None };
        wb.sheets[0].set(2, 0, after_cell.clone());
        let deltas = vec![CellDelta {
            dynamic: None,
            sheet: 0,
            row: 2,
            col: 0,
            before: Cell::default(),
            after: after_cell,
            before_style: 0,
            after_style: 0,
        }];
        let mut undo = UndoStack::new();
        undo.push(Action {
            label: "自动换行编辑".into(),
            deltas,
            focus: (0, 2, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
        let entry_id = undo.top_undo_id().expect("entry id");
        let changes = wb.apply_row_height_changes(0, &[(2, 42.0, true), (3, def_h, true)]);
        assert_eq!(changes.len(), 2);
        assert!(undo.attach_row_heights(entry_id, 0, sheet_id, changes));
        assert_eq!(undo.depth(), (1, 0), "sidecar must keep history at 1 single undo step");
        assert!((wb.sheets[0].rows.size(2) - 42.0).abs() < 0.01);
        assert!(wb.sheets[0].auto_row_heights.contains(&2));
        assert!((wb.sheets[0].rows.size(3) - def_h).abs() < 0.01);
        assert!(!wb.sheets[0].auto_row_heights.contains(&3));

        // Undo restores cell value AND both row heights + auto ownership AND emits RowHeightsAuto sync.
        wb.sheets[0].layout_dirty = false;
        let applied = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo");
        assert_eq!(applied.skipped, 0);
        assert_eq!(wb.sheets[0].value(2, 0), Value::Empty);
        assert!((wb.sheets[0].rows.size(2) - def_h).abs() < 0.01);
        assert!(!wb.sheets[0].auto_row_heights.contains(&2));
        assert!((wb.sheets[0].rows.size(3) - 44.0).abs() < 0.01);
        assert!(wb.sheets[0].auto_row_heights.contains(&3));
        assert!(wb.sheets[0].layout_dirty);
        let syncs = undo.take_meta_sync();
        assert!(
            syncs.iter().any(|(si, kind)| {
                *si == 0
                    && matches!(
                        kind,
                        crate::sync::SheetMetaKind::RowHeightsAuto(v)
                            if v.len() == 2
                                && v.iter().any(|&(r, h, a)| r == 2 && (h - def_h).abs() < 0.01 && !a)
                                && v.iter().any(|&(r, h, a)| r == 3 && (h - 44.0).abs() < 0.01 && a)
                    )
            }),
            "undo must emit RowHeightsAuto meta sync with auto ownership, got {syncs:?}"
        );

        // Redo re-applies cell value AND both row heights + auto ownership + RowHeightsAuto sync.
        wb.sheets[0].layout_dirty = false;
        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo");
        assert_eq!(redone.skipped, 0);
        assert_eq!(wb.sheets[0].value(2, 0), Value::Text("line1\nline2".into()));
        assert!((wb.sheets[0].rows.size(2) - 42.0).abs() < 0.01);
        assert!(wb.sheets[0].auto_row_heights.contains(&2));
        assert!((wb.sheets[0].rows.size(3) - def_h).abs() < 0.01);
        assert!(!wb.sheets[0].auto_row_heights.contains(&3));
        assert!(wb.sheets[0].layout_dirty);
        let syncs = undo.take_meta_sync();
        assert!(
            syncs.iter().any(|(si, kind)| {
                *si == 0
                    && matches!(
                        kind,
                        crate::sync::SheetMetaKind::RowHeightsAuto(v)
                            if v.len() == 2
                                && v.iter().any(|&(r, h, a)| r == 2 && (h - 42.0).abs() < 0.01 && a)
                                && v.iter().any(|&(r, h, a)| r == 3 && (h - def_h).abs() < 0.01 && !a)
                    )
            }),
            "redo must emit RowHeightsAuto meta sync with auto ownership, got {syncs:?}"
        );
    }

    #[test]
    fn replay_row_heights_respects_sheet_protection_format_rows() {
        let mut wb = Workbook::new_blank();
        let sheet_id = wb.sheets[0].identity;
        let def_h = wb.sheets[0].rows.default_size();
        // Make row 2 auto-grown to 42px via a cell edit sidecar.
        let after_cell = Cell { value: Value::Text("a\nb".into()), formula: None };
        wb.sheets[0].set(2, 0, after_cell.clone());
        let mut undo = UndoStack::new();
        undo.push(Action {
            label: "自动换行编辑".into(),
            deltas: vec![CellDelta {
                dynamic: None,
                sheet: 0,
                row: 2,
                col: 0,
                before: Cell::default(),
                after: after_cell,
                before_style: 0,
                after_style: 0,
            }],
            focus: (0, 2, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
        let entry_id = undo.top_undo_id().expect("entry id");
        let changes = wb.apply_row_height_changes(0, &[(2, 42.0, true)]);
        assert!(undo.attach_row_heights(entry_id, 0, sheet_id, changes));

        // Now protect the sheet disallowing FormatRows (allow editing unlocked cells only).
        let unlocked = wb.styles.intern(crate::style::CellStyle { locked: false, ..Default::default() });
        wb.sheets[0].set_style(2, 0, unlocked);
        wb.sheets[0].protection = Some(crate::protection::SheetProtection {
            algorithm: String::new(),
            hash: String::new(),
            salt: String::new(),
            spin: 0,
            legacy: None,
            sheet: true,
            objects: true,
            scenarios: true,
            perms: crate::protection::ProtPerms::select_only(),
        });
        wb.sheets[0].layout_dirty = false;

        // Undo can revert the unlocked cell, but MUST NOT bypass FormatRows protection for row 2's height.
        let applied = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo");
        assert_eq!(applied.skipped, 0);
        assert_eq!(wb.sheets[0].value(2, 0), Value::Empty);
        assert!((wb.sheets[0].rows.size(2) - 42.0).abs() < 0.01, "protected row height must remain unchanged on undo");
        assert!(wb.sheets[0].auto_row_heights.contains(&2), "auto_row_heights must remain unchanged when FormatRows is denied");
        assert!(!wb.sheets[0].layout_dirty, "layout_dirty must not be flipped when row height replay is blocked");
        let syncs = undo.take_meta_sync();
        assert!(
            !syncs.iter().any(|(_, k)| matches!(k, crate::sync::SheetMetaKind::RowHeights(_) | crate::sync::SheetMetaKind::RowHeightsAuto(_))),
            "blocked row-height replay must not emit row-height sync, got {syncs:?}"
        );

        // Once FormatRows is enabled, Redo applies row height normally again.
        wb.sheets[0].protection.as_mut().unwrap().perms.format_rows = true;
        let _ = wb.apply_row_height_changes(0, &[(2, def_h, false)]);
        wb.sheets[0].layout_dirty = false;
        let redone = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo");
        assert_eq!(redone.skipped, 0);
        assert!((wb.sheets[0].rows.size(2) - 42.0).abs() < 0.01);
        assert!(wb.sheets[0].auto_row_heights.contains(&2));
        assert!(wb.sheets[0].layout_dirty);
        let syncs = undo.take_meta_sync();
        assert!(syncs.iter().any(|(_, k)| matches!(k, crate::sync::SheetMetaKind::RowHeightsAuto(v) if v.len() == 1)));
    }

    #[test]
    fn meta_edit_auto_only_and_mixed_row_heights_emit_row_heights_auto_on_undo_redo() {
        let mut wb = Workbook::new_blank();
        // Row 2 starts auto-grown at 42px; row 3 starts manual at 30px.
        let _ = wb.apply_row_height_changes(0, &[(2, 42.0, true), (3, 30.0, false)]);
        assert!(wb.sheets[0].auto_row_heights.contains(&2));
        assert!(!wb.sheets[0].auto_row_heights.contains(&3));

        // 1. Auto-only MetaEdit: user manually sets row 2 to the same 42px height (auto: true -> false).
        let _ = wb.apply_row_height_changes(0, &[(2, 42.0, false)]);
        assert!(!wb.sheets[0].auto_row_heights.contains(&2));
        let mut undo = UndoStack::new();
        undo.push_meta(
            "调整行高",
            (0, 2, 0),
            MetaEdit {
                sheet: 0,
                row_height_auto: vec![(2, true, false)],
                ..Default::default()
            },
        );

        let rev_before_undo = wb.sheets[0].display_style_revision();
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.sheets[0].auto_row_heights.contains(&2));
        assert_ne!(
            wb.sheets[0].display_style_revision(),
            rev_before_undo,
            "auto-only MetaEdit undo must bump display_style_revision"
        );
        let syncs = undo.take_meta_sync();
        assert!(
            syncs.iter().any(|(si, k)| {
                *si == 0
                    && matches!(
                        k,
                        crate::sync::SheetMetaKind::RowHeightsAuto(v)
                            if v.len() == 1 && v[0].0 == 2 && (v[0].1 - 42.0).abs() < 0.01 && v[0].2
                    )
            }),
            "auto-only MetaEdit undo must emit RowHeightsAuto(true), got {syncs:?}"
        );

        let rev_before_redo = wb.sheets[0].display_style_revision();
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(!wb.sheets[0].auto_row_heights.contains(&2));
        assert_ne!(
            wb.sheets[0].display_style_revision(),
            rev_before_redo,
            "auto-only MetaEdit redo must bump display_style_revision"
        );
        let syncs = undo.take_meta_sync();
        assert!(
            syncs.iter().any(|(si, k)| {
                *si == 0
                    && matches!(
                        k,
                        crate::sync::SheetMetaKind::RowHeightsAuto(v)
                            if v.len() == 1 && v[0].0 == 2 && (v[0].1 - 42.0).abs() < 0.01 && !v[0].2
                    )
            }),
            "auto-only MetaEdit redo must emit RowHeightsAuto(false), got {syncs:?}"
        );

        // 2. Mixed MetaEdit: row 2 flips back auto (same height 42px) while row 3 grows 30px -> 50px manual.
        let _ = wb.apply_row_height_changes(0, &[(2, 42.0, true), (3, 50.0, false)]);
        undo.push_meta(
            "批量调整行高",
            (0, 2, 0),
            MetaEdit {
                sheet: 0,
                row_heights: vec![(3, Some(30.0), Some(50.0))],
                row_height_auto: vec![(2, false, true)],
                ..Default::default()
            },
        );
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        let syncs = undo.take_meta_sync();
        assert!(
            syncs.iter().any(|(si, k)| {
                *si == 0
                    && matches!(
                        k,
                        crate::sync::SheetMetaKind::RowHeightsAuto(v)
                            if v.len() == 2
                                && v[0].0 == 2 && (v[0].1 - 42.0).abs() < 0.01 && !v[0].2
                                && v[1].0 == 3 && (v[1].1 - 30.0).abs() < 0.01 && !v[1].2
                    )
            }),
            "mixed MetaEdit undo must emit union RowHeightsAuto for both rows, got {syncs:?}"
        );
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        let syncs = undo.take_meta_sync();
        assert!(
            syncs.iter().any(|(si, k)| {
                *si == 0
                    && matches!(
                        k,
                        crate::sync::SheetMetaKind::RowHeightsAuto(v)
                            if v.len() == 2
                                && v[0].0 == 2 && (v[0].1 - 42.0).abs() < 0.01 && v[0].2
                                && v[1].0 == 3 && (v[1].1 - 50.0).abs() < 0.01 && !v[1].2
                    )
            }),
            "mixed MetaEdit redo must emit union RowHeightsAuto for both rows, got {syncs:?}"
        );
    }

    #[test]
    fn m7_redo_overwritten_volatile_spill_tail_and_manual_calc_orphan_spill_roundtrip() {
        // (a) Redo of overwriting a spilled tail of a volatile anchor (=RANDARRAY(3)) must succeed.
        {
            let mut wb = Workbook::new_blank();
            wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=RANDARRAY(3)".into()),
                },
            );
            crate::formula::recalc_all_force(&mut wb);
            assert!(wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
            let original_a2 = wb.sheet(0).value(1, 0);

            let mut undo = UndoStack::new();
            let batch = crate::tx::CellBatchIntent::new(
                0,
                vec![crate::tx::CellWrite {
                    row: 1,
                    col: 0,
                    cell: Some(Cell {
                        value: Value::Number(99.0),
                        formula: None,
                    }),
                    style: None,
                }],
            );
            let commit =
                crate::tx::WorkbookTx::execute(&mut wb, crate::tx::TxIntent::CellBatch(batch), (0, 1, 0))
                    .unwrap();
            undo.push_tx(commit);
            assert_eq!(wb.sheet(0).value(1, 0), Value::Number(99.0));
            assert!(!wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));

            // Undo restores spill tail; recalculating RANDARRAY produces a different volatile value in A2.
            let u = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("undo A2=99");
            assert_eq!(u.skipped, 0);
            for _ in 0..8 {
                crate::formula::recalc_all_force(&mut wb);
                if wb.sheet(0).value(1, 0) != original_a2 {
                    break;
                }
            }
            assert!(wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
            assert_ne!(wb.sheet(0).value(1, 0), original_a2);

            // Redo MUST succeed despite A2 holding a new volatile spilled value!
            let r = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("redo A2=99");
            assert_eq!(r.skipped, 0, "volatile spill-tail overwrite Redo must not skip");
            assert_eq!(wb.sheet(0).value(1, 0), Value::Number(99.0));
            assert!(!wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
        }

        // (a2) Same volatile spill-tail Redo via CowBatch (e.g. paste over spilled tail).
        {
            let mut wb = Workbook::new_blank();
            wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=RANDARRAY(3)".into()),
                },
            );
            crate::formula::recalc_all_force(&mut wb);
            let original_a2 = wb.sheet(0).value(1, 0);
            let before_sheet = wb.sheet(0).clone();
            wb.sheet_mut(0).set(
                1,
                0,
                Cell {
                    value: Value::Number(77.0),
                    formula: None,
                },
            );
            let mut undo = UndoStack::new();
            undo.push_cow_batch("粘贴", 0, &before_sheet, wb.sheet(0), (0, 1, 0));

            let u = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("cow undo");
            assert_eq!(u.skipped, 0);
            for _ in 0..8 {
                crate::formula::recalc_all_force(&mut wb);
                if wb.sheet(0).value(1, 0) != original_a2 {
                    break;
                }
            }
            assert!(wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
            assert_ne!(wb.sheet(0).value(1, 0), original_a2);
            let r = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("cow redo");
            assert_eq!(r.skipped, 0, "CowBatch volatile spill-tail overwrite Redo must succeed");
            assert_eq!(wb.sheet(0).value(1, 0), Value::Number(77.0));
            assert!(!wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));
        }

        // (b) Manual calc: A1==SEQUENCE(3) -> F9 -> A2=99 -> F9 (#SPILL!) -> Undo -> save .xlsx -> reload -> F9.
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("m7_manual_undo_spill.xlsx");

            let mut wb = Workbook::new_blank();
            wb.calc_manual = true;
            wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=SEQUENCE(3)".into()),
                },
            );
            crate::formula::recalc_all_force(&mut wb); // F9
            assert_eq!(wb.sheet(0).value(0, 0), Value::Number(1.0));
            assert_eq!(wb.sheet(0).value(1, 0), Value::Number(2.0));
            assert_eq!(wb.sheet(0).value(2, 0), Value::Number(3.0));

            let mut undo = UndoStack::new();
            let batch = crate::tx::CellBatchIntent::new(
                0,
                vec![crate::tx::CellWrite {
                    row: 1,
                    col: 0,
                    cell: Some(Cell {
                        value: Value::Number(99.0),
                        formula: None,
                    }),
                    style: None,
                }],
            );
            let commit =
                crate::tx::WorkbookTx::execute(&mut wb, crate::tx::TxIntent::CellBatch(batch), (0, 1, 0))
                    .unwrap();
            undo.push_tx(commit);

            crate::formula::recalc_all_force(&mut wb); // F9 -> A1 becomes #SPILL! (0,0)
            assert_eq!(
                wb.sheet(0).value(0, 0),
                Value::Error(crate::formula::ErrKind::Spill)
            );
            assert_eq!(wb.sheet(0).spill_shapes.get(&CellRef::new(0, 0)), Some(&(0, 0)));

            // Undo A2=99 in manual calc: must restore blank, NOT an orphan spilled A2=2!
            let u = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("manual undo");
            assert_eq!(u.skipped, 0);
            assert_eq!(wb.sheet(0).value(1, 0), Value::Empty);
            assert!(!wb.sheet(0).spilled.contains(&CellRef::new(1, 0)));

            // Redo & Undo again before F9 must also work cleanly!
            let r = undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("manual redo");
            assert_eq!(r.skipped, 0);
            assert_eq!(wb.sheet(0).value(1, 0), Value::Number(99.0));
            let u2 = undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("manual undo 2");
            assert_eq!(u2.skipped, 0);
            assert_eq!(wb.sheet(0).value(1, 0), Value::Empty);

            // Save .xlsx -> reload -> F9 -> A1:A3 must spill [1, 2, 3]!
            crate::xlsx::save_atomic(&path, &wb).unwrap();
            let mut reopened = crate::xlsx::load(&path).unwrap();
            crate::formula::recalc_all_force(&mut reopened);
            assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(1.0));
            assert_eq!(reopened.sheet(0).value(1, 0), Value::Number(2.0));
            assert_eq!(reopened.sheet(0).value(2, 0), Value::Number(3.0));
            assert_eq!(reopened.sheet(0).spill_shapes.get(&CellRef::new(0, 0)), Some(&(3, 1)));
        }

        // (c) Defense-in-depth: even if an orphan `sheet.spilled` cell exists on save, XLSX save omits it.
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("m7_orphan_spilled_save.xlsx");
            let mut wb = Workbook::new_blank();
            wb.calc_manual = true;
            wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::Error(crate::formula::ErrKind::Spill),
                    formula: Some("=SEQUENCE(3)".into()),
                },
            );
            wb.sheet_mut(0).spill_shapes.insert(CellRef::new(0, 0), (0, 0));
            wb.sheet_mut(0).set(
                1,
                0,
                Cell {
                    value: Value::Number(2.0),
                    formula: None,
                },
            );
            wb.sheet_mut(0).spilled.insert(CellRef::new(1, 0));

            crate::xlsx::save_atomic(&path, &wb).unwrap();
            let mut reopened = crate::xlsx::load(&path).unwrap();
            assert_eq!(
                reopened.sheet(0).value(1, 0),
                Value::Empty,
                "orphan spilled cell must not be written as a real user cell in .xlsx"
            );
            crate::formula::recalc_all_force(&mut reopened);
            assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(1.0));
            assert_eq!(reopened.sheet(0).value(1, 0), Value::Number(2.0));
            assert_eq!(reopened.sheet(0).value(2, 0), Value::Number(3.0));
        }
    }

    #[test]
    fn c1_undo_redo_enforces_sheet_and_workbook_protection_atomically() {
        use crate::model::Value;
        use crate::protection::{ProtectedRange, SheetProtection, WorkbookProtection};

        let protect_strict = || SheetProtection::default();

        // 1) Entry::Cells locked cell + password-gated ProtectedRange override.
        {
            let mut wb = Workbook::new_blank();
            let before = wb.sheets[0].get(0, 0).map(|c| c.into_owned()).unwrap_or_default();
            let after = Cell { value: Value::Number(42.0), formula: None };
            wb.sheets[0].set(0, 0, after.clone());
            let mut undo = UndoStack::new();
            undo.push(Action {
                label: "编辑".into(),
                deltas: vec![CellDelta {
                    dynamic: None,
                    sheet: 0,
                    row: 0,
                    col: 0,
                    before,
                    after,
                    before_style: 0,
                    after_style: 0,
                }],
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            });
            wb.sheets[0].protection = Some(protect_strict());
            wb.sheets[0].protected_ranges.push(ProtectedRange::new(
                "r1",
                vec![(0, 0, 0, 0)],
                "secret",
            ));
            // Without password grant: denied, zero mutation, entry stays on done stack.
            assert!(undo.check_next_protection(&wb, false, |_, pr| !pr.has_password()).is_err());
            assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
            assert_eq!(wb.sheets[0].value(0, 0), Value::Number(42.0));
            assert_eq!(undo.depth(), (1, 0));

            // With password grant: allowed cleanly on undo and redo.
            assert!(
                undo.undo_workbook_with_access(&mut wb, |_, _| true, |_, _, _, _| true)
                    .is_some()
            );
            assert_eq!(wb.sheets[0].value(0, 0), Value::Empty);
            assert_eq!(undo.depth(), (0, 1));
            // Redo without grant: denied cleanly, entry stays on undone stack.
            assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_none());
            assert_eq!(wb.sheets[0].value(0, 0), Value::Empty);
            assert_eq!(undo.depth(), (0, 1));
        }

        // 2) SheetTab & DefinedNames blocked by wb.protection.lock_structure.
        {
            let mut wb = Workbook::new_blank();
            let mut undo = UndoStack::new();
            wb.sheets.push(Sheet::new("Sheet2"));
            undo.record_appended_sheet(&wb, (0, 0, 0));
            wb.protection = Some(WorkbookProtection {
                lock_structure: true,
                ..Default::default()
            });
            assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
            assert_eq!(wb.sheets.len(), 2);
            assert_eq!(undo.depth(), (1, 0));

            wb.protection = None;
            assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
            assert_eq!(wb.sheets.len(), 1);
            assert_eq!(undo.depth(), (0, 1));
        }

        // 3) TxDelta::Meta target sheet protection (checked against edit.sheet, not active tab).
        {
            let mut wb = Workbook::new_blank();
            wb.sheets.push(Sheet::new("Sheet2"));
            let mut undo = UndoStack::new();
            wb.sheets[1].cols.set(0, 120.0);
            undo.push_meta(
                "列宽",
                (1, 0, 0),
                MetaEdit {
                    sheet: 1,
                    col_widths: vec![(0, None, Some(120.0))],
                    ..Default::default()
                },
            );
            wb.sheets[1].protection = Some(protect_strict());
            assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
            assert!((wb.sheets[1].cols.size(0) - 120.0).abs() < 0.01);
            assert_eq!(undo.depth(), (1, 0));

            wb.sheets[1].protection.as_mut().unwrap().perms.format_columns = true;
            assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
            assert_eq!(undo.depth(), (0, 1));
        }

        // 4) TxDelta::Pivot blocked by ProtOp::PivotTables & lock_structure offline.
        {
            let mut wb = Workbook::new_blank();
            let mut undo = UndoStack::new();
            undo.push_pivot_edit(
                "更新透视表",
                (0, 0, 0),
                PivotUndoEdit {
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
            wb.sheets[0].protection = Some(protect_strict());
            assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
            assert_eq!(undo.depth(), (1, 0));
            wb.sheets[0].protection.as_mut().unwrap().perms.pivot_tables = true;
            assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
            assert_eq!(undo.depth(), (0, 1));
        }

        // 5) ChartDiff & ShapeDiff blocked when EditObjects is denied.
        {
            let mut wb = Workbook::new_blank();
            let mut undo = UndoStack::new();
            let tb = crate::textbox::TextBox {
                name: "S1".into(),
                text: "hi".into(),
                ..Default::default()
            };
            wb.sheets[0].textboxes.push(tb.clone());
            undo.push(Action {
                label: "插入形状".into(),
                deltas: Vec::new(),
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: Some(ShapeEdit {
                    sheet: 0,
                    before: Vec::new(),
                    after: vec![tb],
                }),
                pictures: None,
                merges: None,
                refresh_sizes: None,
            });
            wb.sheets[0].protection = Some(protect_strict());
            assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
            assert_eq!(wb.sheets[0].textboxes.len(), 1);
            assert_eq!(undo.depth(), (1, 0));
        }

        // 6) Multi-sheet NoteUndoEdit checks notes across all sheets.
        {
            let mut wb = Workbook::new_blank();
            wb.sheets.push(Sheet::new("Sheet2"));
            let note = crate::notes::Note {
                r: 1,
                c: 1,
                text: "n".into(),
                author: "u".into(),
            };
            wb.sheets[1].notes.insert(CellRef::new(1, 1), note.clone());
            let mut undo = UndoStack::new();
            undo.push_with_notes(
                Action {
                    label: "替换批注".into(),
                    deltas: Vec::new(),
                    focus: (0, 0, 0),
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    shapes: None,
                    pictures: None,
                    merges: None,
                    refresh_sizes: None,
                },
                Some(NoteUndoEdit {
                    notes: vec![(1, (1, 1), None, Some(note))],
                    ..Default::default()
                }),
            );
            wb.sheets[1].protection = Some(protect_strict());
            assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
            assert!(wb.sheets[1].notes.contains_key(&CellRef::new(1, 1)));
            assert_eq!(undo.depth(), (1, 0));
        }
    }

    #[test]
    fn array_undo_checks_only_the_arrays_the_entry_changed() {
        use crate::protection::SheetProtection;
        let mut wb = Workbook::new_blank();
        let unlocked = wb
            .styles
            .intern(crate::style::CellStyle { locked: false, ..Default::default() });
        wb.sheets[0].set_style(0, 0, unlocked);
        let existing = (CellRef::new(0, 5), (0, 5, 2, 5));
        let added = (CellRef::new(0, 0), (0, 0, 0, 0));
        let after = Cell { value: Value::Number(1.0), formula: Some("=1".into()) };
        wb.sheets[0].set(0, 0, after.clone());
        wb.sheets[0].arrays = vec![existing, added];
        let entry = |delta_row: u32, before: Vec<_>, after_arrays: Vec<_>| {
            let mut undo = UndoStack::new();
            undo.push_with_arrays(
                Action {
                    label: "写入数组公式".into(),
                    deltas: vec![CellDelta {
                        dynamic: None,
                        sheet: 0,
                        row: delta_row,
                        col: 0,
                        before: Cell::default(),
                        after: after.clone(),
                        before_style: unlocked,
                        after_style: unlocked,
                    }],
                    focus: (0, 0, 0),
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    shapes: None,
                    pictures: None,
                    merges: None,
                    refresh_sizes: None,
                },
                Some(ArrayEdit { sheet: 0, before, after: after_arrays }),
            );
            undo
        };
        wb.sheets[0].protection = Some(SheetProtection::default());

        // Removing the locked array itself is still refused.
        let mut touches_locked = entry(0, vec![added], vec![existing, added]);
        assert!(touches_locked.undo_workbook(&mut wb, |_, _, _, _| true).is_none());

        let mut undo = entry(0, vec![existing], vec![existing, added]);
        let hit = undo.next_transient_lock_conflict(
            false,
            |_, _, _| false,
            |_, (r1, c1, r2, c2)| (r1 <= 1 && r2 >= 1 && c1 <= 5 && c2 >= 5).then_some((1, 5)),
        );
        assert_eq!(hit, None, "a lock on an untouched array is unrelated");
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].arrays, vec![existing]);
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].arrays.len(), 2);
    }

    #[test]
    fn m1_transient_lock_conflict_preserves_entry_across_variants() {
        use crate::model::Value;

        let mut wb = Workbook::new_blank();
        let after = Cell { value: Value::Number(7.0), formula: None };
        wb.sheets[0].set(3, 4, after.clone());
        let mut undo = UndoStack::new();
        undo.push(Action {
            label: "输入".into(),
            deltas: vec![CellDelta {
                dynamic: None,
                sheet: 0,
                row: 3,
                col: 4,
                before: Cell::default(),
                after,
                before_style: 0,
                after_style: 0,
            }],
            focus: (0, 3, 4),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
        assert_eq!(
            undo.next_transient_lock_conflict(
                false,
                |si, r, c| si == 0 && r == 3 && c == 4,
                |_, _| None,
            ),
            Some((0, 3, 4))
        );
        // Entry was neither popped nor mutated.
        assert_eq!(undo.depth(), (1, 0));
        assert_eq!(wb.sheets[0].value(3, 4), Value::Number(7.0));
        // Once transient lock releases, undo succeeds cleanly.
        assert_eq!(
            undo.next_transient_lock_conflict(false, |_, _, _| false, |_, _| None),
            None
        );
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].value(3, 4), Value::Empty);
        assert_eq!(undo.depth(), (0, 1));
    }

    #[test]
    fn m2_restore_structure_marks_rich_dirty_on_extra_sheets() {
        use crate::model::Value;
        use crate::richtext::RichRun;

        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Source"));
        wb.sheets[1].set(0, 0, Cell { value: Value::Text("hello".into()), formula: None });
        let mut bold_run = RichRun::plain("hello");
        bold_run.bold = true;
        wb.sheets[1].rich.insert((0, 0), vec![bold_run]);
        wb.sheets[1].rich_dirty = false;

        let op = crate::structural::Structural::InsertRows { at: 0, n: 1 };
        let mut before = snapshot_structure(&wb, 0, &op);
        before.include_extra_sheet(&wb, 1);

        // Simulate clearing rich text on extra sheet during structural op, followed by save clearing dirty flags.
        wb.sheets[1].rich.clear();
        wb.sheets[1].rich_dirty = false;
        let after = before.capture_after(&wb);
        let mut undo = UndoStack::new();
        undo.push_structure("跨表剪切插入行", before, after, (0, 0, 0));

        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.sheets[1].rich.contains_key(&(0, 0)), "extra sheet rich runs must restore");
        assert!(wb.sheets[1].rich_dirty, "extra sheet rich_dirty must be set on restore_structure");
    }

    #[test]
    fn h10_pivot_undo_sheet_removal_decrements_biff8_row_ops_hidden_names_and_calc_pending() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("PivSheet"));
        wb.sheets.push(Sheet::new("AfterSheet"));
        let piv_sheet = wb.sheets[1].clone();
        wb.biff8_row_ops.push(crate::model::BiffRowOp::InsertRows {
            sheet_idx: 2,
            at: 3,
            count: 2,
        });
        wb.hidden_names.insert(("HN".into(), Some(2)));
        wb.calc_pending_sheets.insert(2);

        let mut undo = UndoStack::new();
        undo.push_pivot_edit(
            "创建透视表",
            (0, 0, 0),
            PivotUndoEdit {
                relocation: None,
                target_sheet: 1,
                inserted_sheets: vec![(1, piv_sheet)],
                deltas: Vec::new(),
                col_widths: Vec::new(),
                linked_charts: Vec::new(),
                pivots_before: Vec::new(),
                pivots_after: Vec::new(),
                removed_before: Vec::new(),
                removed_after: Vec::new(),
            },
        );
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets.len(), 2);
        assert_eq!(wb.biff8_row_ops.len(), 1);
        assert_eq!(wb.biff8_row_ops[0].span().0, 1);
        assert!(wb.hidden_names.contains(&("HN".into(), Some(1))));
        assert!(!wb.hidden_names.contains(&("HN".into(), Some(2))));
        assert!(wb.calc_pending_sheets.contains(&1));
        assert!(!wb.calc_pending_sheets.contains(&2));
    }

    #[test]
    fn c2_and_h11_meta_filter_adv_flags_and_recalc_filter_tag_roundtrip() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].hidden_rows.insert(1);
        wb.sheets[0].in_place_advanced_filter = false;
        let mut before_hidden = crate::layout::HiddenIndices::default();
        before_hidden.insert(1);
        let mut after_hidden = crate::layout::HiddenIndices::default();
        after_hidden.insert(2);
        wb.sheets[0].hidden_rows = after_hidden.clone();
        wb.sheets[0].in_place_advanced_filter = true;

        let mut undo = UndoStack::new();
        undo.push_meta(
            "高级筛选",
            (0, 0, 0),
            MetaEdit {
                sheet: 0,
                filter: Some((None, None, before_hidden, after_hidden)),
                filter_hidden_explicit: true,
                filter_adv_flags: Some((false, true)),
                ..Default::default()
            },
        );
        assert_eq!(undo.next_filter_target_sheet(false), Some(0));
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(undo.take_filter_adv_explicit());
        assert!(!wb.sheets[0].in_place_advanced_filter, "explicit before_adv=false must be restored");

        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(undo.take_filter_adv_explicit());
        assert!(wb.sheets[0].in_place_advanced_filter, "explicit after_adv=true must be restored");

        // H-11 tag_recalc_filter_on_undo
        let mut undo2 = UndoStack::new();
        undo2.push(Action {
            label: "删除重复值".into(),
            deltas: vec![CellDelta {
                dynamic: None,
                sheet: 0,
                row: 0,
                col: 0,
                before: Cell::default(),
                after: Cell { value: Value::Number(1.0), formula: None },
                before_style: 0,
                after_style: 0,
            }],
            focus: (0, 0, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
        assert!(!undo2.next_needs_filter_recalc(false));
        undo2.tag_recalc_filter_on_undo();
        assert!(undo2.next_needs_filter_recalc(false));
    }

    #[test]
    fn v217_break_link_drops_column_formulas_that_use_it_and_undo_restores_them() {
        let link = |index: usize, target: &str| {
            let mut link = crate::xlinks::ExternalBook {
                index,
                target: target.into(),
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            };
            link.cache.insert((0, 0, 0), Value::Number(3.0));
            link
        };
        let mut wb = Workbook::new_blank();
        wb.links = vec![link(1, "A.xlsx"), link(2, "B.xlsx")];
        let sh = wb.sheet_mut(0);
        sh.tables.push(crate::table::Table {
            name: "T".into(),
            display: "T".into(),
            range: (0, 0, 1, 1),
            columns: vec!["FromA".into(), "FromB".into()],
            column_ids: vec![1, 2],
            header_row: true,
            calculated_columns: [
                ("FromA".to_string(), "[1]Sheet1!A1+1".to_string()),
                ("FromB".to_string(), "[2]Sheet1!A1+1".to_string()),
            ]
            .into(),
            ..Default::default()
        });
        for (c, (head, f)) in
            [("FromA", "=[1]Sheet1!A1+1"), ("FromB", "=[2]Sheet1!A1+1")].into_iter().enumerate()
        {
            sh.set(0, c as u32, Cell { value: Value::Text(head.into()), formula: None });
            sh.set(1, c as u32, Cell { value: Value::Empty, formula: Some(f.into()) });
        }
        crate::formula::recalc_all_force(&mut wb);
        let columns = |wb: &Workbook| wb.sheet(0).tables[0].calculated_columns.clone();
        let original = columns(&wb);
        let mut history = UndoStack::new();
        history.push_tx(
            crate::tx::WorkbookTx::execute(
                &mut wb,
                crate::tx::TxIntent::BreakLink { link_idx: 0 },
                (0, 0, 0),
            )
            .expect("break link"),
        );
        let broken = columns(&wb);
        assert_eq!(broken.len(), 1);
        assert_eq!(broken.get("FromB").map(String::as_str), Some("[1]Sheet1!A1+1"));
        assert_eq!(wb.sheet(0).value(1, 0), Value::Number(4.0));
        assert_eq!(wb.sheet(0).formula_of(1, 0), None);

        // The remaining column still names the right workbook after a save.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.xlsx");
        crate::xlsx::save(&path, &wb).expect("save");
        let reopened = crate::xlsx::load(&path).expect("load");
        assert_eq!(columns(&reopened), broken);
        assert_eq!(reopened.links.len(), 1);
        assert!(reopened.links[0].target.ends_with("B.xlsx"));

        assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(columns(&wb), original);
        assert!(history.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(columns(&wb), broken);
    }

    #[test]
    fn break_link_undo_survives_refreshed_and_added_links() {
        let link = |index: usize, target: &str, value: f64| {
            let mut link = crate::xlinks::ExternalBook {
                index,
                target: target.into(),
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            };
            link.cache.insert((0, 0, 0), Value::Number(value));
            link
        };
        let mut wb = Workbook::new_blank();
        wb.links = vec![link(1, "A.xlsx", 100.0), link(2, "B.xlsx", 200.0)];
        for (col, f) in ["=[1]Sheet1!A1", "=[2]Sheet1!A1"].into_iter().enumerate() {
            wb.sheet_mut(0).set(0, col as u32, Cell { value: Value::Empty, formula: Some(f.into()) });
        }
        crate::formula::recalc_all_force(&mut wb);
        let mut history = UndoStack::new();
        history.push_tx(
            crate::tx::WorkbookTx::execute(
                &mut wb,
                crate::tx::TxIntent::BreakLink { link_idx: 0 },
                (0, 0, 0),
            )
            .expect("break link"),
        );

        // B.xlsx is refreshed in the background and an unused link is added.
        wb.links[0].cache.insert((0, 0, 0), Value::Number(250.0));
        wb.links[0].refreshed = true;
        wb.links.push(link(2, "C.xlsx", 1.0));
        assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        let targets = |wb: &Workbook| {
            wb.links.iter().map(|l| (l.index, l.target.clone())).collect::<Vec<_>>()
        };
        assert_eq!(
            targets(&wb),
            [(1, "A.xlsx".into()), (2, "B.xlsx".into()), (3, "C.xlsx".into())]
        );
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(100.0));
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(250.0));

        wb.links[1].cache.insert((0, 0, 0), Value::Number(300.0));
        assert!(history.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(targets(&wb), [(1, "B.xlsx".into()), (2, "C.xlsx".into())]);
        crate::formula::recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(100.0));
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(300.0));

        // Another workbook in that position, or an added link in use, still blocks the replay.
        let mut replaced = wb.clone();
        replaced.links[0].target = "D.xlsx".into();
        assert!(history.undo_workbook(&mut replaced, |_, _, _, _| true).is_none());
        wb.sheet_mut(0).set(
            5,
            0,
            Cell { value: Value::Empty, formula: Some("=[2]Sheet1!A1".into()) },
        );
        assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
    }

    #[test]
    fn break_link_undo_respects_sheet_protection_and_transient_locks() {
        let mut wb = Workbook::new_blank();
        let mut link = crate::xlinks::ExternalBook {
            index: 1,
            target: "A.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        link.cache.insert((0, 0, 0), Value::Number(7.0));
        wb.links = vec![link];
        wb.sheet_mut(0).set(
            2,
            1,
            Cell { value: Value::Number(7.0), formula: Some("=[1]Sheet1!A1".into()) },
        );
        let mut history = UndoStack::new();
        let commit = crate::tx::WorkbookTx::execute(
            &mut wb,
            crate::tx::TxIntent::BreakLink { link_idx: 0 },
            (0, 0, 0),
        )
        .expect("break link");
        history.push_tx(commit);
        assert!(wb.links.is_empty());
        assert_eq!(
            history.next_transient_lock_conflict(false, |s, r, c| (s, r, c) == (0, 2, 1), |_, _| None),
            Some((0, 2, 1))
        );
        wb.sheet_mut(0).protection = Some(crate::protection::SheetProtection::default());
        assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
        assert!(wb.links.is_empty());
        assert_eq!(wb.sheet(0).formula_of(2, 1), None);
        // The refused entry stays on the stack and works once protection is removed.
        wb.sheet_mut(0).protection = None;
        assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.links.len(), 1);
        assert_eq!(wb.sheet(0).formula_of(2, 1), Some("=[1]Sheet1!A1"));
    }

    #[test]
    fn h9_next_changes_peer_eq_meta_detects_batch_tab_colors() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Sheet2"));
        let id0 = wb.sheets[0].identity;
        let id1 = wb.sheets[1].identity;
        wb.sheets[0].tab_color = Some([10, 20, 30]);
        wb.sheets[1].tab_color = Some([40, 50, 60]);

        let mut undo = UndoStack::new();
        undo.push_tx(crate::tx::TxCommit {
            label: "批量标签色".into(),
            focus: (0, 0, 0),
            delta: crate::tx::TxDelta::Meta(Box::new(MetaEdit {
                sheet: 0,
                batch_tab_colors: vec![
                    (0, id0, None, Some([10, 20, 30])),
                    (1, id1, None, Some([40, 50, 60])),
                ],
                ..MetaEdit::default()
            })),
            changes: Default::default(),
            collab_sync: Default::default(),
            effects: Default::default(),
            delivery: crate::tx::TxDeliveryState::LocalCommitted,
            by_site: 0,
        });

        assert!(undo.next_changes_peer_eq_meta(false));
        assert!(undo.next_changes_gen6_meta(false));
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].tab_color, None);
        assert_eq!(wb.sheets[1].tab_color, None);
        assert!(undo.next_changes_peer_eq_meta(true));
        assert!(undo.next_changes_gen6_meta(true));
    }

    #[test]
    fn m9_diagonal_header_undo_uses_resolved_sheet_index_after_sheet_move() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::text("旧"), formula: None });
        let plan = crate::diagonal_header::DiagonalHeaderPlan {
            anchor: (0, 0),
            rect: (0, 0, 0, 0),
            anchor_style: crate::style::CellStyle::default(),
            cell_text: Some("新斜线".into()),
            col_width: None,
            row_height: None,
            next_textboxes: None,
            effective_size_px: (80.0, 40.0),
            is_clear: false,
        };
        let commit = crate::tx::WorkbookTx::execute(
            &mut wb,
            crate::tx::TxIntent::DiagonalHeader {
                sheet: 0,
                plan: Box::new(plan),
                anchor_granted: false,
            },
            (0, 0, 0),
        )
        .unwrap();
        let mut history = UndoStack::new();
        history.push_tx(commit);

        // Insert a new sheet at index 0 so the original target sheet shifts from index 0 to index 1!
        wb.sheets.insert(0, Sheet::new("InsertedFront"));

        // `next_transient_lock_conflict_in` resolves sheet index 1 (NOT stale 0).
        assert_eq!(
            history.next_transient_lock_conflict_in(
                &wb,
                false,
                |si, r, c| (si, r, c) == (1, 0, 0),
                |_, _| None
            ),
            Some((1, 0, 0))
        );
        assert_eq!(
            history.next_transient_lock_conflict_in(
                &wb,
                false,
                |si, r, c| (si, r, c) == (0, 0, 0),
                |_, _| None
            ),
            None
        );

        // Guard blocking `(1, 0, 0)` refuses undo cleanly.
        assert!(
            history
                .undo_workbook(&mut wb, |si, r, c, _| (si, r, c) != (1, 0, 0))
                .is_none()
        );

        // Successful undo reports resolved sheet index 1 for touched, style_changes, and focus!
        let applied = history
            .undo_workbook(&mut wb, |_, _, _, _| true)
            .expect("undo succeeds on moved sheet");
        assert_eq!(applied.touched, vec![(1, 0, 0)]);
        assert_eq!(applied.style_changes, vec![(1, 0, 0)]);
        assert_eq!(applied.focus, (1, 0, 0));
        assert_eq!(wb.sheets[1].value(0, 0), Value::text("旧"));
    }

    #[test]
    fn c5_c8_undo_rejects_hidden_bit_flip_format_cells_denied_and_locked_axis_permute() {
        use crate::protection::{ProtectedRange, SheetProtection};
        use crate::style::CellStyle;

        // 1) Style::hidden flip on an unlocked cell must be blocked on undo/redo when protected,
        //    even when FormatCells == true (both Entry::Cells and Entry::CowBatch).
        let mut wb = Workbook::new_blank();
        let unlocked = wb.styles.intern(CellStyle { locked: false, hidden: false, ..Default::default() });
        let unlocked_hidden = wb.styles.intern(CellStyle { locked: false, hidden: true, ..Default::default() });
        wb.sheets[0].set_style(0, 0, unlocked);
        let mut history = UndoStack::new();
        let make_action = |label: &str, deltas: Vec<CellDelta>| Action {
            label: label.into(),
            deltas,
            focus: (0, 0, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        };
        let before = capture(wb.sheet(0), 0, &[(0, 0)]);
        wb.sheets[0].set_style(0, 0, unlocked_hidden);
        history.push(make_action("toggle hidden", finish(before, wb.sheet(0))));
        let mut prot = SheetProtection::default();
        prot.perms.format_cells = true;
        wb.sheets[0].protection = Some(prot.clone());
        assert!(
            history.check_next_protection(&wb, false, &|_: u64, _: &ProtectedRange| false).is_err(),
            "undoing Style::hidden flip on protected sheet must fail even with FormatCells=true"
        );
        assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
        assert!(wb.styles.get(wb.sheets[0].style_of(0, 0)).hidden);

        // CowBatch hidden flip also rejected.
        let mut wb_cow = Workbook::new_blank();
        let u0 = wb_cow.styles.intern(CellStyle { locked: false, hidden: false, ..Default::default() });
        let u1 = wb_cow.styles.intern(CellStyle { locked: false, hidden: true, ..Default::default() });
        wb_cow.sheets[0].set_style(0, 0, u0);
        let before_sh = wb_cow.sheets[0].clone();
        wb_cow.sheets[0].set_style(0, 0, u1);
        let mut h_cow = UndoStack::new();
        h_cow.push_cow_batch("cow hidden", 0, &before_sh, wb_cow.sheet(0), (0, 0, 0));
        wb_cow.sheets[0].protection = Some(prot.clone());
        assert!(
            h_cow.check_next_protection(&wb_cow, false, &|_: u64, _: &ProtectedRange| false).is_err(),
            "CowBatch Style::hidden flip must be rejected on protected sheet"
        );

        // 2) Pure style-only edit on unlocked cell requires FormatCells on undo/redo,
        //    whereas content+auto-format edit on unlocked cell remains allowed without FormatCells.
        let mut wb_fmt = Workbook::new_blank();
        let u = wb_fmt.styles.intern(CellStyle { locked: false, ..Default::default() });
        let u_bold = wb_fmt.styles.intern(CellStyle { locked: false, bold: true, ..Default::default() });
        wb_fmt.sheets[0].set_style(0, 0, u);
        let mut h_fmt = UndoStack::new();
        let cap = capture(wb_fmt.sheet(0), 0, &[(0, 0)]);
        wb_fmt.sheets[0].set_style(0, 0, u_bold);
        h_fmt.push(make_action("bold", finish(cap, wb_fmt.sheet(0))));
        let mut prot_no_fmt = SheetProtection::default();
        prot_no_fmt.perms.format_cells = false;
        wb_fmt.sheets[0].protection = Some(prot_no_fmt.clone());
        assert!(
            h_fmt.check_next_protection(&wb_fmt, false, &|_: u64, _: &ProtectedRange| false).is_err(),
            "pure style edit on unlocked cell must require FormatCells on undo"
        );
        wb_fmt.sheets[0].protection.as_mut().unwrap().perms.format_cells = true;
        assert!(h_fmt.check_next_protection(&wb_fmt, false, &|_: u64, _: &ProtectedRange| false).is_ok());

        // Content + auto-format edit on unlocked cell with format_cells=false must still undo.
        let mut wb_val = Workbook::new_blank();
        let uv = wb_val.styles.intern(CellStyle { locked: false, ..Default::default() });
        let uv_pct = wb_val.styles.intern(CellStyle { locked: false, format: "0%".into(), ..Default::default() });
        wb_val.sheets[0].set_style(0, 0, uv);
        let mut h_val = UndoStack::new();
        let cap_v = capture(wb_val.sheet(0), 0, &[(0, 0)]);
        wb_val.sheets[0].set(0, 0, Cell { value: Value::Number(0.15), formula: None });
        wb_val.sheets[0].set_style(0, 0, uv_pct);
        h_val.push(make_action("input pct", finish(cap_v, wb_val.sheet(0))));
        wb_val.sheets[0].protection = Some(prot_no_fmt);
        assert!(
            h_val.check_next_protection(&wb_val, false, &|_: u64, _: &ProtectedRange| false).is_ok(),
            "content + auto-format edit on unlocked cell must remain undoable"
        );

        // 3) AxisPermute (MoveRows) undo/redo checks locked cells across the affected span [lo..=hi].
        let mut wb_mv = Workbook::new_blank();
        let u_mv = wb_mv.styles.intern(CellStyle { locked: false, ..Default::default() });
        for r in 0..4u32 {
            wb_mv.sheets[0].set(r, 0, Cell { value: Value::Number(f64::from(r + 1)), formula: None });
            wb_mv.sheets[0].set_row_style(r, u_mv);
        }
        let mut h_mv = UndoStack::new();
        let mv_commit = crate::tx::WorkbookTx::execute(
            &mut wb_mv,
            crate::tx::TxIntent::Transform(crate::transform::CoordTransform::AxisPermute {
                sheet_idx: 0,
                axis: crate::refs::Axis::Row,
                from: 0,
                n: 1,
                at: 2,
            }),
            (0, 0, 0),
        )
        .expect("move rows");
        h_mv.push_tx(mv_commit);

        let mut prot_ins_del = SheetProtection::default();
        prot_ins_del.perms.insert_rows = true;
        prot_ins_del.perms.delete_rows = true;
        wb_mv.sheets[0].protection = Some(prot_ins_del);
        // Entire span rows 0..=2 is unlocked via row_styles -> undo allowed!
        assert!(h_mv.check_next_protection(&wb_mv, false, &|_: u64, _: &ProtectedRange| false).is_ok());

        // Lock a single cell (1, 5) inside the permutation span -> undo MUST be rejected!
        wb_mv.sheets[0].set_style(1, 5, 0);
        assert!(
            h_mv.check_next_protection(&wb_mv, false, &|_: u64, _: &ProtectedRange| false).is_err(),
            "AxisPermute undo must reject when a locked cell lies inside the span"
        );
        // Covering (1, 5) with an unlocked ProtectedRange restores undo eligibility!
        let pr = ProtectedRange::new("Span", vec![(1, 5, 1, 5)], "");
        wb_mv.sheets[0].protected_ranges.push(pr);
        assert!(
            h_mv.check_next_protection(&wb_mv, false, &|_: u64, _: &ProtectedRange| true).is_ok(),
            "AxisPermute undo must honor unlocked ProtectedRange"
        );
    }
}
