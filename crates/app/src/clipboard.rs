//! Internal clipboard snapshots, ownership and source selection.

mod copy;
pub(crate) mod cross_book;
pub(crate) mod foreign;
mod format_access;
mod landing;
pub(crate) use format_access::projected_style as paste_style;
mod room_paste;
pub(crate) use room_paste::QueuedPaste;
mod rules;
pub(crate) use rules::{CopiedRules, CopiedValidations, LastPasteRules};
mod validation_options;
mod run_history;
pub(crate) use run_history::PasteRunHistory;
pub(crate) mod cut;
mod notes;
pub(crate) mod multi_paste;
mod office;
pub(crate) use office::office_block_shape;
mod paste;
mod sparse;
mod special;
pub(crate) mod text;
#[cfg(test)]
mod m5p1;
#[cfg(test)]
mod m5p2a_k;
#[cfg(test)]
mod regression_tests;
#[cfg(test)]
mod text_tests;

pub(super) use sparse::{BackgroundPaste, PasteRows};

use crate::{SheetApp, office_clipboard};
use sheetcore::{Cell, Sheet, Workbook};
use sheetcore::protection::ProtOp;
use sheetcore::style::StyleTable;
use sheetcore::transfer::{AttributeTransferMode as Mode, CellTransferPlan, MappedRows};

/// 内部剪贴板：整块格子 + 样式号
#[derive(Clone)]
pub(super) struct Clip {
    pub(super) deferred: Option<std::sync::Arc<office_clipboard::delayed::Range>>,
    pub(super) sheet: usize,
    pub(super) rect: (u32, u32, u32, u32),
    pub(super) cells: Vec<Vec<(sheetcore::model::Cell, u16)>>,
    /// Absolute source rows for a filtered or multi-area selection, in compact clipboard order.
    pub(super) source_rows: Option<Vec<u32>>,
    /// Absolute source columns for a non-contiguous multi-area selection, in compact clipboard order.
    pub(super) source_cols: Option<Vec<u32>>,
    /// 选区内的合并区域，已裁到选区范围（0 基绝对坐标）
    pub(super) merges: Vec<(u32, u32, u32, u32)>,
    pub(super) cut: bool,
}

#[derive(Default)]
enum CopyOutlineLayout {
    #[default]
    ByRow,
    ByCol,
    Grid2D(Box<(Vec<(u32, u32)>, Vec<(u32, u32)>)>),
}

/// Source areas of a multi-selection, ordered along its single varying axis or 2D Cartesian bands.
#[derive(Default)]
pub(crate) struct CopyOutline {
    axis: Option<Box<sheetcore::transfer::AxisCopy>>,
    areas: Vec<(u32, u32, u32, u32)>,
    layout: CopyOutlineLayout,
    pub(super) source: Option<(u64, u64)>,
    pub(super) picture: Option<PictureLayout>,
    // Captured literal inputs have neither workbook-local formats nor formulas.
    pub(super) values_only: bool,
    // Pending formulas can travel as inputs inside CELLAN, but this snapshot
    // must never be exported or converted into constants, even after adoption.
    pub(super) inputs_only: bool,
    // Captured alongside notes/runs, reset with the rest of this clipboard.
    pub(super) spills: Option<Box<sheetcore::transfer::CopiedSpills>>,
    pub(super) native: Option<Box<sheetcore::transfer::CopiedNative>>,
}

/// The eager matrix holds cell values and style IDs but no geometry. Store visible
/// matrix indices and sizes plus one extra entry so a too-large picture can be refused.
pub(super) struct PictureLayout {
    pub(super) rows: Vec<(u32, f32)>,
    pub(super) cols: Vec<(u32, f32)>,
    pub(super) styles: sheetcore::style::StyleTable,
    pub(super) dates: sheetcore::model::DateSystem,
}

pub(super) fn picture_lines(
    selected: Option<&[u32]>,
    all: std::ops::RangeInclusive<u32>,
) -> Box<dyn Iterator<Item = u32> + '_> {
    match selected {
        Some(lines) => Box::new(lines.iter().copied()),
        None => Box::new(all),
    }
}

impl PictureLayout {
    fn capture(
        wb: &Workbook,
        si: usize,
        (r1, c1, r2, c2): (u32, u32, u32, u32),
        rows: Option<&[u32]>,
        cols: Option<&[u32]>,
    ) -> Self {
        use crate::wps_menus::{PICTURE_COLS, PICTURE_ROWS};
        let sh = wb.sheet(si);
        Self {
            rows: picture_lines(rows, r1..=r2).enumerate().filter_map(|(i, r)| {
                let height = sh.rows.size(r);
                (height > 0.5 && !sh.hidden_rows.contains(&r) && !sh.hidden_rows_user.contains(&r))
                    .then_some((i as u32, height))
            }).take(PICTURE_ROWS + 1).collect(),
            cols: picture_lines(cols, c1..=c2).enumerate().filter_map(|(i, c)| {
                let width = sh.cols.size(c);
                (width > 0.5 && !sh.hidden_cols.contains(&c)).then_some((i as u32, width))
            }).take(PICTURE_COLS + 1).collect(),
            styles: wb.styles.clone(),
            dates: wb.date_system,
        }
    }
}

fn coalesce_bands(bands: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(bands.len());
    for &(a, b) in bands {
        if let Some(last) = out.last_mut()
            && a <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(b);
            continue;
        }
        out.push((a, b));
    }
    out
}

fn visible_bands(bands: &[(u32, u32)], frozen: &[u32], body: &[u32]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for indices in [frozen, body] {
        let (Some(&lo), Some(&hi)) = (indices.first(), indices.last()) else {
            continue;
        };
        let start = bands.partition_point(|&(_, b)| b < lo);
        let end = bands.partition_point(|&(a, _)| a <= hi);
        out.extend_from_slice(&bands[start..end]);
    }
    out.sort_unstable();
    out.dedup();
    out
}

impl CopyOutline {
    pub(super) fn from_grid_bands(row_bands: &[(u32, u32)], col_bands: &[(u32, u32)]) -> Self {
        let row_bands = coalesce_bands(row_bands);
        let col_bands = coalesce_bands(col_bands);
        let mut areas = Vec::with_capacity(row_bands.len().saturating_mul(col_bands.len()));
        for &(ra, rb) in &row_bands {
            for &(ca, cb) in &col_bands {
                areas.push((ra, ca, rb, cb));
            }
        }
        let layout = if row_bands.len() > 1 && col_bands.len() > 1 {
            CopyOutlineLayout::Grid2D(Box::new((row_bands, col_bands)))
        } else if col_bands.len() == 1 {
            CopyOutlineLayout::ByRow
        } else {
            CopyOutlineLayout::ByCol
        };
        Self {
            axis: None,
            areas,
            layout,
            source: None,
            picture: None,
            values_only: false,
            inputs_only: false,
            spills: None,
            native: None,
        }
    }

    pub(crate) fn set_source(&mut self, doc: u64, sheet: u64) {
        self.source = Some((doc, sheet));
    }

    pub(crate) fn on_sheet(&self, doc: u64, sheet: u64, legacy_index_matches: bool) -> bool {
        self.source
            .map_or(legacy_index_matches, |source| source == (doc, sheet))
    }

    pub(crate) fn visible(
        &self,
        fallback: (u32, u32, u32, u32),
        body_rows: &[u32],
        body_cols: &[u32],
        frozen_rows: &[u32],
        frozen_cols: &[u32],
    ) -> Vec<(u32, u32, u32, u32)> {
        if self.areas.is_empty() {
            return vec![fallback];
        }
        let by_row = match &self.layout {
            CopyOutlineLayout::Grid2D(bands) => {
                let (row_bands, col_bands) = &**bands;
                let vis_rows = visible_bands(row_bands, frozen_rows, body_rows);
                let vis_cols = visible_bands(col_bands, frozen_cols, body_cols);
                let mut visible =
                    Vec::with_capacity(vis_rows.len().saturating_mul(vis_cols.len()));
                for &(ra, rb) in &vis_rows {
                    for &(ca, cb) in &vis_cols {
                        visible.push((ra, ca, rb, cb));
                    }
                }
                return visible;
            }
            CopyOutlineLayout::ByRow => true,
            CopyOutlineLayout::ByCol => false,
        };
        let (body, frozen) = if by_row {
            (body_rows, frozen_rows)
        } else {
            (body_cols, frozen_cols)
        };
        let mut visible = Vec::new();
        for indices in [frozen, body] {
            let (Some(&lo), Some(&hi)) = (indices.first(), indices.last()) else {
                continue;
            };
            let start = self
                .areas
                .partition_point(|r| (if by_row { r.2 } else { r.3 }) < lo);
            let end = self
                .areas
                .partition_point(|r| (if by_row { r.0 } else { r.1 }) <= hi);
            visible.extend_from_slice(&self.areas[start..end]);
        }
        visible.sort_unstable();
        visible.dedup();
        visible
    }
}

impl Clip {
    /// 与 cells() 的来源优先级相同，不触发延迟矩阵或读取旧工作簿。
    /// 多区复制可同时带有紧凑矩阵和较大的图片快照，这时只计算紧凑矩阵。
    pub(super) fn matrix_dimensions(&self) -> (u32, u32) {
        if !self.cells.is_empty() {
            (self.cells.len() as u32, self.cells.iter().map(Vec::len).max().unwrap_or(0) as u32)
        } else {
            self.deferred.as_ref().map_or((0, 0), |range| range.dimensions())
        }
    }

    pub(super) fn cells(&self) -> &[Vec<(Cell, u16)>] {
        if !self.cells.is_empty() {
            self.cells.as_slice()
        } else {
            self.deferred.as_ref().map_or(&[], |s| s.cells())
        }
    }

    pub(super) fn live_sheet_index(&self, wb: &Workbook) -> Option<usize> {
        if let Some(range) = &self.deferred {
            let id = range.book().sheet(0).identity;
            wb.sheets.iter().position(|sheet| sheet.identity == id)
        } else {
            wb.sheets.get(self.sheet).map(|_| self.sheet)
        }
    }

    pub(super) fn source_row(&self, index: usize) -> u32 {
        self.source_rows
            .as_ref()
            .and_then(|rows| rows.get(index).copied())
            .unwrap_or_else(|| self.rect.0 + index as u32)
    }

    pub(super) fn source_col(&self, index: usize) -> u32 {
        self.source_cols
            .as_ref()
            .and_then(|cols| cols.get(index).copied())
            .unwrap_or_else(|| self.rect.1 + index as u32)
    }
}

#[derive(Clone)]
struct PasteSourceFormulas {
    source_rows: Vec<u32>,
    source_cols: Vec<u32>,
    formulas: Vec<Vec<Option<std::sync::Arc<str>>>>,
}

pub(crate) struct PasteOptionSpills {
    pub(crate) incoming: sheetcore::transfer::PasteSpills,
    pub(crate) original: sheetcore::undo::PasteResults,
}

#[derive(Clone)]
pub(crate) struct PasteDeclarations {
    pub(crate) option_spills: Option<std::sync::Arc<PasteOptionSpills>>,
    anchors: sheetcore::model::CellSet<(u32, u32)>,
    // A badge may outlive the clipboard. Some(empty) means a plain internal
    // source that must clear target runs even when the literal is unchanged.
    runs: Option<sheetcore::transfer::CopiedRuns>,
    tile: (u32, u32),
    /// Original untranslated source formulas + `(source_row, source_col)` for same-workbook
    /// internal copies, enabling single-pass re-translation on Transpose (`mode == 4`).
    source_formulas: Option<PasteSourceFormulas>,
}

impl PasteDeclarations {
    pub(crate) fn new(app: &SheetApp, internal: bool, tile: (u32, u32)) -> Self {
        let source_formulas = if internal && !app.is_cross_doc_clip() && tile.0 > 0 && tile.1 > 0 {
            app.clipboard.clip.as_ref().and_then(|clip| {
                let cells = clip.cells();
                if cells.len() == tile.0 as usize
                    && cells.iter().any(|row| row.iter().any(|(c, _)| c.formula.is_some()))
                {
                    let source_rows = (0..tile.0 as usize).map(|i| clip.source_row(i)).collect();
                    let source_cols = (0..tile.1 as usize).map(|j| clip.source_col(j)).collect();
                    let formulas = cells
                        .iter()
                        .map(|row| {
                            (0..tile.1 as usize)
                                .map(|j| row.get(j).and_then(|(c, _)| c.formula.clone()))
                                .collect()
                        })
                        .collect();
                    Some(PasteSourceFormulas {
                        source_rows,
                        source_cols,
                        formulas,
                    })
                } else {
                    None
                }
            })
        } else {
            None
        };
        Self {
            option_spills: None,
            anchors: if internal { app.clipboard.clip_dynamic.clone() } else { Default::default() },
            runs: (internal && app.clipboard.clip_metadata_captured)
                .then(|| app.clipboard.clip_runs.clone()),
            tile,
            source_formulas,
        }
    }

    pub(crate) fn touches_runs(&self, sheet: &sheetcore::Sheet, keys: &[(u32, u32)], copy: bool) -> bool {
        self.runs.as_ref().is_some_and(|runs| {
            (copy && !runs.is_empty())
                || (!sheet.rich.is_empty() && keys.iter().any(|key| sheet.rich.contains_key(key)))
        })
    }

    pub(crate) fn option_runs(
        &self, si: usize, rows: &MappedRows, col: u32, width: u32, mode: u8,
    ) -> Option<(CellTransferPlan, &sheetcore::transfer::CopiedRuns)> {
        use sheetcore::transfer::{CellTransferPolicy, SourceAxis, TransferOpKind};
        let runs = self.runs.as_ref()?;
        let op = match mode {
            0 | 4 | 6 | 8 => TransferOpKind::PasteAll,
            1 => TransferOpKind::PasteValues,
            2 => TransferOpKind::PasteFormulas,
            5 => TransferOpKind::PasteValuesAndNumberFormats,
            7 => TransferOpKind::PasteAllExceptBorders,
            _ => return None,
        };
        let (h, w) = if mode == 4 { (self.tile.1, self.tile.0) } else { self.tile };
        let plan = CellTransferPlan::new(
            CellTransferPolicy::for_op(op), None, si,
            SourceAxis::Contiguous { start: 0, len: self.tile.0 },
            SourceAxis::Contiguous { start: 0, len: self.tile.1 },
            h, w, rows.len() / h, width / w, rows.clone(),
            col, mode == 4, false, None,
        );
        Some((plan, runs))
    }

    pub(crate) fn apply_option_runs(
        &self, wb: &mut Workbook, si: usize, rows: &PasteRows, col: u32, width: u32, mode: u8,
    ) {
        if let Some((plan, runs)) = self.option_runs(si, rows.as_mapped(), col, width, mode) {
            plan.apply_copied_runs(wb, runs);
        }
    }

    pub(crate) fn at(&self, row: usize, col: usize) -> bool {
        !self.anchors.is_empty()
            && self.anchors.contains(&(row as u32 % self.tile.0, col as u32 % self.tile.1))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PasteSelectionStamp {
    pub(crate) sel: (u32, u32),
    pub(crate) sel_end: (u32, u32),
    pub(crate) selection_key: crate::selection_index::SelectionIndexKey,
}

#[derive(Clone)]
pub(crate) struct LastPasteState {
    pub(crate) before_runs: PasteRunHistory,
    pub(crate) declarations: PasteDeclarations,
    pub(crate) before_declarations: sheetcore::model::CellSet<sheetcore::model::CellRef>,
    pub(crate) original_rows: PasteRows,
    pub(crate) target: crate::sheet_edit_target::SheetEditTarget,
    pub(crate) generation: u64,
    pub(crate) selection: PasteSelectionStamp,
    pub(crate) rect: (u32, u32, u32, u32),
    pub(crate) cells: Vec<Vec<(sheetcore::model::Cell, u16)>>,
    /// 没有写明类型的格子的原文，换粘贴方式时重新按目标格式落格。
    pub(crate) text: text::ClipText,
    pub(crate) mode: u8,
    pub(crate) before: Vec<(u32, u32, Option<sheetcore::model::Cell>, u16)>,
    pub(crate) popup_open: bool,
    pub(crate) cf: Option<LastPasteRules>,
    pub(crate) dv: Option<validation_options::LastPasteValidations>,
}

impl LastPasteState {
    pub(crate) fn is_current(&self, app: &SheetApp) -> bool {
        self.target.sheet == app.sheet_idx
            && self.target.valid(app)
            && self.generation == app.doc_gen
            && self.selection == app.paste_selection_stamp()
            && app.interaction.canvas_focus().is_grid()
    }

    pub(crate) fn can_paste_validation_only(&self, sh: &sheetcore::Sheet) -> bool {
        let Some(dv) = &self.dv else {
            return false;
        };
        let h = self.cells.len() as u32;
        let w = self.cells.iter().map(|r| r.len()).max().unwrap_or(0) as u32;
        h > 0 && w > 0 && dv.changes(sh, self.rect.1, (h, w), &self.original_rows, false, true)
    }

    /// Resolve the formula for matrix slot `(src_i, src_j)` placed at physical destination
    /// `(dst_r, dst_c)`. Uses captured untranslated source formulas + original `(source_row, source_col)`
    /// when available so Transpose (`mode == 4`) performs a single accurate translation pass;
    /// otherwise falls back to the stored formula in `self.cells[src_i][src_j]`.
    pub(crate) fn formula_for_target(
        &self,
        src_i: usize,
        src_j: usize,
        dst_r: u32,
        dst_c: u32,
        target_sheet_name: &str,
    ) -> Option<std::sync::Arc<str>> {
        if let Some(src) = &self.declarations.source_formulas {
            let ti = src_i % (self.declarations.tile.0.max(1) as usize);
            let tj = src_j % (self.declarations.tile.1.max(1) as usize);
            return src
                .formulas
                .get(ti)
                .and_then(|row| row.get(tj))
                .and_then(|f| f.as_deref())
                .map(|f| {
                    let dr = i64::from(dst_r) - i64::from(src.source_rows[ti]);
                    let dc = i64::from(dst_c) - i64::from(src.source_cols[tj]);
                    sheetcore::refs::translate(f, dr, dc, target_sheet_name).into()
                });
        }
        self.cells
            .get(src_i)
            .and_then(|row| row.get(src_j))
            .and_then(|(cell, _)| cell.formula.clone())
    }
}

pub(crate) fn is_merge_slave(sh: &Sheet, r: u32, c: u32) -> bool {
    sh.merge_at(r, c).is_some_and(|(mr1, mc1, _, _)| (r, c) != (mr1, mc1))
}

/// One copied cell tiled over a merge belongs to its anchor. Empty the content bound for the
/// covered cells and keep their style.
pub(crate) fn blank_merge_slaves(
    sh: &Sheet,
    rows: &mut [Vec<(sheetcore::model::Cell, u16)>],
    row_at: impl Fn(usize) -> u32,
    col: u32,
) {
    if sh.merges.is_empty() {
        return;
    }
    for (i, row) in rows.iter_mut().enumerate() {
        let r = row_at(i);
        for (j, (cell, _)) in row.iter_mut().enumerate() {
            if is_merge_slave(sh, r, col + j as u32) {
                *cell = Default::default();
            }
        }
    }
}

/// Validate destination merge integrity for pastes that preserve existing merges
/// (`!policy.writes_merges()` or `!handle_merges`):
/// 1. Reject partial overlap with any existing destination merge (`cuts` must cover zero cells,
///    only the anchor, or every cell of each overlapping merge). Clicking a merged cell selects
///    just its anchor, which is also where the content of the merge lives.
/// 2. When `writes_cells` is true, reject writing any non-blank value/formula/operation into
///    a non-anchor slave cell of an intact destination merge.
pub(crate) fn validate_intact_destination_merges<F>(
    sh: &Sheet,
    cuts: &[(u32, u32, u32, u32)],
    writes_cells: bool,
    mut has_non_blank_slave_write: F,
) -> Result<(), &'static str>
where
    F: FnMut() -> bool,
{
    if sh.merges.is_empty() || cuts.is_empty() {
        return Ok(());
    }
    let mut min_r = u32::MAX;
    let mut min_c = u32::MAX;
    let mut max_r = 0u32;
    let mut max_c = 0u32;
    for &(r1, c1, r2, c2) in cuts {
        min_r = min_r.min(r1);
        min_c = min_c.min(c1);
        max_r = max_r.max(r2);
        max_c = max_c.max(c2);
    }
    let overlapping = sh.merges.overlapping_rect(min_r, min_c, max_r, max_c);
    if overlapping.is_empty() {
        return Ok(());
    }
    let mut any_touched = false;
    for m in overlapping {
        if !sheetcore::transfer::touches_cuts(m, cuts) {
            continue;
        }
        let anchor_only = cuts.iter().all(|&cut| {
            !sheetcore::transfer::touches_cuts(m, &[cut])
                || (cut.0.max(m.0), cut.1.max(m.1), cut.2.min(m.2), cut.3.min(m.3))
                    == (m.0, m.1, m.0, m.1)
        });
        if anchor_only {
            continue;
        }
        any_touched = true;
        if !sheetcore::transfer::remaining_ranges(&[m], cuts).is_empty() {
            return Err("所选区域包含部分合并单元格，请选择完整区域");
        }
    }
    if any_touched && writes_cells && has_non_blank_slave_write() {
        return Err("所选区域包含合并单元格，无法向非首格粘贴内容");
    }
    Ok(())
}

fn copied_text_matches(copied: &str, current: &str) -> bool {
    copied == current || copied.lines().eq(current.lines())
}

/// Compare a copied UTF-8 stamp against raw `CF_UNICODETEXT` UTF-16 units without allocating
/// or decoding multi-megabyte external text on the UI thread.
pub(super) fn utf16_matches_copied_text(copied: &str, utf16: &[u16]) -> bool {
    if utf16.len() > copied.len().saturating_mul(2) {
        return false;
    }
    if copied.encode_utf16().eq(utf16.iter().copied()) {
        return true;
    }
    let mut rest = utf16;
    let mut copied_lines = copied.lines();
    loop {
        let next_u16 = if rest.is_empty() {
            None
        } else if let Some(pos) = rest.iter().position(|&u| u == b'\n' as u16) {
            let mut line = &rest[..pos];
            if line.last() == Some(&(b'\r' as u16)) {
                line = &line[..line.len() - 1];
            }
            rest = &rest[pos + 1..];
            Some(line)
        } else {
            let line = rest;
            rest = &[];
            Some(line)
        };
        match (copied_lines.next(), next_u16) {
            (Some(cl), Some(ul)) => {
                if !cl.encode_utf16().eq(ul.iter().copied()) {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// 系统剪贴板快照（富格式由 office_clipboard 单独读取同一份系统剪贴板）。
#[derive(Clone, Default)]
pub(super) struct SysClip {
    pub(super) text: String,
}

#[cfg(test)]
std::thread_local! {
    /// 单测专用剪贴板：按线程隔离，避免并行用例互相污染。
    pub(super) static TEST_CLIP_GEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_CLIP: std::cell::RefCell<Option<SysClip>> = const { std::cell::RefCell::new(None) };
    static TEST_OS_CLIP_SEQ: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) struct TestOsClipSeqGuard(Option<u32>);

#[cfg(test)]
impl TestOsClipSeqGuard {
    pub(crate) fn set(seq: Option<u32>) -> Self {
        let prev = TEST_OS_CLIP_SEQ.with(|s| s.replace(seq));
        Self(prev)
    }

    pub(crate) fn update(&self, seq: Option<u32>) {
        TEST_OS_CLIP_SEQ.with(|s| s.set(seq));
    }
}

#[cfg(test)]
impl Drop for TestOsClipSeqGuard {
    fn drop(&mut self) {
        TEST_OS_CLIP_SEQ.with(|s| s.set(self.0));
    }
}

#[cfg(test)]
pub(crate) fn set_test_clipboard(text: &str) {
    TEST_CLIP_GEN.with(|seq| seq.set(seq.get().wrapping_add(1)));
    TEST_CLIP.with(|c| *c.borrow_mut() = Some(SysClip { text: text.to_string() }));
}

#[cfg(test)]
pub(crate) fn clear_test_clipboard() {
    TEST_CLIP_GEN.with(|seq| seq.set(seq.get().wrapping_add(1)));
    TEST_CLIP.with(|c| *c.borrow_mut() = None);
}

pub(crate) fn clipboard_text() -> String {
    let _wait = crate::slow_frame::Wait::Clipboard.begin();
    arboard::Clipboard::new()
        .ok()
        .and_then(|mut c| c.get_text().ok())
        .unwrap_or_default()
}

pub(super) fn read_system_clip() -> SysClip {
    if let Some(text) = foreign::held(|copied| copied.plain_text()) {
        return SysClip { text };
    }
    #[cfg(test)]
    {
        // 单测绝不读真实系统剪贴板，避免机器上残留的文本造成不确定性。
        return TEST_CLIP.with(|c| c.borrow().clone()).unwrap_or_default();
    }
    #[cfg(not(test))]
    {
        SysClip { text: clipboard_text() }
    }
}

#[cfg(windows)]
unsafe extern "system" {
    pub(super) fn GetClipboardSequenceNumber() -> u32;
    #[cfg(not(test))]
    fn IsClipboardFormatAvailable(format: u32) -> i32;
}

/// 读取系统剪贴板纯文本（集中加锁；单测走线程隔离的 `TEST_CLIP`，不污染真实剪贴板）。
pub(crate) fn read_text() -> Option<String> {
    static IO: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = IO.lock().ok()?;
    let text = read_system_clip().text;
    (!text.is_empty()).then_some(text)
}

/// O(1) 无锁探测系统剪贴板是否存在可粘贴文本（不调用 `OpenClipboard`，避免右键菜单轮询抢锁）。
pub(crate) fn has_text() -> bool {
    #[cfg(test)]
    {
        TEST_CLIP.with(|c| c.borrow().as_ref().is_some_and(|s| !s.text.is_empty()))
    }
    #[cfg(all(windows, not(test)))]
    {
        const CF_TEXT: u32 = 1;
        const CF_UNICODETEXT: u32 = 13;
        unsafe {
            IsClipboardFormatAvailable(CF_UNICODETEXT) != 0
                || IsClipboardFormatAvailable(CF_TEXT) != 0
        }
    }
    #[cfg(not(any(windows, test)))]
    {
        true
    }
}

#[inline]
pub(crate) fn current_os_clipboard_seq() -> Option<u32> {
    #[cfg(all(windows, not(test)))]
    {
        let seq = unsafe { GetClipboardSequenceNumber() };
        (seq != 0).then_some(seq)
    }
    #[cfg(test)]
    {
        TEST_OS_CLIP_SEQ.with(|s| s.get())
    }
    #[cfg(not(any(windows, test)))]
    {
        None
    }
}

impl SheetApp {
    pub(crate) fn copy_selection_ready(&mut self) -> bool {
        self.finish_edit_for_selection_command() && self.copy_results_ready()
    }

    /// Small literal selections remain available during unrelated calculations.
    fn copy_results_ready(&mut self) -> bool {
        let Some(reason) = crate::recalc_sched::calculation_readiness(
            &self.wb, &self.doc.calc, &self.tasks,
        ).blocking_reason() else { return true };
        let sh = self.wb.sheet(self.sheet_idx);
        if !self.wb.precision_as_displayed && !sh.has_formulas()
            && sh.arrays.is_empty() && sh.spilled.is_empty()
        {
            return true;
        }
        // Bound UI work even for entire columns, disjoint selections and array sheets.
        let mut budget = 4096u64;
        let rects = if self.doc.view.extra_sel.is_empty() {
            vec![self.expand_single_merge_rect(self.sel_rect())]
        } else {
            self.sel_rects()
        };
        let stable = !self.wb.precision_as_displayed && rects.into_iter().all(|rect| {
            let (r, c, rr, cc) = rect;
            let count = u64::from(rr - r + 1) * u64::from(cc - c + 1) + sh.arrays.len() as u64;
            if count > budget {
                return false;
            }
            budget -= count;
            !sh.arrays.iter().any(|&(_, (a,b,x,y))| a <= rr && b <= cc && x >= r && y >= c)
                && sh.iter_rect_views(rect).all(|(p, _)| {
                    sh.hidden_rows.contains(&p.row) || sh.input_state(p.row, p.col).is_literal()
                })
        });
        if !stable {
            self.status = reason.into();
        }
        stable
    }

    pub(crate) fn current_values_ready(&mut self) -> bool {
        if let Some(reason) = crate::recalc_sched::calculation_readiness(
            &self.wb, &self.doc.calc, &self.tasks,
        ).blocking_reason() {
            self.status = reason.into();
            return false;
        }
        true
    }

    /// Recheck at execution, including after a clipboard read or a tab switch.
    /// Arithmetic can consume the destination's cached result even for external text.
    pub(crate) fn clipboard_values_ready(&mut self) -> bool {
        use crate::recalc_sched::calculation_readiness;
        if !self.current_values_ready() {
            return false;
        }
        if self.clipboard.clip_outline.inputs_only && self.deferred_clip_current() == Some(true) {
            self.status = crate::i18n::pick(
                "复制时尚未完成计算。请在计算完成后重新复制，再粘贴数值。",
                "Calculation was incomplete at copy time. Copy again after calculation to paste values.",
            ).into();
            return false;
        }
        let Some((source, _)) = self.clipboard.clip_outline.source else { return true };
        if source == self.doc_uid {
            return true;
        }
        let reason = self.workspace.tabs.iter().find_map(|slot| match slot {
            crate::doc_session::TabSlot::Parked(d) if d.core.doc_uid == source =>
                calculation_readiness(&d.core.wb, &d.state.calc, &d.core.tasks).blocking_reason(),
            _ => None,
        });
        if let Some(reason) = reason {
            self.status = reason.into();
            return false;
        }
        true
    }

    /// FormatCells lets users format a locked cell. It does not grant the
    /// right to unlock it or expose a hidden formula by copying another XF.
    pub(crate) fn paste_only_format_id(&mut self, current: u16, source: u16) -> u16 {
        self.paste_only_format_id_on(self.sheet_idx, current, source)
    }

    pub(crate) fn paste_only_format_id_on(
        &mut self,
        sheet_idx: usize,
        current: u16,
        source: u16,
    ) -> u16 {
        if !self
            .wb
            .sheet(sheet_idx)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet)
        {
            return source;
        }
        let old = self.wb.styles.get(current);
        let src = self.wb.styles.get(source);
        if src.locked == old.locked && src.hidden == old.hidden {
            return source;
        }
        let (locked, hidden) = (old.locked, old.hidden);
        let mut style = src.clone();
        (style.locked, style.hidden) = (locked, hidden);
        self.wb.styles.intern_derived(source, style)
    }

    pub(super) fn preflight_rect_collab_locks(
        &mut self,
        si: usize,
        rect: (u32, u32, u32, u32),
        label: &str,
    ) -> bool {
        let holder = self
            .net
            .as_ref()
            .and_then(|n| n.host_lock_conflict_rect(si, rect))
            .map(|(_, name, r, c)| (name, r, c))
            .or_else(|| {
                let site = self.net.as_ref().map_or(0, |n| n.site);
                self.doc
                    .collab
                    .locks
                    .conflicts_rect(si, rect.0, rect.1, rect.2, rect.3, site, self.lock_now())
                    .map(|((r, c), h)| (h.name.clone(), r, c))
            });
        if let Some((name, r, c)) = holder {
            self.status = format!(
                "{name} 正在编辑 {}，不能{label}",
                sheetcore::cell_name(r, c)
            );
            return false;
        }
        true
    }

    /// Unified paste/cut permission and lock preflight via [`SheetApp::preflight_access`],
    /// preserving document-wide gates on empty requirements.
    pub(super) fn preflight_paste_access(
        &mut self,
        req: &crate::tx_exec::AccessRequirements,
        label: &str,
    ) -> bool {
        if req.is_empty() {
            return self.write_preflight_on(req.sheet, &[], label);
        }
        self.preflight_access(req, label).is_ok()
    }

    pub(crate) fn preflight_paste_widths(&mut self, left: u32, width: u32) -> bool {
        if width == 0 {
            return true;
        }
        let si = self.sheet_idx;
        let req = crate::tx_exec::AccessRequirements::for_sheet(si).with_format_cols();
        if self.preflight_access(&req, "粘贴列宽").is_err() {
            return false;
        }
        let rect = (0, left, sheetcore::sync::MAX_ROWS - 1, left + width - 1);
        self.preflight_rect_collab_locks(si, rect, "粘贴列宽")
    }

    pub(super) fn needs_format_cells_permission(
        &self,
        si: usize,
        changes: impl FnOnce(&Sheet, &StyleTable) -> bool,
    ) -> bool {
        let sheet = self.wb.sheet(si);
        sheet
            .protection
            .as_ref()
            .is_some_and(|p| !p.can(ProtOp::FormatCells))
            && changes(sheet, &self.wb.styles)
    }

    /// If the permission preview allowed a paste only because its formats
    /// are identical, keep the original bindings. A matching column default
    /// must not become a pinned cell format on a protected sheet.
    pub(super) fn write_paste_styles(&self, si: usize, policy: &sheetcore::transfer::CellTransferPolicy) -> bool {
        policy.writes_styles() && !self.needs_format_cells_permission(si, |_, _| true)
    }

    pub(crate) fn paste_formats_allowed(
        &mut self,
        si: usize,
        changes: impl FnOnce(&Sheet, &StyleTable) -> bool,
    ) -> bool {
        if !self.needs_format_cells_permission(si, changes) {
            return true;
        }
        let req = crate::tx_exec::AccessRequirements::for_sheet(si).with_format_cells();
        self.preflight_access(&req, "粘贴单元格格式").is_ok()
    }

    pub(super) fn native_bindings_for_paste(
        &self,
        plan: &CellTransferPlan,
        internal: bool,
    ) -> Result<sheetcore::transfer::NativePlacement, &'static str> {
        if !plan.cut_native_complete(&self.wb) {
            return Err("剪切的单元格缺少原图，已保留源和目标区域");
        }
        if !internal
            || !self.clipboard.clip_metadata_captured
            || plan.policy.op != sheetcore::transfer::TransferOpKind::PasteAll
        {
            return Ok(Default::default());
        }
        let outline = &self.clipboard.clip_outline;
        if outline.native.is_some() && !outline.source.is_some_and(|(doc, _)| doc == self.doc_uid) {
            return Err("跨工作簿粘贴暂不能完整保留原生单元格图片，已保留目标区域");
        }
        plan.same_book_native_paste(&self.wb, outline.native.as_deref())
    }

    pub(super) fn needs_copied_runs_permission(&self, plan: &CellTransferPlan) -> bool {
        if !self.clipboard.clip_metadata_captured {
            return false;
        }
        self.needs_format_cells_permission(plan.dst_sheet, |sheet, _| {
            plan.changes_copied_runs(sheet, &self.clipboard.clip_runs)
        })
    }

    pub(crate) fn paste_matrix_formats_allowed(
        &mut self,
        matrix: &[Vec<(Cell, u16)>],
        rows: &MappedRows,
        left: u32,
        mode: Mode,
        skip_blanks: bool,
        staged: Option<&StyleTable>,
    ) -> bool {
        !mode.writes_destination()
            || self.paste_formats_allowed(self.sheet_idx, |sheet, styles| {
                format_access::matrix_changes(sheet, staged.unwrap_or(styles), matrix, rows, left, mode, skip_blanks)
            })
    }

    pub(super) fn needs_cut_source_formats_permission(
        &self,
        si: usize,
        keys: &[(u32, u32)],
        plan: &CellTransferPlan,
    ) -> bool {
        self.needs_format_cells_permission(si, |sheet, _| {
            keys.iter().any(|&(r, c)| {
                // Overlapping move targets get their final format from the paste.
                let overwritten = si == plan.dst_sheet
                    && plan.policy.writes_styles()
                    && plan.dst_rows.contains(r)
                    && c >= plan.dst_col
                    && c - plan.dst_col < plan.dest_width();
                !overwritten && sheet.style_of(r, c) != 0
            })
        })
    }

    /// Switching options first restores the original destination. Check the
    /// final styles, including the part of the old rectangle left by transpose.
    pub(crate) fn paste_option_formats_allowed(
        &mut self,
        lp: &LastPasteState,
        rows: &MappedRows,
        size: (u32, u32),
        mode: u8,
    ) -> bool {
        let si = self.sheet_idx;
        self.paste_formats_allowed(si, |sheet, styles| {
            let runs = lp.declarations.option_runs(si, rows, lp.rect.1, size.1, mode);
            format_access::option_changes(sheet, styles, lp, rows, size, mode)
                || runs.as_ref().is_some_and(|(plan, source)| plan.changes_copied_runs(sheet, source))
                || lp.before_runs.restores_outside(sheet, runs.as_ref().map(|(plan, _)| plan))
        })
    }

    pub(crate) fn paste_selection_stamp(&self) -> PasteSelectionStamp {
        let sh = self.wb.sheet(self.sheet_idx);
        PasteSelectionStamp {
            sel: self.sel,
            sel_end: self.sel_end,
            selection_key: crate::selection_index::SelectionIndexKey::compute(
                sh.identity,
                sh.merges_revision(),
                self.sel_rect(),
                self.doc.view.extra_sel_rev,
                &self.doc.view.extra_sel,
            ),
        }
    }

    pub(crate) fn dismiss_last_paste(&mut self) {
        self.editor.last_paste = None;
    }

    pub(crate) fn install_last_paste(&mut self, badge: Option<LastPasteState>) {
        self.editor.last_paste = badge.map(|mut lp| {
            lp.generation = self.doc_gen;
            lp.selection = self.paste_selection_stamp();
            self.editor.last_fill = None;
            lp
        });
    }

    pub(crate) fn install_queued_last_paste(&mut self, badge: Option<LastPasteState>) {
        self.editor.last_paste = badge.and_then(|mut lp| {
            if lp.target.sheet != self.sheet_idx
                || !lp.target.valid(self)
                || lp.selection != self.paste_selection_stamp()
                || self.editing.is_some()
                || !self.interaction.canvas_focus().is_grid()
            {
                return None;
            }
            lp.generation = self.doc_gen;
            self.editor.last_fill = None;
            Some(lp)
        });
    }

    /// Only the active internal clipboard may project its spill geometry.
    /// Arithmetic, metadata, value-only and externally supplied matrices
    /// must not acquire the clipboard's cached-result ownership.
    fn projected_clip_spills(
        &mut self,
        internal: bool,
        plan: &CellTransferPlan,
    ) -> Option<sheetcore::transfer::PasteSpills> {
        if !internal
            || !self.clipboard.clip_metadata_captured
            || !plan.policy.carries_dynamic_declaration()
            || plan.transpose
            || plan.skip_blanks
            || plan.write_mask.is_some()
            || ((plan.repeat_rows > 1 || plan.repeat_cols > 1)
                && plan.dest_area() > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64)
        {
            return Some(Default::default());
        }
        let Some(groups) = &self.clipboard.clip_outline.spills else {
            return Some(Default::default());
        };
        let projection = groups.aligned(plan);
        if projection.is_none() {
            self.status = crate::i18n::pick(
                "数组结果需要连续的目标区域，请改选区域或只粘贴数值",
                "An array needs a contiguous destination. Select another range or paste values only.",
            ).into();
        }
        projection
    }

    pub(super) fn retire_previous_clipboard(&mut self) {
        self.dismiss_last_paste();
        if let Some(owner) = self.clipboard.clipboard_owner.take() {
            owner.after_replacement();
        }
        self.clipboard.clip_outline = Default::default();
        self.clipboard.clip_notes.clear();
        self.clipboard.clip_threads.clear();
        self.clipboard.clip_metadata_captured = false;
        self.clipboard.clip_cf = Default::default();
        self.clipboard.clip_dv = Default::default();
        self.clipboard.clip_dynamic = Default::default();
        self.clipboard.clip_runs.clear();
        self.clipboard.eager_cut_source = None;
    }

    /// All cuts retain an input snapshot, even when the OS clipboard is published eagerly.
    /// Comments are compared separately because their current contents will also be cleared.
    pub(super) fn refresh_cut_sheet(&mut self) -> bool {
        let Some(clip) = self.clipboard.clip.as_mut().filter(|clip| clip.cut) else { return true; };
        let source = self.clipboard.clip_outline.source
            .or_else(|| clip.deferred.as_deref().or(self.clipboard.eager_cut_source.as_deref())
                .map(|range| (self.doc_uid,range.book().sheet(0).identity)));
        let Some((doc,identity)) = source else { return true; };
        if doc == self.doc_uid && let Some(index)=self.wb.sheets.iter().position(|sh| sh.identity==identity) {
            clip.sheet=index;
            return true;
        }
        self.status="剪切源工作表已移除或已切换工作簿，请重新剪切".into();
        false
    }

    fn cut_source_matches(&self, clip: &Clip) -> bool {
        let Some(live) = self.wb.sheets.get(clip.sheet) else { return false };
        let snapshot = clip.deferred.as_deref().or(self.clipboard.eager_cut_source.as_deref());
        if snapshot.is_some_and(|source| !source.matches_cut_source(live)) { return false; }
        if !self.clipboard.clip_metadata_captured { return true; }
        let rows = clip.source_rows.as_deref();
        let cols = clip.source_cols.as_deref();
        if self.clipboard.clip_cf != CopiedRules::capture(live, clip.rect, rows, cols)
            || self.clipboard.clip_dv != CopiedValidations::capture(live, clip.rect, rows, cols)
        {
            return false;
        }
        let (top,left,bottom,right) = clip.rect;
        let inside = |k: &sheetcore::CellRef| {
            (top..=bottom).contains(&k.row) && (left..=right).contains(&k.col)
                && clip.source_rows.as_ref().is_none_or(|rows| rows.binary_search(&k.row).is_ok())
        };
        let source_key = |row:u32, col:u32| sheetcore::CellRef::new(
            clip.source_row(row as usize),clip.source_col(col as usize));
        self.clipboard.clip_notes.len() == live.notes.keys().filter(|k| inside(k)).count()
            && self.clipboard.clip_threads.len() == live.threads.keys().filter(|k| inside(k)).count()
            && self.clipboard.clip_notes.iter().all(|(r,c,n)| live.notes.get(&source_key(*r,*c)) == Some(n))
            && self.clipboard.clip_threads.iter().all(|(r,c,t)| live.threads.get(&source_key(*r,*c)) == Some(t))
    }

    #[inline]
    pub(crate) fn clipboard_seq_changed_now(&self, now_seq: Option<u32>) -> bool {
        // Delayed Win32 rendering increments `GetClipboardSequenceNumber()` on `WM_RENDERFORMAT`
        // while CELLAN remains the authoritative clipboard owner (`GetClipboardOwner() == hwnd`).
        if self.deferred_clip_current() == Some(true) {
            return false;
        }
        match (self.clipboard.clip_seq, now_seq) {
            (Some(saved), Some(now)) => saved != now,
            _ => false,
        }
    }

    // A native delayed owner identifies the source even if another program later
    // copies identical plain text or publishes an Office-only clipboard.
    pub(super) fn deferred_clip_current(&self) -> Option<bool> {
        self.clipboard.clip.as_ref()?.deferred.as_ref()?;
        if self.clipboard.clip_outline.inputs_only {
            // No delayed Win32 owner was published. An external copy supersedes this one.
            return Some(self.clipboard.clip_seq == current_os_clipboard_seq());
        }
        self.clipboard.clipboard_owner.as_ref().map(|owner| owner.is_current())
    }

    pub(crate) fn is_cross_doc_clip(&self) -> bool {
        self.clipboard.clip_outline
            .source
            .is_some_and(|(doc, _)| doc != self.doc_uid)
    }



    fn computed_image_conflict(&self) -> Option<&'static str> {
        if !self.is_cross_doc_clip() { return None; }
        let range = self.clipboard.clip.as_ref()?.deferred.as_ref()?;
        ((sheetcore::cell_images::conflicting_assets(&self.wb.cell_images,range.cell_images())
            || self.doc.collab.media.awaits_other_cell_image(range.cell_images())
            || range.cell_images().keys().any(|id| self.wb.cell_image_catalog.contains(id)
                && !self.wb.cell_images.contains_key(id))) &&
            sheetcore::cell_images::has_dynamic_dispimg_formulas(range.book()))
            .then_some("来源含动态取得的格内图片编号，和目标图片冲突。未粘贴，请先更改来源编号或仅粘贴数值")
    }

    pub(crate) fn cross_book_session_for_deferred(
        &self,
        range: &office_clipboard::delayed::Range,
    ) -> Option<cross_book::CrossBookPasteSession> {
        let target = cross_book::CrossBookTargetView {
            doc_uid: self.doc_uid,
            path: self.wb.path.as_deref(),
            title: self.wb.title(),
            links: &self.wb.links,
            tabs: &self.workspace.tabs,
            xlink_tab_uids: &self.app.xlink_tab_uids,
            xlink_resolved: &self.app.xlink_resolved,
            cell_images: &self.wb.cell_images,
            cell_image_catalog: &self.wb.cell_image_catalog,
            retired_cell_images: &self.wb.retired_cell_images,
        };
        cross_book::CrossBookPasteSession::for_deferred(
            target,
            self.clipboard.clip_outline.source.map(|(doc, _)| doc),
            range,
        )
    }

    pub(crate) fn cross_book_session_for_xmlss(&self) -> cross_book::CrossBookPasteSession {
        let target = cross_book::CrossBookTargetView {
            doc_uid: self.doc_uid,
            path: self.wb.path.as_deref(),
            title: self.wb.title(),
            links: &self.wb.links,
            tabs: &self.workspace.tabs,
            xlink_tab_uids: &self.app.xlink_tab_uids,
            xlink_resolved: &self.app.xlink_resolved,
            cell_images: &self.wb.cell_images,
            cell_image_catalog: &self.wb.cell_image_catalog,
            retired_cell_images: &self.wb.retired_cell_images,
        };
        cross_book::CrossBookPasteSession::for_xmlss(target)
    }

    /// Stage imported cross-workbook `DISPIMG` assets directly into the active workbook's
    /// image collections before commit/recalc, returning a rollback token for NoOp/error cleanup.
    pub(crate) fn stage_cross_book_cell_images(
        &mut self,
        session: &cross_book::CrossBookPasteSession,
    ) -> Option<cross_book::StagedCellImageRollback> {
        if !session.has_staged_cell_images() {
            return None;
        }
        let mut added_images = sheetcore::cell_images::Assets::new();
        let mut added_catalog = Vec::new();
        let mut removed_retired = Vec::new();
        let mut changed = false;
        for (id, asset) in session.staged_cell_images() {
            if self.wb.retired_cell_images.remove(id) {
                removed_retired.push(id.clone());
                changed = true;
            }
            if self.wb.cell_image_catalog.insert(id.clone()) {
                added_catalog.push(id.clone());
                changed = true;
            }
            if !self.wb.cell_images.contains_key(id) {
                self.wb.cell_images.insert(id.clone(), asset.clone());
                added_images.insert(id.clone(), asset.clone());
                changed = true;
            }
        }
        Some(cross_book::StagedCellImageRollback {
            added_images,
            added_catalog,
            removed_retired,
            changed,
        })
    }

    /// Roll back staged cross-workbook `DISPIMG` assets when a paste ends as NoOp or rejected.
    pub(crate) fn rollback_staged_cell_images(
        &mut self,
        stage: cross_book::StagedCellImageRollback,
    ) {
        for id in stage.added_images.keys() {
            self.wb.cell_images.remove(id);
        }
        for id in stage.added_catalog {
            self.wb.cell_image_catalog.remove(&id);
        }
        for id in stage.removed_retired {
            self.wb.retired_cell_images.insert(id);
        }
    }

    /// Attach newly imported cross-workbook `DISPIMG` cell images to the committed undo entry
    /// and invalidate the retained viewport image cache so pasted pictures render immediately.
    pub(crate) fn finalize_staged_cell_images(
        &mut self,
        entry_id: u64,
        stage: cross_book::StagedCellImageRollback,
    ) {
        if !stage.added_images.is_empty() && entry_id != 0 {
            self.undo.attach_added_images(entry_id, stage.added_images);
        }
        if stage.changed {
            self.caches.cf_inputs.grid.viewport.key = None;
        }
    }

    /// Install staged cross-workbook external links & open-tab bindings, immediately refresh
    /// referenced caches from parked tabs before recalc, and broadcast collaborative metadata.
    pub(crate) fn commit_cross_book_links(
        &mut self,
        session: cross_book::CrossBookPasteSession,
        before_links: (Vec<sheetcore::xlinks::ExternalBook>, bool),
        was_shared: bool,
    ) -> bool {
        let Some(commit) = session.into_commit() else {
            return false;
        };
        self.wb.links = commit.links;
        for (idx, suid) in commit.new_tab_uids {
            self.app.xlink_tab_uids.insert((self.doc_uid, idx), suid);
        }
        for (idx, p) in commit.new_resolved {
            self.app.xlink_resolved.insert((self.doc_uid, idx), Some(p));
        }
        let _ = crate::doc_io::xlinks::sync_referenced_open_tabs(self);
        self.sync_external_links_meta(before_links, was_shared);
        true
    }

    pub(super) fn eager_paste_needs_external_data(&self) -> bool {
        !self.clipboard.clip_outline.values_only
            && self
                .clipboard
                .clip
                .as_ref()
                .is_some_and(|c| c.deferred.is_none())
            && self.is_cross_doc_clip()
    }

    /// Remap a deferred snapshot's raw `u16` style IDs into the active workbook's
    /// style table when pasting across workbook tabs.
    pub(crate) fn remap_deferred_matrix_styles(
        styles: &mut sheetcore::style::StyleTable,
        matrix: &mut [Vec<(Cell, u16)>],
        range: &office_clipboard::delayed::Range,
    ) {
        let src_styles = &range.book().styles;
        let mut style_map = vec![u16::MAX; src_styles.len()];
        for row in matrix.iter_mut() {
            for (_, sid) in row.iter_mut() {
                if *sid == 0 {
                    continue;
                }
                let idx = *sid as usize;
                let mapped = if idx < style_map.len() {
                    let cached = style_map[idx];
                    if cached != u16::MAX {
                        cached
                    } else {
                        let id = styles.intern_with_quote(src_styles.get(*sid).clone(), src_styles.quote_of(*sid));
                        style_map[idx] = id;
                        id
                    }
                } else {
                    styles.intern_with_quote(src_styles.get(*sid).clone(), src_styles.quote_of(*sid))
                };
                *sid = mapped;
            }
        }
    }

    pub(super) fn system_paste_text(&self) -> Option<String> {
        let seq_now = current_os_clipboard_seq();
        let unchanged = self.deferred_clip_current() == Some(true)
            || (!self.eager_paste_needs_external_data()
                && self.clipboard.clip.is_some()
                && self.clipboard.clip_stamp.is_some()
                && self.clipboard.clip_seq.is_some_and(|saved| seq_now == Some(saved)));
        (!unchanged).then(Self::read_clipboard_text).flatten()
    }

    pub(super) fn internal_clip_for(&self, text: Option<&str>, trust_unstamped: bool) -> Option<&Clip> {
        // Link and picture operations require the original workbook context.
        if self.is_cross_doc_clip() && self.clipboard.clip.as_ref()?.deferred.is_none() {
            return None;
        }
        self.paste_matrix_for(text, trust_unstamped)
    }

    pub(super) fn paste_matrix_for(
        &self,
        text: Option<&str>,
        trust_unstamped: bool,
    ) -> Option<&Clip> {
        let clip = self.clipboard.clip.as_ref()?;
        if self.eager_paste_needs_external_data() {
            return None;
        }
        if let Some(current) = self.deferred_clip_current() {
            return current.then_some(clip);
        }
        if self.clipboard_seq_changed_now(current_os_clipboard_seq()) {
            return None;
        }
        let current = text.is_none_or(|text| match &self.clipboard.clip_stamp {
            Some(stamp) => copied_text_matches(stamp, text),
            None => trust_unstamped || self.clip_matches(text, clip),
        });
        current.then_some(clip)
    }

    pub(super) fn internal_clip_matches_utf16(&self, utf16: &[u16]) -> bool {
        let Some(clip) = self.clipboard.clip.as_ref() else {
            return false;
        };
        if self.eager_paste_needs_external_data() {
            return false;
        }
        if let Some(current) = self.deferred_clip_current() {
            return current;
        }
        if self.clipboard_seq_changed_now(current_os_clipboard_seq()) {
            return false;
        }
        match &self.clipboard.clip_stamp {
            Some(stamp) => utf16_matches_copied_text(stamp, utf16),
            None => {
                if let Some(range) = &clip.deferred {
                    utf16_matches_copied_text(&range.text(), utf16)
                } else {
                    let mut expect = String::new();
                    for row in clip.cells().iter() {
                        for (j, (cell, st)) in row.iter().enumerate() {
                            if j > 0 {
                                expect.push('\t');
                            }
                            let style = self.wb.styles.get(*st);
                            expect.push_str(&sheetcore::style::format_value_in(
                                self.wb.date_system,
                                &cell.value,
                                &style.format,
                            ));
                        }
                        expect.push('\n');
                    }
                    utf16_matches_copied_text(&expect, utf16)
                }
            }
        }
    }

    fn clip_matches(&self, text: &str, clip: &Clip) -> bool {
        if let Some(range) = &clip.deferred { return copied_text_matches(&range.text(), text); }
        let mut expect = String::new();
        for row in clip.cells().iter() {
            let mut line = Vec::new();
            for (cell, st) in row.iter() {
                let style = self.wb.styles.get(*st);
                line.push(sheetcore::style::format_value_in(
                    self.wb.date_system,
                    &cell.value,
                    &style.format,
                ));
            }
            expect.push_str(&line.join("\t"));
            expect.push('\n');
        }
        expect == text
    }

    /// Return a matching text stamp for an already-verified internal clip so delegating
    /// from Paste Special -> All into `clip_paste` always selects the internal clip
    /// (even for unstamped synthetic clips in tests or non-empty system/test clipboards).
    pub(super) fn internal_clip_stamp_for_paste(&self) -> Option<String> {
        if let Some(stamp) = &self.clipboard.clip_stamp {
            return Some(stamp.clone());
        }
        let clip = self.clipboard.clip.as_ref()?;
        if clip.deferred.is_some() {
            return None;
        }
        let mut expect = String::new();
        for row in clip.cells().iter() {
            for (j, (cell, st)) in row.iter().enumerate() {
                if j > 0 {
                    expect.push('\t');
                }
                let style = self.wb.styles.get(*st);
                expect.push_str(&sheetcore::style::format_value_in(
                    self.wb.date_system,
                    &cell.value,
                    &style.format,
                ));
            }
            expect.push('\n');
        }
        (!expect.is_empty()).then_some(expect)
    }

    /// 系统剪贴板读取集中加锁：并行测试/多个 arboard 实例在 Windows 上会互相踩。
    fn read_clipboard_text() -> Option<String> {
        read_text()
    }

    pub(super) fn clear_internal_clip(&mut self) {
        self.dismiss_last_paste();
        self.clipboard.clip_generation=self.clipboard.clip_generation.wrapping_add(1);
        self.clipboard.clip = None;
        self.clipboard.clip_outline = Default::default();
        self.clipboard.clip_notes.clear();
        self.clipboard.clip_threads.clear();
        self.clipboard.clip_metadata_captured = false;
        self.clipboard.clip_cf = Default::default();
        self.clipboard.clip_dv = Default::default();
        self.clipboard.clip_dynamic = Default::default();
        self.clipboard.clip_runs.clear();
        self.clipboard.eager_cut_source = None;
    }

    pub(crate) fn has_pasteable_clip(&self) -> bool {
        self.has_canvas_object_clip() || self.has_pasteable_cells()
    }

    pub(crate) fn has_pasteable_cells(&self) -> bool {
        self.clipboard.clip.is_some()
            || self.clipboard.clip_pic.is_some()
            || crate::office_clipboard::has_pasteable()
    }
}

#[cfg(test)]
mod c2_delayed_seq_tests {
    use super::*;
    use eframe::egui;
    use sheetcore::Value;

    #[test]
    fn c2_delayed_cut_survives_os_sequence_increment_from_renderformat() {
        let _env = crate::test_env::TestEnv::new("c2-delayed-cut-seq-bump");
        let seq_guard = TestOsClipSeqGuard::set(Some(500));
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        {
            let sh = &mut app.wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(20.0), formula: Some("=A1*2".into()) });
            sh.set(2, 0, Cell { value: Value::Text("merged".into()), formula: None });
            sh.merges.push((2, 0, 3, 0));
            sh.set(1024, 0, Cell { value: Value::Number(99.0), formula: None });
            sh.cf.dxfs.push(sheetcore::cf::Dxf {
                bold: true,
                ..Default::default()
            });
            sh.cf.blocks.push(sheetcore::cf::CfBlock {
                ranges: vec![(0, 0, 10, 0)],
                rules: vec![sheetcore::cf::CfRule {
                    kind: sheetcore::cf::CfKind::Dup { unique: false, dxf: 0 },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            sh.dv.push(sheetcore::dv::DataValidation {
                ranges: vec![(0, 0, 10, 0)],
                kind: sheetcore::dv::DvKind::List,
                f1: r#""A,B""#.into(),
                ..Default::default()
            });
        }

        // >1,024 cells triggers delayed clipboard publishing.
        app.sel = (0, 0);
        app.sel_end = (1024, 0);
        app.clip_copy(true, &ctx);
        assert_eq!(app.deferred_clip_current(), Some(true));
        assert_eq!(
            app.clipboard.clip_seq, None,
            "delayed owner copy/cut must not pin pre-render clipboard sequence"
        );

        // Simulate Win+V / rdpclip.exe triggering WM_RENDERFORMAT which bumps OS sequence 500 -> 501,
        // AND explicitly inject a stale `clip_seq = Some(500)` to prove every guard checks
        // `deferred_clip_current()` first.
        app.clipboard.clip_seq = Some(500);
        seq_guard.update(Some(501));
        assert!(!app.clipboard_seq_changed_now(Some(501)));
        assert!(app.internal_clip_for(None, false).is_some());
        assert!(app.internal_clip_for(Some("rendered-text"), false).is_some());
        assert!(app.internal_clip_matches_utf16(&[b'x' as u16]));

        app.sel = (0, 2); // C1
        app.sel_end = (0, 2);
        app.clip_paste(false, None);

        let sh = app.wb.sheet(0);
        assert!(sh.get(0, 0).is_none(), "delayed cut source A1 must be cleared after seq increment");
        assert!(sh.get(1024, 0).is_none(), "delayed cut source A1025 must be cleared");
        assert_eq!(sh.value(0, 2), Value::Number(10.0));
        assert_eq!(sh.formula_of(1, 2), Some("=C1*2"));
        assert_eq!(sh.value(1, 2), Value::Number(20.0));
        assert_eq!(sh.value(1024, 2), Value::Number(99.0));
        assert!(
            sh.merges.contains(&(2, 2, 3, 2)) && !sh.merges.contains(&(2, 0, 3, 0)),
            "merge must move from A3:A4 to C3:C4: {:?}",
            sh.merges
        );
        assert!(
            sh.cf.blocks.iter().any(|b| b.ranges.contains(&(0, 2, 10, 2)))
                && !sh.cf.blocks.iter().any(|b| b.ranges.contains(&(0, 0, 10, 0))),
            "CF must move to C1:C11: {:?}",
            sh.cf.blocks
        );
        assert!(
            sh.dv.iter().any(|r| r.ranges.contains(&(0, 2, 10, 2)))
                && !sh.dv.iter().any(|r| r.ranges.contains(&(0, 0, 10, 0))),
            "DV must move to C1:C11: {:?}",
            sh.dv
        );

        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert!(app.wb.sheet(0).get(0, 2).is_none());
    }

    #[test]
    fn c2_delayed_copy_preserves_metadata_paste_special_and_visible_paste_after_seq_increment() {
        let _env = crate::test_env::TestEnv::new("c2-delayed-copy-seq-bump");
        let seq_guard = TestOsClipSeqGuard::set(Some(800));
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        {
            let sh = &mut app.wb.sheets[0];
            sh.cols.set(0, 145.0);
            sh.set(0, 0, Cell { value: Value::Number(11.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(22.0), formula: Some("=A1*2".into()) });
            sh.set(1024, 0, Cell { value: Value::Text("tail".into()), formula: None });
            sh.cf.dxfs.push(sheetcore::cf::Dxf {
                bold: true,
                ..Default::default()
            });
            sh.cf.blocks.push(sheetcore::cf::CfBlock {
                ranges: vec![(0, 0, 5, 0)],
                rules: vec![sheetcore::cf::CfRule {
                    kind: sheetcore::cf::CfKind::Dup { unique: false, dxf: 0 },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            sh.dv.push(sheetcore::dv::DataValidation {
                ranges: vec![(0, 0, 5, 0)],
                kind: sheetcore::dv::DvKind::List,
                f1: r#""Yes,No""#.into(),
                ..Default::default()
            });
            sh.notes.insert(
                sheetcore::CellRef::new(0, 0),
                sheetcore::notes::Note {
                    r: 0,
                    c: 0,
                    text: "delayed-note".into(),
                    author: String::new(),
                },
            );
        }

        app.sel = (0, 0);
        app.sel_end = (1024, 0);
        app.clip_copy(false, &ctx);
        assert_eq!(app.deferred_clip_current(), Some(true));
        assert_eq!(app.clipboard.clip_seq, None);

        // Simulate WM_RENDERFORMAT sequence increment with a stale pinned clip_seq.
        app.clipboard.clip_seq = Some(800);
        seq_guard.update(Some(802));

        // 1) Normal paste preserves CF, DV, note, and formula.
        app.sel = (0, 2); // C1
        app.sel_end = (0, 2);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheet(0).formula_of(1, 2), Some("=C1*2"));
        assert!(app.wb.sheet(0).cf.blocks.iter().any(|b| b.ranges.contains(&(0, 2, 5, 2))));
        assert!(app.wb.sheet(0).dv.iter().any(|r| r.ranges.contains(&(0, 2, 5, 2))));
        assert_eq!(
            app.wb.sheet(0).notes.get(&sheetcore::CellRef::new(0, 2)).map(|n| n.text.as_str()),
            Some("delayed-note")
        );

        // 2) Paste Special -> Column Widths (ps_kind = 5) still sees internal clip.
        app.sel = (0, 4); // E1
        app.sel_end = (0, 4);
        app.dialogs.cell_sheet.ps_kind = 5;
        app.paste_special_apply(&ctx);
        assert!(
            (app.wb.sheet(0).cols.size(4) - 145.0).abs() < 0.01,
            "Paste Special Widths must work on delayed clip after seq increment; status={}",
            app.status
        );

        // 3) Paste Values Visible still uses internal delayed clip under bumped OS sequence.
        app.sel = (0, 6); // G1
        app.sel_end = (1024, 6);
        app.paste_values_visible(&ctx);
        assert_eq!(app.wb.sheet(0).value(0, 6), Value::Number(11.0), "status={}", app.status);
        assert_eq!(app.wb.sheet(0).value(1, 6), Value::Number(22.0));
        assert!(app.wb.sheet(0).formula_of(1, 6).is_none());

        // 4) Full-column delayed copy keeps head_clip_insert_kind(true) available after seq bump.
        app.sel = (0, 0);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        app.clip_copy(false, &ctx);
        app.clipboard.clip_seq = Some(802);
        seq_guard.update(Some(805));
        assert_eq!(
            app.head_clip_insert_kind(true),
            Some(crate::ctx_menu_ops::HeadClipInsertKind::CopiedCols(1))
        );

        // 5) Genuine external overwrite flips deferred_clip_current() to Some(false) and takes over.
        set_test_clipboard("external-val");
        assert_eq!(app.deferred_clip_current(), Some(false));
        assert!(app.internal_clip_for(Some("external-val"), false).is_none());
        assert_eq!(app.head_clip_insert_kind(true), None);
        app.sel = (0, 8); // I1
        app.sel_end = (0, 8);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheet(0).value(0, 8), Value::Text("external-val".into()));
    }
}
