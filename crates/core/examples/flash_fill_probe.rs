//! Synthetic Ctrl+E transaction and workbook probe. See scripts/flash_fill_compare.py.
//! stress ROWS [--single] [--text] [--stages] selects B2 instead of B1:Bn,
//! splits a long text field instead of amounts, and adds detailed timings respectively.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value as Json, json};
use sheetcore::flashfill::{
    FlashFillOptions, FlashFillPlan, plan_auto_flash_fill_in_workbook,
    plan_auto_flash_fill_with_options,
};
use sheetcore::tx::{CellWrite, TxIntent, WorkbookTx};
use sheetcore::undo::UndoStack;
use sheetcore::{Cell, Value, Workbook, xlsx};
use std::path::Path;
use std::time::Instant;

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.
}

#[derive(Default)]
struct CommitTimes {
    prepare_ms: f64,
    execute_ms: f64,
    history_ms: f64,
}

fn commit(
    wb: &mut Workbook,
    plan: &FlashFillPlan,
    focus: (u32, u32),
    times: &mut CommitTimes,
) -> Result<UndoStack> {
    let start = Instant::now();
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
    times.prepare_ms = elapsed_ms(start);
    let start = Instant::now();
    let tx = WorkbookTx::execute(
        wb,
        TxIntent::from_cell_batch(0, writes),
        (0, focus.0, focus.1),
    )
    .map_err(|e| anyhow::anyhow!("{}", e.message()))?;
    times.execute_ms = elapsed_ms(start);
    let start = Instant::now();
    let mut history = UndoStack::new();
    ensure!(history.push_tx(tx) > 0 && history.depth() == (1, 0));
    times.history_ms = elapsed_ms(start);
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

#[derive(Default)]
struct Stress {
    single: bool,
    text: bool,
    stages: bool,
}

impl Stress {
    fn parse(flags: &[String]) -> Result<Self> {
        let mut opts = Self::default();
        for flag in flags {
            match flag.as_str() {
                "--single" => opts.single = true,
                "--text" => opts.text = true,
                "--stages" => opts.stages = true,
                _ => bail!("unknown stress option {flag} (expected --single, --text or --stages)"),
            }
        }
        Ok(opts)
    }

    fn department(r: u32) -> &'static str {
        const DEPARTMENTS: [&str; 5] = [
            "研发中心",
            "采购",
            "销售支持部",
            "财务共享服务中心",
            "物流运营",
        ];
        DEPARTMENTS[r as usize % DEPARTMENTS.len()]
    }

    fn source(&self, r: u32) -> Value {
        let n = r + 1;
        if self.text {
            let region = ["华东", "华南沿海", "西南"][r as usize % 3];
            let department = Self::department(r);
            Value::text(format!(
                "单据编号FK{n:08}｜{region}区域分公司｜办公设备及配套服务采购项目第{n}批｜验收完成待核销｜{department}"
            ))
        } else {
            Value::text(format!("{n}元"))
        }
    }

    fn expected(&self, r: u32) -> Value {
        if self.text {
            Value::text(Self::department(r))
        } else {
            Value::Number((r + 1) as f64)
        }
    }
}

fn stress(rows: u32, opts: Stress) -> Result<Json> {
    ensure!((2..=sheetcore::sync::MAX_ROWS).contains(&rows));
    let mut wb = Workbook::new_blank();
    let start = Instant::now();
    let sh = wb.sheet_mut(0);
    for r in 0..rows {
        sh.set(
            r,
            0,
            Cell {
                value: opts.source(r),
                formula: None,
            },
        );
    }
    sh.set(
        0,
        1,
        Cell {
            value: opts.expected(0),
            formula: None,
        },
    );
    let seed_ms = elapsed_ms(start);
    let (rect, anchor) = if opts.single {
        ((1, 1, 1, 1), (1, 1))
    } else {
        ((0, 1, rows - 1, 1), (0, 1))
    };
    // The planner reports a midpoint after collecting examples. Repeated
    // midpoint callbacks during range checks must not move that boundary.
    let scan_start = std::cell::Cell::new(None);
    let midpoint = std::cell::Cell::new(None);
    let start = Instant::now();
    let progress = |done: u32, total: u32| {
        if total == rows * 2 {
            if done == 0 && scan_start.get().is_none() {
                scan_start.set(Some(elapsed_ms(start)));
            } else if done == rows && midpoint.get().is_none() {
                midpoint.set(Some(elapsed_ms(start)));
            }
        }
        true
    };
    let p = plan_auto_flash_fill_with_options(
        &wb,
        0,
        rect,
        anchor,
        None,
        None,
        FlashFillOptions {
            progress: if opts.stages { Some(&progress) } else { None },
            ..Default::default()
        },
    )
    .map_err(anyhow::Error::msg)?;
    let plan_ms = elapsed_ms(start);
    ensure!(p.writes.len() == rows as usize - 1 && p.unmatched == 0);
    let mut times = CommitTimes::default();
    let start = Instant::now();
    let mut history = commit(&mut wb, &p, anchor, &mut times)?;
    let commit_ms = elapsed_ms(start);
    let check = |wb: &Workbook, filled: bool| -> Result<()> {
        let sh = wb.sheet(0);
        for r in 0..rows {
            let expected = if r == 0 || filled {
                opts.expected(r)
            } else {
                Value::Empty
            };
            ensure!(
                sh.value(r, 1) == expected,
                "B{} mismatch, filled={filled}",
                r + 1
            );
            ensure!(sh.value(r, 0) == opts.source(r), "A{} changed", r + 1);
        }
        Ok(())
    };
    let start = Instant::now();
    check(&wb, true)?;
    let check_commit_ms = elapsed_ms(start);
    let start = Instant::now();
    replay(&mut wb, &mut history, false)?;
    let undo_ms = elapsed_ms(start);
    let start = Instant::now();
    check(&wb, false)?;
    let check_undo_ms = elapsed_ms(start);
    let start = Instant::now();
    replay(&mut wb, &mut history, true)?;
    let redo_ms = elapsed_ms(start);
    let start = Instant::now();
    check(&wb, true)?;
    let check_redo_ms = elapsed_ms(start);
    let mut result = json!({"rows":rows,"writes":p.writes.len(),"seed_ms":seed_ms,"plan_ms":plan_ms,
        "commit_ms":commit_ms,"undo_ms":undo_ms,"redo_ms":redo_ms,"all_rows_verified":true});
    if opts.single || opts.text || opts.stages {
        result["selection"] = json!(if opts.single { "single" } else { "range" });
        result["input"] = json!(if opts.text { "text" } else { "amount" });
        result["rule"] = json!(p.rule.label());
        result["needs_confirmation"] = json!(p.needs_confirmation);
    }
    if opts.stages {
        result["stages_ms"] = json!({
            "locate_range": scan_start.get(),
            "scan_examples": midpoint.get().zip(scan_start.get()).map(|(mid, begin)| mid - begin),
            "infer_and_generate": midpoint.get().map(|mid| plan_ms - mid),
            "prepare_writes": times.prepare_ms, "execute_tx": times.execute_ms,
            "push_history": times.history_ms, "check_commit": check_commit_ms,
            "check_undo": check_undo_ms, "check_redo": check_redo_ms,
        });
    }
    Ok(result)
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
        let mut history = commit(&mut wb, &p, (2, 1), &mut CommitTimes::default())?;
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
        [mode, n, flags @ ..] if mode == "stress" => stress(n.parse()?, Stress::parse(flags)?)?,
        [mode, input, output] if mode == "workbook" => {
            workbook(Path::new(input), Path::new(output))?
        }
        _ => bail!(
            "expected stress ROWS [--single] [--text] [--stages] or workbook INPUT.xlsx OUTPUT.xlsx"
        ),
    };
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
