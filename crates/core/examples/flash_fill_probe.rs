//! Synthetic Ctrl+E transaction and workbook probe. See scripts/flash_fill_compare.py.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value as Json, json};
use sheetcore::flashfill::{FlashFillPlan, plan_auto_flash_fill_in_workbook};
use sheetcore::tx::{CellWrite, TxIntent, WorkbookTx};
use sheetcore::undo::UndoStack;
use sheetcore::{Cell, Value, Workbook, xlsx};
use std::path::Path;
use std::time::Instant;

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.
}

fn commit(wb: &mut Workbook, plan: &FlashFillPlan) -> Result<UndoStack> {
    let mut writes = Vec::with_capacity(plan.writes.len());
    for w in &plan.writes {
        let write = if let Some(fmt) = &w.auto_format {
            let base = wb.sheet(0).style_of(w.row, w.col);
            let mut style = wb.styles.get(base).clone();
            style.format.clone_from(fmt);
            let id = wb.styles.intern_derived(base, style.clone());
            ensure!(*wb.styles.get(id) == style, "style table at capacity");
            CellWrite::cell_and_style(w.row, w.col, w.cell.clone(), id)
        } else {
            CellWrite::cell(w.row, w.col, w.cell.clone())
        };
        writes.push(write);
    }
    let tx = WorkbookTx::execute(wb, TxIntent::from_cell_batch(0, writes), (0, 2, 1))
        .map_err(|e| anyhow::anyhow!("{}", e.message()))?;
    let mut history = UndoStack::new();
    ensure!(history.push_tx(tx) > 0 && history.depth() == (1, 0));
    Ok(history)
}

fn replay(wb: &mut Workbook, history: &mut UndoStack, redo: bool) -> Result<()> {
    let applied = if redo {
        history.redo_workbook(wb, |_, _, _, _| true)
    } else {
        history.undo_workbook(wb, |_, _, _, _| true)
    };
    let applied = applied.context("transaction replay failed")?;
    ensure!(applied.skipped == 0, "skipped {} changes", applied.skipped);
    ensure!(history.depth() == if redo { (1, 0) } else { (0, 1) });
    Ok(())
}

fn stress(rows: u32) -> Result<Json> {
    ensure!((2..=sheetcore::sync::MAX_ROWS).contains(&rows));
    let mut wb = Workbook::new_blank();
    let start = Instant::now();
    let sh = wb.sheet_mut(0);
    for r in 0..rows {
        sh.set(
            r,
            0,
            Cell {
                value: Value::text(format!("{}元", r + 1)),
                formula: None,
            },
        );
    }
    sh.set(
        0,
        1,
        Cell {
            value: Value::Number(1.),
            formula: None,
        },
    );
    let seed_ms = elapsed_ms(start);
    let start = Instant::now();
    let p = plan_auto_flash_fill_in_workbook(&wb, 0, (0, 1, rows - 1, 1), (0, 1), None, None)
        .map_err(anyhow::Error::msg)?;
    let plan_ms = elapsed_ms(start);
    ensure!(p.writes.len() == rows as usize - 1 && p.unmatched == 0);
    let start = Instant::now();
    let mut history = commit(&mut wb, &p)?;
    let commit_ms = elapsed_ms(start);
    let check = |wb: &Workbook, filled: bool| -> Result<()> {
        let sh = wb.sheet(0);
        for r in 0..rows {
            let expected = if r == 0 || filled {
                Value::Number((r + 1) as f64)
            } else {
                Value::Empty
            };
            ensure!(
                sh.value(r, 1) == expected,
                "B{} mismatch, filled={filled}",
                r + 1
            );
            ensure!(
                sh.value(r, 0) == Value::text(format!("{}元", r + 1)),
                "A{} changed",
                r + 1
            );
        }
        Ok(())
    };
    check(&wb, true)?;
    let start = Instant::now();
    replay(&mut wb, &mut history, false)?;
    let undo_ms = elapsed_ms(start);
    check(&wb, false)?;
    let start = Instant::now();
    replay(&mut wb, &mut history, true)?;
    let redo_ms = elapsed_ms(start);
    check(&wb, true)?;
    Ok(
        json!({"rows":rows,"writes":p.writes.len(),"seed_ms":seed_ms,"plan_ms":plan_ms,
        "commit_ms":commit_ms,"undo_ms":undo_ms,"redo_ms":redo_ms,"all_rows_verified":true}),
    )
}

fn capture(wb: &Workbook, last: u32) -> Json {
    let sh = wb.sheet(0);
    let mut records = Vec::new();
    for row in 1..=last {
        let fmt = &wb.styles.get(sh.style_of(row, 1)).format;
        let (kind, raw) = match sh.value(row, 1) {
            Value::Number(n) => ("number", json!(n)),
            Value::Text(s) => ("text", json!(s.to_string())),
            Value::Empty => ("empty", Json::Null),
            other => ("other", json!(format!("{other:?}"))),
        };
        records.push(
            json!({"value":raw,"type":kind,"display":wb.display_cell(0,row,1),
            "format":if fmt.is_empty() {"General"} else {fmt.as_str()},
            "formula":sh.input_state(row,1).is_formula(),
            "hidden":sh.hidden_rows.contains(&row)||sh.hidden_rows_user.contains(&row)}),
        );
    }
    json!(records)
}

fn workbook(input: &Path, output: &Path) -> Result<Json> {
    ensure!(!output.exists(), "refusing to replace {}", output.display());
    let mut wb = xlsx::load(input)?;
    let last = wb.sheet(0).used_bounds().context("empty fixture")?.2;
    let before = capture(&wb, last);
    let p = plan_auto_flash_fill_in_workbook(&wb, 0, (2, 1, 2, 1), (2, 1), None, None)
        .map_err(anyhow::Error::msg)?;
    let mut undo = false;
    if !p.writes.is_empty() {
        let mut history = commit(&mut wb, &p)?;
        let after = capture(&wb, last);
        replay(&mut wb, &mut history, false)?;
        ensure!(
            before == capture(&wb, last),
            "undo changed values, formats or hidden rows"
        );
        replay(&mut wb, &mut history, true)?;
        ensure!(after == capture(&wb, last), "redo mismatch");
        undo = true;
    }
    let after = capture(&wb, last);
    xlsx::save_atomic(output, &wb)?;
    let reopened = capture(&xlsx::load(output)?, last);
    Ok(
        json!({"before":before,"after":after,"reopened":reopened,"roundtrip":after==reopened,
        "undo_redo":undo,"rule":p.rule.label(),"writes":p.writes.len(),"unmatched":p.unmatched,
        "needs_confirmation":p.needs_confirmation}),
    )
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [mode, n] if mode == "stress" => stress(n.parse()?)?,
        [mode, input, output] if mode == "workbook" => {
            workbook(Path::new(input), Path::new(output))?
        }
        _ => bail!("expected stress ROWS or workbook INPUT.xlsx OUTPUT.xlsx"),
    };
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
