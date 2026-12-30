//! Pure multi-selection paste builder (`extra_sel` non-empty).
//!
//! Translates a clipboard matrix + metadata + [`MultiPasteTarget`] into an atomic
//! [`SheetPasteIntent`] and exact [`AccessRequirements`] without mutating the live
//! workbook, sheet, style table, history, or network state.

use std::collections::{BTreeMap, HashMap};

use sheetcore::model::{Cell, CellRef, CellSet, Sheet, Value, Workbook};
use sheetcore::notes::{Note, ThreadedComment};
use sheetcore::style::{CellStyle, StyleTable};
use sheetcore::transfer::{
    CellTransferPolicy, CopiedRuns, MultiPasteTarget, Rect, TransferOpKind,
    rects_are_pairwise_disjoint,
};
use sheetcore::tx::{PasteCellWrite, PasteRichWrite, PasteStyleWrite, SheetPasteIntent};

use super::cross_book::CrossBookPasteSession;
use super::{CopiedRules, CopiedValidations};
use crate::tx_exec::AccessRequirements;

/// Failure detected while planning a multi-selection paste (before any mutation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MultiPasteBuildError {
    /// Destination selection partially intersects an existing merged region.
    PartialMerge,
    /// Incoming pasted merges conflict with surviving or peer merges.
    MergeConflict,
    /// Paste would write non-blank content/formula/operation into a non-anchor slave cell
    /// of an intact destination merge.
    MergeSlaveWrite,
    /// Redirected comment/thread merge anchor lies on a filter-hidden row.
    HiddenMergeAnchor,
    ArithmeticFormulaTooLong,
}

impl MultiPasteBuildError {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::ArithmeticFormulaTooLong => {
                "运算后的公式超过 Excel 的 8192 字符限制，未粘贴。请缩短目标公式后重试"
            }
            Self::PartialMerge => "所选区域包含部分合并单元格，请选择完整区域",
            Self::MergeConflict => "粘贴区域中的合并单元格相互冲突",
            Self::MergeSlaveWrite => "所选区域包含合并单元格，无法向非首格粘贴内容",
            Self::HiddenMergeAnchor => "目标合并单元格的首行位于筛选隐藏行中，不能粘贴批注",
        }
    }
}

/// Read-only clipboard payload and options for [`build_multi_paste`].
pub(crate) struct MultiPasteSource<'a> {
    pub(crate) sheet: usize,
    pub(crate) policy: CellTransferPolicy,
    /// Compact `base_h × base_w` source matrix (already transposed when `transpose == true`).
    pub(crate) matrix: &'a [Vec<(Cell, u16)>],
    /// 外来文字中没有写明类型的格子的原文，按转置前的位置记录。
    pub(crate) text: Option<&'a super::text::ClipText>,
    /// Pre-transpose source tile dimensions `(orig_h, orig_w)` for CF/DV/dynamic/runs indexing.
    pub(crate) pre_transpose_tile: (u32, u32),
    /// Style table that owns the `u16` style IDs inside `matrix`.
    pub(crate) source_styles: &'a StyleTable,
    /// True when `source_styles` is identical to `wb.styles` so `PasteStyleWrite::Id` is safe.
    pub(crate) styles_already_in_wb: bool,
    /// Optional absolute source coordinates `(src_r, src_c)` aligned with `matrix`.
    pub(crate) coords: Option<&'a [Vec<(u32, u32)>]>,
    /// True when formulas inside `matrix` are R1C1 strings from XMLSS needing `r1c1_to_a1`.
    pub(crate) xmlss_formulas: bool,
    /// Paste Special arithmetic operation (`0=None, 1=Add, 2=Sub, 3=Mul, 4=Div`).
    pub(crate) ps_op: u8,
    pub(crate) transpose: bool,
    pub(crate) skip_blanks: bool,
    /// Whether this paste entry point handles target/source merges (ordinary/HTML/XMLSS paste).
    pub(crate) handle_merges: bool,
    /// Compact source merges `(rel_r1, rel_c1, rel_r2, rel_c2)` in `0..base_h × 0..base_w`.
    pub(crate) compact_merges: &'a [Rect],
    /// True for external HTML blocks whose newly added merges must clear non-anchor interiors.
    pub(crate) clear_added_merge_interiors: bool,
    /// Copied dynamic-array formula declarations keyed by pre-transpose `(src_i, src_j)`.
    pub(crate) dynamic_anchors: Option<&'a CellSet<(u32, u32)>>,
    /// Copied character-level rich text runs keyed by pre-transpose `(src_i, src_j)`.
    /// `Some(empty)` denotes a plain internal source that must still clear target runs.
    pub(crate) copied_runs: Option<&'a CopiedRuns>,
    /// Internal conditional formatting rules (if captured & applicable).
    pub(crate) clip_cf: Option<&'a CopiedRules>,
    /// Internal data validation rules (if captured & applicable).
    pub(crate) clip_dv: Option<&'a CopiedValidations>,
    /// Internal notes for `PasteAll` / `PasteAllExceptBorders` (relative to source tile).
    pub(crate) clip_notes: &'a [(u32, u32, Note)],
    /// Internal threaded comments for `PasteAll` / `PasteAllExceptBorders`.
    pub(crate) clip_threads: &'a [(u32, u32, ThreadedComment)],
    /// Snapshotted source notes aligned with `matrix` for `TransferOpKind::PasteComments`.
    pub(crate) comments_only_notes: Option<&'a [Vec<Option<Note>>]>,
    /// Snapshotted source threads aligned with `matrix` for `TransferOpKind::PasteComments`.
    pub(crate) comments_only_threads: Option<&'a [Vec<Option<ThreadedComment>>]>,
    /// Optional source column widths indexed by `src_j` (for `ColWidths` paste).
    pub(crate) src_col_widths: &'a [f32],
}

/// Complete planned multi-selection paste ready for access preflight and transaction execution.
pub(super) struct BuiltMultiPaste {
    pub(super) intent: SheetPasteIntent,
    pub(super) req: AccessRequirements,
    pub(super) carry_cf: bool,
    pub(super) carry_dv: bool,
    pub(super) affects_threads: bool,
    pub(super) touched_col_runs: Vec<(u32, u32)>,
    pub(super) written_cells: usize,
}

impl BuiltMultiPaste {
    pub(super) fn bind_internal_owners(
        &mut self,
        wb: &Workbook,
        source: &MultiPasteSource<'_>,
        target: &MultiPasteTarget,
        outline: &super::CopyOutline,
        doc_uid: u64,
        shared: bool,
    ) -> Result<(), &'static str> {
        if source.ps_op != 0 {
            return Ok(());
        }
        let spills = if source.policy.carries_dynamic_declaration()
            && let Some(groups) = outline.spills.as_deref()
        {
            const GAP: &str = "多区域中的数组需要连续的完整落点，请另选区域或只粘贴数值";
            if source.transpose {
                return Err("暂不支持在多区域转置数组公式，请只粘贴数值");
            }
            groups.aligned_multi(target, source.coords.ok_or(GAP)?).ok_or(GAP)?
        } else {
            Default::default()
        };
        let native = if source.policy.op == TransferOpKind::PasteAll {
            if outline.native.is_some() && !outline.source.is_some_and(|(doc, _)| doc == doc_uid) {
                return Err("跨工作簿粘贴暂不能完整保留原生单元格图片，已保留目标区域");
            }
            sheetcore::transfer::NativePlacement::for_multi(
                wb,
                self.intent.sheet,
                outline.native.as_deref(),
                target,
                source.pre_transpose_tile,
                source.transpose,
                &self.intent.writes,
            )?
        } else {
            Default::default()
        };
        self.req.edit_objects |= native.assigns_picture();
        self.intent.bind_multi_owners(wb, spills, native, shared)
    }
}

#[inline]
fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

/// Subtract a list of disjoint rectangles `cuts` from one rectangle `base`.
fn subtract_cuts(base: Rect, cuts: &[Rect]) -> Vec<Rect> {
    let mut rem = vec![base];
    for &cut in cuts {
        if rem.is_empty() {
            break;
        }
        let mut next = Vec::with_capacity(rem.len());
        for (r1, c1, r2, c2) in rem {
            if r2 < cut.0 || r1 > cut.2 || c2 < cut.1 || c1 > cut.3 {
                next.push((r1, c1, r2, c2));
                continue;
            }
            let ir1 = r1.max(cut.0);
            let ir2 = r2.min(cut.2);
            let ic1 = c1.max(cut.1);
            let ic2 = c2.min(cut.3);
            if r1 < ir1 {
                next.push((r1, c1, ir1 - 1, c2));
            }
            if ir2 < r2 {
                next.push((ir2 + 1, c1, r2, c2));
            }
            if c1 < ic1 {
                next.push((ir1, c1, ir2, ic1 - 1));
            }
            if ic2 < c2 {
                next.push((ir1, ic2 + 1, ir2, c2));
            }
        }
        rem = next;
    }
    rem
}

/// Return true if every cell in `rect` lies in a hidden row (filter or user) or hidden column.
fn rect_is_entirely_hidden(sh: &Sheet, (r1, c1, r2, c2): Rect) -> bool {
    let col_all_hidden = (c1..=c2).all(|c| sh.hidden_cols.contains(&c));
    if col_all_hidden {
        return true;
    }
    // Check if every row in [r1, r2] is hidden by either filter or user hide.
    let mut cur = r1;
    while cur <= r2 {
        if sh.hidden_rows.contains(&cur) || sh.hidden_rows_user.contains(&cur) {
            cur = cur.saturating_add(1);
        } else {
            return false;
        }
    }
    true
}

/// Check whether `(r, c)` falls inside any sorted disjoint rectangle in `cuts`.
fn point_in_sorted_rects(cuts: &[Rect], r: u32, c: u32) -> bool {
    let end = cuts.partition_point(|rect| rect.0 <= r);
    for &(r1, c1, r2, c2) in &cuts[..end] {
        if r >= r1 && r <= r2 && c >= c1 && c <= c2 {
            return true;
        }
    }
    false
}

/// Coalesce sorted `(r, c)` cell coordinates into compact horizontal row-band rectangles.
fn coords_to_row_bands(coords: &[(u32, u32)]) -> Vec<Rect> {
    if coords.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Rect> = Vec::new();
    for &(r, c) in coords {
        if let Some(last) = out.last_mut()
            && last.0 == r
            && last.2 == r
            && last.3.checked_add(1) == Some(c)
        {
            last.3 = c;
        } else {
            out.push((r, c, r, c));
        }
    }
    out
}

/// Coalesce sorted column indices into `(start_col, col_count)` runs.
fn cols_to_runs(cols: &[u32]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &c in cols {
        if let Some(last) = out.last_mut()
            && last.0.checked_add(last.1) == Some(c)
        {
            last.1 += 1;
        } else {
            out.push((c, 1));
        }
    }
    out
}

#[inline]
pub(super) fn styles_visually_equal(
    wb_styles: &StyleTable,
    dst_sid: u16,
    src_styles: &StyleTable,
    src_sid: u16,
    same_table: bool,
) -> bool {
    if same_table && dst_sid == src_sid {
        return true;
    }
    if wb_styles.get(dst_sid) != src_styles.get(src_sid)
        || wb_styles.quote_of(dst_sid) != src_styles.quote_of(src_sid)
    {
        return false;
    }
    if same_table {
        wb_styles.theme_of(dst_sid) == wb_styles.theme_of(src_sid)
            && wb_styles.pattern_of(dst_sid) == wb_styles.pattern_of(src_sid)
    } else {
        true
    }
}

/// Resolve destination merge anchor using the post-paste merge list.
fn merge_anchor_in(merges: &[Rect], r: u32, c: u32) -> (u32, u32) {
    merges
        .iter()
        .find(|&&(r1, c1, r2, c2)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
        .map_or((r, c), |&(r1, c1, _, _)| (r1, c1))
}

/// Plan merges for multi-selection paste: rejects partial visible merges and conflicting
/// incoming merges without mutating `sh`.
fn plan_multi_merges(
    sh: &Sheet,
    cuts: &[Rect],
    target: &MultiPasteTarget,
    compact_merges: &[Rect],
    base_tile: (u32, u32),
) -> Result<(Option<(Vec<Rect>, Vec<Rect>)>, Vec<Rect>), MultiPasteBuildError> {
    let mut removed: Vec<Rect> = Vec::new();
    let mut added: Vec<Rect> = target.map_source_merges(compact_merges, base_tile);
    let mut surviving: Vec<Rect> = Vec::with_capacity(sh.merges.len());

    for &m in &sh.merges {
        let mut overlapping = Vec::new();
        for &cut in cuts {
            if rects_overlap(m, cut) {
                overlapping.push(cut);
            }
        }
        if overlapping.is_empty() {
            surviving.push(m);
            continue;
        }
        let uncovered = subtract_cuts(m, &overlapping);
        if uncovered.is_empty() {
            removed.push(m);
            continue;
        }
        // Only allow splitting an existing merge when every uncovered cell is hidden
        // (matching single-rect filtered paste behavior). Any visible uncovered cell
        // means the user selected only part of a merged cell.
        if !uncovered.iter().all(|&u| rect_is_entirely_hidden(sh, u)) {
            return Err(MultiPasteBuildError::PartialMerge);
        }
        removed.push(m);
        for u in uncovered {
            if u.0 < u.2 || u.1 < u.3 {
                added.push(u);
            }
        }
    }

    // Cancel identical entries between `removed` and `added` (matching MergeEdit::between).
    let mut norm_removed = Vec::new();
    let mut remaining_added = added.clone();
    for r in removed {
        if let Some(pos) = remaining_added.iter().position(|&a| a == r) {
            remaining_added.swap_remove(pos);
            surviving.push(r);
        } else {
            norm_removed.push(r);
        }
    }
    let norm_added = remaining_added;

    let mut final_merges = surviving;
    final_merges.extend_from_slice(&norm_added);
    if !rects_are_pairwise_disjoint(&final_merges) {
        return Err(MultiPasteBuildError::MergeConflict);
    }

    let change = if norm_removed.is_empty() && norm_added.is_empty() {
        None
    } else {
        Some((norm_removed, norm_added))
    };
    Ok((change, final_merges))
}

/// Resolved against the original destination. A non-numeric source never
/// becomes content, including on a previously absent destination.
pub(super) struct PasteArithmetic<'a> {
    left: ArithmeticTarget<'a>,
    operand: f64,
}

enum ArithmeticTarget<'a> {
    Number(f64),
    Formula(&'a str),
}

/// A copied value must stay a constant even when its source formula changes.
/// Excel and WPS shorten decimal formula literals to 15 significant digits.
/// Preserve ordinary literals and use exact integer arithmetic for longer ones.
fn push_formula_operand(out: &mut String, value: f64) {
    use std::fmt::Write;

    if !value.is_finite() {
        out.push_str("#NUM!");
        return;
    }
    let start = out.len();
    if value != 0. && !(1e-10..1e17).contains(&value.abs()) {
        write!(out, "{value:E}").unwrap();
    } else {
        write!(out, "{value}").unwrap();
    }
    let literal = &out[start..];
    let mantissa = literal.split_once('E').map_or(literal, |(m, _)| m);
    let digits = mantissa.trim_start_matches(['-', '0', '.']).trim_end_matches('0');
    if digits.len() <= 15 + usize::from(digits.contains('.')) {
        return;
    }
    out.truncate(start);
    let magnitude = value.abs();
    let sign = if value.is_sign_negative() { "-" } else { "" };

    // Keep common fractions readable. Never snap an adjacent float to 1/n.
    let reciprocal = magnitude.recip().round();
    if (1.0..1e15).contains(&reciprocal) && reciprocal.recip() == magnitude {
        write!(out, "({sign}1/{reciprocal})").unwrap();
        return;
    }

    // A finite binary64 is an integer times a power of two. Strip factors
    // of two first, keeping the integer exact even if it needs two literals.
    let bits = magnitude.to_bits();
    let biased = (bits >> 52) as i32;
    let mut integer = (bits & ((1 << 52) - 1)) | (u64::from(biased != 0) << 52);
    let shift = integer.trailing_zeros();
    integer >>= shift;
    let mut power = biased.max(1) - 1023 - 52 + shift as i32;
    write!(out, "({sign}").unwrap();
    if integer < 1_000_000_000_000_000 {
        write!(out, "{integer}").unwrap();
    } else {
        write!(out, "({}*100+{})", integer / 100, integer % 100).unwrap();
    }
    // Avoid an infinite divisor for small normal values.
    if power < -1022 {
        out.push_str("/2^52");
        power += 52;
    }
    if power != 0 {
        let op = if power > 0 { '*' } else { '/' };
        if power.unsigned_abs() < 50 {
            write!(out, "{op}{}", 1_u64 << power.unsigned_abs()).unwrap();
        } else {
            write!(out, "{op}2^{}", power.unsigned_abs()).unwrap();
        }
    }
    out.push(')');
}

impl<'a> PasteArithmetic<'a> {
    pub(super) fn plan(src: &Cell, destination: Option<&'a Cell>) -> Option<Self> {
        let Value::Number(operand) = src.value else { return None };
        let left = if let Some(formula) = destination.and_then(|cell| cell.formula.as_deref()) {
            ArithmeticTarget::Formula(formula)
        } else {
            ArithmeticTarget::Number(match destination.map(|cell| &cell.value) {
                Some(Value::Number(n)) => *n,
                Some(Value::Empty) | None => 0.0,
                _ => return None,
            })
        };
        Some(Self { left, operand })
    }

    fn apply(self, op: u8) -> Result<Cell, MultiPasteBuildError> {
        use sheetcore::formula::ErrKind;
        let b = self.operand;
        let a = match self.left {
            ArithmeticTarget::Formula(original) => {
                let body = original.trim_start_matches('=');
                let symbol = match op { 1 => '+', 2 => '-', 3 => '*', _ => '/' };
                let mut formula = format!("=({body}){symbol}");
                push_formula_operand(&mut formula, b);
                // Excel counts UTF-16 units, including the leading '='. Avoid scanning
                // ordinary formulas and keep rejection inside the read-only plan.
                const LIMIT: usize = 8192;
                if formula.len() > LIMIT && formula.encode_utf16().nth(LIMIT).is_some() {
                    return Err(MultiPasteBuildError::ArithmeticFormulaTooLong);
                }
                return Ok(Cell { value: Value::Empty, formula: Some(formula.into()) });
            }
            ArithmeticTarget::Number(a) => a,
        };
        let value = if !a.is_finite() || !b.is_finite() {
            Value::Error(ErrKind::Num)
        } else if op == 4 && b == 0.0 {
            Value::Error(ErrKind::Div0)
        } else {
            let n = match op { 1 => a + b, 2 => a - b, 3 => a * b, _ => a / b };
            if n.is_finite() { Value::Number(n) } else { Value::Error(ErrKind::Num) }
        };
        Ok(Cell { value, formula: None })
    }
}

/// Resolve operands against the original sheet, before any anchor can clear
/// its spill. A multi-cell CSE owns one expression for the entire rectangle:
/// when the whole rectangle is replaced, operate on its individual results.
/// The common coverage check rejects a missing operand anywhere in it.
pub(super) struct ArithmeticTargets<'a> {
    sheet: &'a Sheet,
    fixed: std::collections::HashSet<CellRef>,
}

impl<'a> ArithmeticTargets<'a> {
    pub(super) fn new(sheet: &'a Sheet) -> Self {
        let fixed = sheet.arrays.iter().filter_map(|&(key, (r1, c1, r2, c2))| {
            (r1 != r2 || c1 != c2).then_some(key)
        }).collect();
        Self { sheet, fixed }
    }

    pub(super) fn result(
        &self, r: u32, c: u32, src: &Cell, op: u8,
    ) -> Result<Option<Cell>, MultiPasteBuildError> {
        if !matches!(src.value, Value::Number(_)) {
            return Ok(None);
        }
        let mut target = self.sheet.get(r, c);
        if let Some(cell) = target.as_mut()
            && let Some(formula) = cell.formula.as_deref()
            // Data tables store the same TABLE formula in every output cell.
            && (self.fixed.contains(&CellRef::new(r, c))
                || sheetcore::formula::is_table_formula(formula))
        {
            if !matches!(cell.value, Value::Number(_)) {
                return Ok(None);
            }
            cell.to_mut().formula = None;
        }
        PasteArithmetic::plan(src, target.as_deref()).map(|plan| plan.apply(op)).transpose()
    }
}

/// Resolve copied comments in source order. A merged destination receives
/// one complete (legacy summary, discussion) pair, even if a previous source
/// had a discussion and the last one only carries a traditional note.
#[derive(Default)]
pub(super) struct CommentTargets<'a> {
    pub(super) merged_inputs: bool,
    cells: BTreeMap<(u32, u32), (Option<&'a Note>, Option<&'a ThreadedComment>)>,
}

impl<'a> CommentTargets<'a> {
    pub(super) fn project(
        &mut self,
        pos: (u32, u32),
        note: Option<&'a Note>,
        thread: Option<&'a ThreadedComment>,
    ) {
        if note.is_some() || thread.is_some() {
            self.merged_inputs |= self.cells.insert(pos, (note, thread)).is_some();
        }
    }

    pub(super) fn into_writes(
        self,
    ) -> impl Iterator<Item = ((u32, u32), Option<Note>, Option<ThreadedComment>)> + 'a {
        self.cells.into_iter().map(|((r, c), (note, thread))| {
            (
                (r, c),
                note.cloned().map(|n| Note { r, c, ..n }),
                thread.cloned().map(|t| ThreadedComment { r, c, ..t }),
            )
        })
    }

    pub(super) fn finish(self, sheet: usize, sh: &Sheet) -> sheetcore::undo::MetaEdit {
        let mut change = sheetcore::undo::MetaEdit {
            sheet,
            ..Default::default()
        };
        for ((r, c), after_note, after_thread) in self.into_writes() {
            let key = CellRef::new(r, c);
            let before_note = sh.notes.get(&key);
            let before_thread = sh.threads.get(&key);
            if before_note == after_note.as_ref() && before_thread == after_thread.as_ref() {
                continue;
            }
            // A thread transition also needs its legacy baseline when the
            // visible text is identical (undo::apply_thread_change).
            if before_note.is_some() || after_note.is_some() {
                change
                    .notes
                    .push(((r, c), before_note.cloned(), after_note));
            }
            if before_thread.is_some() || after_thread.is_some() {
                change
                    .threads
                    .push(((r, c), before_thread.cloned(), after_thread));
            }
        }
        change
    }
}

/// Build an atomic [`SheetPasteIntent`] and exact [`AccessRequirements`] for pasting
/// `source` onto a resolved [`MultiPasteTarget`].
pub(super) fn build_multi_paste(
    wb: &Workbook,
    source: &MultiPasteSource<'_>,
    target: &MultiPasteTarget,
    mut cross_book: Option<&mut CrossBookPasteSession>,
) -> Result<BuiltMultiPaste, MultiPasteBuildError> {
    let si = source.sheet;
    let sh = wb.sheet(si);
    let arithmetic_targets = (source.ps_op != 0).then(|| ArithmeticTargets::new(sh));
    let policy = source.policy;
    let base_h = source.matrix.len() as u32;
    let base_w = source.matrix.iter().map(Vec::len).max().unwrap_or(0) as u32;
    let mut intent = SheetPasteIntent::new(si);
    intent.clear_added_merge_interiors = source.clear_added_merge_interiors;

    let cuts = target.disjoint_physical_rects();
    let blank_cell = Cell::default();

    let scalar = (base_h, base_w) == (1, 1)
        && source.matrix.first().and_then(|row| row.first()).is_some_and(|(c, _)| !c.is_blank());
    // One copied cell spread over a merge that stays in place belongs to its anchor.
    let blank_slave = |rr: u32, cc: u32| {
        scalar
            && !(source.handle_merges && policy.writes_merges())
            && policy.writes_cells()
            && super::is_merge_slave(sh, rr, cc)
    };

    // 1. Plan merges before cells (so partial merges & conflicts fail cleanly before any work).
    // When `skip_blanks && handle_merges`, blank-skipped destination cells must not break or
    // partially intersect existing destination merges; only non-skipped cells (and active source
    // merges whose anchors are non-blank) participate in merge planning.
    let mut active_merge_coords: Vec<(u32, u32)> = Vec::new();
    let (merge_change, final_merges) = if source.handle_merges && policy.writes_merges() {
        if source.skip_blanks {
            let active_compact_merges: Vec<Rect> = source
                .compact_merges
                .iter()
                .copied()
                .filter(|&(mr1, mc1, _, _)| {
                    source
                        .matrix
                        .get(mr1 as usize)
                        .and_then(|row| row.get(mc1 as usize))
                        .is_some_and(|(c, _)| !c.is_blank())
                })
                .collect();
            let mut non_skipped: Vec<(u32, u32)> = Vec::new();
            target.for_each_cell(base_h, base_w, |rr, cc, src_i, src_j| {
                let is_blank = source
                    .matrix
                    .get(src_i as usize)
                    .and_then(|row| row.get(src_j as usize))
                    .map_or(true, |(c, _)| c.is_blank());
                if !is_blank {
                    non_skipped.push((rr, cc));
                }
            });
            if !active_compact_merges.is_empty() {
                for (mr1, mc1, mr2, mc2) in
                    target.map_source_merges(&active_compact_merges, (base_h, base_w))
                {
                    for rr in mr1..=mr2 {
                        for cc in mc1..=mc2 {
                            non_skipped.push((rr, cc));
                            active_merge_coords.push((rr, cc));
                        }
                    }
                }
            }
            non_skipped.sort_unstable();
            non_skipped.dedup();
            let merge_cuts = coords_to_row_bands(&non_skipped);
            plan_multi_merges(
                sh,
                &merge_cuts,
                target,
                &active_compact_merges,
                (base_h, base_w),
            )?
        } else {
            plan_multi_merges(sh, &cuts, target, source.compact_merges, (base_h, base_w))?
        }
    } else {
        if !policy.is_metadata_only() && !sh.merges.is_empty() {
            let active_cuts = if source.skip_blanks && !scalar {
                let mut non_skipped: Vec<(u32, u32)> = Vec::new();
                target.for_each_cell(base_h, base_w, |rr, cc, src_i, src_j| {
                    let is_blank = source
                        .matrix
                        .get(src_i as usize)
                        .and_then(|row| row.get(src_j as usize))
                        .map_or(true, |(c, _)| c.is_blank());
                    if !is_blank {
                        non_skipped.push((rr, cc));
                    }
                });
                non_skipped.sort_unstable();
                non_skipped.dedup();
                std::borrow::Cow::Owned(coords_to_row_bands(&non_skipped))
            } else {
                std::borrow::Cow::Borrowed(cuts.as_slice())
            };
            super::validate_intact_destination_merges(
                sh,
                &active_cuts,
                policy.writes_cells(),
                || {
                    let mut hit_slave = false;
                    if scalar {
                        return false;
                    }
                    target.for_each_cell(base_h, base_w, |rr, cc, src_i, src_j| {
                        if hit_slave {
                            return;
                        }
                        let src_cell = source
                            .matrix
                            .get(src_i as usize)
                            .and_then(|row| row.get(src_j as usize))
                            .map_or(&blank_cell, |(c, _)| c);
                        if src_cell.is_blank() {
                            return;
                        }
                        if let Some((mr1, mc1, _, _)) = sh.merge_at(rr, cc)
                            && (rr, cc) != (mr1, mc1)
                        {
                            hit_slave = true;
                        }
                    });
                    hit_slave
                },
            )
            .map_err(|msg| {
                if msg.contains("部分合并") {
                    MultiPasteBuildError::PartialMerge
                } else {
                    MultiPasteBuildError::MergeSlaveWrite
                }
            })?;
        }
        (None, sh.merges.to_vec())
    };
    let merges_changed = merge_change.is_some();
    intent.merges = merge_change;

    // 2. Prepare fast O(1) lookup tables for internal notes/threads if PasteAll carries them.
    let comments_only = policy.op == TransferOpKind::PasteComments;
    let carry_all_comments = !comments_only
        && policy.writes_comments()
        && source.ps_op == 0
        && !source.transpose
        && !source.skip_blanks;
    let clip_notes_map: HashMap<(u32, u32), &Note> = if carry_all_comments {
        source
            .clip_notes
            .iter()
            .map(|(r, c, n)| ((*r, *c), n))
            .collect()
    } else {
        HashMap::new()
    };
    let clip_threads_map: HashMap<(u32, u32), &ThreadedComment> = if carry_all_comments {
        source
            .clip_threads
            .iter()
            .map(|(r, c, t)| ((*r, *c), t))
            .collect()
    } else {
        HashMap::new()
    };

    let mut comment_targets = CommentTargets::default();
    let mut affects_threads = false;

    if carry_all_comments {
        // Paste All also clears covered comments without an incoming pair.
        // A later nonempty source replaces this pair as a unit.
        for &k in sh.notes.keys() {
            if point_in_sorted_rects(&cuts, k.row, k.col) {
                comment_targets.cells.entry((k.row, k.col)).or_default();
            }
        }
        for &k in sh.threads.keys() {
            if point_in_sorted_rects(&cuts, k.row, k.col) {
                comment_targets.cells.entry((k.row, k.col)).or_default();
                affects_threads = true;
            }
        }
        if !source.clip_threads.is_empty() {
            affects_threads = true;
        }
    }

    // 3. Visit every unique destination cell once.
    let estimated_cells = target.cell_count() as usize;
    let mut target_coords: Vec<(u32, u32)> = Vec::with_capacity(estimated_cells);
    if !policy.is_metadata_only() {
        intent.writes.reserve(estimated_cells);
    }

    let target_sheet_name = sh.name.as_str();
    let mut fill_cache = sheetcore::refs::FillFormulas::default();
    let mut any_style_changed = false;
    let mut any_rich_changed = false;
    let mut any_cell_written = false;
    let mut hidden_comment_anchor_hit = false;
    let mut arithmetic_error = None;
    let mut redirected_comment_anchors: Vec<(u32, u32)> = Vec::new();

    let sheet_protected = sh.protection.is_some();

    target.for_each_cell(base_h, base_w, |rr, cc, src_i, src_j| {
        if arithmetic_error.is_some() {
            return;
        }
        let (src_cell, src_sid) = source
            .matrix
            .get(src_i as usize)
            .and_then(|row| row.get(src_j as usize))
            .map_or((&blank_cell, 0u16), |(c, s)| (c, *s));
        let slave = blank_slave(rr, cc);
        let src_cell = if slave { &blank_cell } else { src_cell };
        if source.skip_blanks && src_cell.is_blank() {
            return;
        }
        target_coords.push((rr, cc));

        if comments_only || carry_all_comments {
            let (src_note, src_thread) = if comments_only {
                let note = source
                    .comments_only_notes
                    .and_then(|g| g.get(src_i as usize))
                    .and_then(|row| row.get(src_j as usize))
                    .and_then(Option::as_ref);
                let thread = source
                    .comments_only_threads
                    .and_then(|g| g.get(src_i as usize))
                    .and_then(|row| row.get(src_j as usize))
                    .and_then(Option::as_ref);
                (note, thread)
            } else {
                (
                    clip_notes_map.get(&(src_i, src_j)).copied(),
                    clip_threads_map.get(&(src_i, src_j)).copied(),
                )
            };
            if src_note.is_some() || src_thread.is_some() {
                let (ar, ac) = merge_anchor_in(&final_merges, rr, cc);
                if sh.hidden_rows.contains(&ar) {
                    hidden_comment_anchor_hit = true;
                    return;
                }
                if (ar, ac) != (rr, cc) {
                    redirected_comment_anchors.push((ar, ac));
                }
                comment_targets.project((ar, ac), src_note, src_thread);
            }
            if comments_only {
                return;
            }
        }

        if policy.is_metadata_only() {
            return;
        }

        let pre_ij = if source.transpose {
            (src_j, src_i)
        } else {
            (src_i, src_j)
        };

        // 3a. Cell value / formula transform.
        let mut cell_write = if policy.writes_cells() {
            if let Some(operands) = &arithmetic_targets {
                match operands.result(rr, cc, src_cell, source.ps_op) {
                    Ok(result) => result,
                    Err(err) => {
                        arithmetic_error = Some(err);
                        return;
                    }
                }
            } else if policy.evaluates_formulas_to_values() && !policy.strips_rich_text() {
                // `ValuesSourceFmt`: flatten formula to value while preserving rich text value.
                Some(Cell {
                    value: src_cell.value.clone(),
                    formula: None,
                })
            } else {
                let mut rewrite_formula = |f: &str| -> String {
                    if let Some(co) = source.coords {
                        let (sr, sc) = co
                            .get(src_i as usize)
                            .and_then(|row| row.get(src_j as usize))
                            .copied()
                            .unwrap_or((rr, cc));
                        let dr = i64::from(rr) - i64::from(sr);
                        let dc = i64::from(cc) - i64::from(sc);
                        if let Some(cb) = cross_book.as_deref_mut() {
                            cb.translate_and_rewrite(
                                f,
                                dr,
                                dc,
                                target_sheet_name,
                                &mut fill_cache,
                            )
                        } else if !f.contains('!') {
                            fill_cache.translate(f, dr, dc)
                        } else {
                            sheetcore::refs::translate(f, dr, dc, target_sheet_name)
                        }
                    } else if source.xmlss_formulas {
                        let a1 = sheetcore::clipboard_xmlss::r1c1_to_a1(f, rr, cc);
                        if let Some(cb) = cross_book.as_deref_mut() {
                            cb.normalize_xmlss_formula(&a1)
                        } else {
                            a1
                        }
                    } else if !source.text.is_some_and(|text| text.plain || text.has_book_candidates())
                        && let Some(cb) = cross_book.as_deref_mut()
                        && sheetcore::xlinks::is_external_formula(f)
                    {
                        cb.normalize_xmlss_formula(f)
                    } else {
                        f.to_string()
                    }
                };
                policy.transform_cell(src_cell, &mut rewrite_formula)
            }
        } else {
            None
        };

        any_cell_written |= cell_write.is_some();
        let text_format = source
            .text
            .filter(|text| source.ps_op == 0 && (text.plain || !policy.writes_styles()))
            .and_then(|text| {
                let current = &wb.styles.get(sh.style_of(rr, cc)).format;
                text.settle(pre_ij.0, pre_ij.1, cell_write.as_mut()?, current)
            });
        let plain_cell = policy.writes_cells() && source.text.is_some_and(|text| text.plain);
        // Plain text copies formulas verbatim. Resolve file names only after
        // the destination format has converted any literal fields to text.
        if source.ps_op == 0
            && let (Some(text), Some(cell)) = (source.text, cell_write.as_mut())
        {
            text.bind_landed_formula(cell, cross_book.as_deref_mut());
        }

        // 3b. Dynamic array declaration flag.
        let dynamic = if policy.writes_cells() {
            if source.ps_op != 0 {
                // Arithmetic wraps the existing formula; keep the target's
                // explicit dynamic declaration, not the operand's declaration.
                (cell_write.as_ref().is_some_and(|cell| cell.formula.is_some())
                    && sh.is_declared_dynamic_formula(rr, cc)).then_some(true)
            } else if !policy.carries_dynamic_declaration() {
                Some(false)
            } else {
                let declared = source.dynamic_anchors.is_some_and(|anchors| {
                    !anchors.is_empty()
                        && source.pre_transpose_tile.0 > 0
                        && source.pre_transpose_tile.1 > 0
                        && anchors.contains(&(
                            pre_ij.0 % source.pre_transpose_tile.0,
                            pre_ij.1 % source.pre_transpose_tile.1,
                        ))
                });
                Some(declared)
            }
        } else {
            None
        };

        // 3c. Style projection (only emit when actually differing from destination effective style).
        let style_write = if let Some(format) = text_format {
            let dst_sid = sh.style_of(rr, cc);
            let mut style = wb.styles.get(dst_sid).clone();
            style.format = format.to_owned();
            Some(PasteStyleWrite::Style {
                style,
                quote_prefix: wb.styles.quote_of(dst_sid),
            })
        } else if policy.writes_styles() && !plain_cell {
            let dst_sid = sh.style_of(rr, cc);
            let dst_style = wb.styles.get(dst_sid);
            let dst_quote = wb.styles.quote_of(dst_sid);
            if policy.op == TransferOpKind::PasteFormats {
                if sheet_protected {
                    let mut st = source.source_styles.get(src_sid).clone();
                    (st.locked, st.hidden) = (dst_style.locked, dst_style.hidden);
                    let q = source.source_styles.quote_of(src_sid);
                    if &st == dst_style && q == dst_quote {
                        None
                    } else if source.styles_already_in_wb
                        && &st == source.source_styles.get(src_sid)
                    {
                        any_style_changed = true;
                        Some(PasteStyleWrite::Id(src_sid))
                    } else {
                        any_style_changed = true;
                        Some(PasteStyleWrite::Style {
                            style: st,
                            quote_prefix: q,
                        })
                    }
                } else if styles_visually_equal(
                    &wb.styles,
                    dst_sid,
                    source.source_styles,
                    src_sid,
                    source.styles_already_in_wb,
                ) {
                    None
                } else if source.styles_already_in_wb {
                    any_style_changed = true;
                    Some(PasteStyleWrite::Id(src_sid))
                } else {
                    any_style_changed = true;
                    Some(PasteStyleWrite::Style {
                        style: source.source_styles.get(src_sid).clone(),
                        quote_prefix: source.source_styles.quote_of(src_sid),
                    })
                }
            } else if policy.strips_style_borders() {
                let mut st: CellStyle = source.source_styles.get(src_sid).clone();
                st.clear_borders();
                if sheet_protected {
                    (st.locked, st.hidden) = (dst_style.locked, dst_style.hidden);
                }
                let q = source.source_styles.quote_of(src_sid);
                if &st == dst_style && q == dst_quote {
                    None
                } else {
                    any_style_changed = true;
                    Some(PasteStyleWrite::Style {
                        style: st,
                        quote_prefix: q,
                    })
                }
            } else if policy.copies_number_format_only() {
                let src_fmt = &source.source_styles.get(src_sid).format;
                if src_fmt == &dst_style.format {
                    None
                } else {
                    let mut st = dst_style.clone();
                    st.format = src_fmt.clone();
                    any_style_changed = true;
                    Some(PasteStyleWrite::Style {
                        style: st,
                        quote_prefix: dst_quote,
                    })
                }
            } else if sheet_protected {
                let mut st = source.source_styles.get(src_sid).clone();
                (st.locked, st.hidden) = (dst_style.locked, dst_style.hidden);
                let q = source.source_styles.quote_of(src_sid);
                if &st == dst_style && q == dst_quote {
                    None
                } else if source.styles_already_in_wb
                    && &st == source.source_styles.get(src_sid)
                {
                    any_style_changed = true;
                    Some(PasteStyleWrite::Id(src_sid))
                } else {
                    any_style_changed = true;
                    Some(PasteStyleWrite::Style {
                        style: st,
                        quote_prefix: q,
                    })
                }
            } else if styles_visually_equal(
                &wb.styles,
                dst_sid,
                source.source_styles,
                src_sid,
                source.styles_already_in_wb,
            ) {
                None
            } else if source.styles_already_in_wb {
                any_style_changed = true;
                Some(PasteStyleWrite::Id(src_sid))
            } else {
                any_style_changed = true;
                Some(PasteStyleWrite::Style {
                    style: source.source_styles.get(src_sid).clone(),
                    quote_prefix: source.source_styles.quote_of(src_sid),
                })
            }
        } else {
            None
        };

        // 3d. Character-level rich text runs.
        let rich = if !policy.writes_cells() || source.ps_op != 0 {
            PasteRichWrite::Preserve
        } else if policy.strips_rich_text() {
            if sh.rich.contains_key(&(rr, cc)) {
                any_rich_changed = true;
            }
            PasteRichWrite::Clear
        } else if let Some(runs_map) = source.copied_runs {
            let src_runs = if slave {
                None
            } else if source.pre_transpose_tile.0 > 0 && source.pre_transpose_tile.1 > 0 {
                runs_map.get(&(
                    pre_ij.0 % source.pre_transpose_tile.0,
                    pre_ij.1 % source.pre_transpose_tile.1,
                ))
            } else {
                None
            };
            if let Some(runs) = src_runs {
                if sh.rich.get(&(rr, cc)) != Some(runs) {
                    any_rich_changed = true;
                }
                PasteRichWrite::Set(runs.clone())
            } else {
                if sh.rich.contains_key(&(rr, cc)) {
                    any_rich_changed = true;
                }
                PasteRichWrite::Clear
            }
        } else {
            if sh.rich.contains_key(&(rr, cc)) {
                any_rich_changed = true;
            }
            PasteRichWrite::Clear
        };

        if cell_write.is_some() || style_write.is_some() || !matches!(rich, PasteRichWrite::Preserve) {
            intent.writes.push(PasteCellWrite {
                row: rr,
                col: cc,
                cell: cell_write,
                dynamic,
                style: style_write,
                rich,
            });
        }
    });

    if let Some(err) = arithmetic_error {
        return Err(err);
    }
    let written_cells = target_coords.len();
    target_coords.sort_unstable();
    target_coords.dedup();

    // 4. Filter note & thread updates to actual changes.
    if comments_only {
        let projected = comment_targets.finish(si, sh);
        affects_threads = !projected.threads.is_empty();
        intent.notes.extend(
            projected
                .notes
                .into_iter()
                .filter_map(|(pos, old, new)| (old != new).then_some((pos, new))),
        );
        intent.threads.extend(
            projected
                .threads
                .into_iter()
                .filter_map(|(pos, old, new)| (old != new).then_some((pos, new))),
        );
    } else if carry_all_comments {
        for ((ar, ac), note, thread) in comment_targets.into_writes() {
            let k = CellRef::new(ar, ac);
            if sh.notes.get(&k) != note.as_ref() {
                intent.notes.push(((ar, ac), note));
            }
            if sh.threads.get(&k) != thread.as_ref() {
                intent.threads.push(((ar, ac), thread));
            }
        }
    }

    // 5. Conditional formatting & data validation (respecting skip_blanks mask).
    let mask_bands = (source.skip_blanks
        && (source.clip_cf.is_some() || source.clip_dv.is_some()))
    .then(|| coords_to_row_bands(&target_coords));
    let mask_ref = mask_bands.as_deref();

    let carry_cf = if policy.writes_conditional_format()
        && let Some(clip_cf) = source.clip_cf
        && clip_cf.touches_multi(
            &sh.cf,
            target,
            source.pre_transpose_tile,
            source.transpose,
            mask_ref,
        )
    {
        let next_cf = clip_cf.bound(cross_book.as_deref_mut()).build_pasted_multi(
            &sh.cf,
            target_sheet_name,
            target,
            source.pre_transpose_tile,
            source.transpose,
            mask_ref,
        );
        if next_cf != sh.cf {
            intent.cf = Some(next_cf);
        }
        true
    } else {
        false
    };

    let carry_dv = if policy.writes_data_validation()
        && let Some(clip_dv) = source.clip_dv
        && clip_dv.touches_multi(
            &sh.dv,
            target,
            source.pre_transpose_tile,
            source.transpose,
            mask_ref,
        )
    {
        let next_dv = clip_dv.bound(cross_book.as_deref_mut()).build_pasted_multi(
            &sh.dv,
            target_sheet_name,
            target,
            source.pre_transpose_tile,
            source.transpose,
            mask_ref,
        );
        if next_dv != sh.dv {
            intent.dv = Some(next_dv);
        }
        true
    } else {
        false
    };

    // 6. Optional column widths (`PasteMode::ColWidths`).
    let mut touched_cols = Vec::new();
    if !source.src_col_widths.is_empty() && base_w > 0 {
        let default_w = sh.cols.default_size();
        for (col, src_j) in target.col_source_offsets(base_w) {
            let Some(&width) = source.src_col_widths.get(src_j as usize) else {
                continue;
            };
            if !width.is_finite() || width < 0.0 {
                continue;
            }
            let new_w = if (width - default_w).abs() < 0.01 {
                default_w
            } else {
                width
            };
            if sh.cols.size(col) != new_w {
                intent.col_widths.push((col, new_w));
                touched_cols.push(col);
            }
        }
    }
    touched_cols.sort_unstable();
    touched_cols.dedup();
    let touched_col_runs = cols_to_runs(&touched_cols);

    // 7. Build exact `AccessRequirements` (content vs format permissions independent).
    if hidden_comment_anchor_hit {
        return Err(MultiPasteBuildError::HiddenMergeAnchor);
    }
    if merges_changed && !active_merge_coords.is_empty() {
        target_coords.extend(active_merge_coords);
    }
    if !redirected_comment_anchors.is_empty() {
        target_coords.extend(redirected_comment_anchors);
    }
    if !target_coords.is_empty() {
        target_coords.sort_unstable();
        target_coords.dedup();
    }
    let mut req = AccessRequirements::for_sheet(si);
    let arithmetic = source.ps_op != 0 && policy.writes_cells() && !merges_changed;
    if arithmetic {
        // Skip-blank CF/DV masks refer to all source positions. Only actual
        // content participates in fixed-array coverage and locked-cell checks.
        if carry_cf || carry_dv {
            req.format_cell_coords = target_coords;
        } else {
            target_coords.clear();
            req.content_cells = target_coords;
        }
        for w in &intent.writes {
            if w.cell.is_some() {
                req.content_cells.push((w.row, w.col));
            } else if w.style.is_some() && !carry_cf && !carry_dv {
                req.format_cell_coords.push((w.row, w.col));
            }
        }
        if any_style_changed {
            req = req.with_format_cells();
        }
    } else if policy.op == TransferOpKind::PasteFormats {
        req.format_cell_coords = target_coords;
    } else if any_cell_written || policy.writes_cells() || policy.is_metadata_only() {
        req.content_cells = target_coords;
        if any_style_changed || any_rich_changed || merges_changed {
            req = req.with_format_cells();
        }
    }
    if !intent.col_widths.is_empty() {
        req = req.with_format_cols();
    }
    if policy.op == TransferOpKind::PasteComments
        || !intent.notes.is_empty()
        || !intent.threads.is_empty()
    {
        req = req.with_edit_objects();
    }

    let written_cells = if arithmetic && !carry_cf && !carry_dv {
        intent.writes.len()
    } else {
        written_cells
    };
    Ok(BuiltMultiPaste {
        intent,
        req,
        carry_cf,
        carry_dv,
        affects_threads,
        touched_col_runs,
        written_cells,
    })
}

/// Pure helper to build a `SheetPasteIntent` for Paste Column Widths (`ps_kind == 5`) on a
/// multi-selection (updates every unique touched column across all selected rects).
pub(super) fn build_multi_col_widths_paste(
    wb: &Workbook,
    sheet: usize,
    target: &MultiPasteTarget,
    widths: &[f32],
) -> (SheetPasteIntent, AccessRequirements, Vec<(u32, u32)>, usize) {
    let sh = wb.sheet(sheet);
    let default_w = sh.cols.default_size();
    let base_w = widths.len() as u32;
    let mut intent = SheetPasteIntent::new(sheet);
    let mut cols = Vec::new();
    for (col, src_j) in target.col_source_offsets(base_w) {
        let Some(&width) = widths.get(src_j as usize) else {
            continue;
        };
        if !width.is_finite() || width < 0.0 {
            continue;
        }
        let new_w = if (width - default_w).abs() < 0.01 {
            default_w
        } else {
            width
        };
        cols.push(col);
        if sh.cols.size(col) != new_w {
            intent.col_widths.push((col, new_w));
        }
    }
    cols.sort_unstable();
    cols.dedup();
    let col_count = cols.len();
    let touched_col_runs = cols_to_runs(&cols);
    let req = AccessRequirements::for_sheet(sheet).with_format_cols();
    (intent, req, touched_col_runs, col_count)
}
