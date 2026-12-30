//! 按列带批量删除多段单元格，下方单元格上移。
//!
//! 典型入口是“筛选 → 定位可见单元格 → 删除 → 下方单元格上移”。选区常有成千上万段，
//! 逐段执行 `CellShift` 会反复搬动同一批数据。这里把每个列带的全部区间合成一张行映射，
//! 单元格、样式、公式和绑定各只处理一遍。

use serde::{Deserialize, Serialize};

use crate::cells::Shift;
use crate::model::{Sheet, Workbook};
use crate::participant::{CoordParticipant, norm_rect, point_in_rect, rects_intersect};
use crate::refs::Axis;
use crate::structural::{CellShift, CellShiftConflict, RowDeleteMap};
use crate::sync::InsertRowRuns;
use crate::transform::CoordTransform;

type Rect = (u32, u32, u32, u32);

/// 一个列带 `[cols.0..=cols.1]` 内要删除的闭区间行。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandRowIntervals {
    pub cols: (u32, u32),
    pub rows: Vec<(u32, u32)>,
}

impl BandRowIntervals {
    /// 把任意（可重叠）选区矩形整理成互不相交的列带，区间完全相同的相邻列带合并。
    pub fn from_rects(rects: &[Rect]) -> Vec<Self> {
        let mut edges: Vec<u32> = rects
            .iter()
            .flat_map(|&r| [r.1.min(r.3), r.1.max(r.3) + 1])
            .collect();
        edges.sort_unstable();
        edges.dedup();
        let mut rows_by_band: Vec<Vec<(u32, u32)>> = vec![Vec::new(); edges.len()];
        for &rect in rects {
            let (r1, c1, r2, c2) = norm_rect(rect);
            let first = edges.partition_point(|&e| e < c1);
            let end = edges.partition_point(|&e| e <= c2);
            for rows in &mut rows_by_band[first..end] {
                rows.push((r1, r2));
            }
        }
        let mut bands: Vec<Self> = Vec::new();
        for (pair, raw) in edges.windows(2).zip(&rows_by_band) {
            let cols = (pair[0], pair[1] - 1);
            let Some(map) = RowDeleteMap::from_intervals(raw) else {
                continue;
            };
            match bands.last_mut() {
                Some(last) if last.cols.1 + 1 == cols.0 && last.rows == map.intervals => {
                    last.cols.1 = cols.1;
                }
                _ => bands.push(Self { cols, rows: map.intervals }),
            }
        }
        bands
    }

    pub fn first_row(&self) -> u32 {
        self.rows.first().map_or(0, |r| r.0)
    }

    fn cell_count(&self) -> u64 {
        let rows: u64 = self.rows.iter().map(|&(lo, hi)| u64::from(hi - lo) + 1).sum();
        rows * (u64::from(self.cols.1 - self.cols.0) + 1)
    }
}

/// 各列带实际删除的单元格总数。
pub fn deleted_cell_count(bands: &[BandRowIntervals]) -> u64 {
    bands.iter().map(BandRowIntervals::cell_count).sum()
}

/// 覆盖全部列带和删除起点的单次位移，供撤销快照判断哪些外部引用会受影响。
pub(crate) fn summary_shift(bands: &[BandRowIntervals]) -> Option<CellShift> {
    let top = bands.iter().map(BandRowIntervals::first_row).min()?;
    let bottom = bands.iter().filter_map(|b| b.rows.last()).map(|r| r.1).max()?;
    let left = bands.iter().map(|b| b.cols.0).min()?;
    let right = bands.iter().map(|b| b.cols.1).max()?;
    Some(CellShift::new((top, left, bottom, right), Shift::Vertical, false))
}

/// 列带内行号的保序换算：删掉若干段，或者把同样的空行插回原位。
#[derive(Clone, Debug)]
enum RowRuns {
    Delete(RowDeleteMap),
    Restore(InsertRowRuns),
}

/// 列带内的行映射，以及它对跨列矩形的影响规则。
#[derive(Clone, Debug)]
pub(crate) struct BandMap {
    cols: (u32, u32),
    rows: RowRuns,
}

impl BandMap {
    /// `forward` 为假时得到删除的逆映射，行号从删除后换回删除前。
    pub(crate) fn new(band: &BandRowIntervals, forward: bool) -> Option<Self> {
        let del = RowDeleteMap::from_intervals(&band.rows)?;
        let rows = if forward {
            RowRuns::Delete(del.with_band(band.cols))
        } else {
            RowRuns::Restore(InsertRowRuns::undoing(&del, band.cols)?)
        };
        Some(Self { cols: band.cols, rows })
    }

    pub(crate) fn cols(&self) -> (u32, u32) {
        self.cols
    }

    /// Sorted old rows where the row mapping changes.
    fn cuts(&self) -> Vec<u32> {
        match &self.rows {
            RowRuns::Delete(del) => del.intervals.iter().flat_map(|&(lo, hi)| [lo, hi + 1]).collect(),
            RowRuns::Restore(ins) => ins.cuts(),
        }
    }

    pub(crate) fn min_row(&self) -> u32 {
        match &self.rows {
            RowRuns::Delete(del) => del.min_at(),
            RowRuns::Restore(ins) => ins.min_at(),
        }
    }

    pub(crate) fn map_row(&self, row: u32) -> Option<u32> {
        match &self.rows {
            RowRuns::Delete(del) => del.map(row),
            RowRuns::Restore(ins) => ins.fwd_row(row),
        }
    }

    pub(crate) fn map_rows(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        match &self.rows {
            RowRuns::Delete(del) => del.map_range(lo, hi),
            RowRuns::Restore(ins) => ins.map_range(lo, hi),
        }
    }

    /// 单元格的新位置。列带以外的单元格不动，被删的单元格返回 `None`。
    pub(crate) fn map_coord(&self, row: u32, col: u32) -> Option<(u32, u32)> {
        if col < self.cols.0 || self.cols.1 < col {
            return Some((row, col));
        }
        self.map_row(row).map(|r| (r, col))
    }

    pub(crate) fn inv_coord(&self, row: u32, col: u32) -> Option<(u32, u32)> {
        if col < self.cols.0 || self.cols.1 < col {
            return Some((row, col));
        }
        let row = match &self.rows {
            RowRuns::Delete(del) => del.inverse_map(row),
            RowRuns::Restore(ins) => ins.inv_row(row),
        };
        row.map(|r| (r, col))
    }

    /// 合并区域的新位置。校验保证落在列带内的合并要么整块移动、要么整块删除。
    pub(crate) fn map_merge(&self, rect: Rect) -> Option<Rect> {
        if rect.0 < self.min_row() || !self.covers_cols(rect) {
            return Some(rect);
        }
        self.map_rect(rect)
    }

    /// 连续的行段逐段换算。插回空行会把一段拆成几段，新插入的行不算在内。
    fn push_moved_rows(&self, lo: u32, hi: u32, out: &mut Vec<(u32, u32)>) {
        match &self.rows {
            RowRuns::Delete(del) => out.extend(del.map_range(lo, hi)),
            RowRuns::Restore(ins) => ins.push_moved_spans(lo, hi, out),
        }
    }

    pub(crate) fn rewrite_formula(
        &self,
        text: &str,
        own: &str,
        target: &str,
        biff8: bool,
    ) -> Option<String> {
        match &self.rows {
            RowRuns::Delete(del) => {
                let next = del.rewrite_formula_for_source(text, own, target, biff8);
                (next != text).then_some(next)
            }
            RowRuns::Restore(ins) => ins.rewrite_formula_for_source(text, own, target, biff8),
        }
    }

    /// 改写一张表的单元格公式。`foreign` 在公式不属于目标表时给出目标表名，供预筛选。
    pub(crate) fn rewrite_cell_formulas(
        &self,
        sheet: &mut Sheet,
        foreign: Option<&str>,
        target: &str,
        biff8: bool,
    ) {
        let own = sheet.name.clone();
        let one = |old: &str| self.rewrite_formula(old, &own, target, biff8).map(Into::into);
        let changed = match &self.rows {
            RowRuns::Delete(del) => sheet.cells_mut().rewrite_formulas_delete_intervals(
                foreign,
                &own,
                target,
                &del.intervals,
                &del.prefix_deleted,
                del.band,
                biff8,
                one,
            ),
            RowRuns::Restore(_) => sheet.cells_mut().rewrite_formulas_parallel(foreign, one),
        };
        sheet.edited |= changed;
    }

    /// 逐步改写内部跳转地址时用的 `(起始行, 行数)`，按从下到上的顺序执行。
    fn link_steps(&self, location: &str) -> Vec<CellShift> {
        let (steps, insert) = match &self.rows {
            RowRuns::Delete(del) => (del.coalesced_steps_for_texts([location]), false),
            RowRuns::Restore(ins) => (ins.coalesced_steps_for(location), true),
        };
        let rect = |at: u32, n: u32| (at, self.cols.0, at + n - 1, self.cols.1);
        steps
            .iter()
            .rev()
            .map(|&(at, n)| CellShift::new(rect(at, n), Shift::Vertical, insert))
            .collect()
    }

    fn ray(&self) -> Rect {
        (self.min_row(), self.cols.0, crate::sync::MAX_ROWS - 1, self.cols.1)
    }

    fn covers_cols(&self, rect: Rect) -> bool {
        self.cols.0 <= rect.1 && rect.3 <= self.cols.1
    }

    /// 矩形整块在列带内，且行要么全删、要么一行不多不少地移动。
    fn moves_whole(&self, rect: Rect) -> bool {
        self.covers_cols(rect)
            && match &self.rows {
                RowRuns::Delete(del) => !del.partially_slices_span(rect.0, rect.2),
                RowRuns::Restore(ins) => ins
                    .map_range(rect.0, rect.2)
                    .is_some_and(|(lo, hi)| hi - lo == rect.2 - rect.0),
            }
    }

    fn map_rect(&self, rect: Rect) -> Option<Rect> {
        let (lo, hi) = self.map_rows(rect.0, rect.2)?;
        Some((lo, rect.1, hi, rect.3))
    }

    /// 透视表数据源随整宽删除收缩。只删部分列时，数据源地址与公式区域引用一样保持不变。
    fn map_source(&self, rect: Rect) -> Rect {
        let whole_axis = rect.0 == 0 && rect.2 == crate::sync::MAX_ROWS - 1;
        if whole_axis || !self.covers_cols(rect) {
            return rect;
        }
        self.map_rect(rect).unwrap_or(rect)
    }
}

/// 透视表报表区连同其筛选按钮所在行。
fn pivot_footprint(p: &crate::pivot_engine::PivotTableModel) -> Rect {
    let mut rect = norm_rect(p.rect);
    let mut include = |r: u32, c: u32| {
        rect = (rect.0.min(r), rect.1.min(c), rect.2.max(r), rect.3.max(c));
    };
    include(p.anchor.0, p.anchor.1);
    for b in &p.last_meta.filter_buttons {
        include(b.row, b.col);
    }
    rect
}

fn is_pivot_source(p: &crate::pivot_engine::PivotTableModel, sheet: &Sheet) -> bool {
    p.source_sheet_id == Some(sheet.identity) || p.source_sheet.eq_ignore_ascii_case(&sheet.name)
}

/// 筛选隐藏行是否应随数据上移，返回需要换算的行范围。
fn hidden_rows_to_move(sheet: &Sheet, map: &BandMap) -> Option<(u32, u32)> {
    if let Some(filter) = sheet.ordinary_filter() {
        let range = norm_rect(filter.range);
        return (rects_intersect(range, map.ray()) && map.covers_cols(range))
            .then_some((range.0, range.2));
    }
    // 就地高级筛选没有保存范围。列带外还有内容时，隐藏行仍由那些内容决定，保持原位。
    let last = sheet.hidden_rows.intervals().last()?.1;
    let top = map.min_row();
    let outside = [
        map.cols.0.checked_sub(1).map(|c| (top, 0, last, c)),
        Some((top, map.cols.1 + 1, last, crate::sync::MAX_COLS - 1)),
    ];
    (top <= last
        && !outside
            .into_iter()
            .flatten()
            .any(|r| r.1 <= r.3 && sheet.iter_rect_views(r).next().is_some()))
    .then_some((top, last))
}

fn preflight_band(wb: &Workbook, sheet_idx: usize, map: &BandMap) -> Result<(), CellShiftConflict> {
    let sheet = &wb.sheets[sheet_idx];
    let ray = map.ray();

    for &raw in sheet.merges.iter() {
        let m = norm_rect(raw);
        if rects_intersect(m, ray) && !map.moves_whole(m) {
            return Err(CellShiftConflict::PartialMerge);
        }
    }

    // 这些对象只看是否碰到受影响的列带，沿用单次位移的判断。
    let restoring = matches!(map.rows, RowRuns::Restore(_));
    let probe = CellShift::new((ray.0, ray.1, ray.0, ray.3), Shift::Vertical, restoring);
    let probe = CoordTransform::from_cell_shift(sheet_idx, &probe);
    CoordParticipant::Tables.preflight(wb, &probe)?;
    CoordParticipant::ArraysAndSpills.preflight(wb, &probe)?;
    CoordParticipant::ScenariosAndProtectedRanges.preflight(wb, &probe)?;

    // 数据源重叠不是拒绝理由，只有报表区会被切开时才不能移动。
    let splits_report = wb.pivots.iter().any(|p| {
        let rect = pivot_footprint(p);
        p.target_sheet == sheet_idx && rects_intersect(rect, ray) && !map.moves_whole(rect)
    });
    // 外部透视表的位置只能随整行整列日志改写，列带移动无法写回。
    let moves_external = wb
        .external_pivots
        .iter()
        .any(|p| p.sheet_id == sheet.identity && rects_intersect(norm_rect(p.rect), ray));
    if splits_report || moves_external {
        return Err(CellShiftConflict::Pivot);
    }
// Whole-column and auto-expanding sources deliberately keep their addresses.
// A fixed source must retain at least one of the records it identified.
if !restoring && wb.pivots.iter().any(|p| {
    if !is_pivot_source(p, sheet) || p.options.auto_expand_source { return false; }
    let source = norm_rect(p.spec.source);
    let deleting_report = p.target_sheet == sheet_idx && map.covers_cols(norm_rect(p.rect))
        && map.map_rect(norm_rect(p.rect)).is_none();
    !deleting_report && map.covers_cols(source)
        && (source.0, source.2) != (0, crate::sync::MAX_ROWS - 1)
        && map.map_rect(source).is_none()
}) {
    return Err(CellShiftConflict::PivotSourceRemoved);
}

    // 只删部分列时标题行必须留在原处，否则筛选按钮会与列标题错位。
    let breaks_filter = sheet.filters().any(|f| {
        let range = norm_rect(f.range);
        rects_intersect(range, ray) && !map.covers_cols(range) && ray.0 <= range.0
    });
    if breaks_filter {
        return Err(CellShiftConflict::AutoFilter);
    }

    for (&(r, c), link) in sheet.hyperlinks.iter() {
        let rect = (r, c, r.saturating_add(link.span.0), c.saturating_add(link.span.1));
        if link.span != (0, 0) && rects_intersect(rect, ray) && !map.moves_whole(rect) {
            return Err(CellShiftConflict::PartialHyperlink);
        }
    }

    for (si, sh) in wb.sheets.iter().enumerate() {
        for sp in &sh.sparklines {
            let dropped =
                si == sheet_idx && point_in_rect((sp.r, sp.c), ray) && map.map_row(sp.r).is_none();
            let rect = norm_rect(sp.rect);
            if dropped
                || !sparkline_reads(sp, si == sheet_idx, &sheet.name)
                || !rects_intersect(rect, ray)
            {
                continue;
            }
            let survives = map
                .map_rect(rect)
                .is_some_and(|next| next == rect || map.covers_cols(rect));
            if !survives {
                return Err(CellShiftConflict::Sparkline);
            }
        }
    }
    Ok(())
}

fn sparkline_reads(sp: &crate::sparkline::Sparkline, on_target: bool, target: &str) -> bool {
    match sp.source_sheet.as_deref() {
        Some(name) => name.eq_ignore_ascii_case(target),
        None => on_target,
    }
}

/// 校验全部列带。列带互不相交，彼此的坐标变化互不影响，可以分别判断。
pub fn preflight(
    wb: &Workbook,
    sheet_idx: usize,
    bands: &[BandRowIntervals],
) -> Result<(), CellShiftConflict> {
    let in_grid = |b: &BandRowIntervals| {
        b.cols.0 <= b.cols.1
            && b.cols.1 < crate::sync::MAX_COLS
            && !b.rows.is_empty()
            && b.rows.iter().all(|&(lo, hi)| lo <= hi && hi < crate::sync::MAX_ROWS)
    };
    let disjoint = bands.windows(2).all(|w| w[0].cols.1 < w[1].cols.0);
    if wb.sheets.get(sheet_idx).is_none() || bands.is_empty() || !disjoint || !bands.iter().all(in_grid) {
        return Err(CellShiftConflict::InvalidTarget);
    }
    preflight_maps(wb, sheet_idx, bands, true)
}

/// 校验能否把删掉的行插回原位。删除之后新增的对象若会被切开，或末尾放不下，就不能撤销。
pub(crate) fn preflight_restore(
    wb: &Workbook,
    sheet_idx: usize,
    bands: &[BandRowIntervals],
) -> Result<(), CellShiftConflict> {
    wb.sheets.get(sheet_idx).ok_or(CellShiftConflict::InvalidTarget)?;
    preflight_maps(wb, sheet_idx, bands, false)
}

fn preflight_maps(
    wb: &Workbook,
    sheet_idx: usize,
    bands: &[BandRowIntervals],
    forward: bool,
) -> Result<(), CellShiftConflict> {
    let sheet = &wb.sheets[sheet_idx];
    let has_rules = !sheet.cf.blocks.is_empty() || !sheet.dv.is_empty();
    // Successive disjoint bands may still read one another's shifted cells.
    let mut staged = (has_rules && bands.len() > 1).then(|| {
        let mut preview = Sheet::new(&sheet.name);
        preview.cf.blocks.clone_from(&sheet.cf.blocks);
        preview.dv.clone_from(&sheet.dv);
        preview
    });
    for (i, band) in bands.iter().enumerate() {
        let Some(map) = BandMap::new(band, forward) else { continue };
        if !forward {
            let removed: u32 = band.rows.iter().map(|&(lo, hi)| hi - lo + 1).sum();
            if crate::cells::restore_band_overflows(sheet, map.ray(), removed, &band.rows) {
                return Err(CellShiftConflict::Overflow);
            }
        }
        preflight_band(wb, sheet_idx, &map)?;
        if !has_rules { continue; }
        let rules = crate::band_rules::BandMove {
            axis: Axis::Row,
            band: map.cols,
            cuts: map.cuts(),
            map: &|row| map.map_row(row),
            rewrite: &|text| map.rewrite_formula(text, &sheet.name, &sheet.name, false).unwrap_or_else(|| text.into()),
        };
        rules.preflight(staged.as_ref().unwrap_or(sheet))?;
        if let Some(preview) = &mut staged && i + 1 < bands.len() {
            rules.apply(preview);
        }
    }
    Ok(())
}

/// 执行删除。调用方须先通过 [`preflight`]。
pub(crate) fn apply(wb: &mut Workbook, sheet_idx: usize, bands: &[BandRowIntervals]) {
    run(wb, sheet_idx, bands, true);
}

/// 把删掉的行按空行插回，其余内容回到删除前的位置。被删的内容由调用方另行写回。
pub(crate) fn restore_blank(wb: &mut Workbook, sheet_idx: usize, bands: &[BandRowIntervals]) {
    run(wb, sheet_idx, bands, false);
}

fn run(wb: &mut Workbook, sheet_idx: usize, bands: &[BandRowIntervals], forward: bool) {
    let had_adv = wb.has_in_place_advanced_filter(sheet_idx);
    for map in bands.iter().filter_map(|b| BandMap::new(b, forward)) {
        move_target_sheet(&mut wb.sheets[sheet_idx], &map);
        rewrite_references(wb, sheet_idx, &map);
        move_pivots(wb, sheet_idx, &map);
    }
    wb.bump_coord_epoch();
    if !had_adv {
        wb.refresh_table_filter_rows_unchecked(sheet_idx);
    }
}

fn move_target_sheet(sheet: &mut Sheet, map: &BandMap) {
    let hidden_span = hidden_rows_to_move(sheet, map);
    crate::cells::move_band_rows(sheet, map);

    if let Some((top, bottom)) = hidden_span {
        let mut next = Vec::with_capacity(sheet.hidden_rows.intervals().len());
        for &(lo, hi) in sheet.hidden_rows.intervals() {
            if lo < top {
                next.push((lo, hi.min(top - 1)));
            }
            if hi > bottom {
                next.push((lo.max(bottom + 1), hi));
            }
            let (lo, hi) = (lo.max(top), hi.min(bottom));
            if lo <= hi {
                map.push_moved_rows(lo, hi, &mut next);
            }
        }
        let next = crate::layout::HiddenIndices::from_intervals(next);
        if next != sheet.hidden_rows {
            sheet.hidden_rows = next;
            sheet.filter_dirty = true;
            sheet.layout_dirty = true;
        }
    }
    if let Some(range) = sheet.filter.as_ref().map(|f| norm_rect(f.range))
        && rects_intersect(range, map.ray())
        && map.covers_cols(range)
    {
        let header_kept = map.map_row(range.0).is_some();
        match map.map_rect(range).filter(|_| header_kept) {
            Some(next) if next == range => {}
            Some(next) => {
                if let Some(f) = sheet.filter.as_mut() {
                    f.range = next;
                }
                sheet.filter_dirty = true;
            }
            // 标题行被删后筛选不再成立，与删除整行一致：取消筛选并显示剩余行。
            None => {
                sheet.filter = None;
                sheet.hidden_rows.clear();
                sheet.filter_dirty = true;
                sheet.layout_dirty = true;
            }
        }
    }
    sheet.coordinates_shifted();
}

fn rewrite_references(wb: &mut Workbook, sheet_idx: usize, map: &BandMap) {
    let target = wb.sheets[sheet_idx].name.clone();
    let biff8 = wb.biff8_source.is_some();
    for (si, sheet) in wb.sheets.iter_mut().enumerate() {
        let own = sheet.name.clone();
        let foreign = (si != sheet_idx).then_some(target.as_str());
        map.rewrite_cell_formulas(sheet, foreign, &target, biff8);

        let rewrite = |text: &str| {
            map.rewrite_formula(text, &own, &target, false).unwrap_or_else(|| text.to_string())
        };
        for table in &mut sheet.tables {
            for formula in table.calculated_columns.values_mut() {
                let next = rewrite(formula);
                if *formula != next {
                    *formula = next;
                    sheet.tables_dirty = true;
                }
            }
        }
        if si == sheet_idx {
            crate::band_rules::BandMove {
                axis: Axis::Row,
                band: map.cols,
                cuts: map.cuts(),
                map: &|row| map.map_row(row),
                rewrite: &rewrite,
            }
            .apply(sheet);
        } else {
            for rule in sheet.cf.blocks.iter_mut().flat_map(|b| b.rules.iter_mut()) {
                sheet.cf_dirty |= rule.kind.rewrite_formulas(&rewrite);
            }
            for dv in sheet.dv.iter_mut() {
                let inline_list = dv.kind == crate::dv::DvKind::List
                    && crate::dv::inline_list_literal(&dv.f1).is_some();
                let f1 = if inline_list { dv.f1.clone() } else { rewrite(&dv.f1) };
                let f2 = rewrite(&dv.f2);
                sheet.dv_dirty |= dv.f1 != f1 || dv.f2 != f2;
                (dv.f1, dv.f2) = (f1, f2);
            }
        }
        for chart in sheet.charts.iter_mut() {
            let old_cat = chart.point_index_ref();
            sheet.charts_dirty |= chart.rewrite_refs_with(&rewrite);
            if old_cat.is_some() {
                sheet.charts_dirty |=
                    chart.remap_point_indices_with(old_cat.as_ref(), &target, &own, |r, c| {
                        map.map_coord(r, c)
                    });
            }
        }
        for tb in sheet.textboxes.iter_mut() {
            if tb.rewrite_textlink(&rewrite) {
                sheet.textboxes_dirty = true;
            }
        }
        for sp in sheet.sparklines.iter_mut() {
            let rect = norm_rect(sp.rect);
            if sparkline_reads(sp, si == sheet_idx, &target)
                && rects_intersect(rect, map.ray())
                && map.covers_cols(rect)
                && let Some(next) = map.map_rect(rect)
                && next != rect
            {
                sp.rect = next;
                sheet.sparklines_dirty = true;
            }
        }
    }
    rewrite_link_locations(&mut wb.sheets[sheet_idx], &target, true, map);
    for (si, sheet) in wb.sheets.iter_mut().enumerate() {
        if si != sheet_idx {
            rewrite_link_locations(sheet, &target, false, map);
        }
    }
    crate::external::remap_sources(wb, sheet_idx, Axis::Row, Some(map.cols), |lo, hi| {
        map.map_rows(lo, hi)
    });
    for (_, scope, text) in wb.names.iter_mut() {
        let own = scope.and_then(|i| wb.sheets.get(i)).map_or("", |s| s.name.as_str());
        if let Some(next) = map.rewrite_formula(text, own, &target, false) {
            *text = next;
            wb.names_dirty = true;
        }
    }
}

/// 内部超链接的跳转位置：本表改写含无限定引用，跨表仅改写指向 `target_sheet` 的限定引用。
fn rewrite_link_locations(
    sheet: &mut Sheet,
    target_sheet: &str,
    allow_unqualified: bool,
    map: &BandMap,
) {
    let updates: Vec<((u32, u32), String)> = sheet
        .hyperlinks
        .iter()
        .filter(|(_, link)| !link.external && link.target.is_empty() && !link.location.is_empty())
        .filter_map(|(&pos, link)| {
            let mut next = link.location.clone();
            for step in map.link_steps(&link.location) {
                let step = CoordTransform::from_cell_shift(0, &step);
                if let Some(moved) = crate::transform::rewrite_internal_link_location_for_target(
                    &next,
                    target_sheet,
                    allow_unqualified,
                    &step,
                ) {
                    next = moved;
                }
            }
            (next != link.location).then_some((pos, next))
        })
        .collect();
    sheet.hyperlinks_dirty |= !updates.is_empty();
    for (pos, next) in updates {
        if let Some(link) = sheet.hyperlinks.get_mut(&pos) {
            link.location = next;
        }
    }
}

fn move_pivots(wb: &mut Workbook, sheet_idx: usize, map: &BandMap) {
    let sheet = &wb.sheets[sheet_idx];
    let removed_parts = &mut wb.pivots_removed_parts;
    wb.pivots.retain_mut(|p| {
        if is_pivot_source(p, sheet) {
            let next = map.map_source(norm_rect(p.spec.source));
            if next != p.spec.source {
                p.spec.source = next;
                p.modified = true;
            }
        }
        let rect = norm_rect(p.rect);
        if p.target_sheet != sheet_idx || !rects_intersect(pivot_footprint(p), map.ray()) {
            return true;
        }
        let Some(next) = map.map_rect(rect) else {
            // 报表区被整块删除，与删除整行一致：一并移除透视表定义。
            removed_parts.extend(p.imported_part.take());
            return false;
        };
        if next != p.rect {
            p.rect = next;
            p.anchor = (next.0, next.1);
            p.last_meta.rect = next;
            p.last_meta.anchor = p.anchor;
            for b in &mut p.last_meta.filter_buttons {
                b.row = map.map_row(b.row).unwrap_or(b.row);
            }
            for b in &mut p.last_meta.collapse_buttons {
                b.row = map.map_row(b.row).unwrap_or(b.row);
            }
            p.modified = true;
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell as Counter;

    #[test]
    fn m309_restore_checks_the_actual_predecessor_when_a_deleted_interval_contains_the_last_row() {
        let end = crate::sync::MAX_ROWS - 1;
        let bands = BandRowIntervals::from_rects(&[(1, 0, 1, 0), (end, 0, end, 0)]);
        for matching in [false, true] {
            let mut w = Workbook::new_blank();
            let bold = w.styles.intern(crate::style::CellStyle { bold: true, ..Default::default() });
            // At end-1, the inverse of deleting row 2 and the LAST row shifts
            // only one place. Looking back two rows would produce the wrong answer.
            w.sheets[0].set_style(end - 1, 0, bold);
            w.sheets[0].set_style(if matching { end - 2 } else { end - 3 }, 0, bold);
            w.sheets[0].set_style(end, 1, bold);
            let before = w.sheet(0).coordinate_revision();
            let judged = preflight_restore(&w, 0, &bands);
            assert_eq!(w.sheet(0).coordinate_revision(), before);
            assert_eq!(w.sheet(0).style_of(end - 1, 0), bold);
            if matching {
                judged.unwrap();
                restore_blank(&mut w, 0, &bands);
                assert_eq!(w.sheet(0).style_of(end - 1, 0), bold);
                assert_eq!(w.sheet(0).style_of(end, 1), bold);
            } else {
                assert!(matches!(judged, Err(CellShiftConflict::Overflow)));
            }
        }
    }

    /// 搬动工作量只随受影响的分页增长，与选区段数无关。逐段搬动会让计数放大数百倍。
    #[test]
    fn many_blocks_move_in_a_single_page_pass() {
        const ROWS: u32 = 4096;
        const COLS: u32 = 8;
        let mut sheet = Sheet::new("S");
        for r in 0..ROWS {
            for c in 0..COLS {
                let value = crate::model::Value::Number(f64::from(r * COLS + c));
                sheet.set(r, c, crate::model::Cell { value, formula: None });
            }
        }
        let visits = |rows: &[(u32, u32)]| {
            let map = RowDeleteMap::from_intervals(rows).unwrap();
            let mut store = sheet.cells().clone();
            let calls = Counter::new(0u32);
            let count = |r| {
                calls.set(calls.get() + 1);
                map.map(r)
            };
            store.remap_col_band_rows(0, COLS - 1, map.min_at(), count, &mut Default::default());
            assert_eq!(store.len(), ((ROWS - rows.iter().map(|&(lo, hi)| hi - lo + 1).sum::<u32>()) * COLS) as usize);
            calls.get()
        };
        let every_other: Vec<(u32, u32)> = (0..ROWS / 2).map(|i| (i * 2 + 1, i * 2 + 1)).collect();
        let pages = ROWS / 256;
        for rows in [vec![(1, 1)], every_other] {
            let calls = visits(&rows);
            assert!(calls <= ROWS + 4 * pages * COLS, "{} 段共换算 {calls} 次行号", rows.len());
        }
    }

    #[test]
    fn ocr_h7_band_delete_shifts_cf_dv_ranges_and_rebases_formulas() {
        use crate::cf::{CfBlock, CfKind, CfRule};
        use crate::dv::{DataValidation, DvKind};

        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            // A1:A5 inside band col A with both in-band `$A$4` and out-of-band `$B$4`
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 4, 0)],
                rules: vec![CfRule {
                    kind: CfKind::Expr { formula: "=A1+$A$4>$B$4".into(), dxf: 0 },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            // A1:B5 spanning band col A into col B
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 4, 1)],
                rules: vec![CfRule {
                    kind: CfKind::Expr { formula: "=A1>0".into(), dxf: 0 },
                    stop: false,
                    priority: 2,
                }],
                pivot: false,
            });
            sh.dv.push(DataValidation {
                ranges: vec![(0, 0, 4, 0)],
                kind: DvKind::Custom,
                f1: "=A1>$A$4".into(),
                ..Default::default()
            });
        }
        let bands = vec![BandRowIntervals {
            cols: (0, 0),
            rows: vec![(0, 0), (2, 2)],
        }];
        apply(&mut wb, 0, &bands);
        let sh = wb.sheet(0);
        assert_eq!(sh.cf.blocks[0].ranges, vec![(0, 0, 2, 0)]);
        assert_eq!(
            sh.cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A1+$A$2>$B$4".into(), dxf: 0 }
        );
        assert_eq!(sh.cf.blocks[1].ranges, vec![(0, 0, 2, 0), (0, 1, 4, 1)]);
        assert_eq!(
            sh.cf.blocks[1].rules[0].kind,
            CfKind::Expr { formula: "=A1>0".into(), dxf: 0 }
        );
        assert_eq!(sh.dv[0].ranges, vec![(0, 0, 2, 0)]);
        assert_eq!(sh.dv[0].f1, "=A1>$A$2");
    }

    #[test]
    fn ocr_m5_band_delete_chart_hidden_categories_respects_column_band() {
        use crate::charts::{Chart, Series};

        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).charts.push(Chart {
            source_range: "Sheet1!$D$1:$E$5".into(),
            series: vec![Series {
                cat_ref: "Sheet1!$D$1:$D$5".into(),
                val_ref: "Sheet1!$E$1:$E$5".into(),
                ..Default::default()
            }],
            hidden_categories: vec![1, 3],
            ..Default::default()
        });

        // Band-deleting rows 1..=2 in Col A must NOT disturb Col D's hidden_categories!
        apply(
            &mut wb,
            0,
            &[BandRowIntervals {
                cols: (0, 0),
                rows: vec![(0, 1)],
            }],
        );
        assert_eq!(wb.sheet(0).charts[0].hidden_categories, vec![1, 3]);

        // Band-deleting rows 1..=2 in Col D drops deleted index 1 and shifts index 3 -> 1.
        apply(
            &mut wb,
            0,
            &[BandRowIntervals {
                cols: (3, 3),
                rows: vec![(0, 1)],
            }],
        );
        assert_eq!(wb.sheet(0).charts[0].hidden_categories, vec![1]);
    }

    #[test]
    fn m5_band_delete_rewrites_foreign_sheet_internal_hyperlinks() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(crate::model::Sheet::new("Index"));
        wb.sheets[1].hyperlinks.insert(
            (0, 0),
            crate::hyperlinks::Hyperlink {
                location: "#Data!A4:A6".into(),
                ..Default::default()
            },
        );
        wb.sheets[1].hyperlinks.insert(
            (1, 0),
            crate::hyperlinks::Hyperlink {
                location: "#Data!B4".into(),
                ..Default::default()
            },
        );

        apply(
            &mut wb,
            0,
            &[BandRowIntervals {
                cols: (0, 0),
                rows: vec![(0, 1)],
            }],
        );
        assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "#Data!A2:A4");
        assert_eq!(wb.sheets[1].hyperlinks[&(1, 0)].location, "#Data!B4");
        assert!(wb.sheets[1].hyperlinks_dirty);
    }
}

#[cfg(test)]
mod m3x_e_splitrules {

    use super::*;

    #[test]
    fn m3x406_shifted_rule_slices_follow_the_formula_per_row_across_the_threshold() {
        use crate::cf::{CfBlock, CfKind, CfRule};
        use crate::dv::{DataValidation, DvKind};
        for (many, k) in [(false, 16u32), (false, 17), (false, 18), (true, 125), (true, 129)] {
            let mut wb = Workbook::new_blank();
            let sh = wb.sheet_mut(0);
            let last = if many { 299 } else { 39 };
            let target = if many { 3 } else { 1 };
            let formula = if many { "=$A1>0" } else { "=SUM(A1:A20)>0" };
            let region = (0, 1, last, 1);
            sh.cf.dxfs.push(Default::default());
            sh.cf.blocks.push(CfBlock {
                ranges: vec![region],
                rules: vec![CfRule {
                    kind: CfKind::Expr { formula: formula.into(), dxf: 0 },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            sh.dv.push(DataValidation {
                ranges: vec![region],
                kind: DvKind::Custom,
                f1: formula.into(),
                ..Default::default()
            });
            let positive = if many { 7 } else { 4 + k };
            for r in 0..=last {
                sh.set(
                    r,
                    0,
                    crate::Cell {
                        value: crate::Value::Number(if r == positive { 1.0 } else { 0.0 }),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    2,
                    crate::Cell {
                        value: crate::Value::Empty,
                        formula: Some(crate::refs::translate(formula, r as i64, 0, "").into()),
                    },
                );
            }
            let rows = if many { (0..k).map(|i| (2 * i, 2 * i)).collect() } else { vec![(4, 3 + k)] };
            let bands = vec![BandRowIntervals { cols: (0, 0), rows }];
            preflight(&wb, 0, &bands).unwrap();
            apply(&mut wb, 0, &bands);
            crate::formula::recalc_all(&mut wb);
            let sh = wb.sheet(0);
            let block = sh
                .cf
                .blocks
                .iter()
                .find(|b| b.ranges.iter().any(|a| a.0 <= target && target <= a.2 && a.1 <= 1 && 1 <= a.3))
                .unwrap();
            let CfKind::Expr { formula, .. } = &block.rules[0].kind else { panic!() };
            let cf = crate::refs::translate(
                formula,
                target as i64 - block.ranges[0].0 as i64,
                1 - block.ranges[0].1 as i64,
                "",
            );
            let rule = crate::dv::find(&sh.dv, target, 1).unwrap();
            let (ar, ac) = crate::dv::range_anchor(rule, target, 1);
            let dv = crate::refs::translate(&rule.f1, target as i64 - ar as i64, 1 - ac as i64, "");

            let expected = crate::Value::Bool(!many && k == 16);
            assert_eq!(sh.value(target, 2), expected);
            let expected = crate::formula::FValue::Bool(!many && k == 16);
            assert_eq!(crate::formula::eval_formula(&wb, 0, &cf), expected, "CF many={many} k={k} {cf}");
            assert_eq!(crate::formula::eval_formula(&wb, 0, &dv), expected, "DV many={many} k={k} {dv}");
        }
    }
}
