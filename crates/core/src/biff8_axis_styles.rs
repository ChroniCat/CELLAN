//! Default styles of whole rows and columns written into the original `.xls` container:
//! `COLINFO.ixfe`, `ROW.ixfe`, and the cells already stored there, which carry their own XF.

use super::{CellDiffValue, CellIncrementalDiff, Pos, worksheet_records, word};
use crate::model::{AxisStyles, Sheet, Workbook};
use anyhow::{Result, ensure};
use std::collections::HashMap;

/// Rows and columns whose default style changed. A span without a style falls back to the default.
#[derive(Clone, Debug, Default)]
pub(super) struct AxisStyleDiff {
    pub(super) rows: Vec<(u32, u32, Option<u16>)>,
    pub(super) cols: Vec<(u32, u32, Option<u16>)>,
}

impl AxisStyleDiff {
    pub(super) fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.cols.is_empty()
    }

    fn covers(&self, (r, c): Pos) -> bool {
        // Spans are sorted and never overlap.
        let within = |spans: &[(u32, u32, Option<u16>)], at: u32| {
            let next = spans.partition_point(|span| span.1 < at);
            spans.get(next).is_some_and(|span| span.0 <= at)
        };
        within(&self.cols, c) || within(&self.rows, r)
    }
}

pub(super) fn diff(base_wb: &Workbook, wb: &Workbook, before: &Sheet, after: &Sheet) -> Result<AxisStyleDiff> {
    let name = &after.name;
    let spans = |before: &AxisStyles, after: &AxisStyles, last: u32| -> Result<Vec<(u32, u32, Option<u16>)>> {
        // The two workbooks number their styles independently, so compare what the ids stand for.
        let mut cuts: Vec<u32> = Vec::new();
        for span in before.spans().iter().chain(after.spans()) {
            cuts.extend([span.start, span.end + 1]);
        }
        cuts.sort_unstable();
        cuts.dedup();
        let mut out: Vec<(u32, u32, Option<u16>)> = Vec::new();
        for pair in cuts.windows(2) {
            let (old, new) = (before.get(&pair[0]).copied(), after.get(&pair[0]).copied());
            let same = match (old, new) {
                (Some(old), Some(new)) => base_wb.styles.get(old) == wb.styles.get(new),
                (None, None) => true,
                _ => false,
            };
            if same {
                continue;
            }
            ensure!(
                pair[1] - 1 <= last,
                "工作表「{}」的整行或整列格式超出 .xls 的 65536 行、256 列范围，请另存为 .xlsx",
                name
            );
            match out.last_mut() {
                Some(prev) if prev.1 + 1 == pair[0] && prev.2 == new => prev.1 = pair[1] - 1,
                _ => out.push((pair[0], pair[1] - 1, new)),
            }
        }
        Ok(out)
    };
    Ok(AxisStyleDiff {
        rows: spans(&before.row_styles, &after.row_styles, u32::from(u16::MAX))?,
        cols: spans(&before.col_styles, &after.col_styles, u32::from(u8::MAX))?,
    })
}

/// Cells stored in the file inside those rows and columns whose look follows the new default,
/// blank ones included: the model does not list them, yet each has an XF that wins over it.
pub(super) fn stored_cells(
    data: &[u8],
    start: usize,
    axis: &AxisStyleDiff,
    edited: &HashMap<Pos, CellIncrementalDiff>,
    (base_wb, before): (&Workbook, &Sheet),
    (wb, after): (&Workbook, &Sheet),
) -> Result<Vec<(Pos, CellIncrementalDiff)>> {
    let mut out = Vec::new();
    if axis.is_empty() {
        return Ok(out);
    }
    worksheet_records(data, start, |id, r| {
        let body = &data[r];
        let (first, last) = match id {
            // FORMULA, BLANK, NUMBER, LABEL, BOOLERR, RK, RSTRING, LABELSST
            0x0006 | 0x0201 | 0x0203 | 0x0204 | 0x0205 | 0x027E | 0x00D6 | 0x00FD => (word(body, 2)?, word(body, 2)?),
            // MULBLANK, MULRK
            0x00BE | 0x00BD => (word(body, 2)?, word(body, body.len().saturating_sub(2))?),
            _ => return Ok(()),
        };
        let row = u32::from(word(body, 0)?);
        for col in u32::from(first)..=u32::from(last) {
            let at = (row, col);
            if !axis.covers(at) || edited.contains_key(&at) {
                continue;
            }
            let (old, new) = (before.style_of(row, col), after.style_of(row, col));
            if base_wb.styles.get(old) != wb.styles.get(new) {
                out.push((at, CellIncrementalDiff { value: CellDiffValue::Keep, new_style: Some(new) }));
            }
        }
        Ok(())
    })?;
    Ok(out)
}
