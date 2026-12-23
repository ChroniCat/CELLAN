//! Saving inserted and deleted columns into an original `.xls`.
//!
//! The columns are moved in the original stream first. The result is loaded like any other
//! file, so the remaining differences (new contents, formats, widths) take the usual route and
//! everything else has to match the live workbook.

use super::*;
use crate::biff8_structural::columns::{ColShift, apply};
use std::borrow::Cow;

const LIMIT: u32 = 256;

/// Column operations in order, by the current worksheet name.
pub(super) type ColumnPlan = Vec<(String, ColShift)>;

/// Ways to read the journal, the most likely one first.
pub(super) fn plans(wb: &Workbook) -> Result<Vec<ColumnPlan>> {
    ensure!(
        crate::model::biff8_row_ops_to_pivot_shifts(&wb.sheets, &wb.biff8_row_ops) == wb.pivot_shifts,
        "插删列后又移动过列或工作表，无法核验操作目标，请另存为 .xlsx"
    );
    let all: Vec<BiffRowOp> = wb.biff8_row_ops.iter().copied().filter(|op| op.is_column()).collect();
    // An operation and its undo leave the original columns untouched.
    let mut kept: Vec<BiffRowOp> = Vec::new();
    for &op in &all {
        let last = kept.iter().rposition(|k| k.span().0 == op.span().0);
        match last {
            Some(i) if kept[i] == op.invert() => {
                kept.remove(i);
            }
            _ => kept.push(op),
        }
    }
    let mut out: Vec<ColumnPlan> = Vec::new();
    for ops in [&kept, &all] {
        for pin in [false, true] {
            let mut plan = ColumnPlan::new();
            for op in ops {
                let (sheet, at, count) = op.span();
                let name = &wb.sheets.get(sheet).context("整列操作的工作表序号无效")?.name;
                let delete = op.is_delete();
                if let Some((last, s)) = plan.last_mut()
                    && last == name
                    && s.delete == delete
                    && if delete { at == s.at } else { (s.at..=s.at + s.count).contains(&at) }
                {
                    s.count += count;
                    continue;
                }
                plan.push((name.clone(), ColShift { at, count, delete, pin: pin && delete }));
            }
            // Columns beyond IV do not exist in the file.
            plan.retain_mut(|(_, s)| {
                if s.delete {
                    s.count = s.count.min(LIMIT.saturating_sub(s.at));
                }
                s.at < LIMIT && s.count > 0
            });
            if !out.contains(&plan) {
                out.push(plan);
            }
        }
    }
    Ok(out)
}

/// The workbook without its column operations: they are part of the baseline from now on.
pub(super) fn without_column_ops(wb: &Workbook) -> Workbook {
    let mut wb = wb.clone();
    wb.biff8_row_ops.retain(|op| !op.is_column());
    wb.pivot_shifts.retain(|s| s.1 == 0);
    wb
}

/// Move the columns in `data`. `base` is the workbook in `data`.
pub(super) fn move_columns(data: &[u8], base: &Workbook, plan: &ColumnPlan) -> Result<Vec<u8>> {
    let mut data = Cow::Borrowed(data);
    let mut without = base.clone();
    let mut dropped = false;
    for sheet in &mut without.sheets {
        if sheet.notes.is_empty() {
            continue;
        }
        let steps: Vec<ColShift> = plan.iter().filter(|(n, _)| *n == sheet.name).map(|(_, s)| *s).collect();
        let before = sheet.notes.len();
        sheet.notes.retain(|at, _| {
            let mut col = at.col;
            steps.iter().all(|s| {
                if col < s.at {
                    return true;
                }
                if !s.delete {
                    col += s.count;
                } else if col < s.at + s.count {
                    return false;
                } else {
                    col -= s.count;
                }
                true
            })
        });
        dropped |= sheet.notes.len() != before;
    }
    if dropped {
        data = Cow::Owned(crate::biff8_note_add::patch(&data, base, &without)?);
    }
    for (name, shift) in plan {
        data = Cow::Owned(
            apply(&data, name, *shift)
                .with_context(|| format!("工作表「{name}」插入或删除的列无法写回原 .xls"))?,
        );
    }
    Ok(data.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{join_axis_ops, split_axis_ops};
    use crate::structural::{Structural, apply_structural_wb};

    fn workbook() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.biff8_source = Some([1; 32]);
        for c in 0..6 {
            wb.sheets[0].set(0, c, crate::model::Cell { value: Value::Number(f64::from(c)), formula: None });
        }
        wb
    }

    fn shifts(plan: &ColumnPlan) -> Vec<(u32, u32, bool)> {
        plan.iter().map(|(_, s)| (s.at, s.count, s.delete)).collect()
    }

    #[test]
    fn neighbouring_steps_merge_and_undone_steps_vanish() {
        let mut wb = workbook();
        for op in [
            Structural::InsertCols { at: 1, n: 1 },
            Structural::InsertRows { at: 0, n: 1 },
            Structural::InsertCols { at: 2, n: 2 },
        ] {
            apply_structural_wb(&mut wb, 0, &op);
        }
        assert_eq!(shifts(&plans(&wb).unwrap()[0]), [(1, 3, false)]);
        apply_structural_wb(&mut wb, 0, &Structural::DeleteCols { at: 2, n: 2 });
        assert_eq!(shifts(&plans(&wb).unwrap()[0]), [(1, 1, false)]);
        apply_structural_wb(&mut wb, 0, &Structural::DeleteCols { at: 1, n: 1 });
        assert!(plans(&wb).unwrap()[0].is_empty());

        let rows_only = without_column_ops(&wb);
        assert_eq!(rows_only.biff8_row_ops.len(), 1);
        assert_eq!(rows_only.pivot_shifts.len(), 1);
        // A journal which does not explain the moved columns must not be replayed.
        wb.biff8_row_ops.pop();
        assert!(plans(&wb).is_err());
    }

    #[test]
    fn column_steps_travel_beside_the_row_steps_older_clients_know() {
        let row = BiffRowOp::InsertRows { sheet_idx: 0, at: 4, count: 1 };
        let insert = BiffRowOp::InsertCols { sheet_idx: 0, at: 1, count: 2 };
        let delete = BiffRowOp::DeleteCols { sheet_idx: 1, at: 3, count: 1 };
        let journal = vec![insert, row, row.invert(), delete, insert.invert()];
        let (rows, cols) = split_axis_ops(&journal);
        assert_eq!(rows, [row, row.invert()]);
        assert_eq!(join_axis_ops(&rows, &cols), journal);

        let receipt = crate::sync::Biff8SaveReceipt::new(None, [2; 32], &journal);
        assert!(receipt.is_valid());
        assert_eq!(receipt.committed_ops(), journal);
        let text = serde_json::to_string(&receipt).unwrap();
        assert_eq!(serde_json::from_str::<crate::sync::Biff8SaveReceipt>(&text).unwrap().committed_ops(), journal);
        // Without column operations the message is the one older clients send and accept.
        let plain = crate::sync::Biff8SaveReceipt::new(None, [2; 32], &rows);
        assert!(!serde_json::to_string(&plain).unwrap().contains("committed_col_ops"));
        // Older clients would misread a column operation among the rows.
        let mut mixed = plain.clone();
        mixed.committed_row_ops.push(insert);
        assert!(!mixed.is_valid());
        let mut unordered = receipt;
        unordered.committed_col_ops.reverse();
        assert!(!unordered.is_valid());
    }
}
