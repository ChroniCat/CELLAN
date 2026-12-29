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
    /// Only deleted positions. Surviving bindings move by StructuralBatch in both directions.
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub removed_vm: Box<[(u32, u32, u32)]>,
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
        let removed_vm = removed_bindings(&wb.sheets[sheet], &bands)?;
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
            removed_vm: removed_vm.into_boxed_slice(),
        };
        if patch.undo.is_some() && !patch.fits_wire_limit() {
            patch.undo = None;
            patch.style_palette.clear();
        }
        if patch.undo.is_none() && !patch.removed_vm.is_empty() {
            return Err("无法完整保留单元格图片的撤销记录，请缩小删除选区".into());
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

    pub fn needs_native_shift(&self) -> bool {
        !self.removed_vm.is_empty()
    }

    fn bindings_valid(&self) -> bool {
        if self.removed_vm.is_empty() { return true; }
        let Some(undo) = self.undo.as_deref() else { return false };
        if self.removed_vm.len() > MAX_STRUCTURAL_UNDO_CELLS
            || !self
                .removed_vm
                .windows(2)
                .all(|w| (w[0].0, w[0].1) < (w[1].0, w[1].1))
        {
            return false;
        }
        // restored_cells are generated in sheet/row/column order. Check the
        // same carrier input before allowing the inverse to move any cells.
        let mut cursor = undo.restored_cells.iter().peekable();
        self.removed_vm.iter().all(|&(r, c, vm)| {
            let dest = (self.sheet, r, c);
            while cursor
                .peek()
                .is_some_and(|x| (x.sheet, x.row, x.col) < dest)
            {
                cursor.next();
            }
            crate::cell_shift_patch::portable_native_slot(vm) && deleted_at(&self.bands, r, c)
                && cursor.next().is_some_and(|x| (x.sheet, x.row, x.col) == dest
                    && x.changes_input && x.value.formula.is_none()
                    && matches!(x.value.value, ValueWire::Error(_)))
        })
    }

    pub fn wire_valid(&self) -> bool {
        valid_sheet_name_table(&self.sheet_names)
            && self.sheet_names.iter().any(|(i, _)| *i == self.sheet)
            && self.label.len() <= MAX_SHORT_TEXT
            && valid_bands(&self.bands)
            && self.bindings_valid()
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
        let undo_matches = |undo: &PortableStructuralUndoDelta| {
            undo.formula_guards.iter().all(|g| g.matches(wb, forward))
                && (forward || undo.post_op_meta_matches(wb, self.sheet))
        };
        self.check_conflicts(wb, forward).is_ok()
            && self.undo.as_deref().is_none_or(undo_matches)
            && (!forward
                || (deleted_digest(&wb.sheets[self.sheet], &self.bands) == self.deleted_digest
                    && removed_bindings(&wb.sheets[self.sheet], &self.bands)
                        .is_ok_and(|bindings| bindings.as_slice() == self.removed_vm.as_ref())))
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
            let sh = wb.sheet_mut(self.sheet);
            for &(r, c, vm) in &self.removed_vm {
                crate::undo::NoteUndoEdit::apply_vm(sh, (r, c), Some(vm));
            }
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
    let mut delta = PortableStructuralUndoDelta::capture(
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
    delta.capture_post_op_meta_digests(sheet, &after);
    Some((delta, palette.finish()))
}

fn deleted_at(bands: &[BandRowIntervals], row: u32, col: u32) -> bool {
    bands
        .get(bands.partition_point(|b| b.cols.1 < col))
        .is_some_and(|b| {
            b.cols.0 <= col
                && b.rows
                    .get(b.rows.partition_point(|&(_, end)| end < row))
                    .is_some_and(|&(start, _)| start <= row)
        })
}

fn removed_bindings(
    sheet: &Sheet,
    bands: &[BandRowIntervals],
) -> Result<Vec<(u32, u32, u32)>, String> {
    let mut removed = Vec::new();
    for (&k, &vm) in sheet.rich_vm.iter() {
        if !deleted_at(bands, k.row, k.col) {
            continue;
        }
        if !crate::cell_shift_patch::portable_native_slot(vm)
            || sheet.formula_of(k.row, k.col).is_some()
            || sheet.spilled.contains(&k)
            || !matches!(
                sheet.value_ref(k.row, k.col).as_ref(),
                crate::Value::Error(_)
            )
        {
            return Err("删除区含暂不支持恢复的单元格富值，请先保留原件".into());
        }
        if removed.len() == MAX_STRUCTURAL_UNDO_CELLS {
            return Err("单元格图片过多，请缩小删除选区".into());
        }
        removed.push((k.row, k.col, vm));
    }
    removed.sort_unstable();
    Ok(removed)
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

#[cfg(test)]
mod metadata_cas_tests {
    use super::*;
    use crate::cf::{CfBlock, CfKind, CfRule};
    use crate::dv::DataValidation;
    use crate::hyperlinks::Hyperlink;
    use crate::model::{Cell, CellRef, Value};
    use crate::pivot::Agg;
    use crate::pivot_engine::PivotTableModel;
    use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
    use crate::sort_filter::Filter;
    use crate::sparkline::Sparkline;

    fn note(r: u32, c: u32) -> Note {
        Note { r, c, author: "a".into(), text: "n".into() }
    }

    fn thread(r: u32, c: u32) -> ThreadedComment {
        ThreadedComment { r, c, resolved: false, entries: Vec::new() }
    }

    fn rule(rect: (u32, u32, u32, u32)) -> CfBlock {
        CfBlock {
            ranges: vec![rect],
            rules: vec![CfRule {
                kind: CfKind::Expr { formula: "=TRUE".into(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        }
    }

    fn validation(rect: (u32, u32, u32, u32)) -> DataValidation {
        DataValidation { ranges: vec![rect], ..Default::default() }
    }

    fn link() -> Hyperlink {
        Hyperlink { target: "https://example.com".into(), external: true, ..Default::default() }
    }

    fn pivot(wb: &Workbook, name: &str, source: (u32, u32, u32, u32)) -> PivotTableModel {
        PivotTableModel::new(
            name.into(),
            wb.sheets[0].name.clone(),
            Some(wb.sheets[0].identity),
            0,
            (10, 5),
            PivotSpec2 {
                source,
                rows: vec![AxisField::plain(0)],
                cols: Vec::new(),
                values: vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                filters: Vec::new(),
                layout: PivotLayout::default(),
            },
        )
    }

    fn cells_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        for r in 0..8u32 {
            sh.set(r, 0, Cell { value: Value::Number(f64::from(r + 1)), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(f64::from(r * 10)), formula: None });
        }
        wb
    }

    /// Row 3 and the header carry one item of every kind, so undo has to write each of them back.
    fn base_wb() -> Workbook {
        let mut wb = cells_wb();
        let sh = &mut wb.sheets[0];
        sh.merges.push((2, 0, 2, 1));
        sh.filter = Some(Filter::new(0, 0, 7, 1));
        sh.hidden_rows.insert(1);
        sh.notes.insert(CellRef::new(2, 0), note(2, 0));
        sh.threads.insert(CellRef::new(2, 0), thread(2, 0));
        sh.cf.blocks.push(rule((2, 0, 2, 1)));
        sh.dv.push(validation((2, 0, 2, 1)));
        sh.sparklines.push(Sparkline { r: 2, c: 0, rect: (0, 6, 3, 6), ..Default::default() });
        sh.hyperlinks.insert((2, 0), link());
        let p = pivot(&wb, "P0", (0, 0, 7, 1));
        wb.pivots.push(p);
        wb
    }

    type Edit = (&'static str, Box<dyn Fn(&mut Workbook)>);

    /// One edit per subsystem, all outside the deleted cells.
    fn peer_edits() -> Vec<Edit> {
        vec![
            ("merges", Box::new(|wb| wb.sheets[0].merges.push((5, 5, 5, 6)))),
            ("filter", Box::new(|wb| wb.sheets[0].filter = Some(Filter::new(0, 4, 5, 5)))),
            ("hidden rows", Box::new(|wb| {
                wb.sheets[0].hidden_rows.insert(4);
            })),
            ("pivots", Box::new(|wb| {
                let p = pivot(wb, "P1", (0, 5, 5, 6));
                wb.pivots.push(p);
            })),
            ("cf", Box::new(|wb| wb.sheets[0].cf.blocks.push(rule((0, 5, 2, 5))))),
            ("dv", Box::new(|wb| wb.sheets[0].dv.push(validation((0, 5, 2, 5))))),
            ("sparklines", Box::new(|wb| {
                let rect = (0, 6, 3, 6);
                wb.sheets[0].sparklines.push(Sparkline { r: 0, c: 5, rect, ..Default::default() });
            })),
            ("notes", Box::new(|wb| {
                drop(wb.sheets[0].notes.insert(CellRef::new(0, 5), note(0, 5)))
            })),
            ("threads", Box::new(|wb| {
                drop(wb.sheets[0].threads.insert(CellRef::new(0, 5), thread(0, 5)))
            })),
            ("hyperlinks", Box::new(|wb| {
                drop(wb.sheets[0].hyperlinks.insert((0, 5), link()))
            })),
        ]
    }

    #[test]
    fn delete_band_rows_undo_cas_rejects_peer_metadata_changes_across_all_10_subsystems() {
        let wb = base_wb();
        let bands = BandRowIntervals::from_rects(&[(0, 0, 0, 1), (2, 0, 2, 1)]);
        let patch = DeleteBandRowsPatch::prepare(&wb, 0, bands, "删除单元格").unwrap();
        assert!(patch.wire_valid());

        let mut after = wb.clone();
        assert!(patch.apply(&mut after, true));
        assert!(patch.matches(&after, false));
        for (what, edit) in peer_edits() {
            let mut live = after.clone();
            edit(&mut live);
            assert!(!patch.matches(&live, false), "peer change to {what} must block undo");
        }

        // Untouched post-delete workbook still undoes cleanly.
        assert!(patch.apply(&mut after, false));
        assert_eq!(after.sheets[0].merges.len(), 1);
        assert!(after.sheets[0].filter.is_some());
        assert!(after.sheets[0].notes.contains_key(&CellRef::new(2, 0)));
    }

    #[test]
    fn delete_band_rows_undo_ignores_metadata_it_does_not_write() {
        let wb = cells_wb();
        let bands = BandRowIntervals::from_rects(&[(0, 0, 0, 1), (2, 0, 2, 1)]);
        let patch = DeleteBandRowsPatch::prepare(&wb, 0, bands, "删除单元格").unwrap();
        let mut after = wb.clone();
        assert!(patch.apply(&mut after, true));
        for (what, edit) in peer_edits() {
            let mut live = after.clone();
            edit(&mut live);
            let mut expected = live.clone();
            if what == "hidden rows" {
                // Row 5 returns to row 7 together with its cells.
                expected.sheets[0].hidden_rows = [6].into_iter().collect();
            }
            assert!(patch.apply(&mut live, false), "unrelated change to {what} blocked undo");
            let (got, want) = (&live.sheets[0], &expected.sheets[0]);
            assert_eq!(got.merges, want.merges, "{what}");
            assert_eq!(got.filter, want.filter, "{what}");
            assert_eq!(got.hidden_rows, want.hidden_rows, "{what}");
            assert_eq!(got.cf, want.cf, "{what}");
            assert_eq!(got.dv, want.dv, "{what}");
            assert_eq!(got.sparklines, want.sparklines, "{what}");
            assert_eq!(got.notes, want.notes, "{what}");
            assert_eq!(got.threads, want.threads, "{what}");
            assert_eq!(got.hyperlinks, want.hyperlinks, "{what}");
            assert_eq!(live.pivots.len(), expected.pivots.len(), "{what}");
            assert_eq!(got.value(2, 0), wb.sheets[0].value(2, 0), "{what}");
        }
    }

    /// Saving assigns package parts, clears `modified` and drains the removal list.
    #[test]
    fn delete_band_rows_undo_survives_a_save_and_keeps_the_saved_pivot_part() {
        let mut wb = cells_wb();
        let mut resized = pivot(&wb, "P0", (0, 0, 7, 1));
        resized.modified = true;
        let mut removed = pivot(&wb, "P1", (0, 0, 7, 1));
        removed.anchor = (4, 0);
        removed.rect = (4, 0, 5, 1);
        removed.last_meta.anchor = removed.anchor;
        removed.last_meta.rect = removed.rect;
        removed.imported_part = Some("xl/pivotTables/pivotTable1.xml".into());
        wb.pivots = vec![resized, removed];
        let bands = BandRowIntervals::from_rects(&[(0, 0, 0, 1), (4, 0, 5, 1)]);
        let patch = DeleteBandRowsPatch::prepare(&wb, 0, bands, "删除单元格").unwrap();
        let mut live = wb.clone();
        assert!(patch.apply(&mut live, true));
        assert_eq!(live.pivots.len(), 1);
        assert_eq!(live.pivots_removed_parts, ["xl/pivotTables/pivotTable1.xml"]);

        live.pivots[0].imported_part = Some("xl/pivotTables/pivotTable2.xml".into());
        live.pivots[0].imported_cache = Some("xl/pivotCache/pivotCacheDefinition2.xml".into());
        live.pivots[0].modified = false;
        live.pivots_removed_parts.clear();

        assert!(patch.apply(&mut live, false), "a save is not a peer's change");
        assert_eq!(live.pivots.len(), 2);
        assert_eq!(live.pivots[0].spec.source, (0, 0, 7, 1));
        assert_eq!(
            live.pivots[0].imported_part.as_deref(),
            Some("xl/pivotTables/pivotTable2.xml"),
            "a second part would duplicate the report"
        );
        assert!(live.pivots[0].modified, "the saved part holds the shifted source");
        assert!(live.pivots[1].modified, "the save already dropped this report's part");
        assert!(live.pivots_removed_parts.is_empty());
    }
}
