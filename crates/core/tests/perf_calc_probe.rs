//! Release-mode profiling probe for CELLAN calculation engine, incremental recalc,
//! structural ops, undo/redo, pivot tables, sort/filter, conditional formatting, and search.
//!
//! Run with:
//!   cargo test --release --offline -p sheetcore --test perf_calc_probe <test_name> -- --ignored --nocapture

use sheetcore::cf::{self, CfStats, RuleIndex};
use sheetcore::data_tools::{
    MultiSortPlan, SortKey, SortMode, plan_large_sort_multi_with_context, sort_multi,
};
use sheetcore::formula::deps::{CellKey, Deps};
use sheetcore::formula;
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::pivot::GroupBy;
use sheetcore::pivot_engine;
use sheetcore::refs;
use sheetcore::search::{self, SearchOpts, SearchOrder};
use sheetcore::sort_filter::{self, CmpOp, Criterion, Filter, FilterColumn};
use sheetcore::structural::{self, Structural};
use sheetcore::undo::{Action, UndoStack, snapshot_structure};
use sheetcore::{xls_read, xls_write, xlsx};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

const XLSX_CORPUS: &[(&str, &str)] = &[
    ("01_formula_engine", r"D:\CELLAN-acceptance\01_formula_engine.xlsx"),
    ("02_rendering_layout", r"D:\CELLAN-acceptance\02_rendering_layout.xlsx"),
    ("03_data_pivots", r"D:\CELLAN-acceptance\03_data_pivots.xlsx"),
    ("perf_sheet_5m", r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx"),
    (
        "Excel_reference_20k",
        r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\Excel_reference.xlsx",
    ),
];

fn with_roundtrip_pair(
    parent: &Path,
    stem: &str,
    input: &Workbook,
    before_write: impl FnOnce(&Path, &Path),
    compare: impl FnOnce(&Workbook, &Workbook),
) -> anyhow::Result<()> {
    let round = tempfile::tempdir_in(parent)?;
    let control = round.path().join(format!("{stem}.xlsx"));
    let candidate = round.path().join(format!("{stem}.xls"));
    before_write(&control, &candidate);
    xlsx::save(&control, input)?;
    let start = Instant::now();
    xls_write::write(&candidate, input)?;
    let write_ms = ms(start.elapsed());
    let start = Instant::now();
    let biff = xls_read::load(&candidate)?;
    let read_ms = ms(start.elapsed());
    let ooxml = xlsx::load(&control)?;
    println!("\n>>> Round-tripped {stem}.xls: write={write_ms:.2}ms read={read_ms:.2}ms");
    compare(&ooxml, &biff);
    round.close()?;
    Ok(())
}

fn benchmark_pair(stem: &str, input: &Workbook) {
    with_roundtrip_pair(&std::env::temp_dir(), stem, input, |_, _| {}, |control, biff| {
        benchmark_recalc_suite(&format!("{stem}.xls [BIFF8]"), biff);
        benchmark_recalc_suite(&format!("{stem}.xlsx [OOXML control]"), control);
    }).unwrap_or_else(|error| panic!("cannot compare this round of {stem}: {error:#}"));
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn parse_raw_flag(val: Option<&str>) -> bool {
    matches!(val, Some("1") | Some("true") | Some("TRUE") | Some("yes") | Some("YES"))
}

/// Raw sheet names, CF rule expressions/literals, and formula text are redacted by default
/// so manual timing logs never leak business content. Set `CELLAN_CALC_PROBE_RAW=1` to opt in.
fn probe_raw_enabled() -> bool {
    parse_raw_flag(std::env::var("CELLAN_CALC_PROBE_RAW").ok().as_deref())
}

fn fmt_sheet_label(si: usize, name: &str, raw: bool) -> String {
    if raw {
        format!("sheet#{si} ({name:?})")
    } else {
        format!("sheet#{si}")
    }
}

fn fmt_pivot_label(pi: usize, name: &str, src_si: usize, src_sheet: &str, raw: bool) -> String {
    if raw {
        format!("pivot#{pi} ({name:?}) src=sheet#{src_si} ({src_sheet:?})")
    } else {
        format!("pivot#{pi} src=sheet#{src_si}")
    }
}

fn formula_kind(f: &str) -> &'static str {
    let body = f.trim().trim_start_matches('=').trim();
    if body.is_empty() {
        return "empty";
    }
    let ident_len = body
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'.')
        .count();
    if ident_len > 0 && body.as_bytes().get(ident_len) == Some(&b'(') {
        let func = &body[..ident_len];
        if func.eq_ignore_ascii_case("VLOOKUP")
            || func.eq_ignore_ascii_case("HLOOKUP")
            || func.eq_ignore_ascii_case("XLOOKUP")
            || func.eq_ignore_ascii_case("LOOKUP")
            || func.eq_ignore_ascii_case("INDEX")
            || func.eq_ignore_ascii_case("MATCH")
            || func.eq_ignore_ascii_case("XMATCH")
        {
            "lookup"
        } else if func.eq_ignore_ascii_case("SUMIFS")
            || func.eq_ignore_ascii_case("SUMIF")
            || func.eq_ignore_ascii_case("COUNTIFS")
            || func.eq_ignore_ascii_case("COUNTIF")
            || func.eq_ignore_ascii_case("AVERAGEIFS")
            || func.eq_ignore_ascii_case("AVERAGEIF")
            || func.eq_ignore_ascii_case("SUMPRODUCT")
        {
            "cond_agg"
        } else if func.eq_ignore_ascii_case("SUM")
            || func.eq_ignore_ascii_case("AVERAGE")
            || func.eq_ignore_ascii_case("MIN")
            || func.eq_ignore_ascii_case("MAX")
            || func.eq_ignore_ascii_case("COUNT")
            || func.eq_ignore_ascii_case("COUNTA")
            || func.eq_ignore_ascii_case("SUBTOTAL")
            || func.eq_ignore_ascii_case("AGGREGATE")
        {
            "agg"
        } else if func.eq_ignore_ascii_case("IF")
            || func.eq_ignore_ascii_case("IFS")
            || func.eq_ignore_ascii_case("IFERROR")
            || func.eq_ignore_ascii_case("IFNA")
            || func.eq_ignore_ascii_case("SWITCH")
        {
            "branch"
        } else {
            "call"
        }
    } else if body.starts_with('"') {
        "text_literal"
    } else if body.as_bytes()[0].is_ascii_digit() {
        "number_expr"
    } else {
        "expr"
    }
}

fn fmt_formula_summary(f: &str, max_raw_chars: Option<usize>, raw: bool) -> String {
    let kind = formula_kind(f);
    let char_len = f.chars().count();
    if raw {
        let shown: String = match max_raw_chars {
            Some(limit) => f.chars().take(limit).collect(),
            None => f.to_owned(),
        };
        format!("kind={kind} len={char_len} raw={shown:?}")
    } else {
        format!("kind={kind} len={char_len}")
    }
}

fn cf_kind_tag(kind: &cf::CfKind) -> &'static str {
    match kind {
        cf::CfKind::CellIs { .. } => "CellIs",
        cf::CfKind::Text { .. } => "Text",
        cf::CfKind::TextMatch { .. } => "TextMatch",
        cf::CfKind::TimePeriod { .. } => "TimePeriod",
        cf::CfKind::Blanks { .. } => "Blanks",
        cf::CfKind::Errors { .. } => "Errors",
        cf::CfKind::Dup { .. } => "Dup",
        cf::CfKind::Top { .. } => "Top",
        cf::CfKind::Avg { .. } => "Avg",
        cf::CfKind::Expr { .. } => "Expr",
        cf::CfKind::Scale { .. } => "Scale",
        cf::CfKind::Bar { .. } => "Bar",
        cf::CfKind::IconSet { .. } => "IconSet",
    }
}

fn format_cf_block_line(bi: usize, blk: &cf::CfBlock, raw: bool) -> String {
    if raw {
        let rules: Vec<String> = blk.rules.iter().map(|r| format!("{:?}", r.kind)).collect();
        format!("  CF block {bi}: ranges={:?} rules={rules:?}", blk.ranges)
    } else {
        let kinds: Vec<&'static str> = blk.rules.iter().map(|r| cf_kind_tag(&r.kind)).collect();
        format!(
            "  CF block {bi}: ranges={} rules={} kinds={kinds:?}",
            blk.ranges.len(),
            blk.rules.len()
        )
    }
}

fn format_inc_recalc_formula_line(
    f_key: CellKey,
    clos_sz: usize,
    dt_upd: f64,
    dt_dirty: f64,
    eval_n: usize,
    f_text: &str,
    raw: bool,
) -> String {
    let summary = fmt_formula_summary(f_text, Some(60), raw);
    format!(
        "  [IncRecalc:formula] sheet#{} R{}C{} key={f_key:?} closure={clos_sz} update_cell={dt_upd:.2}ms recalc_dirty={dt_dirty:.2}ms (eval={eval_n}) {summary}",
        f_key.0,
        f_key.1 + 1,
        f_key.2 + 1
    )
}

fn format_deep_dive_slow_formula_line(
    si: usize,
    r: u32,
    c: u32,
    dt: f64,
    reads: Option<usize>,
    f_text: &str,
    max_raw_chars: Option<usize>,
    raw: bool,
) -> String {
    let summary = fmt_formula_summary(f_text, max_raw_chars, raw);
    match reads {
        Some(n) => format!(
            "    {dt:>7.2}ms sheet#{si} R{}C{} reads={n:<8} {summary}",
            r + 1,
            c + 1
        ),
        None => format!("    {dt:>7.2}ms sheet#{si} R{}C{} {summary}", r + 1, c + 1),
    }
}

fn format_empty_cached_formula_line(
    si: usize,
    r: u32,
    c: u32,
    f_text: Option<&str>,
    raw: bool,
) -> String {
    let summary = f_text
        .map(|f| fmt_formula_summary(f, None, raw))
        .unwrap_or_else(|| "kind=none len=0".to_owned());
    format!("  empty cached formula: sheet#{si} R{}C{} {summary}", r + 1, c + 1)
}

fn format_anatomy_report(label: &str, wb: &Workbook, raw: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let mut total_cells = 0usize;
    let mut total_formulas = 0usize;
    let mut total_arrays = 0usize;
    let mut total_spills = 0usize;
    let mut total_cf_blocks = 0usize;
    let mut total_cf_rules = 0usize;
    let mut total_tables = 0usize;
    let mut total_merges = 0usize;
    let mut total_filters = 0usize;

    let _ = writeln!(out, "\n======================================================================");
    let _ = writeln!(out, "WORKBOOK: {label}");
    let _ = writeln!(
        out,
        "  sheets={} styles={} names={} pivots={} links={} calc_manual={} calc_iterate={} load_incomplete={}",
        wb.sheets.len(),
        wb.styles.len(),
        wb.names.len(),
        wb.pivots.len(),
        wb.links.len(),
        wb.calc_manual,
        wb.calc_iterate,
        wb.load_incomplete
    );
    for (si, sh) in wb.sheets.iter().enumerate() {
        let cells = sh.len();
        let formulas = sh.formula_count();
        let bounds = sh.used_bounds();
        let cf_rules: usize = sh.cf.blocks.iter().map(|b| b.rules.len()).sum();
        total_cells += cells;
        total_formulas += formulas;
        total_arrays += sh.arrays.len();
        total_spills += sh.spill_shapes.len();
        total_cf_blocks += sh.cf.blocks.len();
        total_cf_rules += cf_rules;
        total_tables += sh.tables.len();
        total_merges += sh.merges.len();
        if sh.filter.is_some() {
            total_filters += 1;
        }
        if cells > 0 || formulas > 0 || cf_rules > 0 || !sh.tables.is_empty() || sh.filter.is_some() {
            let sheet_lbl = fmt_sheet_label(si, &sh.name, raw);
            let _ = writeln!(
                out,
                "  [{sheet_lbl}] bounds={bounds:?} cells={cells} formulas={formulas} arrays={} spill_shapes={} dyn_decls={} cf={}/{cf_rules} tables={} filter={} merges={}",
                sh.arrays.len(),
                sh.spill_shapes.len(),
                sh.dynamic_formula_declarations().len(),
                sh.cf.blocks.len(),
                sh.tables.len(),
                sh.filter.is_some(),
                sh.merges.len(),
            );
        }
    }
    let _ = write!(
        out,
        "  TOTAL: cells={total_cells} formulas={total_formulas} arrays={total_arrays} spills={total_spills} cf={total_cf_blocks}/{total_cf_rules} tables={total_tables} filters={total_filters} merges={total_merges}"
    );
    out
}

fn print_anatomy(label: &str, wb: &Workbook) {
    println!("{}", format_anatomy_report(label, wb, probe_raw_enabled()));
}

fn find_high_fanout_inputs(wb: &Workbook, deps: &Deps) -> (Option<CellKey>, Option<(CellKey, usize)>, Option<(CellKey, usize, String)>) {
    // 1) Leaf/isolated cell: pick an empty cell far from used bounds on sheet 0
    let leaf = Some((0usize, 900_000u32, 100u32));

    // 2) Candidate upstream inputs: sample non-formula cells referenced directly or via ranges.
    // To avoid scanning millions of cells, pick up to 200 candidate non-formula cells across sheets
    // (early rows/cols + cells explicitly referenced in formulas).
    let mut candidates: Vec<CellKey> = Vec::new();
    let mut seen: HashSet<CellKey> = HashSet::new();
    for (si, sh) in wb.sheets.iter().enumerate() {
        let mut taken = 0usize;
        for (k, cell) in sh.iter() {
            if cell.formula.is_none() && matches!(cell.value, Value::Number(_) | Value::Text(_)) {
                if seen.insert((si, k.row, k.col)) {
                    candidates.push((si, k.row, k.col));
                    taken += 1;
                    if taken >= 40 {
                        break;
                    }
                }
            }
        }
    }
    // Also sample a few non-formula cells from rows 1, 2, 5, 10, 50, 100 across cols 0..15 of every sheet
    for (si, sh) in wb.sheets.iter().enumerate() {
        for &r in &[0u32, 1, 2, 3, 5, 10, 20, 50, 100, 500] {
            for c in 0..12u32 {
                if let Some(cell) = sh.get(r, c) {
                    if cell.formula.is_none() && !matches!(cell.value, Value::Empty) {
                        if seen.insert((si, r, c)) {
                            candidates.push((si, r, c));
                        }
                    }
                }
            }
        }
    }

    let mut best_input: Option<(CellKey, usize)> = None;
    for key in candidates {
        let n = deps.edit_closure(&[key]).len();
        if best_input.map_or(true, |(_, best_n)| n > best_n) {
            best_input = Some((key, n));
        }
    }

    // 3) Sample a formula cell (prefer one with lookup/conditional aggregate or largest downstream)
    let mut best_formula: Option<(CellKey, usize, String)> = None;
    let mut checked_f = 0usize;
    for (si, sh) in wb.sheets.iter().enumerate() {
        for (k, view) in sh.formula_cells() {
            if let Some(fref) = view.formula_ref() {
                let f = fref.as_cow();
                let key = (si, k.row, k.col);
                let u = f.to_ascii_uppercase();
                let interesting = u.contains("SUMIFS")
                    || u.contains("VLOOKUP")
                    || u.contains("XLOOKUP")
                    || u.contains("INDEX")
                    || u.contains("SUMIF")
                    || u.contains("COUNTIF");
                if interesting || checked_f < 60 {
                    let n = deps.edit_closure(&[key]).len();
                    if best_formula.as_ref().map_or(true, |(_, bn, _)| n > *bn) {
                        best_formula = Some((key, n, f.into_owned()));
                    }
                    checked_f += 1;
                    if checked_f >= 200 {
                        break;
                    }
                }
            }
        }
    }
    (leaf, best_input, best_formula)
}

fn toggle_input_cell(wb: &mut Workbook, key: CellKey, step: usize) {
    let cur = wb.sheet(key.0).value(key.1, key.2);
    let next = match cur {
        Value::Number(n) => Value::Number(if step % 2 == 0 { n + 1.0 } else { n - 1.0 }),
        Value::Text(s) => Value::Text(if step % 2 == 0 {
            format!("{s}_probe").into()
        } else {
            s.trim_end_matches("_probe").into()
        }),
        _ => Value::Number((step as f64) + 42.0),
    };
    wb.sheet_mut(key.0).set(key.1, key.2, Cell { value: next, formula: None });
}

fn benchmark_recalc_suite(label: &str, wb_loaded: &Workbook) {
    print_anatomy(label, wb_loaded);

    // 1. Cold Deps builds
    let t0 = Instant::now();
    let deps_cold = Deps::build(wb_loaded);
    let dt_deps_cold = ms(t0.elapsed());

    let t0 = Instant::now();
    let deps_cached = Deps::build_with_cached_baseline(wb_loaded, true);
    let dt_deps_cached = ms(t0.elapsed());

    let t0 = Instant::now();
    let (deps_open, open_plan) = Deps::build_for_cached_open(wb_loaded, Vec::new());
    let dt_deps_open = ms(t0.elapsed());

    println!(
        "  [Deps] build={dt_deps_cold:.2}ms | build_with_cached_baseline={dt_deps_cached:.2}ms (supports_structural={}) | build_for_cached_open={dt_deps_open:.2}ms (plan={open_plan:?}) | requires_full_recalc={} is_empty={}",
        deps_cached.supports_structural(wb_loaded),
        deps_cold.requires_full_recalc(),
        deps_cold.is_empty(),
    );
    drop(deps_open);
    drop(deps_cached);

    // 2. Full recalc_all_force (cold on fresh clone + warm 2nd run)
    let mut wb = wb_loaded.clone();
    let t0 = Instant::now();
    formula::recalc_all_force(&mut wb);
    let dt_full_1 = ms(t0.elapsed());

    let t0 = Instant::now();
    formula::recalc_all_force(&mut wb);
    let dt_full_2 = ms(t0.elapsed());

    // Largest formula sheet recalc_sheet
    let best_sh = wb
        .sheets
        .iter()
        .enumerate()
        .max_by_key(|(_, s)| s.formula_count())
        .map(|(i, s)| (i, s.formula_count()));
    let mut sh_recalc_str = String::from("n/a");
    if let Some((si, fc)) = best_sh {
        if fc > 0 {
            let mut wb_sh = wb.clone();
            let t0 = Instant::now();
            let n = formula::recalc_sheet(&mut wb_sh, si);
            let dt = ms(t0.elapsed());
            sh_recalc_str = format!("sheet[{si}]({fc} fml)={dt:.2}ms (eval={n})");
        }
    }

    let t0 = Instant::now();
    let deps_after = Deps::build_after_recalc(&wb);
    let dt_deps_after = ms(t0.elapsed());

    println!(
        "  [FullRecalc] cold={dt_full_1:.2}ms | warm={dt_full_2:.2}ms | recalc_sheet: {sh_recalc_str} | Deps::build_after_recalc={dt_deps_after:.2}ms (requires_full={})",
        deps_after.requires_full_recalc()
    );

    // 3. Incremental recalc_dirty
    let (leaf, best_input, best_formula) = find_high_fanout_inputs(&wb, &deps_after);

    if let Some(leaf_key) = leaf {
        let mut wb_inc = wb.clone();
        wb_inc.sheet_mut(leaf_key.0).set(
            leaf_key.1,
            leaf_key.2,
            Cell { value: Value::Number(123.0), formula: None },
        );
        let t0 = Instant::now();
        let clos = deps_after.edit_closure(&[leaf_key]);
        let dt_clos = ms(t0.elapsed());
        let t0 = Instant::now();
        let n = formula::recalc_dirty(&mut wb_inc, &deps_after, &[leaf_key]);
        let dt_dirty = ms(t0.elapsed());
        println!(
            "  [IncRecalc:leaf] key={leaf_key:?} closure={} ({dt_clos:.2}ms) recalc_dirty={dt_dirty:.2}ms (eval={n})",
            clos.len()
        );
    }

    if let Some((in_key, clos_sz)) = best_input {
        let mut wb_inc = wb.clone();
        let t0 = Instant::now();
        let _clos = deps_after.edit_closure(&[in_key]);
        let dt_clos = ms(t0.elapsed());
        let mut times = Vec::new();
        let mut eval_n = 0usize;
        for step in 0..3 {
            toggle_input_cell(&mut wb_inc, in_key, step);
            let t0 = Instant::now();
            eval_n = formula::recalc_dirty(&mut wb_inc, &deps_after, &[in_key]);
            times.push(ms(t0.elapsed()));
        }
        println!(
            "  [IncRecalc:upstream] key={in_key:?} closure={clos_sz} ({dt_clos:.2}ms) recalc_dirty=[{:.2}, {:.2}, {:.2}]ms (eval={eval_n})",
            times[0], times[1], times[2]
        );
    }

    if let Some((f_key, clos_sz, f_text)) = best_formula {
        let mut wb_inc = wb.clone();
        let mut deps_mut = deps_after.clone();
        let modified = format!("=({})+0", f_text.trim_start_matches('='));
        wb_inc.sheet_mut(f_key.0).set(
            f_key.1,
            f_key.2,
            Cell { value: Value::Empty, formula: Some(modified.into()) },
        );
        let t0 = Instant::now();
        deps_mut.update_cell(&wb_inc, f_key);
        let dt_upd = ms(t0.elapsed());
        let t0 = Instant::now();
        let n = formula::recalc_dirty(&mut wb_inc, &deps_mut, &[f_key]);
        let dt_dirty = ms(t0.elapsed());
        println!(
            "{}",
            format_inc_recalc_formula_line(
                f_key,
                clos_sz,
                dt_upd,
                dt_dirty,
                n,
                &f_text,
                probe_raw_enabled(),
            )
        );
    }
}

#[test]
#[ignore]
fn probe_01_recalc_xlsx() {
    for &(label, path_str) in XLSX_CORPUS {
        let path = Path::new(path_str);
        if !path.exists() {
            println!("SKIP missing: {path_str}");
            continue;
        }
        let t0 = Instant::now();
        let (wb, diag) = xlsx::load_diag(path).expect("load_diag failed");
        println!(
            "\n>>> Loaded {label} in {:.2}ms (problems={})",
            ms(t0.elapsed()),
            diag.problems.len()
        );
        benchmark_recalc_suite(label, &wb);
    }
}

#[test]
#[ignore]
fn probe_02_recalc_xls() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // 1) Real XLS fixtures
    let fixtures = [
        ("real_excel.xls", r"tests\fixtures\real_excel.xls"),
        ("office_real.xls", r"tests\fixtures\office-compat\real.xls"),
        ("features.xls", r"tests\fixtures\qa01\formats\features.xls"),
        ("metadata.xls", r"tests\fixtures\office-compat\metadata.xls"),
        (
            "gb2312_cf.xls",
            r"tests\fixtures\office-compat\gb2312-double-underline-validation-cf.xls",
        ),
    ];
    for &(label, rel) in &fixtures {
        let p = manifest_dir.join(rel);
        if !p.exists() {
            println!("SKIP missing fixture: {}", p.display());
            continue;
        }
        let t0 = Instant::now();
        match xls_read::load(&p) {
            Ok(wb) => {
                println!("\n>>> Loaded XLS fixture {label} in {:.2}ms", ms(t0.elapsed()));
                benchmark_recalc_suite(label, &wb);
            }
            Err(e) => println!("ERR loading {label}: {e}"),
        }
    }

    // 2) Scaled BIFF8-compatible round-trip workbooks (XLSX vs XLS side-by-side)
    // (a) perf_sheet_5m trimmed to <=256 cols (drops stray col >= 256 in -202506)
    if let Ok(mut wb_src) = xlsx::load(Path::new(r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx")) {
        for sh in &mut wb_src.sheets {
            sh.clear_cells_rect(0, 256, 1_048_575, 16_383);
            sh.clear_cells_rect(65_536, 0, 1_048_575, 255);
            sh.styles.remove_rect(0, 256, 1_048_575, 16_383);
            sh.col_styles.retain(|&c, _| c < 256);
            sh.cf.blocks.clear(); // focus on calc/deps parity
        }
        wb_src.pivots.clear();
        benchmark_pair("rt_perf_sheet_5m", &wb_src);
    }

    // (b) 01_formula_engine heavy BIFF8-compatible formula sheets (~72k formulas!)
    if let Ok(wb_full) = xlsx::load(Path::new(r"D:\CELLAN-acceptance\01_formula_engine.xlsx")) {
        let mut wb_sub = Workbook::new_blank();
        wb_sub.sheets.clear();
        let keep_names = ["控制参数", "输入流水", "跨表依赖", "深度依赖链", "混合锚定"];
        for sh in &wb_full.sheets {
            if keep_names.contains(&sh.name.as_str()) {
                let mut cloned = sh.clone();
                cloned.tables.clear();
                cloned.filter = None;
                wb_sub.sheets.push(cloned);
            }
        }
        wb_sub.styles = wb_full.styles.clone();
        // Keep workbook-scoped names pointing to kept sheets
        for (name, scope, formula) in &wb_full.names {
            if scope.is_none() && keep_names.iter().any(|k| formula.contains(k)) {
                wb_sub.names.push((name.clone(), None, formula.clone()));
            }
        }
        formula::recalc_all_force(&mut wb_sub);
        benchmark_pair("rt_01_heavy72k", &wb_sub);
    }

    // (c) 03_data_pivots heavy BIFF8-compatible lookup/aggregate sheets (27k formulas + 15k tx rows)
    if let Ok(wb_full) = xlsx::load(Path::new(r"D:\CELLAN-acceptance\03_data_pivots.xlsx")) {
        let mut wb_sub = Workbook::new_blank();
        wb_sub.sheets.clear();
        let keep_names = ["运营总览", "月度矩阵", "复杂联查", "交易明细", "客户主数据", "商品主数据", "地区字典"];
        for sh in &wb_full.sheets {
            if keep_names.contains(&sh.name.as_str()) {
                let mut cloned = sh.clone();
                cloned.clear_cells_rect(15_000, 0, 1_048_575, 16_383);
                cloned.styles.remove_rect(15_000, 0, 1_048_575, 16_383);
                cloned.tables.clear();
                cloned.filter = None;
                wb_sub.sheets.push(cloned);
            }
        }
        wb_sub.styles = wb_full.styles.clone();
        for (name, scope, formula) in &wb_full.names {
            if scope.is_none() && keep_names.iter().any(|k| formula.contains(k)) {
                let f = formula.replace("65546", "15000");
                wb_sub.names.push((name.clone(), None, f));
            }
        }
        formula::recalc_all_force(&mut wb_sub);
        benchmark_pair("rt_03_lookup27k", &wb_sub);
    }
}

#[test]
#[ignore]
fn probe_03_structural_and_undo() {
    let cancel = AtomicBool::new(false);
    for &(label, path_str) in XLSX_CORPUS {
        let path = Path::new(path_str);
        if !path.exists() {
            continue;
        }
        let (wb_orig, _) = xlsx::load_diag(path).expect("load_diag");
        let deps_orig = Deps::build_with_cached_baseline(&wb_orig, true);

        // Pick largest sheet by cells+formulas
        let target_si = wb_orig
            .sheets
            .iter()
            .enumerate()
            .max_by_key(|(_, s)| s.len() + s.formula_count() * 2)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let bounds = wb_orig.sheet(target_si).used_bounds().unwrap_or((0, 0, 10, 5));
        let mid_row = ((bounds.0 + bounds.2) / 2).max(5);

        let raw = probe_raw_enabled();
        println!("\n======================================================================");
        println!(
            "STRUCTURAL & UNDO: {label} | target={} cells={} formulas={} bounds={bounds:?} supports_structural={}",
            fmt_sheet_label(target_si, &wb_orig.sheet(target_si).name, raw),
            wb_orig.sheet(target_si).len(),
            wb_orig.sheet(target_si).formula_count(),
            deps_orig.supports_structural(&wb_orig)
        );

        let ops: Vec<(&str, Structural)> = vec![
            ("InsertRows(at=5,n=1)", Structural::InsertRows { at: 5, n: 1 }),
            ("InsertRows(at=mid,n=10)", Structural::InsertRows { at: mid_row, n: 10 }),
            ("DeleteRows(at=5,n=1)", Structural::DeleteRows { at: 5, n: 1 }),
            ("DeleteRows(at=5,n=100)", Structural::DeleteRows { at: 5, n: 100 }),
            ("InsertCols(at=2,n=1)", Structural::InsertCols { at: 2, n: 1 }),
            ("DeleteCols(at=2,n=1)", Structural::DeleteCols { at: 2, n: 1 }),
        ];

        for (op_name, op) in ops {
            let mut wb = wb_orig.clone();
            let mut stack = UndoStack::new();
            let t0 = Instant::now();
            let s_before = snapshot_structure(&wb, target_si, &op);
            let dt_snap_before = ms(t0.elapsed());

            let t0 = Instant::now();
            structural::apply_structural_wb(&mut wb, target_si, &op);
            let dt_apply = ms(t0.elapsed());

            let t0 = Instant::now();
            let s_after = s_before.capture_after(&wb);
            let dt_snap_after = ms(t0.elapsed());
            stack.push_structure(op.label(), s_before, s_after, (target_si, 5, 0));

            let t0 = Instant::now();
            let next_deps = deps_orig.recalc_structural(&mut wb, target_si, &op, &cancel);
            let dt_recalc = ms(t0.elapsed());
            let used_local = next_deps.is_some();

            let t0 = Instant::now();
            let _ = stack.undo_workbook(&mut wb, |_, _, _, _| true);
            let dt_undo = ms(t0.elapsed());

            let t0 = Instant::now();
            let _ = stack.redo_workbook(&mut wb, |_, _, _, _| true);
            let dt_redo = ms(t0.elapsed());

            println!(
                "  {op_name:<25} snap_b={dt_snap_before:>6.2}ms apply={dt_apply:>7.2}ms snap_a={dt_snap_after:>6.2}ms recalc_struct={dt_recalc:>7.2}ms(local={used_local}) undo={dt_undo:>6.2}ms redo={dt_redo:>6.2}ms"
            );
        }

        // Disjoint multi-interval row delete (filtered rows simulation)
        if bounds.2 > 200 {
            let mut wb = wb_orig.clone();
            let step = ((bounds.2 - bounds.0) / 500).max(2);
            let mut intervals = Vec::new();
            let mut r = bounds.0 + 2;
            while r < bounds.2 && intervals.len() < 500 {
                intervals.push((r, r));
                r += step;
            }
            let t0 = Instant::now();
            structural::delete_row_intervals_wb(&mut wb, target_si, &intervals);
            let dt_del_int = ms(t0.elapsed());
            println!(
                "  delete_row_intervals_wb({} disjoint rows): {dt_del_int:.2}ms",
                intervals.len()
            );
        }

        // Large Copy/Paste block (up to 5000 rows x 15 cols) + Undo (delta vs CoW batch)
        {
            let mut wb = wb_orig.clone();
            let r1 = bounds.0;
            let c1 = bounds.1;
            let r2 = (bounds.0 + 4_999).min(bounds.2);
            let c2 = (bounds.1 + 14).min(bounds.3);
            let dst_c = bounds.3 + 2;
            let dc = (dst_c as i64) - (c1 as i64);

            let t0 = Instant::now();
            let copied: Vec<(u32, u32, Cell, u16)> = wb
                .sheet(target_si)
                .iter_rect((r1, c1, r2, c2))
                .map(|(k, cell)| {
                    let st = wb.sheet(target_si).style_of(k.row, k.col);
                    (k.row, k.col, cell.into_owned(), st)
                })
                .collect();
            let dt_copy = ms(t0.elapsed());
            let n_copied = copied.len();

            // CoW snapshot undo path
            let t0 = Instant::now();
            let before_cow = wb.sheet(target_si).clone();
            let dt_cow_snap = ms(t0.elapsed());

            let t0 = Instant::now();
            let sh_name = wb.sheet(target_si).name.clone();
            let sh = wb.sheet_mut(target_si);
            for (r, c, mut cell, st) in copied {
                if let Some(ref f) = cell.formula {
                    cell.formula = Some(refs::translate(f, 0, dc, &sh_name).into());
                }
                let tc = (c as i64 + dc) as u32;
                sh.set(r, tc, cell);
                if st != 0 {
                    sh.set_style(r, tc, st);
                }
            }
            let dt_paste = ms(t0.elapsed());

            let t0 = Instant::now();
            let after_cow = wb.sheet(target_si).clone();
            let mut stack = UndoStack::new();
            stack.push_cow_batch("Paste", target_si, &before_cow, &after_cow, (target_si, r1, dst_c));
            let dt_push_cow = ms(t0.elapsed());

            let t0 = Instant::now();
            let _ = stack.undo(&mut wb.sheets, |_, _, _, _| true);
            let dt_undo_cow = ms(t0.elapsed());

            let t0 = Instant::now();
            let _ = stack.redo(&mut wb.sheets, |_, _, _, _| true);
            let dt_redo_cow = ms(t0.elapsed());

            println!(
                "  [CopyPaste {n_copied} cells] copy={dt_copy:.2}ms cow_snap={dt_cow_snap:.2}ms paste(+translate)={dt_paste:.2}ms push_cow={dt_push_cow:.2}ms undo={dt_undo_cow:.2}ms redo={dt_redo_cow:.2}ms"
            );
        }

        // Large Range Clear + delta capture vs clear_cells_rect
        {
            let mut wb = wb_orig.clone();
            let r1 = bounds.0;
            let c1 = bounds.1;
            let r2 = (bounds.0 + 9_999).min(bounds.2);
            let c2 = bounds.3;

            let t0 = Instant::now();
            let keys = sheetcore::undo::sparse_rect_keys(wb.sheet(target_si), r1, c1, r2, c2);
            let dt_keys = ms(t0.elapsed());

            let t0 = Instant::now();
            let deltas = sheetcore::undo::capture(wb.sheet(target_si), target_si, &keys);
            let dt_cap = ms(t0.elapsed());

            let t0 = Instant::now();
            let cleared = wb.sheet_mut(target_si).clear_cells_rect(r1, c1, r2, c2);
            let dt_clear = ms(t0.elapsed());

            let t0 = Instant::now();
            let deltas = sheetcore::undo::finish(deltas, wb.sheet(target_si));
            let dt_fin = ms(t0.elapsed());

            let mut stack = UndoStack::new();
            let t0 = Instant::now();
            stack.push(Action {
                label: "Clear".into(),
                deltas,
                focus: (target_si, r1, c1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            });
            let dt_push = ms(t0.elapsed());

            let t0 = Instant::now();
            let _ = stack.undo(&mut wb.sheets, |_, _, _, _| true);
            let dt_undo = ms(t0.elapsed());

            let t0 = Instant::now();
            let _ = stack.redo(&mut wb.sheets, |_, _, _, _| true);
            let dt_redo = ms(t0.elapsed());

            println!(
                "  [RangeClear {cleared} cells ({} keys)] sparse_keys={dt_keys:.2}ms capture={dt_cap:.2}ms clear_rect={dt_clear:.2}ms finish={dt_fin:.2}ms push={dt_push:.2}ms undo={dt_undo:.2}ms redo={dt_redo:.2}ms",
                keys.len()
            );
        }
    }
}

#[test]
#[ignore]
fn probe_04_data_ops() {
    let cancel = AtomicBool::new(false);

    // 1. PivotTable refresh / rebuild on 03_data_pivots.xlsx (and any others with pivots)
    println!("\n==================== 1. PIVOT TABLES ====================");
    for &(label, path_str) in XLSX_CORPUS {
        let path = Path::new(path_str);
        if !path.exists() {
            continue;
        }
        let (mut wb, _) = xlsx::load_diag(path).expect("load_diag");
        if wb.pivots.is_empty() {
            continue;
        }
        println!("WORKBOOK {label}: {} pivots", wb.pivots.len());
        for pi in 0..wb.pivots.len() {
            let model = wb.pivots[pi].clone();
            let src_si = wb
                .sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(&model.source_sheet))
                .unwrap_or(0);
            let src_rows = model.spec.source.2.saturating_sub(model.spec.source.0);
            let src_cols = model.spec.source.3.saturating_sub(model.spec.source.1) + 1;
            let raw = probe_raw_enabled();
            println!(
                "  [{}] ({src_rows}x{src_cols}) target=sheet#{} rows={} cols={} vals={} filters={}",
                fmt_pivot_label(pi, &model.name, src_si, &model.source_sheet, raw),
                model.target_sheet,
                model.spec.rows.len(),
                model.spec.cols.len(),
                model.spec.values.len(),
                model.spec.filters.len(),
            );

            let t0 = Instant::now();
            let computed1 = pivot_engine::compute_table_with_styles(wb.sheet(src_si), &wb.styles, &model);
            let dt_comp1 = ms(t0.elapsed());

            let t0 = Instant::now();
            let computed2 = pivot_engine::compute_table_with_styles(wb.sheet(src_si), &wb.styles, &model);
            let dt_comp2 = ms(t0.elapsed());

            let mut wb_write = wb.clone();
            let tgt = model.target_sheet;
            let t0 = Instant::now();
            let out_rect = pivot_engine::write_table_styled(
                &mut wb_write.sheets[tgt],
                &mut wb_write.styles,
                model.anchor,
                &computed2,
                &model,
            );
            let dt_write = ms(t0.elapsed());

            let t0 = Instant::now();
            let profiles = pivot_engine::profile_source_fields(
                wb.sheet(src_si),
                &wb.styles,
                model.spec.source,
            );
            let dt_prof = ms(t0.elapsed());

            let sample_col = model
                .spec
                .rows
                .first()
                .map(|f| f.col)
                .unwrap_or(model.spec.source.1);
            let t0 = Instant::now();
            let distinct = pivot_engine::distinct_field_items_with_styles(
                wb.sheet(src_si),
                Some(&wb.styles),
                model.spec.source,
                sample_col,
                &GroupBy::None,
            );
            let dt_distinct = ms(t0.elapsed());

            let t0 = Instant::now();
            let built_xml = sheetcore::pivot_parts2::build_model_wb(
                &wb,
                &model,
                (pi + 1) as u32,
                &model.name,
                "sheetcore",
            );
            let dt_build_xml = ms(t0.elapsed());

            println!(
                "    compute1={dt_comp1:.2}ms compute2={dt_comp2:.2}ms out_cells={}x{} write_styled={dt_write:.2}ms (rect={out_rect:?}) profile_fields={dt_prof:.2}ms({} flds) distinct(col {sample_col})={dt_distinct:.2}ms({} items) build_model_wb={dt_build_xml:.2}ms(ok={})",
                computed1.grid.rows.len(),
                computed1.grid.rows.first().map_or(0, Vec::len),
                profiles.len(),
                distinct.len(),
                built_xml.is_ok()
            );
        }
        let _ = &mut wb;
    }

    // 2. AutoFilter & Sort on 03_data_pivots.xlsx and 绩效大表-5月(1).xlsx
    println!("\n==================== 2. AUTOFILTER & SORT ====================");
    for &(label, path_str) in &[XLSX_CORPUS[2], XLSX_CORPUS[3]] {
        let path = Path::new(path_str);
        if !path.exists() {
            continue;
        }
        let (wb, _) = xlsx::load_diag(path).expect("load_diag");
        // Pick largest data sheet
        let target_si = wb
            .sheets
            .iter()
            .enumerate()
            .max_by_key(|(_, s)| s.len())
            .map(|(i, _)| i)
            .unwrap_or(0);
        let sh = wb.sheet(target_si);
        let bounds = sh.used_bounds().unwrap_or((0, 0, 10, 5));
        let range = sh.filter.as_ref().map(|f| f.range).unwrap_or(bounds);
        println!(
            "\nDATA SHEET: {label} {} cells={} range={range:?} has_filter={}",
            fmt_sheet_label(target_si, &sh.name, probe_raw_enabled()),
            sh.len(),
            sh.filter.is_some()
        );

        // Find a text col and a numeric col in range
        let mut text_col = range.1;
        let mut num_col = (range.1 + 1).min(range.3);
        let mut found_text = false;
        let mut found_num = false;
        for c in range.1..=range.3 {
            let mut n_txt = 0;
            let mut n_num = 0;
            for r in (range.0 + 1)..=(range.0 + 30).min(range.2) {
                match sh.value_ref(r, c).as_ref() {
                    Value::Text(_) => n_txt += 1,
                    Value::Number(_) => n_num += 1,
                    _ => {}
                }
            }
            if !found_text && n_txt >= 10 {
                text_col = c;
                found_text = true;
            }
            if !found_num && n_num >= 10 {
                num_col = c;
                found_num = true;
            }
        }
        println!("  Selected text_col={text_col} num_col={num_col}");

        // AutoFilter distinct values + meta + cascading + apply
        let t0 = Instant::now();
        let uniq_txt = sort_filter::unique_values(sh, range, text_col);
        let dt_uniq_txt = ms(t0.elapsed());

        let t0 = Instant::now();
        let uniq_num = sort_filter::unique_values(sh, range, num_col);
        let dt_uniq_num = ms(t0.elapsed());

        let t0 = Instant::now();
        let fc_col = FilterColumn::new(sh, range, text_col);
        let dt_fc_new = ms(t0.elapsed());
        let t0 = Instant::now();
        let (choices, _) = fc_col.choices();
        let dt_fc_choices = ms(t0.elapsed());

        let t0 = Instant::now();
        let meta_txt = sort_filter::collect_column_dates_and_colors(
            sh,
            &wb.styles,
            wb.date_system,
            range,
            text_col,
        );
        let dt_meta_txt = ms(t0.elapsed());

        let t0 = Instant::now();
        let meta_num = sort_filter::collect_column_dates_and_colors(
            sh,
            &wb.styles,
            wb.date_system,
            range,
            num_col,
        );
        let dt_meta_num = ms(t0.elapsed());

        // Filter apply: value allow-set (first 3 unique values)
        let mut f_allow = Filter::new(range.0, range.1, range.2, range.3);
        let keep_set: HashSet<String> = uniq_txt.iter().take(3).cloned().collect();
        f_allow.allows.insert(text_col, keep_set);
        let t0 = Instant::now();
        let hid_allow = f_allow.hidden_row_intervals(sh);
        let dt_f_allow = ms(t0.elapsed());

        let t0 = Instant::now();
        let (casc_choices, _) = sort_filter::cascading_column_choices(
            sh,
            &f_allow,
            num_col,
            &wb.styles,
            wb.date_system,
        );
        let dt_casc = ms(t0.elapsed());

        // Filter apply: numeric criterion
        let mut f_num = Filter::new(range.0, range.1, range.2, range.3);
        f_num.criteria.insert(num_col, Criterion::new(CmpOp::Gt, "100"));
        let t0 = Instant::now();
        let hid_num = f_num.hidden_row_intervals(sh);
        let dt_f_num = ms(t0.elapsed());

        // Filter apply: text contains criterion
        let mut f_txt = Filter::new(range.0, range.1, range.2, range.3);
        f_txt.criteria.insert(text_col, Criterion::new(CmpOp::Contains, "a"));
        let t0 = Instant::now();
        let hid_txt = f_txt.hidden_row_intervals(sh);
        let dt_f_txt = ms(t0.elapsed());

        // Filter apply with styles (color filter)
        let mut f_styled = f_allow.clone();
        f_styled.color_filters.insert(
            text_col,
            sort_filter::ColorFilter::Fill(None),
        );
        let t0 = Instant::now();
        let hid_styled = f_styled.hidden_row_intervals_with_styles(sh, &wb.styles, wb.date_system);
        let dt_f_styled = ms(t0.elapsed());

        println!(
            "  [Filter] unique(txt)={dt_uniq_txt:.2}ms({}) unique(num)={dt_uniq_num:.2}ms({}) FilterColumn::new={dt_fc_new:.2}ms choices={dt_fc_choices:.2}ms({})",
            uniq_txt.len(),
            uniq_num.len(),
            choices.len()
        );
        println!(
            "  [Filter] collect_dates_colors(txt)={dt_meta_txt:.2}ms(fills={}) (num)={dt_meta_num:.2}ms(dates={}) cascading_choices={dt_casc:.2}ms({})",
            meta_txt.fill_colors.len(),
            meta_num.dates.len(),
            casc_choices.len()
        );
        println!(
            "  [Filter] apply allow={dt_f_allow:.2}ms(hid={}) num_gt={dt_f_num:.2}ms(hid={}) txt_contains={dt_f_txt:.2}ms(hid={}) with_color={dt_f_styled:.2}ms(hid={})",
            hid_allow.len(),
            hid_num.len(),
            hid_txt.len(),
            hid_styled.len()
        );

        // Sort benchmarks on cloned sheets
        let data_r1 = range.0 + 1;
        {
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let _ = sort_filter::sort_range(&mut sh1, data_r1, range.1, range.2, range.3, num_col, true);
            let dt = ms(t0.elapsed());
            println!("  [Sort] sort_range(num_col={num_col} asc): {dt:.2}ms");
        }
        {
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let _ = sort_filter::sort_range(&mut sh1, data_r1, range.1, range.2, range.3, text_col, true);
            let dt = ms(t0.elapsed());
            println!("  [Sort] sort_range(text_col={text_col} asc): {dt:.2}ms");
        }
        {
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let ch = sort_filter::plan_sort_axis(&sh1, target_si, (data_r1, range.1, range.2, range.3), num_col, true, false);
            let dt_plan = ms(t0.elapsed());
            let t0 = Instant::now();
            if let Ok(c) = ch {
                c.apply(&mut sh1);
            }
            let dt_app = ms(t0.elapsed());
            println!("  [Sort] plan_sort_axis(num)={dt_plan:.2}ms apply={dt_app:.2}ms");
        }
        {
            let keys = vec![
                SortKey { col: text_col, asc: true, ignore_case: true, mode: SortMode::Default },
                SortKey { col: num_col, asc: false, ignore_case: true, mode: SortMode::Default },
            ];
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let moved = sort_multi(&mut sh1, range, &keys, true);
            let dt = ms(t0.elapsed());
            println!("  [Sort] sort_multi(2-key Default): {dt:.2}ms (moved={moved})");
        }
        {
            let keys = vec![
                SortKey { col: text_col, asc: true, ignore_case: true, mode: SortMode::Pinyin },
                SortKey { col: num_col, asc: false, ignore_case: true, mode: SortMode::Default },
            ];
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let moved = sort_multi(&mut sh1, range, &keys, true);
            let dt = ms(t0.elapsed());
            println!("  [Sort] sort_multi(2-key Pinyin): {dt:.2}ms (moved={moved})");
        }
        {
            let keys = vec![
                SortKey { col: text_col, asc: true, ignore_case: true, mode: SortMode::Pinyin },
                SortKey { col: num_col, asc: false, ignore_case: true, mode: SortMode::Default },
            ];
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let plan = plan_large_sort_multi_with_context(
                &sh1,
                Some(&wb.styles),
                None,
                target_si,
                range,
                &keys,
                true,
                false,
            );
            let dt_plan = ms(t0.elapsed());
            let t0 = Instant::now();
            let kind = match plan {
                Ok(MultiSortPlan::Compact(c)) => {
                    c.apply_to_sheet(&mut sh1);
                    "Compact"
                }
                Ok(MultiSortPlan::Cells(d)) => {
                    d.apply(&mut sh1);
                    "Cells"
                }
                Err(_) => "Err",
            };
            let dt_app = ms(t0.elapsed());
            println!("  [Sort] plan_large_sort_multi(Pinyin,{kind}): plan={dt_plan:.2}ms apply={dt_app:.2}ms");
        }
    }

    // 3. Conditional Formatting evaluation
    println!("\n==================== 3. CONDITIONAL FORMATTING ====================");
    for &(label, path_str) in XLSX_CORPUS {
        let path = Path::new(path_str);
        if !path.exists() {
            continue;
        }
        let (mut wb, _) = xlsx::load_diag(path).expect("load_diag");
        for si in 0..wb.sheets.len() {
            if wb.sheets[si].cf.blocks.is_empty() {
                continue;
            }
            let n_blocks = wb.sheets[si].cf.blocks.len();
            let n_rules: usize = wb.sheets[si].cf.blocks.iter().map(|b| b.rules.len()).sum();
            let mut stats = CfStats::default();
            let t0 = Instant::now();
            cf::refresh_stats(&wb.sheets[si], &mut stats);
            let dt_stats_cold = ms(t0.elapsed());

            let t0 = Instant::now();
            let changed_warm = cf::refresh_stats(&wb.sheets[si], &mut stats);
            let dt_stats_warm = ms(t0.elapsed());

            // Simulate 1-cell edit on CF sheet
            let first_rect = wb.sheets[si].cf.blocks[0].ranges.first().copied().unwrap_or((0, 0, 10, 10));
            wb.sheets[si].set(first_rect.0, first_rect.1, Cell { value: Value::Number(123.45), formula: None });
            let t0 = Instant::now();
            let changed_edit = cf::refresh_stats(&wb.sheets[si], &mut stats);
            let dt_stats_edit = ms(t0.elapsed());

            let t0 = Instant::now();
            let idx = RuleIndex::new(&wb.sheets[si].cf);
            let dt_idx = ms(t0.elapsed());

            // Evaluate viewport (60 rows x 20 cols) and 2000 rows x 15 cols:
            // (a) original text shift_formula + parse + Calc::new (apples-to-apples with Phase 1)
            // (b) real app path: RuleFormulas::shifted + Calc::new
            // (c) cached overlay path: RuleFormulas::shifted + Calc::new_cached
            let sh = &wb.sheets[si];
            let r_start = first_rect.0;
            let c_start = first_rect.1;
            let (dt_vp, hits_vp, dt_big, hits_big) = {
                let mut calc = formula::Calc::new(&wb);
                let mut eval_vp = |rows: u32, cols: u32| -> (f64, usize) {
                    let mut hits = 0usize;
                    let t0 = Instant::now();
                    for r in r_start..(r_start + rows) {
                        let rr = idx.row(&sh.cf, r);
                        for c in c_start..(c_start + cols) {
                            let ov = rr.overlay_at_with_eval(&stats, sh, c, |f, dr, dc| {
                                let shifted = cf::shift_formula(f, dr, dc);
                                let node = formula::parse(shifted.trim_start_matches('=')).ok()?;
                                let fv = calc.eval_node_at(&node, si, (r, c));
                                Some(formula::from_fvalue(&fv))
                            });
                            if ov.fill.is_some() || ov.color.is_some() || ov.bar.is_some() || ov.icon.is_some() || ov.bold {
                                hits += 1;
                            }
                        }
                    }
                    (ms(t0.elapsed()), hits)
                };
                let (a, ha) = eval_vp(60, 20);
                let (b, hb) = eval_vp(2000, 15);
                (a, ha, b, hb)
            };
            let (dt_vp_rf, dt_big_rf) = {
                let mut calc = formula::Calc::new(&wb);
                let mut rf = formula::RuleFormulas::default();
                let mut eval_vp = |rows: u32, cols: u32| -> f64 {
                    let t0 = Instant::now();
                    for r in r_start..(r_start + rows) {
                        let rr = idx.row(&sh.cf, r);
                        for c in c_start..(c_start + cols) {
                            let _ = rr.overlay_at_with_eval(&stats, sh, c, |f, dr, dc| {
                                let node = rf.shifted(f, dr, dc).ok()?;
                                let fv = calc.eval_node_at(&node, si, (r, c));
                                Some(formula::from_fvalue(&fv))
                            });
                        }
                    }
                    ms(t0.elapsed())
                };
                (eval_vp(60, 20), eval_vp(2000, 15))
            };
            let (dt_vp_cached, dt_big_cached) = {
                let mut calc = formula::Calc::new_cached(&wb);
                let mut rf = formula::RuleFormulas::default();
                let mut eval_vp = |rows: u32, cols: u32| -> f64 {
                    let t0 = Instant::now();
                    for r in r_start..(r_start + rows) {
                        let rr = idx.row(&sh.cf, r);
                        for c in c_start..(c_start + cols) {
                            let _ = rr.overlay_at_with_eval(&stats, sh, c, |f, dr, dc| {
                                let node = rf.shifted(f, dr, dc).ok()?;
                                let fv = calc.eval_node_at(&node, si, (r, c));
                                Some(formula::from_fvalue(&fv))
                            });
                        }
                    }
                    ms(t0.elapsed())
                };
                (eval_vp(60, 20), eval_vp(2000, 15))
            };
            println!(
                "  {label} {} blocks={n_blocks} rules={n_rules} | stats_cold={dt_stats_cold:.2}ms warm={dt_stats_warm:.2}ms(chg={changed_warm}) after_1edit={dt_stats_edit:.2}ms(chg={changed_edit}) | RuleIndex={dt_idx:.2}ms | raw_vp={dt_vp:.2}ms(hits={hits_vp}) raw_big={dt_big:.2}ms(hits={hits_big}) | rf_vp={dt_vp_rf:.2}ms rf_big={dt_big_rf:.2}ms | cached_vp={dt_vp_cached:.2}ms cached_big={dt_big_cached:.2}ms",
                fmt_sheet_label(si, &sh.name, probe_raw_enabled())
            );
        }
    }

    // 4. Find / Search across workbook
    println!("\n==================== 4. FIND / SEARCH ====================");
    for &(label, path_str) in XLSX_CORPUS {
        let path = Path::new(path_str);
        if !path.exists() {
            continue;
        }
        let (wb, _) = xlsx::load_diag(path).expect("load_diag");
        let queries: &[(&str, &str, SearchOpts)] = &[
            ("common('0')", "0", SearchOpts::default()),
            ("rare('华东')", "华东", SearchOpts::default()),
            ("miss('__ZZZ_NO_MATCH__')", "__ZZZ_NO_MATCH__", SearchOpts::default()),
            (
                "formula('SUM')",
                "SUM",
                SearchOpts { in_formula: true, ..SearchOpts::default() },
            ),
            (
                "wildcard('202?*')",
                "202?*",
                SearchOpts { use_wildcards: true, ..SearchOpts::default() },
            ),
        ];
        println!("WORKBOOK {label}:");
        for &(qname, raw, ref opts) in queries {
            let needle = search::normalize_needle(raw, opts);
            let t0 = Instant::now();
            let hits = search::scoped_hits(&wb, None, &[], &needle, opts, SearchOrder::RowMajor, &cancel);
            let dt = ms(t0.elapsed());
            println!("  {qname:<28} {dt:>7.2}ms (hits={})", hits.len());
        }
    }
}

#[test]
#[ignore]
fn probe_05_deep_dive() {
    use sheetcore::pivot::Agg;
    use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
    use std::io::Read;

    let raw = probe_raw_enabled();
    println!("\n==================== A. Excel_reference_20k SHEET 78 / 74 / 8 / PLAN ====================");
    {
        let (wb, _) = xlsx::load_diag(Path::new(XLSX_CORPUS[4].1)).expect("load Excel_reference");
        let sh78 = wb.sheet(78);
        println!(
            "{}: bounds={:?} formulas={} cf_blocks={}",
            fmt_sheet_label(78, &sh78.name, raw),
            sh78.used_bounds(),
            sh78.formula_count(),
            sh78.cf.blocks.len()
        );
        for (bi, blk) in sh78.cf.blocks.iter().enumerate() {
            println!("{}", format_cf_block_line(bi, blk, raw));
        }
        let mut slow_cells: Vec<(f64, u32, u32, usize, String)> = Vec::new();
        for (k, view) in sh78.formula_cells() {
            if let Some(fref) = view.formula_ref() {
                let f = fref.as_cow();
                let t0 = Instant::now();
                let (_v, reads) = formula::eval_formula_reads(&wb, 78, f.as_ref());
                slow_cells.push((ms(t0.elapsed()), k.row, k.col, reads, f.into_owned()));
            }
        }
        slow_cells.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
        println!("  Top slowest formulas on sheet#78:");
        for (dt, r, c, reads, f) in slow_cells.iter().take(15) {
            println!("{}", format_deep_dive_slow_formula_line(78, *r, *c, *dt, Some(*reads), f, None, raw));
        }

        // Also check sheet 74 top slowest formulas
        let sh74 = wb.sheet(74);
        let mut slow74: Vec<(f64, u32, u32, String)> = Vec::new();
        for (k, view) in sh74.formula_cells() {
            if let Some(fref) = view.formula_ref() {
                let t0 = Instant::now();
                let _ = formula::eval_cell(&wb, 74, k.row, k.col);
                let dt = ms(t0.elapsed());
                if dt >= 0.2 {
                    slow74.push((dt, k.row, k.col, fref.as_cow().into_owned()));
                }
            }
        }
        slow74.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
        println!("  Top slowest formulas on sheet#74 (total {} >=0.2ms):", slow74.len());
        for (dt, r, c, f) in slow74.iter().take(15) {
            println!("{}", format_deep_dive_slow_formula_line(74, *r, *c, *dt, None, f, Some(100), raw));
        }

        // Check empty cached formulas count & why plan_loaded_formula_cache returns Full
        let mut empty_cached = 0usize;
        for (si, sh) in wb.sheets.iter().enumerate() {
            for (k, view) in sh.formula_cells() {
                if view.value_is_empty() {
                    if empty_cached < 10 {
                        let f_cow = view.formula_ref().map(|f| f.as_cow());
                        println!("{}", format_empty_cached_formula_line(si, k.row, k.col, f_cow.as_deref(), raw));
                    }
                    empty_cached += 1;
                }
            }
        }
        println!("  Excel_reference empty_cached_formulas={empty_cached}, calc_pending={}", wb.calc_pending);
    }

    println!("\n==================== B. perf_sheet_5m VLOOKUP & PREFLIGHT ====================");
    {
        let (wb, _) = xlsx::load_diag(Path::new(XLSX_CORPUS[3].1)).expect("load perf_sheet_5m");
        let sh2 = wb.sheet(2);
        println!(
            "perf_sheet_5m {}: bounds={:?} formulas={} tables={}",
            fmt_sheet_label(2, &sh2.name, raw),
            sh2.used_bounds(),
            sh2.formula_count(),
            sh2.tables.len()
        );
        let tx = sheetcore::transform::CoordTransform::from_structural(2, &Structural::InsertRows { at: 5, n: 1 });
        println!("  InsertRows(at=5,n=1) preflight={:?}", tx.preflight(&wb));
        let tx_c = sheetcore::transform::CoordTransform::from_structural(2, &Structural::InsertCols { at: 2, n: 1 });
        println!("  InsertCols(at=2,n=1) preflight={:?}", tx_c.preflight(&wb));
        for &(r, c) in &[(16528u32, 2u32), (15570, 2), (14487, 2)] {
            if let Some(cell) = sh2.get(r, c) {
                let t0 = Instant::now();
                let (_v, reads) = formula::eval_formula_reads(&wb, 2, cell.formula.as_deref().unwrap_or(""));
                println!(
                    "{}",
                    format_deep_dive_slow_formula_line(
                        2,
                        r,
                        c,
                        ms(t0.elapsed()),
                        Some(reads),
                        cell.formula.as_deref().unwrap_or(""),
                        None,
                        raw,
                    )
                );
            }
        }
        // Check why col 270 existed in sheet 1 (-202506)
        let sh1 = wb.sheet(1);
        println!(
            "  {}: bounds={:?} style_max={:?} col_styles={:?}",
            fmt_sheet_label(1, &sh1.name, raw),
            sh1.used_bounds(),
            sh1.styles.max_coords(),
            sh1.col_styles.keys().take(10).collect::<Vec<_>>()
        );
    }

    println!("\n==================== C. 03_data_pivots 65K-ROW PIVOT & UNDO BREAKDOWN ====================");
    {
        let (wb, _) = xlsx::load_diag(Path::new(XLSX_CORPUS[2].1)).expect("load 03_data_pivots");
        // 1) Synthetic 65k-row PivotTable on sheet 16 (65,540 rows x 24 cols)
        let sh16 = wb.sheet(16);
        let range = sh16.filter.as_ref().map(|f| f.range).unwrap_or((5, 0, 65545, 23));
        println!("  65k Pivot source: {} range={range:?}", fmt_sheet_label(16, &sh16.name, raw));
        let spec = PivotSpec2 {
            source: range,
            rows: vec![AxisField::plain(2), AxisField::plain(4)],
            cols: vec![AxisField::plain(3)],
            values: vec![
                ValueField { col: 14, agg: Agg::Sum, label: Some("Sum14".into()), show_as: ShowAs::Normal, base: None },
                ValueField { col: 15, agg: Agg::Avg, label: Some("Avg15".into()), show_as: ShowAs::Normal, base: None },
            ],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        let mut model = pivot_engine::PivotTableModel::new(
            "Pivot65k".into(),
            sh16.name.clone(),
            Some(sh16.identity),
            3,
            (0, 0),
            spec,
        );
        let t0 = Instant::now();
        let c1 = pivot_engine::compute_table_with_styles(sh16, &wb.styles, &model);
        let dt_c1 = ms(t0.elapsed());
        let t0 = Instant::now();
        let c2 = pivot_engine::compute_table_with_styles(sh16, &wb.styles, &model);
        let dt_c2 = ms(t0.elapsed());
        let t0 = Instant::now();
        let prof = pivot_engine::profile_source_fields(sh16, &wb.styles, range);
        let dt_prof = ms(t0.elapsed());
        let t0 = Instant::now();
        let dist0 = pivot_engine::distinct_field_items_with_styles(sh16, Some(&wb.styles), range, 0, &GroupBy::None);
        let dt_d0 = ms(t0.elapsed());
        let t0 = Instant::now();
        let dist2 = pivot_engine::distinct_field_items_with_styles(sh16, Some(&wb.styles), range, 2, &GroupBy::None);
        let dt_d2 = ms(t0.elapsed());
        let mut wb_w = wb.clone();
        let t0 = Instant::now();
        let rect = pivot_engine::write_table_styled(&mut wb_w.sheets[3], &mut wb_w.styles, (0, 0), &c2, &model);
        let dt_w = ms(t0.elapsed());
        model.rect = rect;
        model.last_meta = c2.meta;
        let t0 = Instant::now();
        let built = sheetcore::pivot_parts2::build_model_wb(&wb, &model, 9, "Pivot65k", "sheetcore");
        let dt_xml = ms(t0.elapsed());
        println!(
            "  [Pivot65k] compute1={dt_c1:.2}ms compute2={dt_c2:.2}ms out={}x{} write={dt_w:.2}ms profile={dt_prof:.2}ms({} flds) distinct(col0)={dt_d0:.2}ms({}) distinct(col2)={dt_d2:.2}ms({}) build_model_wb={dt_xml:.2}ms(ok={})",
            c1.grid.rows.len(),
            c1.grid.rows.first().map_or(0, Vec::len),
            prof.len(),
            dist0.len(),
            dist2.len(),
            built.is_ok()
        );

        // 2) Structural Undo stage breakdown (separate background compaction wait from restore_structure!)
        let mut wb_u = wb.clone();
        let op = Structural::InsertRows { at: 5, n: 1 };
        let s_before = snapshot_structure(&wb_u, 16, &op);
        structural::apply_structural_wb(&mut wb_u, 16, &op);
        let s_after = s_before.capture_after(&wb_u);
        let mut stack = UndoStack::new();
        stack.push_structure(op.label(), s_before, s_after, (16, 5, 0));
        let t0 = Instant::now();
        while stack.poll_compaction() {
            std::thread::yield_now();
        }
        let dt_compact = ms(t0.elapsed());
        let t0 = Instant::now();
        let u_res = stack.undo_workbook(&mut wb_u, |_, _, _, _| true).unwrap();
        let dt_undo_settled = ms(t0.elapsed());
        let t0 = Instant::now();
        let r_res = stack.redo_workbook(&mut wb_u, |_, _, _, _| true).unwrap();
        let dt_redo_settled = ms(t0.elapsed());
        println!(
            "  [UndoBreakdown 03_data_pivots InsertRows(5,1)] bg_compact={dt_compact:.2}ms | settled_undo={dt_undo_settled:.2}ms (touched={}) | settled_redo={dt_redo_settled:.2}ms (touched={})",
            u_res.touched.len(),
            r_res.touched.len()
        );
    }

    println!("\n==================== D. 02_rendering_layout PREFIXED CF BENCHMARK ====================");
    {
        let (mut wb, _) = xlsx::load_diag(Path::new(XLSX_CORPUS[1].1)).expect("load 02_rendering_layout");
        let f = std::fs::File::open(XLSX_CORPUS[1].1).expect("open zip");
        let mut z = zip::ZipArchive::new(f).expect("zip");
        for &(si, entry) in &[(6usize, "xl/worksheets/sheet7.xml"), (7usize, "xl/worksheets/sheet8.xml")] {
            let mut xml = String::new();
            z.by_name(entry).unwrap().read_to_string(&mut xml).unwrap();
            let raw_blocks = cf::parse_cf_blocks(&xml);
            let stripped = xml.replace("<x:", "<").replace("</x:", "</");
            let fixed_blocks = cf::parse_cf_blocks(&stripped);
            let fixed_rules: usize = fixed_blocks.iter().map(|b| b.rules.len()).sum();
            println!(
                "  {}: raw_parsed_blocks={} vs unprefixed_blocks={} rules={}",
                fmt_sheet_label(si, &wb.sheet(si).name, raw),
                raw_blocks.len(),
                fixed_blocks.len(),
                fixed_rules
            );
            wb.sheets[si].cf.blocks = fixed_blocks;
            let mut stats = CfStats::default();
            let t0 = Instant::now();
            cf::refresh_stats(&wb.sheets[si], &mut stats);
            let dt_cold = ms(t0.elapsed());
            let sh = &wb.sheets[si];
            let idx = RuleIndex::new(&sh.cf);
            let mut calc = formula::Calc::new(&wb);
            let mut hits = 0usize;
            let t0 = Instant::now();
            for r in 5..65u32 {
                let rr = idx.row(&sh.cf, r);
                for c in 1..31u32 {
                    let ov = rr.overlay_at_with_eval(&stats, sh, c, |f, dr, dc| {
                        let shifted = cf::shift_formula(f, dr, dc);
                        let node = formula::parse(shifted.trim_start_matches('=')).ok()?;
                        let fv = calc.eval_node_at(&node, si, (r, c));
                        Some(formula::from_fvalue(&fv))
                    });
                    if ov.fill.is_some() || ov.color.is_some() || ov.bar.is_some() || ov.icon.is_some() || ov.bold {
                        hits += 1;
                    }
                }
            }
            let dt_vp = ms(t0.elapsed());
            println!("    stats_cold={dt_cold:.2}ms vp(60x30)={dt_vp:.2}ms(hits={hits})");
        }
    }
}

#[test]
fn paired_measurement_never_reads_the_previous_success() {
    for stem in ["rt_perf_sheet_5m", "rt_01_heavy72k", "rt_03_lookup27k"] {
        let r = tempfile::tempdir().unwrap();
        let x = r.path().join(format!("{stem}.xlsx"));
        let b = r.path().join(format!("{stem}.xls"));
        let mut w = Workbook::new_blank();
        let number = |v| sheetcore::Cell { value: sheetcore::Value::Number(v), formula: None };
        w.sheets[0].set(0, 0, number(11.));
        xlsx::save(&x, &w).unwrap();
        xls_write::write(&b, &w).unwrap();
        let old = (std::fs::read(&x).unwrap(), std::fs::read(&b).unwrap());
        w.sheets[0].set(0, 0, number(22.));
        for block in [None, Some("xlsx"), Some("xls")] {
            let mut compared = 0;
            let mut entered = false;
            let ok = with_roundtrip_pair(r.path(), stem, &w, |ooxml, biff| {
                entered = true;
                assert_ne!(ooxml, x.as_path());
                assert_ne!(biff, b.as_path());
                assert_eq!(ooxml.parent(), biff.parent());
                assert!(ooxml.starts_with(r.path()));
                match block {
                    Some("xlsx") => std::fs::create_dir(ooxml).unwrap(),
                    Some("xls") => std::fs::create_dir(biff).unwrap(),
                    _ => {}
                }
            }, |a, z| {
                compared += 1;
                for rec in [a, z] {
                    assert_eq!(rec.sheet(0).value(0, 0), sheetcore::Value::Number(22.));
                }
            });
            assert!(entered);
            assert_eq!(ok.is_ok(), block.is_none(), "{stem} {block:?}");
            assert_eq!(compared, usize::from(block.is_none()));
            assert_eq!(std::fs::read(&x).unwrap(), old.0);
            assert_eq!(std::fs::read(&b).unwrap(), old.1);
            assert_eq!(std::fs::read_dir(r.path()).unwrap().count(), 2, "round cleaned");
        }
    }
}

#[test]
fn m5p3d1_1614_calc_probe_redacts_content_by_default_and_allows_raw_opt_in() {
    assert!(!parse_raw_flag(None));
    assert!(!parse_raw_flag(Some("")));
    assert!(!parse_raw_flag(Some("0")));
    assert!(!parse_raw_flag(Some("false")));
    assert!(parse_raw_flag(Some("1")));
    assert!(parse_raw_flag(Some("true")));
    assert!(parse_raw_flag(Some("TRUE")));
    assert!(parse_raw_flag(Some("yes")));

    let secret_sheet = "CONFIDENTIAL_PAYROLL_1614";
    let secret_formula = r#"="SECRET_MARKER_1614""#;
    let secret_lookup = r#"=VLOOKUP("SECRET_KEY_1614",A1:B2,2,FALSE)"#;
    let secret_cf_expr = r#"=A1="SECRET_CF_EXPR_1614""#;
    let secret_cf_text = "SECRET_CF_TEXT_1614";
    let secret_pivot = "SECRET_PIVOT_1614";

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = secret_sheet.into();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some(secret_formula.into()),
        },
    );
    wb.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Empty,
            formula: Some(secret_lookup.into()),
        },
    );
    let cf_block = cf::CfBlock {
        ranges: vec![(0, 0, 5, 5)],
        rules: vec![
            cf::CfRule {
                kind: cf::CfKind::Expr {
                    formula: secret_cf_expr.into(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            },
            cf::CfRule {
                kind: cf::CfKind::Text {
                    contains: secret_cf_text.into(),
                    dxf: 0,
                },
                stop: false,
                priority: 2,
            },
        ],
        pivot: false,
    };
    wb.sheets[0].cf.blocks.push(cf_block.clone());

    let default_logs = [
        format_anatomy_report("synthetic", &wb, false),
        format_inc_recalc_formula_line((0, 0, 0), 3, 1.25, 2.5, 4, secret_formula, false),
        format_deep_dive_slow_formula_line(0, 1, 0, 4.75, Some(12), secret_lookup, None, false),
        format_empty_cached_formula_line(0, 0, 0, Some(secret_formula), false),
        format_cf_block_line(0, &cf_block, false),
        fmt_pivot_label(0, secret_pivot, 0, secret_sheet, false),
    ]
    .join("\n");

    for secret in [
        secret_sheet,
        "SECRET_MARKER_1614",
        "SECRET_KEY_1614",
        "SECRET_CF_EXPR_1614",
        secret_cf_text,
        secret_pivot,
    ] {
        assert!(
            !default_logs.contains(secret),
            "default calc probe log leaked sensitive content {secret:?}:\n{default_logs}"
        );
    }
    assert!(default_logs.contains("sheet#0"));
    assert!(default_logs.contains("R1C1"));
    assert!(default_logs.contains("R2C1"));
    assert!(default_logs.contains("kind=text_literal"));
    assert!(default_logs.contains("kind=lookup"));
    assert!(default_logs.contains("len="));
    assert!(default_logs.contains("4.75ms"));
    assert!(default_logs.contains("kinds=[\"Expr\", \"Text\"]"));

    let raw_logs = [
        format_anatomy_report("synthetic", &wb, true),
        format_inc_recalc_formula_line((0, 0, 0), 3, 1.25, 2.5, 4, secret_formula, true),
        format_deep_dive_slow_formula_line(0, 1, 0, 4.75, Some(12), secret_lookup, None, true),
        format_empty_cached_formula_line(0, 0, 0, Some(secret_formula), true),
        format_cf_block_line(0, &cf_block, true),
        fmt_pivot_label(0, secret_pivot, 0, secret_sheet, true),
    ]
    .join("\n");

    for secret in [
        secret_sheet,
        "SECRET_MARKER_1614",
        "SECRET_KEY_1614",
        "SECRET_CF_EXPR_1614",
        secret_cf_text,
        secret_pivot,
    ] {
        assert!(
            raw_logs.contains(secret),
            "opt-in raw calc probe log should include {secret:?}:\n{raw_logs}"
        );
    }
}
