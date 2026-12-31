//! Portable, wire-valid, CAS-checked collaborative room transaction patches
//! (`DefinedNamesPatch`, `AxisPermutePatch`, `RoomTxPatch`).
//!
//! Re-exported from [`crate::tx`] and carried over `Msg::RoomTx*` frames in
//! [`crate::sync`], while keeping `Msg::CellShift*` and `TxPatch::CellShift`
//! 100% wire-compatible with older peers.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub use crate::band_delete_sync::DeleteBandRowsPatch;
pub use crate::axis_structural_sync::{
    AxisStructuralPatch, FormulaGuard, PortableAxisCell, PortableStructuralUndoDelta,
    SubtotalIntent, SubtotalPatch,
};
pub use crate::canvas_sync::CanvasObjectsPatch;
pub use crate::table_sync::{
    TableIntent, TablePatch, TablePatchError, TablePatchOp, TableRichDelta, TableSheetState,
};
use crate::cell_shift_patch::{
    CellShiftPatch, OverlayFilter, valid_link, valid_note, valid_point, valid_rect, valid_thread,
};
use crate::model::{Cell, CellRef, InputOrigin, Sheet, SheetVisibility, Value, Workbook};
use crate::protection::ProtOp;
use crate::refs::{Axis, AxisMove};
use crate::style::CellStyle;
use crate::sync::{Op, ValueWire};
use crate::transform::CoordTransform;
use crate::tx::{DefinedNameIntent, SheetTabIntent, TxIntent, TxPatch, WorkbookTx};

const MAX_DEFINED_NAMES: usize = 16_384;
pub const MAX_SHEET_TAB_OPS: usize = 256;
pub const MAX_SHEET_TAB_CELLS: usize = 200_000;
pub const MAX_SHEET_TAB_MERGES: usize = 65_536;
pub const MAX_SHEET_TAB_IMAGES: usize = 512;
const MAX_SHEET_TAB_AXIS_SIZE: f32 = 100_000.0;
pub const MAX_DELETE_ROW_INTERVALS: usize = 100_000;

#[inline]
pub(crate) fn is_shared_defined_name(name: &str) -> bool {
    !name.starts_with("_sc_src_")
}

#[inline]
fn valid_sheet_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= crate::sync::MAX_SHORT_TEXT
}

#[inline]
fn valid_defined_name(name: &str, scope: Option<usize>) -> bool {
    !name.is_empty()
        && name.chars().count() <= 255
        && is_shared_defined_name(name)
        && scope.is_none_or(|idx| idx < crate::sync::MAX_SHEET_INDEX)
}

#[inline]
fn valid_name_formula(text: &str) -> bool {
    text.len() <= crate::sync::MAX_THREAD_ENTRY_TEXT_BYTES
}

fn valid_sheet_name_table(sheet_names: &[(usize, String)]) -> bool {
    if sheet_names.len() > crate::sync::MAX_SHEET_INDEX {
        return false;
    }
    let mut seen = HashSet::with_capacity(sheet_names.len());
    sheet_names.iter().all(|(idx, name)| {
        *idx < crate::sync::MAX_SHEET_INDEX && valid_sheet_name(name) && seen.insert(*idx)
    })
}

/// Portable CAS-checked room transaction patch for workbook defined-name edits
/// (add, edit, delete, or batch replace), excluding private `_sc_src_*` entries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinedNamesPatch {
    pub sheet_names: Vec<(usize, String)>,
    pub before: Vec<(String, Option<usize>, String)>,
    pub after: Vec<(String, Option<usize>, String)>,
}

impl DefinedNamesPatch {
    /// Prepare a portable `DefinedNamesPatch` from a [`DefinedNameIntent`].
    pub fn prepare(wb: &Workbook, intent: &DefinedNameIntent) -> Option<Self> {
        WorkbookTx::preflight(wb, &TxIntent::DefinedNames(intent.clone())).ok()?;
        let mut after_all = wb.names.clone();
        match intent {
            DefinedNameIntent::Define {
                name,
                scope,
                formula,
            } => {
                after_all.push((name.trim().to_string(), *scope, formula.trim().to_string()));
            }
            DefinedNameIntent::Update {
                index,
                name,
                scope,
                formula,
            } => {
                *after_all.get_mut(*index)? =
                    (name.trim().to_string(), *scope, formula.trim().to_string());
            }
            DefinedNameIntent::Remove { index } => {
                if *index >= after_all.len() {
                    return None;
                }
                after_all.remove(*index);
            }
            DefinedNameIntent::ReplaceAll { names } => {
                after_all = names
                    .iter()
                    .map(|(n, sc, f)| (n.trim().to_string(), *sc, f.clone()))
                    .collect();
            }
        }
        Self::from_shared_diff(wb, &wb.names, &after_all)
    }

    /// Build a portable `DefinedNamesPatch` from precomputed before/after name lists.
    pub fn from_shared_diff(
        wb: &Workbook,
        before_all: &[(String, Option<usize>, String)],
        after_all: &[(String, Option<usize>, String)],
    ) -> Option<Self> {
        let before: Vec<_> = before_all
            .iter()
            .filter(|(n, _, _)| is_shared_defined_name(n))
            .cloned()
            .collect();
        let after: Vec<_> = after_all
            .iter()
            .filter(|(n, _, _)| is_shared_defined_name(n))
            .cloned()
            .collect();
        if before == after {
            return None;
        }
        let mut scopes = BTreeSet::new();
        for (_, scope, _) in before.iter().chain(&after) {
            if let Some(idx) = *scope {
                wb.sheets.get(idx)?;
                scopes.insert(idx);
            }
        }
        let sheet_names = scopes
            .into_iter()
            .map(|idx| (idx, wb.sheets[idx].name.clone()))
            .collect();
        let patch = Self {
            sheet_names,
            before,
            after,
        };
        patch.can_install(wb).then_some(patch)
    }

    pub fn target_sheet(&self) -> usize {
        self.sheet_names.first().map_or(0, |(idx, _)| *idx)
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        let mut sheets: Vec<usize> = self.sheet_names.iter().map(|(i, _)| *i).collect();
        sheets.sort_unstable();
        sheets.dedup();
        sheets
    }

    pub fn is_empty(&self) -> bool {
        self.before == self.after
    }

    pub fn wire_valid(&self) -> bool {
        if self.before == self.after
            || self.before.len() > MAX_DEFINED_NAMES
            || self.after.len() > MAX_DEFINED_NAMES
            || !valid_sheet_name_table(&self.sheet_names)
        {
            return false;
        }
        let known_sheets: HashSet<usize> = self.sheet_names.iter().map(|(i, _)| *i).collect();
        let entries_valid = |list: &[(String, Option<usize>, String)]| {
            list.iter().all(|(n, sc, f)| {
                valid_defined_name(n, *sc)
                    && valid_name_formula(f)
                    && sc.is_none_or(|idx| known_sheets.contains(&idx))
            })
        };
        if !entries_valid(&self.before) || !entries_valid(&self.after) {
            return false;
        }
        let mut seen_after = HashSet::with_capacity(self.after.len());
        self.after
            .iter()
            .all(|(n, sc, _)| seen_after.insert((*sc, n.to_ascii_lowercase())))
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && self
                .sheet_names
                .iter()
                .all(|(idx, name)| wb.sheets.get(*idx).is_some_and(|s| s.name == *name))
    }

    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        self.matches(wb, true).then(|| self.clone())
    }

    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        let expected = if forward { &self.before } else { &self.after };
        wb.names
            .iter()
            .filter(|(n, _, _)| is_shared_defined_name(n))
            .eq(expected.iter())
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        let desired = if forward { &self.after } else { &self.before };
        wb.names.retain(|(n, _, _)| !is_shared_defined_name(n));
        wb.names.extend_from_slice(desired);
        wb.names_dirty = true;
        wb.dirty = true;
        true
    }

    pub fn label(&self) -> &'static str {
        match self.before.len().cmp(&self.after.len()) {
            std::cmp::Ordering::Less => "定义名称",
            std::cmp::Ordering::Greater => "删除名称",
            std::cmp::Ordering::Equal => "编辑名称",
        }
    }
}

/// Portable room transaction patch for whole-row/whole-column contiguous block
/// moves (`move_rows_wb` / `move_cols_wb`).
///
/// The coordinate permutation itself is independent of a cell count cap.
/// Version 2 bounds only the irreversible observer and metadata repairs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AxisPermutePatch {
    pub sheet: usize,
    pub sheet_names: Vec<(usize, String)>,
    /// `false` => `Axis::Row`, `true` => `Axis::Col`.
    pub horizontal: bool,
    /// Original 0-based starting row/column of the contiguous block `[from, from + n)`.
    pub from: u32,
    /// Block width/height (`>= 1`).
    pub n: u32,
    /// Final 0-based starting row/column of the moved block `[at, at + n)` (`at != from`).
    pub at: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) inverse_loss: Option<Arc<crate::axis_structural_sync::PortableStructuralUndoDelta>>,
}

impl AxisPermutePatch {
    /// Prepare from final destination coordinates `[from, from + n) -> [at, at + n)`.
    pub fn prepare(
        wb: &Workbook,
        sheet: usize,
        axis: Axis,
        from: u32,
        n: u32,
        at: u32,
    ) -> Option<Self> {
        let tx = CoordTransform::from_axis_permute(sheet, axis, from, n, at)?;
        tx.preflight(wb).ok()?;
        let sheet_names = wb
            .sheets
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.name.clone()))
            .collect();
        let patch = Self {
            sheet,
            sheet_names,
            horizontal: axis == Axis::Col,
            from,
            n,
            at,
            inverse_loss: crate::axis_structural_sync::PortableStructuralUndoDelta::capture_axis_inverse(
                wb, sheet, AxisMove { axis, from, n, at },
            ).ok()?,
        };
        if patch.inverse_loss.is_some() && !crate::axis_structural_sync::json_fits_limit(
            &patch, crate::sync::MAX_ROOM_TX_WIRE_JSON_BYTES,
        ) {
            return None;
        }
        patch.can_install(wb).then_some(patch)
    }

    /// Prepare from a UI drop-line coordinate (`move_rows_wb` / `move_cols_wb`).
    pub fn from_drop(
        wb: &Workbook,
        sheet: usize,
        axis: Axis,
        from: u32,
        n: u32,
        drop: u32,
    ) -> Option<Self> {
        let mv = AxisMove::from_drop(axis, from, n, drop)?;
        Self::prepare(wb, sheet, mv.axis, mv.from, mv.n, mv.at)
    }

    #[inline]
    pub fn axis(&self) -> Axis {
        if self.horizontal {
            Axis::Col
        } else {
            Axis::Row
        }
    }

    /// Effective `(axis, from, n, at)` for forward (`true`) or undo (`false`) replay.
    #[inline]
    pub fn effective_move(&self, forward: bool) -> (Axis, u32, u32, u32) {
        if forward {
            (self.axis(), self.from, self.n, self.at)
        } else {
            (self.axis(), self.at, self.n, self.from)
        }
    }

    pub fn effective_transform(&self, forward: bool) -> Option<CoordTransform> {
        let (axis, from, n, at) = self.effective_move(forward);
        CoordTransform::from_axis_permute(self.sheet, axis, from, n, at)
    }

    /// Bijective geometric inverse swapping `from` and `at`.
    pub fn inverse(&self) -> Self {
        Self {
            from: self.at,
            at: self.from,
            // Geometry only. To replay history keep the original patch and pass forward=false.
            inverse_loss: None,
            ..self.clone()
        }
    }

    /// Half-open `[lo, hi)` axis coordinate band whose indices change.
    #[inline]
    pub fn affected_band(&self) -> (u32, u32) {
        let lo = self.from.min(self.at);
        let hi = self
            .from
            .saturating_add(self.n)
            .max(self.at.saturating_add(self.n));
        (lo, hi)
    }

    pub fn target_sheet(&self) -> usize {
        self.sheet
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        let mut sheets: Vec<usize> = self.sheet_names.iter().map(|(i, _)| *i).collect();
        if !sheets.contains(&self.sheet) {
            sheets.push(self.sheet);
        }
        sheets.sort_unstable();
        sheets.dedup();
        sheets
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0 || self.from == self.at
    }

    pub fn wire_valid(&self) -> bool {
        let limit = if self.horizontal {
            crate::sync::MAX_COLS
        } else {
            crate::sync::MAX_ROWS
        };
        self.sheet < crate::sync::MAX_SHEET_INDEX
            && self.n >= 1
            && self.from != self.at
            && self.from.checked_add(self.n).is_some_and(|e| e <= limit)
            && self.at.checked_add(self.n).is_some_and(|e| e <= limit)
            && self.valid_repairs()
            && valid_sheet_name_table(&self.sheet_names)
            && self.sheet_names.iter().any(|(i, _)| *i == self.sheet)
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && wb.sheets.get(self.sheet).is_some()
            && self.sheet_names.len() == wb.sheets.len()
            && self
                .sheet_names
                .iter()
                .all(|(i, name)| wb.sheets.get(*i).is_some_and(|s| s.name == *name))
    }

    /// The host recomputes the full set of irreversible changes. An omitted
    /// v2 payload from a v1 sender is valid only for a lossless permutation.
    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        if !self.can_install(wb) { return None; }
        let current = Self::prepare(wb, self.sheet, self.axis(), self.from, self.n, self.at)?;
        let equivalent = match (&self.inverse_loss, &current.inverse_loss) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same_axis_repair(b),
            _ => false,
        };
        equivalent.then_some(current)
    }

    pub fn formula_repairs(&self) -> &[crate::axis_structural_sync::FormulaGuard] {
        self.inverse_loss.as_ref().map_or(&[], |p| p.formula_guards.as_slice())
    }

    pub fn inverse_merges(&self) -> &[((u32, u32, u32, u32), bool)] {
        self.inverse_loss.as_ref().map_or(&[], |p| p.merge_deltas.as_slice())
    }

    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        if forward { return self.canonical_forward(wb).is_some(); }
        self.matches_replica(wb, false)
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.can_install(wb)
            && self.effective_transform(forward).is_some_and(|tx| tx.preflight(wb).is_ok())
            && self.repairs_match(wb, forward)
    }

    fn repairs_match(&self, wb: &Workbook, forward: bool) -> bool {
        self.inverse_loss.as_ref().is_none_or(|loss| {
            (forward || loss.post_op_meta_matches(wb, self.sheet))
                && loss.formula_guards.iter().all(|g| g.matches(wb, forward))
        })
    }

    fn valid_repairs(&self) -> bool {
        let Some(loss) = self.inverse_loss.as_ref() else { return true; };
        let Some(tx) = self.effective_transform(true) else { return false; };
        if !loss.wire_valid(self.sheet_names.len(), 0)
            || !loss.only_axis_repairs()
            || !loss.restores_axis_meta() && loss.formula_guards.is_empty()
        {
            return false;
        }
        let mut last = None;
        for g in &loss.formula_guards {
            let key = (g.sheet, g.before_row, g.before_col);
            let projected = if g.sheet == self.sheet {
                tx.map_cell(g.before_row, g.before_col)
            } else { Some((g.before_row, g.before_col)) };
            if last >= Some(key) || projected != Some((g.after_row, g.after_col))
                || g.before.formula.is_none() || g.after.formula.is_none()
                || g.before.value != ValueWire::Empty || g.after.value != ValueWire::Empty
            { return false; }
            last = Some(key);
        }
        true
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) || !self.repairs_match(wb, forward) {
            return false;
        }
        let (axis, from, n, at) = self.effective_move(forward);
        crate::structural::move_axis_wb(wb, self.sheet, AxisMove { axis, from, n, at });
        if !forward && let Some(loss) = &self.inverse_loss {
            loss.axis_restore(wb, self.sheet);
        }
        wb.dirty = true;
        true
    }

    pub fn label(&self) -> &'static str {
        if self.horizontal { "移动列" } else { "移动行" }
    }
}

fn valid_excel_sheet_label(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 31
        && !name
            .chars()
            .any(|c| c.is_control() || "[]:*?/\\".contains(c))
        && !name.starts_with('\'')
        && !name.ends_with('\'')
}

fn valid_sheet_name_list(names: &[String]) -> bool {
    if names.is_empty() || names.len() > crate::sync::MAX_SHEET_INDEX {
        return false;
    }
    let mut seen = HashSet::with_capacity(names.len());
    names
        .iter()
        .all(|n| valid_excel_sheet_label(n) && seen.insert(n.to_ascii_lowercase()))
}

fn visibility_from_flags(hidden: bool, very_hidden: bool) -> SheetVisibility {
    if very_hidden {
        SheetVisibility::VeryHidden
    } else if hidden {
        SheetVisibility::Hidden
    } else {
        SheetVisibility::Visible
    }
}

/// 便携式新建工作表单格载荷（供 `SheetTabOp::Insert` 在协作端之间精确还原新工作表）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortableSheetCell {
    pub row: u32,
    pub col: u32,
    #[serde(flatten, with = "crate::sync::value_fields")]
    pub value: ValueWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_idx: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rich: Option<Vec<crate::richtext::RichRun>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hyperlink: Option<crate::hyperlinks::Hyperlink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<crate::notes::Note>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<crate::notes::ThreadedComment>,
}

/// 便携式新建工作表快照（空白表仅序列化表名；含内容表如批注汇总/答案报告/WPS 合并拆分表完整携带单元格、样式、布局与对象）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortableNewSheet {
    pub name: String,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub very_hidden: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_palette: Vec<(CellStyle, bool)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<PortableSheetCell>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub col_widths: Vec<(u32, f32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_heights: Vec<(u32, f32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_row_heights: Vec<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merges: Vec<(u32, u32, u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<OverlayFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_color: Option<[u8; 3]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cell_images: Vec<(String, crate::cell_images::CellImage)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<crate::page::PageSetup>,
}

impl PortableNewSheet {
    /// 仅包含表名的空白工作表快照。
    pub fn blank(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            hidden: false,
            very_hidden: false,
            style_palette: Vec::new(),
            cells: Vec::new(),
            col_widths: Vec::new(),
            row_heights: Vec::new(),
            auto_row_heights: Vec::new(),
            merges: Vec::new(),
            freeze: None,
            filter: None,
            tab_color: None,
            cell_images: Vec::new(),
            page: None,
        }
    }

    /// Return Chinese labels of objects/features on `sh` that `PortableNewSheet` does not
    /// currently serialize into a collaborative `SheetTabOp::Insert` patch. Callers transferring
    /// or importing sheets into a collaborating workbook must reject sheets with any unmodeled
    /// object rather than silently stripping charts/pictures/shapes/rules or deleting sources.
    pub fn unmodeled_collab_objects(sh: &Sheet) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !sh.charts.is_empty() {
            out.push("图表");
        }
        if !sh.pictures.is_empty() {
            out.push("浮动图片");
        }
        if !sh.textboxes.is_empty() {
            out.push("形状/文本框");
        }
        if !sh.tables.is_empty() {
            out.push("超级表");
        }
        if !sh.cf.blocks.is_empty() {
            out.push("条件格式");
        }
        if !sh.dv.is_empty() {
            out.push("数据验证");
        }
        if !sh.sparklines.is_empty() {
            out.push("迷你图");
        }
        if sh.protection.is_some() || !sh.protected_ranges.is_empty() {
            out.push("工作表保护");
        }
        if !sh.foreign_anchors.is_empty() {
            out.push("外部绘图对象");
        }
        if !sh.hidden_rows_user.is_empty() || !sh.hidden_cols.is_empty() {
            out.push("手动隐藏的行列");
        }
        if !sh.row_styles.is_empty() || !sh.col_styles.is_empty() {
            out.push("行列默认格式");
        }
        if sh.has_active_in_place_advanced_filter() {
            out.push("原地高级筛选");
        }
        if !sh.arrays.is_empty() {
            out.push("传统数组公式");
        }
        if sh.rows.len() > 100_000 {
            out.push("超过十万行的自定义行高");
        }
        out
    }

    /// Deterministically remap any `cell_images` ID that collides with a different asset in
    /// `existing` and rewrite matching literal `DISPIMG` formulas in `self.cells`.
    pub fn remap_colliding_image_ids(
        &mut self,
        existing: &crate::cell_images::Assets,
        used: &mut HashSet<String>,
    ) {
        if self.cell_images.is_empty() {
            return;
        }
        for (id, _) in &self.cell_images {
            used.insert(id.clone());
        }
        let mut remap: HashMap<String, String> = HashMap::new();
        for (id, asset) in &mut self.cell_images {
            if let Some(prev) = existing.get(id.as_str())
                && prev != asset
            {
                let new_id = crate::cell_images::allocate_non_colliding_id(id, used);
                used.insert(new_id.clone());
                remap.insert(id.clone(), new_id.clone());
                *id = new_id;
            }
        }
        if remap.is_empty() {
            return;
        }
        for cell in &mut self.cells {
            if let Some(formula) = &mut cell.formula {
                *formula = crate::cell_images::rewrite_formula_image_ids(formula, &remap);
            }
        }
    }

    /// 从内存 `Sheet` 与当前 `Workbook` 样式表/图片池捕获便携快照（仅采纳真实作者输入 `authored_input`，不泄露派生溢出缓存）。
    pub fn capture(wb: &Workbook, sh: &Sheet) -> Self {
        // 编号由其他单元格算出的图片（如 `DISPIMG(A2,1)`）要在所属工作簿里求值才知道是哪一张。
        let image_ids = wb
            .sheets
            .iter()
            .position(|s| s.identity == sh.identity)
            .map(|si| crate::cell_images::sheet_image_ids(wb, si))
            .unwrap_or_default();
        Self::capture_with_images(&wb.styles, &wb.cell_images, sh, image_ids)
    }

    /// Alias for [`Self::capture`] for transferring an existing sheet between workbooks.
    pub fn from_sheet(wb: &Workbook, sh: &Sheet) -> Self {
        Self::capture(wb, sh)
    }

    pub fn capture_with_assets(
        styles: &crate::style::StyleTable,
        cell_images_pool: &crate::cell_images::Assets,
        sh: &Sheet,
    ) -> Self {
        Self::capture_with_images(styles, cell_images_pool, sh, HashSet::new())
    }

    fn capture_with_images(
        styles: &crate::style::StyleTable,
        cell_images_pool: &crate::cell_images::Assets,
        sh: &Sheet,
        mut image_ids: HashSet<String>,
    ) -> Self {
        let mut coords: BTreeSet<(u32, u32)> = BTreeSet::new();
        for (k, _) in sh.iter() {
            coords.insert((k.row, k.col));
        }
        for (k, &sid) in sh.styles.iter() {
            if sid != 0 {
                coords.insert((k.row, k.col));
            }
        }
        for &(r, c) in sh.rich.keys() {
            coords.insert((r, c));
        }
        for &(r, c) in sh.hyperlinks.keys() {
            coords.insert((r, c));
        }
        for &k in sh.notes.keys() {
            coords.insert((k.row, k.col));
        }
        for &k in sh.threads.keys() {
            coords.insert((k.row, k.col));
        }

        let mut palette: Vec<(CellStyle, bool)> = Vec::new();
        let mut style_map: HashMap<u16, u16> = HashMap::new();
        let mut cells: Vec<PortableSheetCell> = Vec::new();

        for (r, c) in coords {
            let st_state = sh.input_state(r, c);
            let authored = if st_state.origin == InputOrigin::SpillTail {
                None
            } else {
                st_state.input
            };
            let (value, formula) = match authored {
                Some(cell) => {
                    if let Some(f) = cell.formula.as_deref() {
                        crate::cell_images::referenced_ids(f, r, c, &mut image_ids);
                        (ValueWire::Empty, Some(f.to_owned()))
                    } else {
                        (ValueWire::from(&cell.value), None)
                    }
                }
                None => (ValueWire::Empty, None),
            };
            let explicit_sid = sh.explicit_style_of(r, c).unwrap_or(0);
            let style_idx = if explicit_sid != 0 {
                let idx = *style_map.entry(explicit_sid).or_insert_with(|| {
                    let next = palette.len() as u16;
                    palette.push((
                        styles.get(explicit_sid).clone(),
                        styles.quote_of(explicit_sid),
                    ));
                    next
                });
                Some(idx)
            } else {
                None
            };
            let rich = sh.rich.get(&(r, c)).cloned();
            let hyperlink = sh.hyperlinks.get(&(r, c)).cloned();
            let note = sh.notes.get(&CellRef::new(r, c)).cloned();
            let thread = sh.threads.get(&CellRef::new(r, c)).cloned();
            if matches!(value, ValueWire::Empty)
                && formula.is_none()
                && style_idx.is_none()
                && rich.is_none()
                && hyperlink.is_none()
                && note.is_none()
                && thread.is_none()
            {
                continue;
            }
            cells.push(PortableSheetCell {
                row: r,
                col: c,
                value,
                formula,
                style_idx,
                rich,
                hyperlink,
                note,
                thread,
            });
        }

        let mut col_widths = Vec::new();
        for span in sh.cols.spans() {
            for col in span.start..=span.end {
                if col_widths.len() >= crate::sync::MAX_COLS as usize {
                    break;
                }
                col_widths.push((col, span.size));
            }
        }
        let mut row_heights = Vec::new();
        let mut auto_set = crate::layout::HiddenIndices::default();
        for span in sh.rows.spans() {
            for row in span.start..=span.end {
                if row_heights.len() >= 100_000 {
                    break;
                }
                row_heights.push((row, span.size));
                if sh.auto_row_heights.contains(&row) {
                    auto_set.insert(row);
                }
            }
        }
        let auto_row_heights: Vec<(u32, u32)> = auto_set.intervals().to_vec();
        let merges: Vec<_> = sh.merges.iter().copied().collect();
        let filter = sh.filter.as_ref().map(OverlayFilter::capture);
        let cell_images: Vec<_> = image_ids
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|id| cell_images_pool.get(&id).cloned().map(|img| (id, img)))
            .collect();
        let page = (sh.page != crate::page::PageSetup::default()).then(|| sh.page.clone());

        Self {
            name: sh.name.clone(),
            hidden: sh.hidden,
            very_hidden: sh.very_hidden,
            style_palette: palette,
            cells,
            col_widths,
            row_heights,
            auto_row_heights,
            merges,
            freeze: sh.freeze,
            filter,
            tab_color: sh.tab_color,
            cell_images,
            page,
        }
    }

    pub fn wire_valid(&self) -> bool {
        if !valid_excel_sheet_label(&self.name)
            || self.style_palette.len() > u16::MAX as usize + 1
            || self.cells.len() > MAX_SHEET_TAB_CELLS
            || self.col_widths.len() > crate::sync::MAX_COLS as usize
            || self.row_heights.len() > 100_000
            || self.merges.len() > MAX_SHEET_TAB_MERGES
            || self.cell_images.len() > MAX_SHEET_TAB_IMAGES
        {
            return false;
        }
        if self
            .freeze
            .is_some_and(|(r, c)| !valid_point(r, c))
        {
            return false;
        }
        if !self
            .col_widths
            .iter()
            .all(|&(c, w)| c < crate::sync::MAX_COLS && w.is_finite() && (0.0..=MAX_SHEET_TAB_AXIS_SIZE).contains(&w))
        {
            return false;
        }
        if !self
            .row_heights
            .iter()
            .all(|&(r, h)| r < crate::sync::MAX_ROWS && h.is_finite() && (0.0..=MAX_SHEET_TAB_AXIS_SIZE).contains(&h))
        {
            return false;
        }
        if self.auto_row_heights.len() > 100_000
            || !self
                .auto_row_heights
                .iter()
                .all(|&(lo, hi)| lo <= hi && hi < crate::sync::MAX_ROWS)
            || self
                .auto_row_heights
                .windows(2)
                .any(|w| w[0].1 >= w[1].0)
        {
            return false;
        }
        if !self
            .merges
            .iter()
            .all(|m| valid_rect(m) && (m.2 > m.0 || m.3 > m.1))
        {
            return false;
        }
        if let Some(f) = &self.filter {
            if !f.valid() {
                return false;
            }
        }
        if let Some(p) = &self.page
            && !crate::cell_shift_patch::valid_page_setup(p)
        {
            return false;
        }
        if !self.cell_images.iter().all(|(id, img)| {
            !id.is_empty()
                && id.len() <= crate::sync::MAX_SHORT_TEXT
                && img.ext.len() <= 32
                && img.alt.len() <= crate::sync::MAX_SHORT_TEXT
        }) {
            return false;
        }
        let mut seen = HashSet::with_capacity(self.cells.len());
        self.cells.iter().all(|c| {
            let val_ok = match &c.value {
                ValueWire::Number(n) => n.is_finite(),
                ValueWire::Text(s) => s.len() <= crate::sync::MAX_COMPACT_TEXT_BYTES,
                ValueWire::Error(s) => s.len() <= crate::sync::MAX_SHORT_TEXT,
                ValueWire::Empty | ValueWire::Bool(_) => true,
            };
            val_ok
                && valid_point(c.row, c.col)
                && seen.insert((c.row, c.col))
                && c.formula
                    .as_ref()
                    .is_none_or(|f| f.len() <= crate::sync::MAX_COMPACT_TEXT_BYTES)
                && c.style_idx
                    .is_none_or(|idx| (idx as usize) < self.style_palette.len())
                && c.hyperlink
                    .as_ref()
                    .is_none_or(|h| valid_link(c.row, c.col, h))
                && c.note
                    .as_ref()
                    .is_none_or(|n| valid_note(c.row, c.col, n))
                && c.thread
                    .as_ref()
                    .is_none_or(|t| valid_thread(c.row, c.col, t))
        })
    }

    /// 将便携快照还原为 `Sheet`，并将调色板与图片资产登记进目标 `Workbook`。
    pub fn to_sheet(&self, wb: &mut Workbook) -> Sheet {
        let mut sh = Sheet::new_blank(&self.name);
        sh.set_visibility(visibility_from_flags(self.hidden, self.very_hidden));
        let palette_ids: Vec<u16> = self
            .style_palette
            .iter()
            .map(|(st, quote)| wb.styles.intern_with_quote(st.clone(), *quote))
            .collect();
        for c in &self.cells {
            if !matches!(c.value, ValueWire::Empty) || c.formula.is_some() {
                sh.set(
                    c.row,
                    c.col,
                    Cell {
                        value: Value::from(&c.value),
                        formula: c.formula.as_deref().map(Arc::from),
                    },
                );
            }
            if let Some(pidx) = c.style_idx
                && let Some(&sid) = palette_ids.get(pidx as usize)
                && sid != 0
            {
                sh.set_style(c.row, c.col, sid);
            }
            if let Some(runs) = &c.rich {
                sh.rich.insert((c.row, c.col), runs.clone());
                sh.rich_dirty = true;
            }
            if let Some(link) = &c.hyperlink {
                sh.hyperlinks.insert((c.row, c.col), link.clone());
                sh.hyperlinks_dirty = true;
            }
            if let Some(note) = &c.note {
                sh.notes.insert(CellRef::new(c.row, c.col), note.clone());
                sh.notes_dirty = true;
            }
            if let Some(thread) = &c.thread {
                sh.threads
                    .insert(CellRef::new(c.row, c.col), thread.clone());
                sh.threads_dirty = true;
            }
        }
        if !self.col_widths.is_empty() {
            for &(col, w) in &self.col_widths {
                sh.cols.set(col, w);
            }
            sh.layout_dirty = true;
        }
        if !self.row_heights.is_empty() {
            for &(row, h) in &self.row_heights {
                sh.rows.set(row, h);
            }
            if !self.auto_row_heights.is_empty() {
                let declared = crate::layout::HiddenIndices::from_intervals(
                    self.auto_row_heights.iter().copied(),
                );
                for &(row, _) in &self.row_heights {
                    if declared.contains(&row) && sh.rows.custom_size_at(row).is_some() {
                        sh.auto_row_heights.insert(row);
                    }
                }
            }
            sh.layout_dirty = true;
        }
        if !self.merges.is_empty() {
            sh.merges = self.merges.clone().into();
            sh.merges_dirty = true;
        }
        if let Some(frz) = self.freeze {
            sh.freeze = Some(frz);
            sh.freeze_dirty = true;
        }
        if let Some(flt) = &self.filter {
            sh.filter = Some(flt.to_filter());
            sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
            sh.filter_dirty = true;
        }
        if let Some(tc) = self.tab_color {
            sh.tab_color = Some(tc);
            sh.tab_color_dirty = true;
        }
        if let Some(page) = &self.page {
            sh.page = page.clone();
            sh.page_dirty = true;
        }
        if !self.cell_images.is_empty() {
            let mut src_assets = crate::cell_images::Assets::new();
            let mut needed_ids = HashSet::with_capacity(self.cell_images.len());
            for (id, asset) in &self.cell_images {
                needed_ids.insert(id.clone());
                src_assets.insert(id.clone(), asset.clone());
            }
            let (remap, _) =
                crate::cell_images::import_cell_images_into_workbook(wb, &src_assets, &needed_ids);
            if !remap.is_empty() {
                crate::cell_images::rewrite_sheet_image_ids(&mut sh, &remap);
            }
        }
        sh.edited = true;
        sh
    }

    /// 校验当前工作表是否仍与本新建快照匹配（撤销新建前防误删他人已写入的数据）。
    pub fn matches_sheet(&self, wb: &Workbook, sh: &Sheet) -> bool {
        sh.name == self.name && self.matches_sheet_contents(wb, sh)
    }

    fn matches_sheet_contents(&self, wb: &Workbook, sh: &Sheet) -> bool {
        if sh.hidden != self.hidden
            || sh.very_hidden != self.very_hidden
            || !sh.charts.is_empty()
            || !sh.pictures.is_empty()
            || !sh.textboxes.is_empty()
            || !sh.tables.is_empty()
            || !sh.dv.is_empty()
            || !sh.cf.blocks.is_empty()
            || !sh.sparklines.is_empty()
            || sh.merges != self.merges
            || sh.protection.is_some()
            || !sh.protected_ranges.is_empty()
            || sh.freeze != self.freeze
            || sh.tab_color != self.tab_color
            || sh.page != self.page.as_ref().cloned().unwrap_or_default()
            || sh.filter.as_ref().map(OverlayFilter::capture) != self.filter
            || !sh.row_styles.is_empty()
            || !sh.col_styles.is_empty()
            || !sh.hidden_rows_user.is_empty()
            || !sh.hidden_cols.is_empty()
            || !sh.row_levels.is_empty()
            || !sh.col_levels.is_empty()
            || !sh.cols.spans().iter()
                .flat_map(|span| (span.start..=span.end).map(|i| (i, span.size)))
                .eq(self.col_widths.iter().copied())
            || !sh.rows.spans().iter()
                .flat_map(|span| (span.start..=span.end).map(|i| (i, span.size)))
                .eq(self.row_heights.iter().copied())
            || sh.auto_row_heights.intervals() != self.auto_row_heights.as_slice()
        {
            return false;
        }
        let expected: HashMap<(u32, u32), &PortableSheetCell> =
            self.cells.iter().map(|c| ((c.row, c.col), c)).collect();
        // A collaborator may have formatted a blank cell without authoring a value.
        if sh.styles.iter().any(|(k, &id)| {
            id != 0 && expected.get(&(k.row, k.col)).and_then(|cell| cell.style_idx).is_none()
        }) {
            return false;
        }
        for (k, _) in sh.iter() {
            let st_state = sh.input_state(k.row, k.col);
            if st_state.origin == InputOrigin::SpillTail {
                continue;
            }
            let Some(cell) = st_state.input else {
                continue;
            };
            if cell.is_blank() {
                continue;
            }
            let Some(exp) = expected.get(&(k.row, k.col)) else {
                return false;
            };
            let exp_cell = Cell {
                value: Value::from(&exp.value),
                formula: exp.formula.as_deref().map(Arc::from),
            };
            if !cell.same_input(&exp_cell) {
                return false;
            }
        }
        for c in &self.cells {
            if !matches!(c.value, ValueWire::Empty) || c.formula.is_some() {
                let exp_cell = Cell {
                    value: Value::from(&c.value),
                    formula: c.formula.as_deref().map(Arc::from),
                };
                let Some(live) = sh.authored_input(c.row, c.col) else {
                    return false;
                };
                if !live.same_input(&exp_cell) {
                    return false;
                }
            }
            if let Some(pidx) = c.style_idx
                && let Some((exp_st, exp_quote)) = self.style_palette.get(pidx as usize)
            {
                let live_sid = sh.style_of(c.row, c.col);
                if wb.styles.get(live_sid) != exp_st || wb.styles.quote_of(live_sid) != *exp_quote {
                    return false;
                }
            }
        }
        if sh.notes.len() != self.cells.iter().filter(|c| c.note.is_some()).count()
            || sh.threads.len() != self.cells.iter().filter(|c| c.thread.is_some()).count()
            || sh.hyperlinks.len() != self.cells.iter().filter(|c| c.hyperlink.is_some()).count()
            || sh.rich.len() != self.cells.iter().filter(|c| c.rich.is_some()).count()
        {
            return false;
        }
        self.cells.iter().all(|c| {
            let at = CellRef::new(c.row, c.col);
            sh.notes.get(&at) == c.note.as_ref()
                && sh.threads.get(&at) == c.thread.as_ref()
                && sh.hyperlinks.get(&(c.row, c.col)) == c.hyperlink.as_ref()
                && sh.rich.get(&(c.row, c.col)) == c.rich.as_ref()
        })
    }
}

/// 将整行/整列继承样式拍平到有内容的单元格上，并清空 `row_styles` / `col_styles`。
/// 协作房间新建表与原位替换路径均以单元格显式样式为真源，不单独传输行列级样式。
pub fn flatten_sheet_axis_styles(sh: &mut Sheet) {
    if sh.row_styles.is_empty() && sh.col_styles.is_empty() {
        return;
    }
    let inherited: Vec<_> = sh
        .iter_views()
        .map(|(p, _)| p)
        .filter(|p| sh.explicit_style_of(p.row, p.col).is_none())
        .map(|p| (p, sh.style_of(p.row, p.col)))
        .filter(|&(_, id)| id != 0)
        .collect();
    for (p, id) in inherited {
        sh.set_style(p.row, p.col, id);
    }
    sh.row_styles = Default::default();
    sh.col_styles = Default::default();
}

/// 校验并整理一批待新建的协作房间工作表：
/// 1. 将整行/整列继承样式拍平到有内容的单元格上（协作新建表只传单元格显式样式）；
/// 2. 提前校验表数、单元格数、合并区数、内嵌图片数、自定义行高数与页面设置上限，
///    避免在 `SheetTabPatch::prepare_intent` 阶段被笼统映射为 `InvalidSheetName`。
pub fn prepare_sheets_for_room(mut sheets: Vec<Sheet>) -> anyhow::Result<Vec<Sheet>> {
    for sh in &mut sheets {
        flatten_sheet_axis_styles(sh);
    }
    anyhow::ensure!(
        sheets.len() <= MAX_SHEET_TAB_OPS,
        "协作房间一次最多新增 {MAX_SHEET_TAB_OPS} 张表（当前 {} 张）；请减少勾选，或改为输出到「新工作簿」/独立文件",
        sheets.len()
    );
    let cells: usize = sheets.iter().map(|s| s.cells.len().max(s.styles.len())).sum();
    anyhow::ensure!(
        cells <= MAX_SHEET_TAB_CELLS,
        "协作房间一次最多新增 {MAX_SHEET_TAB_CELLS} 个单元格（当前约 {cells} 个）；请减少数据量，或改为输出到「新工作簿」/独立文件"
    );
    for sh in &sheets {
        anyhow::ensure!(
            sh.merges.len() <= MAX_SHEET_TAB_MERGES,
            "协作房间单张新建工作表最多包含 {MAX_SHEET_TAB_MERGES} 个合并单元格（工作表「{}」包含 {} 个）；请减少数据量，或改为输出到「新工作簿」/独立文件",
            sh.name,
            sh.merges.len()
        );
        let mut image_ids: HashSet<String> = HashSet::new();
        for (k, _) in sh.iter() {
            let st_state = sh.input_state(k.row, k.col);
            if st_state.origin == InputOrigin::SpillTail {
                continue;
            }
            if let Some(cell) = st_state.input
                && let Some(f) = cell.formula.as_deref()
            {
                crate::cell_images::referenced_ids(f, k.row, k.col, &mut image_ids);
            }
        }
        anyhow::ensure!(
            image_ids.len() <= MAX_SHEET_TAB_IMAGES,
            "协作房间单张新建工作表最多包含 {MAX_SHEET_TAB_IMAGES} 张单元格图片（工作表「{}」包含 {} 张）；请减少数据量，或改为输出到「新工作簿」/独立文件",
            sh.name,
            image_ids.len()
        );
        let row_height_count: usize = sh
            .rows
            .spans()
            .iter()
            .map(|span| span.end.saturating_sub(span.start).saturating_add(1) as usize)
            .sum();
        anyhow::ensure!(
            row_height_count <= 100_000,
            "协作房间单张新建工作表自定义行高数量超过上限（工作表「{}」包含 {row_height_count} 行）；请改为输出到「新工作簿」/独立文件",
            sh.name
        );
        if sh.page != crate::page::PageSetup::default() {
            anyhow::ensure!(
                crate::cell_shift_patch::valid_page_setup(&sh.page),
                "工作表「{}」的打印页面设置超出协作同步上限，请减少手动分页符或改为输出到「新工作簿」",
                sh.name
            );
        }
    }
    Ok(sheets)
}

/// 单条工作表标签结构原子操作。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum SheetTabOp {
    Insert {
        index: usize,
        sheet: Box<PortableNewSheet>,
    },
    Rename {
        index: usize,
        old_name: String,
        new_name: String,
    },
    Delete {
        index: usize,
        name: String,
    },
    Move {
        from: usize,
        to: usize,
    },
    Duplicate {
        from: usize,
        from_name: String,
        to: usize,
        new_name: String,
    },
    Visibility {
        index: usize,
        name: String,
        before_hidden: bool,
        before_very_hidden: bool,
        after_hidden: bool,
        after_very_hidden: bool,
    },
}

impl SheetTabOp {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Insert { sheet, .. } => {
                if sheet.cells.is_empty() {
                    "新建工作表"
                } else {
                    "插入工作表"
                }
            }
            Self::Rename { .. } => "重命名工作表",
            Self::Delete { .. } => "删除工作表",
            Self::Move { .. } => "移动工作表",
            Self::Duplicate { .. } => "复制工作表",
            Self::Visibility {
                after_hidden,
                after_very_hidden,
                ..
            } => {
                if *after_hidden || *after_very_hidden {
                    "隐藏工作表"
                } else {
                    "取消隐藏工作表"
                }
            }
        }
    }
}

/// 全员平等权限的工作表结构协同事务补丁（支持单步及批量原子提交，带完整表名列表 CAS 校验与可逆回放）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SheetTabPatch {
    pub base_sheets: Vec<String>,
    pub after_sheets: Vec<String>,
    pub ops: Vec<SheetTabOp>,
}

impl SheetTabPatch {
    /// Build a detached read view for a guest. The live source keeps the guest's
    /// optimistic edits, which will be confirmed or replayed after the copy.
    pub fn copy_source_before_local_edits(
        source: &Sheet,
        previous: &[(String, u32, u32, Option<crate::sync::Op>)],
        merges: &[(u64, (u32, u32, u32, u32), bool)],
    ) -> Sheet {
        let mut view = source.clone();
        for (name, r, c, old) in previous {
            if name != &source.name { continue; }
            let cell = old.as_ref().map(|op| Cell {
                value: (&op.value).into(), formula: op.formula.clone(),
            }).unwrap_or_default();
            view.set(*r, *c, cell);
        }
        for &(id, (r1, c1, r2, c2), on) in merges.iter().rev() {
            if id != source.identity { continue; }
            if on {
                view.unmerge_range(r1, c1, r2, c2);
            } else {
                view.merge_range(r1, c1, r2, c2);
            }
        }
        view
    }

    /// A copy-only operation leaves the positions before its first insertion unchanged.
    pub fn unchanged_copy_prefix(&self) -> Option<usize> {
        if self.ops.is_empty() {
            return None;
        }
        self.ops.iter().try_fold(usize::MAX, |first, op| {
            if let SheetTabOp::Duplicate { to, .. } = op {
                Some(first.min(*to))
            } else {
                None
            }
        })
    }

    /// 从单条 [`SheetTabIntent`] 构造协同补丁。
    pub fn prepare_intent(wb: &Workbook, intent: &SheetTabIntent) -> Option<Self> {
        let op = match intent {
            SheetTabIntent::Append { sheet } => SheetTabOp::Insert {
                index: wb.sheets.len(),
                sheet: Box::new(PortableNewSheet::capture(wb, sheet)),
            },
            SheetTabIntent::AppendMany { sheets } => {
                let ops = sheets
                    .iter()
                    .enumerate()
                    .map(|(i, sheet)| SheetTabOp::Insert {
                        index: wb.sheets.len() + i,
                        sheet: Box::new(PortableNewSheet::capture(wb, sheet)),
                    })
                    .collect();
                return Self::prepare_ops(wb, ops);
            }
            SheetTabIntent::Insert { index, sheet } => SheetTabOp::Insert {
                index: *index,
                sheet: Box::new(PortableNewSheet::capture(wb, sheet)),
            },
            SheetTabIntent::Replace { .. } => {
                // 原位替换工作表不得降级为 `[Delete, Insert]`（那会永久破坏跨表公式为 `#REF!` 且失去撤销）。
                // 协作房间内的原位替换应通过保真单元格/布局补丁（`ConditionalPastePatch`）执行。
                return None;
            }
            SheetTabIntent::Delete { index } => SheetTabOp::Delete {
                index: *index,
                name: wb.sheets.get(*index)?.name.clone(),
            },
            SheetTabIntent::DeleteMany { indices } => {
                let mut desc = indices.clone();
                desc.sort_unstable();
                desc.dedup();
                if desc.len() != indices.len() {
                    return None;
                }
                desc.reverse();
                let mut ops = Vec::with_capacity(desc.len());
                for idx in desc {
                    ops.push(SheetTabOp::Delete {
                        index: idx,
                        name: wb.sheets.get(idx)?.name.clone(),
                    });
                }
                return Self::prepare_ops(wb, ops);
            }
            SheetTabIntent::Move { from, to } => SheetTabOp::Move {
                from: *from,
                to: *to,
            },
            SheetTabIntent::Rename { index, name } => SheetTabOp::Rename {
                index: *index,
                old_name: wb.sheets.get(*index)?.name.clone(),
                new_name: name.trim().to_owned(),
            },
            SheetTabIntent::Duplicate { from, to, name } => SheetTabOp::Duplicate {
                from: *from,
                from_name: wb.sheets.get(*from)?.name.clone(),
                to: *to,
                new_name: name.trim().to_owned(),
            },
            SheetTabIntent::DuplicateMany { items } => {
                let base = wb.sheets.len();
                let mut ops = Vec::with_capacity(items.len());
                for (i, (from, name)) in items.iter().enumerate() {
                    ops.push(SheetTabOp::Duplicate {
                        from: *from,
                        from_name: wb.sheets.get(*from)?.name.clone(),
                        to: base + i,
                        new_name: name.trim().to_owned(),
                    });
                }
                return Self::prepare_ops(wb, ops);
            }
            SheetTabIntent::Visibility { index, visibility } => {
                let sh = wb.sheets.get(*index)?;
                let (after_hidden, after_very_hidden) = match visibility {
                    SheetVisibility::Visible => (false, false),
                    SheetVisibility::Hidden => (true, false),
                    SheetVisibility::VeryHidden => (true, true),
                };
                if sh.hidden == after_hidden && sh.very_hidden == after_very_hidden {
                    return None;
                }
                SheetTabOp::Visibility {
                    index: *index,
                    name: sh.name.clone(),
                    before_hidden: sh.hidden,
                    before_very_hidden: sh.very_hidden,
                    after_hidden,
                    after_very_hidden,
                }
            }
            SheetTabIntent::ApplyRoomPatch { patch, forward, .. } => {
                return (*forward).then(|| (**patch).clone());
            }
        };
        Self::prepare_ops(wb, vec![op])
    }

    /// Prepare a single-op `SheetTabOp::Insert` patch transferring `sheet` (captured using
    /// `src_wb`'s styles and cell-image pool) into `dst_wb` at `index`.
    pub fn prepare_insert_sheet(
        dst_wb: &Workbook,
        src_wb: &Workbook,
        sheet: &Sheet,
        index: usize,
    ) -> Option<Self> {
        if !PortableNewSheet::unmodeled_collab_objects(sheet).is_empty() {
            return None;
        }
        let portable = PortableNewSheet::from_sheet(src_wb, sheet);
        Self::prepare_insert_portable(dst_wb,portable,index)
    }

    pub fn prepare_insert_with_images(
        dst_wb: &Workbook,
        src_wb: &Workbook,
        sheet: &Sheet,
        index: usize,
        ids: HashSet<String>,
    ) -> Option<Self> {
        if !PortableNewSheet::unmodeled_collab_objects(sheet).is_empty() {
            return None;
        }
        let portable = PortableNewSheet::capture_with_images(&src_wb.styles,&src_wb.cell_images,sheet,ids);
        Self::prepare_insert_portable(dst_wb,portable,index)
    }

    fn prepare_insert_portable(
        dst_wb: &Workbook,
        mut portable: PortableNewSheet,
        index: usize,
    ) -> Option<Self> {
        if !portable.cell_images.is_empty() {
            let mut used: HashSet<String> = dst_wb
                .cell_images
                .keys()
                .chain(dst_wb.cell_image_catalog.iter())
                .chain(dst_wb.retired_cell_images.iter())
                .cloned()
                .collect();
            portable.remap_colliding_image_ids(&dst_wb.cell_images, &mut used);
        }
        Self::prepare_ops(
            dst_wb,
            vec![SheetTabOp::Insert {
                index,
                sheet: Box::new(portable),
            }],
        )
    }

    /// 从一组有序 [`SheetTabOp`] 构造原子协同补丁（自动推导并校验 `base_sheets` / `after_sheets`）。
    pub fn prepare_ops(wb: &Workbook, ops: Vec<SheetTabOp>) -> Option<Self> {
        if ops.is_empty() || ops.len() > MAX_SHEET_TAB_OPS {
            return None;
        }
        let base_sheets: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
        let after_sheets = simulate_sheet_names(&base_sheets, &ops)?;
        let patch = Self {
            base_sheets,
            after_sheets,
            ops,
        };
        patch.matches(wb, true).then_some(patch)
    }

    pub fn is_reversible(&self) -> bool {
        self.ops
            .iter()
            .all(|op| !matches!(op, SheetTabOp::Delete { .. } | SheetTabOp::Duplicate { .. }))
    }

    pub fn changes_sheet_topology(&self) -> bool {
        self.ops
            .iter()
            .any(|op| !matches!(op, SheetTabOp::Visibility { .. }))
    }

    pub fn is_append_only_at_end(&self) -> bool {
        let mut len = self.base_sheets.len();
        for op in &self.ops {
            match op {
                SheetTabOp::Insert { index, .. } if *index == len => {
                    len += 1;
                }
                _ => return false,
            }
        }
        !self.ops.is_empty()
    }

    pub fn cell_op_count(&self) -> usize {
        self.ops
            .iter()
            .map(|op| match op {
                SheetTabOp::Insert { sheet, .. } => sheet
                    .cells
                    .iter()
                    .filter(|c| !matches!(c.value, ValueWire::Empty) || c.formula.is_some())
                    .count(),
                _ => 0,
            })
            .sum()
    }

    /// 计算在事务执行前对应于原工作簿下标的所有「将被删除的表 `(pre_idx, name)`」，用于全表编辑锁冲突校验。
    pub fn deleted_sheets_pre_tx(&self, forward: bool) -> Vec<(usize, String)> {
        // Track each slot back to its original pre-tx sheet index (`Some(orig_idx)` or `None` if inserted inside this patch).
        if forward {
            let mut origins: Vec<Option<usize>> =
                (0..self.base_sheets.len()).map(Some).collect();
            let mut deleted = Vec::new();
            for op in &self.ops {
                match op {
                    SheetTabOp::Insert { index, .. } | SheetTabOp::Duplicate { to: index, .. } => {
                        if *index <= origins.len() {
                            origins.insert(*index, None);
                        }
                    }
                    SheetTabOp::Delete { index, name } => {
                        if *index < origins.len() {
                            if let Some(orig) = origins.remove(*index) {
                                deleted.push((orig, name.clone()));
                            }
                        }
                    }
                    SheetTabOp::Move { from, to } => {
                        if *from < origins.len() && *to < origins.len() {
                            let item = origins.remove(*from);
                            origins.insert(*to, item);
                        }
                    }
                    SheetTabOp::Rename { .. } | SheetTabOp::Visibility { .. } => {}
                }
            }
            deleted
        } else {
            let mut origins: Vec<Option<usize>> =
                (0..self.after_sheets.len()).map(Some).collect();
            let mut deleted = Vec::new();
            for op in self.ops.iter().rev() {
                match op {
                    SheetTabOp::Insert { index, sheet } => {
                        if *index < origins.len() {
                            if let Some(orig) = origins.remove(*index) {
                                deleted.push((orig, sheet.name.clone()));
                            }
                        }
                    }
                    SheetTabOp::Move { from, to } => {
                        if *to < origins.len() && *from < origins.len() {
                            let item = origins.remove(*to);
                            origins.insert(*from, item);
                        }
                    }
                    SheetTabOp::Rename { .. }
                    | SheetTabOp::Visibility { .. }
                    | SheetTabOp::Delete { .. }
                    | SheetTabOp::Duplicate { .. } => {}
                }
            }
            deleted
        }
    }

    /// 构造正向提交时所有 `Insert` 操作中非空单元格的确定性 `Op` 列表（按 `ops` 顺序，坐标为该表插入时的下标，
    /// 供逐条应用并写入宿主/副本 LWW 状态机）。
    pub fn insert_cell_ops_for_op(
        site: u32,
        first_ts: &mut u64,
        sheet_index: usize,
        sheet: &PortableNewSheet,
    ) -> Vec<Op> {
        let mut ops = Vec::new();
        for c in &sheet.cells {
            if matches!(c.value, ValueWire::Empty) && c.formula.is_none() {
                continue;
            }
            ops.push(Op {
                site,
                sheet: sheet_index,
                row: c.row,
                col: c.col,
                ts: *first_ts,
                value: c.value.clone(),
                formula: c.formula.as_deref().map(Arc::from),
            });
            *first_ts = first_ts.saturating_add(1);
        }
        ops
    }

    pub fn target_sheet(&self) -> usize {
        match self.ops.last() {
            Some(SheetTabOp::Insert { index, .. }) => *index,
            Some(SheetTabOp::Rename { index, .. }) => *index,
            Some(SheetTabOp::Delete { index, .. }) => index.saturating_sub(1),
            Some(SheetTabOp::Move { to, .. }) => *to,
            Some(SheetTabOp::Duplicate { to, .. }) => *to,
            Some(SheetTabOp::Visibility { index, .. }) => *index,
            None => 0,
        }
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        (0..self.base_sheets.len().max(self.after_sheets.len())).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn wire_valid(&self) -> bool {
        if self.ops.is_empty()
            || self.ops.len() > MAX_SHEET_TAB_OPS
            || !valid_sheet_name_list(&self.base_sheets)
            || !valid_sheet_name_list(&self.after_sheets)
        {
            return false;
        }
        let mut total_cells = 0usize;
        for op in &self.ops {
            match op {
                SheetTabOp::Insert { sheet, .. } => {
                    if !sheet.wire_valid() {
                        return false;
                    }
                    total_cells = total_cells.saturating_add(sheet.cells.len());
                    if total_cells > MAX_SHEET_TAB_CELLS {
                        return false;
                    }
                }
                SheetTabOp::Rename {
                    old_name, new_name, ..
                } => {
                    if !valid_excel_sheet_label(old_name)
                        || !valid_excel_sheet_label(new_name)
                        || old_name == new_name
                    {
                        return false;
                    }
                }
                SheetTabOp::Delete { name, .. } => {
                    if !valid_excel_sheet_label(name) {
                        return false;
                    }
                }
                SheetTabOp::Move { from, to } => {
                    if from == to {
                        return false;
                    }
                }
                SheetTabOp::Duplicate {
                    from_name,
                    new_name,
                    ..
                } => {
                    if !valid_excel_sheet_label(from_name) || !valid_excel_sheet_label(new_name) {
                        return false;
                    }
                }
                SheetTabOp::Visibility {
                    name,
                    before_hidden,
                    before_very_hidden,
                    after_hidden,
                    after_very_hidden,
                    ..
                } => {
                    if !valid_excel_sheet_label(name)
                        || (*before_hidden == *after_hidden
                            && *before_very_hidden == *after_very_hidden)
                    {
                        return false;
                    }
                }
            }
        }
        simulate_sheet_names(&self.base_sheets, &self.ops).as_deref()
            == Some(self.after_sheets.as_slice())
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        if !self.wire_valid() {
            return false;
        }
        let cur: Vec<&str> = wb.sheets.iter().map(|s| s.name.as_str()).collect();
        let matches_base = cur.len() == self.base_sheets.len()
            && cur.iter().zip(&self.base_sheets).all(|(a, b)| *a == b.as_str());
        let matches_after = cur.len() == self.after_sheets.len()
            && cur.iter().zip(&self.after_sheets).all(|(a, b)| *a == b.as_str());
        matches_base || matches_after
    }

    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        if !self.matches(wb, true) {
            return None;
        }
        let has_insert_images = self
            .ops
            .iter()
            .any(|op| matches!(op, SheetTabOp::Insert { sheet, .. } if !sheet.cell_images.is_empty()));
        if !has_insert_images {
            return Some(self.clone());
        }
        let mut out = self.clone();
        let mut staged_images = wb.cell_images.clone();
        let mut used: HashSet<String> = wb
            .cell_images
            .keys()
            .chain(wb.cell_image_catalog.iter())
            .chain(wb.retired_cell_images.iter())
            .cloned()
            .collect();
        for op in &out.ops {
            if let SheetTabOp::Insert { sheet, .. } = op {
                for (id, _) in &sheet.cell_images {
                    used.insert(id.clone());
                }
            }
        }
        for op in &mut out.ops {
            if let SheetTabOp::Insert { sheet, .. } = op
                && !sheet.cell_images.is_empty()
            {
                sheet.remap_colliding_image_ids(&staged_images, &mut used);
                for (id, asset) in &sheet.cell_images {
                    staged_images
                        .entry(id.clone())
                        .or_insert_with(|| asset.clone());
                }
            }
        }
        out.wire_valid().then_some(out)
    }

    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        if !self.wire_valid() {
            return false;
        }
        if wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
            return false;
        }
        if forward {
            if wb.sheets.len() != self.base_sheets.len()
                || wb
                    .sheets
                    .iter()
                    .zip(&self.base_sheets)
                    .any(|(s, name)| s.name != *name)
            {
                return false;
            }
            // 模拟名称与可见性状态，保证每一步均满足至少留一张可见表且前后状态精确吻合。
            let mut sim: Vec<(String, bool, bool)> = wb
                .sheets
                .iter()
                .map(|s| (s.name.clone(), s.hidden, s.very_hidden))
                .collect();
            for op in &self.ops {
                match op {
                    SheetTabOp::Insert { index, sheet } => {
                        if *index > sim.len()
                            || sim.len() >= crate::sync::MAX_SHEET_INDEX
                            || sim.iter().any(|(n, ..)| n.eq_ignore_ascii_case(&sheet.name))
                        {
                            return false;
                        }
                        sim.insert(*index, (sheet.name.clone(), sheet.hidden, sheet.very_hidden));
                    }
                    SheetTabOp::Rename {
                        index,
                        old_name,
                        new_name,
                    } => {
                        if sim.get(*index).map(|(n, ..)| n.as_str()) != Some(old_name.as_str())
                            || sim
                                .iter()
                                .enumerate()
                                .any(|(i, (n, ..))| i != *index && n.eq_ignore_ascii_case(new_name))
                        {
                            return false;
                        }
                        sim[*index].0 = new_name.clone();
                    }
                    SheetTabOp::Delete { index, name } => {
                        if sim.len() <= 1
                            || sim.get(*index).map(|(n, ..)| n.as_str()) != Some(name.as_str())
                        {
                            return false;
                        }
                        sim.remove(*index);
                        if !sim.iter().any(|(_, h, vh)| !*h && !*vh) {
                            return false;
                        }
                    }
                    SheetTabOp::Move { from, to } => {
                        if *from >= sim.len() || *to >= sim.len() || from == to {
                            return false;
                        }
                        let item = sim.remove(*from);
                        sim.insert(*to, item);
                    }
                    SheetTabOp::Duplicate {
                        from,
                        from_name,
                        to,
                        new_name,
                    } => {
                        if sim.get(*from).map(|(n, ..)| n.as_str()) != Some(from_name.as_str())
                            || *to > sim.len()
                            || sim.len() >= crate::sync::MAX_SHEET_INDEX
                            || sim.iter().any(|(n, ..)| n.eq_ignore_ascii_case(new_name))
                        {
                            return false;
                        }
                        sim.insert(*to, (new_name.clone(), false, false));
                    }
                    SheetTabOp::Visibility {
                        index,
                        name,
                        before_hidden,
                        before_very_hidden,
                        after_hidden,
                        after_very_hidden,
                    } => {
                        let Some(entry) = sim.get_mut(*index) else {
                            return false;
                        };
                        if entry.0 != *name
                            || entry.1 != *before_hidden
                            || entry.2 != *before_very_hidden
                        {
                            return false;
                        }
                        entry.1 = *after_hidden;
                        entry.2 = *after_very_hidden;
                        if !sim.iter().any(|(_, h, vh)| !*h && !*vh) {
                            return false;
                        }
                    }
                }
            }
            sim.len() == self.after_sheets.len()
                && sim
                    .iter()
                    .zip(&self.after_sheets)
                    .all(|((n, ..), exp)| n == exp)
        } else {
            if !self.is_reversible() {
                return false;
            }
            if wb.sheets.len() != self.after_sheets.len()
                || wb
                    .sheets
                    .iter()
                    .zip(&self.after_sheets)
                    .any(|(s, name)| s.name != *name)
            {
                return false;
            }
            let mut sim: Vec<(Option<usize>, String, bool, bool)> = wb
                .sheets
                .iter()
                .enumerate()
                .map(|(i, s)| (Some(i), s.name.clone(), s.hidden, s.very_hidden))
                .collect();
            let mut removed = Vec::new();
            for op in self.ops.iter().rev() {
                match op {
                    SheetTabOp::Insert { index, sheet } => {
                        if sim.len() <= 1 || *index >= sim.len() {
                            return false;
                        }
                        let (live_idx, name, ..) = &sim[*index];
                        if *name != sheet.name {
                            return false;
                        }
                        // The live names matched after_sheets above. A later Rename in this
                        // same patch was already reversed in sim, but not in the live workbook.
                        if let Some(orig_si) = *live_idx
                            && !sheet.matches_sheet_contents(wb, &wb.sheets[orig_si])
                        {
                            return false;
                        }
                        removed.extend(*live_idx);
                        sim.remove(*index);
                        if !sim.iter().any(|(_, _, h, vh)| !*h && !*vh) {
                            return false;
                        }
                    }
                    SheetTabOp::Rename {
                        index,
                        old_name,
                        new_name,
                    } => {
                        if sim.get(*index).map(|(_, n, ..)| n.as_str()) != Some(new_name.as_str())
                            || sim
                                .iter()
                                .enumerate()
                                .any(|(i, (_, n, ..))| i != *index && n.eq_ignore_ascii_case(old_name))
                        {
                            return false;
                        }
                        sim[*index].1 = old_name.clone();
                    }
                    SheetTabOp::Move { from, to } => {
                        if *to >= sim.len() || *from >= sim.len() || from == to {
                            return false;
                        }
                        let item = sim.remove(*to);
                        sim.insert(*from, item);
                    }
                    SheetTabOp::Visibility {
                        index,
                        name,
                        before_hidden,
                        before_very_hidden,
                        after_hidden,
                        after_very_hidden,
                    } => {
                        let Some(entry) = sim.get_mut(*index) else {
                            return false;
                        };
                        if entry.1 != *name
                            || entry.2 != *after_hidden
                            || entry.3 != *after_very_hidden
                        {
                            return false;
                        }
                        entry.2 = *before_hidden;
                        entry.3 = *before_very_hidden;
                        if !sim.iter().any(|(_, _, h, vh)| !*h && !*vh) {
                            return false;
                        }
                    }
                    SheetTabOp::Delete { .. } | SheetTabOp::Duplicate { .. } => return false,
                }
            }
            sim.len() == self.base_sheets.len()
                && sim
                    .iter()
                    .zip(&self.base_sheets)
                    .all(|((_, n, ..), exp)| n == exp)
                && (removed.is_empty() || Self::removal_keeps_later_work(wb, &removed))
        }
    }

    /// The insertion carried neither reports nor names, so any on these sheets were added later
    /// and would be lost, as would formulas elsewhere that have come to read the sheets.
    fn removal_keeps_later_work(wb: &Workbook, removed: &[usize]) -> bool {
        !wb.pivots.iter().any(|p| removed.contains(&p.target_sheet))
            && !wb.external_pivots.iter().any(|p| {
                removed.iter().any(|&i| wb.sheets[i].identity == p.sheet_id)
            })
            && !wb.names.iter().any(|(name, scope, _)| {
                is_shared_defined_name(name) && scope.is_some_and(|i| removed.contains(&i))
            })
            && !crate::sheet_ops::has_outside_consumers(wb, removed)
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.apply_committed_with_sources(wb, forward, &[])
    }

    pub(crate) fn apply_committed_with_sources(
        &self, wb: &mut Workbook, forward: bool, copy_sources: &[Sheet],
    ) -> bool {
        if !self.matches(wb, forward) {
            return false;
        }
        if forward {
            for op in &self.ops {
                let ok = match op {
                    SheetTabOp::Insert { index, sheet } => {
                        let built = sheet.to_sheet(wb);
                        crate::sheet_ops::insert_sheet(wb, *index, built)
                    }
                    SheetTabOp::Rename {
                        index, new_name, ..
                    } => crate::sheet_ops::rename_sheet(wb, *index, new_name),
                    SheetTabOp::Delete { index, .. } => crate::sheet_ops::delete_sheet(wb, *index),
                    SheetTabOp::Move { from, to } => {
                        crate::sheet_ops::reorder_sheet(wb, *from, *to)
                    }
                    SheetTabOp::Duplicate {
                        from,
                        to,
                        new_name,
                        ..
                    } => crate::sheet_ops::duplicate_sheet_from_view(wb, *from, *to, new_name, copy_sources),
                    SheetTabOp::Visibility {
                        index,
                        after_hidden,
                        after_very_hidden,
                        ..
                    } => crate::sheet_ops::set_sheet_visibility(
                        wb,
                        *index,
                        visibility_from_flags(*after_hidden, *after_very_hidden),
                    ),
                };
                if !ok {
                    return false;
                }
            }
            true
        } else {
            for op in self.ops.iter().rev() {
                let ok = match op {
                    SheetTabOp::Insert { index, .. } => crate::sheet_ops::delete_sheet(wb, *index),
                    SheetTabOp::Rename {
                        index, old_name, ..
                    } => crate::sheet_ops::rename_sheet(wb, *index, old_name),
                    SheetTabOp::Move { from, to } => {
                        crate::sheet_ops::reorder_sheet(wb, *to, *from)
                    }
                    SheetTabOp::Visibility {
                        index,
                        before_hidden,
                        before_very_hidden,
                        ..
                    } => crate::sheet_ops::set_sheet_visibility(
                        wb,
                        *index,
                        visibility_from_flags(*before_hidden, *before_very_hidden),
                    ),
                    SheetTabOp::Delete { .. } | SheetTabOp::Duplicate { .. } => return false,
                };
                if !ok {
                    return false;
                }
            }
            true
        }
    }

    pub fn label(&self) -> &'static str {
        if self.ops.len() == 1 {
            self.ops[0].label()
        } else {
            "批量调整工作表"
        }
    }
}

fn simulate_sheet_names(base: &[String], ops: &[SheetTabOp]) -> Option<Vec<String>> {
    let mut names = base.to_vec();
    for op in ops {
        match op {
            SheetTabOp::Insert { index, sheet } => {
                if *index > names.len()
                    || names.len() >= crate::sync::MAX_SHEET_INDEX
                    || !valid_excel_sheet_label(&sheet.name)
                    || names.iter().any(|n| n.eq_ignore_ascii_case(&sheet.name))
                {
                    return None;
                }
                names.insert(*index, sheet.name.clone());
            }
            SheetTabOp::Rename {
                index,
                old_name,
                new_name,
            } => {
                if names.get(*index).map(String::as_str) != Some(old_name.as_str())
                    || !valid_excel_sheet_label(new_name)
                    || old_name == new_name
                    || names
                        .iter()
                        .enumerate()
                        .any(|(i, n)| i != *index && n.eq_ignore_ascii_case(new_name))
                {
                    return None;
                }
                names[*index] = new_name.clone();
            }
            SheetTabOp::Delete { index, name } => {
                if names.len() <= 1 || names.get(*index).map(String::as_str) != Some(name.as_str())
                {
                    return None;
                }
                names.remove(*index);
            }
            SheetTabOp::Move { from, to } => {
                if *from >= names.len() || *to >= names.len() || from == to {
                    return None;
                }
                let item = names.remove(*from);
                names.insert(*to, item);
            }
            SheetTabOp::Duplicate {
                from,
                from_name,
                to,
                new_name,
            } => {
                if names.get(*from).map(String::as_str) != Some(from_name.as_str())
                    || *to > names.len()
                    || names.len() >= crate::sync::MAX_SHEET_INDEX
                    || !valid_excel_sheet_label(new_name)
                    || names.iter().any(|n| n.eq_ignore_ascii_case(new_name))
                {
                    return None;
                }
                names.insert(*to, new_name.clone());
            }
            SheetTabOp::Visibility { index, name, .. } => {
                if names.get(*index).map(String::as_str) != Some(name.as_str()) {
                    return None;
                }
            }
        }
    }
    Some(names)
}

/// Validate strictly ascending, non-overlapping closed `(lo, hi)` row deletion intervals.
fn valid_delete_row_intervals_slice(intervals: &[(u32, u32)]) -> bool {
    if intervals.is_empty() || intervals.len() > MAX_DELETE_ROW_INTERVALS {
        return false;
    }
    let mut prev_hi: Option<u32> = None;
    let mut total: u64 = 0;
    for &(lo, hi) in intervals {
        if lo > hi || hi >= crate::sync::MAX_ROWS {
            return false;
        }
        if let Some(p) = prev_hi
            && lo <= p
        {
            return false;
        }
        total = total.saturating_add(u64::from(hi - lo) + 1);
        prev_hi = Some(hi);
    }
    total >= 1 && total < u64::from(crate::sync::MAX_ROWS)
}

/// Validate protection, pivot partial-slice, and CSE array partial-slice safety across
/// the union of all discontiguous row intervals on `wb.sheets[sheet]`.
pub fn validate_delete_row_intervals_on_workbook(
    wb: &Workbook,
    sheet: usize,
    intervals: &[(u32, u32)],
) -> Result<(), String> {
    let sh = wb
        .sheets
        .get(sheet)
        .ok_or_else(|| "目标工作表不存在".to_string())?;
    if !valid_delete_row_intervals_slice(intervals) {
        return Err("无效的批量删行区间".to_string());
    }
    if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet)
        && !prot.can(ProtOp::DeleteRows)
    {
        return Err("工作表已受保护，不允许删除行".to_string());
    }
    validate_row_removal_splits_nothing(wb, sheet, intervals)
}

/// The part of the row deletion check that ignores protection, for an undo which takes back
/// rows the same edit inserted.
pub(crate) fn validate_row_removal_splits_nothing(
    wb: &Workbook,
    sheet: usize,
    intervals: &[(u32, u32)],
) -> Result<(), String> {
    let sh = wb
        .sheets
        .get(sheet)
        .ok_or_else(|| "目标工作表不存在".to_string())?;
    let del = crate::structural::RowDeleteMap::from_intervals(intervals)
        .ok_or_else(|| "无效的批量删行区间".to_string())?;
    let pivot_partial = wb
        .pivots
        .iter()
        .any(|p| p.target_sheet == sheet && del.partially_slices_span(p.rect.0, p.rect.2))
        || wb
            .external_pivots
            .iter()
            .any(|p| p.sheet_id == sh.identity && del.partially_slices_span(p.rect.0, p.rect.2));
    if pivot_partial {
        return Err("不能更改数据透视表的该部分（请整体移动或删除透视表）".to_string());
    }
    if del.slices_array(sh, crate::refs::Axis::Row) {
        return Err("不能更改数组公式的一部分".to_string());
    }
    Ok(())
}

/// Portable, host-arbitrated collaborative transaction patch for batched discontiguous
/// whole-row deletion (e.g., filtered visible-row delete, delete blank rows).
///
/// Carries strictly ascending, non-overlapping closed `(lo, hi)` row intervals, applied
/// atomically in one `O(N log K)` pass across all 16 coordinate participants, `Peer`,
/// `BaselineBook`, and `LockTable`. Non-reversible in collaboration (`is_reversible() == false`,
/// matching single-interval `Structural::DeleteRows`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteRowIntervalsPatch {
    pub sheet: usize,
    pub sheet_names: Vec<(usize, String)>,
    /// Strictly ascending, non-overlapping closed `(lo, hi)` row intervals (`lo <= hi < MAX_ROWS`).
    pub delete_row_intervals: Vec<(u32, u32)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

impl DeleteRowIntervalsPatch {
    /// Prepare a validated, adjacent-coalesced `DeleteRowIntervalsPatch` on `wb`.
    pub fn prepare(
        wb: &Workbook,
        sheet: usize,
        intervals: Vec<(u32, u32)>,
        label: Option<String>,
    ) -> Result<Self, String> {
        if !valid_delete_row_intervals_slice(&intervals) {
            return Err("无效的批量删行区间".to_string());
        }
        // Coalesce adjacent closed intervals (e.g., (2,2) + (3,4) -> (2,4)) for compact wire payload.
        let mut coalesced: Vec<(u32, u32)> = Vec::with_capacity(intervals.len());
        for (lo, hi) in intervals {
            if let Some(last) = coalesced.last_mut()
                && lo == last.1.saturating_add(1)
            {
                last.1 = hi;
            } else {
                coalesced.push((lo, hi));
            }
        }
        validate_delete_row_intervals_on_workbook(wb, sheet, &coalesced)?;
        let sheet_names = wb
            .sheets
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.name.clone()))
            .collect();
        let clean_label = label.unwrap_or_default();
        if clean_label.len() > crate::sync::MAX_SHORT_TEXT {
            return Err("批量删行标签过长".to_string());
        }
        let patch = Self {
            sheet,
            sheet_names,
            delete_row_intervals: coalesced,
            label: clean_label,
        };
        if !patch.can_install(wb) {
            return Err("目标工作表结构无效，无法批量删除行".to_string());
        }
        Ok(patch)
    }

    /// Host/client full validation against live `wb` (sheet names, intervals, `ProtOp::DeleteRows`,
    /// pivot partial-slice, and CSE array partial-slice).
    pub fn validate(&self, wb: &Workbook) -> Result<(), String> {
        if !self.can_install(wb) {
            return Err("目标工作表结构已变更，无法批量删除行".to_string());
        }
        validate_delete_row_intervals_on_workbook(wb, self.sheet, &self.delete_row_intervals)
    }

    #[inline]
    pub fn sheet(&self) -> usize {
        self.sheet
    }

    #[inline]
    pub fn sheet_name(&self) -> &str {
        self.sheet_names
            .iter()
            .find(|(i, _)| *i == self.sheet)
            .map_or("", |(_, n)| n.as_str())
    }

    #[inline]
    pub fn intervals(&self) -> &[(u32, u32)] {
        &self.delete_row_intervals
    }

    /// `(start_row, count)` pairs in ascending order.
    pub fn start_count_pairs(&self) -> Vec<(u32, u32)> {
        self.delete_row_intervals
            .iter()
            .map(|&(lo, hi)| (lo, hi - lo + 1))
            .collect()
    }

    #[inline]
    pub fn min_start_row(&self) -> u32 {
        self.delete_row_intervals.first().map_or(0, |&(lo, _)| lo)
    }

    #[inline]
    pub fn total_rows(&self) -> u32 {
        self.delete_row_intervals
            .iter()
            .fold(0u32, |acc, &(lo, hi)| acc.saturating_add(hi - lo + 1))
    }

    /// Equivalent reverse-order (bottom-to-top) single `Structural::DeleteRows` steps.
    pub fn structural_steps_rev(&self) -> Vec<crate::structural::Structural> {
        self.delete_row_intervals
            .iter()
            .rev()
            .map(|&(lo, hi)| crate::structural::Structural::DeleteRows {
                at: lo,
                n: hi - lo + 1,
            })
            .collect()
    }

    #[inline]
    pub fn is_reversible(&self) -> bool {
        false
    }

    /// One index for a batch of post-commit cursor and selection remappings.
    pub fn row_mapping(&self) -> Option<crate::structural::RowDeleteMap> {
        crate::structural::RowDeleteMap::from_intervals(&self.delete_row_intervals)
    }

    pub fn map_row(&self, row: u32) -> Option<u32> {
        self.row_mapping()?.map(row)
    }

    pub fn map_range(&self, r1: u32, r2: u32) -> Option<(u32, u32)> {
        self.row_mapping()?.map_range(r1, r2)
    }

    pub fn map_merge_rect(
        &self,
        (r1, c1, r2, c2): (u32, u32, u32, u32),
    ) -> Option<(u32, u32, u32, u32)> {
        let (nr1, nr2) = self.map_range(r1, r2)?;
        (nr2 > nr1 || c2 > c1).then_some((nr1, c1, nr2, c2))
    }

    pub fn map_freeze_or_clamp(&self, row: u32) -> u32 {
        self.row_mapping().map_or(row, |del| del.map_freeze_or_clamp(row))
    }

    pub fn rewrite_formula_for_source(
        &self,
        formula: &str,
        own_sheet: &str,
        target_sheet: &str,
        biff8: bool,
    ) -> String {
        crate::structural::RowDeleteMap::from_intervals(&self.delete_row_intervals).map_or_else(
            || formula.to_string(),
            |del| del.rewrite_formula_for_source(formula, own_sheet, target_sheet, biff8),
        )
    }

    pub fn target_sheet(&self) -> usize {
        self.sheet
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        let mut sheets: Vec<usize> = self.sheet_names.iter().map(|(i, _)| *i).collect();
        if !sheets.contains(&self.sheet) {
            sheets.push(self.sheet);
        }
        sheets.sort_unstable();
        sheets.dedup();
        sheets
    }

    pub fn is_empty(&self) -> bool {
        self.delete_row_intervals.is_empty()
    }

    pub fn wire_valid(&self) -> bool {
        self.sheet < crate::sync::MAX_SHEET_INDEX
            && self.label.len() <= crate::sync::MAX_SHORT_TEXT
            && valid_sheet_name_table(&self.sheet_names)
            && self.sheet_names.iter().any(|(i, _)| *i == self.sheet)
            && valid_delete_row_intervals_slice(&self.delete_row_intervals)
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && wb.sheets.get(self.sheet).is_some()
            && self.sheet_names.len() == wb.sheets.len()
            && self
                .sheet_names
                .iter()
                .all(|(i, name)| wb.sheets.get(*i).is_some_and(|s| s.name == *name))
    }

    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        self.matches(wb, true).then(|| self.clone())
    }

    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        forward && self.validate(wb).is_ok()
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !forward || !self.can_install(wb) {
            return false;
        }
        crate::structural::delete_row_intervals_wb(wb, self.sheet, &self.delete_row_intervals);
        wb.dirty = true;
        true
    }

    pub fn label(&self) -> &str {
        if self.label.is_empty() {
            "批量删除行"
        } else {
            &self.label
        }
    }
}

/// Explicitly tagged wire payload for `Msg::RoomTx*` collaborative transaction
/// frames.
///
/// Mirrors [`TxPatch`] with an explicit `"kind"` discriminator on the wire so
/// `DefinedNames`, `AxisPermute`, `CellShift`, `ConditionalPaste`, `SheetTab`,
/// `CanvasObjects`, `Table`, and `DeleteRowIntervals` payloads are unambiguously
/// framed while leaving legacy `Msg::CellShift*` frames untouched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum RoomTxPatch {
    ConditionalPaste(crate::cell_shift_patch::ConditionalPastePatch),
    DefinedNames(DefinedNamesPatch),
    AxisPermute(AxisPermutePatch),
    CellShift(CellShiftPatch),
    SheetTab(SheetTabPatch),
    CanvasObjects(CanvasObjectsPatch),
    Table(TablePatch),
    DeleteRowIntervals(DeleteRowIntervalsPatch),
    AxisStructural(AxisStructuralPatch),
    Subtotal(SubtotalPatch),
    DeleteBandRows(DeleteBandRowsPatch),
}

impl From<DefinedNamesPatch> for RoomTxPatch {
    fn from(patch: DefinedNamesPatch) -> Self {
        Self::DefinedNames(patch)
    }
}

impl From<AxisPermutePatch> for RoomTxPatch {
    fn from(patch: AxisPermutePatch) -> Self {
        Self::AxisPermute(patch)
    }
}

impl From<CellShiftPatch> for RoomTxPatch {
    fn from(patch: CellShiftPatch) -> Self {
        Self::CellShift(patch)
    }
}

impl From<SheetTabPatch> for RoomTxPatch {
    fn from(patch: SheetTabPatch) -> Self {
        Self::SheetTab(patch)
    }
}

impl From<CanvasObjectsPatch> for RoomTxPatch {
    fn from(patch: CanvasObjectsPatch) -> Self {
        Self::CanvasObjects(patch)
    }
}

impl From<TablePatch> for RoomTxPatch {
    fn from(patch: TablePatch) -> Self {
        Self::Table(patch)
    }
}

impl From<DeleteRowIntervalsPatch> for RoomTxPatch {
    fn from(patch: DeleteRowIntervalsPatch) -> Self {
        Self::DeleteRowIntervals(patch)
    }
}

impl From<AxisStructuralPatch> for RoomTxPatch {
    fn from(patch: AxisStructuralPatch) -> Self {
        Self::AxisStructural(patch)
    }
}

impl From<SubtotalPatch> for RoomTxPatch {
    fn from(patch: SubtotalPatch) -> Self {
        Self::Subtotal(patch)
    }
}

impl From<DeleteBandRowsPatch> for RoomTxPatch {
    fn from(patch: DeleteBandRowsPatch) -> Self {
        Self::DeleteBandRows(patch)
    }
}

impl From<TxPatch> for RoomTxPatch {
    fn from(patch: TxPatch) -> Self {
        match patch {
            TxPatch::CellShift(p) => Self::CellShift(*p),
            TxPatch::DefinedNames(p) => Self::DefinedNames(p),
            TxPatch::AxisPermute(p) => Self::AxisPermute(p),
            TxPatch::ConditionalPaste(p) => Self::ConditionalPaste(*p),
            TxPatch::SheetTab(p) => Self::SheetTab(p),
            TxPatch::CanvasObjects(mut p) => {
                // The room's journal must not hold on to what only the local history needs.
                p.deleted_media = Default::default();
                Self::CanvasObjects(*p)
            }
            TxPatch::Table(p) => Self::Table(*p),
            TxPatch::DeleteRowIntervals(p) => Self::DeleteRowIntervals(p),
            TxPatch::AxisStructural(p) => Self::AxisStructural(*p),
            TxPatch::Subtotal(p) => Self::Subtotal(*p),
            TxPatch::DeleteBandRows(p) => Self::DeleteBandRows(p),
        }
    }
}

impl From<RoomTxPatch> for TxPatch {
    fn from(patch: RoomTxPatch) -> Self {
        match patch {
            RoomTxPatch::CellShift(p) => Self::CellShift(Box::new(p)),
            RoomTxPatch::DefinedNames(p) => Self::DefinedNames(p),
            RoomTxPatch::AxisPermute(p) => Self::AxisPermute(p),
            RoomTxPatch::ConditionalPaste(p) => Self::ConditionalPaste(Box::new(p)),
            RoomTxPatch::SheetTab(p) => Self::SheetTab(p),
            RoomTxPatch::CanvasObjects(p) => Self::CanvasObjects(Box::new(p)),
            RoomTxPatch::Table(p) => Self::Table(Box::new(p)),
            RoomTxPatch::DeleteRowIntervals(p) => Self::DeleteRowIntervals(p),
            RoomTxPatch::AxisStructural(p) => Self::AxisStructural(Box::new(p)),
            RoomTxPatch::Subtotal(p) => Self::Subtotal(Box::new(p)),
            RoomTxPatch::DeleteBandRows(p) => Self::DeleteBandRows(p),
        }
    }
}

impl RoomTxPatch {
    pub fn prepare(wb: &Workbook, intent: &TxIntent) -> Option<Self> {
        TxPatch::prepare(wb, intent).map(Self::from)
    }

    pub fn as_defined_names(&self) -> Option<&DefinedNamesPatch> {
        match self {
            Self::DefinedNames(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_axis_permute(&self) -> Option<&AxisPermutePatch> {
        match self {
            Self::AxisPermute(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_cell_shift(&self) -> Option<&CellShiftPatch> {
        match self {
            Self::CellShift(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_sheet_tab(&self) -> Option<&SheetTabPatch> {
        match self {
            Self::SheetTab(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_canvas_objects(&self) -> Option<&CanvasObjectsPatch> {
        match self {
            Self::CanvasObjects(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_table(&self) -> Option<&TablePatch> {
        match self {
            Self::Table(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_delete_row_intervals(&self) -> Option<&DeleteRowIntervalsPatch> {
        match self {
            Self::DeleteRowIntervals(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_axis_structural(&self) -> Option<&AxisStructuralPatch> {
        match self {
            Self::AxisStructural(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_subtotal(&self) -> Option<&SubtotalPatch> {
        match self {
            Self::Subtotal(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_delete_band_rows(&self) -> Option<&DeleteBandRowsPatch> {
        match self {
            Self::DeleteBandRows(p) => Some(p),
            _ => None,
        }
    }

    pub fn to_tx_patch(&self) -> TxPatch {
        TxPatch::from(self.clone())
    }

    /// Payload actually carried, not the sender's highest advertised capability.
    pub fn required_axis_version(&self) -> u16 {
        match self {
            Self::AxisPermute(p) if p.inverse_loss.is_some() => crate::sync::AXIS_INVERSE_VERSION,
            _ if self.needs_inserted_border_sync() => 1,
            _ => 0,
        }
    }

    pub fn needs_inserted_border_sync(&self) -> bool {
        matches!(self, Self::AxisStructural(p) if p.has_inserted_borders())
    }

    pub fn needs_dynamic_array_sync(&self) -> bool {
        matches!(self, Self::ConditionalPaste(p) if p.needs_dynamic_array_sync())
    }

    pub fn needs_record_move_sync(&self) -> bool {
        matches!(self, Self::ConditionalPaste(p) if p.cut || p.reorder_rect().is_some()
            || p.sheets.iter().any(|s| !s.hyperlinks.is_empty()) || p.carries_formula_values())
    }

    pub fn needs_table_image_sync(&self) -> bool {
        matches!(self, Self::ConditionalPaste(p) if p.uses_table_or_image())
    }

    pub fn needs_validation_sync(&self) -> bool {
        matches!(self, Self::ConditionalPaste(p) if p.uses_validations())
    }

    pub fn needs_sheet_tab_sync(&self) -> bool {
        matches!(self, Self::SheetTab(_))
    }

    pub fn needs_canvas_object_sync(&self) -> bool {
        matches!(self, Self::CanvasObjects(_))
    }

    /// Include both serialized sides, also for inverse edits and moves between sheets.
    pub fn needs_extended_layout(&self) -> bool {
        use crate::sync::{extended_cf, extended_cf_block};
        fn in_undo(u: &PortableStructuralUndoDelta) -> bool {
            u.page.as_ref().is_some_and(|p| !p.print_area_union.is_empty())
                || u.cf.iter().any(|(_, s)| extended_cf(s))
        }
        match self {
            Self::SheetTab(p) => p.ops.iter().any(|op| {
                matches!(op, SheetTabOp::Insert { sheet, .. }
                    if sheet.page.as_ref().is_some_and(|v| !v.print_area_union.is_empty()))
            }),
            Self::ConditionalPaste(p) => p.sheets.iter().any(|s| {
                s.rules.as_ref().is_some_and(|(a, b)| extended_cf(a) || extended_cf(b))
            }),
            Self::Table(p) => p.cf.iter().any(|r| {
                extended_cf_block(&r.before) || extended_cf_block(&r.after)
            }),
            Self::CellShift(p) => p.needs_extended_layout(),
            Self::AxisStructural(p) => in_undo(&p.undo),
            Self::Subtotal(p) => in_undo(&p.undo),
            Self::DeleteBandRows(p) => p.undo.as_deref().is_some_and(in_undo),
            _ => false,
        }
    }

    /// Check all serialized images, including the before-image used by undo and CAS.
    pub fn needs_filter_time(&self) -> bool {
        fn in_undo(u: &PortableStructuralUndoDelta) -> bool {
            u.filter
                .as_ref()
                .and_then(Option::as_ref)
                .is_some_and(OverlayFilter::uses_filter_time)
                || u.tables
                    .as_ref()
                    .is_some_and(|v| v.iter().any(OverlayFilter::table_uses_filter_time))
        }
        match self {
            Self::SheetTab(p) => p.ops.iter().any(|op| {
                matches!(op,
                SheetTabOp::Insert { sheet, .. }
                    if sheet.filter.as_ref().is_some_and(OverlayFilter::uses_filter_time))
            }),
            Self::Table(p) => {
                p.before_filter
                    .iter()
                    .chain(&p.after_filter)
                    .any(OverlayFilter::uses_filter_time)
                    || p.sheet_tables.iter().any(|s| {
                        s.before_tables
                            .iter()
                            .chain(&s.after_tables)
                            .any(OverlayFilter::table_uses_filter_time)
                    })
            }
            Self::AxisStructural(p) => in_undo(&p.undo),
            Self::Subtotal(p) => in_undo(&p.undo),
            Self::DeleteBandRows(p) => p.undo.as_deref().is_some_and(in_undo),
            _ => false,
        }
    }
    /// True when this patch carries non-default chart-filter state (`hidden_categories`,
    /// `series_name_mode`, or `cat_name_mode`), gated on `chart_filter_version >= 1`.
    pub fn needs_chart_filter_sync(&self) -> bool {
        match self {
            Self::CanvasObjects(p) => p.uses_chart_filter(),
            Self::CellShift(p) => p
                .charts
                .iter()
                .any(|c| c.before.uses_chart_filter() || c.after.uses_chart_filter()),
            Self::AxisStructural(p) => p
                .undo
                .charts
                .iter()
                .any(|(_, _, s, _)| s.uses_chart_filter()),
            Self::DeleteBandRows(p) => p
                .undo
                .as_ref()
                .is_some_and(|u| u.charts.iter().any(|(_, _, s, _)| s.uses_chart_filter())),
            _ => false,
        }
    }

    /// True when cells give up their pictures, gated on `cell_float_version >= 1`.
    pub fn needs_cell_float(&self) -> bool {
        matches!(self, Self::CanvasObjects(p) if p.cell_release.is_some())
    }

    /// True for Gen 6 peer-equality transaction patches (`Table`, `DeleteRowIntervals`,
    /// `AxisStructural`, `Subtotal`), gated on Protocol Gen 6 (`PROTOCOL_GEN_PEER_EQ_META`).
    pub fn needs_peer_eq_gen6(&self) -> bool {
        matches!(
            self,
            Self::Table(_)
                | Self::DeleteRowIntervals(_)
                | Self::AxisStructural(_)
                | Self::Subtotal(_)
        )
    }

    /// True for patches introduced with Protocol Gen 10 (`PROTOCOL_GEN_BAND_DELETE`). Older
    /// clients cannot decode them, so the whole room must support the generation first.
    pub fn needs_band_delete_gen10(&self) -> bool {
        matches!(self, Self::DeleteBandRows(_))
    }

    /// True for pastes that replace array formulas and for broken external links, which clients
    /// below `PROTOCOL_GEN_PASTE_ARRAYS_LINKS` would apply only in part. The same holds for new
    /// sheets with print settings: those clients drop the page breaks and orientation.
    pub fn needs_arrays_links_gen13(&self) -> bool {
        match self {
            Self::ConditionalPaste(p) => p.needs_arrays_links_gen13(),
            Self::SheetTab(p) => p
                .ops
                .iter()
                .any(|op| matches!(op, SheetTabOp::Insert { sheet, .. } if sheet.page.is_some())),
            _ => false,
        }
    }

    pub fn needs_conditional_axis_styles(&self) -> bool {
        matches!(self, Self::ConditionalPaste(p) if p.sheets.iter().any(|s| s.clears_axis_styles()))
    }

    pub fn needs_atomic_xlinks(&self) -> bool {
        matches!(self, Self::ConditionalPaste(p) if p.needs_atomic_xlinks())
    }

    /// Must be negotiated before publication and rechecked under the room's order lock.
    pub fn needs_native_shift(&self) -> bool {
        match self {
            Self::ConditionalPaste(p) => p.needs_native_shift(),
            Self::CellShift(p) => p.needs_native_shift(),
            Self::DeleteBandRows(p) => p.needs_native_shift(),
            _ => false,
        }
    }

    /// Number of per-cell LWW op timestamps consumed by this patch on commit.
    pub fn cell_op_count(&self) -> usize {
        self.cell_op_count_for_phase(true)
    }

    /// Number of per-cell LWW op timestamps consumed by this patch for a given commit direction.
    pub fn cell_op_count_for_phase(&self, forward: bool) -> usize {
        match self {
            Self::CellShift(p) => p.cells.len(),
            Self::ConditionalPaste(p) => p.cells.len(),
            Self::SheetTab(p) => {
                if forward {
                    p.cell_op_count()
                } else {
                    0
                }
            }
            Self::CanvasObjects(p) => p.cell_op_count_for_phase(forward),
            Self::Table(p) => p.cell_op_count_for_phase(forward),
            Self::AxisStructural(p) => p.cell_op_count_for_phase(forward),
            Self::Subtotal(p) => p.cell_op_count_for_phase(forward),
            Self::DeleteBandRows(p) => p.cell_op_count_for_phase(forward),
            Self::DefinedNames(_) | Self::AxisPermute(_) | Self::DeleteRowIntervals(_) => 0,
        }
    }

    pub fn target_sheet(&self) -> usize {
        match self {
            Self::DefinedNames(p) => p.target_sheet(),
            Self::AxisPermute(p) => p.target_sheet(),
            Self::ConditionalPaste(p) => p.target_sheet(),
            Self::CellShift(p) => p.target_sheet(),
            Self::SheetTab(p) => p.target_sheet(),
            Self::CanvasObjects(p) => p.target_sheet(),
            Self::Table(p) => p.target_sheet(),
            Self::DeleteRowIntervals(p) => p.target_sheet(),
            Self::AxisStructural(p) => p.target_sheet(),
            Self::Subtotal(p) => p.target_sheet(),
            Self::DeleteBandRows(p) => p.target_sheet(),
        }
    }

    pub fn referenced_sheets(&self) -> Vec<usize> {
        match self {
            Self::DefinedNames(p) => p.referenced_sheets(),
            Self::AxisPermute(p) => p.referenced_sheets(),
            Self::ConditionalPaste(p) => p.referenced_sheets(),
            Self::CellShift(p) => p.referenced_sheets(),
            Self::SheetTab(p) => p.referenced_sheets(),
            Self::CanvasObjects(p) => p.referenced_sheets(),
            Self::Table(p) => p.referenced_sheets(),
            Self::DeleteRowIntervals(p) => p.referenced_sheets(),
            Self::AxisStructural(p) => p.referenced_sheets(),
            Self::Subtotal(p) => p.referenced_sheets(),
            Self::DeleteBandRows(p) => p.referenced_sheets(),
        }
    }

    pub fn wire_valid(&self) -> bool {
        match self {
            Self::DefinedNames(p) => p.wire_valid(),
            Self::AxisPermute(p) => p.wire_valid(),
            Self::ConditionalPaste(p) => p.wire_valid(),
            Self::CellShift(p) => p.wire_valid(),
            Self::SheetTab(p) => p.wire_valid(),
            Self::CanvasObjects(p) => p.wire_valid(),
            Self::Table(p) => p.wire_valid(),
            Self::DeleteRowIntervals(p) => p.wire_valid(),
            Self::AxisStructural(p) => p.wire_valid(),
            Self::Subtotal(p) => p.wire_valid(),
            Self::DeleteBandRows(p) => p.wire_valid(),
        }
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        match self {
            Self::DefinedNames(p) => p.can_install(wb),
            Self::AxisPermute(p) => p.can_install(wb),
            Self::ConditionalPaste(p) => p.can_install(wb),
            Self::CellShift(p) => p.can_install(wb),
            Self::SheetTab(p) => p.can_install(wb),
            Self::CanvasObjects(p) => p.can_install(wb),
            Self::Table(p) => p.can_install(wb),
            Self::DeleteRowIntervals(p) => p.can_install(wb),
            Self::AxisStructural(p) => p.can_install(wb),
            Self::Subtotal(p) => p.can_install(wb),
            Self::DeleteBandRows(p) => p.can_install(wb),
        }
    }

    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        match self {
            Self::DefinedNames(p) => p.canonical_forward(wb).map(Self::DefinedNames),
            Self::AxisPermute(p) => p.canonical_forward(wb).map(Self::AxisPermute),
            Self::ConditionalPaste(p) => p.canonical_forward(wb).map(Self::ConditionalPaste),
            Self::CellShift(p) => p.canonical_forward(wb).map(Self::CellShift),
            Self::SheetTab(p) => p.canonical_forward(wb).map(Self::SheetTab),
            Self::CanvasObjects(p) => p.canonical_forward(wb).map(Self::CanvasObjects),
            Self::Table(p) => p.canonical_forward(wb).map(Self::Table),
            Self::DeleteRowIntervals(p) => p.canonical_forward(wb).map(Self::DeleteRowIntervals),
            Self::AxisStructural(p) => p.canonical_forward(wb).map(Self::AxisStructural),
            Self::Subtotal(p) => p.canonical_forward(wb).map(Self::Subtotal),
            Self::DeleteBandRows(p) => p.canonical_forward(wb).map(Self::DeleteBandRows),
        }
    }

    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        match self {
            Self::DefinedNames(p) => p.matches(wb, forward),
            Self::AxisPermute(p) => p.matches(wb, forward),
            Self::ConditionalPaste(p) => p.matches(wb, forward),
            Self::CellShift(p) => p.matches(wb, forward),
            Self::SheetTab(p) => p.matches(wb, forward),
            Self::CanvasObjects(p) => p.matches(wb, forward),
            Self::Table(p) => p.matches(wb, forward),
            Self::DeleteRowIntervals(p) => p.matches(wb, forward),
            Self::AxisStructural(p) => p.matches(wb, forward),
            Self::Subtotal(p) => p.matches(wb, forward),
            Self::DeleteBandRows(p) => p.matches(wb, forward),
        }
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        match self {
            Self::DefinedNames(p) => p.matches_replica(wb, forward),
            Self::AxisPermute(p) => p.matches_replica(wb, forward),
            Self::ConditionalPaste(p) => p.matches_replica(wb, forward),
            Self::CellShift(p) => p.matches_replica(wb, forward),
            Self::SheetTab(p) => p.matches_replica(wb, forward),
            Self::CanvasObjects(p) => p.matches_replica(wb, forward),
            Self::Table(p) => p.matches_replica(wb, forward),
            Self::DeleteRowIntervals(p) => p.matches_replica(wb, forward),
            Self::AxisStructural(p) => p.matches_replica(wb, forward),
            Self::Subtotal(p) => p.matches_replica(wb, forward),
            Self::DeleteBandRows(p) => p.matches_replica(wb, forward),
        }
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        match self {
            Self::DefinedNames(p) => p.apply(wb, forward),
            Self::AxisPermute(p) => p.apply(wb, forward),
            Self::ConditionalPaste(p) => p.apply(wb, forward),
            Self::CellShift(p) => p.apply(wb, forward),
            Self::SheetTab(p) => p.apply(wb, forward),
            Self::CanvasObjects(p) => p.apply(wb, forward),
            Self::Table(p) => p.apply(wb, forward),
            Self::DeleteRowIntervals(p) => p.apply(wb, forward),
            Self::AxisStructural(p) => p.apply(wb, forward),
            Self::Subtotal(p) => p.apply(wb, forward),
            Self::DeleteBandRows(p) => p.apply(wb, forward),
        }
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        match self {
            Self::DefinedNames(p) => p.apply_committed(wb, forward),
            Self::AxisPermute(p) => p.apply_committed(wb, forward),
            Self::ConditionalPaste(p) => p.apply_committed(wb, forward),
            Self::CellShift(p) => p.apply_committed(wb, forward),
            Self::SheetTab(p) => p.apply_committed(wb, forward),
            Self::CanvasObjects(p) => p.apply_committed(wb, forward),
            Self::Table(p) => p.apply_committed(wb, forward),
            Self::DeleteRowIntervals(p) => p.apply_committed(wb, forward),
            Self::AxisStructural(p) => p.apply_committed(wb, forward),
            Self::Subtotal(p) => p.apply_committed(wb, forward),
            Self::DeleteBandRows(p) => p.apply_committed(wb, forward),
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::DefinedNames(p) => p.label(),
            Self::AxisPermute(p) => p.label(),
            Self::ConditionalPaste(p) => p.label(),
            Self::SheetTab(p) => p.label(),
            Self::CanvasObjects(p) => p.label(),
            Self::Table(p) => p.label(),
            Self::DeleteRowIntervals(p) => p.label(),
            Self::AxisStructural(p) => p.label(),
            Self::Subtotal(p) => p.label(),
            Self::DeleteBandRows(p) => p.label(),
            Self::CellShift(p) => {
                if p.insert {
                    "插入单元格"
                } else {
                    "删除单元格"
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::DefinedNames(p) => p.is_empty(),
            Self::AxisPermute(p) => p.is_empty(),
            Self::ConditionalPaste(p) => p.is_empty(),
            Self::CellShift(p) => p.is_empty(),
            Self::SheetTab(p) => p.is_empty(),
            Self::CanvasObjects(p) => p.is_empty(),
            Self::Table(p) => p.is_empty(),
            Self::DeleteRowIntervals(p) => p.is_empty(),
            Self::AxisStructural(p) => p.is_empty(),
            Self::Subtotal(p) => p.is_empty(),
            Self::DeleteBandRows(p) => p.is_empty(),
        }
    }
}

#[cfg(test)]
mod sheet_tab_tests {
    use super::*;
    use crate::model::{Cell, Sheet, SheetVisibility, Value, Workbook};
    use crate::sync::{BaselineBook, LockTable, Peer, remap_sheet_index_reorder};

    fn make_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Alpha".into();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        let mut s2 = Sheet::new("Beta");
        s2.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=Alpha!A1*2")),
            },
        );
        wb.sheets.push(s2);
        let mut s3 = Sheet::new("Gamma");
        s3.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=SUM(Alpha:Gamma!A1)")),
            },
        );
        wb.sheets.push(s3);
        wb
    }

    #[test]
    fn sheet_tab_undo_uses_simulated_name_but_checks_live_content_after_rename() {
        let mut wb = make_wb();
        let index = wb.sheets.len();
        let patch = SheetTabPatch::prepare_ops(&wb, vec![
            SheetTabOp::Insert {
                index,
                sheet: Box::new(PortableNewSheet::blank("Draft")),
            },
            SheetTabOp::Rename { index, old_name: "Draft".into(), new_name: "Approved".into() },
        ]).unwrap();
        assert!(patch.apply_committed(&mut wb, true));
        assert_eq!(wb.sheets[index].name, "Approved");
        wb.sheets[index].name = "Changed".into();
        assert!(!patch.matches(&wb, false));
        wb.sheets[index].name = "Approved".into();
        wb.sheets[index].set(0, 0, Cell { value: Value::Number(17.0), formula: None });
        assert!(!patch.matches(&wb, false));
        wb.sheets[index].remove(0, 0);
        let style = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
        wb.sheets[index].set_style(2, 1, style);
        assert!(!patch.matches(&wb, false));
        wb.sheets[index].set_style(2, 1, 0);
        wb.sheets[index].freeze = Some((1, 0));
        assert!(!patch.matches(&wb, false));
        wb.sheets[index].freeze = None;
        wb.sheets[index].protection = Some(crate::protection::SheetProtection {
            sheet: true, ..Default::default()
        });
        assert!(!patch.matches(&wb, false));
        wb.sheets[index].protection = None;
        let old_cols = wb.sheets[index].cols.clone();
        wb.sheets[index].cols.set(1, 173.0);
        assert!(!patch.matches(&wb, false));
        wb.sheets[index].cols = old_cols;
        wb.sheets[index].row_levels.insert(1, 1);
        assert!(!patch.matches(&wb, false));
        wb.sheets[index].row_levels.clear();
        assert!(patch.matches(&wb, false));
        assert!(patch.apply_committed(&mut wb, false));
        assert_eq!(wb.sheets.len(), index);
        assert!(patch.apply_committed(&mut wb, true));
        assert_eq!(wb.sheets[index].name, "Approved");
    }

    #[test]
    fn sheet_tab_patch_covers_insert_rename_move_visibility_duplicate_delete_and_cas() {
        let mut wb = make_wb();

        // 1. Insert (with content) -> undo -> redo
        let mut new_sh = Sheet::new("Delta");
        new_sh.set(
            0,
            0,
            Cell {
                value: Value::Text("hello".into()),
                formula: None,
            },
        );
        new_sh.set(
            1,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=Alpha!A1+5")),
            },
        );
        let ins_patch = SheetTabPatch::prepare_ops(
            &wb,
            vec![SheetTabOp::Insert {
                index: 1,
                sheet: Box::new(PortableNewSheet::capture(&wb, &new_sh)),
            }],
        )
        .expect("insert patch");
        assert!(ins_patch.wire_valid());
        assert!(ins_patch.is_reversible());
        assert!(!ins_patch.is_append_only_at_end());
        assert_eq!(ins_patch.cell_op_count(), 2);
        assert!(ins_patch.apply_committed(&mut wb, true));
        assert_eq!(wb.sheets.len(), 4);
        assert_eq!(wb.sheets[1].name, "Delta");
        assert_eq!(
            wb.sheets[1].get(0, 0).map(|c| c.value.clone()),
            Some(Value::Text("hello".into()))
        );
        // Modifying the inserted sheet blocks undo CAS!
        wb.sheets[1].set(
            2,
            0,
            Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        assert!(!ins_patch.matches(&wb, false));
        wb.sheets[1].remove(2, 0);
        assert!(ins_patch.matches(&wb, false));
        assert!(ins_patch.apply_committed(&mut wb, false));
        assert_eq!(wb.sheets.len(), 3);
        assert!(ins_patch.apply_committed(&mut wb, true));
        assert_eq!(wb.sheets.len(), 4);
        assert!(ins_patch.apply_committed(&mut wb, false));

        // 2. Rename with cross-sheet formula rewrite + undo
        let ren_patch = SheetTabPatch::prepare_ops(
            &wb,
            vec![SheetTabOp::Rename {
                index: 0,
                old_name: "Alpha".into(),
                new_name: "Alpha New".into(),
            }],
        )
        .expect("rename patch");
        assert!(ren_patch.wire_valid());
        assert!(ren_patch.is_reversible());
        assert!(ren_patch.apply_committed(&mut wb, true));
        assert_eq!(wb.sheets[0].name, "Alpha New");
        assert_eq!(
            wb.sheets[1].get(0, 0).and_then(|c| c.formula.as_deref().map(str::to_string)).as_deref(),
            Some("='Alpha New'!A1*2")
        );
        assert!(ren_patch.apply_committed(&mut wb, false));
        assert_eq!(wb.sheets[0].name, "Alpha");
        assert_eq!(
            wb.sheets[1].get(0, 0).and_then(|c| c.formula.as_deref().map(str::to_string)).as_deref(),
            Some("='Alpha'!A1*2")
        );

        // 3. Move + undo
        let mv_patch = SheetTabPatch::prepare_ops(&wb, vec![SheetTabOp::Move { from: 0, to: 2 }])
            .expect("move patch");
        assert!(mv_patch.wire_valid());
        assert!(mv_patch.is_reversible());
        assert!(mv_patch.apply_committed(&mut wb, true));
        assert_eq!(
            wb.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["Beta", "Gamma", "Alpha"]
        );
        assert!(mv_patch.apply_committed(&mut wb, false));
        assert_eq!(
            wb.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["Alpha", "Beta", "Gamma"]
        );

        // 4. Visibility + undo + guard against hiding last visible
        let vis_patch = SheetTabPatch::prepare_ops(
            &wb,
            vec![SheetTabOp::Visibility {
                index: 1,
                name: "Beta".into(),
                before_hidden: false,
                before_very_hidden: false,
                after_hidden: true,
                after_very_hidden: false,
            }],
        )
        .expect("visibility patch");
        assert!(vis_patch.is_reversible());
        assert!(!vis_patch.changes_sheet_topology());
        assert!(vis_patch.apply_committed(&mut wb, true));
        assert_eq!(wb.sheets[1].visibility(), SheetVisibility::Hidden);
        assert!(vis_patch.apply_committed(&mut wb, false));
        assert_eq!(wb.sheets[1].visibility(), SheetVisibility::Visible);

        // 5. Duplicate (irreversible in collab)
        let dup_patch = SheetTabPatch::prepare_ops(
            &wb,
            vec![SheetTabOp::Duplicate {
                from: 0,
                from_name: "Alpha".into(),
                to: 1,
                new_name: "Alpha (2)".into(),
            }],
        )
        .expect("duplicate patch");
        assert!(!dup_patch.is_reversible());
        assert!(dup_patch.apply_committed(&mut wb, true));
        assert_eq!(wb.sheets.len(), 4);
        assert_eq!(wb.sheets[1].name, "Alpha (2)");
        assert_eq!(
            wb.sheets[1].get(0, 0).map(|c| c.value.clone()),
            Some(Value::Number(10.0))
        );

        // 6. Delete (irreversible in collab, reports pre-tx index for lock check)
        let del_patch = SheetTabPatch::prepare_ops(
            &wb,
            vec![SheetTabOp::Delete {
                index: 1,
                name: "Alpha (2)".into(),
            }],
        )
        .expect("delete patch");
        assert!(!del_patch.is_reversible());
        assert_eq!(
            del_patch.deleted_sheets_pre_tx(true),
            vec![(1, "Alpha (2)".to_string())]
        );
        assert!(del_patch.apply_committed(&mut wb, true));
        assert_eq!(wb.sheets.len(), 3);

        // 7. Workbook lock_structure blocks matching
        wb.protection = Some(crate::protection::WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        assert!(!ren_patch.matches(&wb, true));
    }

    #[test]
    fn sync_sheet_tab_mirrors_reorder_rename_delete_duplicate_and_sheet_locks() {
        assert_eq!(remap_sheet_index_reorder(0, 0, 2), 2);
        assert_eq!(remap_sheet_index_reorder(1, 0, 2), 0);
        assert_eq!(remap_sheet_index_reorder(2, 0, 2), 1);
        assert_eq!(remap_sheet_index_reorder(2, 2, 0), 0);
        assert_eq!(remap_sheet_index_reorder(0, 2, 0), 1);
        assert_eq!(remap_sheet_index_reorder(1, 2, 0), 2);

        let mut locks = LockTable::default();
        assert!(matches!(
            locks.request(1, 3, 4, 2, "Guest", 100),
            crate::sync::LockOutcome::Granted { .. }
        ));
        assert!(locks.conflicts_sheet(1, 1, 150).is_some());
        assert!(locks.conflicts_sheet(1, 2, 150).is_none());
        locks.reorder_sheet(1, 0);
        assert!(locks.conflicts_sheet(0, 1, 150).is_some());
        assert!(locks.conflicts_sheet(1, 1, 150).is_none());

        let wb = make_wb();
        let mut peer = Peer::new(1);
        peer.cells.set_baseline(BaselineBook::from_workbook(1, &wb));
        peer.local_set(
            1,
            0,
            0,
            &Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=Alpha!A1*2")),
            },
        );
        peer.rename_sheet_formulas(0, "Alpha", "One");
        assert_eq!(
            peer.cells.get(&(1, 0, 0)).and_then(|o| o.formula.as_deref().map(str::to_string)).as_deref(),
            Some("='One'!A1*2")
        );
        peer.reorder_sheet(1, 0);
        assert!(peer.cells.get(&(0, 0, 0)).is_some());
        peer.duplicate_sheet(0, 2, "Beta (2)");
        assert!(peer.cells.get(&(2, 0, 0)).is_some());

        let mut base = BaselineBook::from_workbook(1, &wb);
        base.rename_sheet(0, "Alpha", "One");
        assert_eq!(
            base.sheets[1].get(0, 0).and_then(|c| c.formula.as_deref().map(str::to_string)).as_deref(),
            Some("='One'!A1*2")
        );
        base.delete_sheet_with_formulas(0, "One", &["One".into(), "Beta".into(), "Gamma".into()]);
        assert_eq!(base.sheets.len(), 2);
        assert_eq!(
            base.sheets[0].get(0, 0).and_then(|c| c.formula.as_deref().map(str::to_string)).as_deref(),
            Some("=#REF!*2")
        );
    }

    #[test]
    fn delete_row_intervals_patch_validation_wire_roundtrip_and_offline_undo_redo() {
        use crate::model::CellRef;
        use crate::protection::SheetProtection;
        use crate::table::Table;
        use crate::tx::{TxIntent, TxPatch, WorkbookTx};
        use crate::undo::UndoStack;

        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        for r in 0..8u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number((r + 1) as f64 * 10.0),
                    formula: None,
                },
            );
        }
        // Formula on row 7 referencing rows 1..=7, plus cross-sheet formula on Sheet2.
        wb.sheets[0].set(
            7,
            1,
            Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=SUM(A2:A7)+A5")),
            },
        );
        // Table with calculated_column referencing a shifted row.
        wb.sheets[0].tables.push(Table {
            name: "Table1".into(),
            display: "Table1".into(),
            range: (0, 0, 6, 1),
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            columns: vec!["Val".into(), "Calc".into()],
            column_ids: vec![1, 2],
            totals_fns: vec!["none".into(), "none".into()],
            calculated_columns: std::collections::BTreeMap::from([("Calc".into(), "=A8*2".into())]),
            filter: None,
        });
        let mut s2 = Sheet::new("Report");
        s2.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=Data!A5+Data!A8")),
            },
        );
        wb.sheets.push(s2);

        // 1. Reject invalid / unsorted / overlapping / empty / out-of-bounds intervals.
        assert!(DeleteRowIntervalsPatch::prepare(&wb, 0, vec![], None).is_err());
        assert!(DeleteRowIntervalsPatch::prepare(&wb, 0, vec![(4, 2)], None).is_err());
        assert!(DeleteRowIntervalsPatch::prepare(&wb, 0, vec![(4, 4), (2, 2)], None).is_err());
        assert!(DeleteRowIntervalsPatch::prepare(&wb, 0, vec![(2, 4), (4, 5)], None).is_err());
        assert!(
            DeleteRowIntervalsPatch::prepare(&wb, 0, vec![(crate::sync::MAX_ROWS, crate::sync::MAX_ROWS)], None)
                .is_err()
        );

        // 2. Reject protected sheet without DeleteRows.
        wb.sheets[0].protection = Some(SheetProtection {
            sheet: true,
            ..Default::default()
        });
        assert!(DeleteRowIntervalsPatch::prepare(&wb, 0, vec![(1, 1), (3, 3)], None).is_err());
        wb.sheets[0].protection = None;

        // 3. Reject partial slice of CSE array, allow full deletion or untouched array.
        wb.sheets[0].arrays.push((CellRef::new(2, 3), (2, 3, 4, 3)));
        assert!(DeleteRowIntervalsPatch::prepare(&wb, 0, vec![(1, 2), (5, 5)], None).is_err());
        assert!(DeleteRowIntervalsPatch::prepare(&wb, 0, vec![(2, 4)], None).is_ok());
        wb.sheets[0].arrays.clear();

        // 4. Reject partial slice of pivot table across union of intervals; allow full delete.
        wb.pivots.push(crate::pivot_engine::PivotTableModel {
            id: 1,
            name: "Pivot1".into(),
            source_sheet: "Data".into(),
            source_sheet_id: Some(wb.sheets[0].identity),
            target_sheet: 0,
            anchor: (2, 5),
            rect: (2, 5, 5, 6),
            spec: crate::pivot_multi::PivotSpec2 {
                source: (0, 0, 1, 1),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: crate::pivot_multi::PivotLayout::default(),
            },
            options: crate::pivot_engine::PivotTableOptions::default(),
            last_source_rev: 0,
            imported_part: None,
            imported_cache: None,
            source_name: None,
            modified: false,
            preserved_formats_xml: None,
            preserved_cf_xml: None,
            preserved_chart_formats_xml: None,
            last_meta: crate::pivot_engine::PivotGridMeta::default(),
        });
        assert!(DeleteRowIntervalsPatch::prepare(&wb, 0, vec![(1, 2), (4, 4)], None).is_err());
        assert!(DeleteRowIntervalsPatch::prepare(&wb, 0, vec![(2, 3), (4, 5)], None).is_ok());
        wb.pivots.clear();

        // 5. Adjacent intervals coalesce; untagged TxPatch & tagged RoomTxPatch roundtrip cleanly.
        let patch = DeleteRowIntervalsPatch::prepare(
            &wb,
            0,
            vec![(1, 1), (2, 2), (5, 5)],
            Some("删除筛选行".into()),
        )
        .unwrap();
        assert_eq!(patch.intervals(), &[(1, 2), (5, 5)]);
        assert_eq!(patch.min_start_row(), 1);
        assert_eq!(patch.total_rows(), 3);
        assert!(!patch.is_reversible());
        assert!(!patch.matches(&wb, false));

        let tx_patch = TxPatch::DeleteRowIntervals(patch.clone());
        let tx_back: TxPatch =
            serde_json::from_str(&serde_json::to_string(&tx_patch).unwrap()).unwrap();
        assert_eq!(tx_back, tx_patch);

        let room_patch = RoomTxPatch::DeleteRowIntervals(patch.clone());
        assert!(room_patch.needs_peer_eq_gen6());
        assert_eq!(room_patch.cell_op_count_for_phase(true), 0);
        let room_back: RoomTxPatch =
            serde_json::from_str(&serde_json::to_string(&room_patch).unwrap()).unwrap();
        assert_eq!(room_back, room_patch);

        // 6. Verify single-pass delete_row_intervals_wb matches bottom-to-top apply_structural_wb,
        //    including table `calculated_columns` rewrite!
        let mut seq_wb = wb.clone();
        for step in patch.structural_steps_rev() {
            crate::structural::apply_structural_wb(&mut seq_wb, 0, &step);
        }
        let mut batch_wb = wb.clone();
        assert!(patch.apply(&mut batch_wb, true));
        for r in 0..8 {
            assert_eq!(batch_wb.sheets[0].value(r, 0), seq_wb.sheets[0].value(r, 0));
            assert_eq!(
                batch_wb.sheets[0].formula_of(r, 1),
                seq_wb.sheets[0].formula_of(r, 1)
            );
        }
        assert_eq!(
            batch_wb.sheets[1].formula_of(0, 0),
            seq_wb.sheets[1].formula_of(0, 0)
        );
        assert_eq!(
            batch_wb.sheets[0].tables[0].calculated_columns,
            seq_wb.sheets[0].tables[0].calculated_columns
        );
        // Calculated-column formula is stored relative to the first data row (old row 1 -> old row 3,
        // pre_delta = +2: A8 -> A10, then 3 deleted rows above -> A7).
        assert_eq!(
            batch_wb.sheets[0].tables[0].calculated_columns.get("Calc").map(String::as_str),
            Some("=A7*2")
        );

        // 7. Verify offline WorkbookTx::execute(TxIntent::DeleteRowIntervals) + 1-step Undo/Redo!
        let mut off_wb = wb.clone();
        let mut undo = UndoStack::new();
        let commit = WorkbookTx::execute(
            &mut off_wb,
            TxIntent::from_delete_row_intervals(0, vec![(1, 2), (5, 5)]),
            (0, 1, 0),
        )
        .unwrap();
        undo.push_tx(commit);
        assert_eq!(off_wb.sheets[0].value(1, 0), Value::Number(40.0)); // old row 3
        assert_eq!(off_wb.sheets[0].value(2, 0), Value::Number(50.0)); // old row 4
        assert_eq!(off_wb.sheets[0].value(3, 0), Value::Number(70.0)); // old row 6
        assert_eq!(off_wb.sheets[0].value(4, 0), Value::Number(80.0)); // old row 7
        assert_eq!(off_wb.sheets[1].formula_of(0, 0), Some("=Data!A3+Data!A5"));

        // Undo restores ALL surviving & deleted rows, table, and cross-sheet formulas losslessly!
        assert!(undo.undo_workbook(&mut off_wb, |_, _, _, _| true).is_some());
        for r in 0..8 {
            assert_eq!(off_wb.sheets[0].value(r, 0), wb.sheets[0].value(r, 0));
        }
        assert_eq!(off_wb.sheets[0].formula_of(7, 1), Some("=SUM(A2:A7)+A5"));
        assert_eq!(off_wb.sheets[1].formula_of(0, 0), Some("=Data!A5+Data!A8"));
        assert_eq!(
            off_wb.sheets[0].tables[0].calculated_columns.get("Calc").map(String::as_str),
            Some("=A8*2")
        );

        // Redo re-applies cleanly!
        assert!(undo.redo_workbook(&mut off_wb, |_, _, _, _| true).is_some());
        assert_eq!(off_wb.sheets[0].value(1, 0), Value::Number(40.0));
        assert_eq!(off_wb.sheets[0].value(4, 0), Value::Number(80.0));
        assert_eq!(off_wb.sheets[1].formula_of(0, 0), Some("=Data!A3+Data!A5"));
    }

    #[test]
    fn sync_delete_row_intervals_matches_reverse_structural_across_peer_baseline_and_locks() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "S1".into();
        for r in 0..10u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
        }
        wb.sheets[0].set(
            9,
            1,
            Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=A4+A8+SUM(A2:A9)")),
            },
        );
        let mut s2 = Sheet::new("S2");
        s2.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=S1!A4+S1!A10")),
            },
        );
        wb.sheets.push(s2);
        let names = vec!["S1".to_string(), "S2".to_string()];
        let intervals = vec![(1, 2), (5, 6)];

        let mut peer_batch = Peer::new(1);
        peer_batch.seed_workbook(&wb);
        // Add an overlay edit on a surviving row (row 8) and a cross-sheet formula edit.
        peer_batch.local_set(
            0,
            8,
            2,
            &Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=A4+A10")),
            },
        );
        let mut peer_seq = Peer::new(1);
        peer_seq.seed_workbook(&wb);
        peer_seq.local_set(
            0,
            8,
            2,
            &Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=A4+A10")),
            },
        );

        peer_batch.delete_row_intervals_with_formulas(&names, 0, &intervals);
        for &(lo, hi) in intervals.iter().rev() {
            peer_seq.shift_structural_with_formulas(
                &names,
                0,
                &crate::structural::Structural::DeleteRows {
                    at: lo,
                    n: hi - lo + 1,
                },
            );
        }

        let snap_batch = peer_batch.snapshot();
        let snap_seq = peer_seq.snapshot();
        assert_eq!(snap_batch.len(), snap_seq.len());
        for (a, b) in snap_batch.iter().zip(&snap_seq) {
            assert_eq!((a.sheet, a.row, a.col, &a.value, &a.formula), (b.sheet, b.row, b.col, &b.value, &b.formula));
        }

        // LockTable conflict & shift checks.
        let mut locks = LockTable::default();
        locks.request(0, 0, 0, 2, "Guest", 100); // row 0 < min_start_row (1): safe!
        assert!(locks.conflicts_delete_row_intervals(0, &intervals, 1, 150).is_none());
        locks.request(0, 7, 1, 2, "Guest", 100); // row 7 >= min_start_row (1): conflicts!
        assert!(locks.conflicts_delete_row_intervals(0, &intervals, 1, 150).is_some());
        assert!(locks.conflicts_delete_row_intervals(0, &intervals, 2, 150).is_none());
        locks.request(0, 2, 0, 3, "Other", 100); // inside deleted interval (1..=2)
        locks.shift_delete_row_intervals(0, &intervals);
        assert!(locks.holder(0, 0, 0).is_some()); // untouched
        assert!(locks.holder(0, 2, 0).is_none()); // deleted
        assert!(locks.holder(0, 3, 1).is_some()); // old row 7 -> 7 - 4 = 3!
    }

    #[test]
    fn b3_sheet_tab_prepare_insert_sheet_cross_workbook_styles_and_images() {
        let mut src_wb = Workbook::new_blank();
        src_wb.sheets[0].name = "Transferred".into();
        let mut st = CellStyle::default();
        st.bold = true;
        st.fill = Some([220, 235, 255]);
        let sid = src_wb.styles.intern(st.clone());
        src_wb.sheets[0].set(0, 0, Cell { value: Value::Text("Hello".into()), formula: None });
        src_wb.sheets[0].set_style(0, 0, sid);
        src_wb.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(Arc::from("=DISPIMG(\"ID_B3_IMG\",1)")),
            },
        );
        src_wb.sheets[0].merges.push((0, 0, 0, 1));
        src_wb.sheets[0].tab_color = Some([40, 120, 200]);
        src_wb.sheets[0].freeze = Some((1, 0));
        let asset = crate::cell_images::CellImage {
            ext: "png".into(),
            data: Arc::new(vec![1, 2, 3, 4]),
            alt: "Logo".into(),
            width: 16,
            height: 16,
        };
        src_wb.cell_images.insert("ID_B3_IMG".into(), asset.clone());
        src_wb.cell_image_catalog.insert("ID_B3_IMG".into());

        let mut dst_wb = make_wb(); // Alpha, Beta, Gamma
        let portable = PortableNewSheet::from_sheet(&src_wb, &src_wb.sheets[0]);
        assert!(portable.wire_valid());
        assert_eq!(portable.cell_images.len(), 1);

        let patch = SheetTabPatch::prepare_insert_sheet(&dst_wb, &src_wb, &src_wb.sheets[0], 1)
            .expect("prepare_insert_sheet must succeed");
        assert!(patch.wire_valid());
        assert_eq!(dst_wb.sheets.len(), 3); // dst_wb untouched before commit!
        assert_eq!(patch.after_sheets, vec!["Alpha", "Transferred", "Beta", "Gamma"]);

        // Forward apply installs transferred sheet, styles, merges, and cell image asset!
        assert!(patch.apply(&mut dst_wb, true));
        assert_eq!(dst_wb.sheets.len(), 4);
        assert_eq!(dst_wb.sheets[1].name, "Transferred");
        assert_eq!(dst_wb.styles.get(dst_wb.sheets[1].style_of(0, 0)), &st);
        assert_eq!(dst_wb.sheets[1].merges, vec![(0, 0, 0, 1)]);
        assert_eq!(dst_wb.sheets[1].tab_color, Some([40, 120, 200]));
        assert_eq!(dst_wb.sheets[1].freeze, Some((1, 0)));
        assert_eq!(dst_wb.cell_images.get("ID_B3_IMG"), Some(&asset));

        // Undo & Redo work cleanly!
        assert!(patch.matches(&dst_wb, false));
        assert!(patch.apply(&mut dst_wb, false));
        assert_eq!(dst_wb.sheets.len(), 3);
        assert!(patch.apply(&mut dst_wb, true));
        assert_eq!(dst_wb.sheets[1].name, "Transferred");
    }

    #[test]
    fn h8_sheet_tab_patch_refuses_destructive_replace_lowering() {
        let wb = make_wb();
        let repl = Sheet::new("Alpha");
        assert!(
            SheetTabPatch::prepare_intent(
                &wb,
                &SheetTabIntent::Replace {
                    index: 0,
                    sheet: Box::new(repl),
                },
            )
            .is_none(),
            "Replace must never be lowered to destructive [Delete, Insert]"
        );
    }

    #[test]
    fn h12_portable_new_sheet_preserves_page_setup_wire_compat_and_room_caps() {
        let mut src_wb = Workbook::new_blank();
        {
            let sh = &mut src_wb.sheets[0];
            sh.name = "工资条".into();
            sh.set(0, 0, Cell { value: Value::text("张三"), formula: None });
            sh.page.landscape = true;
            sh.page.fit_to_page = true;
            sh.page.fit_width = 1;
            sh.page.fit_height = 0;
            sh.page.row_breaks = vec![6, 12];
            sh.page_dirty = true;
        }
        let portable = PortableNewSheet::capture(&src_wb, &src_wb.sheets[0]);
        assert!(portable.wire_valid());
        assert_eq!(portable.page.as_ref().map(|p| &p.row_breaks), Some(&vec![6, 12]));

        // Clients before Gen 13 drop `page`, so such an insert needs every member upgraded.
        let insert = |sheet: PortableNewSheet| {
            RoomTxPatch::SheetTab(
                SheetTabPatch::prepare_ops(
                    &Workbook::new_blank(),
                    vec![SheetTabOp::Insert { index: 1, sheet: Box::new(sheet) }],
                )
                .unwrap(),
            )
        };
        assert!(insert(portable.clone()).needs_arrays_links_gen13());
        assert!(!insert(PortableNewSheet::blank("空表")).needs_arrays_links_gen13());

        // JSON wire roundtrip preserves PageSetup, and legacy JSON without `page` deserializes cleanly.
        let json = serde_json::to_string(&portable).unwrap();
        let decoded: PortableNewSheet = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, portable);
        let mut val: serde_json::Value = serde_json::from_str(&json).unwrap();
        val.as_object_mut().unwrap().remove("page");
        let legacy: PortableNewSheet = serde_json::from_value(val).unwrap();
        assert!(legacy.page.is_none());

        // `to_sheet` restores PageSetup + `matches_sheet_contents` detects post-insert page edits.
        let mut dst_wb = Workbook::new_blank();
        let restored = decoded.to_sheet(&mut dst_wb);
        assert!(restored.page.landscape);
        assert_eq!(restored.page.row_breaks, vec![6, 12]);
        assert!(restored.page_dirty);
        assert!(decoded.matches_sheet(&dst_wb, &restored));
        let mut modified = restored.clone();
        modified.page.row_breaks.push(18);
        assert!(!decoded.matches_sheet(&dst_wb, &modified));

        // `prepare_sheets_for_room` enforces MAX_SHEET_TAB_MERGES and MAX_SHEET_TAB_IMAGES with clear errors.
        let mut merge_sheet = Sheet::new("TooManyMerges");
        for r in 0..=(MAX_SHEET_TAB_MERGES as u32) {
            merge_sheet.merges.push((r, 0, r, 1));
        }
        let err_m = prepare_sheets_for_room(vec![merge_sheet]).unwrap_err().to_string();
        assert!(err_m.contains("合并单元格"), "{err_m}");

        let mut img_sheet = Sheet::new("TooManyImages");
        for r in 0..=(MAX_SHEET_TAB_IMAGES as u32) {
            img_sheet.set(
                r,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=_xlfn.DISPIMG(\"IMG_{r}\",1)").into()),
                },
            );
        }
        let err_i = prepare_sheets_for_room(vec![img_sheet]).unwrap_err().to_string();
        assert!(err_i.contains("单元格图片"), "{err_i}");
    }
}

// It exercises the current public patch contract, not the app's Ctrl+Z or an actual socket.
#[cfg(test)]
#[test]
fn m308_axis_patch_undo_cannot_infer_the_original_formula_range_from_new_endpoints() {
    use crate::{Cell, Value, Workbook, formula::recalc_all_force, refs::Axis};
    for (from, n, drop) in [(1, 2, 12), (2, 1, 11)] {
        let mut w = Workbook::new_blank();
        for (r, v) in [(1, 10.), (2, 20.), (3, 100.)] {
            w.sheets[0].set(r, 0, Cell { value: Value::Number(v), formula: None });
        }
        w.sheets[0].set(0, 3, Cell { value: Value::Empty, formula: Some("=SUM(A2:A3)".into()) });
        recalc_all_force(&mut w);
        assert_eq!(w.sheet(0).value(0, 3), Value::Number(30.));
        let p = AxisPermutePatch::from_drop(&w, 0, Axis::Row, from, n, drop).unwrap();
        let wire = serde_json::to_vec(&p).unwrap();
        let patch: AxisPermutePatch = serde_json::from_slice(&wire).unwrap();
        assert!(patch.wire_valid());
        for _ in 0..2 {
            assert!(patch.apply(&mut w, true));
            assert_eq!(w.sheet(0).value(drop - 1, 0), Value::Number(20.));
            assert!(patch.apply(&mut w, false));
            recalc_all_force(&mut w);
            assert_eq!([1, 2, 3].map(|r| w.sheet(0).value(r, 0)), [10., 20., 100.].map(Value::Number));
            assert_eq!(w.sheet(0).formula_of(0, 3), Some("=SUM(A2:A3)"));
            assert_eq!(w.sheet(0).value(0, 3), Value::Number(30.));
        }
    }
}

// A changed observing formula is a real replay conflict.
// Replacing an unrelated cell must leave a lossless undo available.
#[cfg(test)]
#[test]
fn m308_axis_undo_checks_lossy_observers_before_moving_rows_or_columns() {
    use crate::{Cell, Sheet, Value, Workbook, formula::recalc_all_force, refs::Axis};
    for horizontal in [false, true] {
        let mut w = Workbook::new_blank();
        w.sheets[0].name = "Data".into();
        w.sheets.push(Sheet::new("Summary"));
        let point = |n| if horizontal { (0, n) } else { (n, 0) };
        for (n, value) in [(1, 10.), (2, 20.), (3, 100.)] {
            let (r, c) = point(n);
            w.sheets[0].set(r, c, Cell { value: Value::Number(value), formula: None });
        }
        let original = if horizontal { "=SUM(Data!B1:C1)" } else { "=SUM(Data!A2:A3)" };
        w.sheets[1].set(0, 0, Cell { value: Value::Empty, formula: Some(original.into()) });
        recalc_all_force(&mut w);
        assert_eq!(w.sheet(1).value(0, 0), Value::Number(30.));
        let axis = if horizontal { Axis::Col } else { Axis::Row };
        let patch = AxisPermutePatch::from_drop(&w, 0, axis, 2, 1, 11).unwrap();
        let patch: AxisPermutePatch = serde_json::from_slice(&serde_json::to_vec(&patch).unwrap()).unwrap();
        assert!(patch.wire_valid());
        assert!(patch.apply(&mut w, true));
        let after = w.sheet(1).formula_of(0, 0).unwrap().to_owned();
        assert_ne!(after, original);
        let ordered = |b: &Workbook| {
            [1, 2, 10].map(|n| {
                let (r, c) = point(n);
                b.sheet(0).value(r, c)
            })
        };
        assert_eq!(ordered(&w), [10., 100., 20.].map(Value::Number));
        w.sheets[1].set(0, 0, Cell { value: Value::Number(15.), formula: Some("=7+8".into()) });
        assert!(!patch.matches(&w, false));
        assert!(!patch.apply(&mut w, false));
        assert_eq!(ordered(&w), [10., 100., 20.].map(Value::Number));
        assert_eq!(w.sheet(1).formula_of(0, 0), Some("=7+8"));
        w.sheets[1].set(0, 0, Cell { value: Value::Empty, formula: Some(after.into()) });
        w.sheets[1].set(4, 4, Cell { value: Value::Number(77.), formula: None });
        assert!(patch.apply(&mut w, false));
        recalc_all_force(&mut w);
        assert_eq!(ordered(&w), [Value::Number(10.), Value::Number(20.), Value::Empty]);
        assert_eq!(w.sheet(1).formula_of(0, 0), Some(original));
        assert_eq!(w.sheet(1).value(0, 0), Value::Number(30.));
        assert_eq!(w.sheet(1).value(4, 4), Value::Number(77.));
    }
}

#[cfg(test)]
#[test]
fn m308_objects_beside_the_data_do_not_refuse_or_upgrade_an_ordinary_move() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    for r in 0..6 {
        sh.set(r, 0, Cell { value: Value::Number(f64::from(r)), formula: None });
    }
    sh.set(6, 1, Cell { value: Value::Number(0.), formula: Some("=A2*2".into()) });
    sh.charts.push(crate::charts::Chart {
        anchor: (0, 5, 8, 10),
        source_range: "Sheet1!$A$1:$A$2".into(),
        ..Default::default()
    });
    sh.pictures.push(crate::pic::Picture { rect: (0, 12, 8, 14), ..Default::default() });
    sh.sparklines.push(crate::sparkline::Sparkline { r: 0, c: 4, rect: (0, 0, 1, 0), ..Default::default() });
    let patch = AxisPermutePatch::from_drop(&wb, 0, Axis::Row, 1, 1, 4).expect("ordinary move");
    assert!(patch.inverse_loss.is_none());
    assert_eq!(RoomTxPatch::AxisPermute(patch.clone()).required_axis_version(), 0);
    assert!(patch.apply(&mut wb, true));
    assert_eq!(wb.sheets[0].value(3, 0), Value::Number(1.));
    assert!(patch.apply(&mut wb, false));
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(1.));
    assert_eq!(wb.sheets[0].formula_of(6, 1).as_deref(), Some("=A2*2"));
    assert_eq!((wb.sheets[0].charts.len(), wb.sheets[0].pictures.len()), (1, 1));
}

#[test]
fn m308_legacy_axis_geometry_is_accepted_only_without_an_inverse_loss() {
    use crate::{Cell, Value, Workbook, refs::Axis};
    let mut wb = Workbook::new_blank();
    for (row, n) in [(1, 10.), (2, 20.), (3, 100.)] {
        wb.sheets[0].set(row, 0, Cell { value: Value::Number(n), formula: None });
    }
    let old = AxisPermutePatch::from_drop(&wb, 0, Axis::Row, 2, 1, 11).unwrap();
    let legacy = serde_json::to_value(&old).unwrap();
    assert!(legacy.get("inverse_loss").is_none());
    assert!(old.canonical_forward(&wb).is_some());
    wb.sheets[0].set(0, 3, Cell { value: Value::Number(30.), formula: Some("=SUM(A2:A3)".into()) });
    let mut full =
        serde_json::to_value(AxisPermutePatch::from_drop(&wb, 0, Axis::Row, 2, 1, 11).unwrap()).unwrap();
    assert!(full.as_object_mut().unwrap().remove("inverse_loss").is_some());
    assert_eq!(full, legacy);
    assert!(old.canonical_forward(&wb).is_none());
    assert!(!old.apply(&mut wb, true));
    assert_eq!(wb.sheet(0).value(2, 0), Value::Number(20.));
    assert_eq!(wb.sheet(0).formula_of(0, 3), Some("=SUM(A2:A3)"));
}
