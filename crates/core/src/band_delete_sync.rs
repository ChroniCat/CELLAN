//! 协作房间里的列带批量删除补丁。
//!
//! 大表一次可能搬动上百万格，补丁因此不携带搬动的内容：正向只有列带和行区间，各成员用
//! [`crate::band_delete`] 在自己的工作簿上重放。撤销差量只记录“插回空行”还原不了的部分，
//! 主要是被删单元格。差量超过单条事务上限时仍可删除，但本次操作不能撤销。

use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};

use crate::axis_structural_sync::{
    MAX_STRUCTURAL_UNDO_CELLS, PortableAxisCell, PortableStructuralUndoDelta, StylePaletteBuilder,
    json_fits_limit, valid_sheet_name_table,
};
use crate::band_delete::{self, BandRowIntervals};
use crate::cell_shift_patch::{ShiftValue, StyleExtras};
use crate::model::{Sheet, Workbook};
use crate::notes::{Note, ThreadedComment};
use crate::style::CellStyle;
use crate::sync::{
    AxisStyleSpanPatch, CellShiftPhase, MAX_COLS, MAX_ROOM_TX_WIRE_JSON_BYTES, MAX_ROWS,
    MAX_SHORT_TEXT, Op, StructuralBatch, ValueWire,
};

/// 一次删除最多涉及的列带数，防止零散选区让每个成员反复扫描整本工作簿。
pub const MAX_DELETE_BANDS: usize = 256;
const TOO_LARGE: &str = "撤销内容超过单条协作事务上限";

/// 多段单元格删除、下方单元格上移的协作补丁。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeleteBandRowsPatch {
    pub sheet: usize,
    pub sheet_names: Vec<(usize, String)>,
    /// 列带互不相交且按列升序，各带内的行区间升序且互不相邻。
    pub bands: Vec<BandRowIntervals>,
    /// 被删单元格输入内容的摘要。任何一格被改过，删除和重做都会被拒绝。
    pub deleted_digest: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_palette: Vec<(CellStyle, StyleExtras)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<Box<PortableStructuralUndoDelta>>,
}

impl DeleteBandRowsPatch {
    pub fn prepare(
        wb: &Workbook,
        sheet: usize,
        bands: Vec<BandRowIntervals>,
        label: &str,
    ) -> Result<Self, String> {
        if !valid_bands(&bands) {
            return Err("选区的行列分布过于零散，请缩小选区后再删除单元格".into());
        }
        band_delete::preflight(wb, sheet, &bands).map_err(|err| err.message().to_string())?;
        let (undo, style_palette) = match capture_undo(wb, sheet, &bands) {
            Some((delta, palette)) => (Some(Box::new(delta)), palette),
            None => (None, Vec::new()),
        };
        let mut patch = Self {
            sheet,
            sheet_names: wb.sheets.iter().map(|s| s.name.clone()).enumerate().collect(),
            deleted_digest: deleted_digest(&wb.sheets[sheet], &bands),
            bands,
            label: label.to_string(),
            style_palette,
            undo,
        };
        if patch.undo.is_some() && !patch.fits_wire_limit() {
            patch.undo = None;
            patch.style_palette.clear();
        }
        if !patch.fits_wire_limit() || !patch.can_install(wb) {
            return Err("删除区域过于零散，超过单条协作事务上限，请缩小选区".into());
        }
        Ok(patch)
    }

    pub fn fits_wire_limit(&self) -> bool {
        json_fits_limit(self, MAX_ROOM_TX_WIRE_JSON_BYTES)
    }

    pub fn is_reversible(&self) -> bool {
        self.undo.is_some()
    }

    pub fn target_sheet(&self) -> usize {
        self.sheet
    }

    /// 公式、名称和图表引用可能分布在任何工作表。
    pub fn referenced_sheets(&self) -> Vec<usize> {
        self.sheet_names.iter().map(|(i, _)| *i).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.bands.is_empty()
    }

    pub fn label(&self) -> &str {
        if self.label.is_empty() { "删除单元格" } else { &self.label }
    }

    pub fn first_cell(&self) -> (u32, u32) {
        let row = self.bands.iter().map(BandRowIntervals::first_row).min().unwrap_or(0);
        (row, self.bands.first().map_or(0, |b| b.cols.0))
    }

    /// 选区和光标的新位置。所在单元格被删除时，停在上移后占据原处的单元格。
    pub fn follow_cell(&self, batch: &StructuralBatch, row: u32, col: u32) -> (u32, u32) {
        let deleted = self
            .bands
            .iter()
            .find(|b| (b.cols.0..=b.cols.1).contains(&col))
            .and_then(|b| b.rows.get(b.rows.partition_point(|r| r.1 < row)));
        batch
            .map_coord(row, col)
            .or_else(|| batch.map_coord(deleted?.1 + 1, col))
            .unwrap_or((row.min(MAX_ROWS - 1), col))
    }

    /// 矩形内是否有单元格会被删除。
    pub fn deletes_within(&self, (r1, c1, r2, c2): (u32, u32, u32, u32)) -> bool {
        self.bands.iter().any(|b| {
            b.cols.0 <= c2
                && c1 <= b.cols.1
                && b.rows.get(b.rows.partition_point(|r| r.1 < r1)).is_some_and(|r| r.0 <= r2)
        })
    }

    /// 宿主影子状态、租约、水位等坐标表共用的单遍位移。
    pub fn structural_batch(&self, forward: bool) -> StructuralBatch {
        StructuralBatch::from_band_rows(&self.bands, forward)
    }

    pub fn wire_valid(&self) -> bool {
        valid_sheet_name_table(&self.sheet_names)
            && self.sheet_names.iter().any(|(i, _)| *i == self.sheet)
            && self.label.len() <= MAX_SHORT_TEXT
            && valid_bands(&self.bands)
            && self.style_palette.len() <= u16::MAX as usize + 1
            && self
                .undo
                .as_ref()
                .is_none_or(|u| u.wire_valid(self.sheet_names.len(), self.style_palette.len()))
    }

    pub fn can_install(&self, wb: &Workbook) -> bool {
        self.wire_valid()
            && self.sheet_names.len() == wb.sheets.len()
            && self
                .sheet_names
                .iter()
                .all(|(i, name)| wb.sheets.get(*i).is_some_and(|s| s.name == *name))
    }

    /// 校验表结构和会被切开的对象，失败时返回可直接展示的原因。
    pub fn check_conflicts(&self, wb: &Workbook, forward: bool) -> Result<(), String> {
        if !self.can_install(wb) {
            return Err("目标工作表结构已变更，请重新操作".into());
        }
        if !forward && !self.is_reversible() {
            return Err("删除内容过多，协作期间不支持撤销这次删除".into());
        }
        let checked = if forward {
            band_delete::preflight(wb, self.sheet, &self.bands)
        } else {
            band_delete::preflight_restore(wb, self.sheet, &self.bands)
        };
        checked.map_err(|err| err.message().to_string())
    }

    pub fn matches(&self, wb: &Workbook, forward: bool) -> bool {
        let formulas_unchanged = |undo: &PortableStructuralUndoDelta| {
            undo.formula_guards.iter().all(|g| g.matches(wb, forward))
        };
        self.check_conflicts(wb, forward).is_ok()
            && self.undo.as_deref().is_none_or(formulas_unchanged)
            && (!forward
                || deleted_digest(&wb.sheets[self.sheet], &self.bands) == self.deleted_digest)
    }

    pub fn matches_replica(&self, wb: &Workbook, forward: bool) -> bool {
        self.matches(wb, forward)
    }

    /// 主持人按自己的工作簿重新生成补丁，撤销差量以主持人看到的内容为准。
    pub fn canonical_forward(&self, wb: &Workbook) -> Option<Self> {
        if !self.matches(wb, true) {
            return None;
        }
        Self::prepare(wb, self.sheet, self.bands.clone(), &self.label).ok()
    }

    pub fn apply(&self, wb: &mut Workbook, forward: bool) -> bool {
        self.matches(wb, forward) && self.apply_committed(wb, forward)
    }

    pub fn apply_committed(&self, wb: &mut Workbook, forward: bool) -> bool {
        if !self.can_install(wb) {
            return false;
        }
        if forward {
            band_delete::apply(wb, self.sheet, &self.bands);
        } else {
            let Some(undo) = self.undo.as_deref() else {
                return false;
            };
            band_delete::restore_blank(wb, self.sheet, &self.bands);
            undo.apply(wb, self.sheet, &self.style_palette);
        }
        wb.dirty = true;
        true
    }

    /// 撤销时会写回的单元格。删除只移动和清除，没有新内容。
    pub fn restored_cells(&self, forward: bool) -> &[PortableAxisCell] {
        match &self.undo {
            Some(undo) if !forward => &undo.restored_cells,
            _ => &[],
        }
    }

    pub fn cell_op_count_for_phase(&self, forward: bool) -> usize {
        self.restored_cells(forward).iter().filter(|c| c.changes_input).count()
    }

    pub fn cell_ops(&self, site: u32, first_ts: u64, phase: CellShiftPhase) -> Vec<Op> {
        match &self.undo {
            Some(undo) if phase == CellShiftPhase::Undo => undo.undo_cell_ops(site, first_ts),
            _ => Vec::new(),
        }
    }

    pub fn axis_style_span_changes(&self, forward: bool) -> Option<AxisStyleSpanPatch> {
        let undo = self.undo.as_ref().filter(|_| !forward)?;
        undo.undo_axis_style_span_changes(&self.style_palette)
    }

    pub fn merge_changes(&self, forward: bool) -> Vec<(usize, u32, u32, u32, u32, bool)> {
        let deltas = self.undo.iter().filter(|_| !forward).flat_map(|u| &u.merge_deltas);
        deltas.map(|&((r1, c1, r2, c2), on)| (self.sheet, r1, c1, r2, c2, on)).collect()
    }

    #[allow(clippy::type_complexity)]
    pub fn comment_changes(
        &self,
        forward: bool,
    ) -> (
        Vec<(usize, u32, u32, Option<Note>)>,
        Vec<(usize, u32, u32, Option<ThreadedComment>)>,
    ) {
        let Some(undo) = self.undo.as_ref().filter(|_| !forward) else {
            return Default::default();
        };
        let notes = undo.notes.iter().map(|((r, c), n)| (self.sheet, *r, *c, n.clone())).collect();
        let threads =
            undo.threads.iter().map(|((r, c), t)| (self.sheet, *r, *c, t.clone())).collect();
        (notes, threads)
    }

    /// 删除会让部分公式无法还原（例如引用了被删的格），这些公式被改过就不能撤销或重做。
    pub fn formula_guard_coords(&self, forward: bool) -> Vec<(usize, u32, u32)> {
        let guards = self.undo.iter().flat_map(|u| &u.formula_guards);
        guards
            .map(|g| {
                if forward {
                    (g.sheet, g.before_row, g.before_col)
                } else {
                    (g.sheet, g.after_row, g.after_col)
                }
            })
            .collect()
    }
}

fn valid_bands(bands: &[BandRowIntervals]) -> bool {
    let band_ok = |b: &BandRowIntervals| {
        b.cols.0 <= b.cols.1
            && b.cols.1 < MAX_COLS
            && !b.rows.is_empty()
            && b.rows.iter().all(|&(lo, hi)| lo <= hi && hi < MAX_ROWS)
            && b.rows.windows(2).all(|w| w[1].0 - w[0].1.min(w[1].0) > 1)
            && b.rows != [(0, MAX_ROWS - 1)]
    };
    (1..=MAX_DELETE_BANDS).contains(&bands.len())
        && bands.iter().all(band_ok)
        && bands.windows(2).all(|w| w[0].cols.1 < w[1].cols.0)
}

fn capture_undo(
    wb: &Workbook,
    sheet: usize,
    bands: &[BandRowIntervals],
) -> Option<(PortableStructuralUndoDelta, Vec<(CellStyle, StyleExtras)>)> {
    let target = &wb.sheets[sheet];
    if deleted_cells(target, bands).nth(MAX_STRUCTURAL_UNDO_CELLS).is_some() {
        return None;
    }
    let mut after = wb.clone();
    band_delete::apply(&mut after, sheet, bands);
    let mut reconstructed = after.clone();
    band_delete::restore_blank(&mut reconstructed, sheet, bands);
    let moved = StructuralBatch::from_band_rows(bands, true);
    let mut palette = StylePaletteBuilder::new();
    let delta = PortableStructuralUndoDelta::capture(
        sheet,
        wb,
        &after,
        &reconstructed,
        &mut palette,
        None,
        |si, r, c| if si == sheet { moved.map_coord(r, c) } else { Some((r, c)) },
        TOO_LARGE,
    )
    .ok()?;
    Some((delta, palette.finish()))
}

fn deleted_cells<'a>(
    sheet: &'a Sheet,
    bands: &'a [BandRowIntervals],
) -> impl Iterator<Item = (u32, u32)> + 'a {
    bands.iter().flat_map(move |band| {
        let rects = band.rows.iter().map(|&(lo, hi)| (lo, band.cols.0, hi, band.cols.1));
        rects.flat_map(move |rect| sheet.iter_rect_views(rect).map(|(k, _)| (k.row, k.col)))
    })
}

/// 与遍历顺序无关的内容摘要。公式只比较文本，计算结果在各成员间可能暂时不同。
fn deleted_digest(sheet: &Sheet, bands: &[BandRowIntervals]) -> u64 {
    deleted_cells(sheet, bands)
        .map(|(row, col)| {
            let cell = ShiftValue::read_authored(sheet, row, col);
            let mut h = Fnv(0xcbf2_9ce4_8422_2325);
            (row, col).hash(&mut h);
            match (&cell.formula, &cell.value) {
                (Some(formula), _) => (1u8, formula.as_str()).hash(&mut h),
                (None, ValueWire::Empty) => return 0,
                (None, ValueWire::Number(n)) => (2u8, (n + 0.0).to_bits()).hash(&mut h),
                (None, ValueWire::Text(s)) => (3u8, &**s).hash(&mut h),
                (None, ValueWire::Bool(b)) => (4u8, b).hash(&mut h),
                (None, ValueWire::Error(e)) => (5u8, &**e).hash(&mut h),
            }
            h.finish()
        })
        .fold(0, u64::wrapping_add)
}

/// 各成员必须算出同一个值，因此固定算法，不用标准库随版本变化的默认哈希。
struct Fnv(u64);

impl Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}
