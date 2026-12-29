//! Real-time `.xls` (BIFF8) `65,536 × 256` (`IV65536`) grid bounds preflight
//! and immediate `biff8_source` unsupported-structural UX guards.
//!
//! Kept free of top-level `SheetApp` tokens so it can live cleanly under `doc_io`
//! without touching `crates/app/src/main.rs`.

use sheetcore::model::{Sheet, Workbook};
use sheetcore::refs::Axis;
use sheetcore::structural::{CellShift, Structural};
use sheetcore::style::CellStyle;
use sheetcore::transform::CoordTransform;
use sheetcore::tx::{
    CellBatchIntent, InsertCopiedAxisIntent, PasteRichWrite, PasteStyleWrite, SheetPasteIntent,
    SheetTabIntent, SheetTabOp, StyledCellWrite, TxIntent,
};

use crate::{NoticeAction, NoticeBanner, NoticeLevel};

pub(crate) const XLS_MAX_ROWS: u32 = 65_536;
pub(crate) const XLS_MAX_COLS: u32 = 256;
pub(crate) const XLS_LAST_ROW: u32 = XLS_MAX_ROWS - 1;
pub(crate) const XLS_LAST_COL: u32 = XLS_MAX_COLS - 1;

/// Returns `true` when the active workbook is an editable `.xls` document (not an
/// incomplete pseudo-`.xls` import that already blocks overwrite) and therefore
/// cannot persist coordinates beyond `IV65536` (`65,536 rows × 256 cols`).
#[inline]
pub(crate) fn enforces_xls_grid_bounds(wb: &Workbook) -> bool {
    wb.biff8_source.is_some()
        || (!wb.load_incomplete
            && wb
                .path
                .as_deref()
                .and_then(|p| p.extension())
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xls")))
}

pub(crate) fn format_xls_bounds_err(row: u32, col: u32, label: &str) -> String {
    format!(
        "{label}目标 {} 超出旧版 .xls 行列上限（最多 65536 行 × 256 列，最大 IV65536）；请先点击「另存为」保存为 .xlsx 后再继续操作",
        sheetcore::cell_name(row, col)
    )
}

#[inline]
pub(crate) fn check_cell_coord(
    wb: &Workbook,
    row: u32,
    col: u32,
    label: &str,
) -> Result<(), String> {
    if enforces_xls_grid_bounds(wb) && (row > XLS_LAST_ROW || col > XLS_LAST_COL) {
        return Err(format_xls_bounds_err(row, col, label));
    }
    Ok(())
}

#[inline]
pub(crate) fn check_rect_target(
    wb: &Workbook,
    rect: (u32, u32, u32, u32),
    label: &str,
) -> Result<(), String> {
    if !enforces_xls_grid_bounds(wb) {
        return Ok(());
    }
    let max_r = rect.0.max(rect.2);
    let max_c = rect.1.max(rect.3);
    if max_r > XLS_LAST_ROW || max_c > XLS_LAST_COL {
        return Err(format_xls_bounds_err(max_r, max_c, label));
    }
    Ok(())
}

/// Checks a [`CellBatchIntent`]: rejects non-blank content or non-default cell styles
/// beyond `IV65536` while allowing benign empty clears (e.g. `Ctrl+A` -> `Delete`).
pub(crate) fn check_cell_batch(
    wb: &Workbook,
    intent: &CellBatchIntent,
    label: &str,
) -> Result<(), String> {
    if !enforces_xls_grid_bounds(wb) {
        return Ok(());
    }
    for w in &intent.writes {
        if (w.row > XLS_LAST_ROW || w.col > XLS_LAST_COL)
            && (w.cell.as_ref().is_some_and(|c| !c.is_blank())
                || w.style.is_some_and(|sid| sid != 0))
        {
            return Err(format_xls_bounds_err(w.row, w.col, label));
        }
    }
    Ok(())
}

fn styled_writes_exceed_xls(writes: &[StyledCellWrite], label: &str) -> Result<(), String> {
    let default_style = CellStyle::default();
    for w in writes {
        if (w.row > XLS_LAST_ROW || w.col > XLS_LAST_COL)
            && (w.cell.as_ref().is_some_and(|c| !c.is_blank())
                || w.style.as_ref().is_some_and(|st| *st != default_style))
        {
            return Err(format_xls_bounds_err(w.row, w.col, label));
        }
    }
    Ok(())
}

/// Checks a compound [`SheetPasteIntent`] against `.xls` `65,536 × 256` bounds.
pub(crate) fn check_sheet_paste(
    wb: &Workbook,
    intent: &SheetPasteIntent,
    label: &str,
) -> Result<(), String> {
    if !enforces_xls_grid_bounds(wb) {
        return Ok(());
    }
    let default_style = CellStyle::default();
    for w in &intent.writes {
        if w.row > XLS_LAST_ROW || w.col > XLS_LAST_COL {
            let writes_content = w.cell.as_ref().is_some_and(|c| !c.is_blank());
            let writes_style = match &w.style {
                Some(PasteStyleWrite::Id(id)) => *id != 0,
                Some(PasteStyleWrite::Style {
                    style,
                    quote_prefix,
                }) => *quote_prefix || *style != default_style,
                None => false,
            };
            let writes_rich = matches!(&w.rich, PasteRichWrite::Set(runs) if !runs.is_empty());
            if writes_content || writes_style || writes_rich || w.dynamic == Some(true) {
                return Err(format_xls_bounds_err(w.row, w.col, label));
            }
        }
    }
    if let Some((_, ref added_merges)) = intent.merges {
        for &(r1, c1, r2, c2) in added_merges {
            let mr = r1.max(r2);
            let mc = c1.max(c2);
            if mr > XLS_LAST_ROW || mc > XLS_LAST_COL {
                return Err(format_xls_bounds_err(mr, mc, label));
            }
        }
    }
    for &((r, c), ref note) in &intent.notes {
        if note.is_some() && (r > XLS_LAST_ROW || c > XLS_LAST_COL) {
            return Err(format_xls_bounds_err(r, c, label));
        }
    }
    for &((r, c), ref thread) in &intent.threads {
        if thread.is_some() && (r > XLS_LAST_ROW || c > XLS_LAST_COL) {
            return Err(format_xls_bounds_err(r, c, label));
        }
    }
    for &((r, c), ref link) in &intent.hyperlinks {
        if link.is_some() && (r > XLS_LAST_ROW || c > XLS_LAST_COL) {
            return Err(format_xls_bounds_err(r, c, label));
        }
    }
    for &(col, _) in &intent.col_widths {
        if col > XLS_LAST_COL {
            return Err(format_xls_bounds_err(0, col, label));
        }
    }
    if let Some(ref cf) = intent.cf {
        for block in &cf.blocks {
            for &(r1, c1, _, _) in &block.ranges {
                if r1 > XLS_LAST_ROW || c1 > XLS_LAST_COL {
                    return Err(format_xls_bounds_err(r1, c1, label));
                }
            }
        }
    }
    if let Some(ref dvs) = intent.dv {
        for dv in dvs {
            for &(r1, c1, _, _) in &dv.ranges {
                if r1 > XLS_LAST_ROW || c1 > XLS_LAST_COL {
                    return Err(format_xls_bounds_err(r1, c1, label));
                }
            }
        }
    }
    Ok(())
}

// 只取本次会移出旧版网格的候选。已有跨界或界外区间不能遮住还在表内的末项。
fn last_layout_index<T>(spans: &[T], limit: u32, bounds: impl Fn(&T) -> (u32, u32)) -> Option<u32> {
    let count = spans.partition_point(|span| bounds(span).0 <= limit);
    count.checked_sub(1).map(|i| bounds(&spans[i]).1.min(limit))
}

fn max_occupied_row_in_band(
    sh: &Sheet,
    from_row: u32,
    shift_by: u32,
    col_band: Option<(u32, u32)>,
) -> Option<u32> {
    let in_cols = |c: u32| col_band.is_none_or(|(c1, c2)| c >= c1 && c <= c2);
    let mut max_r: Option<u32> = None;
    let mut observe = |r: u32| {
        if r >= from_row && r <= XLS_LAST_ROW {
            max_r = Some(max_r.map_or(r, |prev| prev.max(r)));
        }
    };
    // 局部下移不搬动整行属性。对整轴插入，空行也可能持有要写回的行高或大纲。
    if col_band.is_none() {
        if let Some(last) = last_layout_index(sh.rows.spans(), XLS_LAST_ROW, |s| (s.start, s.end)) {
            observe(last);
        }
        if let Some(last) = last_layout_index(sh.row_styles.spans(), XLS_LAST_ROW, |s| (s.start, s.end)) {
            observe(last);
        }
        for hidden in [&sh.hidden_rows_user, &sh.hidden_rows] {
            if let Some(last) = last_layout_index(hidden.intervals(), XLS_LAST_ROW, |s| *s) {
                observe(last);
            }
        }
        for &r in sh.row_levels.keys() { observe(r); }
    }
    // O(1) fast path: skip scanning cells/styles whenever the sheet-wide upper bound
    // cannot possibly cross `XLS_LAST_ROW` after shifting down by `shift_by`.
    let cells_could_overflow = sh
        .used_bounds()
        .is_some_and(|(_, _, br, _)| br >= from_row && br.saturating_add(shift_by) > XLS_LAST_ROW);
    if cells_could_overflow {
        for (pos, view) in sh.iter_views() {
            if in_cols(pos.col)
                && (view.formula().is_some()
                    || !matches!(view.value().as_ref(), sheetcore::Value::Empty))
            {
                observe(pos.row);
            }
        }
    }
    let styles_could_overflow = sh
        .styles
        .max_coords()
        .is_some_and(|(mr, _)| mr >= from_row && mr.saturating_add(shift_by) > XLS_LAST_ROW);
    if styles_could_overflow {
        // 显式 0 也随单元格移动，它能覆盖整列的默认样式。
        for (pos, _) in sh.styles.iter() {
            if in_cols(pos.col) {
                observe(pos.row);
            }
        }
    }
    for &(r1, c1, r2, c2) in &sh.merges {
        if col_band.is_none_or(|(bc1, bc2)| c1 <= bc2 && c2 >= bc1) {
            observe(r1.max(r2));
        }
    }
    for pos in sh.notes.keys() {
        if in_cols(pos.col) {
            observe(pos.row);
        }
    }
    for &(r, c) in sh.hyperlinks.keys() {
        if in_cols(c) {
            observe(r);
        }
    }
    for t in &sh.tables {
        if col_band.is_none_or(|(bc1, bc2)| t.range.1 <= bc2 && t.range.3 >= bc1) {
            observe(t.range.2);
        }
    }
    max_r
}

fn max_occupied_col_in_band(
    sh: &Sheet,
    from_col: u32,
    shift_by: u32,
    row_band: Option<(u32, u32)>,
) -> Option<u32> {
    let in_rows = |r: u32| row_band.is_none_or(|(r1, r2)| r >= r1 && r <= r2);
    let mut max_c: Option<u32> = None;
    let mut observe = |c: u32| {
        if c >= from_col && c <= XLS_LAST_COL {
            max_c = Some(max_c.map_or(c, |prev| prev.max(c)));
        }
    };
    if row_band.is_none() {
        if let Some(last) = last_layout_index(sh.cols.spans(), XLS_LAST_COL, |s| (s.start, s.end)) {
            observe(last);
        }
        if let Some(last) = last_layout_index(sh.col_styles.spans(), XLS_LAST_COL, |s| (s.start, s.end)) {
            observe(last);
        }
        if let Some(last) = last_layout_index(sh.hidden_cols.intervals(), XLS_LAST_COL, |s| *s) {
            observe(last);
        }
        for &c in sh.col_levels.keys() { observe(c); }
    }
    let cells_could_overflow = sh
        .used_bounds()
        .is_some_and(|(_, _, _, bc)| bc >= from_col && bc.saturating_add(shift_by) > XLS_LAST_COL);
    if cells_could_overflow {
        for (pos, view) in sh.iter_views() {
            if in_rows(pos.row)
                && (view.formula().is_some()
                    || !matches!(view.value().as_ref(), sheetcore::Value::Empty))
            {
                observe(pos.col);
            }
        }
    }
    let styles_could_overflow = sh
        .styles
        .max_coords()
        .is_some_and(|(_, mc)| mc >= from_col && mc.saturating_add(shift_by) > XLS_LAST_COL);
    if styles_could_overflow {
        // 与插行相同，空白单元格上的显式 0 也可能覆盖整行样式。
        for (pos, _) in sh.styles.iter() {
            if in_rows(pos.row) {
                observe(pos.col);
            }
        }
    }
    for &(r1, c1, r2, c2) in &sh.merges {
        if row_band.is_none_or(|(br1, br2)| r1 <= br2 && r2 >= br1) {
            observe(c1.max(c2));
        }
    }
    for pos in sh.notes.keys() {
        if in_rows(pos.row) {
            observe(pos.col);
        }
    }
    for &(r, c) in sh.hyperlinks.keys() {
        if in_rows(r) {
            observe(c);
        }
    }
    for t in &sh.tables {
        if row_band.is_none_or(|(br1, br2)| t.range.0 <= br2 && t.range.2 >= br1) {
            observe(t.range.3);
        }
    }
    max_c
}

fn check_row_insert_on_sheet(
    sh: &Sheet,
    at: u32,
    n: u32,
    col_band: Option<(u32, u32)>,
    label: &str,
) -> Result<(), String> {
    if n == 0 {
        return Ok(());
    }
    if at > XLS_LAST_ROW || at.saturating_add(n.saturating_sub(1)) > XLS_LAST_ROW {
        return Err(format!(
            "{label}位置超出旧版 .xls 第 65536 行上限；请先点击「另存为」保存为 .xlsx 后再继续操作"
        ));
    }
    if let Some((_, c2)) = col_band
        && c2 > XLS_LAST_COL
    {
        return Err(format_xls_bounds_err(at, c2, label));
    }
    if let Some(max_r) = max_occupied_row_in_band(sh, at, n, col_band)
        && max_r.saturating_add(n) > XLS_LAST_ROW
    {
        return Err(format!(
            "{label}会将第 {} 行的现有数据推过旧版 .xls 第 65536 行上限；请先点击「另存为」保存为 .xlsx 后再插入",
            max_r + 1
        ));
    }
    Ok(())
}

fn check_col_insert_on_sheet(
    sh: &Sheet,
    at: u32,
    n: u32,
    row_band: Option<(u32, u32)>,
    label: &str,
) -> Result<(), String> {
    if n == 0 {
        return Ok(());
    }
    if at > XLS_LAST_COL || at.saturating_add(n.saturating_sub(1)) > XLS_LAST_COL {
        return Err(format!(
            "{label}位置超出旧版 .xls 第 256 列（IV 列）上限；请先点击「另存为」保存为 .xlsx 后再继续操作"
        ));
    }
    if let Some((_, r2)) = row_band
        && r2 > XLS_LAST_ROW
    {
        return Err(format_xls_bounds_err(r2, at, label));
    }
    if let Some(max_c) = max_occupied_col_in_band(sh, at, n, row_band)
        && max_c.saturating_add(n) > XLS_LAST_COL
    {
        return Err(format!(
            "{label}会将 {} 列的现有数据推过旧版 .xls 第 256 列（IV 列）上限；请先点击「另存为」保存为 .xlsx 后再插入",
            sheetcore::model::col_label(max_c)
        ));
    }
    Ok(())
}

pub(crate) fn check_structural_bounds(
    wb: &Workbook,
    sheet_idx: usize,
    op: &Structural,
) -> Result<(), String> {
    if !enforces_xls_grid_bounds(wb) {
        return Ok(());
    }
    let Some(sh) = wb.sheets.get(sheet_idx) else {
        return Ok(());
    };
    match *op {
        Structural::InsertRows { at, n } => check_row_insert_on_sheet(sh, at, n, None, "插入行"),
        Structural::InsertCols { at, n } => check_col_insert_on_sheet(sh, at, n, None, "插入列"),
        Structural::DeleteRows { .. } | Structural::DeleteCols { .. } => Ok(()),
    }
}

pub(crate) fn check_cell_shift_bounds(
    wb: &Workbook,
    sheet_idx: usize,
    op: &CellShift,
) -> Result<(), String> {
    if !enforces_xls_grid_bounds(wb) {
        return Ok(());
    }
    let ct = CoordTransform::from_cell_shift(sheet_idx, op);
    check_coord_transform_bounds(wb, &ct, "插入单元格")
}

pub(crate) fn check_coord_transform_bounds(
    wb: &Workbook,
    ct: &CoordTransform,
    label: &str,
) -> Result<(), String> {
    if !enforces_xls_grid_bounds(wb) {
        return Ok(());
    }
    match ct {
        CoordTransform::AxisShift {
            sheet_idx,
            axis,
            at,
            n,
            delete,
            band,
        } => {
            if *delete {
                return Ok(());
            }
            let Some(sh) = wb.sheets.get(*sheet_idx) else {
                return Ok(());
            };
            match axis {
                Axis::Row => check_row_insert_on_sheet(sh, *at, *n, *band, label),
                Axis::Col => check_col_insert_on_sheet(sh, *at, *n, *band, label),
            }
        }
        CoordTransform::AxisPermute {
            axis, n, at, ..
        } => match axis {
            Axis::Row if at.saturating_add(n.saturating_sub(1)) > XLS_LAST_ROW => Err(format!(
                "{label}目标位置超出旧版 .xls 第 65536 行上限；请先另存为 .xlsx"
            )),
            Axis::Col if at.saturating_add(n.saturating_sub(1)) > XLS_LAST_COL => Err(format!(
                "{label}目标位置超出旧版 .xls 第 256 列（IV 列）上限；请先另存为 .xlsx"
            )),
            _ => Ok(()),
        },
        CoordTransform::MultiInsert {
            sheet_idx,
            axis,
            positions,
        } => {
            let Some(sh) = wb.sheets.get(*sheet_idx) else {
                return Ok(());
            };
            let Some(&first) = positions.first() else {
                return Ok(());
            };
            let count = positions.len() as u32;
            let last = *positions.last().unwrap_or(&first);
            match axis {
                Axis::Row => {
                    if last.saturating_add(count.saturating_sub(1)) > XLS_LAST_ROW {
                        return Err(format!(
                            "{label}位置超出旧版 .xls 第 65536 行上限；请先另存为 .xlsx"
                        ));
                    }
                    check_row_insert_on_sheet(sh, first, count, None, label)
                }
                Axis::Col => {
                    if last.saturating_add(count.saturating_sub(1)) > XLS_LAST_COL {
                        return Err(format!(
                            "{label}位置超出旧版 .xls 第 256 列（IV 列）上限；请先另存为 .xlsx"
                        ));
                    }
                    check_col_insert_on_sheet(sh, first, count, None, label)
                }
            }
        }
    }
}

fn check_insert_copied_axis(wb: &Workbook, ax: &InsertCopiedAxisIntent, label: &str) -> Result<(), String> {
    let Some(sh) = wb.sheets.get(ax.sheet) else {
        return Ok(());
    };
    if ax.is_col {
        check_col_insert_on_sheet(sh, ax.target, ax.count, None, label)?;
    } else {
        check_row_insert_on_sheet(sh, ax.target, ax.count, None, label)?;
    }
    styled_writes_exceed_xls(&ax.cells, label)?;
    for &(r1, c1, r2, c2) in &ax.merges {
        check_rect_target(wb, (r1, c1, r2, c2), label)?;
    }
    Ok(())
}

fn check_sheet_xls_bounds(sh: &Sheet, label: &str) -> Result<(), String> {
    if let Some((_, _, max_r, max_c)) = sh.used_bounds()
        && (max_r > XLS_LAST_ROW || max_c > XLS_LAST_COL)
    {
        return Err(format_xls_bounds_err(max_r, max_c, label));
    }
    if let Some((max_r, max_c)) = sh.styles.max_coords()
        && (max_r > XLS_LAST_ROW || max_c > XLS_LAST_COL)
        && let Some((pos, _)) = sh
            .styles
            .iter()
            .find(|(k, sid)| **sid != 0 && (k.row > XLS_LAST_ROW || k.col > XLS_LAST_COL))
    {
        return Err(format_xls_bounds_err(pos.row, pos.col, label));
    }
    if let Some(&(r1, c1, r2, c2)) = sh
        .merges
        .iter()
        .find(|&&(r1, c1, r2, c2)| r1.max(r2) > XLS_LAST_ROW || c1.max(c2) > XLS_LAST_COL)
    {
        return Err(format_xls_bounds_err(r1.max(r2), c1.max(c2), label));
    }
    for k in sh.notes.keys().chain(sh.threads.keys()) {
        if k.row > XLS_LAST_ROW || k.col > XLS_LAST_COL {
            return Err(format_xls_bounds_err(k.row, k.col, label));
        }
    }
    for &(r, c) in sh.hyperlinks.keys().chain(sh.rich.keys()) {
        if r > XLS_LAST_ROW || c > XLS_LAST_COL {
            return Err(format_xls_bounds_err(r, c, label));
        }
    }
    for span in sh.cols.spans() {
        if span.end > XLS_LAST_COL {
            return Err(format_xls_bounds_err(0, span.end, label));
        }
    }
    for span in sh.rows.spans() {
        if span.end > XLS_LAST_ROW {
            return Err(format_xls_bounds_err(span.end, 0, label));
        }
    }
    for span in sh.col_styles.spans() {
        if span.style_id != 0 && span.end > XLS_LAST_COL {
            return Err(format_xls_bounds_err(0, span.end, label));
        }
    }
    for span in sh.row_styles.spans() {
        if span.style_id != 0 && span.end > XLS_LAST_ROW {
            return Err(format_xls_bounds_err(span.end, 0, label));
        }
    }
    for t in &sh.tables {
        let mr = t.range.0.max(t.range.2);
        let mc = t.range.1.max(t.range.3);
        if mr > XLS_LAST_ROW || mc > XLS_LAST_COL {
            return Err(format_xls_bounds_err(mr, mc, label));
        }
    }
    for block in &sh.cf.blocks {
        for &(r1, c1, _, _) in &block.ranges {
            if r1 > XLS_LAST_ROW || c1 > XLS_LAST_COL {
                return Err(format_xls_bounds_err(r1, c1, label));
            }
        }
    }
    for dv in &sh.dv {
        for &(r1, c1, _, _) in &dv.ranges {
            if r1 > XLS_LAST_ROW || c1 > XLS_LAST_COL {
                return Err(format_xls_bounds_err(r1, c1, label));
            }
        }
    }
    Ok(())
}

fn check_portable_sheet_xls_bounds(
    sh: &sheetcore::room_tx::PortableNewSheet,
    label: &str,
) -> Result<(), String> {
    for c in &sh.cells {
        if c.row > XLS_LAST_ROW || c.col > XLS_LAST_COL {
            return Err(format_xls_bounds_err(c.row, c.col, label));
        }
    }
    for &(r1, c1, r2, c2) in &sh.merges {
        let mr = r1.max(r2);
        let mc = c1.max(c2);
        if mr > XLS_LAST_ROW || mc > XLS_LAST_COL {
            return Err(format_xls_bounds_err(mr, mc, label));
        }
    }
    for &(col, _) in &sh.col_widths {
        if col > XLS_LAST_COL {
            return Err(format_xls_bounds_err(0, col, label));
        }
    }
    for &(row, _) in &sh.row_heights {
        if row > XLS_LAST_ROW {
            return Err(format_xls_bounds_err(row, 0, label));
        }
    }
    Ok(())
}

/// Rejects new sheets that a `.xls` workbook cannot store. Used for room submissions as well,
/// which reach the host as a patch and never pass [`check_tx_intent_bounds`] on the way.
pub(crate) fn check_sheet_tab_patch_bounds(
    wb: &Workbook,
    patch: &sheetcore::room_tx::SheetTabPatch,
    label: &str,
) -> Result<(), String> {
    if !enforces_xls_grid_bounds(wb) {
        return Ok(());
    }
    for op in &patch.ops {
        if let SheetTabOp::Insert { sheet, .. } = op {
            check_portable_sheet_xls_bounds(sheet, label)?;
        }
    }
    Ok(())
}

pub(crate) fn check_tx_intent_bounds(
    wb: &Workbook,
    intent: &TxIntent,
    label: &str,
) -> Result<(), String> {
    if !enforces_xls_grid_bounds(wb) {
        return Ok(());
    }
    match intent {
        TxIntent::Transform(ct) | TxIntent::InsertWithBorders(ct) => {
            check_coord_transform_bounds(wb, ct, label)
        }
        TxIntent::CellBatch(b)
        | TxIntent::CellBatchStripRich(b)
        | TxIntent::CellBatchRich { batch: b, .. } => check_cell_batch(wb, b, label),
        TxIntent::CellBatches(all) => all.iter().try_for_each(|b| check_cell_batch(wb, b, label)),
        TxIntent::SheetPaste(p) => check_sheet_paste(wb, p, label),
        TxIntent::StructuralWithCells {
            sheet, op, writes, ..
        } => {
            check_structural_bounds(wb, *sheet, op)?;
            styled_writes_exceed_xls(writes, label)
        }
        TxIntent::InsertCopiedAxis(ax) => check_insert_copied_axis(wb, ax, label),
        TxIntent::DataTable { out_rect, .. } => check_rect_target(wb, *out_rect, label),
        TxIntent::SheetTab(tab) => match tab {
            SheetTabIntent::Append { sheet }
            | SheetTabIntent::Insert { sheet, .. }
            | SheetTabIntent::Replace { sheet, .. } => check_sheet_xls_bounds(sheet, label),
            SheetTabIntent::AppendMany { sheets } => {
                sheets.iter().try_for_each(|sh| check_sheet_xls_bounds(sh, label))
            }
            _ => Ok(()),
        },
        TxIntent::SheetTabPatchLocal(patch) => check_sheet_tab_patch_bounds(wb, patch, label),
        _ => Ok(()),
    }
}

/// Identifies structural transactions on a `biff8_source` `.xls` that succeed in
/// memory (and remain `Ctrl+Z` undoable) but exceed BIFF8 in-place container patching.
/// Whole rows and columns that are inserted or deleted are journalled in
/// `biff8_row_ops` and saved in place, so they are not listed here.
pub(crate) fn biff8_unsupported_structural_reason(
    wb: &Workbook,
    intent: &TxIntent,
) -> Option<&'static str> {
    wb.biff8_source?;
    match intent {
        TxIntent::Transform(ct) | TxIntent::InsertWithBorders(ct) => match ct {
            CoordTransform::AxisShift {
                band: Some(_),
                delete: false,
                ..
            } => Some("局部插入单元格移位"),
            CoordTransform::AxisShift {
                band: Some(_),
                delete: true,
                ..
            } => Some("局部删除单元格移位"),
            CoordTransform::AxisPermute {
                axis: Axis::Col, ..
            } => Some("移动列"),
            CoordTransform::AxisPermute {
                axis: Axis::Row, ..
            } => Some("移动行"),
            _ => None,
        },
        TxIntent::DeleteBandRowIntervals { .. } => Some("局部区域删除上移"),
        TxIntent::SheetTab(tab) if wb.has_vba => match tab {
            SheetTabIntent::Append { .. }
            | SheetTabIntent::AppendMany { .. }
            | SheetTabIntent::Insert { .. }
            | SheetTabIntent::Replace { .. }
            | SheetTabIntent::Duplicate { .. }
            | SheetTabIntent::DuplicateMany { .. }
            | SheetTabIntent::Delete { .. }
            | SheetTabIntent::DeleteMany { .. }
            | SheetTabIntent::Move { .. }
            | SheetTabIntent::Rename { .. } => Some("含宏工作簿的工作表目录修改"),
            SheetTabIntent::Visibility { .. } | SheetTabIntent::ApplyRoomPatch { .. } => None,
        },
        TxIntent::SheetTabPatchLocal(patch)
            if wb.has_vba && patch.changes_sheet_topology() =>
        {
            Some("含宏工作簿的工作表目录修改")
        }
        _ => None,
    }
}

pub(crate) fn bounds_exceeded_notice(doc_uid: u64, detail: String) -> NoticeBanner {
    NoticeBanner {
        level: NoticeLevel::Warn,
        title: "超出旧版 .xls 行列上限（65536 行 × 256 列）".into(),
        detail,
        actions: vec![("另存为".into(), NoticeAction::SaveAs)],
        tag: Some("xls_bounds_limit"),
        target_doc_uid: Some(doc_uid),
    }
}

pub(crate) fn biff8_structural_ceiling_notice(
    wb: &Workbook,
    doc_uid: u64,
    op_reason: &str,
) -> (String, NoticeBanner) {
    if sheetcore::xlsx::has_biff8_only_vba(wb) {
        let status_tail = format!(
            "；含 VBA 宏的 .xls 原包不支持原位保存「{op_reason}」，已暂停自动保存（请按 Ctrl+Z 撤销以保留宏并原位保存）"
        );
        let detail = format!(
            "当前操作「{op_reason}」超出旧版 .xls 原包结构写回范围，已暂停原文件自动保存。因原文件包含旧版二进制 VBA 宏（无法直接转存为 .xlsx/.xlsm），如需保留宏请按 Ctrl+Z 撤销该结构更改后直接保存。"
        );
        let banner = NoticeBanner {
            level: NoticeLevel::Warn,
            title: "当前结构修改无法原位写回含宏 .xls".into(),
            detail,
            actions: Vec::new(),
            tag: Some("biff8_struct_ceiling"),
            target_doc_uid: Some(doc_uid),
        };
        (status_tail, banner)
    } else {
        let status_tail = format!(
            "；旧版 .xls 原包不支持原位保存「{op_reason}」，已暂停自动保存（完成后请另存为 .xlsx，或按 Ctrl+Z 撤销）"
        );
        let mut detail = format!(
            "当前操作「{op_reason}」超出旧版 .xls 原包写回范围，已暂停原文件自动保存以避免打断编辑。编辑完成后请点击「另存为」另存为 .xlsx 副本，或按 Ctrl+Z 撤销以继续原位保存 .xls。"
        );
        if wb.has_biff8_unmodeled_objects() {
            detail.push_str(&format!(
                "\n提示：原 .xls 含有{}，另存为 .xlsx 仅导出单元格、公式、样式与已建模规则（原 .xls 文件本身不受影响）。",
                wb.biff8_unmodeled_objects.join("、")
            ));
        }
        let banner = NoticeBanner {
            level: NoticeLevel::Warn,
            title: "当前结构修改需另存为 .xlsx".into(),
            detail,
            actions: vec![("另存为".into(), NoticeAction::SaveAs)],
            tag: Some("biff8_struct_ceiling"),
            target_doc_uid: Some(doc_uid),
        };
        (status_tail, banner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::{Cell, Sheet, Value, Workbook};
    use sheetcore::room_tx::SheetTabPatch;
    use sheetcore::tx::{SheetTabIntent, SheetTabOp, TxIntent};

    fn biff8_wb(has_vba: bool) -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.biff8_source = Some([7u8; 32]);
        wb.has_vba = has_vba;
        wb.sheets.push(Sheet::new("Sheet2"));
        wb
    }

    #[test]
    fn room_sheet_patches_respect_xls_limits() {
        let mut src = Workbook::new_blank();
        src.sheets[0].name = "过高".into();
        src.sheets[0].set(XLS_MAX_ROWS, 0, Cell { value: Value::Number(1.0), formula: None });
        let sheet = sheetcore::room_tx::PortableNewSheet::capture(&src, &src.sheets[0]);
        let wb = biff8_wb(false);
        let patch = sheetcore::room_tx::SheetTabPatch::prepare_ops(
            &wb,
            vec![SheetTabOp::Insert { index: 1, sheet: Box::new(sheet) }],
        )
        .unwrap();
        assert!(check_sheet_tab_patch_bounds(&wb, &patch, "新增表").is_err());
        assert!(check_sheet_tab_patch_bounds(&Workbook::new_blank(), &patch, "新增表").is_ok());
    }

    #[test]
    fn h11_check_tx_intent_bounds_enforces_xls_limits_on_sheet_tab_add_insert_replace() {
        let wb = biff8_wb(false);

        let mut ok_sh = Sheet::new("InBounds");
        ok_sh.set(
            XLS_LAST_ROW,
            XLS_LAST_COL,
            Cell {
                value: Value::Number(1.0),
                formula: None,
            },
        );
        assert!(
            check_tx_intent_bounds(
                &wb,
                &TxIntent::from_sheet_tab(SheetTabIntent::Append {
                    sheet: Box::new(ok_sh.clone()),
                }),
                "新增表"
            )
            .is_ok()
        );

        let mut bad_row = Sheet::new("TooTall");
        bad_row.set(
            XLS_MAX_ROWS,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: None,
            },
        );
        assert!(
            check_tx_intent_bounds(
                &wb,
                &TxIntent::from_sheet_tab(SheetTabIntent::Append {
                    sheet: Box::new(bad_row.clone()),
                }),
                "新增表"
            )
            .is_err()
        );
        assert!(
            check_tx_intent_bounds(
                &wb,
                &TxIntent::from_sheet_tab(SheetTabIntent::AppendMany {
                    sheets: vec![ok_sh.clone(), bad_row.clone()],
                }),
                "批量新增表"
            )
            .is_err()
        );
        assert!(
            check_tx_intent_bounds(
                &wb,
                &TxIntent::from_sheet_tab(SheetTabIntent::Insert {
                    index: 0,
                    sheet: Box::new(bad_row.clone()),
                }),
                "插入表"
            )
            .is_err()
        );

        let mut bad_col = Sheet::new("Sheet2");
        bad_col.cols.set(XLS_MAX_COLS, 120.0);
        assert!(
            check_tx_intent_bounds(
                &wb,
                &TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                    index: 1,
                    sheet: Box::new(bad_col),
                }),
                "更新表"
            )
            .is_err()
        );
    }

    #[test]
    fn h11_biff8_unsupported_structural_reason_catches_vba_sheet_tab_patch_local() {
        let wb = biff8_wb(true);

        let rename_patch = SheetTabPatch::prepare_ops(
            &wb,
            vec![SheetTabOp::Rename {
                index: 0,
                old_name: "Sheet1".into(),
                new_name: "一月".into(),
            }],
        )
        .unwrap();
        assert_eq!(
            biff8_unsupported_structural_reason(
                &wb,
                &TxIntent::from_local_sheet_tab_patch(std::sync::Arc::new(rename_patch)),
            ),
            Some("含宏工作簿的工作表目录修改")
        );

        let move_patch =
            SheetTabPatch::prepare_ops(&wb, vec![SheetTabOp::Move { from: 0, to: 1 }]).unwrap();
        assert_eq!(
            biff8_unsupported_structural_reason(
                &wb,
                &TxIntent::from_local_sheet_tab_patch(std::sync::Arc::new(move_patch)),
            ),
            Some("含宏工作簿的工作表目录修改")
        );

        // Visibility-only local patch remains allowed on VBA .xls (fixed-length BOUNDSHEET patch).
        let vis_patch = SheetTabPatch::prepare_ops(
            &wb,
            vec![SheetTabOp::Visibility {
                index: 1,
                name: "Sheet2".into(),
                before_hidden: false,
                before_very_hidden: false,
                after_hidden: true,
                after_very_hidden: false,
            }],
        )
        .unwrap();
        assert_eq!(
            biff8_unsupported_structural_reason(
                &wb,
                &TxIntent::from_local_sheet_tab_patch(std::sync::Arc::new(vis_patch)),
            ),
            None
        );
    }
}
