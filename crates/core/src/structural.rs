//! 插入 / 删除行列：整行整列搬移，并同步调整合并、批注、条件格式、数据验证、冻结、筛选。
//!
//! 分页列式存储仅搬移插删位置之后的格子，未受影响的列页仍可与撤销快照共享。
//!
//! 工作簿级入口同时改写本表、跨表公式和名称引用。

use crate::model::{Cell, CellRef, Sheet};
use crate::refs::MappedShift;
mod inserted_borders;
pub(crate) use inserted_borders::InsertedBorders;
use std::collections::HashSet;

/// 当插入/删除行列时，同步重写指向 `target_sheet` 的内部超链接目标（如 `Sheet1!B5`、`#Sheet1!$A$1:$C$3`、`B5`）。
fn shift_internal_link_location(
    loc: &str,
    target_sheet: &str,
    allow_unqualified: bool,
    shift: &MappedShift,
    rows: bool,
) -> Option<String> {
    let trimmed = loc.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (hash_prefix, rest) = if let Some(r) = trimmed.strip_prefix('#') {
        ("#", r)
    } else {
        ("", trimmed)
    };
    let (sheet_prefix, range_part) = if let Some((sh, rg)) = rest.rsplit_once('!') {
        let trimmed_sh = sh.trim();
        let unquoted = match trimmed_sh
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
        {
            Some(inner) => inner.replace("''", "'"),
            None => trimmed_sh.to_owned(),
        };
        if !unquoted.eq_ignore_ascii_case(target_sheet) {
            return None;
        }
        (Some(sh), rg.trim())
    } else if allow_unqualified {
        (None, rest.trim())
    } else {
        return None;
    };
    let parse_token = |tok: &str| -> Option<(u32, u32, bool, bool)> {
        let mut s = tok.trim();
        let col_abs = s.starts_with('$');
        if col_abs {
            s = &s[1..];
        }
        let col_end = s.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
        if !(1..=3).contains(&col_end) {
            return None;
        }
        let col_str = &s[..col_end];
        let mut r_part = &s[col_end..];
        let row_abs = r_part.starts_with('$');
        if row_abs {
            r_part = &r_part[1..];
        }
        if r_part.is_empty() || !r_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (r, c) = crate::sparse::parse_ref(&format!("{col_str}{r_part}"))?;
        Some((r, c, col_abs, row_abs))
    };
    let fmt_token = |r: u32, c: u32, col_abs: bool, row_abs: bool| -> String {
        let mut out = String::new();
        if col_abs {
            out.push('$');
        }
        out.push_str(&crate::model::col_label(c));
        if row_abs {
            out.push('$');
        }
        out.push_str(&(r + 1).to_string());
        out
    };
    let mapped = if let Some((a, b)) = range_part.split_once(':') {
        let (r1, c1, ca1, ra1) = parse_token(a)?;
        let (r2, c2, ca2, ra2) = parse_token(b)?;
        let (nr1, nc1, nr2, nc2) = if rows {
            let (nr1, nr2) = shift.map_range_bounded(r1.min(r2), r1.max(r2))?;
            (nr1, c1.min(c2), nr2, c1.max(c2))
        } else {
            let (nc1, nc2) = shift.map_range_bounded(c1.min(c2), c1.max(c2))?;
            (r1.min(r2), nc1, r1.max(r2), nc2)
        };
        format!(
            "{}:{}",
            fmt_token(nr1, nc1, ca1, ra1),
            fmt_token(nr2, nc2, ca2, ra2)
        )
    } else {
        let (r, c, col_abs, row_abs) = parse_token(range_part)?;
        let (nr, nc) = if rows {
            (shift.map_bounded(r)?, c)
        } else {
            (r, shift.map_bounded(c)?)
        };
        fmt_token(nr, nc, col_abs, row_abs)
    };
    Some(match sheet_prefix {
        Some(sh) => format!("{hash_prefix}{sh}!{mapped}"),
        None => format!("{hash_prefix}{mapped}"),
    })
}

/// 结构性改动
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Structural {
    InsertRows { at: u32, n: u32 },
    DeleteRows { at: u32, n: u32 },
    InsertCols { at: u32, n: u32 },
    DeleteCols { at: u32, n: u32 },
}

impl Structural {
    pub(crate) fn reference_shift(&self) -> crate::refs::Shift {
        use crate::refs::Axis::{Row, Col};
        let (axis, at, n, delete) = match *self {
            Self::InsertRows { at, n } => (Row, at, n, false),
            Self::DeleteRows { at, n } => (Row, at, n, true),
            Self::InsertCols { at, n } => (Col, at, n, false),
            Self::DeleteCols { at, n } => (Col, at, n, true),
        };
        crate::refs::Shift { axis, at, n, delete, ..Default::default() }
    }

    pub fn label(&self) -> String {
        match self {
            Structural::InsertRows { at, n } => format!("插入 {n} 行（第 {} 行）", at + 1),
            Structural::DeleteRows { at, n } => format!("删除 {n} 行（第 {} 行起）", at + 1),
            Structural::InsertCols { at, n } => format!("插入 {n} 列（第 {} 列）", crate::model::col_label(*at)),
            Structural::DeleteCols { at, n } => format!("删除 {n} 列（第 {} 列起）", crate::model::col_label(*at)),
        }
    }

    /// Shift a single merge rectangle `(r1, c1, r2, c2)` identically to `Sheet::apply_structural`.
    /// Returns `None` if the merge collapses to a single cell or is completely deleted.
    pub fn shift_merge_rect(&self, (r1, c1, r2, c2): (u32, u32, u32, u32)) -> Option<(u32, u32, u32, u32)> {
        let shift = self.reference_shift();
        let mapped = MappedShift { shift: &shift, insertions: &[] };
        match self {
            Structural::InsertRows { .. } => {
                let (nr1, nr2) = mapped.map_range_bounded(r1, r2)?;
                Some((nr1, c1, nr2, c2))
            }
            Structural::DeleteRows { .. } => {
                let (a, b) = mapped.map_range_bounded(r1, r2)?;
                (b > a || c2 > c1).then_some((a, c1, b, c2))
            }
            Structural::InsertCols { .. } => {
                let (nc1, nc2) = mapped.map_range_bounded(c1, c2)?;
                Some((r1, nc1, r2, nc2))
            }
            Structural::DeleteCols { .. } => {
                let (a, b) = mapped.map_range_bounded(c1, c2)?;
                (r2 > r1 || b > a).then_some((r1, a, r2, b))
            }
        }
    }
}

fn shift_axis(v: u32, at: u32, n: u32, del: bool, limit: u32) -> Option<u32> {
    if v >= limit {
        return None;
    }
    if del {
        if v < at {
            Some(v)
        } else if v < at.saturating_add(n) {
            None // 被删掉
        } else {
            Some(v - n)
        }
    } else if v >= at {
        v.checked_add(n).filter(|&nv| nv < limit)
    } else {
        Some(v)
    }
}

struct FillColumn<'a> {
    source: u32,
    data_start: u32,
    between: bool,
    col: u32,
    declared: Option<&'a str>,
}

/// 行插入到表格数据区时，从相邻数据行复制计算列公式。
pub(crate) struct TableRowFill {
    between_data_rows: bool,
    pub(crate) row: u32,
    pub(crate) col: u32,
    pub(crate) formula: std::sync::Arc<str>,
    pub(crate) style: Option<u16>,
}

/// Conservative O(formula.len()) pre-filter: returns `false` ONLY when it is guaranteed
/// that `crate::refs::rewrite_mapped(formula, shift)` will return `formula` verbatim.
/// Any lowercase letters, leading zeros, reversed ranges, `translate`, or coordinates `>= min_at`
/// conservatively return `true` so no reference (including cross-sheet, whole-row/col, `$`) is missed.
fn formula_may_be_affected(formula: &str, shift: &MappedShift) -> bool {
    if shift.translate.is_some() {
        return true;
    }
    let min_at = if shift.insertions.is_empty() {
        shift.at
    } else {
        shift.insertions.iter().copied().min().unwrap_or(shift.at)
    };
    crate::transform::formula_may_be_affected_from(formula, shift.axis, min_at)
}

impl Sheet {
    /// 把所有公式里的引用按 shift 改写（含条件格式、数据验证里的公式）
    pub fn rewrite_references(&mut self, shift: &crate::refs::Shift) {
        self.rewrite_mapped_references(&MappedShift { shift, insertions: &[] });
    }

    fn rewrite_mapped_references(&mut self, shift: &MappedShift) {
        let foreign_sheet = (shift.translate.is_none()
            && !shift.own_sheet.eq_ignore_ascii_case(&shift.target_sheet))
        .then_some(shift.target_sheet.as_str());
        let changed = self
            .cells_mut()
            .rewrite_formulas_mapped_shift(foreign_sheet, shift, false);
        self.edited |= changed;
        for blk in self.cf.blocks.iter_mut() {
            for rule in blk.rules.iter_mut() {
                if rule
                    .kind
                    .rewrite_formulas(|f| crate::refs::rewrite_mapped(f, shift))
                {
                    self.cf_dirty = true;
                }
            }
        }
        for dv in self.dv.iter_mut() {
            let (f1, f2) = (crate::refs::rewrite_mapped(&dv.f1, shift), crate::refs::rewrite_mapped(&dv.f2, shift));
            self.dv_dirty |= dv.f1 != f1 || dv.f2 != f2;
            (dv.f1, dv.f2) = (f1, f2);
        }
        for tb in self.textboxes.iter_mut() {
            if tb.rewrite_textlink(|r| crate::refs::rewrite_mapped(r, shift)) {
                self.textboxes_dirty = true;
            }
        }
    }

    /// 只搬结构（合并/条件格式/数据验证/冻结/行列尺寸），不动格子。
    /// 加入房间时用：格子由宿主的快照给出（已经是新坐标），
    /// 再按历史搬一次就会搬两遍。
    pub fn apply_structural_structure_only(&mut self, op: &Structural) {
        self.apply_structural_structure_only_inner(op, false);
    }

    fn apply_structural_structure_only_inner(&mut self, op: &Structural, rebase_pre: bool) {
        let shift = op.reference_shift();
        let shift = MappedShift { shift: &shift, insertions: &[] };
        let orphans = self.shift_array_and_hyperlink_ranges(&shift);
        self.clear_orphan_spill_tails(&orphans);
        match op {
            Structural::InsertRows { at, n } => {
                let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
                self.merges = self
                    .merges
                    .iter()
                    .filter_map(|&(r1, c1, r2, c2)| {
                        let (nr1, nr2) = shift.map_range_bounded(r1, r2)?;
                        Some((nr1, c1, nr2, c2))
                    })
                    .collect();
                self.shift_notes(&shift);
                self.shift_cf_with_rebase(&shift, rebase_pre);
                self.shift_dv_with_rebase(&shift, rebase_pre);
                self.shift_sparklines(&shift);
                if let Some((r, c)) = self.freeze {
                    let nr = if r > *at {
                        r.saturating_add(*n).min(crate::sync::MAX_ROWS - 1)
                    } else {
                        r
                    };
                    self.freeze = Some((nr, c));
                }
                self.layout_dirty |= self.rows.shift_axis_bounded(*at, *n, false, crate::sync::MAX_ROWS);
                self.shift_filter(&shift);
                self.extend_table_dv_for_row_insert(*at, *n);
                self.adjust_tables_for_row_insert(*at, *n);
                self.shift_objects_and_page(&shift);
                self.shift_axis_metadata(&shift);
                self.shift_pictures_after_axis_shift(&shift, &pre_pic_sizes);
            }
            Structural::DeleteRows { at, n } => {
                let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
                self.merges = self
                    .merges
                    .iter()
                    .filter_map(|&(r1, c1, r2, c2)| {
                        let (a, b) = shift.map_range_bounded(r1, r2)?;
                        (b > a || c2 > c1).then_some((a, c1, b, c2))
                    })
                    .collect();
                self.shift_notes(&shift);
                self.shift_cf_with_rebase(&shift, rebase_pre);
                self.shift_dv_with_rebase(&shift, rebase_pre);
                self.shift_sparklines(&shift);
                if let Some((fr, fc)) = self.freeze {
                    let nf = if fr >= at.saturating_add(*n) { fr - *n } else { (*at).min(fr) };
                    self.freeze = Some((nf, fc));
                }
                self.layout_dirty |= self.rows.shift_axis_bounded(*at, *n, true, crate::sync::MAX_ROWS);
                self.shift_filter(&shift);
                self.shift_tables(&shift);
                self.shift_objects_and_page(&shift);
                self.shift_axis_metadata(&shift);
                self.shift_pictures_after_axis_shift(&shift, &pre_pic_sizes);
            }
            Structural::InsertCols { at, n } => {
                let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
                self.merges = self
                    .merges
                    .iter()
                    .filter_map(|&(r1, c1, r2, c2)| {
                        let (nc1, nc2) = shift.map_range_bounded(c1, c2)?;
                        Some((r1, nc1, r2, nc2))
                    })
                    .collect();
                self.shift_notes(&shift);
                self.shift_cf_with_rebase(&shift, rebase_pre);
                self.shift_dv_with_rebase(&shift, rebase_pre);
                self.shift_sparklines(&shift);
                if let Some((fr, fc)) = self.freeze {
                    if fc > *at {
                        self.freeze = Some((fr, fc.saturating_add(*n).min(crate::sync::MAX_COLS - 1)));
                    }
                }
                self.layout_dirty |= self.cols.shift_axis_bounded(*at, *n, false, crate::sync::MAX_COLS);
                self.shift_filter(&shift);
                self.shift_tables(&shift);
                self.shift_objects_and_page(&shift);
                self.shift_axis_metadata(&shift);
                self.shift_pictures_after_axis_shift(&shift, &pre_pic_sizes);
            }
            Structural::DeleteCols { at, n } => {
                let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
                self.merges = self
                    .merges
                    .iter()
                    .filter_map(|&(r1, c1, r2, c2)| {
                        let (a, b) = shift.map_range_bounded(c1, c2)?;
                        (r2 > r1 || b > a).then_some((r1, a, r2, b))
                    })
                    .collect();
                self.shift_notes(&shift);
                self.shift_cf_with_rebase(&shift, rebase_pre);
                self.shift_dv_with_rebase(&shift, rebase_pre);
                self.shift_sparklines(&shift);
                if let Some((fr, fc)) = self.freeze {
                    let nf = if fc >= at.saturating_add(*n) { fc - *n } else { (*at).min(fc) };
                    self.freeze = Some((fr, nf));
                }
                self.layout_dirty |= self.cols.shift_axis_bounded(*at, *n, true, crate::sync::MAX_COLS);
                self.shift_filter(&shift);
                self.shift_tables(&shift);
                self.shift_objects_and_page(&shift);
                self.shift_axis_metadata(&shift);
                self.shift_pictures_after_axis_shift(&shift, &pre_pic_sizes);
            }
        }
        self.merges_dirty = true;
        self.freeze_dirty = true;
    }

    /// 应用一次结构性改动
    pub fn apply_structural(&mut self, op: &Structural) {
        self.apply_structural_with_rebase(op, false);
    }

    fn apply_structural_with_rebase(&mut self, op: &Structural, rebase_pre: bool) {
        match op {
            Structural::InsertRows { at, n } => self.insert_rows_inner(*at, *n, true, rebase_pre),
            Structural::DeleteRows { at, n } => self.delete_rows_inner(*at, *n, true, rebase_pre),
            Structural::InsertCols { at, n } => self.insert_cols_inner(*at, *n, true, rebase_pre),
            Structural::DeleteCols { at, n } => self.delete_cols_inner(*at, *n, true, rebase_pre),
        }
    }

    /// 数组元数据与单元格使用同一坐标变换。旧溢出尾格仍需登记，
    /// 后续重算才能清除它们，而不会把它们误当成用户输入的阻塞项。
    /// 返回已映射到新坐标系的断尾溢出矩形，必须在单元格坐标搬移完成后再清理。
    fn shift_array_and_hyperlink_ranges(&mut self, shift: &MappedShift) -> Vec<(u32, u32, u32, u32)> {
        if shift.n != 0 { self.coordinates_shifted(); }
        let rows = shift.axis == crate::refs::Axis::Row;
        if shift.n == 0 { return Vec::new(); }
        let mut orphan_tails: Vec<(u32, u32, u32, u32)> = Vec::new();
        let min_at = if shift.insertions.is_empty() {
            shift.at
        } else {
            shift.insertions.first().copied().unwrap_or(shift.at)
        };
        if !self.declared_dynamic_formulas.is_empty() {
            self.declared_dynamic_formulas = self.declared_dynamic_formulas.iter().filter_map(|k| {
                if rows { Some(CellRef::new(shift.map_bounded(k.row)?, k.col)) }
                else { Some(CellRef::new(k.row, shift.map_bounded(k.col)?)) }
            }).collect();
        }
        if !self.arrays.is_empty() {
            // 刚从 OOXML 读入、尚未重算时，CSE 尾格还没有 spilled 标记。
            // 先登记旧范围；即使本次删掉了锚点，剩余的缓存尾格也能被清理。
            for &(anchor, (r1, c1, r2, c2)) in &self.arrays {
                let end_coord = if rows { r2 } else { c2 };
                if end_coord < min_at {
                    continue;
                }
                let area = u64::from(r2.saturating_sub(r1) + 1) * u64::from(c2.saturating_sub(c1) + 1);
                if area <= 4096 {
                    for r in r1..=r2 {
                        for c in c1..=c2 {
                            let key = CellRef::new(r, c);
                            if key != anchor && self.get_view(r, c).is_none_or(|cell| cell.formula().is_none()) {
                                self.spilled.insert(key);
                            }
                        }
                    }
                } else {
                    let keys: Vec<CellRef> = self
                        .iter_rect_views((r1, c1, r2, c2))
                        .filter_map(|(k, v)| (k != anchor && v.formula().is_none()).then_some(k))
                        .collect();
                    for key in keys {
                        self.spilled.insert(key);
                    }
                }
            }
        }
        if !self.spilled.is_empty()
            && self
                .spilled
                .iter()
                .any(|k| (if rows { k.row } else { k.col }) >= min_at)
        {
            self.spilled = self
                .spilled
                .iter()
                .filter_map(|key| {
                    let (r, c) = if rows {
                        (shift.map_bounded(key.row)?, key.col)
                    } else {
                        (key.row, shift.map_bounded(key.col)?)
                    };
                    Some(CellRef::new(r, c))
                })
                .collect();
        }
        if !self.spill_shapes.is_empty()
            && self.spill_shapes.iter().any(|(k, &(h, w))| {
                let end = if rows {
                    k.row.saturating_add(h.saturating_sub(1))
                } else {
                    k.col.saturating_add(w.saturating_sub(1))
                };
                end >= min_at
            })
        {
            let mut next_shapes = crate::model::CellMetadata::default();
            for (&anchor, &(h, w)) in &self.spill_shapes {
                let mapped_anchor = if rows {
                    shift.map_bounded(anchor.row).map(|r| CellRef::new(r, anchor.col))
                } else {
                    shift.map_bounded(anchor.col).map(|c| CellRef::new(anchor.row, c))
                };
                let Some(new_anchor) = mapped_anchor else {
                    if h > 0 && w > 0 {
                        let (r1, c1) = (anchor.row, anchor.col);
                        let (r2, c2) = (
                            r1.saturating_add(h.saturating_sub(1)),
                            c1.saturating_add(w.saturating_sub(1)),
                        );
                        if rows {
                            if let Some((nr1, nr2)) = shift.map_range_bounded(r1, r2) {
                                orphan_tails.push((nr1, c1, nr2, c2));
                            }
                        } else if let Some((nc1, nc2)) = shift.map_range_bounded(c1, c2) {
                            orphan_tails.push((r1, nc1, r2, nc2));
                        }
                    }
                    continue;
                };
                if h == 0 || w == 0 {
                    next_shapes.insert(new_anchor, (0, 0));
                    continue;
                }
                let span_intact = if rows {
                    let end = anchor.row.saturating_add(h.saturating_sub(1));
                    shift
                        .map_range_bounded(anchor.row, end)
                        .is_some_and(|(nr1, nr2)| nr1 == new_anchor.row && nr2 - nr1 + 1 == h)
                } else {
                    let end = anchor.col.saturating_add(w.saturating_sub(1));
                    shift
                        .map_range_bounded(anchor.col, end)
                        .is_some_and(|(nc1, nc2)| nc1 == new_anchor.col && nc2 - nc1 + 1 == w)
                };
                if span_intact {
                    next_shapes.insert(new_anchor, (h, w));
                } else {
                    // Spill interior was split or truncated; clear surviving tails and mark for recalc.
                    let (r1, c1) = (anchor.row, anchor.col);
                    let (r2, c2) = (
                        r1.saturating_add(h.saturating_sub(1)),
                        c1.saturating_add(w.saturating_sub(1)),
                    );
                    if rows {
                        if let Some((nr1, nr2)) = shift.map_range_bounded(r1, r2) {
                            orphan_tails.push((nr1, c1, nr2, c2));
                        }
                    } else if let Some((nc1, nc2)) = shift.map_range_bounded(c1, c2) {
                        orphan_tails.push((r1, nc1, r2, nc2));
                    }
                    next_shapes.insert(new_anchor, (0, 0));
                }
            }
            self.spill_shapes = next_shapes;
        }
        if !self.hyperlinks.is_empty() {
            let own_name = self.name.clone();
            let need_shift_keys = self.hyperlinks.iter().any(|(&(r, c), link)| {
                let end = if rows {
                    r.saturating_add(link.span.0)
                } else {
                    c.saturating_add(link.span.1)
                };
                end >= min_at
            });
            let need_shift_locs = self
                .hyperlinks
                .values()
                .any(|link| !link.external && link.target.is_empty() && !link.location.is_empty());
            if need_shift_keys || need_shift_locs {
                let old = std::mem::take(&mut self.hyperlinks);
                let mut next = std::collections::HashMap::with_capacity(old.len());
                for ((r, c), mut link) in old {
                    if !link.external && link.target.is_empty() && !link.location.is_empty() {
                        if let Some(updated_loc) =
                            shift_internal_link_location(&link.location, &own_name, true, shift, rows)
                        {
                            if updated_loc != link.location {
                                link.location = updated_loc;
                                self.hyperlinks_dirty = true;
                            }
                        }
                    }
                    let (start, span) = if rows { (r, link.span.0) } else { (c, link.span.1) };
                    let end = start.saturating_add(span);
                    let moved = shift.map_range_bounded(start, end);
                    self.hyperlinks_dirty |= moved != Some((start, end));
                    let Some((first, last)) = moved else { continue };
                    let anchor = if rows {
                        link.span.0 = last - first;
                        (first, c)
                    } else {
                        link.span.1 = last - first;
                        (r, first)
                    };
                    next.insert(anchor, link);
                }
                self.hyperlinks = next.into();
            }
        }
        if !self.arrays.is_empty() {
            self.arrays = self
                .arrays
                .iter()
                .filter_map(|&(anchor, (r1, c1, r2, c2))| {
                    if rows {
                        let row = shift.map_bounded(anchor.row)?;
                        let (r1, r2) = shift.map_range_bounded(r1, r2)?;
                        Some((CellRef::new(row, anchor.col), (r1, c1, r2, c2)))
                    } else {
                        let col = shift.map_bounded(anchor.col)?;
                        let (c1, c2) = shift.map_range_bounded(c1, c2)?;
                        Some((CellRef::new(anchor.row, col), (r1, c1, r2, c2)))
                    }
                })
                .collect();
        }
        orphan_tails
    }

    /// 清理被结构性插删切断或失去锚点的旧溢出尾格（必须在单元格完成坐标搬移后调用）。
    fn clear_orphan_spill_tails(&mut self, orphan_tails: &[(u32, u32, u32, u32)]) {
        if orphan_tails.is_empty() || self.spilled.is_empty() {
            return;
        }
        for &(r1, c1, r2, c2) in orphan_tails {
            let area = u64::from(r2.saturating_sub(r1) + 1) * u64::from(c2.saturating_sub(c1) + 1);
            if area <= (self.spilled.len() as u64).saturating_mul(4) {
                for r in r1..=r2 {
                    for c in c1..=c2 {
                        let k = CellRef::new(r, c);
                        if self.spilled.remove_if_present(&k) {
                            self.remove(r, c);
                        }
                    }
                }
            } else {
                let to_clear: Vec<CellRef> = self
                    .spilled
                    .iter()
                    .copied()
                    .filter(|k| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
                    .collect();
                for k in to_clear {
                    if self.spilled.remove_if_present(&k) {
                        self.remove(k.row, k.col);
                    }
                }
            }
        }
    }

    fn shift_row_cells_and_ranges(&mut self, shift: &MappedShift, move_cells: bool) {
        let remapped = move_cells.then(|| self.prepare_row_remap(shift.at, |row| shift.map_bounded(row)));
        // Spill tails must be identified in the old cell coordinates.
        let orphans = self.shift_array_and_hyperlink_ranges(shift);
        if let Some(remapped) = remapped {
            remapped.apply(self);
        }
        self.clear_orphan_spill_tails(&orphans);
    }

    fn shift_column_cells(&mut self, at: u32, n: u32, delete: bool) {
        self.remap_cell_axis(false, at, |col| shift_axis(col, at, n, delete, crate::sync::MAX_COLS));
    }

    /// 把 [from, from+n) 这段整行移动到 `to`（`to` 是「删掉源行之后」的插入位置，
    /// 也就是拖放时画出的那条插入线的位置）。
    pub fn move_rows(&mut self, from: u32, n: u32, to: u32) {
        let Some(mv) = crate::refs::AxisMove::from_drop(crate::refs::Axis::Row, from, n, to) else {
            return;
        };
        self.move_axis_inner(mv, true);
    }

    /// 列版本的移动，语义同 `move_rows`
    pub fn move_cols(&mut self, from: u32, n: u32, to: u32) {
        let Some(mv) = crate::refs::AxisMove::from_drop(crate::refs::Axis::Col, from, n, to) else {
            return;
        };
        self.move_axis_inner(mv, true);
    }

    /// Single-pass lossless axis block permutation (`[from, from+n) -> [at, at+n)`)
    /// covering every coordinate-bearing field on `Sheet` without destructive
    /// delete+insert passes.
    pub(crate) fn move_axis_inner(&mut self, mv: crate::refs::AxisMove, rewrite_own_refs: bool) {
        let (axis, from, n, at) = (mv.axis, mv.from, mv.n, mv.at);
        if n == 0 || from == at {
            return;
        }
        self.separate_table_filter();
        let rows = axis == crate::refs::Axis::Row;
        let lo = from.min(at);
        let hi = (from + n).max(at + n);
        let limit = if rows {
            crate::sync::MAX_ROWS
        } else {
            crate::sync::MAX_COLS
        };
        let perm = |v: u32| crate::refs::permute_index(v, from, n, at);
        let transform = crate::transform::CoordTransform::from_raw_axis_move(0, mv);
        let del_sh = (if rows {
            Structural::DeleteRows { at: from, n }
        } else {
            Structural::DeleteCols { at: from, n }
        })
        .reference_shift();
        let ins_sh = (if rows {
            Structural::InsertRows { at, n }
        } else {
            Structural::InsertCols { at, n }
        })
        .reference_shift();
        let del_ms = MappedShift { shift: &del_sh, insertions: &[] };
        let ins_ms = MappedShift { shift: &ins_sh, insertions: &[] };
        let map_anchor_fallback = |v: u32| -> u32 {
            let after_del = del_ms.map(v).unwrap_or(from);
            ins_ms.map(after_del).unwrap_or(after_del)
        };

        self.coordinates_shifted();

        // 1. Pre-register legacy CSE array tails and permute spilled / spill_shapes / arrays.
        if !self.declared_dynamic_formulas.is_empty() {
            self.declared_dynamic_formulas = self.declared_dynamic_formulas.iter().map(|k| {
                if rows { CellRef::new(perm(k.row), k.col) }
                else { CellRef::new(k.row, perm(k.col)) }
            }).collect();
        }
        let mut orphan_tails: Vec<(u32, u32, u32, u32)> = Vec::new();
        if !self.arrays.is_empty() {
            for &(anchor, (r1, c1, r2, c2)) in &self.arrays {
                let (a, b) = if rows { (r1, r2) } else { (c1, c2) };
                if b < lo || a >= hi {
                    continue;
                }
                let area = u64::from(r2.saturating_sub(r1) + 1) * u64::from(c2.saturating_sub(c1) + 1);
                if area <= 4096 {
                    for r in r1..=r2 {
                        for c in c1..=c2 {
                            let key = CellRef::new(r, c);
                            if key != anchor && self.get_view(r, c).is_none_or(|cell| cell.formula().is_none())
                            {
                                self.spilled.insert(key);
                            }
                        }
                    }
                } else {
                    let keys: Vec<CellRef> = self
                        .iter_rect_views((r1, c1, r2, c2))
                        .filter_map(|(k, v)| (k != anchor && v.formula().is_none()).then_some(k))
                        .collect();
                    for key in keys {
                        self.spilled.insert(key);
                    }
                }
            }
        }
        if !self.spilled.is_empty()
            && self.spilled.iter().any(|k| {
                let v = if rows { k.row } else { k.col };
                v >= lo && v < hi
            })
        {
            self.spilled = self
                .spilled
                .iter()
                .map(|k| {
                    if rows {
                        CellRef::new(perm(k.row), k.col)
                    } else {
                        CellRef::new(k.row, perm(k.col))
                    }
                })
                .collect();
        }
        if !self.spill_shapes.is_empty()
            && self.spill_shapes.iter().any(|(k, &(h, w))| {
                let (s, e) = if rows {
                    (k.row, k.row.saturating_add(h.saturating_sub(1)))
                } else {
                    (k.col, k.col.saturating_add(w.saturating_sub(1)))
                };
                e >= lo && s < hi
            })
        {
            let mut next_shapes = crate::model::CellMetadata::default();
            for (&anchor, &(h, w)) in &self.spill_shapes {
                let new_anchor = if rows {
                    CellRef::new(perm(anchor.row), anchor.col)
                } else {
                    CellRef::new(anchor.row, perm(anchor.col))
                };
                if h == 0 || w == 0 {
                    next_shapes.insert(new_anchor, (0, 0));
                    continue;
                }
                let r1 = anchor.row;
                let c1 = anchor.col;
                let r2 = r1.saturating_add(h.saturating_sub(1));
                let c2 = c1.saturating_add(w.saturating_sub(1));
                let intact = transform.map_rect((r1, c1, r2, c2)).is_some_and(
                    |(nr1, nc1, nr2, nc2)| {
                        nr1 == new_anchor.row
                            && nc1 == new_anchor.col
                            && nr2 - nr1 + 1 == h
                            && nc2 - nc1 + 1 == w
                    },
                );
                if intact {
                    next_shapes.insert(new_anchor, (h, w));
                } else {
                    let (a, b) = if rows { (r1, r2) } else { (c1, c2) };
                    for (pa, pb) in crate::transform::permute_axis_range_split(a, b, from, n, at) {
                        if rows {
                            orphan_tails.push((pa, c1, pb, c2));
                        } else {
                            orphan_tails.push((r1, pa, r2, pb));
                        }
                    }
                    next_shapes.insert(new_anchor, (0, 0));
                }
            }
            self.spill_shapes = next_shapes;
        }
        if !self.arrays.is_empty() {
            self.arrays = self
                .arrays
                .iter()
                .filter_map(|&(anchor, rect)| {
                    let new_anchor = if rows {
                        CellRef::new(perm(anchor.row), anchor.col)
                    } else {
                        CellRef::new(anchor.row, perm(anchor.col))
                    };
                    let new_rect = transform.map_rect(rect)?;
                    (new_anchor.row >= new_rect.0
                        && new_anchor.row <= new_rect.2
                        && new_anchor.col >= new_rect.1
                        && new_anchor.col <= new_rect.3)
                        .then_some((new_anchor, new_rect))
                })
                .collect();
        }

        // 2. Single-pass bounded `[lo..hi)` permutation on cells and explicit styles.
        self.permute_cell_band(rows, lo, hi, perm);
        self.clear_orphan_spill_tails(&orphan_tails);

        // 3. Merges.
        if !self.merges.is_empty() {
            let mut changed = false;
            let mut next = Vec::with_capacity(self.merges.len());
            let mut seen: crate::sort_filter::FxHashSet<(u32, u32, u32, u32)> =
                Default::default();
            for &(r1, c1, r2, c2) in self.merges.iter() {
                let mapped = if let Some(nm) = transform.map_rect((r1, c1, r2, c2)) {
                    Some(nm)
                } else if rows {
                    del_ms
                        .map_range(r1, r2)
                        .and_then(|(a, b)| ins_ms.map_range(a, b))
                        .filter(|&(a, b)| b > a || c2 > c1)
                        .map(|(a, b)| (a, c1, b, c2))
                } else {
                    del_ms
                        .map_range(c1, c2)
                        .and_then(|(a, b)| ins_ms.map_range(a, b))
                        .filter(|&(a, b)| r2 > r1 || b > a)
                        .map(|(a, b)| (r1, a, r2, b))
                };
                if let Some(m) = mapped {
                    if m != (r1, c1, r2, c2) {
                        changed = true;
                    }
                    if seen.insert(m) {
                        next.push(m);
                    }
                } else {
                    changed = true;
                }
            }
            if changed {
                self.merges = next.into();
                self.merges_dirty = true;
            }
        }

        // 4. Notes, threads, rich text, ignored errors (exact bijective point permutation).
        if !self.notes.is_empty()
            && self.notes.keys().any(|k| {
                let v = if rows { k.row } else { k.col };
                v >= lo && v < hi
            })
        {
            let old = std::mem::take(&mut self.notes);
            let mut out = std::collections::HashMap::with_capacity(old.len());
            for (k, mut v) in old {
                let nk = if rows {
                    CellRef::new(perm(k.row), k.col)
                } else {
                    CellRef::new(k.row, perm(k.col))
                };
                v.r = nk.row;
                v.c = nk.col;
                out.insert(nk, v);
            }
            self.notes = out.into();
            self.notes_dirty = true;
        }
        if !self.threads.is_empty()
            && self.threads.keys().any(|k| {
                let v = if rows { k.row } else { k.col };
                v >= lo && v < hi
            })
        {
            let old = std::mem::take(&mut self.threads);
            let mut out = std::collections::HashMap::with_capacity(old.len());
            for (k, mut v) in old {
                let nk = if rows {
                    CellRef::new(perm(k.row), k.col)
                } else {
                    CellRef::new(k.row, perm(k.col))
                };
                v.r = nk.row;
                v.c = nk.col;
                out.insert(nk, v);
            }
            self.threads = out.into();
            self.threads_dirty = true;
        }
        if !self.rich.is_empty()
            && self.rich.keys().any(|&(r, c)| {
                let v = if rows { r } else { c };
                v >= lo && v < hi
            })
        {
            let old = std::mem::take(&mut self.rich);
            let mut out = std::collections::HashMap::with_capacity(old.len());
            for ((r, c), runs) in old {
                let nk = if rows { (perm(r), c) } else { (r, perm(c)) };
                out.insert(nk, runs);
            }
            self.rich = out.into();
            self.rich_dirty = true;
        }
        if !self.ignored_errors.is_empty()
            && self.ignored_errors.iter().any(|&(r, c)| {
                let v = if rows { r } else { c };
                v >= lo && v < hi
            })
        {
            let old = std::mem::take(&mut self.ignored_errors);
            let mut out = HashSet::with_capacity(old.len());
            for (r, c) in old {
                let nk = if rows { (perm(r), c) } else { (r, perm(c)) };
                out.insert(nk);
            }
            self.ignored_errors = out.into();
            self.ignored_errors_dirty = true;
        }

        // 5. Hyperlinks (anchors, spans, and internal `location`).
        if !self.hyperlinks.is_empty() {
            let own_name = self.name.clone();
            let need_keys = self.hyperlinks.iter().any(|(&(r, c), link)| {
                let (s, e) = if rows {
                    (r, r.saturating_add(link.span.0))
                } else {
                    (c, c.saturating_add(link.span.1))
                };
                e >= lo && s < hi
            });
            let need_locs = self
                .hyperlinks
                .values()
                .any(|l| !l.external && l.target.is_empty() && !l.location.is_empty());
            if need_keys || need_locs {
                let old = std::mem::take(&mut self.hyperlinks);
                let mut next = std::collections::HashMap::with_capacity(old.len());
                let mut changed = false;
                for ((r, c), mut link) in old {
                    if !link.external
                        && link.target.is_empty()
                        && !link.location.is_empty()
                        && let Some(updated) = crate::transform::rewrite_internal_link_location(
                            &link.location,
                            &own_name,
                            &transform,
                        )
                        && updated != link.location
                    {
                        link.location = updated;
                        changed = true;
                    }
                    let nk = if link.span == (0, 0) {
                        if rows { (perm(r), c) } else { (r, perm(c)) }
                    } else {
                        let rect = (r, c, r.saturating_add(link.span.0), c.saturating_add(link.span.1));
                        if let Some((nr1, nc1, nr2, nc2)) = transform.map_rect(rect) {
                            link.span = (nr2 - nr1, nc2 - nc1);
                            (nr1, nc1)
                        } else {
                            link.span = (0, 0);
                            changed = true;
                            if rows { (perm(r), c) } else { (r, perm(c)) }
                        }
                    };
                    if nk != (r, c) {
                        changed = true;
                    }
                    next.insert(nk, link);
                }
                self.hyperlinks = next.into();
                self.hyperlinks_dirty |= changed;
            }
        }

        // 6. Conditional formatting & data validation ranges (exact cell-set preservation).
        let permute_rect_list = |ranges: &mut Vec<(u32, u32, u32, u32)>| -> bool {
            let mut changed = false;
            let mut out = Vec::with_capacity(ranges.len());
            let mut seen: crate::sort_filter::FxHashSet<(u32, u32, u32, u32)> =
                Default::default();
            for &(r1, c1, r2, c2) in ranges.iter() {
                let (a, b) = if rows { (r1, r2) } else { (c1, c2) };
                if a == 0 && b == limit - 1 {
                    if seen.insert((r1, c1, r2, c2)) {
                        out.push((r1, c1, r2, c2));
                    }
                    continue;
                }
                let pieces = crate::transform::permute_axis_range_split(a, b, from, n, at);
                if pieces.len() == 1 && pieces[0] == (a.min(b), a.max(b)) {
                    if seen.insert((r1, c1, r2, c2)) {
                        out.push((r1, c1, r2, c2));
                    }
                } else {
                    changed = true;
                    for (pa, pb) in pieces {
                        let nr = if rows { (pa, c1, pb, c2) } else { (r1, pa, r2, pb) };
                        if seen.insert(nr) {
                            out.push(nr);
                        }
                    }
                }
            }
            if changed {
                *ranges = out;
            }
            changed
        };
        let own_name = self.name.clone();
        let inv_perm = |v: u32| crate::refs::permute_index(v, at, n, from);
        let permute_pre_delta = |old_anchor: Option<(u32, u32)>,
                                 new_anchor: Option<(u32, u32)>|
         -> (i64, i64) {
            let (Some((or, oc)), Some((nr, nc))) = (old_anchor, new_anchor) else {
                return (0, 0);
            };
            let (pr, pc) = if rows { (inv_perm(nr), nc) } else { (nr, inv_perm(nc)) };
            (i64::from(pr) - i64::from(or), i64::from(pc) - i64::from(oc))
        };
        for blk in &mut self.cf.blocks {
            let old_anchor = crate::transform::ranges_anchor(&blk.ranges);
            if permute_rect_list(&mut blk.ranges) {
                self.cf_dirty = true;
            }
            let (dr, dc) = permute_pre_delta(old_anchor, crate::transform::ranges_anchor(&blk.ranges));
            if crate::transform::translate_cf_block_rules(blk, dr, dc, &own_name) {
                self.cf_dirty = true;
            }
        }
        for rule in &mut self.dv {
            let old_anchor = crate::transform::ranges_anchor(&rule.ranges);
            if permute_rect_list(&mut rule.ranges) {
                self.dv_dirty = true;
            }
            let (dr, dc) = permute_pre_delta(old_anchor, crate::transform::ranges_anchor(&rule.ranges));
            if crate::transform::translate_dv_formulas(rule, dr, dc, &own_name) {
                self.dv_dirty = true;
            }
        }

        // 7. Target-sheet sparklines (anchors & unqualified same-sheet data rects).
        if !self.sparklines.is_empty() {
            let mut changed = false;
            for sp in &mut self.sparklines {
                if rows {
                    let nr = perm(sp.r);
                    if nr != sp.r {
                        sp.r = nr;
                        changed = true;
                    }
                } else {
                    let nc = perm(sp.c);
                    if nc != sp.c {
                        sp.c = nc;
                        changed = true;
                    }
                }
                if sp.source_sheet.is_none() {
                    match transform.map_rect(sp.rect) {
                        Some(nr) => {
                            if nr != sp.rect {
                                sp.rect = nr;
                                changed = true;
                            }
                        }
                        None => {
                            sp.source_sheet = Some(String::new());
                            sp.rect = (0, 0, 0, 0);
                            changed = true;
                        }
                    }
                }
            }
            self.sparklines_dirty |= changed;
        }

        // 8. Protected ranges & scenarios.
        if !self.protected_ranges.is_empty() {
            let mut changed = false;
            for pr in &mut self.protected_ranges {
                changed |= permute_rect_list(&mut pr.sqref);
            }
            self.protected_ranges_dirty |= changed;
        }
        crate::scenarios::transform_references(self, &transform);

        // 9. Axis layout: sizes, hidden intervals, outline levels, row/col default styles.
        let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
        {
            let ax = if rows { &mut self.rows } else { &mut self.cols };
            let ax_changed = ax.permute_band(from, n, at);
            self.layout_dirty |= ax_changed;
        }
        let permute_hidden = |hidden: &mut crate::layout::HiddenIndices| -> bool {
            if hidden.is_empty() || !hidden.intersects_range(lo, hi - 1) {
                return false;
            }
            let mut mapped = Vec::with_capacity(hidden.intervals().len() + 2);
            for &(a, b) in hidden.intervals() {
                mapped.extend(crate::transform::permute_axis_range_split(a, b, from, n, at));
            }
            let next = crate::layout::HiddenIndices::from_intervals(mapped);
            if next != *hidden {
                *hidden = next;
                true
            } else {
                false
            }
        };
        if rows {
            self.layout_dirty |= permute_hidden(&mut self.hidden_rows);
            self.layout_dirty |= permute_hidden(&mut self.hidden_rows_user);
            self.layout_dirty |= permute_hidden(&mut self.auto_row_heights);
        } else {
            self.layout_dirty |= permute_hidden(&mut self.hidden_cols);
        }
        let levels = if rows { &mut self.row_levels } else { &mut self.col_levels };
        if !levels.is_empty() && levels.keys().any(|&p| p >= lo && p < hi) {
            *levels = std::mem::take(levels)
                .into_iter()
                .map(|(p, lv)| (perm(p), lv))
                .collect();
            self.layout_dirty = true;
        }
        let axis_styles = if rows { &mut self.row_styles } else { &mut self.col_styles };
        if axis_styles.permute_band(from, n, at) {
            if rows {
                self.row_styles_dirty = true;
            } else {
                self.col_styles_dirty = true;
            }
            self.styles_dirty = true;
        }

        // 10. Freeze pane.
        if let Some((fr, fc)) = self.freeze {
            let next = if rows {
                let after_del = if fr >= from + n { fr - n } else { from.min(fr) };
                let after_ins = if after_del > at { after_del + n } else { after_del };
                (after_ins, fc)
            } else {
                let after_del = if fc >= from + n { fc - n } else { from.min(fc) };
                let after_ins = if after_del > at { after_del + n } else { after_del };
                (fr, after_ins)
            };
            if next != (fr, fc) {
                self.freeze = Some(next);
                self.freeze_dirty = true;
            }
        }

        // 11. AutoFilter.
        if let Some(f) = &mut self.filter {
            if let Some(nr) = transform.map_rect(f.range) {
                if nr != f.range {
                    f.range = nr;
                    self.filter_dirty = true;
                }
                if !rows {
                    if !f.allows.is_empty() {
                        f.allows = std::mem::take(&mut f.allows)
                            .into_iter()
                            .map(|(c, v)| (perm(c), v))
                            .collect();
                        self.filter_dirty = true;
                    }
                    if !f.criteria.is_empty() {
                        f.criteria = std::mem::take(&mut f.criteria)
                            .into_iter()
                            .map(|(c, v)| (perm(c), v))
                            .collect();
                        self.filter_dirty = true;
                    }
                    if !f.date_groups.is_empty() {
                        f.date_groups = std::mem::take(&mut f.date_groups)
                            .into_iter()
                            .map(|(c, v)| (perm(c), v))
                            .collect();
                        self.filter_dirty = true;
                    }
                    if !f.color_filters.is_empty() {
                        f.color_filters = std::mem::take(&mut f.color_filters)
                            .into_iter()
                            .map(|(c, v)| (perm(c), v))
                            .collect();
                        self.filter_dirty = true;
                    }
                    if !f.multi_color_filters.is_empty() {
                        f.multi_color_filters = std::mem::take(&mut f.multi_color_filters)
                            .into_iter()
                            .map(|(c, v)| (perm(c), v))
                            .collect();
                        self.filter_dirty = true;
                    }
                    if !f.top_filters.is_empty() {
                        f.top_filters = std::mem::take(&mut f.top_filters)
                            .into_iter()
                            .map(|(c, v)| (perm(c), v))
                            .collect();
                        self.filter_dirty = true;
                    }
                    if !f.dynamic_filters.is_empty() {
                        f.dynamic_filters = std::mem::take(&mut f.dynamic_filters)
                            .into_iter()
                            .map(|(c, v)| (perm(c), v))
                            .collect();
                        self.filter_dirty = true;
                    }
                }
            } else {
                self.shift_filter(&del_ms);
                self.shift_filter(&ins_ms);
            }
        }

        // 12. Tables.
        if !self.tables.is_empty() {
            let mut changed = false;
            let mut kept = Vec::with_capacity(self.tables.len());
            let mut straddling = Vec::new();
            for mut t in std::mem::take(&mut self.tables) {
                let (r1, c1, r2, c2) = t.range;
                if !rows && c1 <= c2 && c2 < limit && hi > c1 && lo <= c2
                    && t.columns.len() == (c2 - c1 + 1) as usize
                {
                    // A block crossing the edge can leave gaps between the old
                    // columns. Keep the usual delete/insert envelope but carry
                    // each surviving column's metadata to its actual destination.
                    let bounds = mv.contiguous_range(c1, c2).or_else(|| {
                        let (first, last) = del_ms.map_range_bounded(c1, c2)?;
                        ins_ms.map_range_bounded(first, last)
                    });
                    if let Some((first, last)) = bounds {
                        let mut order = vec![None; (last - first + 1) as usize];
                        for i in 0..t.columns.len() {
                            let dest = perm(c1 + i as u32);
                            if (first..=last).contains(&dest) {
                                order[(dest - first) as usize] = Some(i);
                            }
                        }
                        if order.iter().copied().ne((0..t.columns.len()).map(Some)) {
                            t.remap_columns(&order);
                            changed = true;
                        }
                        changed |= (first, last) != (c1, c2);
                        t.range = (r1, first, r2, last);
                        kept.push(t);
                        continue;
                    }
                }
                if let Some(nr) = transform.map_rect(t.range) {
                    if nr != t.range {
                        t.range = nr;
                        changed = true;
                    }
                    kept.push(t);
                } else {
                    straddling.push(t);
                }
            }
            if !straddling.is_empty() {
                self.tables = straddling;
                self.shift_tables(&del_ms);
                self.separate_table_filter();
                if rows {
                    self.adjust_tables_for_row_insert(at, n);
                } else {
                    self.shift_tables(&ins_ms);
                }
                self.separate_table_filter();
                kept.extend(std::mem::take(&mut self.tables));
                changed = true;
            }
            self.tables = kept;
            self.tables_dirty |= changed;
            self.sync_table_filter_bounds();
        }

        // 13. Drawing anchors (pictures, textboxes, chart anchors) & PageSetup.
        if !self.pictures.is_empty() {
            let need_vis = self.pictures.iter().any(|p| {
                matches!(
                    p.placement,
                    crate::pic::PicturePlacement::OneCell { .. }
                        | crate::pic::PicturePlacement::TwoCell {
                            edit_as: crate::textbox::AnchorEditAs::OneCell
                        }
                )
            });
            let vis_cols = need_vis
                .then(|| crate::pic::visible_axis_cow(&self.cols, &self.hidden_cols, None));
            let vis_rows = need_vis.then(|| {
                crate::pic::visible_axis_cow(
                    &self.rows,
                    &self.hidden_rows,
                    Some(&self.hidden_rows_user),
                )
            });
            let mut changed = false;
            for (idx, pic) in self.pictures.iter_mut().enumerate() {
                match pic.placement {
                    crate::pic::PicturePlacement::Absolute { .. }
                    | crate::pic::PicturePlacement::TwoCell {
                        edit_as: crate::textbox::AnchorEditAs::Absolute,
                    } => {}
                    crate::pic::PicturePlacement::OneCell { .. } => {
                        let (r1, c1, _, _) = pic.rect;
                        let (nr1, nc1) = if rows {
                            (perm(r1), c1)
                        } else {
                            (r1, perm(c1))
                        };
                        pic.rect.0 = nr1;
                        pic.rect.1 = nc1;
                        pic.reconcile_rect(vis_cols.as_ref().unwrap(), vis_rows.as_ref().unwrap());
                        changed |= (nr1, nc1) != (r1, c1);
                    }
                    crate::pic::PicturePlacement::TwoCell {
                        edit_as: crate::textbox::AnchorEditAs::OneCell,
                    } => {
                        let (r1, c1, r2, c2) = pic.rect;
                        if let Some(nr) = transform.map_rect(pic.rect) {
                            if nr != pic.rect {
                                pic.rect = nr;
                                changed = true;
                            }
                        } else {
                            let (nr1, nc1) = if rows {
                                (perm(r1), c1)
                            } else {
                                (r1, perm(c1))
                            };
                            let (w_px, h_px) = pre_pic_sizes
                                .iter()
                                .find_map(|&(pi, w, h)| (pi == idx).then_some((w, h)))
                                .unwrap_or((0.0, 0.0));
                            let vc = vis_cols.as_ref().unwrap();
                            let vr = vis_rows.as_ref().unwrap();
                            let mut next_off = pic.off;
                            let next = if rows {
                                let y0 = vr.pos(nr1)
                                    + crate::pic::clamp_cell_offset_px(pic.off[1], vr.size(nr1));
                                let y1 = y0 + h_px;
                                let nr2 = vr.index_at(y1).clamp(nr1, crate::sync::MAX_ROWS - 1);
                                next_off[3] = crate::pic::px_to_emu(
                                    (y1 - vr.pos(nr2)).clamp(0.0, vr.size(nr2).max(0.0)),
                                );
                                (nr1, c1, nr2, c2)
                            } else {
                                let x0 = vc.pos(nc1)
                                    + crate::pic::clamp_cell_offset_px(pic.off[0], vc.size(nc1));
                                let x1 = x0 + w_px;
                                let nc2 = vc.index_at(x1).clamp(nc1, crate::sync::MAX_COLS - 1);
                                next_off[2] = crate::pic::px_to_emu(
                                    (x1 - vc.pos(nc2)).clamp(0.0, vc.size(nc2).max(0.0)),
                                );
                                (r1, nc1, r2, nc2)
                            };
                            if next != pic.rect || next_off != pic.off {
                                pic.rect = next;
                                pic.off = next_off;
                                changed = true;
                            }
                        }
                    }
                    crate::pic::PicturePlacement::TwoCell {
                        edit_as: crate::textbox::AnchorEditAs::TwoCell,
                    } => {
                        let (r1, c1, r2, c2) = pic.rect;
                        let next = if let Some(nr) = transform.map_rect(pic.rect) {
                            nr
                        } else if rows {
                            let nr1 = map_anchor_fallback(r1);
                            let nr2 = map_anchor_fallback(r2).max(nr1);
                            (nr1, c1, nr2, c2)
                        } else {
                            let nc1 = map_anchor_fallback(c1);
                            let nc2 = map_anchor_fallback(c2).max(nc1);
                            (r1, nc1, r2, nc2)
                        };
                        let mut next_off = pic.off;
                        if next.0 == next.2 && r1 != r2 && next_off[1] > next_off[3] {
                            next_off[3] = next_off[1];
                        }
                        if next.1 == next.3 && c1 != c2 && next_off[0] > next_off[2] {
                            next_off[2] = next_off[0];
                        }
                        if next != pic.rect || next_off != pic.off {
                            pic.rect = next;
                            pic.off = next_off;
                            changed = true;
                        }
                    }
                }
            }
            self.pictures_dirty |= changed;
        }
        if !self.textboxes.is_empty() {
            let mut changed = false;
            for tb in &mut self.textboxes {
                let (c1, dx1, r1, dy1) = tb.from;
                let (c2, dx2, r2, dy2) = tb.to;
                let (nr1, nc1, nr2, nc2) = if let Some(nr) =
                    transform.map_rect((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
                {
                    nr
                } else if rows {
                    let nr1 = map_anchor_fallback(r1);
                    let nr2 = map_anchor_fallback(r2).max(nr1);
                    (nr1, c1, nr2, c2)
                } else {
                    let nc1 = map_anchor_fallback(c1);
                    let nc2 = map_anchor_fallback(c2).max(nc1);
                    (r1, nc1, r2, nc2)
                };
                let ndx2 = if nc1 == nc2 && c1 != c2 && dx1 > dx2 { dx1 } else { dx2 };
                let ndy2 = if nr1 == nr2 && r1 != r2 && dy1 > dy2 { dy1 } else { dy2 };
                let next_from = (nc1, dx1, nr1, dy1);
                let next_to = (nc2, ndx2, nr2, ndy2);
                if next_from != tb.from || next_to != tb.to {
                    tb.from = next_from;
                    tb.to = next_to;
                    changed = true;
                }
            }
            self.textboxes_dirty |= changed;
        }
        if !self.foreign_anchors.is_empty() || !self.display_shapes.is_empty() {
            let map_one_axis = |v: u32, other: u32| -> u32 {
                if rows {
                    transform
                        .map_cell(v, other)
                        .map(|(r, _)| r)
                        .unwrap_or_else(|| map_anchor_fallback(v))
                } else {
                    transform
                        .map_cell(other, v)
                        .map(|(_, c)| c)
                        .unwrap_or_else(|| map_anchor_fallback(v))
                }
            };
            let shift_anchor = |edit_as: crate::textbox::AnchorEditAs,
                                from: &mut (u32, i64, u32, i64),
                                to: Option<&mut (u32, i64, u32, i64)>|
             -> bool {
                match edit_as {
                    crate::textbox::AnchorEditAs::Absolute => false,
                    crate::textbox::AnchorEditAs::OneCell => {
                        let (c1, dx1, r1, dy1) = *from;
                        if rows {
                            let nr1 = map_one_axis(r1, c1);
                            let mut changed = nr1 != r1;
                            *from = (c1, dx1, nr1, dy1);
                            if let Some(t) = to {
                                let (c2, dx2, r2, dy2) = *t;
                                let nr2 = nr1
                                    .saturating_add(r2.saturating_sub(r1))
                                    .min(crate::sync::MAX_ROWS - 1);
                                let ndy2 = if nr1 == nr2 && r1 != r2 && dy1 > dy2 {
                                    dy1
                                } else {
                                    dy2
                                };
                                let next_t = (c2, dx2, nr2, ndy2);
                                if next_t != *t {
                                    *t = next_t;
                                    changed = true;
                                }
                            }
                            changed
                        } else {
                            let nc1 = map_one_axis(c1, r1);
                            let mut changed = nc1 != c1;
                            *from = (nc1, dx1, r1, dy1);
                            if let Some(t) = to {
                                let (c2, dx2, r2, dy2) = *t;
                                let nc2 = nc1
                                    .saturating_add(c2.saturating_sub(c1))
                                    .min(crate::sync::MAX_COLS - 1);
                                let ndx2 = if nc1 == nc2 && c1 != c2 && dx1 > dx2 {
                                    dx1
                                } else {
                                    dx2
                                };
                                let next_t = (nc2, ndx2, r2, dy2);
                                if next_t != *t {
                                    *t = next_t;
                                    changed = true;
                                }
                            }
                            changed
                        }
                    }
                    crate::textbox::AnchorEditAs::TwoCell => {
                        let (c1, dx1, r1, dy1) = *from;
                        if let Some(t) = to {
                            let (c2, dx2, r2, dy2) = *t;
                            let (nr1, nc1, nr2, nc2) = if let Some(nr) = transform
                                .map_rect((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
                            {
                                nr
                            } else if rows {
                                let nr1 = map_anchor_fallback(r1);
                                let nr2 = map_anchor_fallback(r2).max(nr1);
                                (nr1, c1, nr2, c2)
                            } else {
                                let nc1 = map_anchor_fallback(c1);
                                let nc2 = map_anchor_fallback(c2).max(nc1);
                                (r1, nc1, r2, nc2)
                            };
                            let ndx2 = if nc1 == nc2 && c1 != c2 && dx1 > dx2 {
                                dx1
                            } else {
                                dx2
                            };
                            let ndy2 = if nr1 == nr2 && r1 != r2 && dy1 > dy2 {
                                dy1
                            } else {
                                dy2
                            };
                            let next_from = (nc1, dx1, nr1, dy1);
                            let next_to = (nc2, ndx2, nr2, ndy2);
                            if next_from != *from || next_to != *t {
                                *from = next_from;
                                *t = next_to;
                                return true;
                            }
                            false
                        } else if rows {
                            let nr1 = map_one_axis(r1, c1);
                            if nr1 != r1 {
                                *from = (c1, dx1, nr1, dy1);
                                true
                            } else {
                                false
                            }
                        } else {
                            let nc1 = map_one_axis(c1, r1);
                            if nc1 != c1 {
                                *from = (nc1, dx1, r1, dy1);
                                true
                            } else {
                                false
                            }
                        }
                    }
                }
            };
            let mut changed = false;
            for fa in &mut self.foreign_anchors {
                changed |= shift_anchor(fa.edit_as, &mut fa.from, fa.to.as_mut());
            }
            self.foreign_anchors_dirty |= changed;
            for ds in &mut self.display_shapes {
                shift_anchor(ds.edit_as, &mut ds.from, Some(&mut ds.to));
            }
        }
        if !self.charts.is_empty() {
            let mut changed = false;
            for ch in &mut self.charts {
                let (r1, c1, r2, c2) = ch.anchor;
                let next = if ch.placement.is_free() {
                    if rows {
                        let nr1 = transform
                            .map_cell(r1, c1)
                            .map(|(r, _)| r)
                            .unwrap_or_else(|| map_anchor_fallback(r1));
                        let nr2 = nr1
                            .saturating_add(r2.saturating_sub(r1))
                            .min(crate::sync::MAX_ROWS - 1);
                        (nr1, c1, nr2, c2)
                    } else {
                        let nc1 = transform
                            .map_cell(r1, c1)
                            .map(|(_, c)| c)
                            .unwrap_or_else(|| map_anchor_fallback(c1));
                        let nc2 = nc1
                            .saturating_add(c2.saturating_sub(c1))
                            .min(crate::sync::MAX_COLS - 1);
                        (r1, nc1, r2, nc2)
                    }
                } else if let Some(nr) = transform.map_rect((r1, c1, r2, c2)) {
                    nr
                } else if rows {
                    let nr1 = map_anchor_fallback(r1);
                    let nr2 = map_anchor_fallback(r2).max(nr1);
                    (nr1, c1, nr2, c2)
                } else {
                    let nc1 = map_anchor_fallback(c1);
                    let nc2 = map_anchor_fallback(c2).max(nc1);
                    (r1, nc1, r2, nc2)
                };
                if next != ch.anchor {
                    ch.anchor = next;
                    changed = true;
                }
            }
            self.charts_dirty |= changed;
        }
        let mut page_changed = self.page.remap_print_areas(|(r1, c1, r2, c2)| {
            transform.map_rect((r1, c1, r2, c2)).or_else(|| {
                if rows {
                    del_ms
                        .map_range(r1, r2)
                        .and_then(|(a, b)| ins_ms.map_range(a, b))
                        .map(|(a, b)| (a, c1, b, c2))
                } else {
                    del_ms
                        .map_range(c1, c2)
                        .and_then(|(a, b)| ins_ms.map_range(a, b))
                        .map(|(a, b)| (r1, a, r2, b))
                }
            })
        });
        if rows {
            if let Some((a, b)) = self.page.title_rows {
                let next = transform
                    .map_range(a, b)
                    .or_else(|| del_ms.map_range(a, b).and_then(|(x, y)| ins_ms.map_range(x, y)));
                if next != self.page.title_rows {
                    self.page.title_rows = next;
                    page_changed = true;
                }
            }
            if !self.page.row_breaks.is_empty() {
                let mut next: Vec<u32> = self
                    .page
                    .row_breaks
                    .iter()
                    .map(|&b| perm(b))
                    .filter(|&b| b > 0)
                    .collect();
                next.sort_unstable();
                next.dedup();
                if next != self.page.row_breaks {
                    self.page.row_breaks = next;
                    page_changed = true;
                }
            }
        } else {
            if let Some((a, b)) = self.page.title_cols {
                let next = transform
                    .map_range(a, b)
                    .or_else(|| del_ms.map_range(a, b).and_then(|(x, y)| ins_ms.map_range(x, y)));
                if next != self.page.title_cols {
                    self.page.title_cols = next;
                    page_changed = true;
                }
            }
            if !self.page.col_breaks.is_empty() {
                let mut next: Vec<u32> = self
                    .page
                    .col_breaks
                    .iter()
                    .map(|&b| perm(b))
                    .filter(|&b| b > 0)
                    .collect();
                next.sort_unstable();
                next.dedup();
                if next != self.page.col_breaks {
                    self.page.col_breaks = next;
                    page_changed = true;
                }
            }
        }
        self.page_dirty |= page_changed;

        // 14. Standalone `Sheet::move_rows`/`move_cols` rewrites own-sheet refs immediately;
        //     `move_rows_wb`/`move_cols_wb` delegates all sheets to `CoordTransform::apply_workbook_references`.
        if rewrite_own_refs {
            let own_name = self.name.clone();
            transform.rewrite_sheet_cell_formulas(self, &own_name);
            transform.rewrite_sheet_cf_dv(self, &own_name);
            for ch in self.charts.iter_mut() {
                if ch.rewrite_with_transform(&transform, &own_name, &own_name) {
                    self.charts_dirty = true;
                }
            }
            for tb in self.textboxes.iter_mut() {
                if tb.rewrite_textlink(|r| transform.rewrite_formula(r, &own_name, &own_name)) {
                    self.textboxes_dirty = true;
                }
            }
            transform.remap_sheet_qualified_sparklines(self, &own_name);
        }
        self.layout_dirty = true;
        self.edited = true;
    }

    /// 插入行前抓取表格计算列公式。插入点落在表体内（或表尾下一行）时，
    /// Excel 会扩展表格并把上一数据行的计算列公式填到新行。
    fn capture_table_row_fills(&self, at: u32, n: u32, later_insertions: &[u32]) -> Vec<TableRowFill> {
        self.capture_table_row_fills_with_templates(at, n, later_insertions, |source, col| {
            (
                self.formula_of(source, col).map(std::borrow::Cow::Borrowed),
                self.styles.get(&CellRef::new(source, col)).copied(),
            )
        })
    }

    pub(crate) fn capture_table_row_fills_direct(&self, at: u32, n: u32) -> Vec<TableRowFill> {
        self.capture_table_row_fills(at, n, &[])
    }

    fn fill_columns(&self, at: u32) -> impl Iterator<Item = FillColumn<'_>> {
        self.tables.iter().filter_map(move |t| {
            let (r1, c1, r2, c2) = t.range;
            let data_start = r1 + u32::from(t.header_row);
            let data_end = r2.saturating_sub(u32::from(t.totals_row));
            if at <= r1 || at > data_end.saturating_add(1) || data_start > data_end {
                return None;
            }
            let source = (at - 1).max(data_start);
            Some((c1..=c2).map(move |col| FillColumn {
                source,
                data_start,
                between: data_start < at && at <= data_end,
                col,
                declared: t.columns.get((col - c1) as usize)
                    .and_then(|name| t.calculated_columns.get(name)).map(String::as_str),
            }))
        }).flatten()
    }

    /// All templates fill exactly the same n rows. One debit per distinct
    /// target column is therefore exact, including overlapping tables.
    pub(crate) fn table_row_fills_fit(&self, at: u32, n: u32, limit: usize) -> bool {
        let mut distinct = HashSet::new();
        self.fill_columns(at).all(|x| {
            (x.declared.is_none() && self.formula_of(x.source, x.col).is_none())
                || !distinct.insert(x.col)
                || crate::capacity::checked_total(0, distinct.len(), n as usize, limit).is_some()
        })
    }

    pub(crate) fn capture_table_row_fills_with_templates<'a>(
        &'a self,
        at: u32,
        n: u32,
        later_insertions: &[u32],
        mut get_template: impl FnMut(u32, u32) -> (Option<std::borrow::Cow<'a, str>>, Option<u16>),
    ) -> Vec<TableRowFill> {
        struct Template<'a> {
            origin: u32,
            formula: std::borrow::Cow<'a, str>,
            style: Option<u16>,
            between: bool,
        }

        let mut columns: std::collections::BTreeMap<u32, Template<'_>> = Default::default();
        for x in self.fill_columns(at) {
            let (template, style) = get_template(x.source, x.col);
            let (origin, formula) = if let Some(body) = x.declared {
                (x.data_start, std::borrow::Cow::Owned(format!("={}", body.trim_start_matches('='))))
            } else if let Some(f) = template {
                (x.source, f)
            } else {
                continue;
            };
            // Last formula wins. A missing style leaves the preceding template in place.
            let old = columns.get(&x.col).filter(|_| style.is_none());
            let style = style.or_else(|| old.and_then(|t| t.style));
            let between = old.map_or(x.between, |t| t.between);
            columns.insert(x.col, Template { origin, formula, style, between });
        }
        let mut out = Vec::new();
        for (col, template) in columns {
            let formula_origin = template.origin;
            let formula = template.formula.as_ref();
            // In descending insertion order, the source formula has already
            // been rewritten for all group boundaries below this one.
            let rewritten;
            let formula = if later_insertions.is_empty() {
                formula
            } else {
                let shift = crate::refs::Shift {
                    own_sheet: self.name.clone(),
                    target_sheet: self.name.clone(),
                    ..Default::default()
                };
                rewritten = crate::refs::rewrite_mapped(
                    formula,
                    &MappedShift {
                        shift: &shift,
                        insertions: later_insertions,
                    },
                );
                &rewritten
            };
            let mut shift = crate::refs::Shift {
                axis: crate::refs::Axis::Row,
                translate: Some((1, 0)),
                target_sheet: self.name.clone(),
                own_sheet: self.name.clone(),
                ..Default::default()
            };
            // Pure structured-ref formulas like `=[@单价]*[@数量]` are row-translation invariant:
            // check once and share one `Arc<str>` across all `n` inserted rows.
            let row_invariant = n > 1 && crate::refs::rewrite(formula, &shift) == formula;
            let shared_invariant: Option<std::sync::Arc<str>> =
                row_invariant.then(|| formula.into());
            for k in 0..n {
                let row = at + k;
                let formula_arc = if let Some(ref shared) = shared_invariant {
                    shared.clone()
                } else {
                    let delta = row as i64 - formula_origin as i64;
                    shift.translate = Some((delta, 0));
                    crate::refs::rewrite(formula, &shift).into()
                };
                #[cfg(test)]
                crate::capacity::expansion_cost::add("axis.fills", 1);
                out.push(TableRowFill {
                    between_data_rows: template.between,
                    row,
                    col,
                    formula: formula_arc,
                    style: template.style,
                });
            }
        }
        out
    }

    /// Calculated columns copy the template number format and font, while the new row
    /// receives the border pattern already resolved from both sides of the insertion.
    pub(crate) fn fit_table_fill_borders(
        &self,
        styles: &mut crate::style::StyleTable,
        fills: &mut [TableRowFill],
    ) -> bool {
        let mut changed = false;
        for fill in fills.iter_mut().filter(|fill| fill.between_data_rows) {
            let Some(template) = fill.style else { continue };
            let border = styles.get(self.style_of(fill.row, fill.col)).border;
            if styles.get(template).border != border {
                let mut style = styles.get(template).clone();
                style.border = border;
                fill.style = Some(styles.intern_derived(template, style));
                changed = true;
            }
        }
        changed
    }

    fn apply_table_row_fills(&mut self, fills: Vec<TableRowFill>) {
        if fills.is_empty() {
            return;
        }
        for f in fills {
            self.set(
                f.row,
                f.col,
                Cell { value: crate::model::Value::Empty, formula: Some(f.formula) },
            );
            if let Some(style) = f.style {
                self.set_style(f.row, f.col, style);
            }
        }
        self.tables_dirty = true;
    }

    /// When inserting rows immediately at a table's bottom (`r2 + 1`, or `r2` right
    /// above a totals row), extend any DV rule covering the last data row `(data_end, col)`
    /// onto the newly inserted table rows `(at..=at + n - 1, col)`.
    ///
    /// Runs after `shift_dv` and before `adjust_tables_for_row_insert` so table bounds
    /// still reflect the pre-insert `data_end` while existing DV rules at `>= at` have
    /// already shifted below the inserted rows.
    fn extend_table_dv_for_row_insert(&mut self, at: u32, n: u32) {
        if n == 0 || self.dv.is_empty() || self.tables.is_empty() {
            return;
        }
        let max_row = crate::sync::MAX_ROWS - 1;
        let table_spans: Vec<(u32, u32, u32, u32)> = self
            .tables
            .iter()
            .filter_map(|t| {
                let (r1, c1, r2, c2) = t.range;
                let data_start = if t.header_row { r1 + 1 } else { r1 };
                let data_end = if t.totals_row { r2.saturating_sub(1) } else { r2 };
                let bottom_insert = data_end.checked_add(1)?;
                if at <= r1 || at != bottom_insert || data_start > data_end {
                    return None;
                }
                let _ = r2.checked_add(n).filter(|&v| v <= max_row)?;
                Some((data_end, c1, c2, at + n - 1))
            })
            .collect();
        if table_spans.is_empty() {
            return;
        }
        let mut changed = false;
        for (source_row, c1, c2, new_r2) in table_spans {
            let mut col = c1;
            while col <= c2 {
                let Some(idx) = self
                    .dv
                    .iter()
                    .position(|d| crate::dv::in_ranges(&d.ranges, source_row, col))
                else {
                    col += 1;
                    continue;
                };
                if covers_row_span(&self.dv[idx].ranges, at, new_r2, col) {
                    col += 1;
                    continue;
                }
                let run_start = col;
                col += 1;
                while col <= c2 {
                    let next_idx = self
                        .dv
                        .iter()
                        .position(|d| crate::dv::in_ranges(&d.ranges, source_row, col));
                    if next_idx == Some(idx)
                        && !covers_row_span(&self.dv[idx].ranges, at, new_r2, col)
                    {
                        col += 1;
                    } else {
                        break;
                    }
                }
                let run_end = col - 1;
                let rule = &mut self.dv[idx];
                // Extend in-place any existing rect ending at `source_row` whose columns
                // stay strictly inside `[run_start, run_end]` so ranges stay compact.
                for rect in &mut rule.ranges {
                    if rect.2 == source_row && rect.1 >= run_start && rect.3 <= run_end {
                        rect.2 = new_r2;
                        changed = true;
                    }
                }
                // Cover any columns in `run_start..=run_end` still uncovered (e.g. a rule
                // whose rect extends beyond the table's column range `[c1, c2]`).
                let mut sub = run_start;
                while sub <= run_end {
                    if covers_row_span(&rule.ranges, at, new_r2, sub) {
                        sub += 1;
                        continue;
                    }
                    let sub_start = sub;
                    sub += 1;
                    while sub <= run_end && !covers_row_span(&rule.ranges, at, new_r2, sub) {
                        sub += 1;
                    }
                    rule.ranges.push((at, sub_start, new_r2, sub - 1));
                    changed = true;
                }
            }
        }
        self.dv_dirty |= changed;
    }

    fn adjust_tables_for_row_insert(&mut self, at: u32, n: u32) {
        let mut changed = false;
        let max_row = crate::sync::MAX_ROWS - 1;
        for t in &mut self.tables {
            let (r1, _, r2, _) = t.range;
            if at <= r1 {
                if let (Some(nr1), Some(nr2)) = (
                    r1.checked_add(n).filter(|&v| v <= max_row),
                    r2.checked_add(n).filter(|&v| v <= max_row),
                ) {
                    t.range.0 = nr1;
                    t.range.2 = nr2;
                    changed = true;
                }
            } else if at <= r2.saturating_add(u32::from(!t.totals_row))
                && let Some(nr2) = r2.checked_add(n).filter(|&v| v <= max_row)
            {
                t.range.2 = nr2;
                changed = true;
            }
        }
        self.sync_table_filter_bounds();
        if changed {
            self.tables_dirty = true;
        }
    }

    pub fn insert_rows(&mut self, at: u32, n: u32) {
        self.insert_rows_inner(at, n, true, false);
    }

    fn insert_rows_deferred_fills(&mut self, at: u32, n: u32, rebase_pre: bool) -> Vec<TableRowFill> {
        if n == 0 {
            return Vec::new();
        }
        let fills = self.capture_table_row_fills(at, n, &[]);
        let shift = (Structural::InsertRows { at, n }).reference_shift();
        self.insert_mapped_rows_inner(&MappedShift { shift: &shift, insertions: &[] }, true, rebase_pre);
        self.extend_table_dv_for_row_insert(at, n);
        self.adjust_tables_for_row_insert(at, n);
        fills
    }

    fn insert_rows_inner(&mut self, at: u32, n: u32, move_cells: bool, rebase_pre: bool) {
        if n == 0 {
            return;
        }
        let fills = self.capture_table_row_fills(at, n, &[]);
        let shift = (Structural::InsertRows { at, n }).reference_shift();
        self.insert_mapped_rows_inner(&MappedShift { shift: &shift, insertions: &[] }, move_cells, rebase_pre);
        self.extend_table_dv_for_row_insert(at, n);
        self.adjust_tables_for_row_insert(at, n);
        if move_cells {
            self.apply_table_row_fills(fills);
        } else if !fills.is_empty() {
            let surviving: Vec<_> = fills
                .into_iter()
                .filter(|f| !self.contains(f.row, f.col))
                .collect();
            self.apply_table_row_fills(surviving);
        }
    }

    fn insert_mapped_rows(&mut self, shift: &MappedShift, rebase_pre: bool) {
        self.insert_mapped_rows_inner(shift, true, rebase_pre);
    }

    fn insert_mapped_rows_inner(&mut self, shift: &MappedShift, move_cells: bool, rebase_pre: bool) {
        let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
        self.shift_row_cells_and_ranges(shift, move_cells);
        let min_at = if shift.insertions.is_empty() {
            shift.at
        } else {
            shift.insertions.first().copied().unwrap_or(shift.at)
        };
        if !self.merges.is_empty() && self.merges.max_row().is_none_or(|mr| mr >= min_at) {
            self.merges = self
                .merges
                .iter()
                .filter_map(|&(r1, c1, r2, c2)| {
                    let (nr1, nr2) = shift.map_range_bounded(r1, r2)?;
                    Some((nr1, c1, nr2, c2))
                })
                .collect();
            self.merges_dirty = true;
        }
        self.shift_notes(shift);
        self.shift_cf_with_rebase(shift, rebase_pre);
        self.shift_dv_with_rebase(shift, rebase_pre);
        self.shift_sparklines(shift);
        if let Some((r, c)) = self.freeze {
            let max_row = crate::sync::MAX_ROWS - 1;
            let nr = if shift.insertions.is_empty() {
                if r > shift.at {
                    r.saturating_add(shift.n).min(max_row)
                } else {
                    r
                }
            } else {
                r.saturating_add(shift.insertions.partition_point(|&at| at < r) as u32)
                    .min(max_row)
            };
            self.freeze = Some((nr, c));
        }
        self.layout_dirty |= if shift.insertions.is_empty() {
            self.rows
                .shift_axis_bounded(shift.at, shift.n, shift.delete, crate::sync::MAX_ROWS)
        } else {
            self.rows.remap_indices(|r| shift.map_bounded(r))
        };
        self.shift_filter(shift);
        self.shift_objects_and_page(shift);
        self.shift_axis_metadata(shift);
        self.shift_pictures_after_axis_shift(shift, &pre_pic_sizes);
        self.freeze_dirty = true;
    }

    pub fn delete_rows(&mut self, at: u32, n: u32) {
        self.delete_rows_inner(at, n, true, false);
    }

    fn delete_rows_inner(&mut self, at: u32, n: u32, move_cells: bool, rebase_pre: bool) {
        if n == 0 {
            return;
        }
        let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
        let shift = (Structural::DeleteRows { at, n }).reference_shift();
        let shift = MappedShift { shift: &shift, insertions: &[] };
        self.shift_row_cells_and_ranges(&shift, move_cells);
        if !self.merges.is_empty() && self.merges.max_row().is_none_or(|mr| mr >= at) {
            self.merges = self
                .merges
                .iter()
                .filter_map(|&(r1, c1, r2, c2)| {
                    let (a, b) = shift.map_range_bounded(r1, r2)?;
                    (b > a || c2 > c1).then_some((a, c1, b, c2))
                })
                .collect();
            self.merges_dirty = true;
        }
        self.shift_notes(&shift);
        self.shift_cf_with_rebase(&shift, rebase_pre);
        self.shift_dv_with_rebase(&shift, rebase_pre);
        self.shift_sparklines(&shift);
        if let Some((fr, fc)) = self.freeze {
            let nf = if fr >= at.saturating_add(n) { fr - n } else { at.min(fr) };
            self.freeze = Some((nf, fc));
        }
        self.layout_dirty |= self
            .rows
            .shift_axis_bounded(at, n, true, crate::sync::MAX_ROWS);
        self.shift_filter(&shift);
        self.shift_tables(&shift);
        self.shift_objects_and_page(&shift);
        self.shift_axis_metadata(&shift);
        self.shift_pictures_after_axis_shift(&shift, &pre_pic_sizes);
        self.freeze_dirty = true;
    }

    pub fn insert_cols(&mut self, at: u32, n: u32) {
        self.insert_cols_inner(at, n, true, false);
    }

    fn insert_cols_inner(&mut self, at: u32, n: u32, move_cells: bool, rebase_pre: bool) {
        if n == 0 {
            return;
        }
        let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
        let shift = (Structural::InsertCols { at, n }).reference_shift();
        let shift = MappedShift { shift: &shift, insertions: &[] };
        let orphans = self.shift_array_and_hyperlink_ranges(&shift);
        if move_cells {
            self.shift_column_cells(at, n, false);
        }
        self.clear_orphan_spill_tails(&orphans);
        if !self.merges.is_empty() && self.merges.max_col().is_none_or(|mc| mc >= at) {
            self.merges = self
                .merges
                .iter()
                .filter_map(|&(r1, c1, r2, c2)| {
                    let (nc1, nc2) = shift.map_range_bounded(c1, c2)?;
                    Some((r1, nc1, r2, nc2))
                })
                .collect();
            self.merges_dirty = true;
        }
        self.shift_notes(&shift);
        self.shift_cf_with_rebase(&shift, rebase_pre);
        self.shift_dv_with_rebase(&shift, rebase_pre);
        self.shift_sparklines(&shift);
        if let Some((fr, fc)) = self.freeze {
            if fc > at {
                self.freeze = Some((fr, fc.saturating_add(n).min(crate::sync::MAX_COLS - 1)));
            }
        }
        self.layout_dirty |= self
            .cols
            .shift_axis_bounded(at, n, false, crate::sync::MAX_COLS);
        self.shift_filter(&shift);
        self.shift_tables(&shift);
        self.shift_objects_and_page(&shift);
        self.shift_axis_metadata(&shift);
        self.shift_pictures_after_axis_shift(&shift, &pre_pic_sizes);
        self.freeze_dirty = true;
    }

    /// Single-pass equivalent of inserting one column at each sorted original position in
    /// `shift.insertions`, processed from right to left. Coordinates move once; table column
    /// names and IDs keep the sequential right-to-left allocation order.
    fn insert_mapped_cols(&mut self, shift: &MappedShift, rebase_pre: bool) {
        let positions = shift.insertions;
        let Some(&min_at) = positions.first() else { return };
        let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
        let orphans = self.shift_array_and_hyperlink_ranges(shift);
        self.remap_cell_axis(false, min_at, |col| shift.map_bounded(col));
        self.clear_orphan_spill_tails(&orphans);
        if !self.merges.is_empty() && self.merges.max_col().is_none_or(|mc| mc >= min_at) {
            self.merges = self
                .merges
                .iter()
                .filter_map(|&(r1, c1, r2, c2)| {
                    let (nc1, nc2) = shift.map_range_bounded(c1, c2)?;
                    Some((r1, nc1, r2, nc2))
                })
                .collect();
            self.merges_dirty = true;
        }
        self.shift_notes(shift);
        self.shift_cf_with_rebase(shift, rebase_pre);
        self.shift_dv_with_rebase(shift, rebase_pre);
        self.shift_sparklines(shift);
        if let Some((fr, fc)) = self.freeze {
            let added = positions.partition_point(|&at| at < fc) as u32;
            if added > 0 {
                self.freeze = Some((fr, fc.saturating_add(added).min(crate::sync::MAX_COLS - 1)));
            }
        }
        self.layout_dirty |= self.cols.remap_indices(|c| shift.map_bounded(c));
        self.shift_filter(shift);
        if !self.tables.is_empty() {
            self.shift_tables_multi_insert(positions);
        }
        self.shift_objects_and_page(shift);
        self.shift_axis_metadata(shift);
        self.shift_pictures_after_axis_shift(shift, &pre_pic_sizes);
        self.freeze_dirty = true;
    }

    fn shift_tables_multi_insert(&mut self, positions: &[u32]) {
        if self.tables.is_empty() || positions.is_empty() {
            return;
        }
        let max_col = crate::sync::MAX_COLS - 1;
        let mut changed = false;
        for t in &mut self.tables {
            let (_, c1, _, c2) = t.range;
            let before = positions.partition_point(|&p| p <= c1);
            let after_inside = positions.partition_point(|&p| p <= c2);
            let inside = &positions[before..after_inside];
            let total_added = after_inside as u32;
            if total_added == 0 {
                continue;
            }
            let Some(nc1) = c1.checked_add(before as u32).filter(|&v| v <= max_col) else {
                continue;
            };
            let Some(nc2) = c2.checked_add(total_added).filter(|&v| v <= max_col) else {
                continue;
            };
            if !inside.is_empty() {
                let old_len = t.columns.len();
                let mut order: Vec<Option<usize>> = Vec::with_capacity(old_len + inside.len());
                let mut ins_idx = 0usize;
                for orig_col_idx in 0..old_len {
                    let orig_col = c1 + orig_col_idx as u32;
                    while ins_idx < inside.len() && inside[ins_idx] == orig_col {
                        order.push(None);
                        ins_idx += 1;
                    }
                    order.push(Some(orig_col_idx));
                }
                while ins_idx < inside.len() {
                    order.push(None);
                    ins_idx += 1;
                }
                t.remap_columns_multi_insert(&order);
            }
            t.range.1 = nc1;
            t.range.3 = nc2;
            changed = true;
        }
        self.sync_table_filter_bounds();
        if changed {
            self.tables_dirty = true;
        }
    }

    pub fn delete_cols(&mut self, at: u32, n: u32) {
        self.delete_cols_inner(at, n, true, false);
    }

    fn delete_cols_inner(&mut self, at: u32, n: u32, move_cells: bool, rebase_pre: bool) {
        if n == 0 {
            return;
        }
        let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
        let shift = (Structural::DeleteCols { at, n }).reference_shift();
        let shift = MappedShift { shift: &shift, insertions: &[] };
        let orphans = self.shift_array_and_hyperlink_ranges(&shift);
        if move_cells {
            self.shift_column_cells(at, n, true);
        }
        self.clear_orphan_spill_tails(&orphans);
        if !self.merges.is_empty() && self.merges.max_col().is_none_or(|mc| mc >= at) {
            self.merges = self
                .merges
                .iter()
                .filter_map(|&(r1, c1, r2, c2)| {
                    let (a, b) = shift.map_range_bounded(c1, c2)?;
                    (r2 > r1 || b > a).then_some((r1, a, r2, b))
                })
                .collect();
            self.merges_dirty = true;
        }
        self.shift_notes(&shift);
        self.shift_cf_with_rebase(&shift, rebase_pre);
        self.shift_dv_with_rebase(&shift, rebase_pre);
        self.shift_sparklines(&shift);
        if let Some((fr, fc)) = self.freeze {
            let nf = if fc >= at.saturating_add(n) { fc - n } else { at.min(fc) };
            self.freeze = Some((fr, nf));
        }
        self.layout_dirty |= self
            .cols
            .shift_axis_bounded(at, n, true, crate::sync::MAX_COLS);
        self.shift_filter(&shift);
        self.shift_tables(&shift);
        self.shift_objects_and_page(&shift);
        self.shift_axis_metadata(&shift);
        self.shift_pictures_after_axis_shift(&shift, &pre_pic_sizes);
        self.freeze_dirty = true;
    }

    fn sync_table_filter_bounds(&mut self) {
        for table in &mut self.tables {
            self.filter_dirty |= table.sync_filter_bounds();
        }
        // Preserve the historical single-table representation after remapping.
        // A worksheet filter, when present, always retains its own slot.
        if self.filter.is_none() && let [table] = self.tables.as_mut_slice() {
            self.filter = table.filter.take().map(|f| *f);
        }
    }

    fn shift_filter(&mut self, shift: &MappedShift) {
        // A table can expand at its trailing edge, unlike an ordinary AutoFilter.
        // Shift it with its own column metadata, including the single-table legacy slot.
        if shift.n != 0 {
            self.separate_table_filter();
        }
        let Some(f) = &mut self.filter else { return };
        if shift.n == 0 {
            return;
        }
        let rows = shift.axis == crate::refs::Axis::Row;
        if rows {
            let has_sibling_table_filter = self.tables.iter().any(|t| t.filter.is_some());
            if shift.delete && f.range.0 >= shift.at && f.range.0 < shift.at.saturating_add(shift.n) {
                self.filter = None;
                if !has_sibling_table_filter {
                    self.hidden_rows.clear();
                }
                self.filter_dirty = true;
                self.layout_dirty = true;
                return;
            }
            if let Some(moved) = map_range_with_edge_pin(shift, f.range.0, f.range.2, true, false) {
                if (f.range.0, f.range.2) != moved {
                    (f.range.0, f.range.2) = moved;
                    self.filter_dirty = true;
                }
            } else {
                self.filter = None;
                if !has_sibling_table_filter {
                    self.hidden_rows.clear();
                }
                self.filter_dirty = true;
                self.layout_dirty = true;
            }
        } else if let Some(moved) = map_range_with_edge_pin(shift, f.range.1, f.range.3, true, true) {
            if (f.range.1, f.range.3) != moved {
                (f.range.1, f.range.3) = moved;
                self.filter_dirty = true;
            }
            if !f.allows.is_empty() {
                f.allows = std::mem::take(&mut f.allows)
                    .into_iter()
                    .filter_map(|(c, v)| Some((shift.map_bounded(c)?, v)))
                    .collect();
                self.filter_dirty = true;
            }
            if !f.criteria.is_empty() {
                f.criteria = std::mem::take(&mut f.criteria)
                    .into_iter()
                    .filter_map(|(c, v)| Some((shift.map_bounded(c)?, v)))
                    .collect();
                self.filter_dirty = true;
            }
            if !f.date_groups.is_empty() {
                f.date_groups = std::mem::take(&mut f.date_groups)
                    .into_iter()
                    .filter_map(|(c, v)| Some((shift.map_bounded(c)?, v)))
                    .collect();
                self.filter_dirty = true;
            }
            if !f.color_filters.is_empty() {
                f.color_filters = std::mem::take(&mut f.color_filters)
                    .into_iter()
                    .filter_map(|(c, v)| Some((shift.map_bounded(c)?, v)))
                    .collect();
                self.filter_dirty = true;
            }
            if !f.multi_color_filters.is_empty() {
                f.multi_color_filters = std::mem::take(&mut f.multi_color_filters)
                    .into_iter()
                    .filter_map(|(c, v)| Some((shift.map_bounded(c)?, v)))
                    .collect();
                self.filter_dirty = true;
            }
            if !f.top_filters.is_empty() {
                f.top_filters = std::mem::take(&mut f.top_filters)
                    .into_iter()
                    .filter_map(|(c, v)| Some((shift.map_bounded(c)?, v)))
                    .collect();
                self.filter_dirty = true;
            }
            if !f.dynamic_filters.is_empty() {
                f.dynamic_filters = std::mem::take(&mut f.dynamic_filters)
                    .into_iter()
                    .filter_map(|(c, v)| Some((shift.map_bounded(c)?, v)))
                    .collect();
                self.filter_dirty = true;
            }
        } else {
            let has_sibling_table_filter = self.tables.iter().any(|t| t.filter.is_some());
            self.filter = None;
            if !has_sibling_table_filter {
                self.hidden_rows.clear();
            }
            self.filter_dirty = true;
            self.layout_dirty = true;
        }
    }

    fn shift_tables(&mut self, shift: &MappedShift) {
        if self.tables.is_empty() || shift.n == 0 {
            return;
        }
        let rows = shift.axis == crate::refs::Axis::Row;
        let max_col = crate::sync::MAX_COLS - 1;
        let mut changed = false;
        self.tables.retain_mut(|t| {
            let (r1, c1, r2, c2) = t.range;
            if rows {
                if let Some((nr1, nr2)) = shift.map_range_bounded(r1, r2) {
                    if (nr1, nr2) != (r1, r2) {
                        t.range.0 = nr1;
                        t.range.2 = nr2;
                        changed = true;
                    }
                    true
                } else {
                    self.filter_dirty |= t.filter.is_some();
                    changed = true;
                    false
                }
            } else if !shift.delete {
                if shift.at <= c1 {
                    if let (Some(nc1), Some(nc2)) = (
                        c1.checked_add(shift.n).filter(|&v| v <= max_col),
                        c2.checked_add(shift.n).filter(|&v| v <= max_col),
                    ) {
                        t.range.1 = nc1;
                        t.range.3 = nc2;
                        changed = true;
                    }
                } else if shift.at <= c2
                    && let Some(nc2) = c2.checked_add(shift.n).filter(|&v| v <= max_col)
                {
                    let insert_pos = ((shift.at - c1) as usize).min(t.columns.len());
                    let mut order: Vec<_> = (0..t.columns.len()).map(Some).collect();
                    order.splice(insert_pos..insert_pos, std::iter::repeat_n(None, shift.n as usize));
                    t.remap_columns(&order);
                    t.range.3 = nc2;
                    changed = true;
                }
                true
            } else if let Some((nc1, nc2)) = shift.map_range_bounded(c1, c2) {
                let del_lo = shift.at;
                let del_hi = shift.at.saturating_add(shift.n);
                let order: Vec<_> = (0..t.columns.len()).filter(|&i| {
                    let c = c1 + i as u32;
                    c < del_lo || c >= del_hi
                }).map(Some).collect();
                if (nc1, nc2) != (c1, c2) || order.len() != t.columns.len() {
                    t.range.1 = nc1;
                    t.range.3 = nc2;
                    if order.len() != t.columns.len() {
                        t.remap_columns(&order);
                    }
                    changed = true;
                }
                true
            } else {
                self.filter_dirty |= t.filter.is_some();
                changed = true;
                false
            }
        });
        self.sync_table_filter_bounds();
        if changed {
            self.tables_dirty = true;
        }
    }

    fn snapshot_one_cell_two_cell_picture_sizes(&self) -> Vec<(usize, f32, f32)> {
        if !self.pictures.iter().any(|p| {
            matches!(
                p.placement,
                crate::pic::PicturePlacement::TwoCell {
                    edit_as: crate::textbox::AnchorEditAs::OneCell
                }
            )
        }) {
            return Vec::new();
        }
        let vis_cols = crate::pic::visible_axis_cow(&self.cols, &self.hidden_cols, None);
        let vis_rows = crate::pic::visible_axis_cow(
            &self.rows,
            &self.hidden_rows,
            Some(&self.hidden_rows_user),
        );
        self.pictures
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                matches!(
                    p.placement,
                    crate::pic::PicturePlacement::TwoCell {
                        edit_as: crate::textbox::AnchorEditAs::OneCell
                    }
                )
                .then(|| {
                    let (x0, y0, x1, y1) = p.bounds_px(&vis_cols, &vis_rows);
                    (i, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
                })
            })
            .collect()
    }

    fn shift_pictures_after_axis_shift(
        &mut self,
        shift: &MappedShift,
        pre_one_cell_sizes: &[(usize, f32, f32)],
    ) {
        if shift.n == 0 || self.pictures.is_empty() {
            return;
        }
        let rows = shift.axis == crate::refs::Axis::Row;
        let max_idx = shift.axis_limit() - 1;
        let min_at = if shift.insertions.is_empty() {
            shift.at
        } else {
            shift.insertions.first().copied().unwrap_or(shift.at)
        };
        let map_anchor_point = |v: u32| -> u32 {
            if let Some(m) = shift.map_bounded(v) {
                m
            } else if !shift.insertions.is_empty() {
                max_idx
            } else if shift.delete {
                shift.at.min(max_idx)
            } else {
                v.min(max_idx)
            }
        };
        let need_vis = self.pictures.iter().any(|p| {
            matches!(
                p.placement,
                crate::pic::PicturePlacement::OneCell { .. }
                    | crate::pic::PicturePlacement::TwoCell {
                        edit_as: crate::textbox::AnchorEditAs::OneCell
                    }
            )
        });
        let vis_cols = need_vis
            .then(|| crate::pic::visible_axis_cow(&self.cols, &self.hidden_cols, None));
        let vis_rows = need_vis.then(|| {
            crate::pic::visible_axis_cow(
                &self.rows,
                &self.hidden_rows,
                Some(&self.hidden_rows_user),
            )
        });
        let mut changed = false;
        for (idx, pic) in self.pictures.iter_mut().enumerate() {
            match pic.placement {
                crate::pic::PicturePlacement::Absolute { .. }
                | crate::pic::PicturePlacement::TwoCell {
                    edit_as: crate::textbox::AnchorEditAs::Absolute,
                } => {}
                crate::pic::PicturePlacement::OneCell { .. } => {
                    let (r1, c1, _, _) = pic.rect;
                    let (nr1, nc1) = if rows {
                        (map_anchor_point(r1), c1)
                    } else {
                        (r1, map_anchor_point(c1))
                    };
                    pic.rect.0 = nr1;
                    pic.rect.1 = nc1;
                    pic.reconcile_rect(vis_cols.as_ref().unwrap(), vis_rows.as_ref().unwrap());
                    changed |= (nr1, nc1) != (r1, c1);
                }
                crate::pic::PicturePlacement::TwoCell {
                    edit_as: crate::textbox::AnchorEditAs::OneCell,
                } => {
                    let (r1, c1, r2, c2) = pic.rect;
                    let (a1, a2) = if rows { (r1, r2) } else { (c1, c2) };
                    if a2 < min_at {
                        continue;
                    }
                    let rigid = shift
                        .map_bounded(a1)
                        .zip(shift.map_bounded(a2))
                        .filter(|&(na1, na2)| na2 >= na1 && na2 - na1 == a2 - a1);
                    if let Some((na1, na2)) = rigid {
                        let next = if rows {
                            (na1, c1, na2, c2)
                        } else {
                            (r1, na1, r2, na2)
                        };
                        if next != pic.rect {
                            pic.rect = next;
                            changed = true;
                        }
                    } else {
                        let (nr1, nc1) = if rows {
                            (map_anchor_point(r1), c1)
                        } else {
                            (r1, map_anchor_point(c1))
                        };
                        let (w_px, h_px) = pre_one_cell_sizes
                            .iter()
                            .find_map(|&(pi, w, h)| (pi == idx).then_some((w, h)))
                            .unwrap_or((0.0, 0.0));
                        let vc = vis_cols.as_ref().unwrap();
                        let vr = vis_rows.as_ref().unwrap();
                        let mut next_off = pic.off;
                        let next = if rows {
                            let y0 = vr.pos(nr1)
                                + crate::pic::clamp_cell_offset_px(pic.off[1], vr.size(nr1));
                            let y1 = y0 + h_px;
                            let nr2 = vr.index_at(y1).clamp(nr1, crate::sync::MAX_ROWS - 1);
                            next_off[3] = crate::pic::px_to_emu(
                                (y1 - vr.pos(nr2)).clamp(0.0, vr.size(nr2).max(0.0)),
                            );
                            (nr1, c1, nr2, c2)
                        } else {
                            let x0 = vc.pos(nc1)
                                + crate::pic::clamp_cell_offset_px(pic.off[0], vc.size(nc1));
                            let x1 = x0 + w_px;
                            let nc2 = vc.index_at(x1).clamp(nc1, crate::sync::MAX_COLS - 1);
                            next_off[2] = crate::pic::px_to_emu(
                                (x1 - vc.pos(nc2)).clamp(0.0, vc.size(nc2).max(0.0)),
                            );
                            (r1, nc1, r2, nc2)
                        };
                        if next != pic.rect || next_off != pic.off {
                            pic.rect = next;
                            pic.off = next_off;
                            changed = true;
                        }
                    }
                }
                crate::pic::PicturePlacement::TwoCell {
                    edit_as: crate::textbox::AnchorEditAs::TwoCell,
                } => {
                    let (r1, c1, r2, c2) = pic.rect;
                    let mut next_off = pic.off;
                    let next = if rows {
                        let nr1 = map_anchor_point(r1);
                        let nr2 = map_anchor_point(r2).max(nr1);
                        if nr1 == nr2 && r1 != r2 && next_off[1] > next_off[3] {
                            next_off[3] = next_off[1];
                        }
                        (nr1, c1, nr2, c2)
                    } else {
                        let nc1 = map_anchor_point(c1);
                        let nc2 = map_anchor_point(c2).max(nc1);
                        if nc1 == nc2 && c1 != c2 && next_off[0] > next_off[2] {
                            next_off[2] = next_off[0];
                        }
                        (r1, nc1, r2, nc2)
                    };
                    if next != pic.rect || next_off != pic.off {
                        pic.rect = next;
                        pic.off = next_off;
                        changed = true;
                    }
                }
            }
        }
        self.pictures_dirty |= changed;
    }

    fn shift_objects_and_page(&mut self, shift: &MappedShift) {
        if shift.n == 0 {
            return;
        }
        let rows = shift.axis == crate::refs::Axis::Row;
        let max_idx = shift.axis_limit() - 1;
        let map_anchor_point = |v: u32| -> u32 {
            if let Some(m) = shift.map_bounded(v) {
                m
            } else if !shift.insertions.is_empty() {
                // Repeated single insertions clamp an anchor at the last index.
                max_idx
            } else if shift.delete {
                shift.at.min(max_idx)
            } else {
                v.min(max_idx)
            }
        };
        if !self.textboxes.is_empty() {
            let mut changed = false;
            for tb in &mut self.textboxes {
                let (c1, dx1, r1, dy1) = tb.from;
                let (c2, dx2, r2, dy2) = tb.to;
                if rows {
                    let nr1 = map_anchor_point(r1);
                    let nr2 = map_anchor_point(r2).max(nr1);
                    let ndy2 = if nr1 == nr2 && r1 != r2 && dy1 > dy2 {
                        dy1
                    } else {
                        dy2
                    };
                    if (nr1, nr2, ndy2) != (r1, r2, dy2) {
                        tb.from = (c1, dx1, nr1, dy1);
                        tb.to = (c2, dx2, nr2, ndy2);
                        changed = true;
                    }
                } else {
                    let nc1 = map_anchor_point(c1);
                    let nc2 = map_anchor_point(c2).max(nc1);
                    let ndx2 = if nc1 == nc2 && c1 != c2 && dx1 > dx2 {
                        dx1
                    } else {
                        dx2
                    };
                    if (nc1, nc2, ndx2) != (c1, c2, dx2) {
                        tb.from = (nc1, dx1, r1, dy1);
                        tb.to = (nc2, ndx2, r2, dy2);
                        changed = true;
                    }
                }
            }
            self.textboxes_dirty |= changed;
        }
        if !self.foreign_anchors.is_empty() || !self.display_shapes.is_empty() {
            let shift_anchor = |edit_as: crate::textbox::AnchorEditAs,
                                from: &mut (u32, i64, u32, i64),
                                to: Option<&mut (u32, i64, u32, i64)>|
             -> bool {
                match edit_as {
                    crate::textbox::AnchorEditAs::Absolute => false,
                    crate::textbox::AnchorEditAs::OneCell => {
                        let (c1, dx1, r1, dy1) = *from;
                        if rows {
                            let nr1 = map_anchor_point(r1);
                            let mut changed = nr1 != r1;
                            *from = (c1, dx1, nr1, dy1);
                            if let Some(t) = to {
                                let (c2, dx2, r2, dy2) = *t;
                                let nr2 = nr1
                                    .saturating_add(r2.saturating_sub(r1))
                                    .min(crate::sync::MAX_ROWS - 1);
                                let ndy2 = if nr1 == nr2 && r1 != r2 && dy1 > dy2 {
                                    dy1
                                } else {
                                    dy2
                                };
                                let next_t = (c2, dx2, nr2, ndy2);
                                if next_t != *t {
                                    *t = next_t;
                                    changed = true;
                                }
                            }
                            changed
                        } else {
                            let nc1 = map_anchor_point(c1);
                            let mut changed = nc1 != c1;
                            *from = (nc1, dx1, r1, dy1);
                            if let Some(t) = to {
                                let (c2, dx2, r2, dy2) = *t;
                                let nc2 = nc1
                                    .saturating_add(c2.saturating_sub(c1))
                                    .min(crate::sync::MAX_COLS - 1);
                                let ndx2 = if nc1 == nc2 && c1 != c2 && dx1 > dx2 {
                                    dx1
                                } else {
                                    dx2
                                };
                                let next_t = (nc2, ndx2, r2, dy2);
                                if next_t != *t {
                                    *t = next_t;
                                    changed = true;
                                }
                            }
                            changed
                        }
                    }
                    crate::textbox::AnchorEditAs::TwoCell => {
                        let (c1, dx1, r1, dy1) = *from;
                        if rows {
                            let nr1 = map_anchor_point(r1);
                            let mut changed = nr1 != r1;
                            *from = (c1, dx1, nr1, dy1);
                            if let Some(t) = to {
                                let (c2, dx2, r2, dy2) = *t;
                                let nr2 = map_anchor_point(r2).max(nr1);
                                let ndy2 = if nr1 == nr2 && r1 != r2 && dy1 > dy2 {
                                    dy1
                                } else {
                                    dy2
                                };
                                let next_t = (c2, dx2, nr2, ndy2);
                                if next_t != *t {
                                    *t = next_t;
                                    changed = true;
                                }
                            }
                            changed
                        } else {
                            let nc1 = map_anchor_point(c1);
                            let mut changed = nc1 != c1;
                            *from = (nc1, dx1, r1, dy1);
                            if let Some(t) = to {
                                let (c2, dx2, r2, dy2) = *t;
                                let nc2 = map_anchor_point(c2).max(nc1);
                                let ndx2 = if nc1 == nc2 && c1 != c2 && dx1 > dx2 {
                                    dx1
                                } else {
                                    dx2
                                };
                                let next_t = (nc2, ndx2, r2, dy2);
                                if next_t != *t {
                                    *t = next_t;
                                    changed = true;
                                }
                            }
                            changed
                        }
                    }
                }
            };
            let mut changed = false;
            for fa in &mut self.foreign_anchors {
                changed |= shift_anchor(fa.edit_as, &mut fa.from, fa.to.as_mut());
            }
            self.foreign_anchors_dirty |= changed;
            for ds in &mut self.display_shapes {
                shift_anchor(ds.edit_as, &mut ds.from, Some(&mut ds.to));
            }
        }
        if !self.charts.is_empty() {
            let mut changed = false;
            for ch in &mut self.charts {
                let (r1, c1, r2, c2) = ch.anchor;
                let next = if ch.placement.is_free() {
                    if rows {
                        let nr1 = map_anchor_point(r1);
                        let nr2 = nr1
                            .saturating_add(r2.saturating_sub(r1))
                            .min(max_idx);
                        (nr1, c1, nr2, c2)
                    } else {
                        let nc1 = map_anchor_point(c1);
                        let nc2 = nc1
                            .saturating_add(c2.saturating_sub(c1))
                            .min(max_idx);
                        (r1, nc1, r2, nc2)
                    }
                } else if rows {
                    let nr1 = map_anchor_point(r1);
                    let nr2 = map_anchor_point(r2).max(nr1);
                    (nr1, c1, nr2, c2)
                } else {
                    let nc1 = map_anchor_point(c1);
                    let nc2 = map_anchor_point(c2).max(nc1);
                    (r1, nc1, r2, nc2)
                };
                if next != ch.anchor {
                    ch.anchor = next;
                    changed = true;
                }
            }
            self.charts_dirty |= changed;
        }
        // Page setup: print_area, title_rows/title_cols, row_breaks/col_breaks
        let mut page_changed = self.page.remap_print_areas(|(r1, c1, r2, c2)| {
            if rows {
                map_range_with_edge_pin(shift, r1, r2, true, false).map(|(a, b)| (a, c1, b, c2))
            } else {
                map_range_with_edge_pin(shift, c1, c2, true, false).map(|(a, b)| (r1, a, r2, b))
            }
        });
        if rows {
            if let Some((a, b)) = self.page.title_rows {
                let next = shift.map_range_bounded(a, b);
                if next != self.page.title_rows {
                    self.page.title_rows = next;
                    page_changed = true;
                }
            }
            if !self.page.row_breaks.is_empty() {
                let next: Vec<u32> = self
                    .page
                    .row_breaks
                    .iter()
                    .filter_map(|&b| shift.map_bounded(b))
                    .filter(|&b| b > 0)
                    .collect();
                if next != self.page.row_breaks {
                    self.page.row_breaks = next;
                    self.page.row_breaks.sort_unstable();
                    self.page.row_breaks.dedup();
                    page_changed = true;
                }
            }
        } else {
            if let Some((a, b)) = self.page.title_cols {
                let next = shift.map_range_bounded(a, b);
                if next != self.page.title_cols {
                    self.page.title_cols = next;
                    page_changed = true;
                }
            }
            if !self.page.col_breaks.is_empty() {
                let next: Vec<u32> = self
                    .page
                    .col_breaks
                    .iter()
                    .filter_map(|&b| shift.map_bounded(b))
                    .filter(|&b| b > 0)
                    .collect();
                if next != self.page.col_breaks {
                    self.page.col_breaks = next;
                    self.page.col_breaks.sort_unstable();
                    self.page.col_breaks.dedup();
                    page_changed = true;
                }
            }
        }
        self.page_dirty |= page_changed;
        // Rich text runs & ignored_errors (guarded so edits below them skip rebuilding HashMap/HashSet).
        let min_at = if shift.insertions.is_empty() {
            shift.at
        } else {
            shift.insertions.first().copied().unwrap_or(shift.at)
        };
        if !self.rich.is_empty()
            && self
                .rich
                .keys()
                .any(|&(r, c)| (if rows { r } else { c }) >= min_at)
        {
            let old = std::mem::take(&mut self.rich);
            let mut changed = false;
            let mut out = std::collections::HashMap::with_capacity(old.len());
            for ((r, c), runs) in old {
                let mapped = if rows {
                    shift.map_bounded(r).map(|nr| (nr, c))
                } else {
                    shift.map_bounded(c).map(|nc| (r, nc))
                };
                if let Some(nk) = mapped {
                    if nk != (r, c) {
                        changed = true;
                    }
                    out.insert(nk, runs);
                } else {
                    changed = true;
                }
            }
            self.rich = out.into();
            self.rich_dirty |= changed;
        }
        if !self.ignored_errors.is_empty()
            && self
                .ignored_errors
                .iter()
                .any(|&(r, c)| (if rows { r } else { c }) >= min_at)
        {
            let old = std::mem::take(&mut self.ignored_errors);
            let mut changed = false;
            let mut out = HashSet::with_capacity(old.len());
            for (r, c) in old {
                let mapped = if rows {
                    shift.map_bounded(r).map(|nr| (nr, c))
                } else {
                    shift.map_bounded(c).map(|nc| (r, nc))
                };
                if let Some(nk) = mapped {
                    if nk != (r, c) {
                        changed = true;
                    }
                    out.insert(nk);
                } else {
                    changed = true;
                }
            }
            self.ignored_errors = out.into();
            self.ignored_errors_dirty |= changed;
        }
        if !self.protected_ranges.is_empty() {
            let mut changed = false;
            for pr in &mut self.protected_ranges {
                let mut next_sq = Vec::with_capacity(pr.sqref.len());
                for &(r1, c1, r2, c2) in &pr.sqref {
                    let mapped = if rows {
                        map_range_with_edge_pin(shift, r1, r2, true, false)
                            .map(|(nr1, nr2)| (nr1, c1, nr2, c2))
                    } else {
                        map_range_with_edge_pin(shift, c1, c2, true, false)
                            .map(|(nc1, nc2)| (r1, nc1, r2, nc2))
                    };
                    if let Some(m) = mapped {
                        if m != (r1, c1, r2, c2) {
                            changed = true;
                        }
                        next_sq.push(m);
                    } else {
                        changed = true;
                    }
                }
                pr.sqref = next_sq;
            }
            self.protected_ranges.retain(|pr| !pr.sqref.is_empty());
            self.protected_ranges_dirty |= changed;
        }
    }

    fn shift_axis_metadata(&mut self, shift: &MappedShift) {
        let rows = shift.axis == crate::refs::Axis::Row;
        if shift.n == 0 { return; }
        let limit = shift.axis_limit();
        let min_at = if shift.insertions.is_empty() {
            shift.at
        } else {
            shift.insertions.first().copied().unwrap_or(shift.at)
        };
        crate::scenarios::shift_references(self, shift);
        let mut move_hidden = |hidden: &mut crate::layout::HiddenIndices| {
            if !hidden.is_empty() {
                let changed = if shift.insertions.is_empty() {
                    hidden.shift_axis_bounded(shift.at, shift.n, shift.delete, limit)
                } else {
                    hidden.remap_insertions(|pos| shift.map_bounded(pos))
                };
                self.layout_dirty |= changed;
            }
        };
        if rows {
            move_hidden(&mut self.hidden_rows);
            move_hidden(&mut self.hidden_rows_user);
            move_hidden(&mut self.auto_row_heights);
        } else {
            move_hidden(&mut self.hidden_cols);
        }
        let levels = if rows { &mut self.row_levels } else { &mut self.col_levels };
        if !levels.is_empty() && levels.keys().any(|&pos| pos >= min_at) {
            *levels = std::mem::take(levels)
                .into_iter()
                .filter_map(|(pos, level)| Some((shift.map_bounded(pos)?, level)))
                .collect();
            self.layout_dirty = true;
        }
        let map = if rows { &mut self.row_styles } else { &mut self.col_styles };
        if !map.is_empty() {
            let changed = if shift.insertions.is_empty() {
                map.shift_axis_bounded(shift.at, shift.n, shift.delete, limit)
            } else {
                map.remap_insertions(|pos| shift.map_bounded(pos))
            };
            if changed {
                if rows {
                    self.row_styles_dirty = true;
                } else {
                    self.col_styles_dirty = true;
                }
                self.styles_dirty = true;
            }
        }
    }

    fn shift_notes(&mut self, shift: &MappedShift) {
        if self.notes.is_empty() && self.threads.is_empty() {
            return;
        }
        let rows = shift.axis == crate::refs::Axis::Row;
        let min_at = if shift.insertions.is_empty() {
            shift.at
        } else {
            shift.insertions.first().copied().unwrap_or(shift.at)
        };
        if !self.notes.is_empty()
            && self
                .notes
                .keys()
                .any(|k| (if rows { k.row } else { k.col }) >= min_at)
        {
            let old = std::mem::take(&mut self.notes);
            let mut out = std::collections::HashMap::with_capacity(old.len());
            self.notes_dirty = true;
            for (k, mut v) in old {
                let pos = if rows { k.row } else { k.col };
                if let Some(np) = shift.map_bounded(pos) {
                    let key = if rows {
                        CellRef::new(np, k.col)
                    } else {
                        CellRef::new(k.row, np)
                    };
                    v.r = key.row;
                    v.c = key.col;
                    out.insert(key, v);
                }
            }
            self.notes = out.into();
        }
        if !self.threads.is_empty()
            && self
                .threads
                .keys()
                .any(|k| (if rows { k.row } else { k.col }) >= min_at)
        {
            let old = std::mem::take(&mut self.threads);
            let mut out = std::collections::HashMap::with_capacity(old.len());
            self.threads_dirty = true;
            for (k, mut v) in old {
                let pos = if rows { k.row } else { k.col };
                if let Some(np) = shift.map_bounded(pos) {
                    let key = if rows {
                        CellRef::new(np, k.col)
                    } else {
                        CellRef::new(k.row, np)
                    };
                    v.r = key.row;
                    v.c = key.col;
                    out.insert(key, v);
                }
            }
            self.threads = out.into();
        }
    }

    /// 迷你图跟着行列结构走：锚点格位移，同表的数据区一起位移；
    /// 锚点被删掉的那条直接丢弃（和 Excel 一致）。
    fn shift_sparklines(&mut self, shift: &MappedShift) {
        let rows = shift.axis == crate::refs::Axis::Row;
        if shift.n == 0 || self.sparklines.is_empty() {
            return;
        }
        let old = std::mem::take(&mut self.sparklines);
        let mut out = Vec::with_capacity(old.len());
        for mut sp in old {
            let anchor = if rows { sp.r } else { sp.c };
            let Some(na) = shift.map_bounded(anchor) else {
                continue;
            };
            if rows {
                sp.r = na;
            } else {
                sp.c = na;
            }
            if sp.source_sheet.is_none() {
                let (r1, c1, r2, c2) = sp.rect;
                if rows {
                    let Some((nr1, nr2)) = map_range_with_edge_pin(shift, r1, r2, false, false) else {
                        continue;
                    };
                    sp.rect = (nr1, c1, nr2, c2);
                } else {
                    let Some((nc1, nc2)) = map_range_with_edge_pin(shift, c1, c2, false, false) else {
                        continue;
                    };
                    sp.rect = (r1, nc1, r2, nc2);
                }
            }
            out.push(sp);
        }
        self.sparklines = out;
        self.sparklines_dirty = true;
    }

    fn shift_cf_with_rebase(&mut self, shift: &MappedShift, rebase_pre: bool) {
        let own_name = self.name.clone();
        self.cf_dirty |= !self.cf.blocks.is_empty();
        for block in &mut self.cf.blocks {
            let old_anchor = crate::transform::ranges_anchor(&block.ranges);
            shift_rule_ranges(&mut block.ranges, shift);
            if rebase_pre
                && let (Some((or, oc)), Some((nr, nc))) =
                    (old_anchor, crate::transform::ranges_anchor(&block.ranges))
                && let Some((pr, pc)) = inv_mapped_shift_cell(shift, nr, nc)
            {
                let (dr, dc) = (i64::from(pr) - i64::from(or), i64::from(pc) - i64::from(oc));
                crate::transform::translate_cf_block_rules(block, dr, dc, &own_name);
            }
        }
        self.cf.blocks.retain(|block| !block.ranges.is_empty());
    }

    fn shift_dv_with_rebase(&mut self, shift: &MappedShift, rebase_pre: bool) {
        let own_name = self.name.clone();
        self.dv_dirty |= !self.dv.is_empty();
        for rule in &mut self.dv {
            let old_anchor = crate::transform::ranges_anchor(&rule.ranges);
            shift_rule_ranges(&mut rule.ranges, shift);
            if rebase_pre
                && let (Some((or, oc)), Some((nr, nc))) =
                    (old_anchor, crate::transform::ranges_anchor(&rule.ranges))
                && let Some((pr, pc)) = inv_mapped_shift_cell(shift, nr, nc)
            {
                let (dr, dc) = (i64::from(pr) - i64::from(or), i64::from(pc) - i64::from(oc));
                crate::transform::translate_dv_formulas(rule, dr, dc, &own_name);
            }
        }
        self.dv.retain(|rule| !rule.ranges.is_empty());
    }
}

fn inv_mapped_shift_axis(shift: &MappedShift, new_v: u32) -> Option<u32> {
    let limit = shift.axis_limit();
    if new_v >= limit {
        return None;
    }
    if !shift.insertions.is_empty() {
        let (mut lo, mut hi) = (0u32, new_v);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if shift.map_bounded(mid).is_some_and(|v| v < new_v) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        return shift.map_bounded(lo).filter(|&v| v == new_v).map(|_| lo);
    }
    if shift.n == 0 {
        return Some(new_v);
    }
    if shift.delete {
        if new_v < shift.at {
            Some(new_v)
        } else {
            new_v.checked_add(shift.n).filter(|&v| v < limit)
        }
    } else if new_v < shift.at {
        Some(new_v)
    } else if new_v < shift.at.saturating_add(shift.n) {
        None
    } else {
        Some(new_v - shift.n)
    }
}

fn inv_mapped_shift_cell(shift: &MappedShift, row: u32, col: u32) -> Option<(u32, u32)> {
    match shift.axis {
        crate::refs::Axis::Row => inv_mapped_shift_axis(shift, row).map(|r| (r, col)),
        crate::refs::Axis::Col => inv_mapped_shift_axis(shift, col).map(|c| (row, c)),
    }
}

fn covers_row_span(ranges: &[(u32, u32, u32, u32)], r1: u32, r2: u32, col: u32) -> bool {
    if ranges
        .iter()
        .any(|&(a, c1, b, c2)| col >= c1 && col <= c2 && a <= r1 && b >= r2)
    {
        return true;
    }
    let mut cur = r1;
    loop {
        let Some(next_end) = ranges
            .iter()
            .filter(|&&(a, c1, b, c2)| col >= c1 && col <= c2 && a <= cur && b >= cur)
            .map(|&(_, _, b, _)| b)
            .max()
        else {
            return false;
        };
        if next_end >= r2 {
            return true;
        }
        cur = next_end + 1;
    }
}

/// Map an inclusive 1D range `[a, b]` while preserving full-axis (`0..=max_idx`)
/// coverage and optionally keeping edge-pinned (`hi == max_idx`) ranges pinned on insert.
fn map_range_with_edge_pin(
    shift: &MappedShift,
    a: u32,
    b: u32,
    allow_pinned_insert_end: bool,
    only_fixed_start_pin: bool,
) -> Option<(u32, u32)> {
    let max_idx = shift.axis_limit() - 1;
    let (lo, hi) = (a.min(b), a.max(b));
    if lo == 0 && hi == max_idx {
        return Some((0, max_idx));
    }
    if !shift.delete && allow_pinned_insert_end && hi == max_idx {
        let mapped_lo = shift.map_bounded(lo)?;
        if !only_fixed_start_pin || mapped_lo == lo {
            return Some((mapped_lo, max_idx));
        }
    }
    shift.map_range_bounded(lo, hi)
}

fn shift_rule_ranges(ranges: &mut Vec<(u32, u32, u32, u32)>, shift: &MappedShift) {
    ranges.retain_mut(|(r1, c1, r2, c2)| {
        let (first, last, limit) = match shift.axis {
            crate::refs::Axis::Row => (r1, r2, crate::sync::MAX_ROWS - 1),
            crate::refs::Axis::Col => (c1, c2, crate::sync::MAX_COLS - 1),
        };
        let (lo, hi) = ((*first).min(*last), (*first).max(*last));
        // A rule covering entire columns/rows continues to cover the entire axis.
        if lo == 0 && hi == limit {
            *first = 0;
            *last = limit;
            return true;
        }
        // On insert, Excel & WPS shift the start of CF/DV ranges and clamp the end
        // to the grid boundary (preserving bottom/right-pinned ranges like `A20:A1048576`).
        if !shift.delete {
            let Some(a) = shift.map_bounded(lo) else {
                return false;
            };
            let b = shift.map_bounded(hi).unwrap_or(limit);
            *first = a;
            *last = b;
            return true;
        }
        let Some((a, b)) = shift.map_range_bounded(lo, hi) else {
            return false;
        };
        *first = a;
        *last = b;
        true
    });
}

/// 行高/列宽的轴：插入删除时把后面的挪一挪（保持视觉位置）
impl crate::layout::Axis {
    pub fn insert_at(&mut self, at: u32, n: u32) {
        self.shift_axis(at, n, false);
    }

    pub fn delete_at(&mut self, at: u32, n: u32) {
        self.shift_axis(at, n, true);
    }
}

/// Reason a partial cell shift (`CellShift`) cannot safely execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellShiftConflict {
    InvalidTarget,
    Overflow,
    PartialMerge,
    Table,
    Pivot,
    ArrayOrSpill,
    AutoFilter,
    CombinedFilters,
    Chart,
    Sparkline,
    ProtectedRange,
    Scenario,
    PartialHyperlink,
}

impl CellShiftConflict {
    pub fn message(&self) -> &'static str {
        match self {
            Self::InvalidTarget => "插入/删除单元格的目标区域无效，未执行操作",
            Self::Overflow => "插入/删除区域超出工作表边界，无法移动单元格",
            Self::PartialMerge => "位移区域与合并单元格部分交叉，请先取消合并或改用整行/整列插入删除",
            Self::Table => "位移区域与表格对象相交，请改用整行/整列插入删除或先转换为普通区域",
            Self::Pivot => "位移区域与数据透视表相交，无法部分移动单元格",
            Self::ArrayOrSpill => "位移区域涉及数组公式或动态数组溢出区，无法部分移动单元格",
            Self::AutoFilter => "位移区域与自动筛选区域相交，请先关闭筛选或改用整行/整列插入删除",
            Self::CombinedFilters => "表格筛选和高级筛选共同隐藏了行，无法单独还原可见性。请先清除高级筛选，再删除表格筛选列",
            Self::Chart => "位移区域涉及图表数据源，无法部分移动单元格，请改用整行/整列插入删除",
            Self::Sparkline => "位移区域与迷你图数据源部分交叉或将导致数据源失效，请改用整行/整列插入删除",
            Self::ProtectedRange => "位移区域与允许编辑区域相交，请改用整行/整列插入删除",
            Self::Scenario => "位移区域涉及方案管理器可变单元格，无法部分移动单元格，请改用整行/整列插入删除",
            Self::PartialHyperlink => "位移区域与多格超链接区域部分交叉，请改用整行/整列插入删除",
        }
    }
}

impl std::fmt::Display for CellShiftConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// A local shift moves the selected rows or columns by the width or height of
/// the selection. The same geometry drives cell storage, references and bindings.
#[derive(Clone, Copy, Debug)]
pub struct CellShift {
    pub(crate) rect: (u32, u32, u32, u32),
    pub(crate) direction: crate::cells::Shift,
    pub(crate) insert: bool,
}

impl CellShift {
    pub fn new(rect: (u32, u32, u32, u32), direction: crate::cells::Shift, insert: bool) -> Self {
        Self { rect, direction, insert }
    }

    pub fn count(&self) -> u32 {
        let (r1, c1, r2, c2) = self.rect;
        if r1 > r2 || c1 > c2 || r2 >= crate::sync::MAX_ROWS || c2 >= crate::sync::MAX_COLS {
            return 0;
        }
        match self.direction {
            crate::cells::Shift::Vertical => r2 - r1 + 1,
            crate::cells::Shift::Horizontal => c2 - c1 + 1,
        }
    }

    pub(crate) fn moving_ray(&self) -> Option<(u32, u32, u32, u32)> {
        if self.count() == 0 {
            return None;
        }
        let (r1, c1, r2, c2) = self.rect;
        Some(match self.direction {
            crate::cells::Shift::Vertical => (r1, c1, crate::sync::MAX_ROWS - 1, c2),
            crate::cells::Shift::Horizontal => (r1, c1, r2, crate::sync::MAX_COLS - 1),
        })
    }

    /// Equal formula text can hide different cached amounts in manual mode.
    /// CoW diffs ignore those results. Both histories need the occupied cells
    /// whose results travelled with the contents of the moving band.
    pub(crate) fn shifted_manual_results<'a>(
        before: &'a crate::store::Store,
        after: &'a Sheet,
        ray: (u32, u32, u32, u32),
    ) -> impl Iterator<Item = crate::CellRef> + 'a {
        before.iter_rect_views(ray).filter_map(move |(key, old)| {
            (old.has_formula()
                && after.get_view(key.row, key.col).is_some_and(|now| {
                    old.same_input(&now) && old.value().as_ref() != now.value().as_ref()
                }))
            .then_some(key)
        })
    }

    pub(crate) fn preflight_objects(
        &self,
        wb: &crate::Workbook,
        sheet_idx: usize,
    ) -> Result<(), CellShiftConflict> {
        crate::participant::CoordParticipant::preflight_cell_shift_objects(wb, sheet_idx, self)
    }

    pub(crate) fn preflight_merges(&self, sheet: &Sheet) -> Result<(), CellShiftConflict> {
        crate::participant::CoordParticipant::preflight_cell_shift_merges(sheet, self)
    }

    pub(crate) fn shifted_merges(
        &self,
        merges: &[(u32, u32, u32, u32)],
    ) -> Option<Vec<(u32, u32, u32, u32)>> {
        let n = self.count();
        if n == 0 {
            return None;
        }
        let (r1, c1, r2, c2) = self.rect;
        let mut out = Vec::with_capacity(merges.len());
        for &m in merges {
            match (self.direction, self.insert) {
                (crate::cells::Shift::Vertical, true) => {
                    if m.0 >= r1 && m.1 >= c1 && m.3 <= c2 {
                        let nr2 = m.2.checked_add(n)?;
                        if nr2 >= crate::sync::MAX_ROWS {
                            return None;
                        }
                        out.push((m.0 + n, m.1, nr2, m.3));
                    } else {
                        out.push(m);
                    }
                }
                (crate::cells::Shift::Horizontal, true) => {
                    if m.0 >= r1 && m.2 <= r2 && m.1 >= c1 {
                        let nc2 = m.3.checked_add(n)?;
                        if nc2 >= crate::sync::MAX_COLS {
                            return None;
                        }
                        out.push((m.0, m.1 + n, m.2, nc2));
                    } else {
                        out.push(m);
                    }
                }
                (crate::cells::Shift::Vertical, false) => {
                    if m.1 >= c1 && m.3 <= c2 {
                        if m.0 >= r1 && m.2 < r1 + n {
                            continue;
                        }
                        if m.0 >= r1 + n {
                            out.push((m.0 - n, m.1, m.2 - n, m.3));
                            continue;
                        }
                    }
                    out.push(m);
                }
                (crate::cells::Shift::Horizontal, false) => {
                    if m.0 >= r1 && m.2 <= r2 {
                        if m.1 >= c1 && m.3 < c1 + n {
                            continue;
                        }
                        if m.1 >= c1 + n {
                            out.push((m.0, m.1 - n, m.2, m.3 - n));
                            continue;
                        }
                    }
                    out.push(m);
                }
            }
        }
        Some(out)
    }

    /// Validate that this partial cell shift can safely apply to `wb.sheets[sheet_idx]`.
    pub fn preflight(
        &self,
        wb: &crate::Workbook,
        sheet_idx: usize,
    ) -> Result<(), CellShiftConflict> {
        let tx = crate::transform::CoordTransform::from_cell_shift(sheet_idx, self);
        crate::participant::CoordParticipant::preflight_all(wb, &tx)
    }

    pub(crate) fn reference_shift(&self) -> crate::refs::Shift {
        let (r1, c1, r2, c2) = self.rect;
        let (axis, at, row_filter, col_filter) = match self.direction {
            crate::cells::Shift::Vertical => (crate::refs::Axis::Row, r1, None, Some((c1, c2))),
            crate::cells::Shift::Horizontal => (crate::refs::Axis::Col, c1, Some((r1, r2)), None),
        };
        crate::refs::Shift {
            axis,
            at,
            n: self.count(),
            delete: !self.insert,
            row_filter,
            col_filter,
            ..Default::default()
        }
    }

    /// Offline empty-ray check after preflight. Reuse the current sheet's
    /// formula scan from the write/lock check. Other workbooks and room
    /// operations are handled separately by the command owner.
    pub fn has_empty_ray_and_no_foreign_targets(&self, wb: &crate::Workbook, si: usize) -> bool {
        let Some(ray) = self.moving_ray() else {
            return false;
        };
        let Some(sheet) = wb.sheets.get(si) else {
            return false;
        };
        if sheet.iter_rect_views(ray).next().is_some()
            || sheet.styles.iter_rect(ray).next().is_some()
            || !sheet.arrays.is_empty()
            || !sheet.spill_shapes.is_empty()
            || !sheet.rich_vm.is_empty()
            || crate::participant::CoordParticipant::any_cell_shift_metadata(wb, si)
        {
            return false;
        }
        wb.sheets.iter().enumerate().all(|(index, candidate)| {
            index == si
                || self
                    .affected_formula_positions(candidate, &sheet.name)
                    .is_empty()
        })
    }

    /// Positions whose formula text this edit rewrites, including references outside the moved band.
    pub fn affected_formula_positions(&self, sheet: &Sheet, target_name: &str) -> Vec<(u32, u32)> {
        let transform = crate::transform::CoordTransform::from_cell_shift(0, self);
        let same_sheet = sheet.name.eq_ignore_ascii_case(target_name);
        let mut hoisted_shift = self.reference_shift();
        hoisted_shift.target_sheet = target_name.to_string();
        hoisted_shift.own_sheet = sheet.name.clone();
        let fast_foreign_ok = !same_sheet
            && !target_name.contains('\'')
            && target_name
                .chars()
                .all(|c| c.is_ascii() || (!c.is_uppercase() && !c.is_lowercase()));

        let cand_pages: Vec<(u32, &std::sync::Arc<crate::store::Page>)> = sheet
            .cells()
            .iter_pages()
            .filter(|(_, p)| p.may_have_formula && (same_sheet || p.may_have_qualified_formula))
            .collect();
        if cand_pages.is_empty() {
            return Vec::new();
        }
        let scan_page = |pi: u32, page: &crate::store::Page, out: &mut Vec<(u32, u32)>| {
            for (key, view) in page.formula_cells(pi) {
                let Some(fr) = view.formula_ref() else { continue; };
                if !same_sheet && !fr.contains_bang() {
                    continue;
                }
                let formula_cow = fr.as_cow();
                let formula = formula_cow.as_ref();
                if !same_sheet && (fast_foreign_ok && !formula.as_bytes().windows(target_name.len())
                        .any(|w| w.eq_ignore_ascii_case(target_name.as_bytes())))
                {
                    continue;
                }
                if transform.formula_may_be_affected(formula)
                    && crate::refs::rewrite(formula, &hoisted_shift) != formula
                {
                    out.push((key.row, key.col));
                }
            }
        };

        if cand_pages.len() < 16 {
            let mut out = Vec::new();
            for &(pi, page) in &cand_pages {
                scan_page(pi, page, &mut out);
            }
            return out;
        }
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
            .min(cand_pages.len() / 4);
        let chunk_size = cand_pages.len().div_ceil(workers);
        let mut parts: Vec<Vec<(u32, u32)>> = vec![Vec::new(); workers];
        std::thread::scope(|s| {
            for (chunk, dst) in cand_pages.chunks(chunk_size).zip(parts.iter_mut()) {
                let scan_ref = &scan_page;
                s.spawn(move || {
                    for &(pi, page) in chunk {
                        scan_ref(pi, page, dst);
                    }
                });
            }
        });
        let total: usize = parts.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for p in parts {
            out.extend(p);
        }
        out
    }

    /// Whether the edit would push occupied cells or their metadata outside the grid.
    pub fn would_overflow(&self, sheet: &Sheet) -> bool {
        let n = self.count();
        n == 0 || (self.insert && crate::cells::insert_would_overflow(sheet, self.rect, self.direction, n))
    }

    /// Returns false without changing the workbook when preflight fails.
    pub fn apply(&self, wb: &mut crate::Workbook, sheet_idx: usize) -> bool {
        if self.preflight(wb, sheet_idx).is_err() {
            return false;
        }
        let sheet = &mut wb.sheets[sheet_idx];
        let n = self.count();
        if self.insert {
            if !crate::cells::try_insert(sheet, self.rect, self.direction, n) {
                return false;
            }
        } else {
            crate::cells::delete(sheet, self.rect, self.direction, n);
        }
        self.update_references(wb, sheet_idx);
        true
    }

    /// Whether this shift would move, resize or drop a rule covering `ranges`.
    pub(crate) fn moves_rule_ranges(&self, ranges: &[(u32, u32, u32, u32)]) -> bool {
        use crate::cells::Shift;
        let (r1, c1, r2, c2) = self.rect;
        let (at, band, last) = match self.direction {
            Shift::Vertical => (r1, (c1, c2), crate::sync::MAX_ROWS - 1),
            Shift::Horizontal => (c1, (r1, r2), crate::sync::MAX_COLS - 1),
        };
        self.count() > 0
            && ranges.iter().any(|&(a, b, c, d)| {
                let (rows, cols) = ((a.min(c), a.max(c)), (b.min(d), b.max(d)));
                let (along, across) = match self.direction {
                    Shift::Vertical => (rows, cols),
                    Shift::Horizontal => (cols, rows),
                };
                // Whole rows and columns stay whole, and an end pinned to the grid stays there.
                across.1 >= band.0
                    && across.0 <= band.1
                    && along != (0, last)
                    && along.1 >= at
                    && (!self.insert || along.0 >= at || along.1 < last)
            })
    }

    fn update_references(&self, wb: &mut crate::Workbook, sheet_idx: usize) {
        let Some(target) = wb.sheets.get_mut(sheet_idx) else { return };
        if self.count() == 0 { return; }
        target.coordinates_shifted();
        crate::transform::CoordTransform::from_cell_shift(sheet_idx, self)
            .apply_workbook_references(wb);
    }
}

/// Update references and bindings after the caller has already moved the cells.
pub fn apply_cell_shift_wb(
    wb: &mut crate::model::Workbook, sheet_idx: usize, rect: (u32, u32, u32, u32),
    horizontal: bool, insert: bool,
) {
    let direction = if horizontal { crate::cells::Shift::Horizontal } else { crate::cells::Shift::Vertical };
    CellShift::new(rect, direction, insert).update_references(wb, sheet_idx);
}

pub fn biff8_row_op(sheet_idx: usize, op: &Structural) -> Option<crate::model::BiffRowOp> {
    use crate::model::BiffRowOp;
    match *op {
        Structural::InsertRows { at, n } if n > 0 => Some(BiffRowOp::InsertRows { sheet_idx, at, count: n }),
        Structural::DeleteRows { at, n } if n > 0 => Some(BiffRowOp::DeleteRows { sheet_idx, at, count: n }),
        Structural::InsertCols { at, n } if n > 0 => Some(BiffRowOp::InsertCols { sheet_idx, at, count: n }),
        Structural::DeleteCols { at, n } if n > 0 => Some(BiffRowOp::DeleteCols { sheet_idx, at, count: n }),
        _ => None,
    }
}

impl crate::model::Workbook {
    /// Replay missing metadata before installing the host's cells. Legacy BIFF8
    /// snapshots may omit defined names and other workbook references as well as
    /// the row journal. The reference pass also records pivot shifts exactly once.
    pub fn replay_snapshot_structure(&mut self, sheet_idx: usize, op: &Structural) {
        let rebase_pre = self.biff8_source.is_some()
            && self.path.is_some()
            && biff8_row_op(sheet_idx, op).is_some();
        let Some(sheet) = self.sheets.get_mut(sheet_idx) else { return };
        sheet.apply_structural_structure_only_inner(op, rebase_pre);
        if rebase_pre
            && let Some(row_op) = biff8_row_op(sheet_idx, op)
        {
            crate::transform::CoordTransform::from_structural(sheet_idx, op).apply_workbook_references(self);
            self.biff8_row_ops.push(row_op);
        }
    }
}

pub fn apply_structural_wb(wb: &mut crate::model::Workbook, sheet_idx: usize, op: &Structural) {
    apply_structural_wb_inner(wb, sheet_idx, op, true, false);
}

/// A forward user insertion continues borders between the two original neighboring bands.
pub(crate) fn apply_axis_edit(wb: &mut crate::model::Workbook, sheet_idx: usize, op: &Structural, inherit_borders: bool) {
    apply_structural_wb_inner(wb, sheet_idx, op, true, inherit_borders);
}

/// Metadata-only variant of [`apply_structural_wb`] for cell-less/style-less dry-run shells
/// (skips table calculated-column cell fill synthesis/writes while preserving exact metadata shifts).
pub(crate) fn apply_structural_wb_metadata_only(
    wb: &mut crate::model::Workbook,
    sheet_idx: usize,
    op: &Structural,
) {
    apply_structural_wb_inner(wb, sheet_idx, op, false, false);
}

fn apply_structural_wb_inner(
    wb: &mut crate::model::Workbook,
    sheet_idx: usize,
    op: &Structural,
    with_table_fills: bool,
    inherit_borders: bool,
) {
    let tx = crate::transform::CoordTransform::from_structural(sheet_idx, op);
    if tx.is_noop() || tx.preflight(wb).is_err() {
        return;
    }
    let Some(sheet) = wb.sheets.get_mut(sheet_idx) else { return; };
    // Remember whether any worksheet or table filter existed or lost a column criterion
    // before remapping, and whether an in-place Advanced Filter was active.
    let filters_before = sheet.filters().count();
    let removed_criterion = matches!(*op, Structural::DeleteCols { at, n }
        if sheet.filters().any(|f| {
            (at..at.saturating_add(n).min(crate::sync::MAX_COLS)).any(|col| f.has_col(col))
        }));
    let had_adv = sheet.has_in_place_advanced_filter(&wb.styles, wb.date_system);
    // Column shifts leave row coordinates intact. An in-place Advanced Filter
    // shares its row mask with table filters, including any overlapping rows.
    // Detect it before remapping, while the old table criteria still apply.
    let explicit_col_adv = (had_adv
        && matches!(*op, Structural::InsertCols { .. } | Structural::DeleteCols { .. }))
    .then(|| {
        let before_hidden = sheet.hidden_rows.clone();
        let before_filtered = sheet.filtered_rows(&wb.styles, wb.date_system);
        (before_hidden, before_filtered)
    });
    let borders = inherit_borders.then(|| InsertedBorders::plan(sheet, &wb.styles, op)).flatten();
    let mut deferred_fills = if let Structural::InsertRows { at, n } = *op {
        if with_table_fills {
            sheet.insert_rows_deferred_fills(at, n, true)
        } else {
            let shift = (Structural::InsertRows { at, n }).reference_shift();
            sheet.insert_mapped_rows_inner(&MappedShift { shift: &shift, insertions: &[] }, true, true);
            sheet.extend_table_dv_for_row_insert(at, n);
            sheet.adjust_tables_for_row_insert(at, n);
            Vec::new()
        }
    } else {
        sheet.apply_structural_with_rebase(op, true);
        Vec::new()
    };
    if let Some(borders) = borders {
        borders.apply(sheet, &mut wb.styles);
    }
    tx.apply_workbook_references(wb);
    let dropped_filter = wb.sheets[sheet_idx].filters().count() < filters_before;
    if !had_adv && (removed_criterion || dropped_filter) {
        let hidden = wb.filtered_rows_for_sheet(sheet_idx);
        let sheet = &mut wb.sheets[sheet_idx];
        if sheet.hidden_rows != hidden {
            sheet.hidden_rows = hidden;
            sheet.filter_dirty = true;
            sheet.layout_dirty = true;
        }
    } else if let Some((before_hidden, before_filtered)) = explicit_col_adv {
        let preserved = if removed_criterion || dropped_filter {
            let mut adv_only_ivs = Vec::with_capacity(before_hidden.intervals().len());
            for &(lo, hi) in before_hidden.intervals() {
                adv_only_ivs.extend(before_filtered.complement_in(lo, hi));
            }
            let surviving = wb.filtered_rows_for_sheet(sheet_idx);
            if adv_only_ivs.is_empty() && !dropped_filter {
                crate::layout::HiddenIndices::from_intervals(
                    before_hidden
                        .intervals()
                        .iter()
                        .chain(surviving.intervals())
                        .copied(),
                )
            } else {
                adv_only_ivs.extend_from_slice(surviving.intervals());
                crate::layout::HiddenIndices::from_intervals(adv_only_ivs)
            }
        } else {
            crate::layout::HiddenIndices::from_intervals(
                before_hidden
                    .intervals()
                    .iter()
                    .chain(wb.sheets[sheet_idx].hidden_rows.intervals())
                    .copied(),
            )
        };
        let sheet = &mut wb.sheets[sheet_idx];
        if sheet.hidden_rows != preserved {
            sheet.hidden_rows = preserved;
            sheet.filter_dirty = true;
        }
    }
    if wb.sheets[sheet_idx].hidden_rows.is_empty() {
        wb.sheets[sheet_idx].in_place_advanced_filter = false;
    }
    if !deferred_fills.is_empty() {
        if inherit_borders {
            wb.sheets[sheet_idx].fit_table_fill_borders(&mut wb.styles, &mut deferred_fills);
        }
        wb.sheets[sheet_idx].apply_table_row_fills(deferred_fills);
    }
    if wb.biff8_source.is_some() {
        wb.biff8_row_ops.extend(biff8_row_op(sheet_idx, op));
    }
}

/// 整工作簿级行移动：先在目标表执行无损行置换，再通过统一 `CoordTransform` 调度器同步
/// 全工作簿公式、条件格式（含 CFVO）、数据验证、图表、迷你图、透视表、自定义名称与数据源。
pub fn move_rows_wb(wb: &mut crate::model::Workbook, sheet_idx: usize, from: u32, n: u32, to: u32) {
    let Some(mv) = crate::refs::AxisMove::from_drop(crate::refs::Axis::Row, from, n, to) else { return };
    if sheet_idx >= wb.sheets.len() { return; }
    wb.sheets[sheet_idx].move_axis_inner(mv, false);
    crate::transform::CoordTransform::from_raw_axis_move(sheet_idx, mv)
        .apply_workbook_references(wb);
}

/// 整工作簿级列移动：先在目标表执行无损列置换，再通过统一 `CoordTransform` 调度器同步
/// 全工作簿公式、条件格式（含 CFVO）、数据验证、图表、迷你图、透视表、自定义名称与数据源。
pub fn move_cols_wb(wb: &mut crate::model::Workbook, sheet_idx: usize, from: u32, n: u32, to: u32) {
    let Some(mv) = crate::refs::AxisMove::from_drop(crate::refs::Axis::Col, from, n, to) else { return };
    if sheet_idx >= wb.sheets.len() { return; }
    wb.sheets[sheet_idx].move_axis_inner(mv, false);
    crate::transform::CoordTransform::from_raw_axis_move(sheet_idx, mv)
        .apply_workbook_references(wb);
}

/// The final entry is the grand total and shares the last group's original
/// boundary. Table calculated columns may inherit that newly inserted subtotal
/// row, so defer only the grand total insertion when a table intersects the edit.
pub(crate) fn insert_subtotal_rows(wb: &mut crate::model::Workbook, sheet_idx: usize, positions: &[u32]) {
    insert_rows_at_positions(wb, sheet_idx, positions, false);
}

pub(crate) fn insert_rows_at_positions(wb: &mut crate::model::Workbook, sheet_idx: usize, positions: &[u32], inherit_borders: bool) {
    let Some(&at) = positions.first() else { return };
    if crate::transform::CoordTransform::from_multi_insert(
        sheet_idx,
        crate::refs::Axis::Row,
        positions.to_vec(),
    )
    .preflight(wb)
    .is_err()
    {
        return;
    }
    if positions.len() == 1 {
        apply_structural_wb_inner(wb, sheet_idx, &Structural::InsertRows { at, n: 1 }, true, inherit_borders);
        return;
    }
    let last = *positions.last().unwrap();
    let sheet = &wb.sheets[sheet_idx];
    let inherits = sheet.tables.iter().any(|t| t.range.0 < last && t.range.2.saturating_add(1) >= at);
    let grouped = if inherits { &positions[..positions.len() - 1] } else { positions };
    if !grouped.is_empty() {
        let mut shift = (Structural::InsertRows { at, n: 1 }).reference_shift();
        shift.own_sheet = sheet.name.clone();
        shift.target_sheet = sheet.name.clone();
        let borders: Vec<_> = grouped.iter().enumerate().filter(|_| inherit_borders).filter_map(|(i, &row)| {
            let mut plan = InsertedBorders::plan(sheet, &wb.styles, &Structural::InsertRows { at: row, n: 1 })?;
            plan.at += i as u32;
            Some(plan)
        }).collect();
        let mut fills = Vec::new();
        if inherits {
            for (i, &row) in grouped.iter().enumerate() {
                // Single insertions install their fills AFTER rewriting existing references.
                // The template already accounts for lower boundaries. Only rows inserted
                // above this new cell afterwards can shift its translated formula.
                for mut fill in sheet.capture_table_row_fills(row, 1, &grouped[i + 1..]) {
                    fill.row += i as u32;
                    if i != 0 {
                        // An empty MappedShift represents one ordinary insertion, not identity.
                        let prefix = MappedShift { shift: &shift, insertions: &grouped[..i] };
                        fill.formula = crate::refs::rewrite_mapped(&fill.formula, &prefix).into();
                    }
                    fills.push(fill);
                }
            }
        }
        let map = MappedShift { shift: &shift, insertions: grouped };
        let sheet = &mut wb.sheets[sheet_idx];
        sheet.insert_mapped_rows(&map, true);
        for plan in borders { plan.apply(sheet, &mut wb.styles); }
        let max_row = crate::sync::MAX_ROWS - 1;
        for table in &mut sheet.tables {
            let (r1, _, r2, _) = table.range;
            let Some(first) = map.map_bounded(r1) else { continue };
            // With no totals row, inserting immediately after the table expands it.
            let added = grouped.partition_point(|&r| r <= r2.saturating_add(u32::from(!table.totals_row))) as u32;
            let Some(end) = r2.checked_add(added).filter(|&v| v <= max_row) else { continue };
            sheet.tables_dirty |= (first, end) != (r1, r2);
            (table.range.0, table.range.2) = (first, end);
        }
        sheet.sync_table_filter_bounds();
        crate::transform::CoordTransform::from_multi_insert(
            sheet_idx,
            crate::refs::Axis::Row,
            grouped.to_vec(),
        )
        .apply_workbook_references(wb);
        if wb.biff8_source.is_some() {
            // Match CoordTransform::record_pivot_shifts: positions are expressed in
            // the original coordinates, so journal inserts from bottom to top.
            wb.biff8_row_ops.extend(grouped.iter().rev().map(|&at| {
                crate::model::BiffRowOp::InsertRows { sheet_idx, at, count: 1 }
            }));
        }
        if inherit_borders {
            wb.sheets[sheet_idx].fit_table_fill_borders(&mut wb.styles, &mut fills);
        }
        wb.sheets[sheet_idx].apply_table_row_fills(fills);
        wb.refresh_table_filter_rows(sheet_idx);
    }
    if inherits {
        let total = last + grouped.len() as u32;
        apply_structural_wb_inner(wb, sheet_idx, &Structural::InsertRows { at: total, n: 1 }, true, inherit_borders);
    }
}

/// Insert one column at each sorted original position in one pass. Cells, metadata and
/// workbook references move once instead of once per position; the result matches
/// inserting the positions one by one from right to left.
pub(crate) fn insert_cols_at_positions(wb: &mut crate::model::Workbook, sheet_idx: usize, positions: &[u32], inherit_borders: bool) {
    let Some(&at) = positions.first() else { return };
    if positions.len() == 1 {
        apply_structural_wb_inner(wb, sheet_idx, &Structural::InsertCols { at, n: 1 }, true, inherit_borders);
        return;
    }
    let tx = crate::transform::CoordTransform::from_multi_insert(
        sheet_idx,
        crate::refs::Axis::Col,
        positions.to_vec(),
    );
    if tx.preflight(wb).is_err() {
        return;
    }
    let Some(sheet) = wb.sheets.get_mut(sheet_idx) else { return };
    let explicit_rows = sheet
        .has_in_place_advanced_filter(&wb.styles, wb.date_system)
        .then(|| sheet.hidden_rows.clone());
    let shift = (Structural::InsertCols { at, n: 1 }).reference_shift();
    sheet.insert_mapped_cols(&MappedShift { shift: &shift, insertions: positions }, true);
    if inherit_borders {
        let has_any_border = (0..wb.styles.len()).any(|id| {
            wb.styles
                .get(id as u16)
                .border
                .iter()
                .any(|b| !b.is_none())
        });
        if has_any_border {
            let row_has_border = sheet.row_styles.spans().iter().any(|sp| {
                wb.styles
                    .get(sp.style_id)
                    .border
                    .iter()
                    .any(|b| !b.is_none())
            });
            let max_styled_col = if row_has_border {
                Some(crate::sync::MAX_COLS - 1)
            } else {
                let col_max = sheet.col_styles.spans().last().map(|sp| sp.end);
                let cell_max = sheet.styles.max_coords().map(|(_, c)| c);
                match (col_max, cell_max) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                }
            };
            if let Some(max_styled_col) = max_styled_col {
                // Replay each sequential plan in final coordinates, right to left. A run of
                // duplicate positions reads the original left neighbor and the column inserted
                // just before it, exactly as one-by-one insertion would.
                for (i, &q) in positions.iter().enumerate().rev() {
                    if q == 0 {
                        continue;
                    }
                    let first = positions.partition_point(|&p| p < q) as u32;
                    let left = q - 1 + first;
                    if left > max_styled_col {
                        continue;
                    }
                    let target = q + i as u32;
                    let right = (target + 1).min(crate::sync::MAX_COLS - 1);
                    if let Some(plan) =
                        InsertedBorders::plan_between(sheet, &wb.styles, left, right, target)
                    {
                        plan.apply(sheet, &mut wb.styles);
                    }
                }
            }
        }
    }
    tx.apply_workbook_references(wb);
    if wb.biff8_source.is_some() {
        wb.biff8_row_ops.extend(positions.iter().rev().map(|&at| {
            crate::model::BiffRowOp::InsertCols { sheet_idx, at, count: 1 }
        }));
    }
    if let Some(rows) = explicit_rows
        && rows != wb.sheets[sheet_idx].hidden_rows
    {
        let sheet = &mut wb.sheets[sheet_idx];
        sheet.hidden_rows = crate::layout::HiddenIndices::from_intervals(
            rows.intervals().iter().chain(sheet.hidden_rows.intervals()).copied(),
        );
        sheet.filter_dirty = true;
    }
}

/// 供撤销用：一行/一列里有哪些格子
pub fn collect_region(sheet: &Sheet, r1: u32, c1: u32, r2: u32, c2: u32) -> HashSet<CellRef> {
    sheet.iter_rect((r1, c1, r2, c2)).map(|(cref, _)| cref).collect()
}

/// Sorted, non-adjacent closed deletion intervals `[(lo_0, hi_0), ...]` (`lo_{j+1} >= hi_j + 2`)
/// with prefix deleted row counts for `O(log K)` coordinate/range remapping and `O(|formula| log K)`
/// single-pass formula rewriting.
#[derive(Clone, Debug)]
pub(crate) struct RowDeleteMap {
    pub(crate) intervals: Vec<(u32, u32)>,
    /// `prefix_deleted[i]` = total deleted rows across `intervals[..i]` (`len == intervals.len() + 1`).
    pub(crate) prefix_deleted: Vec<u32>,
    /// Only these columns move up (`None` = whole rows). Coordinate maps stay row-only;
    /// formula rewrites apply the same column rule as a partial `CellShift`.
    pub(crate) band: Option<(u32, u32)>,
}

impl RowDeleteMap {
    pub(crate) fn from_intervals(raw: &[(u32, u32)]) -> Option<Self> {
        let mut sorted: Vec<(u32, u32)> = raw.iter().copied().filter(|&(lo, hi)| lo <= hi).collect();
        if sorted.is_empty() {
            return None;
        }
        sorted.sort_unstable_by_key(|&(lo, _)| lo);
        let mut intervals: Vec<(u32, u32)> = Vec::with_capacity(sorted.len());
        for (lo, hi) in sorted {
            if let Some(last) = intervals.last_mut()
                && lo <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(hi);
            } else {
                intervals.push((lo, hi));
            }
        }
        let mut prefix_deleted = Vec::with_capacity(intervals.len() + 1);
        prefix_deleted.push(0);
        let mut acc = 0u32;
        for &(lo, hi) in &intervals {
            acc = acc.saturating_add(hi - lo + 1);
            prefix_deleted.push(acc);
        }
        Some(Self {
            intervals,
            prefix_deleted,
            band: None,
        })
    }

    pub(crate) fn with_band(mut self, band: (u32, u32)) -> Self {
        self.band = Some(band);
        self
    }

    #[inline]
    pub(crate) fn min_at(&self) -> u32 {
        self.intervals[0].0
    }

    /// Map a single row index in `O(log K)`; returns `None` if `r` falls inside a deleted interval.
    #[inline]
    pub(crate) fn map(&self, r: u32) -> Option<u32> {
        let k = self.intervals.partition_point(|&(lo, _)| lo <= r);
        if k > 0 && r <= self.intervals[k - 1].1 {
            return None;
        }
        Some(r - self.prefix_deleted[k])
    }

    /// Map a closed row range `[a, b]` (`O(log K)`), shrinking deleted edges or returning `None` if wholly deleted.
    #[inline]
    pub(crate) fn map_range(&self, a: u32, b: u32) -> Option<(u32, u32)> {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        let k_lo = self.intervals.partition_point(|&(start, _)| start <= lo);
        let first_surviving = if k_lo > 0 && lo <= self.intervals[k_lo - 1].1 {
            self.intervals[k_lo - 1].1.checked_add(1)?
        } else {
            lo
        };
        if first_surviving > hi {
            return None;
        }
        let k_hi = self.intervals.partition_point(|&(start, _)| start <= hi);
        let last_surviving = if k_hi > 0 && hi <= self.intervals[k_hi - 1].1 {
            self.intervals[k_hi - 1].0.checked_sub(1)?
        } else {
            hi
        };
        if first_surviving > last_surviving {
            return None;
        }
        Some((self.map(first_surviving)?, self.map(last_surviving)?))
    }

    /// Map a freeze boundary `fr` (matching sequential `DeleteRows`: `if fr >= at + n { fr - n } else { at.min(fr) }`).
    #[inline]
    pub(crate) fn map_freeze_or_clamp(&self, fr: u32) -> u32 {
        let k = self.intervals.partition_point(|&(lo, _)| lo <= fr);
        if k > 0 && fr <= self.intervals[k - 1].1 {
            self.intervals[k - 1].0 - self.prefix_deleted[k - 1]
        } else {
            fr - self.prefix_deleted[k]
        }
    }

    /// Coalesce contiguous deleted intervals that contain no row token mentioned in `texts`
    /// into a compact sequence of `(at, n)` shifts (`O(mentioned * log K)`).
    pub(crate) fn coalesced_steps_for_texts<'a>(
        &self,
        texts: impl IntoIterator<Item = &'a str>,
    ) -> Vec<(u32, u32)> {
        let mut mentioned: Vec<u32> = Vec::new();
        for text in texts {
            let bytes = text.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() {
                if bytes[i].is_ascii_digit() {
                    let mut val = 0u64;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        val = val.saturating_mul(10).saturating_add((bytes[i] - b'0') as u64);
                        i += 1;
                    }
                    if (1..=1_048_576).contains(&val) {
                        mentioned.push((val - 1) as u32);
                    }
                } else {
                    i += 1;
                }
            }
        }
        if mentioned.is_empty() {
            return Vec::new();
        }
        mentioned.sort_unstable();
        mentioned.dedup();
        let max_r = *mentioned.last().unwrap();
        let end_idx = self.intervals.partition_point(|&(lo, _)| lo <= max_r);
        if end_idx == 0 {
            return Vec::new();
        }
        let mut steps: Vec<(u32, u32)> = Vec::with_capacity(mentioned.len() * 2 + 1);
        let mut cur_idx = 0usize;
        for &r in &mentioned {
            if cur_idx >= end_idx {
                break;
            }
            let before_r =
                cur_idx + self.intervals[cur_idx..end_idx].partition_point(|&(_, hi)| hi < r);
            if before_r > cur_idx {
                let at = self.intervals[cur_idx].0;
                let n = self.prefix_deleted[before_r] - self.prefix_deleted[cur_idx];
                steps.push((at, n));
                cur_idx = before_r;
            }
            if cur_idx < end_idx && self.intervals[cur_idx].0 <= r && r <= self.intervals[cur_idx].1
            {
                let (lo, hi) = self.intervals[cur_idx];
                steps.push((lo, hi - lo + 1));
                cur_idx += 1;
            }
        }
        if cur_idx < end_idx {
            let at = self.intervals[cur_idx].0;
            let n = self.prefix_deleted[end_idx] - self.prefix_deleted[cur_idx];
            steps.push((at, n));
        }
        steps
    }

    /// Rewrite `formula` against all deleted intervals in `O(|formula| * log K)` by coalescing
    /// contiguous runs of intervals that do not contain any row token mentioned in `formula`.
    /// Pre-checks row bounds before allocating any `Shift` / `String`.
    pub(crate) fn rewrite_formula(&self, formula: &str, own_sheet: &str, target_sheet: &str) -> String {
        self.rewrite_formula_for_source(formula, own_sheet, target_sheet, false)
    }

    pub(crate) fn rewrite_formula_for_source(
        &self,
        formula: &str,
        own_sheet: &str,
        target_sheet: &str,
        biff8: bool,
    ) -> String {
        if !crate::transform::formula_may_be_affected_from(
            formula,
            crate::refs::Axis::Row,
            self.min_at(),
        ) {
            return formula.to_string();
        }
        let steps = self.coalesced_steps_for_texts([formula]);
        if steps.is_empty() {
            return formula.to_string();
        }
        let mut cur = formula.to_string();
        let mut sh = crate::refs::Shift {
            axis: crate::refs::Axis::Row,
            at: self.min_at(),
            n: 1,
            delete: true,
            col_filter: self.band,
            own_sheet: own_sheet.to_string(),
            target_sheet: target_sheet.to_string(),
            ..Default::default()
        };
        for &(at, n) in steps.iter().rev() {
            sh.at = at;
            sh.n = n;
            cur = crate::refs::rewrite_cell_for_source(&cur, &sh, biff8);
        }
        cur
    }

    /// Whole row and column commands (including room approval) must cover a
    /// fixed array's entire projection. Physical replay has a separate contract.
    pub(crate) fn slices_array(&self, sheet: &Sheet, axis: crate::refs::Axis) -> bool {
        sheet.arrays.iter().any(|&(_, (top, left, bottom, right))| match axis {
            crate::refs::Axis::Row => self.partially_slices_span(top, bottom),
            crate::refs::Axis::Col => self.partially_slices_span(left, right),
        })
    }

    pub(crate) fn single_delete_slices_array(
        sheet: &Sheet,
        axis: crate::refs::Axis,
        at: u32,
        n: u32,
    ) -> bool {
        if sheet.arrays.is_empty() || n == 0 {
            return false;
        }
        let limit = match axis {
            crate::refs::Axis::Row => crate::sync::MAX_ROWS,
            crate::refs::Axis::Col => crate::sync::MAX_COLS,
        };
        let end = at.saturating_add(n - 1).min(limit - 1);
        Self::from_intervals(&[(at, end)]).is_some_and(|del| del.slices_array(sheet, axis))
    }

    /// True iff `[r1, r2]` has some rows deleted and some rows surviving (partial slice).
    pub(crate) fn partially_slices_span(&self, r1: u32, r2: u32) -> bool {
        let (lo, hi) = if r1 <= r2 { (r1, r2) } else { (r2, r1) };
        match self.map_range(lo, hi) {
            None => false, // wholly deleted
            Some((nr1, nr2)) => {
                // Intact iff no row inside [lo, hi] was deleted (span length unchanged and lo survived).
                !(nr2 - nr1 == hi - lo && self.map(lo) == Some(nr1))
            }
        }
    }

    /// Find the smallest pre-delete row `old` such that `self.map(old) == Some(new)` in `O(log K)`.
    pub(crate) fn inverse_map(&self, new: u32) -> Option<u32> {
        let mut lo = 0usize;
        let mut hi = self.intervals.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let pre_deleted = self.prefix_deleted[mid];
            let interval_start_after = self.intervals[mid].0 - pre_deleted;
            if interval_start_after <= new {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let old = new.checked_add(self.prefix_deleted[lo])?;
        (old < crate::sync::MAX_ROWS && self.map(old) == Some(new)).then_some(old)
    }
}

impl Sheet {
    /// Return sorted disjoint closed intervals of visible rows in `[r1, r2]`
    /// (excluding filter `hidden_rows`, manual `hidden_rows_user`, and `0`-height `rows` spans)
    /// in `O(intervals + spans)` time.
    pub fn visible_row_intervals(&self, r1: u32, r2: u32) -> Vec<(u32, u32)> {
        if r1 > r2 {
            return Vec::new();
        }
        let mut hidden_raw: Vec<(u32, u32)> = Vec::new();
        for &(lo, hi) in self.hidden_rows.intervals() {
            if hi >= r1 && lo <= r2 {
                hidden_raw.push((lo.max(r1), hi.min(r2)));
            }
        }
        for &(lo, hi) in self.hidden_rows_user.intervals() {
            if hi >= r1 && lo <= r2 {
                hidden_raw.push((lo.max(r1), hi.min(r2)));
            }
        }
        for sp in self.rows.spans() {
            if sp.size <= 0.0 && sp.end >= r1 && sp.start <= r2 {
                hidden_raw.push((sp.start.max(r1), sp.end.min(r2)));
            }
        }
        if hidden_raw.is_empty() {
            return if self.rows.default_size() > 0.0 {
                vec![(r1, r2)]
            } else {
                Vec::new()
            };
        }
        let hidden = crate::layout::HiddenIndices::from_intervals(hidden_raw);
        hidden.complement_in(r1, r2)
    }

    /// Delete multiple sorted/unsorted closed row intervals `[(r1, r2), ...]` in a single pass
    /// over cells, styles, axis spans, hidden intervals, and sheet metadata (`O(affected_pages + K)`).
    pub fn delete_row_intervals(&mut self, intervals: &[(u32, u32)]) {
        self.delete_row_intervals_inner(intervals, false);
    }

    fn delete_row_intervals_inner(&mut self, intervals: &[(u32, u32)], rebase_pre: bool) {
        let Some(del_map) = RowDeleteMap::from_intervals(intervals) else {
            return;
        };
        self.separate_table_filter();
        if del_map.intervals.len() == 1 {
            let (lo, hi) = del_map.intervals[0];
            self.delete_rows_inner(lo, hi - lo + 1, true, rebase_pre);
            return;
        }
        let min_at = del_map.min_at();
        let remapped = self.prepare_row_remap(min_at, |r| del_map.map(r));
        self.coordinates_shifted();
        if !self.declared_dynamic_formulas.is_empty() {
            self.declared_dynamic_formulas = self.declared_dynamic_formulas.iter()
                .filter_map(|k| Some(CellRef::new(del_map.map(k.row)?, k.col))).collect();
        }

        if !self.arrays.is_empty() {
            for &(anchor, (r1, c1, r2, c2)) in &self.arrays {
                if r2 < min_at {
                    continue;
                }
                let area = u64::from(r2.saturating_sub(r1) + 1) * u64::from(c2.saturating_sub(c1) + 1);
                if area <= 4096 {
                    for r in r1..=r2 {
                        for c in c1..=c2 {
                            let key = CellRef::new(r, c);
                            if key != anchor && self.get_view(r, c).is_none_or(|cell| cell.formula().is_none()) {
                                self.spilled.insert(key);
                            }
                        }
                    }
                } else {
                    let keys: Vec<CellRef> = self
                        .iter_rect_views((r1, c1, r2, c2))
                        .filter_map(|(k, v)| (k != anchor && v.formula().is_none()).then_some(k))
                        .collect();
                    for key in keys {
                        self.spilled.insert(key);
                    }
                }
            }
        }
        if !self.spilled.is_empty() && self.spilled.iter().any(|k| k.row >= min_at) {
            self.spilled = self
                .spilled
                .iter()
                .filter_map(|key| Some(CellRef::new(del_map.map(key.row)?, key.col)))
                .collect();
        }
        let mut orphan_tails: Vec<(u32, u32, u32, u32)> = Vec::new();
        if !self.spill_shapes.is_empty()
            && self
                .spill_shapes
                .iter()
                .any(|(k, &(h, _))| k.row.saturating_add(h.saturating_sub(1)) >= min_at)
        {
            let mut next_shapes = crate::model::CellMetadata::default();
            for (&anchor, &(h, w)) in &self.spill_shapes {
                let Some(new_r) = del_map.map(anchor.row) else {
                    if h > 0 && w > 0 {
                        let r2 = anchor.row.saturating_add(h.saturating_sub(1));
                        let c2 = anchor.col.saturating_add(w.saturating_sub(1));
                        if let Some((nr1, nr2)) = del_map.map_range(anchor.row, r2) {
                            orphan_tails.push((nr1, anchor.col, nr2, c2));
                        }
                    }
                    continue;
                };
                let new_anchor = CellRef::new(new_r, anchor.col);
                if h == 0 || w == 0 {
                    next_shapes.insert(new_anchor, (0, 0));
                    continue;
                }
                let end = anchor.row.saturating_add(h.saturating_sub(1));
                let intact = del_map
                    .map_range(anchor.row, end)
                    .is_some_and(|(nr1, nr2)| nr1 == new_r && nr2 - nr1 + 1 == h);
                if intact {
                    next_shapes.insert(new_anchor, (h, w));
                } else {
                    let c2 = anchor.col.saturating_add(w.saturating_sub(1));
                    if let Some((nr1, nr2)) = del_map.map_range(anchor.row, end) {
                        orphan_tails.push((nr1, anchor.col, nr2, c2));
                    }
                    next_shapes.insert(new_anchor, (0, 0));
                }
            }
            self.spill_shapes = next_shapes;
        }
        let need_shift_link_keys = self
            .hyperlinks
            .iter()
            .any(|(&(r, _), link)| r.saturating_add(link.span.0) >= min_at);
        let need_shift_link_locs = self
            .hyperlinks
            .values()
            .any(|link| !link.external && link.target.is_empty() && !link.location.is_empty());
        if !self.hyperlinks.is_empty() && (need_shift_link_keys || need_shift_link_locs) {
            let own_name = self.name.clone();
            self.hyperlinks = std::mem::take(&mut self.hyperlinks)
                .into_iter()
                .filter_map(|((r, c), mut link)| {
                    if !link.external && link.target.is_empty() && !link.location.is_empty() {
                        let steps = del_map.coalesced_steps_for_texts([link.location.as_str()]);
                        if !steps.is_empty() {
                            let mut updated = link.location.clone();
                            let mut sh = crate::refs::Shift {
                                axis: crate::refs::Axis::Row,
                                delete: true,
                                ..Default::default()
                            };
                            for &(at, n) in steps.iter().rev() {
                                sh.at = at;
                                sh.n = n;
                                let ms = MappedShift { shift: &sh, insertions: &[] };
                                if let Some(next_loc) =
                                    shift_internal_link_location(&updated, &own_name, true, &ms, true)
                                {
                                    updated = next_loc;
                                }
                            }
                            if updated != link.location {
                                link.location = updated;
                                self.hyperlinks_dirty = true;
                            }
                        }
                    }
                    let end = r.saturating_add(link.span.0);
                    let moved = del_map.map_range(r, end);
                    self.hyperlinks_dirty |= moved != Some((r, end));
                    let (first, last) = moved?;
                    link.span.0 = last - first;
                    Some(((first, c), link))
                })
                .collect::<std::collections::HashMap<_, _>>()
                .into();
        }
        if !self.arrays.is_empty() {
            self.arrays = self
                .arrays
                .iter()
                .filter_map(|&(anchor, (r1, c1, r2, c2))| {
                    let row = del_map.map(anchor.row)?;
                    let (nr1, nr2) = del_map.map_range(r1, r2)?;
                    Some((CellRef::new(row, anchor.col), (nr1, c1, nr2, c2)))
                })
                .collect();
        }

        remapped.apply(self);
        self.clear_orphan_spill_tails(&orphan_tails);

        self.merges = self
            .merges
            .iter()
            .filter_map(|&(r1, c1, r2, c2)| {
                let (a, b) = del_map.map_range(r1, r2)?;
                (b > a || c2 > c1).then_some((a, c1, b, c2))
            })
            .collect();

        if !self.notes.is_empty() && self.notes.keys().any(|k| k.row >= min_at) {
            let old = std::mem::take(&mut self.notes);
            let mut out = std::collections::HashMap::with_capacity(old.len());
            self.notes_dirty = true;
            for (k, mut v) in old {
                if let Some(nr) = del_map.map(k.row) {
                    let key = CellRef::new(nr, k.col);
                    v.r = nr;
                    v.c = k.col;
                    out.insert(key, v);
                }
            }
            self.notes = out.into();
        }
        if !self.threads.is_empty() && self.threads.keys().any(|k| k.row >= min_at) {
            let old = std::mem::take(&mut self.threads);
            let mut out = std::collections::HashMap::with_capacity(old.len());
            self.threads_dirty = true;
            for (k, mut v) in old {
                if let Some(nr) = del_map.map(k.row) {
                    let key = CellRef::new(nr, k.col);
                    v.r = nr;
                    v.c = k.col;
                    out.insert(key, v);
                }
            }
            self.threads = out.into();
        }

        if !self.cf.blocks.is_empty() {
            let own_name = self.name.clone();
            self.cf_dirty = true;
            for block in &mut self.cf.blocks {
                let old_anchor = crate::transform::ranges_anchor(&block.ranges);
                block.ranges.retain_mut(|(r1, _, r2, _)| {
                    if *r1 == 0 && *r2 == 1_048_575 {
                        return true;
                    }
                    let Some((a, b)) = del_map.map_range(*r1, *r2) else {
                        return false;
                    };
                    *r1 = a;
                    *r2 = b;
                    true
                });
                if rebase_pre
                    && let (Some((or, oc)), Some((nr, nc))) =
                        (old_anchor, crate::transform::ranges_anchor(&block.ranges))
                    && let Some(pr) = del_map.inverse_map(nr)
                {
                    let (dr, dc) = (i64::from(pr) - i64::from(or), i64::from(nc) - i64::from(oc));
                    crate::transform::translate_cf_block_rules(block, dr, dc, &own_name);
                }
            }
            self.cf.blocks.retain(|b| !b.ranges.is_empty());
        }

        if !self.dv.is_empty() {
            let own_name = self.name.clone();
            self.dv_dirty = true;
            for rule in &mut self.dv {
                let old_anchor = crate::transform::ranges_anchor(&rule.ranges);
                rule.ranges.retain_mut(|(r1, _, r2, _)| {
                    if *r1 == 0 && *r2 == 1_048_575 {
                        return true;
                    }
                    let Some((a, b)) = del_map.map_range(*r1, *r2) else {
                        return false;
                    };
                    *r1 = a;
                    *r2 = b;
                    true
                });
                if rebase_pre
                    && let (Some((or, oc)), Some((nr, nc))) =
                        (old_anchor, crate::transform::ranges_anchor(&rule.ranges))
                    && let Some(pr) = del_map.inverse_map(nr)
                {
                    let (dr, dc) = (i64::from(pr) - i64::from(or), i64::from(nc) - i64::from(oc));
                    crate::transform::translate_dv_formulas(rule, dr, dc, &own_name);
                }
            }
            self.dv.retain(|r| !r.ranges.is_empty());
        }

        if !self.sparklines.is_empty() {
            let old = std::mem::take(&mut self.sparklines);
            let mut out = Vec::with_capacity(old.len());
            for mut sp in old {
                let Some(na) = del_map.map(sp.r) else {
                    continue;
                };
                sp.r = na;
                if sp.source_sheet.is_none() {
                    let (r1, c1, r2, c2) = sp.rect;
                    let Some((a, b)) = del_map.map_range(r1, r2) else {
                        continue;
                    };
                    sp.rect = (a, c1, b, c2);
                }
                out.push(sp);
            }
            self.sparklines = out;
            self.sparklines_dirty = true;
        }

        if let Some((fr, fc)) = self.freeze {
            self.freeze = Some((del_map.map_freeze_or_clamp(fr), fc));
        }

        let pre_pic_sizes = self.snapshot_one_cell_two_cell_picture_sizes();
        self.layout_dirty |= self.rows.shift_delete_intervals(&del_map.intervals);
        // Single-pass remap of scenarios, filter, tables, objects, page setup, rich, ignored_errors,
        // and protected_ranges (eliminates O(K * objects) per-interval loop on filtered deletes).
        if !self.scenarios.is_empty() {
            for &(lo, hi) in del_map.intervals.iter().rev() {
                let sh = (Structural::DeleteRows {
                    at: lo,
                    n: hi - lo + 1,
                })
                .reference_shift();
                let ms = MappedShift { shift: &sh, insertions: &[] };
                crate::scenarios::shift_references(self, &ms);
            }
        }
        self.separate_table_filter();
        if let Some(f) = &mut self.filter {
            let has_sibling_table_filter = self.tables.iter().any(|t| t.filter.is_some());
            if del_map.map(f.range.0).is_none() {
                self.filter = None;
                if !has_sibling_table_filter {
                    self.hidden_rows.clear();
                }
                self.filter_dirty = true;
                self.layout_dirty = true;
            } else if let Some(moved) = del_map.map_range(f.range.0, f.range.2) {
                if (f.range.0, f.range.2) != moved {
                    (f.range.0, f.range.2) = moved;
                    self.filter_dirty = true;
                }
            } else {
                self.filter = None;
                if !has_sibling_table_filter {
                    self.hidden_rows.clear();
                }
                self.filter_dirty = true;
                self.layout_dirty = true;
            }
        }
        if !self.tables.is_empty() {
            let mut changed = false;
            self.tables.retain_mut(|t| {
                let (r1, _, r2, _) = t.range;
                if let Some((nr1, nr2)) = del_map.map_range(r1, r2) {
                    if (nr1, nr2) != (r1, r2) {
                        t.range.0 = nr1;
                        t.range.2 = nr2;
                        changed = true;
                    }
                    true
                } else {
                    self.filter_dirty |= t.filter.is_some();
                    changed = true;
                    false
                }
            });
            self.tables_dirty |= changed;
            self.sync_table_filter_bounds();
        }
        let max_row = crate::sync::MAX_ROWS - 1;
        let map_anchor_point = |v: u32| del_map.map_freeze_or_clamp(v).min(max_row);
        if !self.textboxes.is_empty() {
            let mut changed = false;
            for tb in &mut self.textboxes {
                let (c1, dx1, r1, dy1) = tb.from;
                let (c2, dx2, r2, dy2) = tb.to;
                let nr1 = map_anchor_point(r1);
                let nr2 = map_anchor_point(r2).max(nr1);
                let ndy2 = if nr1 == nr2 && r1 != r2 && dy1 > dy2 {
                    dy1
                } else {
                    dy2
                };
                if (nr1, nr2, ndy2) != (r1, r2, dy2) {
                    tb.from = (c1, dx1, nr1, dy1);
                    tb.to = (c2, dx2, nr2, ndy2);
                    changed = true;
                }
            }
            self.textboxes_dirty |= changed;
        }
        if !self.foreign_anchors.is_empty() || !self.display_shapes.is_empty() {
            let shift_row_anchor = |edit_as: crate::textbox::AnchorEditAs,
                                    from: &mut (u32, i64, u32, i64),
                                    to: Option<&mut (u32, i64, u32, i64)>|
             -> bool {
                match edit_as {
                    crate::textbox::AnchorEditAs::Absolute => false,
                    crate::textbox::AnchorEditAs::OneCell => {
                        let (c1, dx1, r1, dy1) = *from;
                        let nr1 = map_anchor_point(r1);
                        let mut changed = nr1 != r1;
                        *from = (c1, dx1, nr1, dy1);
                        if let Some(t) = to {
                            let (c2, dx2, r2, dy2) = *t;
                            let nr2 = nr1.saturating_add(r2.saturating_sub(r1)).min(max_row);
                            let ndy2 = if nr1 == nr2 && r1 != r2 && dy1 > dy2 {
                                dy1
                            } else {
                                dy2
                            };
                            let next_t = (c2, dx2, nr2, ndy2);
                            if next_t != *t {
                                *t = next_t;
                                changed = true;
                            }
                        }
                        changed
                    }
                    crate::textbox::AnchorEditAs::TwoCell => {
                        let (c1, dx1, r1, dy1) = *from;
                        let nr1 = map_anchor_point(r1);
                        let mut changed = nr1 != r1;
                        *from = (c1, dx1, nr1, dy1);
                        if let Some(t) = to {
                            let (c2, dx2, r2, dy2) = *t;
                            let nr2 = map_anchor_point(r2).max(nr1);
                            let ndy2 = if nr1 == nr2 && r1 != r2 && dy1 > dy2 {
                                dy1
                            } else {
                                dy2
                            };
                            let next_t = (c2, dx2, nr2, ndy2);
                            if next_t != *t {
                                *t = next_t;
                                changed = true;
                            }
                        }
                        changed
                    }
                }
            };
            let mut changed = false;
            for fa in &mut self.foreign_anchors {
                changed |= shift_row_anchor(fa.edit_as, &mut fa.from, fa.to.as_mut());
            }
            self.foreign_anchors_dirty |= changed;
            for ds in &mut self.display_shapes {
                shift_row_anchor(ds.edit_as, &mut ds.from, Some(&mut ds.to));
            }
        }
        if !self.charts.is_empty() {
            let mut changed = false;
            for ch in &mut self.charts {
                let (r1, c1, r2, c2) = ch.anchor;
                let nr1 = map_anchor_point(r1);
                let nr2 = if ch.placement.is_free() {
                    nr1.saturating_add(r2.saturating_sub(r1))
                        .min(crate::sync::MAX_ROWS - 1)
                } else {
                    map_anchor_point(r2).max(nr1)
                };
                let next = (nr1, c1, nr2, c2);
                if next != ch.anchor {
                    ch.anchor = next;
                    changed = true;
                }
            }
            self.charts_dirty |= changed;
        }
        let mut page_changed = self.page.remap_print_areas(|(r1, c1, r2, c2)| {
            if r1 == 0 && r2 == crate::sync::MAX_ROWS - 1 {
                Some((r1, c1, r2, c2))
            } else {
                del_map.map_range(r1, r2).map(|(a, b)| (a, c1, b, c2))
            }
        });
        if let Some((a, b)) = self.page.title_rows {
            let next = del_map.map_range(a, b);
            if next != self.page.title_rows {
                self.page.title_rows = next;
                page_changed = true;
            }
        }
        if !self.page.row_breaks.is_empty() {
            let next: Vec<u32> = self
                .page
                .row_breaks
                .iter()
                .filter_map(|&b| del_map.map(b))
                .filter(|&b| b > 0)
                .collect();
            if next != self.page.row_breaks {
                self.page.row_breaks = next;
                self.page.row_breaks.sort_unstable();
                self.page.row_breaks.dedup();
                page_changed = true;
            }
        }
        self.page_dirty |= page_changed;
        if !self.rich.is_empty() && self.rich.keys().any(|&(r, _)| r >= min_at) {
            let old = std::mem::take(&mut self.rich);
            let mut changed = false;
            let mut out = std::collections::HashMap::with_capacity(old.len());
            for ((r, c), runs) in old {
                if let Some(nr) = del_map.map(r) {
                    if nr != r {
                        changed = true;
                    }
                    out.insert((nr, c), runs);
                } else {
                    changed = true;
                }
            }
            self.rich = out.into();
            self.rich_dirty |= changed;
        }
        if !self.ignored_errors.is_empty() && self.ignored_errors.iter().any(|&(r, _)| r >= min_at) {
            let old = std::mem::take(&mut self.ignored_errors);
            let mut changed = false;
            let mut out = HashSet::with_capacity(old.len());
            for (r, c) in old {
                if let Some(nr) = del_map.map(r) {
                    if nr != r {
                        changed = true;
                    }
                    out.insert((nr, c));
                } else {
                    changed = true;
                }
            }
            self.ignored_errors = out.into();
            self.ignored_errors_dirty |= changed;
        }
        if !self.protected_ranges.is_empty() {
            let mut changed = false;
            for pr in &mut self.protected_ranges {
                let mut next_sq = Vec::with_capacity(pr.sqref.len());
                for &(r1, c1, r2, c2) in &pr.sqref {
                    if let Some((nr1, nr2)) = del_map.map_range(r1, r2) {
                        let m = (nr1, c1, nr2, c2);
                        if m != (r1, c1, r2, c2) {
                            changed = true;
                        }
                        next_sq.push(m);
                    } else {
                        changed = true;
                    }
                }
                pr.sqref = next_sq;
            }
            self.protected_ranges.retain(|pr| !pr.sqref.is_empty());
            self.protected_ranges_dirty |= changed;
        }
        self.layout_dirty |= self.hidden_rows.shift_delete_intervals(&del_map.intervals);
        self.layout_dirty |= self.hidden_rows_user.shift_delete_intervals(&del_map.intervals);
        self.layout_dirty |= self.auto_row_heights.shift_delete_intervals(&del_map.intervals);
        if !self.pictures.is_empty() {
            let need_vis = self.pictures.iter().any(|p| {
                matches!(
                    p.placement,
                    crate::pic::PicturePlacement::OneCell { .. }
                        | crate::pic::PicturePlacement::TwoCell {
                            edit_as: crate::textbox::AnchorEditAs::OneCell
                        }
                )
            });
            let vis_cols = need_vis
                .then(|| crate::pic::visible_axis_cow(&self.cols, &self.hidden_cols, None));
            let vis_rows = need_vis.then(|| {
                crate::pic::visible_axis_cow(
                    &self.rows,
                    &self.hidden_rows,
                    Some(&self.hidden_rows_user),
                )
            });
            let mut changed = false;
            for (idx, pic) in self.pictures.iter_mut().enumerate() {
                match pic.placement {
                    crate::pic::PicturePlacement::Absolute { .. }
                    | crate::pic::PicturePlacement::TwoCell {
                        edit_as: crate::textbox::AnchorEditAs::Absolute,
                    } => {}
                    crate::pic::PicturePlacement::OneCell { .. } => {
                        let (r1, _, _, _) = pic.rect;
                        let nr1 = map_anchor_point(r1);
                        pic.rect.0 = nr1;
                        pic.reconcile_rect(vis_cols.as_ref().unwrap(), vis_rows.as_ref().unwrap());
                        changed |= nr1 != r1;
                    }
                    crate::pic::PicturePlacement::TwoCell {
                        edit_as: crate::textbox::AnchorEditAs::OneCell,
                    } => {
                        let (r1, c1, r2, c2) = pic.rect;
                        if r2 < min_at {
                            continue;
                        }
                        let rigid = del_map
                            .map(r1)
                            .zip(del_map.map(r2))
                            .filter(|&(nr1, nr2)| nr2 >= nr1 && nr2 - nr1 == r2 - r1);
                        if let Some((nr1, nr2)) = rigid {
                            let next = (nr1, c1, nr2, c2);
                            if next != pic.rect {
                                pic.rect = next;
                                changed = true;
                            }
                        } else {
                            let nr1 = map_anchor_point(r1);
                            let h_px = pre_pic_sizes
                                .iter()
                                .find_map(|&(pi, _, h)| (pi == idx).then_some(h))
                                .unwrap_or(0.0);
                            let vr = vis_rows.as_ref().unwrap();
                            let y0 = vr.pos(nr1)
                                + crate::pic::clamp_cell_offset_px(pic.off[1], vr.size(nr1));
                            let y1 = y0 + h_px;
                            let nr2 = vr.index_at(y1).clamp(nr1, max_row);
                            let mut next_off = pic.off;
                            next_off[3] = crate::pic::px_to_emu(
                                (y1 - vr.pos(nr2)).clamp(0.0, vr.size(nr2).max(0.0)),
                            );
                            let next = (nr1, c1, nr2, c2);
                            if next != pic.rect || next_off != pic.off {
                                pic.rect = next;
                                pic.off = next_off;
                                changed = true;
                            }
                        }
                    }
                    crate::pic::PicturePlacement::TwoCell {
                        edit_as: crate::textbox::AnchorEditAs::TwoCell,
                    } => {
                        let (r1, c1, r2, c2) = pic.rect;
                        let nr1 = map_anchor_point(r1);
                        let nr2 = map_anchor_point(r2).max(nr1);
                        let next = (nr1, c1, nr2, c2);
                        let mut next_off = pic.off;
                        if nr1 == nr2 && r1 != r2 && next_off[1] > next_off[3] {
                            next_off[3] = next_off[1];
                        }
                        if next != pic.rect || next_off != pic.off {
                            pic.rect = next;
                            pic.off = next_off;
                            changed = true;
                        }
                    }
                }
            }
            self.pictures_dirty |= changed;
        }

        if !self.row_levels.is_empty() && self.row_levels.keys().any(|&r| r >= min_at) {
            self.row_levels = std::mem::take(&mut self.row_levels)
                .into_iter()
                .filter_map(|(r, lv)| Some((del_map.map(r)?, lv)))
                .collect();
            self.layout_dirty = true;
        }
        if self
            .row_styles
            .shift_delete_intervals_bounded(&del_map.intervals, crate::sync::MAX_ROWS)
        {
            self.row_styles_dirty = true;
            self.styles_dirty = true;
        }
        self.merges_dirty = true;
        self.freeze_dirty = true;
    }
}

/// Workbook-level single-pass deletion of multiple closed row intervals `[(r1, r2), ...]`
/// (for example deleting all visible rows in a filtered sheet without touching hidden rows).
pub fn delete_row_intervals_wb(
    wb: &mut crate::model::Workbook,
    sheet_idx: usize,
    intervals: &[(u32, u32)],
) {
    let Some(del_map) = RowDeleteMap::from_intervals(intervals) else {
        return;
    };
    if del_map.intervals.len() == 1 {
        let (lo, hi) = del_map.intervals[0];
        apply_structural_wb(
            wb,
            sheet_idx,
            &Structural::DeleteRows {
                at: lo,
                n: hi - lo + 1,
            },
        );
        return;
    }
    let Some(target_name) = wb.sheets.get(sheet_idx).map(|s| s.name.clone()) else {
        return;
    };
    let had_adv = wb.has_in_place_advanced_filter(sheet_idx);
    let filters_before = wb.sheets[sheet_idx].filters().count();
    wb.sheets[sheet_idx].delete_row_intervals_inner(&del_map.intervals, true);
    if !had_adv {
        if wb.sheets[sheet_idx].filters().count() < filters_before {
            let hidden = wb.filtered_rows_for_sheet(sheet_idx);
            let sh = &mut wb.sheets[sheet_idx];
            if sh.hidden_rows != hidden {
                sh.hidden_rows = hidden;
                sh.filter_dirty = true;
                sh.layout_dirty = true;
            }
        } else {
            wb.refresh_table_filter_rows_unchecked(sheet_idx);
        }
    }
    if wb.sheets[sheet_idx].hidden_rows.is_empty() {
        wb.sheets[sheet_idx].in_place_advanced_filter = false;
    }
    if wb.biff8_source.is_some() {
        for &(lo, hi) in del_map.intervals.iter().rev() {
            wb.biff8_row_ops.push(crate::model::BiffRowOp::DeleteRows {
                sheet_idx,
                at: lo,
                count: hi - lo + 1,
            });
        }
    }

    let biff8 = wb.biff8_source.is_some();
    for (si, sheet) in wb.sheets.iter_mut().enumerate() {
        let own_name = sheet.name.clone();
        let foreign = (!own_name.eq_ignore_ascii_case(&target_name)).then_some(target_name.as_str());
        let changed = sheet.cells_mut().rewrite_formulas_delete_intervals(
            foreign,
            &own_name,
            &target_name,
            &del_map.intervals,
            &del_map.prefix_deleted,
            del_map.band,
            biff8,
            |old| {
                let new = del_map.rewrite_formula_for_source(old, &own_name, &target_name, biff8);
                (new != old).then(|| new.into())
            },
        );
        sheet.edited |= changed;

        if !sheet.tables.is_empty() {
            let translate = |text: &str, dr: i64| {
                crate::refs::rewrite(
                    text,
                    &crate::refs::Shift {
                        translate: Some((dr, 0)),
                        own_sheet: own_name.clone(),
                        target_sheet: own_name.clone(),
                        ..Default::default()
                    },
                )
            };
            for table in &mut sheet.tables {
                if table.calculated_columns.is_empty() {
                    continue;
                }
                let (top, _, _, _) = table.range;
                let first = top + u32::from(table.header_row);
                let mut pre_delta = 0i64;
                let mut post_delta = 0i64;
                if own_name.eq_ignore_ascii_case(&target_name)
                    && let Some(old_top) = del_map.inverse_map(top)
                {
                    let old_first = old_top + u32::from(table.header_row);
                    if let Some(prior) = del_map.inverse_map(first) {
                        pre_delta = i64::from(prior) - i64::from(old_first);
                    } else if let Some(mapped) = del_map.map(old_first) {
                        post_delta = i64::from(first) - i64::from(mapped);
                    }
                }
                for name in &table.columns {
                    let Some(formula) = table.calculated_columns.get_mut(name) else {
                        continue;
                    };
                    let source = if pre_delta == 0 {
                        std::borrow::Cow::Borrowed(formula.as_str())
                    } else {
                        std::borrow::Cow::Owned(translate(formula, pre_delta))
                    };
                    let mut next = del_map.rewrite_formula(&source, &own_name, &target_name);
                    if post_delta != 0 {
                        next = translate(&next, post_delta);
                    }
                    if *formula != next {
                        *formula = next;
                        sheet.tables_dirty = true;
                    }
                }
            }
        }

        if si != sheet_idx && !sheet.hyperlinks.is_empty() {
            let mut updates: Vec<((u32, u32), String)> = Vec::new();
            for (&pos, link) in sheet.hyperlinks.iter() {
                if link.external || !link.target.is_empty() || link.location.is_empty() {
                    continue;
                }
                let steps = del_map.coalesced_steps_for_texts([link.location.as_str()]);
                if steps.is_empty() {
                    continue;
                }
                let mut updated = link.location.clone();
                let mut sh = crate::refs::Shift {
                    axis: crate::refs::Axis::Row,
                    delete: true,
                    ..Default::default()
                };
                for &(at, n) in steps.iter().rev() {
                    sh.at = at;
                    sh.n = n;
                    let ms = MappedShift {
                        shift: &sh,
                        insertions: &[],
                    };
                    if let Some(next_loc) =
                        shift_internal_link_location(&updated, &target_name, false, &ms, true)
                    {
                        updated = next_loc;
                    }
                }
                if updated != link.location {
                    updates.push((pos, updated));
                }
            }
            if !updates.is_empty() {
                for (pos, next) in updates {
                    if let Some(link) = sheet.hyperlinks.get_mut(&pos) {
                        link.location = next;
                    }
                }
                sheet.hyperlinks_dirty = true;
            }
        }

        for blk in sheet.cf.blocks.iter_mut() {
            for rule in blk.rules.iter_mut() {
                if rule
                    .kind
                    .rewrite_formulas(|f| del_map.rewrite_formula(f, &own_name, &target_name))
                {
                    sheet.cf_dirty = true;
                }
            }
        }
        for dv in sheet.dv.iter_mut() {
            let inline_list = dv.kind == crate::dv::DvKind::List
                && crate::dv::inline_list_literal(&dv.f1).is_some();
            let f1 = if inline_list {
                dv.f1.clone()
            } else {
                del_map.rewrite_formula(&dv.f1, &own_name, &target_name)
            };
            let f2 = del_map.rewrite_formula(&dv.f2, &own_name, &target_name);
            sheet.dv_dirty |= dv.f1 != f1 || dv.f2 != f2;
            (dv.f1, dv.f2) = (f1, f2);
        }
        if !sheet.charts.is_empty() {
            let mut sh = crate::refs::Shift {
                axis: crate::refs::Axis::Row,
                at: del_map.min_at(),
                n: 1,
                delete: true,
                target_sheet: target_name.clone(),
                own_sheet: own_name.clone(),
                ..Default::default()
            };
            for ch in sheet.charts.iter_mut() {
                let old_cat = (!ch.hidden_categories.is_empty())
                    .then(|| ch.primary_category_ref())
                    .flatten();
                let steps = del_map.coalesced_steps_for_texts(
                    [
                        ch.source_range.as_str(),
                        ch.title_ref.as_str(),
                        ch.x_axis.title_ref.as_str(),
                        ch.y_axis.title_ref.as_str(),
                        ch.y2_axis.title_ref.as_str(),
                    ]
                    .into_iter()
                    .chain(ch.extra_refs.iter().map(String::as_str))
                    .chain(ch.series.iter().flat_map(|s| {
                        [
                            s.name_ref.as_str(),
                            s.cat_ref.as_str(),
                            s.val_ref.as_str(),
                            s.size_ref.as_str(),
                            s.raw_ser_ext.as_str(),
                        ]
                        .into_iter()
                        .chain(s.raw_custom_err_bars.iter().map(String::as_str))
                    })),
                );
                for &(at, n) in steps.iter().rev() {
                    sh.at = at;
                    sh.n = n;
                    let ms = MappedShift {
                        shift: &sh,
                        insertions: &[],
                    };
                    if ch.rewrite_refs_with(|r| crate::refs::rewrite_mapped(r, &ms)) {
                        sheet.charts_dirty = true;
                    }
                }
                if old_cat.is_some()
                    && ch.remap_hidden_categories_with(
                        old_cat.as_ref(),
                        &target_name,
                        &own_name,
                        |r, c| del_map.map(r).map(|nr| (nr, c)),
                    )
                {
                    sheet.charts_dirty = true;
                }
            }
        }
        for tb in sheet.textboxes.iter_mut() {
            if tb.rewrite_textlink(|r| del_map.rewrite_formula(r, &own_name, &target_name)) {
                sheet.textboxes_dirty = true;
            }
        }
        for sp in sheet.sparklines.iter_mut() {
            if !sp
                .source_sheet
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(&target_name))
            {
                continue;
            }
            let (r1, c1, r2, c2) = sp.rect;
            if let Some((a, b)) = del_map.map_range(r1, r2) {
                sp.rect = (a, c1, b, c2);
            } else {
                let fallback = del_map.map_freeze_or_clamp(r1);
                sp.rect = (fallback, c1, fallback, c2);
            }
            sheet.sparklines_dirty = true;
        }
    }

    crate::external::remap_sources(wb, sheet_idx, crate::refs::Axis::Row, None, |lo, hi| del_map.map_range(lo, hi));
    for &(lo, hi) in del_map.intervals.iter().rev() {
        wb.pivot_shifts
            .push((target_name.clone(), 0, lo, hi - lo + 1, true));
    }

    for (_, local, text) in wb.names.iter_mut() {
        let own = match local {
            Some(i) => wb.sheets.get(*i).map(|s| s.name.clone()).unwrap_or_default(),
            None => String::new(),
        };
        let nt = del_map.rewrite_formula(text, &own, &target_name);
        if nt != *text {
            *text = nt;
            wb.names_dirty = true;
        }
    }

    let map_rect = |(r1, c1, r2, c2): (u32, u32, u32, u32)| {
        if r1 > r2 || c1 > c2 {
            return None;
        }
        del_map.map_range(r1, r2).map(|(a, b)| (a, c1, b, c2))
    };
    let map_source_rect = |(r1, c1, r2, c2): (u32, u32, u32, u32)| {
        if r1 > r2 || c1 > c2 {
            return None;
        }
        if r1 == 0 && r2 == crate::sync::MAX_ROWS - 1 {
            return Some((r1, c1, r2, c2));
        }
        del_map.map_range(r1, r2).map(|(a, b)| (a, c1, b, c2))
    };
    let target_sid = wb.sheets[sheet_idx].identity;
    wb.pivots.retain_mut(|p| {
        let is_src = p.source_sheet_id == Some(target_sid)
            || p.source_sheet.eq_ignore_ascii_case(&target_name);
        if is_src {
            let Some(new_src) = map_source_rect(p.spec.source) else {
                if let Some(part) = p.imported_part.take() {
                    wb.pivots_removed_parts.push(part);
                }
                return false;
            };
            p.spec.source = new_src;
            if p.imported_part.is_none() {
                p.modified = true;
            }
        }
        if p.target_sheet == sheet_idx {
            let Some(new_out) = map_rect(p.rect) else {
                if let Some(part) = p.imported_part.take() {
                    wb.pivots_removed_parts.push(part);
                }
                return false;
            };
            p.anchor = (new_out.0, new_out.1);
            p.rect = new_out;
            p.last_meta.anchor = p.anchor;
            p.last_meta.rect = new_out;
            p.last_meta.filter_buttons.retain_mut(|b| {
                if let Some((nr, _)) = del_map.map_range(b.row, b.row) {
                    b.row = nr;
                    true
                } else {
                    false
                }
            });
            p.last_meta.collapse_buttons.retain_mut(|b| {
                if let Some((nr, _)) = del_map.map_range(b.row, b.row) {
                    b.row = nr;
                    true
                } else {
                    false
                }
            });
            if p.imported_part.is_none() {
                p.modified = true;
            }
        }
        true
    });
    wb.external_pivots.retain_mut(|p| {
        if p.sheet_id != target_sid {
            return true;
        }
        let Some(new_rect) = map_rect(p.rect) else {
            wb.pivots_removed_parts.push(p.part.clone());
            return false;
        };
        p.rect = new_rect;
        true
    });
    wb.bump_coord_epoch();
}

/// Result of unhiding one or more row/column intervals on a sheet.
#[derive(Clone, Debug)]
pub struct HiddenAxisUnhideResult {
    pub removed: Vec<u32>,
    pub restored_sizes: Vec<(u32, Option<f32>, Option<f32>)>,
    pub fallback_size: f32,
    pub total: usize,
}

impl crate::model::Workbook {
    /// Replace `hidden_rows_user` on `sheet_idx` and mark layout dirty.
    pub fn apply_hidden_rows_user(&mut self, sheet_idx: usize, candidate: crate::layout::HiddenIndices) {
        if let Some(sh) = self.sheets.get_mut(sheet_idx) {
            sh.hidden_rows_user = candidate;
            sh.layout_dirty = true;
        }
    }

    /// Replace `hidden_cols` on `sheet_idx` and mark layout dirty.
    pub fn apply_hidden_cols(&mut self, sheet_idx: usize, candidate: crate::layout::HiddenIndices) {
        if let Some(sh) = self.sheets.get_mut(sheet_idx) {
            sh.hidden_cols = candidate;
            sh.layout_dirty = true;
        }
    }

    /// Unhide manually hidden or zero-height rows covering `coalesced` intervals (expanding to
    /// adjacent hidden runs when a selected interval contains no hidden rows itself).
    pub fn unhide_row_intervals(
        &mut self,
        sheet_idx: usize,
        coalesced: &[(u32, u32)],
        has_net: bool,
    ) -> Result<HiddenAxisUnhideResult, &'static str> {
        let Some(sh) = self.sheets.get_mut(sheet_idx) else {
            return Err("目标工作表不存在");
        };
        let fallback_h = if sh.rows.default_size() > 0.0 {
            sh.rows.default_size()
        } else {
            crate::layout::DEFAULT_ROW_H
        };
        let count_in = |lo: u32, hi: u32, sh: &crate::model::Sheet| -> (usize, usize) {
            let mut hid_n = 0usize;
            for &(a, b) in sh.hidden_rows_user.intervals() {
                if b < lo {
                    continue;
                }
                if a > hi {
                    break;
                }
                hid_n += (b.min(hi) - a.max(lo)) as usize + 1;
            }
            let mut zero_n = 0usize;
            for sp in sh.rows.spans() {
                if sp.size > 0.0 || sp.end < lo {
                    continue;
                }
                if sp.start > hi {
                    break;
                }
                let s = sp.start.max(lo);
                let e = sp.end.min(hi);
                for (c_lo, c_hi) in sh.hidden_rows.complement_in(s, e) {
                    zero_n += (c_hi - c_lo) as usize + 1;
                }
            }
            (hid_n, zero_n)
        };
        let mut raw_ranges: Vec<(u32, u32)> = Vec::new();
        for &(r1, r2) in coalesced {
            let (h0, z0) = count_in(r1, r2, sh);
            if h0 > 0 || z0 > 0 {
                raw_ranges.push((r1, r2));
            } else {
                let is_manual_or_zero = |r: u32| -> bool {
                    sh.hidden_rows_user.contains(&r)
                        || (sh.rows.size(r) <= 0.0 && !sh.hidden_rows.contains(&r))
                };
                let mut rr = r1;
                while rr > 0 && is_manual_or_zero(rr - 1) {
                    rr -= 1;
                }
                if rr < r1 {
                    raw_ranges.push((rr, r1 - 1));
                }
                let mut rr2 = r2;
                while rr2 < crate::sync::MAX_ROWS - 1 && is_manual_or_zero(rr2 + 1) {
                    rr2 += 1;
                }
                if rr2 > r2 {
                    raw_ranges.push((r2 + 1, rr2));
                }
            }
        }
        raw_ranges.sort_unstable();
        let mut ranges: Vec<(u32, u32)> = Vec::with_capacity(raw_ranges.len());
        for (lo, hi) in raw_ranges {
            if let Some(last) = ranges.last_mut()
                && lo <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(hi);
            } else {
                ranges.push((lo, hi));
            }
        }
        let mut total_hid = 0usize;
        let mut total_zero = 0usize;
        for &(lo, hi) in &ranges {
            let (h, z) = count_in(lo, hi, sh);
            total_hid += h;
            total_zero += z;
        }
        if total_hid == 0 && total_zero == 0 {
            return Err("所选区域没有隐藏行");
        }
        let est_total = total_hid.saturating_add(total_zero);
        if has_net && est_total > 100_000 {
            return Err("协作模式下单次最多取消隐藏 100,000 行，请缩小选区后分批操作");
        }
        let mut hid_rows: Vec<u32> = Vec::new();
        let mut zero_rows: Vec<u32> = Vec::new();
        let track_detail = est_total <= 200_000;
        for &(lo, hi) in &ranges {
            if track_detail {
                for &(a, b) in sh.hidden_rows_user.intervals() {
                    if b < lo {
                        continue;
                    }
                    if a > hi {
                        break;
                    }
                    hid_rows.extend(a.max(lo)..=b.min(hi));
                }
            }
            for sp in sh.rows.spans() {
                if sp.size > 0.0 || sp.end < lo {
                    continue;
                }
                if sp.start > hi {
                    break;
                }
                let s = sp.start.max(lo);
                let e = sp.end.min(hi);
                for (c_lo, c_hi) in sh.hidden_rows.complement_in(s, e) {
                    zero_rows.extend(c_lo..=c_hi);
                }
            }
        }
        for &(lo, hi) in &ranges {
            sh.hidden_rows_user.remove_range(lo, hi);
        }
        zero_rows.sort_unstable();
        zero_rows.dedup();
        let mut restored_heights: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
        for &r in &zero_rows {
            let cur = sh.rows.size(r);
            if cur <= 0.0 {
                restored_heights.push((r, Some(cur), Some(fallback_h)));
            }
        }
        if !restored_heights.is_empty() {
            sh.rows
                .set_many(restored_heights.iter().map(|&(r, _, _)| (r, fallback_h)));
        }
        sh.layout_dirty = true;
        let total = if track_detail {
            let mut uniq: Vec<u32> = hid_rows
                .iter()
                .copied()
                .chain(zero_rows.iter().copied())
                .collect();
            uniq.sort_unstable();
            uniq.dedup();
            uniq.len()
        } else {
            total_hid.max(total_zero)
        };
        Ok(HiddenAxisUnhideResult {
            removed: hid_rows,
            restored_sizes: restored_heights,
            fallback_size: fallback_h,
            total,
        })
    }

    /// Unhide hidden or zero-width columns covering `coalesced` intervals (expanding to
    /// adjacent hidden runs when a selected interval contains no hidden columns itself).
    pub fn unhide_col_intervals(
        &mut self,
        sheet_idx: usize,
        coalesced: &[(u32, u32)],
    ) -> Result<HiddenAxisUnhideResult, &'static str> {
        let Some(sh) = self.sheets.get_mut(sheet_idx) else {
            return Err("目标工作表不存在");
        };
        let fallback_w = if sh.cols.default_size() > 0.0 {
            sh.cols.default_size()
        } else {
            crate::layout::DEFAULT_COL_W
        };
        let collect_in = |lo: u32, hi: u32, sh: &crate::model::Sheet| -> (Vec<u32>, Vec<u32>) {
            let mut hid = Vec::new();
            for &(a, b) in sh.hidden_cols.intervals() {
                if b < lo {
                    continue;
                }
                if a > hi {
                    break;
                }
                hid.extend(a.max(lo)..=b.min(hi));
            }
            let mut zeros = Vec::new();
            for sp in sh.cols.spans() {
                if sp.size > 0.0 || sp.end < lo {
                    continue;
                }
                if sp.start > hi {
                    break;
                }
                zeros.extend(sp.start.max(lo)..=sp.end.min(hi));
            }
            (hid, zeros)
        };
        let mut raw_ranges: Vec<(u32, u32)> = Vec::new();
        for &(c1, c2) in coalesced {
            let (h0, z0) = collect_in(c1, c2, sh);
            if !h0.is_empty() || !z0.is_empty() {
                raw_ranges.push((c1, c2));
            } else {
                let is_hidden_or_zero = |c: u32| -> bool {
                    sh.hidden_cols.contains(&c) || sh.cols.size(c) <= 0.0
                };
                let mut cc = c1;
                while cc > 0 && is_hidden_or_zero(cc - 1) {
                    cc -= 1;
                }
                if cc < c1 {
                    raw_ranges.push((cc, c1 - 1));
                }
                let mut cc2 = c2;
                while cc2 < crate::sync::MAX_COLS - 1 && is_hidden_or_zero(cc2 + 1) {
                    cc2 += 1;
                }
                if cc2 > c2 {
                    raw_ranges.push((c2 + 1, cc2));
                }
            }
        }
        raw_ranges.sort_unstable();
        let mut ranges: Vec<(u32, u32)> = Vec::with_capacity(raw_ranges.len());
        for (lo, hi) in raw_ranges {
            if let Some(last) = ranges.last_mut()
                && lo <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(hi);
            } else {
                ranges.push((lo, hi));
            }
        }
        let mut hid_cols = Vec::new();
        let mut zero_cols = Vec::new();
        for &(lo, hi) in &ranges {
            let (h, z) = collect_in(lo, hi, sh);
            hid_cols.extend(h);
            zero_cols.extend(z);
        }
        hid_cols.sort_unstable();
        hid_cols.dedup();
        zero_cols.sort_unstable();
        zero_cols.dedup();
        if hid_cols.is_empty() && zero_cols.is_empty() {
            return Err("所选区域没有隐藏列");
        }
        let mut all_unhidden: Vec<u32> = hid_cols
            .iter()
            .copied()
            .chain(zero_cols.iter().copied())
            .collect();
        all_unhidden.sort_unstable();
        all_unhidden.dedup();
        for &(lo, hi) in &ranges {
            sh.hidden_cols.remove_range(lo, hi);
        }
        let mut restored_widths: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
        for &c in &all_unhidden {
            let cur = sh.cols.size(c);
            if cur <= 0.0 {
                restored_widths.push((c, Some(cur), Some(fallback_w)));
            }
        }
        if !restored_widths.is_empty() {
            sh.cols
                .set_many(restored_widths.iter().map(|&(c, _, _)| (c, fallback_w)));
        }
        sh.layout_dirty = true;
        Ok(HiddenAxisUnhideResult {
            removed: hid_cols,
            restored_sizes: restored_widths,
            fallback_size: fallback_w,
            total: all_unhidden.len(),
        })
    }
}

/// Apply custom row heights (`is_col == false`) or column widths (`is_col == true`)
/// to `wb.sheets[sheet_idx]` and mark layout dirty.
pub fn apply_axis_sizes(
    wb: &mut crate::model::Workbook,
    sheet_idx: usize,
    is_col: bool,
    sizes: &[(u32, f32)],
) {
    if sizes.is_empty() {
        return;
    }
    let Some(sheet) = wb.sheets.get_mut(sheet_idx) else {
        return;
    };
    if is_col {
        sheet.cols.set_many(sizes.iter().copied());
    } else {
        sheet.rows.set_many(sizes.iter().copied());
    }
    sheet.layout_dirty = true;
}

/// Validate strictly ascending, non-overlapping closed `(lo, hi)` column deletion intervals
/// and return adjacent-coalesced intervals after checking sheet protection, pivot partial-slice,
/// CSE array partial-slice, and Excel table partial-slice rules.
pub fn validate_delete_col_intervals_on_workbook(
    wb: &crate::model::Workbook,
    sheet: usize,
    intervals: &[(u32, u32)],
) -> Result<Vec<(u32, u32)>, String> {
    let sh = wb
        .sheets
        .get(sheet)
        .ok_or_else(|| "目标工作表不存在".to_string())?;
    if intervals.is_empty() {
        return Err("无效的批量删列区间".to_string());
    }
    let mut prev_hi: Option<u32> = None;
    let mut total: u64 = 0;
    let mut coalesced: Vec<(u32, u32)> = Vec::with_capacity(intervals.len());
    for &(lo, hi) in intervals {
        if lo > hi || hi >= crate::sync::MAX_COLS {
            return Err("无效的批量删列区间".to_string());
        }
        if let Some(p) = prev_hi
            && lo <= p
        {
            return Err("无效的批量删列区间".to_string());
        }
        total = total.saturating_add(u64::from(hi - lo) + 1);
        prev_hi = Some(hi);
        if let Some(last) = coalesced.last_mut()
            && lo == last.1.saturating_add(1)
        {
            last.1 = hi;
        } else {
            coalesced.push((lo, hi));
        }
    }
    if total == 0 || total >= u64::from(crate::sync::MAX_COLS) {
        return Err("不能删除工作表中的所有列".to_string());
    }
    if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet)
        && !prot.can(crate::protection::ProtOp::DeleteColumns)
    {
        return Err("工作表已受保护，不允许删除列".to_string());
    }
    let del = RowDeleteMap::from_intervals(&coalesced)
        .ok_or_else(|| "无效的批量删列区间".to_string())?;
    let pivot_partial = wb
        .pivots
        .iter()
        .any(|p| p.target_sheet == sheet && del.partially_slices_span(p.rect.1, p.rect.3))
        || wb
            .external_pivots
            .iter()
            .any(|p| p.sheet_id == sh.identity && del.partially_slices_span(p.rect.1, p.rect.3));
    if pivot_partial {
        return Err("不能更改数据透视表的该部分（请整体移动或删除透视表）".to_string());
    }
    if del.slices_array(sh, crate::refs::Axis::Col) {
        return Err("不能更改数组公式的一部分".to_string());
    }
    // Scalar deletion also checks whether removing a table criterion would
    // lose the in-place advanced filter mask. Check the complete command
    // before applying it. Only steps which can change a later such check
    // need a projection (the right-to-left order preserves left coordinates).
    if !sh.hidden_rows.is_empty() {
        let hits_criterion = |&(lo, hi): &(u32, u32)| {
            sh.filters().any(|filter| {
                (lo.max(filter.range.1)..=hi.min(filter.range.3)).any(|col| filter.has_col(col))
            })
        };
        if let Some(last) = coalesced.iter().position(hits_criterion) {
            let mut projected = None;
            for (i, &(lo, hi)) in coalesced.iter().enumerate().rev() {
                let op = Structural::DeleteCols {
                    at: lo,
                    n: hi - lo + 1,
                };
                let book = projected.as_ref().unwrap_or(wb);
                crate::transform::CoordTransform::from_structural(sheet, &op)
                    .preflight(book)
                    .map_err(|e| e.message().to_owned())?;
                if i == last {
                    break;
                }
                if projected.is_some()
                    || hits_criterion(&(lo, hi))
                    || sh.filters().any(|f| lo <= f.range.1 && hi >= f.range.3)
                {
                    apply_structural_wb(projected.get_or_insert_with(|| wb.clone()), sheet, &op);
                }
            }
        }
    }
    Ok(coalesced)
}

/// Workbook-level deletion of multiple closed column intervals `[(c1, c2), ...]`
/// in right-to-left order so earlier column coordinates remain invariant across steps.
pub fn delete_col_intervals_wb(
    wb: &mut crate::model::Workbook,
    sheet_idx: usize,
    intervals: &[(u32, u32)],
) {
    let Ok(coalesced) = validate_delete_col_intervals_on_workbook(wb, sheet_idx, intervals) else {
        return;
    };
    for &(lo, hi) in coalesced.iter().rev() {
        apply_structural_wb(
            wb,
            sheet_idx,
            &Structural::DeleteCols {
                at: lo,
                n: hi - lo + 1,
            },
        );
    }
}


#[cfg(test)]
mod wave5_structural_tests {
    use super::*;
    use crate::cf::{CfBlock, CfKind, CfOp, CfRule};
    use crate::dv::{DataValidation, DvKind};
    use crate::model::{Cell, CellRef, Sheet, Value, Workbook};

    #[test]
    fn hidden_950k_rows_structural_insert_preserves_single_span_fast() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "S1".into();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        wb.sheets[0].rows.hide_ranges(&[(10, 950_010)]);
        assert_eq!(wb.sheets[0].rows.spans().len(), 1);

        let t0 = std::time::Instant::now();
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 500, n: 5 });
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(elapsed_ms < 25.0, "expected O(spans) < 25 ms, got {elapsed_ms:.2} ms");
        assert!(
            wb.sheets[0].rows.spans().len() <= 2,
            "950k zero-height span must shift as intervals without expanding, got {}",
            wb.sheets[0].rows.spans().len()
        );
        assert_eq!(wb.sheets[0].rows.size(502), crate::layout::DEFAULT_ROW_H);
        assert_eq!(wb.sheets[0].rows.size(950_015), 0.0);
    }

    #[test]
    fn delete_row_intervals_wb_matches_reverse_sequential_delete_rows_and_visible_intervals() {
        let mut base = Workbook::new_blank();
        base.sheets[0].name = "明细".into();
        {
            let s = &mut base.sheets[0];
            s.hidden_rows = vec![(3, 5), (12, 14)].into();
            s.hidden_rows_user = vec![(5, 6), (20, 20)].into();
            assert_eq!(
                s.visible_row_intervals(2, 22),
                vec![(2, 2), (7, 11), (15, 19), (21, 22)]
            );
            for r in 0..32u32 {
                s.set(r, 0, Cell { value: Value::Text(format!("R{r}").into()), formula: None });
                s.set(r, 1, Cell { value: Value::Number((r + 1) as f64), formula: None });
                s.set(
                    r,
                    2,
                    Cell {
                        value: Value::Number(0.0),
                        formula: Some(format!("=B{}+SUM($B$2:$B$28)+B16", r + 1).into()),
                    },
                );
                if r % 3 == 0 {
                    s.set_style(r, 1, 4);
                    s.rows.set(r, 26.0);
                }
            }
            s.merge_range(7, 0, 10, 0);
            s.cf.blocks.push(CfBlock {
                // `(3, 1, 24, 1)` has BOTH endpoints inside deleted intervals `(2..=4)` and `(22..=25)`
                // while middle rows `5..=8`, `11..=13`, `17..=21` survive -> must shrink to `(2, 1, 13, 1)`!
                ranges: vec![(1, 1, 28, 1), (14, 1, 16, 1), (3, 1, 24, 1)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "10".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            s.dv.push(DataValidation {
                // `(2, 1, 26, 1)` has start deleted (`2` in `2..=4`) -> must shrink to `(2, 1, 14, 1)` without collapsing!
                ranges: vec![(2, 1, 26, 1), (3, 1, 24, 1)],
                kind: DvKind::List,
                f1: "\"A,B\"".into(),
                ..Default::default()
            });
            s.sparklines.push(crate::sparkline::Sparkline {
                r: 0,
                c: 3,
                source_sheet: None,
                rect: (3, 1, 24, 1),
                ..Default::default()
            });
            s.notes.insert(
                CellRef::new(18, 0),
                crate::notes::Note {
                    r: 18,
                    c: 0,
                    text: "note-18".into(),
                    author: "U".into(),
                },
            );
        }
        let mut summary = Sheet::new("汇总");
        summary.set(
            0,
            0,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=SUM(明细!B2:B30)+明细!B16+明细!B25".into()),
            },
        );
        summary.sparklines.push(crate::sparkline::Sparkline {
            r: 0,
            c: 1,
            source_sheet: Some("明细".into()),
            rect: (3, 1, 24, 1),
            ..Default::default()
        });
        base.sheets.push(summary);

        let intervals = [(2u32, 4u32), (9, 10), (14, 16), (22, 25)];
        let mut via_batch = base.clone();
        delete_row_intervals_wb(&mut via_batch, 0, &intervals);

        let mut via_seq = base.clone();
        for &(lo, hi) in intervals.iter().rev() {
            apply_structural_wb(
                &mut via_seq,
                0,
                &Structural::DeleteRows {
                    at: lo,
                    n: hi - lo + 1,
                },
            );
        }

        let s_batch = &via_batch.sheets[0];
        let s_seq = &via_seq.sheets[0];
        assert_eq!(s_batch.len(), s_seq.len());
        for r in 0..32u32 {
            for c in 0..3u32 {
                assert_eq!(s_batch.get(r, c), s_seq.get(r, c), "cell mismatch at ({r},{c})");
                assert_eq!(s_batch.style_of(r, c), s_seq.style_of(r, c), "style mismatch at ({r},{c})");
            }
            assert_eq!(s_batch.rows.size(r), s_seq.rows.size(r), "row height mismatch at {r}");
        }
        assert_eq!(s_batch.merges, s_seq.merges);
        assert_eq!(s_batch.cf.blocks[0].ranges, vec![(1, 1, 16, 1), (2, 1, 13, 1)]);
        assert_eq!(s_batch.cf.blocks[0].ranges, s_seq.cf.blocks[0].ranges);
        assert_eq!(s_batch.dv[0].ranges, vec![(2, 1, 14, 1), (2, 1, 13, 1)]);
        assert_eq!(s_batch.dv[0].ranges, s_seq.dv[0].ranges);
        assert_eq!(s_batch.sparklines[0].rect, (2, 1, 13, 1));
        assert_eq!(s_batch.sparklines, s_seq.sparklines);
        assert_eq!(via_batch.sheets[1].sparklines[0].rect, (2, 1, 13, 1));
        assert_eq!(via_batch.sheets[1].sparklines, via_seq.sheets[1].sparklines);
        assert_eq!(s_batch.hidden_rows.intervals(), s_seq.hidden_rows.intervals());
        assert_eq!(s_batch.hidden_rows_user.intervals(), s_seq.hidden_rows_user.intervals());
        assert_eq!(s_batch.notes, s_seq.notes);
        assert_eq!(via_batch.sheets[1].get(0, 0), via_seq.sheets[1].get(0, 0));
    }

    #[test]
    fn table_bottom_row_insert_extends_validation_rules_and_marks_dirty() {
        use crate::dv::{DataValidation, DvKind};
        use crate::table::Table;

        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.tables.push(Table {
            name: "Orders".into(),
            display: "Orders".into(),
            range: (1, 1, 4, 3), // B2:D5 (header row 1, data rows 2..=4)
            header_row: true,
            totals_row: false,
            columns: vec!["品名".into(), "类别".into(), "数量".into()],
            ..Default::default()
        });
        // Col C (2): exact table data range (2,2,4,2) -> should extend in-place to (2,2,5,2).
        // Col D (3) + Col E (4): wider range (2,3,4,4) -> must extend ONLY table col D (5,3,5,3), not col E!
        sh.dv = vec![
            DataValidation {
                ranges: vec![(2, 2, 4, 2)],
                kind: DvKind::List,
                f1: r#""普通常规,普通常规1""#.into(),
                ..Default::default()
            },
            DataValidation {
                ranges: vec![(2, 3, 4, 4)],
                kind: DvKind::Whole,
                f1: "1".into(),
                f2: "99".into(),
                ..Default::default()
            },
        ];
        sh.dv_dirty = false;

        let mut replica = sh.clone();
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 5, n: 1 });
        replica.apply_structural_structure_only(&Structural::InsertRows { at: 5, n: 1 });

        for s in [wb.sheet(0), &replica] {
            assert_eq!(s.tables[0].range, (1, 1, 5, 3));
            assert!(s.dv_dirty);
            assert_eq!(s.dv[0].ranges, vec![(2, 2, 5, 2)]);
            assert!(crate::dv::find(&s.dv, 5, 2).is_some(), "C6 should inherit list DV");
            assert!(crate::dv::find(&s.dv, 5, 3).is_some(), "D6 should inherit whole DV");
            assert!(crate::dv::find(&s.dv, 5, 4).is_none(), "E6 outside table must NOT get DV");
            assert!(crate::dv::find(&s.dv, 5, 1).is_none(), "B6 had no DV on B5");
        }

        // Totals-row table: inserting at `r2` (above totals row) extends DV; inserting at `r2 + 1` (below totals) does not.
        let mut wb2 = Workbook::new_blank();
        let sh2 = wb2.sheet_mut(0);
        sh2.tables.push(Table {
            name: "WithTotals".into(),
            display: "WithTotals".into(),
            range: (0, 0, 4, 1), // header 0, data 1..=3, totals 4
            header_row: true,
            totals_row: true,
            columns: vec!["A".into(), "B".into()],
            ..Default::default()
        });
        sh2.dv.push(DataValidation {
            ranges: vec![(1, 1, 3, 1)],
            kind: DvKind::List,
            f1: r#""是,否""#.into(),
            ..Default::default()
        });
        sh2.dv_dirty = false;
        apply_structural_wb(&mut wb2, 0, &Structural::InsertRows { at: 4, n: 2 });
        assert_eq!(wb2.sheet(0).tables[0].range, (0, 0, 6, 1));
        assert!(wb2.sheet(0).dv_dirty);
        assert_eq!(wb2.sheet(0).dv[0].ranges, vec![(1, 1, 5, 1)]);
        // Inserting below totals row (at row 7) must NOT extend table or DV.
        apply_structural_wb(&mut wb2, 0, &Structural::InsertRows { at: 7, n: 1 });
        assert_eq!(wb2.sheet(0).tables[0].range, (0, 0, 6, 1));
        assert_eq!(wb2.sheet(0).dv[0].ranges, vec![(1, 1, 5, 1)]);
    }

    #[test]
    fn delete_rows_and_cols_dropping_one_filter_preserves_sibling_table_and_adv_filter() {
        use crate::sort_filter::Filter;
        use crate::table::Table;

        let make_text = |s: &str| Cell {
            value: Value::Text(s.into()),
            formula: None,
        };
        let make_num = |n: f64| Cell {
            value: Value::Number(n),
            formula: None,
        };

        // 1. DeleteCols dropping Left table preserves Right table's active filter & hidden_rows.
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            for (r, (a, b)) in [("L", "X"), ("keep", "1"), ("drop", "2"), ("keep", "3")]
                .into_iter()
                .enumerate()
            {
                sh.set(r as u32, 0, make_text(a));
                sh.set(r as u32, 1, make_text(b));
            }
            for (r, (a, b)) in [("R", "Y"), ("ok", "1"), ("ok", "2"), ("hide", "3")]
                .into_iter()
                .enumerate()
            {
                sh.set(r as u32, 3, make_text(a));
                sh.set(r as u32, 4, make_text(b));
            }
            let mut f_left = Filter::new(0, 0, 3, 1);
            f_left.allows.insert(0, ["keep".to_string()].into_iter().collect());
            let mut f_right = Filter::new(0, 3, 3, 4);
            f_right.allows.insert(3, ["ok".to_string()].into_iter().collect());
            sh.tables.push(Table {
                name: "Left".into(),
                display: "Left".into(),
                range: (0, 0, 3, 1),
                header_row: true,
                columns: vec!["L".into(), "X".into()],
                filter: Some(Box::new(f_left)),
                ..Default::default()
            });
            sh.tables.push(Table {
                name: "Right".into(),
                display: "Right".into(),
                range: (0, 3, 3, 4),
                header_row: true,
                columns: vec!["R".into(), "Y".into()],
                filter: Some(Box::new(f_right)),
                ..Default::default()
            });
        }
        {
            let h = wb.filtered_rows_for_sheet(0);
            wb.sheet_mut(0).hidden_rows = h;
            assert!(wb.sheet(0).hidden_rows.contains(&2) && wb.sheet(0).hidden_rows.contains(&3));
        }
        apply_structural_wb(&mut wb, 0, &Structural::DeleteCols { at: 0, n: 2 });
        {
            let sh = wb.sheet(0);
            assert_eq!(sh.tables.len(), 1);
            assert_eq!(sh.tables[0].name, "Right");
            assert_eq!(sh.tables[0].range, (0, 1, 3, 2));
            assert!(!sh.hidden_rows.contains(&2), "dropped Left filter row must unhide");
            assert!(sh.hidden_rows.contains(&3), "surviving Right filter row must stay hidden");
        }

        // 2. DeleteRows & delete_row_intervals dropping Top table preserves Bot table's shifted filter hidden_rows.
        let make_stacked = || {
            let mut wb = Workbook::new_blank();
            {
                let sh = wb.sheet_mut(0);
                sh.set(0, 0, make_text("T"));
                sh.set(1, 0, make_text("keep"));
                sh.set(2, 0, make_text("drop"));
                sh.set(4, 0, make_text("B"));
                sh.set(5, 0, make_text("ok"));
                sh.set(6, 0, make_text("hide"));
                sh.set(7, 0, make_text("ok"));
                let mut f_top = Filter::new(0, 0, 2, 0);
                f_top.allows.insert(0, ["keep".to_string()].into_iter().collect());
                let mut f_bot = Filter::new(4, 0, 7, 0);
                f_bot.allows.insert(0, ["ok".to_string()].into_iter().collect());
                sh.tables.push(Table {
                    name: "Top".into(),
                    display: "Top".into(),
                    range: (0, 0, 2, 0),
                    header_row: true,
                    columns: vec!["T".into()],
                    filter: Some(Box::new(f_top)),
                    ..Default::default()
                });
                sh.tables.push(Table {
                    name: "Bot".into(),
                    display: "Bot".into(),
                    range: (4, 0, 7, 0),
                    header_row: true,
                    columns: vec!["B".into()],
                    filter: Some(Box::new(f_bot)),
                    ..Default::default()
                });
            }
            let h = wb.filtered_rows_for_sheet(0);
            wb.sheet_mut(0).hidden_rows = h;
            assert!(wb.sheet(0).hidden_rows.contains(&2) && wb.sheet(0).hidden_rows.contains(&6));
            wb
        };
        let mut wb_del_rows = make_stacked();
        apply_structural_wb(&mut wb_del_rows, 0, &Structural::DeleteRows { at: 0, n: 3 });
        assert_eq!(wb_del_rows.sheet(0).tables.len(), 1);
        assert_eq!(wb_del_rows.sheet(0).tables[0].range, (1, 0, 4, 0));
        assert!(
            wb_del_rows.sheet(0).hidden_rows.contains(&3),
            "Bot shifted row 6->3 must stay hidden after DeleteRows drops Top"
        );
        assert!(!wb_del_rows.sheet(0).hidden_rows.contains(&2));

        let mut wb_del_iv = make_stacked();
        delete_row_intervals_wb(&mut wb_del_iv, 0, &[(0, 2)]);
        assert_eq!(wb_del_iv.sheet(0).tables.len(), 1);
        assert_eq!(wb_del_iv.sheet(0).tables[0].range, (1, 0, 4, 0));
        assert!(
            wb_del_iv.sheet(0).hidden_rows.contains(&3),
            "Bot shifted row 6->3 must stay hidden after delete_row_intervals_wb drops Top"
        );

        // 3. DeleteCols dropping a table while In-Place Advanced Filter is active preserves adv filter hidden_rows.
        let mut wb_adv = Workbook::new_blank();
        {
            let sh = wb_adv.sheet_mut(0);
            sh.set(0, 0, make_text("T"));
            sh.set(1, 0, make_text("a"));
            sh.set(2, 0, make_text("b"));
            sh.tables.push(Table {
                name: "Side".into(),
                display: "Side".into(),
                range: (0, 0, 2, 0),
                header_row: true,
                columns: vec!["T".into()],
                filter: Some(Box::new(Filter::new(0, 0, 2, 0))),
                ..Default::default()
            });
            sh.set(0, 3, make_text("Val"));
            sh.set(1, 3, make_num(10.0));
            sh.set(2, 3, make_num(50.0));
            sh.set(0, 5, make_text("Val"));
            sh.set(1, 5, make_text(">20"));
        }
        wb_adv
            .run_in_place_advanced_filter(0, (0, 3, 2, 3), Some((0, 5, 1, 5)), false)
            .unwrap();
        assert!(wb_adv.has_in_place_advanced_filter(0));
        assert!(wb_adv.sheet(0).hidden_rows.contains(&1));
        apply_structural_wb(&mut wb_adv, 0, &Structural::DeleteCols { at: 0, n: 1 });
        assert!(wb_adv.sheet(0).tables.is_empty());
        assert!(
            wb_adv.sheet(0).hidden_rows.contains(&1),
            "active in-place advanced filter row must survive DeleteCols dropping unrelated table"
        );
    }

    #[test]
    fn ocr_h7_cf_dv_formula_rebasing_on_delete_permute_insert_and_intervals() {
        use crate::cf::{CfBlock, CfKind, CfRule};
        use crate::dv::{DataValidation, DvKind};

        // 1. Delete row 1 on A1:A5 rebases relative CF & DV formulas while keeping absolute/inline rules accurate.
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 4, 0)],
                rules: vec![
                    CfRule { kind: CfKind::Expr { formula: "=A1>0".into(), dxf: 0 }, stop: false, priority: 1 },
                    CfRule { kind: CfKind::Expr { formula: "=A1>$B$2".into(), dxf: 0 }, stop: false, priority: 2 },
                    CfRule { kind: CfKind::Expr { formula: "=A1>$B$1".into(), dxf: 0 }, stop: false, priority: 3 },
                ],
                pivot: false,
            });
            sh.dv.push(DataValidation {
                ranges: vec![(0, 0, 4, 0)],
                kind: DvKind::Custom,
                f1: "=A1>0".into(),
                ..Default::default()
            });
            sh.dv.push(DataValidation {
                ranges: vec![(0, 1, 4, 1)],
                kind: DvKind::List,
                f1: "\"A1,B1\"".into(),
                ..Default::default()
            });
        }
        apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 0, n: 1 });
        assert_eq!(wb.sheet(0).cf.blocks[0].ranges, vec![(0, 0, 3, 0)]);
        assert_eq!(
            wb.sheet(0).cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A1>0".into(), dxf: 0 }
        );
        assert_eq!(
            wb.sheet(0).cf.blocks[0].rules[1].kind,
            CfKind::Expr { formula: "=A1>$B$1".into(), dxf: 0 }
        );
        assert_eq!(
            wb.sheet(0).cf.blocks[0].rules[2].kind,
            CfKind::Expr { formula: "=A1>#REF!".into(), dxf: 0 }
        );
        assert_eq!(wb.sheet(0).dv[0].ranges, vec![(0, 0, 3, 0)]);
        assert_eq!(wb.sheet(0).dv[0].f1, "=A1>0");
        assert_eq!(wb.sheet(0).dv[1].f1, "\"A1,B1\"");

        // 2. Delete col A on A1:C1 rebases col-relative formulas.
        let mut wb_col = Workbook::new_blank();
        wb_col.sheet_mut(0).cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 0, 2)],
            rules: vec![CfRule {
                kind: CfKind::Expr { formula: "=A1>$B$1".into(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        apply_structural_wb(&mut wb_col, 0, &Structural::DeleteCols { at: 0, n: 1 });
        assert_eq!(wb_col.sheet(0).cf.blocks[0].ranges, vec![(0, 0, 0, 1)]);
        assert_eq!(
            wb_col.sheet(0).cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A1>$A$1".into(), dxf: 0 }
        );

        // 3. Permute row 1 -> row 4 and col A -> col D rebase relative anchor while moving absolute ref.
        let mut wb_perm = Workbook::new_blank();
        wb_perm.sheet_mut(0).cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 4, 0)],
            rules: vec![CfRule {
                kind: CfKind::Expr { formula: "=A1>$B$1".into(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        move_rows_wb(&mut wb_perm, 0, 0, 1, 4);
        assert_eq!(
            wb_perm.sheet(0).cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A1>$B$4".into(), dxf: 0 }
        );

        let mut wb_perm_c = Workbook::new_blank();
        wb_perm_c.sheet_mut(0).cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 0, 4)],
            rules: vec![CfRule {
                kind: CfKind::Expr { formula: "=A1>$A$2".into(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        move_cols_wb(&mut wb_perm_c, 0, 0, 1, 4);
        assert_eq!(
            wb_perm_c.sheet(0).cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A1>$D$2".into(), dxf: 0 }
        );

        // 4. Insert row 1 on full-column A:A keeps relative A1 anchored at A1 without corrupting foreign Sheet2!B1.
        let mut wb_full = Workbook::new_blank();
        wb_full.sheets.push(Sheet::new("Sheet2"));
        wb_full.sheet_mut(0).cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, crate::sync::MAX_ROWS - 1, 0)],
            rules: vec![
                CfRule { kind: CfKind::Expr { formula: "=A1>$B$1".into(), dxf: 0 }, stop: false, priority: 1 },
                CfRule { kind: CfKind::Expr { formula: "=A1>Sheet2!B1".into(), dxf: 0 }, stop: false, priority: 2 },
            ],
            pivot: false,
        });
        apply_structural_wb(&mut wb_full, 0, &Structural::InsertRows { at: 0, n: 1 });
        assert_eq!(
            wb_full.sheet(0).cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A1>$B$2".into(), dxf: 0 }
        );
        assert_eq!(
            wb_full.sheet(0).cf.blocks[0].rules[1].kind,
            CfKind::Expr { formula: "=A1>Sheet2!B1".into(), dxf: 0 }
        );

        // 5. `delete_row_intervals_wb` rebases CF & DV across multi-interval deletes.
        let mut wb_iv = Workbook::new_blank();
        wb_iv.sheet_mut(0).cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 4, 0)],
            rules: vec![CfRule {
                kind: CfKind::Expr { formula: "=A1>$B$4".into(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        wb_iv.sheet_mut(0).dv.push(DataValidation {
            ranges: vec![(0, 0, 4, 0)],
            kind: DvKind::Custom,
            f1: "=A1>$B$4".into(),
            ..Default::default()
        });
        delete_row_intervals_wb(&mut wb_iv, 0, &[(0, 0), (2, 2)]);
        assert_eq!(wb_iv.sheet(0).cf.blocks[0].ranges, vec![(0, 0, 2, 0)]);
        assert_eq!(
            wb_iv.sheet(0).cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A1>$B$2".into(), dxf: 0 }
        );
        assert_eq!(wb_iv.sheet(0).dv[0].ranges, vec![(0, 0, 2, 0)]);
        assert_eq!(wb_iv.sheet(0).dv[0].f1, "=A1>$B$2");
    }

    #[test]
    fn ocr_h7_cell_shift_shifts_cf_dv_ranges_rebases_formulas_and_roundtrips_patch() {
        use crate::cf::{CfBlock, CfKind, CfRule};
        use crate::dv::{DataValidation, DvKind};
        use crate::cell_shift_patch::CellShiftPatch;

        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            // Block 0: A1:A5 wholly in band col A
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 4, 0)],
                rules: vec![CfRule {
                    kind: CfKind::Expr { formula: "=A1>0".into(), dxf: 0 },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            // Block 1: A1:B2 spanning band col A into col B
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 1, 1)],
                rules: vec![CfRule {
                    kind: CfKind::Expr { formula: "=A1>0".into(), dxf: 0 },
                    stop: false,
                    priority: 2,
                }],
                pivot: false,
            });
            sh.dv.push(DataValidation {
                ranges: vec![(0, 0, 1, 0)],
                kind: DvKind::Custom,
                f1: "=A1>0".into(),
                ..Default::default()
            });
        }

        // Insert 1 cell down at A1 -> Block 0 shifts to A2:A6 (`=A2>0`), Block 1 splits to A2:A3 + B1:B2.
        let ins = CellShift::new((0, 0, 0, 0), crate::cells::Shift::Vertical, true);
        let patch_ins = CellShiftPatch::prepare(&wb, 0, ins).unwrap();
        let mut via_patch = wb.clone();
        assert!(ins.apply(&mut wb, 0));
        assert_eq!(wb.sheet(0).cf.blocks[0].ranges, vec![(1, 0, 5, 0)]);
        assert_eq!(
            wb.sheet(0).cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A2>0".into(), dxf: 0 }
        );
        assert_eq!(wb.sheet(0).cf.blocks[1].ranges, vec![(1, 0, 2, 0), (0, 1, 1, 1)]);
        assert_eq!(wb.sheet(0).dv[0].ranges, vec![(1, 0, 2, 0)]);
        assert_eq!(wb.sheet(0).dv[0].f1, "=A2>0");
        assert!(patch_ins.apply(&mut via_patch, true));
        assert_eq!(via_patch.sheet(0).cf, wb.sheet(0).cf);
        assert_eq!(via_patch.sheet(0).dv, wb.sheet(0).dv);
        assert!(patch_ins.apply(&mut via_patch, false));
        assert_eq!(via_patch.sheet(0).cf.blocks[0].ranges, vec![(0, 0, 4, 0)]);

        // Delete A2:A3 completely removes DV rule and leaves only B1:B2 in Block 1 rebased to `=B1>0`!
        let del = CellShift::new((1, 0, 2, 0), crate::cells::Shift::Vertical, false);
        let patch_del = CellShiftPatch::prepare(&wb, 0, del).unwrap();
        let wire = serde_json::to_string(&patch_del).unwrap();
        let decoded: CellShiftPatch = serde_json::from_str(&wire).unwrap();
        assert!(decoded.wire_valid());
        let mut via_del = wb.clone();
        assert!(del.apply(&mut wb, 0));
        assert_eq!(wb.sheet(0).cf.blocks[0].ranges, vec![(1, 0, 3, 0)]);
        assert_eq!(
            wb.sheet(0).cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A2>0".into(), dxf: 0 }
        );
        assert_eq!(wb.sheet(0).cf.blocks[1].ranges, vec![(0, 1, 1, 1)]);
        assert_eq!(
            wb.sheet(0).cf.blocks[1].rules[0].kind,
            CfKind::Expr { formula: "=B1>0".into(), dxf: 0 }
        );
        assert!(wb.sheet(0).dv.is_empty(), "wholly deleted DV rule must be removed");

        assert!(decoded.apply(&mut via_del, true));
        assert_eq!(via_del.sheet(0).cf, wb.sheet(0).cf);
        assert!(via_del.sheet(0).dv.is_empty());
        assert!(decoded.apply(&mut via_del, false));
        assert_eq!(via_del.sheet(0).dv.len(), 1);
        assert_eq!(via_del.sheet(0).dv[0].ranges, vec![(1, 0, 2, 0)]);
    }

    #[test]
    fn m7_delete_row_intervals_preserves_full_axis_print_area_and_pivot_source() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].page.print_area = Some((0, 1, crate::sync::MAX_ROWS - 1, 4));
        let mut pivot = crate::pivot_engine::PivotTableModel::new(
            "Pivot1".into(),
            wb.sheets[0].name.clone(),
            Some(wb.sheets[0].identity),
            0,
            (0, 6),
            crate::pivot_multi::PivotSpec2 {
                source: (0, 0, crate::sync::MAX_ROWS - 1, 3),
                rows: vec![crate::pivot_multi::AxisField::plain(0)],
                cols: Vec::new(),
                values: vec![crate::pivot_multi::ValueField {
                    col: 1,
                    agg: crate::pivot::Agg::Sum,
                    label: None,
                    show_as: crate::pivot_multi::ShowAs::Normal,
                    base: None,
                }],
                filters: Vec::new(),
                layout: crate::pivot_multi::PivotLayout::default(),
            },
        );
        pivot.options.source_whole_columns = true;
        pivot.rect = (0, 6, 10, 8);
        wb.pivots.push(pivot);

        delete_row_intervals_wb(&mut wb, 0, &[(2, 5)]);
        assert_eq!(
            wb.sheets[0].page.print_area,
            Some((0, 1, crate::sync::MAX_ROWS - 1, 4)),
            "full-axis print_area must remain pinned to 0..=MAX_ROWS-1 after row interval delete"
        );
        assert_eq!(
            wb.pivots[0].spec.source,
            (0, 0, crate::sync::MAX_ROWS - 1, 3),
            "full-axis pivot source must remain pinned to 0..=MAX_ROWS-1 after row interval delete"
        );
    }
}
