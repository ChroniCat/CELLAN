//! Anti-blind-spot performance regressions for `sheetcore` (release mode).
//!
//! Covers the systemic core blind spots identified beyond the historical wave
//! benches:
//! 1. Expanding-prefix formula dependency dirty recalc (`SUM($B$1:B{i})`, 50k rows)
//!    with bounded RSS and fast dirty-batch propagation.
//! 2. External-link `SUMIFS` + same-column date-window `SUMIFS` + conditional
//!    `SUMPRODUCT` on 30k-row sheets.
//! 3. `Ctrl+A` whole-axis styles/heights/hidden tails + 2,000 hyperlinks +
//!    2,000 merges + dynamic array spill round-trip (fresh + delta XLSX save)
//!    and incremental `recovery_wal::compute_wal_delta` on 30k styled cells.
//! 4. Multi-level 3-row × 2-col PivotTable with `subtotal_hidden_items = true`
//!    and single-pass `compute_filter_pages_with_styles` across K = 40 pages.
//! 5. Dynamic `INDIRECT` watch + 2k chain dirty BFS, compact `AxisStyleSpanPatch`
//!    & paletted 20k-cell `TablePatch` wire sizes, whole-sheet `CellJournal`
//!    rect compaction, uniform-tail `CoordParticipant` preflight, and batch
//!    5,000-range `Merges::merge_ranges`.

use std::time::{Duration, Instant};

use sheetcore::backup::recovery_wal::{compute_wal_delta, DeltaOutcome};
use sheetcore::formula::deps::Deps;
use sheetcore::formula::{recalc_all, recalc_dirty};
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::mem::rss_mb;
use sheetcore::model::{Cell, CellJournal, CellRef, Sheet, Value, Workbook};
use sheetcore::participant::CoordParticipant;
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::{
    compute_filter_pages_with_styles, compute_table_with_styles, AxisFieldExt, PivotTableModel,
    PivotTableOptions, SubtotalPos,
};
use sheetcore::pivot_multi::{AxisField, FilterField, PivotSpec2, ShowAs, ValueField};
use sheetcore::structural::Structural;
use sheetcore::style::CellStyle;
use sheetcore::sync::{
    decode_msg_compact, encode_msg_compact, AxisStyleSpanPatch, Msg, MAX_COLS, MAX_ROWS,
};
use sheetcore::table_sync::{TableIntent, TablePatch};
use sheetcore::transform::CoordTransform;
use sheetcore::xlinks::{ExternalBook, ExternalCache};
use sheetcore::xlsx;

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn text(s: impl Into<String>) -> Cell {
    Cell {
        value: Value::Text(s.into().into()),
        formula: None,
    }
}

fn formula(f: impl Into<String>) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into().into()),
    }
}

fn as_num(v: &Value) -> f64 {
    match v {
        Value::Number(n) => *n,
        other => panic!("expected numeric value, got {other:?}"),
    }
}

fn assert_approx(actual: f64, expected: f64, label: &str) {
    let diff = (actual - expected).abs();
    let tol = 1e-6_f64.max(expected.abs() * 1e-9);
    assert!(
        diff <= tol,
        "{label}: actual={actual} expected={expected} diff={diff}"
    );
}

#[test]
fn blindspot_expanding_formula_dependency_batch_memory_and_abort() {
    const ROWS: u32 = 50_000;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..ROWS {
            sh.set(r, 0, num((r + 1) as f64));
            sh.set(r, 1, formula(format!("=A{}*2", r + 1)));
            sh.set(r, 2, formula(format!("=SUM($B$1:B{})", r + 1)));
        }
    }

    let t_full = Instant::now();
    recalc_all(&mut wb);
    let full_ms = t_full.elapsed().as_secs_f64() * 1000.0;

    let expected_full = (ROWS as f64) * ((ROWS + 1) as f64); // 2 * sum(1..=N) = N*(N+1)
    assert_approx(
        as_num(&wb.sheet(0).value(ROWS - 1, 2)),
        expected_full,
        "initial C50000",
    );

    let rss_before = rss_mb();
    let t_deps = Instant::now();
    let deps = Deps::build(&wb);
    let deps_ms = t_deps.elapsed().as_secs_f64() * 1000.0;

    wb.sheet_mut(0).set(0, 0, num(100.0));
    let t_dirty = Instant::now();
    let dirty_count = recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
    let dirty_ms = t_dirty.elapsed().as_secs_f64() * 1000.0;
    let rss_delta = (rss_mb() - rss_before).max(0.0);

    // Changing A1 from 1 -> 100 increases B1 by 198, so every C_i increases by 198.
    assert_approx(as_num(&wb.sheet(0).value(0, 1)), 200.0, "dirty B1");
    assert_approx(as_num(&wb.sheet(0).value(0, 2)), 200.0, "dirty C1");
    assert_approx(
        as_num(&wb.sheet(0).value(ROWS - 1, 2)),
        expected_full + 198.0,
        "dirty C50000",
    );
    assert!(
        dirty_count >= ROWS as usize,
        "expected expanding prefix dirty batch to cover >= {ROWS} cells, got {dirty_count}"
    );
    assert!(
        rss_delta <= 128.0,
        "expanding formula deps+dirty RSS delta {rss_delta:.1} MiB exceeded 128 MiB"
    );
    assert!(
        dirty_ms <= 2_500.0,
        "expanding formula dirty recalc {dirty_ms:.1} ms exceeded 2500 ms (full={full_ms:.1} ms, deps={deps_ms:.1} ms)"
    );
    assert!(
        full_ms <= 4_000.0,
        "expanding formula full recalc {full_ms:.1} ms exceeded 4000 ms"
    );
}

#[test]
fn blindspot_external_link_sumifs_date_window_and_sumproduct() {
    const ROWS: u32 = 30_000;
    const GROUPS: u32 = 20;
    let mut wb = Workbook::new_blank();

    // Populate external workbook [1]Data with 30k rows: col A region, col B date, col C amount.
    let mut ext_cache = ExternalCache::new();
    let mut expected_ext_by_group = vec![0.0f64; GROUPS as usize];
    let mut expected_window_by_group = vec![0.0f64; GROUPS as usize];
    let mut expected_sp_by_group = vec![0.0f64; GROUPS as usize];
    {
        let sh = wb.sheet_mut(0);
        for r in 0..ROWS {
            let g = (r % GROUPS) as usize;
            let region = format!("R{g:02}");
            let date_serial = 45_000.0 + (r % 365) as f64;
            let amount = ((r % 97) + 1) as f64;

            ext_cache.insert((0, r, 0), Value::Text(region.clone().into()));
            ext_cache.insert((0, r, 1), Value::Number(date_serial));
            ext_cache.insert((0, r, 2), Value::Number(amount));

            sh.set(r, 0, text(region));
            sh.set(r, 1, num(date_serial));
            sh.set(r, 2, num(amount));

            expected_ext_by_group[g] += amount;
            if (45_020.0..=45_120.0).contains(&date_serial) {
                expected_window_by_group[g] += amount;
            }
            if date_serial >= 45_100.0 {
                expected_sp_by_group[g] += amount;
            }
        }
    }
    wb.links.push(ExternalBook {
        index: 1,
        part: "xl/externalLinks/externalLink1.xml".into(),
        target: "ext_source.xlsx".into(),
        abs: None,
        sheets: vec!["Data".into()],
        defined_names: Vec::new(),
        cache: ext_cache,
        refreshed: false,
    });

    // Add 1,000 external-link SUMIFS, 500 same-column date-window SUMIFS,
    // and 500 conditional SUMPRODUCT formulas on Sheet2.
    wb.sheets.push(Sheet::new("Summary"));
    {
        let sh = wb.sheet_mut(1);
        for i in 0..1_000u32 {
            let g = i % GROUPS;
            sh.set(
                i,
                0,
                formula(format!(
                    "=SUMIFS([1]Data!$C$1:$C${ROWS},[1]Data!$A$1:$A${ROWS},\"R{g:02}\")"
                )),
            );
        }
        for i in 0..500u32 {
            let g = i % GROUPS;
            sh.set(
                i,
                1,
                formula(format!(
                    "=SUMIFS(Sheet1!$C$1:$C${ROWS},Sheet1!$B$1:$B${ROWS},\">=45020\",Sheet1!$B$1:$B${ROWS},\"<=45120\",Sheet1!$A$1:$A${ROWS},\"R{g:02}\")"
                )),
            );
            sh.set(
                i,
                2,
                formula(format!(
                    "=SUMPRODUCT((Sheet1!$A$1:$A${ROWS}=\"R{g:02}\")*(Sheet1!$B$1:$B${ROWS}>=45100)*Sheet1!$C$1:$C${ROWS})"
                )),
            );
        }
    }

    let t0 = Instant::now();
    recalc_all(&mut wb);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let sh = wb.sheet(1);
    for g in 0..GROUPS {
        assert_approx(
            as_num(&sh.value(g, 0)),
            expected_ext_by_group[g as usize],
            &format!("ext SUMIFS R{g:02}"),
        );
        assert_approx(
            as_num(&sh.value(g, 1)),
            expected_window_by_group[g as usize],
            &format!("date-window SUMIFS R{g:02}"),
        );
        assert_approx(
            as_num(&sh.value(g, 2)),
            expected_sp_by_group[g as usize],
            &format!("conditional SUMPRODUCT R{g:02}"),
        );
    }
    assert!(
        elapsed_ms <= 2_500.0,
        "external SUMIFS + date-window SUMIFS + SUMPRODUCT took {elapsed_ms:.1} ms (limit 2500 ms)"
    );
}

#[test]
fn blindspot_ctrl_a_span_save_hyperlinks_merges_and_wal() {
    let mut wb = Workbook::new_blank();
    let style_a = wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([235, 244, 255]),
        ..Default::default()
    });
    let style_b = wb.styles.intern(CellStyle {
        italic: true,
        fill: Some([255, 248, 220]),
        ..Default::default()
    });

    // Build a Ctrl+A span-heavy sheet: whole-sheet column styles, 1M row-height span,
    // massive hidden tail, 2,000 hyperlinks, 2,000 merges, 5,000 data cells, and a 2,000x2 spill.
    {
        let sh = wb.sheet_mut(0);
        sh.set_col_style_range(0, MAX_COLS - 1, style_a);
        sh.row_styles.set_range(0, MAX_ROWS - 1, style_b);
        sh.row_styles_dirty = true;
        sh.rows.set_many((10_000..15_000u32).map(|r| (r, 22.5)));
        sh.hidden_rows_user.insert_range(50_000, MAX_ROWS - 1);
        sh.layout_dirty = true;

        for r in 0..5_000u32 {
            sh.set(r, 0, num(r as f64));
            sh.set(r, 1, text(format!("row_{r}")));
            sh.set_style(r, 0, style_a);
        }
        for i in 0..2_000u32 {
            sh.hyperlinks.insert(
                (i, 2),
                Hyperlink {
                    target: format!("https://example.invalid/item/{i}"),
                    location: String::new(),
                    tooltip: format!("tip-{i}"),
                    external: true,
                    span: (0, 0),
                    attributes: Vec::new(),
                },
            );
        }
        sh.hyperlinks_dirty = true;

        let merge_rects: Vec<(u32, u32, u32, u32)> =
            (0..2_000u32).map(|i| (i * 2, 4, i * 2 + 1, 5)).collect();
        assert!(sh.merges.merge_ranges(merge_rects));
        sh.merges_dirty = true;

        // Dynamic array spill (2,000 x 2 = 4,000 spilled cells).
        sh.set(0, 7, formula("=SEQUENCE(2000,2)"));
    }
    recalc_all(&mut wb);
    assert_approx(as_num(&wb.sheet(0).value(1999, 8)), 4000.0, "spill bottom-right");

    let tmp_dir = std::env::temp_dir().join(format!(
        "cellan-blindspot-io-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let path = tmp_dir.join("ctrl_a_rich.xlsx");

    let rss_before = rss_mb();
    let t_save = Instant::now();
    xlsx::save(&path, &wb).expect("fresh save Ctrl+A span-heavy xlsx");
    let fresh_ms = t_save.elapsed().as_secs_f64() * 1000.0;

    let mut reloaded = xlsx::load(&path).expect("reload Ctrl+A span-heavy xlsx");
    assert_eq!(reloaded.sheet(0).hyperlinks.len(), 2_000);
    assert_eq!(reloaded.sheet(0).merges.len(), 2_000);
    assert_approx(as_num(&reloaded.sheet(0).value(1999, 8)), 4000.0, "reloaded spill");
    assert!(
        reloaded.sheet(0).col_styles.get(&(MAX_COLS - 1)).is_some(),
        "Ctrl+A tail col_style must survive roundtrip"
    );

    // Edit 1 cell and verify delta save stays fast and lean.
    reloaded.sheet_mut(0).set(0, 0, num(98765.0));
    let t_delta = Instant::now();
    xlsx::save(&path, &reloaded).expect("delta save Ctrl+A span-heavy xlsx");
    let delta_ms = t_delta.elapsed().as_secs_f64() * 1000.0;
    let rss_delta = (rss_mb() - rss_before).max(0.0);

    let final_wb = xlsx::load(&path).expect("reload after delta save");
    assert_approx(as_num(&final_wb.sheet(0).value(0, 0)), 98765.0, "delta cell value");
    assert_eq!(final_wb.sheet(0).hyperlinks.len(), 2_000);
    assert_eq!(final_wb.sheet(0).merges.len(), 2_000);
    let _ = std::fs::remove_dir_all(&tmp_dir);

    assert!(
        fresh_ms + delta_ms <= 3_500.0,
        "fresh ({fresh_ms:.1} ms) + delta ({delta_ms:.1} ms) save exceeded 3500 ms"
    );
    assert!(
        rss_delta <= 96.0,
        "Ctrl+A span-heavy save RSS delta {rss_delta:.1} MiB exceeded 96 MiB"
    );

    // WAL delta check: 30,000 styled cells with 10 edits must return Delta, never FullSnapshot.
    let mut wal_prev = Workbook::new_blank();
    let wal_st = wal_prev.styles.intern(CellStyle {
        bold: true,
        ..Default::default()
    });
    {
        let sh = wal_prev.sheet_mut(0);
        for r in 0..30_000u32 {
            sh.set(r, 0, num(r as f64));
            sh.set_style(r, 0, wal_st);
        }
    }
    let mut wal_cur = wal_prev.clone();
    for r in 0..10u32 {
        wal_cur.sheet_mut(0).set(r * 100, 0, num(999_000.0 + r as f64));
    }
    let t_wal = Instant::now();
    let outcome = compute_wal_delta(&wal_prev, &wal_cur);
    let wal_ms = t_wal.elapsed().as_secs_f64() * 1000.0;
    match outcome {
        DeltaOutcome::Delta(ops) => {
            assert!(
                !ops.is_empty() && ops.len() <= 64,
                "expected compact WAL delta ops for 10 cell edits, got {}",
                ops.len()
            );
        }
        DeltaOutcome::NoChange => {
            panic!("expected DeltaOutcome::Delta for 10 edits on 30k styled sheet, got NoChange")
        }
        DeltaOutcome::FullSnapshot => {
            panic!("expected DeltaOutcome::Delta for 10 edits on 30k styled sheet, got FullSnapshot")
        }
    }
    assert!(
        wal_ms <= 500.0,
        "compute_wal_delta on 30k styled cells took {wal_ms:.1} ms (limit 500 ms)"
    );
}

#[test]
fn blindspot_pivot_multilevel_subtotals_and_filter_pages() {
    const ROWS: u32 = 50_000;
    const PAGE_COUNT: usize = 40;
    let mut wb = Workbook::new_blank();
    let mut expected_total = 0.0f64;
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, text("Page"));
        sh.set(0, 1, text("Region"));
        sh.set(0, 2, text("City"));
        sh.set(0, 3, text("Store"));
        sh.set(0, 4, text("Year"));
        sh.set(0, 5, text("Quarter"));
        sh.set(0, 6, text("Sales"));
        for r in 1..=ROWS {
            let i = r - 1;
            let amt = ((i % 100) + 1) as f64;
            expected_total += amt;
            sh.set(r, 0, text(format!("P{:02}", i % (PAGE_COUNT as u32))));
            sh.set(r, 1, text(format!("R{}", i % 5)));
            sh.set(r, 2, text(format!("C{}", (i / 5) % 10)));
            sh.set(r, 3, text(format!("S{}", (i / 50) % 4)));
            sh.set(r, 4, text(if i % 2 == 0 { "Y2024" } else { "Y2025" }));
            sh.set(r, 5, text(format!("Q{}", (i / 2) % 4 + 1)));
            sh.set(r, 6, num(amt));
        }
    }

    let mut opts = PivotTableOptions::default();
    opts.subtotal_pos = SubtotalPos::Bottom;
    opts.subtotal_hidden_items = true;
    opts.row_grand_totals = true;
    opts.col_grand_totals = true;
    opts.row_ext = vec![
        AxisFieldExt {
            show_subtotal: true,
            ..Default::default()
        },
        AxisFieldExt {
            show_subtotal: true,
            ..Default::default()
        },
        AxisFieldExt {
            show_subtotal: false,
            ..Default::default()
        },
    ];
    opts.col_ext = vec![
        AxisFieldExt {
            show_subtotal: true,
            ..Default::default()
        },
        AxisFieldExt {
            show_subtotal: false,
            ..Default::default()
        },
    ];

    let spec = PivotSpec2 {
        source: (0, 0, ROWS, 6),
        rows: vec![AxisField::plain(1), AxisField::plain(2), AxisField::plain(3)],
        cols: vec![AxisField::plain(4), AxisField::plain(5)],
        values: vec![ValueField {
            col: 6,
            agg: Agg::Sum,
            label: Some("Sum of Sales".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: vec![FilterField {
            col: 0,
            keep: Vec::new(),
        }],
        layout: Default::default(),
    };
    let mut base_model = PivotTableModel::new(
        "BlindspotPivot".into(),
        "Sheet1".into(),
        Some(wb.sheet(0).identity),
        0,
        (0, 0),
        spec,
    );
    base_model.options = opts;

    let t_base = Instant::now();
    let computed = compute_table_with_styles(wb.sheet(0), &wb.styles, &base_model);
    let base_ms = t_base.elapsed().as_secs_f64() * 1000.0;

    let grand_row = computed.grid.rows.last().expect("grand total row");
    let grand_val = as_num(grand_row.last().expect("grand total cell"));
    assert_approx(grand_val, expected_total, "multilevel pivot grand total");

    // Build K = 40 single-page models and evaluate in a single pass.
    let page_models: Vec<PivotTableModel> = (0..PAGE_COUNT)
        .map(|p| {
            let mut m = base_model.clone();
            m.name = format!("Page_{p:02}");
            m.spec.filters = vec![FilterField {
                col: 0,
                keep: vec![format!("P{p:02}")],
            }];
            m
        })
        .collect();

    let t_pages = Instant::now();
    let pages = compute_filter_pages_with_styles(
        wb.sheet(0),
        Some(&wb.styles),
        &base_model,
        0,
        &page_models,
    );
    let pages_ms = t_pages.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(pages.len(), PAGE_COUNT);
    let pages_sum: f64 = pages
        .iter()
        .map(|cp| as_num(cp.grid.rows.last().unwrap().last().unwrap()))
        .sum();
    assert_approx(pages_sum, expected_total, "sum of 40 filter pages");
    assert!(
        base_ms + pages_ms <= 3_500.0,
        "multilevel pivot ({base_ms:.1} ms) + 40 filter pages ({pages_ms:.1} ms) exceeded 3500 ms"
    );
}

#[test]
fn m5p3d1_1613_pivot_40_pages_subtotal_hidden_items_exercises_hidden_branch_and_per_page_keys() {
    use sheetcore::pivot::member_caption;
    use sheetcore::pivot_engine::PivotRowKind;

    const PAGE_COUNT: usize = 40;
    let regions = ["R0", "R1"];
    let cities = ["C0", "C1", "C2"]; // "C2" hidden on row level 1
    let stores = ["S0", "S1", "S2"]; // "S1" hidden on row level 2
    let years = ["Y2024", "Y2025"];
    let quarters = ["Q1", "Q2", "Q3"]; // "Q3" hidden on col level 1

    let mut wb = Workbook::new_blank();
    let mut page_total_all = [0.0f64; PAGE_COUNT];
    let mut page_total_vis = [0.0f64; PAGE_COUNT];
    let mut page_region_all = [[0.0f64; 2]; PAGE_COUNT];
    let mut page_region_vis = [[0.0f64; 2]; PAGE_COUNT];
    let mut page_region_y2024_all = [[0.0f64; 2]; PAGE_COUNT];
    let mut page_region_y2024_vis = [[0.0f64; 2]; PAGE_COUNT];
    let mut page_city_all = [[[0.0f64; 3]; 2]; PAGE_COUNT];
    let mut page_city_vis = [[[0.0f64; 3]; 2]; PAGE_COUNT];

    let mut row_idx = 0u32;
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, text("Page"));
        sh.set(0, 1, text("Region"));
        sh.set(0, 2, text("City"));
        sh.set(0, 3, text("Store"));
        sh.set(0, 4, text("Year"));
        sh.set(0, 5, text("Quarter"));
        sh.set(0, 6, text("Sales"));
        for p in 0..PAGE_COUNT {
            let page_key = format!("P{p:02}");
            for (ri, &reg) in regions.iter().enumerate() {
                for (ci, &city) in cities.iter().enumerate() {
                    for (si, &store) in stores.iter().enumerate() {
                        for (yi, &year) in years.iter().enumerate() {
                            for (qi, &qtr) in quarters.iter().enumerate() {
                                row_idx += 1;
                                let amt = ((p + 1) * 1000
                                    + (ri + 1) * 100
                                    + (ci + 1) * 10
                                    + (si + 1) * 3
                                    + (yi + 1) * 2
                                    + (qi + 1)) as f64;
                                sh.set(row_idx, 0, text(page_key.clone()));
                                sh.set(row_idx, 1, text(reg));
                                sh.set(row_idx, 2, text(city));
                                sh.set(row_idx, 3, text(store));
                                sh.set(row_idx, 4, text(year));
                                sh.set(row_idx, 5, text(qtr));
                                sh.set(row_idx, 6, num(amt));

                                let vis = city != "C2" && store != "S1" && qtr != "Q3";
                                page_total_all[p] += amt;
                                page_region_all[p][ri] += amt;
                                page_city_all[p][ri][ci] += amt;
                                if yi == 0 {
                                    page_region_y2024_all[p][ri] += amt;
                                }
                                if vis {
                                    page_total_vis[p] += amt;
                                    page_region_vis[p][ri] += amt;
                                    page_city_vis[p][ri][ci] += amt;
                                    if yi == 0 {
                                        page_region_y2024_vis[p][ri] += amt;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let make_model = |subtotal_hidden_items: bool| {
        let mut opts = PivotTableOptions::default();
        opts.subtotal_pos = SubtotalPos::Bottom;
        opts.subtotal_hidden_items = subtotal_hidden_items;
        opts.row_grand_totals = true;
        opts.col_grand_totals = true;
        opts.row_ext = vec![
            AxisFieldExt {
                show_subtotal: true,
                ..Default::default()
            },
            AxisFieldExt {
                show_subtotal: true,
                hidden_items: vec!["C2".into()],
                ..Default::default()
            },
            AxisFieldExt {
                show_subtotal: false,
                hidden_items: vec!["S1".into()],
                ..Default::default()
            },
        ];
        opts.col_ext = vec![
            AxisFieldExt {
                show_subtotal: true,
                ..Default::default()
            },
            AxisFieldExt {
                show_subtotal: false,
                hidden_items: vec!["Q3".into()],
                ..Default::default()
            },
        ];
        let spec = PivotSpec2 {
            source: (0, 0, row_idx, 6),
            rows: vec![AxisField::plain(1), AxisField::plain(2), AxisField::plain(3)],
            cols: vec![AxisField::plain(4), AxisField::plain(5)],
            values: vec![ValueField {
                col: 6,
                agg: Agg::Sum,
                label: Some("Sum of Sales".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![FilterField {
                col: 0,
                keep: Vec::new(),
            }],
            layout: Default::default(),
        };
        let mut model = PivotTableModel::new(
            "BlindspotHiddenPivot".into(),
            "Sheet1".into(),
            Some(wb.sheet(0).identity),
            0,
            (0, 0),
            spec,
        );
        model.options = opts;
        model
    };

    let model_inc = make_model(true);
    let model_exc = make_model(false);

    let base_inc = compute_table_with_styles(wb.sheet(0), &wb.styles, &model_inc);
    let base_exc = compute_table_with_styles(wb.sheet(0), &wb.styles, &model_exc);
    let all_total: f64 = page_total_all.iter().sum();
    let vis_total: f64 = page_total_vis.iter().sum();
    assert!(all_total > vis_total);
    assert_approx(
        as_num(base_inc.grid.rows.last().unwrap().last().unwrap()),
        all_total,
        "base subtotal_hidden_items=true grand total",
    );
    assert_approx(
        as_num(base_exc.grid.rows.last().unwrap().last().unwrap()),
        vis_total,
        "base subtotal_hidden_items=false grand total",
    );

    let make_page_models = |base: &PivotTableModel| -> Vec<PivotTableModel> {
        (0..PAGE_COUNT)
            .map(|p| {
                let mut m = base.clone();
                m.name = format!("Page_{p:02}");
                m.spec.filters = vec![FilterField {
                    col: 0,
                    keep: vec![format!("P{p:02}")],
                }];
                m
            })
            .collect()
    };
    let page_models_inc = make_page_models(&model_inc);
    let page_models_exc = make_page_models(&model_exc);

    let pages_inc = compute_filter_pages_with_styles(
        wb.sheet(0),
        Some(&wb.styles),
        &model_inc,
        0,
        &page_models_inc,
    );
    let pages_exc = compute_filter_pages_with_styles(
        wb.sheet(0),
        Some(&wb.styles),
        &model_exc,
        0,
        &page_models_exc,
    );
    assert_eq!(pages_inc.len(), PAGE_COUNT);
    assert_eq!(pages_exc.len(), PAGE_COUNT);

    let inspect_page = |cp: &sheetcore::pivot_engine::ComputedPivot,
                        p: usize,
                        include_hidden: bool,
                        want_grand: f64,
                        want_reg: &[f64; 2],
                        want_reg_y2024: &[f64; 2],
                        want_city: &[[f64; 3]; 2]| {
        let mode = if include_hidden { "inc_hidden" } else { "exc_hidden" };
        assert_eq!(
            cp.grid.page_filters,
            vec![("Page".to_owned(), format!("P{p:02}"))],
            "page {p} ({mode}): filter key mismatch (pages swapped?)"
        );

        // Q3 must be hidden from visible column headers while Q1 and Q2 remain visible.
        let hdr_flat: Vec<&str> = cp
            .grid
            .headers
            .iter()
            .flat_map(|r| r.iter().map(String::as_str))
            .collect();
        assert!(hdr_flat.contains(&"Q1") && hdr_flat.contains(&"Q2"));
        assert!(!hdr_flat.contains(&"Q3"), "page {p} ({mode}): Q3 must be hidden");

        let grand_col = cp
            .meta
            .col_is_grand_total
            .iter()
            .position(|&b| b)
            .expect("grand total col");
        let y2024_sub_col = cp
            .meta
            .col_is_subtotal
            .iter()
            .enumerate()
            .find_map(|(c, &is_sub)| {
                if !is_sub {
                    return None;
                }
                let path = cp.meta.col_paths_by_grid_col.get(c)?.as_ref()?;
                let caps: Vec<String> = path.iter().map(|k| member_caption(k).into_owned()).collect();
                (caps == ["Y2024"]).then_some(c)
            })
            .expect("Y2024 subtotal col");

        let data_offset = (cp.meta.page_filter_rows + cp.meta.header_rows) as usize;
        assert_eq!(cp.row_kinds_data.len(), cp.grid.rows.len());
        assert_eq!(cp.meta.row_paths_by_grid_row.len(), data_offset + cp.grid.rows.len());

        let mut detail_count = 0usize;
        let mut seen_regions = [false; 2];
        let mut seen_cities = [[false; 2]; 2];
        let mut seen_grand = false;

        for (ri, row) in cp.grid.rows.iter().enumerate() {
            let caps: Vec<String> = cp.meta.row_paths_by_grid_row[data_offset + ri]
                .as_ref()
                .map(|path| path.iter().map(|k| member_caption(k).into_owned()).collect())
                .unwrap_or_default();
            match cp.row_kinds_data[ri] {
                PivotRowKind::Detail => {
                    detail_count += 1;
                    assert_eq!(caps.len(), 3, "page {p} ({mode}): detail path depth");
                    assert_ne!(caps[1], "C2", "page {p} ({mode}): hidden C2 leaked into detail");
                    assert_ne!(caps[2], "S1", "page {p} ({mode}): hidden S1 leaked into detail");
                }
                PivotRowKind::Subtotal(0) => {
                    let reg_idx = match caps.first().map(String::as_str) {
                        Some("R0") => 0,
                        Some("R1") => 1,
                        other => panic!("page {p} ({mode}): unexpected region subtotal path {other:?}"),
                    };
                    seen_regions[reg_idx] = true;
                    assert_approx(
                        as_num(&row[grand_col]),
                        want_reg[reg_idx],
                        &format!("page {p} ({mode}) region R{reg_idx} grand subtotal"),
                    );
                    assert_approx(
                        as_num(&row[y2024_sub_col]),
                        want_reg_y2024[reg_idx],
                        &format!("page {p} ({mode}) region R{reg_idx} Y2024 subtotal"),
                    );
                }
                PivotRowKind::Subtotal(1) => {
                    let reg_idx = if caps.first().map(String::as_str) == Some("R0") { 0 } else { 1 };
                    let city_idx = match caps.get(1).map(String::as_str) {
                        Some("C0") => 0,
                        Some("C1") => 1,
                        other => panic!("page {p} ({mode}): unexpected city subtotal path {other:?}"),
                    };
                    seen_cities[reg_idx][city_idx] = true;
                    assert_approx(
                        as_num(&row[grand_col]),
                        want_city[reg_idx][city_idx],
                        &format!("page {p} ({mode}) R{reg_idx}/C{city_idx} subtotal"),
                    );
                }
                PivotRowKind::GrandTotal => {
                    seen_grand = true;
                    assert_approx(
                        as_num(&row[grand_col]),
                        want_grand,
                        &format!("page {p} ({mode}) grand total"),
                    );
                }
                _ => {}
            }
        }

        // 2 regions * 2 visible cities (C0, C1) * 2 visible stores (S0, S2) = 8 visible detail rows.
        assert_eq!(detail_count, 8, "page {p} ({mode}): visible detail row count");
        assert_eq!(seen_regions, [true, true], "page {p} ({mode}): missing region subtotal");
        assert_eq!(seen_cities, [[true, true], [true, true]], "page {p} ({mode}): missing city subtotal");
        assert!(seen_grand, "page {p} ({mode}): missing grand total row");
    };

    for p in 0..PAGE_COUNT {
        assert!(page_total_all[p] > page_total_vis[p]);
        inspect_page(
            &pages_inc[p],
            p,
            true,
            page_total_all[p],
            &page_region_all[p],
            &page_region_y2024_all[p],
            &page_city_all[p],
        );
        inspect_page(
            &pages_exc[p],
            p,
            false,
            page_total_vis[p],
            &page_region_vis[p],
            &page_region_y2024_vis[p],
            &page_city_vis[p],
        );
    }

    // Spot-check batch filter-page path parity against standalone compute_table_with_styles.
    for p in [0usize, 19, 39] {
        let single = compute_table_with_styles(wb.sheet(0), &wb.styles, &page_models_inc[p]);
        assert_eq!(pages_inc[p].grid.rows.len(), single.grid.rows.len(), "page {p} parity rows");
        for (ri, (br, sr)) in pages_inc[p].grid.rows.iter().zip(&single.grid.rows).enumerate() {
            assert_eq!(br.len(), sr.len(), "page {p} row {ri} col count");
            for (ci, (bv, sv)) in br.iter().zip(sr).enumerate() {
                match (bv, sv) {
                    (Value::Number(a), Value::Number(b)) => {
                        assert_approx(*a, *b, &format!("page {p} parity ({ri},{ci})"));
                    }
                    _ => assert_eq!(bv, sv, "page {p} parity ({ri},{ci})"),
                }
            }
        }
    }
}

#[test]
fn blindspot_dynamic_watch_bfs_axis_span_wire_and_journal() {
    // (a) 5,000 INDIRECT watches + 2,000-cell formula chain dirty BFS.
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..5_000u32 {
            sh.set(r, 0, num((r + 1) as f64));
            sh.set(r, 1, formula(format!("=INDIRECT(\"A\"&{})", r + 1)));
        }
        sh.set(0, 3, num(1.0));
        for r in 1..2_000u32 {
            sh.set(r, 3, formula(format!("=D{}+1", r)));
        }
    }
    recalc_all(&mut wb);
    assert_approx(as_num(&wb.sheet(0).value(0, 1)), 1.0, "initial INDIRECT B1");
    assert_approx(as_num(&wb.sheet(0).value(1999, 3)), 2000.0, "initial chain D2000");

    let deps = Deps::build(&wb);
    wb.sheet_mut(0).set(0, 0, num(777.0));
    wb.sheet_mut(0).set(0, 3, num(10.0));
    let t_bfs = Instant::now();
    let _ = recalc_dirty(&mut wb, &deps, &[(0, 0, 0), (0, 0, 3)]);
    let bfs_ms = t_bfs.elapsed().as_secs_f64() * 1000.0;
    assert_approx(as_num(&wb.sheet(0).value(0, 1)), 777.0, "dirty INDIRECT B1");
    assert_approx(as_num(&wb.sheet(0).value(1999, 3)), 2009.0, "dirty chain D2000");
    assert!(
        bfs_ms <= 1_000.0,
        "INDIRECT watch + 2k chain dirty recalc took {bfs_ms:.1} ms (limit 1000 ms)"
    );

    // (b1) Ctrl+A AxisStyleSpanPatch wire JSON <= 8 KiB + compact roundtrip.
    let bold = CellStyle {
        bold: true,
        fill: Some([220, 235, 250]),
        ..Default::default()
    };
    let span_patch = AxisStyleSpanPatch {
        palette: vec![bold],
        rows: vec![(0, MAX_ROWS - 1, Some(0))],
        cols: vec![(0, MAX_COLS - 1, Some(0))],
    };
    assert!(span_patch.is_within_limits());
    let span_msg = Msg::AxisStyleSpanSnapshot {
        sheet: 0,
        patch: span_patch.clone(),
    };
    assert!(span_msg.is_within_limits());
    let span_json = serde_json::to_string(&span_msg).expect("serialize AxisStyleSpanSnapshot");
    assert!(
        span_json.len() <= 8_192,
        "Ctrl+A AxisStyleSpanSnapshot wire JSON {}B exceeded 8192B",
        span_json.len()
    );
    let compact = encode_msg_compact(&span_msg);
    match decode_msg_compact(&compact).expect("decode compact AxisStyleSpanSnapshot") {
        Msg::AxisStyleSpanSnapshot { sheet: 0, patch } => assert_eq!(patch, span_patch),
        other => panic!("unexpected decoded AxisStyleSpanSnapshot: {other:?}"),
    }

    // (b2) 20,000-cell paletted TablePatch wire JSON <= 6 MiB & wire_valid().
    let mut twb = Workbook::new_blank();
    {
        let sh = twb.sheet_mut(0);
        for c in 0..4u32 {
            sh.set(0, c, text(format!("Col{c}")));
        }
        for r in 1..=5_000u32 {
            for c in 0..4u32 {
                sh.set(r, c, num((r * 4 + c) as f64));
            }
        }
    }
    let t_tbl = Instant::now();
    let table_patch = TablePatch::prepare(
        &twb,
        &TableIntent::MakeTable {
            sheet: 0,
            range: (0, 0, 5_000, 3),
            style_name: Some("TableStyleMedium9".into()),
            paint_cells: true,
        },
    )
    .expect("prepare 20k-cell paletted TablePatch");
    assert!(table_patch.wire_valid());
    let table_json = serde_json::to_string(&table_patch).expect("serialize TablePatch");
    let compressed_wire = sheetcore::wire_lz4::compress_framed(table_json.as_bytes());
    let decoded_patch: TablePatch =
        serde_json::from_str(&table_json).expect("deserialize TablePatch roundtrip");
    let tbl_ms = t_tbl.elapsed().as_secs_f64() * 1000.0;
    assert!(
        table_patch.style_palette.len() <= 32,
        "expected compact TablePatch style palette, got {}",
        table_patch.style_palette.len()
    );
    assert!(
        decoded_patch.style_palette.len() <= 32,
        "decoded TablePatch must re-deduplicate inline wire styles into compact palette, got {}",
        decoded_patch.style_palette.len()
    );
    assert!(
        compressed_wire.len() <= 1024 * 1024,
        "20k-cell TablePatch LZ4 wire frame {}B exceeded 1 MiB",
        compressed_wire.len()
    );
    assert!(
        tbl_ms <= 2_500.0,
        "20k-cell TablePatch prepare+serialize+lz4+decode took {tbl_ms:.1} ms (limit 2500 ms)"
    );

    // (c) Whole-sheet CellJournal rect + uniform-tail CoordParticipant preflight + 5k batch merges.
    let rss_before = rss_mb();
    let t_struct = Instant::now();

    let mut journal = CellJournal::default();
    journal.insert_rect(0, 0, MAX_ROWS - 1, MAX_COLS - 1);
    assert!(journal.contains(&CellRef::new(0, 0)));
    assert!(journal.contains(&CellRef::new(MAX_ROWS - 1, MAX_COLS - 1)));
    assert!(journal.contains(&CellRef::new(524_288, 8_192)));

    let mut swb = Workbook::new_blank();
    let tail_st = swb.styles.intern(CellStyle {
        fill: Some([240, 240, 240]),
        ..Default::default()
    });
    swb.sheet_mut(0).set_col_style_range(0, MAX_COLS - 1, tail_st);
    swb.sheet_mut(0).row_styles.set_range(0, MAX_ROWS - 1, tail_st);
    swb.sheet_mut(0).set(0, 0, num(1.0));
    let tx = CoordTransform::from_structural(0, &Structural::InsertRows { at: 5, n: 2 });
    for p in CoordParticipant::ALL {
        p.preflight(&swb, &tx)
            .expect("uniform tail row insert preflight must succeed in O(spans)");
    }

    let mut merges = sheetcore::merges::Merges::new();
    let rects: Vec<(u32, u32, u32, u32)> = (0..5_000u32).map(|i| (i * 2, 0, i * 2 + 1, 1)).collect();
    assert!(merges.merge_ranges(rects));
    assert_eq!(merges.len(), 5_000);

    let struct_ms = t_struct.elapsed().as_secs_f64() * 1000.0;
    let rss_delta = (rss_mb() - rss_before).max(0.0);
    assert!(
        struct_ms <= 500.0,
        "CellJournal Ctrl+A + uniform-tail preflight + 5k batch merges took {struct_ms:.1} ms (limit 500 ms)"
    );
    assert!(
        rss_delta <= 32.0,
        "CellJournal Ctrl+A + preflight + 5k merges RSS delta {rss_delta:.1} MiB exceeded 32 MiB"
    );
    assert!(Duration::from_millis(1) > Duration::ZERO);
}
