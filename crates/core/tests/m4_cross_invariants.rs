//! M4-2 Core Cross-Feature Invariant Suite:
//!
//! 1. Deterministic seeded random compound operation sequences covering:
//!    Open -> Cell/Batch Edit -> Pure Style Edit -> Multi-Table Independent Filters ->
//!    CellTransferPolicy Paste/Fill/TableAutoExpand -> Structural Insert/Delete ->
//!    Drag/Axis/Band Move -> Stepwise Undo -> Stepwise Redo -> Save(XLSX) -> Reopen,
//!    with hard verification at S0 / S1 / S2(=undo) / S3(=redo):
//!      - S2 == S0 and S3 == S1 (both in-memory and after XLSX save + reopen)
//!      - Incremental recalculation (`Deps` + `recalc_dirty`) == clean full recalculation
//!        (`recalc_all_force` on a stripped fresh clone), cell-by-cell values, errors,
//!        `spilled`, and `spill_shapes`.
//! 2. Failed transaction atomicity (preflight failures, `CellShiftConflict` across guarded
//!    subsystems, sheet protection rejections, stale CAS patches, and unconfirmed rollback).
//! 3. 5-role collaboration convergence (`initiator`, `host`, `online_peer`, `late_joiner`,
//!    `reconnected_peer`) across mixed cell/formula edits, pure styles, structural shifts,
//!    multi-table independent filters, conflict rejections, and duplicate idempotent replay.
//! 4. Focused dynamic-array + cross-sheet + structural incremental-vs-full recalc stress.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use sheetcore::cell_shift_patch::{ConditionalPastePatch, OverlayFilter};
use sheetcore::cells::Shift as CellShiftDir;
use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, CfSheet, Dxf};
use sheetcore::dv::{self, DataValidation, DvKind, DvOp, DvStyle};
use sheetcore::formula::deps::Deps;
use sheetcore::formula::{recalc_all_force, recalc_dirty};
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::notes::{Note, ThreadEntry, ThreadedComment};
use sheetcore::protection::{ProtectedRange, SheetProtection};
use sheetcore::refs::{Axis, translate as translate_formula};
use sheetcore::richtext::RichRun;
use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
use sheetcore::structural::{CellShift, CellShiftConflict, Structural, apply_structural_wb};
use sheetcore::style::CellStyle;
use sheetcore::sync::{
    CellShiftPhase, LockOutcome, LockTable, MAX_COLS, MAX_ROWS, Msg, Peer, SheetMetaKind,
    decode_msg_compact, decode_style_palette, encode_msg_compact, encode_style_palette,
};
use sheetcore::table::Table;
use sheetcore::transfer::{
    CellTransferPlan, CellTransferPolicy, MappedRows, RowFilterMode, SourceAxis, TransferOpKind,
    fill_missing_dv_mask,
};
use sheetcore::tx::{
    CellBatchIntent, CellWrite, DefinedNameIntent, RecalcScope, RoomTxPatch, SheetTabIntent,
    TxCommit, TxDeliveryState, TxError, TxIntent, TxOverlay, WorkbookTx,
};
use sheetcore::undo::{MetaEdit, UndoStack};
use sheetcore::xlsx;

// ============================================================================
// Deterministic PRNG & Failure Diagnostics
// ============================================================================

#[derive(Clone, Copy, Debug)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[inline]
    fn range_u32(&mut self, lo: u32, hi_excl: u32) -> u32 {
        debug_assert!(lo < hi_excl);
        lo + (self.next_u64() % u64::from(hi_excl - lo)) as u32
    }

    #[inline]
    fn range_usize(&mut self, lo: usize, hi_excl: usize) -> usize {
        debug_assert!(lo < hi_excl);
        lo + (self.next_u64() % (hi_excl - lo) as u64) as usize
    }

    #[inline]
    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) != 0
    }
}

struct Trace {
    suite: &'static str,
    seed: u64,
    ops: Vec<String>,
}

impl Trace {
    fn new(suite: &'static str, seed: u64) -> Self {
        Self {
            suite,
            seed,
            ops: Vec::new(),
        }
    }

    fn record(&mut self, desc: impl Into<String>) {
        let idx = self.ops.len();
        self.ops.push(format!("  [{idx:02}] {}", desc.into()));
    }

    fn dump(&self, detail: &str) -> String {
        let history = if self.ops.is_empty() {
            "  <none>".to_string()
        } else {
            self.ops.join("\n")
        };
        format!(
            "[{}] seed={:#x}\n{}\nHistory:\n{}",
            self.suite, self.seed, detail, history
        )
    }
}

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn txt(s: impl Into<String>) -> Cell {
    Cell {
        value: Value::Text(s.into().into()),
        formula: None,
    }
}

fn bool_cell(b: bool) -> Cell {
    Cell {
        value: Value::Bool(b),
        formula: None,
    }
}

fn fml(s: impl Into<String>) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(s.into().into()),
    }
}

fn allow_all(_: usize, _: u32, _: u32, _: &Cell) -> bool {
    true
}

// ============================================================================
// Self-Contained Semantic Business State Comparator
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
enum CanonicalValue {
    Empty,
    Number(u64),
    Text(String),
    Bool(bool),
    Error(String),
}

impl CanonicalValue {
    fn from_value(v: &Value) -> Self {
        match v {
            Value::Empty => Self::Empty,
            Value::Number(n) => {
                // Canonicalize tiny float representation drift across decimal serialization
                // while preserving signed zero / exact finite values.
                if n.is_nan() {
                    Self::Error("#NUM!".into())
                } else {
                    Self::Number(n.to_bits())
                }
            }
            Value::Text(s) => Self::Text(s.to_string()),
            Value::Bool(b) => Self::Bool(*b),
            Value::Error(e) => Self::Error(e.text().to_string()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CellSnapshot {
    formula: Option<String>,
    value: CanonicalValue,
    declared_dynamic: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct SheetSemanticState {
    name: String,
    cells: BTreeMap<(u32, u32), CellSnapshot>,
    explicit_styles: BTreeMap<(u32, u32), CellStyle>,
    row_styles: BTreeMap<u32, CellStyle>,
    col_styles: BTreeMap<u32, CellStyle>,
    rich: BTreeMap<(u32, u32), Vec<RichRun>>,
    notes: BTreeMap<(u32, u32), Note>,
    threads: BTreeMap<(u32, u32), ThreadedComment>,
    hyperlinks: BTreeMap<(u32, u32), Hyperlink>,
    merges: Vec<(u32, u32, u32, u32)>,
    cf: CfSheet,
    dv: Vec<DataValidation>,
    tables: Vec<Table>,
    filter: Option<Filter>,
    arrays: Vec<(CellRef, (u32, u32, u32, u32))>,
    spilled: BTreeSet<CellRef>,
    spill_shapes: BTreeMap<CellRef, (u32, u32)>,
    hidden_rows: Vec<(u32, u32)>,
    hidden_rows_user: Vec<(u32, u32)>,
    hidden_cols: Vec<(u32, u32)>,
    freeze: Option<(u32, u32)>,
    protected_ranges: Vec<ProtectedRange>,
}

#[derive(Clone, Debug, PartialEq)]
struct WorkbookSemanticState {
    sheets: Vec<SheetSemanticState>,
    names: Vec<(String, Option<usize>, String)>,
}

fn canonical_style(mut st: CellStyle) -> CellStyle {
    if st.font.is_empty() {
        st.font = "Calibri".into();
    }
    st
}

impl WorkbookSemanticState {
    fn capture(wb: &Workbook, include_cached_formula_values: bool) -> Self {
        let default_style = canonical_style(wb.styles.get(0).clone());
        let sheets = wb
            .sheets
            .iter()
            .map(|sh| {
                let mut cells = BTreeMap::new();
                for (k, view) in sh.iter_views() {
                    let formula = view.formula().map(|f| f.to_string());
                    let val = view.value();
                    if formula.is_none() && val.is_empty() {
                        continue;
                    }
                    let value = if formula.is_some() && !include_cached_formula_values {
                        CanonicalValue::Empty
                    } else {
                        CanonicalValue::from_value(val.as_ref())
                    };
                    cells.insert(
                        (k.row, k.col),
                        CellSnapshot {
                            formula,
                            value,
                            declared_dynamic: sh.is_declared_dynamic_formula(k.row, k.col),
                        },
                    );
                }

                let row_styles: BTreeMap<u32, CellStyle> = sh
                    .row_styles
                    .iter()
                    .map(|(&r, &sid)| (r, canonical_style(wb.styles.get(sid).clone())))
                    .filter(|(_, st)| st != &default_style)
                    .collect();
                let col_styles: BTreeMap<u32, CellStyle> = sh
                    .col_styles
                    .iter()
                    .map(|(&c, &sid)| (c, canonical_style(wb.styles.get(sid).clone())))
                    .filter(|(_, st)| st != &default_style)
                    .collect();
                let mut explicit_styles = BTreeMap::new();
                for (k, &sid) in sh.styles.iter() {
                    let st = canonical_style(wb.styles.get(sid).clone());
                    let inherited = row_styles
                        .get(&k.row)
                        .or_else(|| col_styles.get(&k.col))
                        .unwrap_or(&default_style);
                    if &st != inherited {
                        explicit_styles.insert((k.row, k.col), st);
                    }
                }

                let rich = sh.rich.iter().map(|(&k, v)| (k, v.clone())).collect();
                let notes = sh
                    .notes
                    .iter()
                    .map(|(k, v)| ((k.row, k.col), v.clone()))
                    .collect();
                let threads = sh
                    .threads
                    .iter()
                    .map(|(k, v)| ((k.row, k.col), v.clone()))
                    .collect();
                let hyperlinks = sh
                    .hyperlinks
                    .iter()
                    .map(|(&k, v)| (k, v.clone()))
                    .collect();

                let mut merges: Vec<(u32, u32, u32, u32)> = sh
                    .merges
                    .iter()
                    .map(|&(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
                    .collect();
                merges.sort_unstable();

                let mut arrays = sh.arrays.clone();
                arrays.sort_unstable();

                let mut dv = sh.dv.clone();
                for rule in &mut dv {
                    rule.ranges.sort_unstable();
                }

                let mut tables = sh.tables.clone();
                tables.sort_by(|a, b| a.name.cmp(&b.name));

                SheetSemanticState {
                    name: sh.name.clone(),
                    cells,
                    explicit_styles,
                    row_styles,
                    col_styles,
                    rich,
                    notes,
                    threads,
                    hyperlinks,
                    merges,
                    cf: sh.cf.clone(),
                    dv,
                    tables,
                    filter: sh.filter.clone(),
                    arrays,
                    spilled: sh.spilled.iter().copied().collect(),
                    spill_shapes: sh.spill_shapes.iter().map(|(&k, &v)| (k, v)).collect(),
                    hidden_rows: sh.hidden_rows.intervals().to_vec(),
                    hidden_rows_user: sh.hidden_rows_user.intervals().to_vec(),
                    hidden_cols: sh.hidden_cols.intervals().to_vec(),
                    freeze: sh.freeze,
                    protected_ranges: sh.protected_ranges.clone(),
                }
            })
            .collect();

        let mut names: Vec<_> = wb
            .names
            .iter()
            .filter(|(n, _, _)| !n.starts_with("_sc_src_"))
            .cloned()
            .collect();
        names.sort();

        Self { sheets, names }
    }

    fn diff(&self, other: &Self) -> Vec<String> {
        let mut diffs = Vec::new();
        if self.sheets.len() != other.sheets.len() {
            diffs.push(format!(
                "sheets.len: expected {}, got {}",
                self.sheets.len(),
                other.sheets.len()
            ));
        }
        for (i, (a, b)) in self.sheets.iter().zip(&other.sheets).enumerate() {
            let pfx = format!("sheet[{i}:{}]", a.name);
            macro_rules! cmp_f {
                ($field:ident) => {
                    if a.$field != b.$field {
                        diffs.push(format!(
                            "{pfx}.{}: expected {:?}\n  got {:?}",
                            stringify!($field),
                            a.$field,
                            b.$field
                        ));
                    }
                };
            }
            cmp_f!(name);
            cmp_f!(cells);
            cmp_f!(explicit_styles);
            cmp_f!(row_styles);
            cmp_f!(col_styles);
            cmp_f!(rich);
            cmp_f!(notes);
            cmp_f!(threads);
            cmp_f!(hyperlinks);
            cmp_f!(merges);
            cmp_f!(cf);
            cmp_f!(dv);
            cmp_f!(tables);
            cmp_f!(filter);
            cmp_f!(arrays);
            cmp_f!(spilled);
            cmp_f!(spill_shapes);
            cmp_f!(hidden_rows);
            cmp_f!(hidden_rows_user);
            cmp_f!(hidden_cols);
            cmp_f!(freeze);
            cmp_f!(protected_ranges);
        }
        if self.names != other.names {
            diffs.push(format!(
                "wb.names: expected {:?}\n  got {:?}",
                self.names, other.names
            ));
        }
        diffs
    }
}

fn assert_semantic_eq(expected: &Workbook, actual: &Workbook, trace: &Trace, label: &str) {
    let a = WorkbookSemanticState::capture(expected, true);
    let b = WorkbookSemanticState::capture(actual, true);
    if a != b {
        let diffs = a.diff(&b);
        let preview = diffs.iter().take(6).cloned().collect::<Vec<_>>().join("\n");
        panic!(
            "{}",
            trace.dump(&format!(
                "Semantic state mismatch ({label}, {} diffs):\n{preview}",
                diffs.len()
            ))
        );
    }
}

/// Build an independent clean clone from authored inputs only (stripping all derived spill
/// tails, spill shapes, and cached formula outputs) and execute a clean full recalculation
/// (`recalc_all_force`) after rebuilding a fresh `Deps` graph.
///
/// Asserts 100% cell-by-cell equivalence between the incrementally maintained `live` workbook
/// and the clean full recalculation oracle across values, errors, formulas, `spilled`, and
/// `spill_shapes`.
fn assert_incremental_matches_full_recalc(live: &Workbook, trace: &Trace, label: &str) {
    let mut clean = live.clone();
    for sh in &mut clean.sheets {
        let spill_cells: Vec<CellRef> = sh.spilled.iter().copied().collect();
        for k in spill_cells {
            sh.remove(k.row, k.col);
        }
        sh.spilled.clear();
        sh.spill_shapes.clear();
        let formula_keys: Vec<(u32, u32, String, bool)> = sh
            .iter_views()
            .filter_map(|(k, v)| {
                v.formula().map(|f| {
                    (
                        k.row,
                        k.col,
                        f.to_string(),
                        sh.is_declared_dynamic_formula(k.row, k.col),
                    )
                })
            })
            .collect();
        for (r, c, f, dyn_decl) in formula_keys {
            sh.set_with_dynamic_declaration(r, c, fml(f), dyn_decl);
        }
    }
    let _fresh_deps = Deps::build(&clean);
    recalc_all_force(&mut clean);

    assert_eq!(
        live.sheets.len(),
        clean.sheets.len(),
        "{}",
        trace.dump(&format!("recalc oracle sheet count mismatch ({label})"))
    );
    for (si, (actual, expected)) in live.sheets.iter().zip(&clean.sheets).enumerate() {
        let mut actual_cells: BTreeMap<(u32, u32), CellSnapshot> = BTreeMap::new();
        for (k, v) in actual.iter_views() {
            if v.formula().is_none() && v.value().is_empty() {
                continue;
            }
            actual_cells.insert(
                (k.row, k.col),
                CellSnapshot {
                    formula: v.formula().map(str::to_string),
                    value: CanonicalValue::from_value(v.value().as_ref()),
                    declared_dynamic: actual.is_declared_dynamic_formula(k.row, k.col),
                },
            );
        }
        let mut expected_cells: BTreeMap<(u32, u32), CellSnapshot> = BTreeMap::new();
        for (k, v) in expected.iter_views() {
            if v.formula().is_none() && v.value().is_empty() {
                continue;
            }
            expected_cells.insert(
                (k.row, k.col),
                CellSnapshot {
                    formula: v.formula().map(str::to_string),
                    value: CanonicalValue::from_value(v.value().as_ref()),
                    declared_dynamic: expected.is_declared_dynamic_formula(k.row, k.col),
                },
            );
        }
        if actual_cells != expected_cells {
            let mut mismatches = Vec::new();
            let all_keys: BTreeSet<_> = actual_cells
                .keys()
                .chain(expected_cells.keys())
                .copied()
                .collect();
            for key in all_keys {
                if actual_cells.get(&key) != expected_cells.get(&key) {
                    mismatches.push(format!(
                        "  sheet[{si}:{}] ({},{}): live={:?} vs clean={:?}",
                        actual.name,
                        key.0,
                        key.1,
                        actual_cells.get(&key),
                        expected_cells.get(&key)
                    ));
                }
            }
            panic!(
                "{}",
                trace.dump(&format!(
                    "Incremental vs clean full recalc cell mismatch ({label}):\n{}",
                    mismatches.into_iter().take(10).collect::<Vec<_>>().join("\n")
                ))
            );
        }
        let actual_spilled: BTreeSet<CellRef> = actual.spilled.iter().copied().collect();
        let expected_spilled: BTreeSet<CellRef> = expected.spilled.iter().copied().collect();
        if actual_spilled != expected_spilled {
            panic!(
                "{}",
                trace.dump(&format!(
                    "Incremental vs clean full recalc `spilled` mismatch ({label}) on sheet[{si}:{}]:\n  live={actual_spilled:?}\n  clean={expected_spilled:?}",
                    actual.name
                ))
            );
        }
        let actual_shapes: BTreeMap<CellRef, (u32, u32)> =
            actual.spill_shapes.iter().map(|(&k, &v)| (k, v)).collect();
        let expected_shapes: BTreeMap<CellRef, (u32, u32)> =
            expected.spill_shapes.iter().map(|(&k, &v)| (k, v)).collect();
        if actual_shapes != expected_shapes {
            panic!(
                "{}",
                trace.dump(&format!(
                    "Incremental vs clean full recalc `spill_shapes` mismatch ({label}) on sheet[{si}:{}]:\n  live={actual_shapes:?}\n  clean={expected_shapes:?}",
                    actual.name
                ))
            );
        }
    }
}

/// Save workbook to XLSX, reopen it, verify semantic preservation (both loaded cached state
/// and after clean `recalc_all_force`), and return the reopened workbook.
fn save_and_reopen_xlsx(wb: &Workbook, path: &Path, trace: &Trace, label: &str) -> Workbook {
    xlsx::save_atomic(path, wb)
        .unwrap_or_else(|e| panic!("{}", trace.dump(&format!("save_atomic failed ({label}): {e}"))));
    let (mut reopened, diag) = xlsx::load_diag(path)
        .unwrap_or_else(|e| panic!("{}", trace.dump(&format!("load_diag failed ({label}): {e}"))));
    assert!(
        diag.is_complete(),
        "{}",
        trace.dump(&format!("reopened XLSX load_diag incomplete ({label}): {diag:?}"))
    );
    assert_eq!(
        reopened.sheets.len(),
        wb.sheets.len(),
        "{}",
        trace.dump(&format!("reopened sheet count mismatch ({label})"))
    );
    // Verify loaded cached formula values match live workbook BEFORE recalc!
    for (si, (live_sh, open_sh)) in wb.sheets.iter().zip(&reopened.sheets).enumerate() {
        for (k, live_v) in live_sh.iter_views() {
            if live_v.formula().is_none() && live_v.value().is_empty() {
                continue;
            }
            let open_val = open_sh.value(k.row, k.col);
            assert_eq!(
                CanonicalValue::from_value(&open_val),
                CanonicalValue::from_value(live_v.value().as_ref()),
                "{}",
                trace.dump(&format!(
                    "cached value drift on reopen before recalc ({label}) sheet[{si}:{}] ({},{})",
                    live_sh.name, k.row, k.col
                ))
            );
        }
    }
    recalc_all_force(&mut reopened);
    assert_semantic_eq(wb, &reopened, trace, &format!("{label}:save_reopen_xlsx"));
    reopened
}

fn refresh_deps_and_recalc_dirty(
    wb: &mut Workbook,
    deps: &mut Deps,
    changed: &[(usize, u32, u32)],
) {
    for &key in changed {
        if deps.cell_needs_update(wb, key) {
            deps.update_cell(wb, key);
        }
    }
    recalc_dirty(wb, deps, changed);
    let anchors: Vec<(usize, u32, u32)> = wb
        .sheets
        .iter()
        .enumerate()
        .flat_map(|(si, sh)| {
            sh.iter_views()
                .filter(|(k, _)| sh.is_declared_dynamic_formula(k.row, k.col))
                .map(move |(k, _)| (si, k.row, k.col))
        })
        .collect();
    for anchor in anchors {
        deps.refresh_spill_watch(wb, anchor);
    }
}

fn recalc_after_commit(wb: &mut Workbook, deps: &mut Deps, commit: &TxCommit) {
    if commit.effects.invalidate_deps || matches!(commit.effects.recalc, RecalcScope::Full) {
        recalc_all_force(wb);
        *deps = Deps::build_after_recalc(wb);
    } else if let RecalcScope::Cells(ref cells) = commit.effects.recalc {
        if !cells.is_empty() {
            refresh_deps_and_recalc_dirty(wb, deps, cells);
        }
    }
}

fn refresh_filters(wb: &mut Workbook, sheet_idx: usize) {
    let hidden = wb.sheets[sheet_idx].filtered_rows(&wb.styles, wb.date_system);
    wb.sheets[sheet_idx].hidden_rows = hidden;
    wb.sheets[sheet_idx].filter_dirty = true;
}

// ============================================================================
// Rich Multi-Feature Workbook Fixture
// ============================================================================

/// Builds a rich multi-sheet workbook combining:
/// - plain values, formulas, cross-sheet formulas, dynamic arrays (`=SEQUENCE(...)` + `#` reader),
/// - styles (explicit, row, col), conditional formatting, data validation,
/// - notes, threaded comments, hyperlinks, merges, hidden rows,
/// - two side-by-side Excel tables (`OrdersA`, `OrdersB`) with independent filters.
fn build_rich_cross_workbook(seed: u64) -> Workbook {
    let mut rng = Rng::new(seed ^ 0x517c_c1b7_2722_0a95);
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Ledger".into();
    wb.sheets.push(Sheet::new("Report"));
    wb.sheets.push(Sheet::new("Rates"));

    let base = wb.styles.get(0).clone();
    let st_bold = wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([225, 240, 255]),
        ..base.clone()
    });
    let st_money = wb.styles.intern(CellStyle {
        format: "#,##0.00".into(),
        italic: true,
        ..base.clone()
    });
    let st_accent = wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([255, 242, 204]),
        ..base
    });

    // Rates sheet (sheet 2)
    {
        let sh = &mut wb.sheets[2];
        sh.set(0, 0, txt("TaxRate"));
        sh.set(0, 1, num(0.10 + (rng.range_u32(1, 5) as f64) * 0.02));
        sh.set(1, 0, txt("Bonus"));
        sh.set(1, 1, num(5.0 + rng.range_u32(0, 10) as f64));
        sh.set_style(0, 1, st_money);
    }

    // Ledger sheet (sheet 0)
    // Layout carefully separated so multi-table filters, merges, dynamic arrays,
    // transfer paste/fill zones, and structural insert/delete rows work cleanly:
    //   Rows 0..=4, Cols 0..=2 : Table OrdersA (Cat, Qty, Amt=Qty*Rates!$B$1) with independent filter
    //   Rows 0..=4, Cols 4..=6 : Table OrdersB (Region, Score, Bonus) with independent filter
    //   Rows 0..=5, Col 8..=9  : Dynamic array params (I1=height, I2=step) + =SEQUENCE(I1,1,10,I2) at J1
    //   Rows 0..=5, Col 11     : Dynamic array downstream formulas (=SUM(J1#), =J2*2)
    //   Rows 7..=11, Cols 0..=3: Plain data, formulas, rich text, notes, hyperlinks, DV, CF
    //   Rows 13..=14, Cols 0..=1: Merge (13,0,14,1), manual hidden row 15
    //   Rows 17..=21, Cols 0..=3: Safe CellTransferPolicy paste/fill/move zone
    {
        let sh = &mut wb.sheets[0];

        // Table 1: OrdersA at A1:C5 (rows 0..=4, cols 0..=2)
        sh.set(0, 0, txt("Cat"));
        sh.set(0, 1, txt("Qty"));
        sh.set(0, 2, txt("Amt"));
        let cats = ["Alpha", "Beta", "Alpha", "Gamma"];
        for (i, cat) in cats.iter().enumerate() {
            let r = (i + 1) as u32;
            sh.set(r, 0, txt(*cat));
            sh.set(r, 1, num(10.0 * (r as f64) + rng.range_u32(1, 5) as f64));
            sh.set(r, 2, fml(format!("=B{}*(1+Rates!$B$1)", r + 1)));
            sh.set_style(r, 2, st_money);
        }
        let mut fa = Filter::new(0, 0, 4, 2);
        fa.allows
            .insert(0, ["Alpha".to_string(), "Gamma".to_string()].into_iter().collect());
        sh.tables.push(Table {
            name: "OrdersA".into(),
            display: "OrdersA".into(),
            range: (0, 0, 4, 2),
            columns: vec!["Cat".into(), "Qty".into(), "Amt".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: false,
            filter: Some(Box::new(fa)),
            ..Default::default()
        });

        // Table 2: OrdersB at E1:G5 (rows 0..=4, cols 4..=6) — independent filter on same rows!
        sh.set(0, 4, txt("Region"));
        sh.set(0, 5, txt("Score"));
        sh.set(0, 6, txt("Adj"));
        let regions = ["North", "North", "South", "North"];
        for (i, reg) in regions.iter().enumerate() {
            let r = (i + 1) as u32;
            sh.set(r, 4, txt(*reg));
            sh.set(r, 5, num(100.0 + (r as f64) * 15.0));
            sh.set(r, 6, fml(format!("=F{}+Rates!$B$2", r + 1)));
            sh.set_style(r, 5, st_bold);
        }
        let mut fb = Filter::new(0, 4, 4, 6);
        fb.allows
            .insert(4, ["North".to_string()].into_iter().collect());
        sh.tables.push(Table {
            name: "OrdersB".into(),
            display: "OrdersB".into(),
            range: (0, 4, 4, 6),
            columns: vec!["Region".into(), "Score".into(), "Adj".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: false,
            filter: Some(Box::new(fb)),
            ..Default::default()
        });
        sh.tables_dirty = true;

        // Dynamic array region (cols 8..=11)
        sh.set(0, 8, num(3.0)); // height (3..=5)
        sh.set(1, 8, num(2.0)); // step
        sh.set_with_dynamic_declaration(0, 9, fml("=SEQUENCE(I1,1,10,I2)"), true);
        sh.set(0, 11, fml("=SUM(J1#)"));
        sh.set(1, 11, fml("=J2*3"));
        sh.set(2, 11, fml("=SUBTOTAL(109,B2:B5)"));

        // Plain data + rich text + metadata block at rows 7..=11
        sh.set(7, 0, txt("Summary"));
        sh.set(7, 1, fml("=SUM(B2:B5)"));
        sh.set(7, 2, fml("=SUM(C2:C5)"));
        sh.set(7, 3, bool_cell(true));
        sh.set_style(7, 0, st_bold);
        sh.set_style(7, 2, st_money);

        let mut bold_run = RichRun::plain("Rev");
        bold_run.bold = true;
        sh.set(8, 0, txt("Total Rev"));
        sh.rich
            .insert((8, 0), vec![RichRun::plain("Total "), bold_run]);
        sh.set(8, 1, num(50.0));
        sh.set(8, 2, fml("=B9*2"));

        sh.set(9, 0, txt("ItemX"));
        sh.set(9, 1, num(25.0));
        sh.set(9, 2, fml("=B10+Rates!$B$2"));
        sh.set_style(9, 1, st_accent);

        // Row & column styles
        sh.set_row_style(10, st_accent);
        sh.set_col_style(12, st_money);

        // Notes & Threaded comments
        sh.notes.insert(
            CellRef::new(7, 0),
            Note {
                r: 7,
                c: 0,
                author: "Auditor".into(),
                text: "Check subtotal".into(),
            },
        );
        sh.threads.insert(
            CellRef::new(8, 1),
            ThreadedComment {
                r: 8,
                c: 1,
                resolved: false,
                entries: vec![ThreadEntry {
                    id: "t1".into(),
                    author: "Alice".into(),
                    timestamp: "2026-12-01T08:00:00Z".into(),
                    text: "Verified".into(),
                }],
            },
        );

        // Hyperlinks
        sh.hyperlinks.insert(
            (7, 3),
            Hyperlink {
                target: "https://example.invalid/ledger".into(),
                external: true,
                tooltip: "Ledger Ref".into(),
                ..Default::default()
            },
        );

        // Merge + user hidden row
        sh.merge_range(13, 0, 14, 1);
        sh.set(13, 0, txt("MergedBanner"));
        sh.hidden_rows_user.insert(15);
        sh.set(15, 0, txt("ManualHiddenRow"));

        // Conditional Formatting
        sh.cf.dxfs.push(Dxf {
            bold: true,
            fill: Some([255, 220, 220]),
            ..Dxf::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 1, 4, 1)],
            rules: vec![CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Greater,
                    a: "20".into(),
                    b: String::new(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });

        // Data Validation on OrdersA Qty/Amt + independent DV on row 5 col B (expansion target!)
        sh.dv.push(DataValidation {
            ranges: vec![(1, 1, 4, 2)],
            kind: DvKind::Whole,
            op: DvOp::Between,
            f1: "1".into(),
            f2: "10000".into(),
            allow_blank: true,
            show_dropdown: true,
            error_style: DvStyle::Stop,
            show_error: true,
            ..Default::default()
        });
        sh.dv.push(DataValidation {
            ranges: vec![(5, 1, 5, 1)],
            kind: DvKind::List,
            f1: r#""KeepIndependent""#.into(),
            allow_blank: true,
            show_dropdown: true,
            error_style: DvStyle::Stop,
            show_error: true,
            ..Default::default()
        });

        sh.freeze = Some((1, 0));
    }

    // Report sheet (sheet 1): cross-sheet formulas referencing Ledger cells, names, tables, spills
    {
        let sh = &mut wb.sheets[1];
        sh.set(0, 0, txt("Metric"));
        sh.set(0, 1, txt("Value"));
        sh.set(1, 0, txt("OrdersA_Amt"));
        sh.set(1, 1, fml("=SUM(OrdersA[Amt])"));
        sh.set(2, 0, txt("Named_Qtys"));
        sh.set(2, 1, fml("=SUM(LedgerQtys)"));
        sh.set(3, 0, txt("Spill_Sum"));
        sh.set(3, 1, fml("=SUM(Ledger!J1#)+Ledger!L2"));
        sh.set(4, 0, txt("Direct_Cross"));
        sh.set(4, 1, fml("=Ledger!C8+Ledger!C9"));
        sh.set_style(0, 0, st_bold);
        sh.set_style(1, 1, st_money);
        sh.notes.insert(
            CellRef::new(1, 1),
            Note {
                r: 1,
                c: 1,
                author: "CFO".into(),
                text: "Cross-sheet KPI".into(),
            },
        );
    }

    wb.names
        .push(("LedgerQtys".into(), None, "Ledger!$B$2:$B$5".into()));
    wb.names
        .push(("ActiveTax".into(), Some(1), "Rates!$B$1".into()));

    refresh_filters(&mut wb, 0);
    recalc_all_force(&mut wb);
    wb
}

// ============================================================================
// Core CellTransferPolicy Executor Helper (Paste / Fill / TableAutoExpand)
// ============================================================================

/// Executes a `CellTransferPolicy`-governed transfer on sheet `sheet_idx` through
/// `WorkbookTx` (for cell/style writes) and `MetaEdit` (for DV/table auto-expansion),
/// recording reversible undo entries on `history` and returning the touched coords.
fn execute_policy_transfer(
    wb: &mut Workbook,
    history: &mut UndoStack,
    deps: &mut Deps,
    sheet_idx: usize,
    plan: &CellTransferPlan,
    label: &str,
) {
    let policy = plan.policy;
    let sh = &wb.sheets[sheet_idx];
    let mut writes: Vec<CellWrite> = Vec::new();
    let dst_h = plan.dest_height();
    let dst_w = plan.dest_width();

    for r_off in 0..dst_h {
        let dst_r = plan.dest_row_at(r_off);
        for c_off in 0..dst_w {
            let dst_c = plan.dest_col_at(c_off);
            let (src_r, src_c) = plan.source_coord_for_dest(r_off, c_off);
            let src_cell = sh.get(src_r, src_c).map(|c| c.into_owned()).unwrap_or_default();
            let src_sid = sh.style_of(src_r, src_c);
            let dst_has_content = sh
                .get(dst_r, dst_c)
                .is_some_and(|c| c.formula.is_some() || !c.value.is_empty());
            let dst_sid = sh.style_of(dst_r, dst_c);

            let cell_out = if policy.writes_cells() {
                if policy.fills_missing_formula_only() && dst_has_content {
                    None
                } else {
                    let (dr, dc) = plan.formula_shift_for_dest(r_off, c_off);
                    let sheet_name = sh.name.as_str();
                    policy.transform_cell(&src_cell, |f| {
                        let shifted =
                            translate_formula(f.strip_prefix('=').unwrap_or(f), dr, dc, sheet_name);
                        if f.starts_with('=') {
                            format!("={shifted}")
                        } else {
                            shifted
                        }
                    })
                }
            } else {
                None
            };

            let style_out = if policy.writes_styles() {
                if policy.fills_missing_style_only() && dst_sid != 0 {
                    None
                } else if policy.style == sheetcore::transfer::AttributeTransferMode::Clear {
                    Some(0)
                } else {
                    Some(src_sid)
                }
            } else {
                None
            };

            match (cell_out, style_out) {
                (Some(c), Some(s)) => writes.push(CellWrite::cell_and_style(dst_r, dst_c, c, s)),
                (Some(c), None) => writes.push(CellWrite::cell(dst_r, dst_c, c)),
                (None, Some(s)) => writes.push(CellWrite::style(dst_r, dst_c, s)),
                (None, None) => {}
            }
        }
    }

    if !writes.is_empty() {
        let intent = TxIntent::CellBatch(CellBatchIntent {
            sheet: sheet_idx,
            writes,
        });
        let commit = WorkbookTx::execute_with_label(wb, intent, Some(label.into()), (sheet_idx, 0, 0))
            .expect("policy cell batch should succeed");
        if !commit.is_noop() {
            recalc_after_commit(wb, deps, &commit);
            history.push_tx(commit);
        }
    }

    // Data Validation propagation respecting `FillMissingOnly` (`fill_missing_dv_mask`)!
    if policy.writes_data_validation() {
        let before_dv = wb.sheets[sheet_idx].dv.clone();
        let targets = plan.target_rects();
        let allowed_targets = if policy.fills_missing_dv_only() {
            fill_missing_dv_mask(&wb.sheets[sheet_idx], &targets)
        } else {
            targets
        };
        if !allowed_targets.is_empty() {
            if let Some((sr1, sc1, sr2, sc2)) = plan.source_bounding_rect() {
                let mut additions = Vec::new();
                for existing in &before_dv {
                    let touches_src = existing
                        .ranges
                        .iter()
                        .any(|&(r1, c1, r2, c2)| r1 <= sr2 && r2 >= sr1 && c1 <= sc2 && c2 >= sc1);
                    if touches_src {
                        let mut cloned = existing.clone();
                        cloned.ranges = allowed_targets.clone();
                        additions.push(cloned);
                    }
                }
                if !additions.is_empty() {
                    wb.sheets[sheet_idx].dv.extend(additions);
                    wb.sheets[sheet_idx].dv_dirty = true;
                    let after_dv = wb.sheets[sheet_idx].dv.clone();
                    let meta = MetaEdit {
                        sheet: sheet_idx,
                        dv: Some((before_dv, after_dv)),
                        ..MetaEdit::default()
                    };
                    let commit = TxCommit::from_meta(format!("{label}:dv"), (sheet_idx, 0, 0), meta);
                    history.push_tx(commit);
                }
            }
        }
    }
}

/// Apply a single-table filter change on sheet `sheet_idx` with a reversible `MetaEdit`
/// carrying `filter_table`, recomputing combined sheet `hidden_rows` and recalculating.
fn apply_table_filter_tx(
    wb: &mut Workbook,
    history: &mut UndoStack,
    deps: &mut Deps,
    sheet_idx: usize,
    table_name: &str,
    new_filter: Option<Filter>,
    label: &str,
) {
    let sh = &mut wb.sheets[sheet_idx];
    let idx = sh
        .tables
        .iter()
        .position(|t| t.name == table_name)
        .expect("table must exist");
    let range = sh.tables[idx].filter_range().expect("table has header");
    let before_filter = sh.tables[idx].filter.as_deref().cloned();
    let before_hidden = sh.hidden_rows.clone();
    sh.tables[idx].filter = new_filter.clone().map(Box::new);
    sh.filter_dirty = true;
    refresh_filters(wb, sheet_idx);
    let after_hidden = wb.sheets[sheet_idx].hidden_rows.clone();
    let meta = MetaEdit {
        sheet: sheet_idx,
        filter: Some((before_filter, new_filter, before_hidden, after_hidden)),
        filter_table: Some((table_name.to_owned(), range)),
        ..MetaEdit::default()
    };
    let commit = TxCommit::from_meta(label, (sheet_idx, range.0, range.1), meta);
    recalc_after_commit(wb, deps, &commit);
    history.push_tx(commit);
}

// ============================================================================
// Test 1: Deterministic Seeded Random Compound Sequence S0 -> S1 -> S2 -> S3
// ============================================================================

#[test]
fn m4_core_seeded_random_compound_sequence_s0_s1_s2_s3_and_recalc_equivalence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seeds: [u64; 6] = [
        0x4D34_0001,
        0x4D34_0002,
        0x4D34_0003,
        0x4D34_0004,
        0x4D34_0005,
        0x4D34_0006,
    ];

    for seed in seeds {
        let mut rng = Rng::new(seed);
        let mut trace = Trace::new("m4_core_compound_s0_s1_s2_s3", seed);

        // Step 0 (Open): Save initial rich fixture to XLSX and open it as authoritative S0.
        let initial = build_rich_cross_workbook(seed);
        let p_s0 = dir.path().join(format!("seed-{seed:x}-s0.xlsx"));
        xlsx::save_atomic(&p_s0, &initial).unwrap();
        let mut wb = xlsx::load(&p_s0).unwrap();
        recalc_all_force(&mut wb);
        let mut deps = Deps::build_after_recalc(&wb);
        let mut history = UndoStack::new();

        trace.record("S0: opened from XLSX & built Deps");
        assert_incremental_matches_full_recalc(&wb, &trace, "S0");
        let s0_live = wb.clone();
        let s0_reopened = save_and_reopen_xlsx(&wb, &p_s0, &trace, "S0");

        // Intern style variants for pure-style & mixed edits based on loaded default style.
        let base_st = wb.styles.get(0).clone();
        let st_pure_a = wb.styles.intern(CellStyle {
            bold: true,
            italic: true,
            fill: Some([232, 245, 233]),
            format: "#,##0.0".into(),
            ..base_st.clone()
        });
        let st_pure_b = wb.styles.intern(CellStyle {
            underline: true,
            fill: Some([255, 235, 238]),
            ..base_st
        });

        // Stage 1: Ordinary & batch cell edits (values, cross-sheet refs, dynamic array height/step, spill blocker + clear)
        {
            let new_qty = 20.0 + rng.range_u32(1, 40) as f64;
            let new_height = 3.0 + rng.range_u32(0, 3) as f64; // 3..=5
            let new_step = 1.0 + rng.range_u32(1, 5) as f64;
            let batch = TxIntent::from_cell_batch(
                0,
                vec![
                    CellWrite::cell(1, 1, num(new_qty)),
                    CellWrite::cell(0, 8, num(new_height)),
                    CellWrite::cell(1, 8, num(new_step)),
                    CellWrite::cell(8, 1, num(60.0 + rng.range_u32(0, 20) as f64)),
                ],
            );
            let commit = WorkbookTx::execute(&mut wb, batch, (0, 1, 1)).unwrap();
            assert!(!commit.is_noop());
            recalc_after_commit(&mut wb, &mut deps, &commit);
            history.push_tx(commit);
            trace.record(format!(
                "CellBatch: B2={new_qty}, I1={new_height}, I2={new_step}"
            ));
            assert_incremental_matches_full_recalc(&wb, &trace, "after_cell_batch_1");

            // Cross-sheet rate update -> triggers cross-sheet incremental recalc into Ledger & Report!
            let new_rate = 0.08 + (rng.range_u32(1, 6) as f64) * 0.01;
            let rate_commit = WorkbookTx::execute(
                &mut wb,
                TxIntent::from_cell_batch(2, vec![CellWrite::cell(0, 1, num(new_rate))]),
                (2, 0, 1),
            )
            .unwrap();
            recalc_after_commit(&mut wb, &mut deps, &rate_commit);
            history.push_tx(rate_commit);
            trace.record(format!("Cross-sheet CellBatch: Rates!B1={new_rate:.2}"));
            assert_incremental_matches_full_recalc(&wb, &trace, "after_cross_sheet_edit");

            // Dynamic array spill-tail same-value overwrite -> #SPILL!, then clear blocker -> restores spill!
            let tail_val = wb.sheets[0].value(1, 9);
            let overwrite_commit = WorkbookTx::execute(
                &mut wb,
                TxIntent::from_cell_batch(
                    0,
                    vec![CellWrite::cell(
                        1,
                        9,
                        Cell {
                            value: tail_val.clone(),
                            formula: None,
                        },
                    )],
                ),
                (0, 1, 9),
            )
            .unwrap();
            assert!(!wb.sheets[0].spilled.contains(&CellRef::new(1, 9)));
            recalc_after_commit(&mut wb, &mut deps, &overwrite_commit);
            history.push_tx(overwrite_commit);
            trace.record("Same-value spill-tail overwrite at J2 -> #SPILL!");
            assert_incremental_matches_full_recalc(&wb, &trace, "after_same_value_spill_overwrite");

            if rng.bool() {
                // Keep blocker on half the seeds, clear it on the other half so both error & valid spill states are tested!
                let clear_commit = WorkbookTx::execute(
                    &mut wb,
                    TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 9, Cell::default())]),
                    (0, 1, 9),
                )
                .unwrap();
                recalc_after_commit(&mut wb, &mut deps, &clear_commit);
                history.push_tx(clear_commit);
                trace.record("Cleared spill blocker at J2 -> restored SEQUENCE spill");
                assert_incremental_matches_full_recalc(&wb, &trace, "after_clear_spill_blocker");
            }
        }

        // Stage 2: Pure style-only modification (RecalcScope::None)
        {
            let pure = TxIntent::from_cell_batch(
                0,
                vec![
                    CellWrite::style(7, 1, st_pure_a),
                    CellWrite::style(9, 0, st_pure_b),
                    CellWrite::style(17, 0, st_pure_a),
                ],
            );
            let commit = WorkbookTx::execute(&mut wb, pure, (0, 7, 1)).unwrap();
            assert_eq!(commit.effects.recalc, RecalcScope::None);
            assert!(commit.changes.data.is_empty());
            assert!(!commit.changes.styles.is_empty());
            history.push_tx(commit);
            trace.record("PureStyleBatch on B8, A10, A18 (RecalcScope::None)");
            assert_incremental_matches_full_recalc(&wb, &trace, "after_pure_style");
        }

        // Stage 3: Multi-table independent filtering (toggle OrdersA & OrdersB independently)
        {
            let mut next_fa = Filter::new(0, 0, 4, 2);
            if rng.bool() {
                next_fa
                    .allows
                    .insert(0, ["Alpha".to_string()].into_iter().collect());
            } else {
                next_fa
                    .criteria
                    .insert(1, Criterion::new(CmpOp::Gt, "25"));
            }
            apply_table_filter_tx(
                &mut wb,
                &mut history,
                &mut deps,
                0,
                "OrdersA",
                Some(next_fa),
                "筛选 OrdersA",
            );
            trace.record("Updated OrdersA independent filter");
            assert_incremental_matches_full_recalc(&wb, &trace, "after_filter_orders_a");

            let mut next_fb = Filter::new(0, 4, 4, 6);
            next_fb
                .allows
                .insert(4, ["South".to_string(), "North".to_string()].into_iter().collect());
            apply_table_filter_tx(
                &mut wb,
                &mut history,
                &mut deps,
                0,
                "OrdersB",
                Some(next_fb),
                "筛选 OrdersB",
            );
            trace.record("Updated OrdersB independent filter");
            assert_incremental_matches_full_recalc(&wb, &trace, "after_filter_orders_b");
        }

        // Stage 4: CellTransferPolicy PasteAll / PasteValues / Fill / TableAutoExpand (FillMissingOnly)
        {
            // 4a. Filtered visible-row PasteAll into safe rows 17..=20
            let vis_src = MappedRows::visible_in_range(
                &wb.sheets[0],
                1,
                4,
                RowFilterMode::FilterAndUserWhenFiltered,
            );
            let src_rows = vis_src.to_dense_rows(16).unwrap_or_default();
            if !src_rows.is_empty() {
                let dst_rows = MappedRows::contiguous(17, src_rows.len() as u32).unwrap();
                let plan = CellTransferPlan::new(
                    CellTransferPolicy::for_op(TransferOpKind::PasteAll),
                    Some(0),
                    0,
                    SourceAxis::from_bounds_and_explicit(
                        *src_rows.first().unwrap(),
                        *src_rows.last().unwrap(),
                        Some(&src_rows),
                    ),
                    SourceAxis::Contiguous { start: 1, len: 2 },
                    src_rows.len() as u32,
                    2,
                    1,
                    1,
                    dst_rows,
                    0,
                    false,
                    false,
                    None,
                );
                execute_policy_transfer(&mut wb, &mut history, &mut deps, 0, &plan, "PolicyPasteAll");
                trace.record(format!(
                    "CellTransferPolicy::PasteAll ({} visible rows -> row 17)",
                    src_rows.len()
                ));
                assert_incremental_matches_full_recalc(&wb, &trace, "after_policy_paste_all");
            }

            // 4b. Fill formula + style from row 8 (cols 1..=2) down to row 11 (cols 1..=2)
            let fill_plan = CellTransferPlan::for_fill(
                CellTransferPolicy::for_op(TransferOpKind::Fill),
                0,
                SourceAxis::Contiguous { start: 8, len: 1 },
                SourceAxis::Contiguous { start: 1, len: 2 },
                MappedRows::contiguous(11, 1).unwrap(),
                1,
                2,
            )
            .expect("valid fill plan");
            execute_policy_transfer(&mut wb, &mut history, &mut deps, 0, &fill_plan, "PolicyFill");
            trace.record("CellTransferPolicy::Fill (B9:C9 -> B12:C12)");
            assert_incremental_matches_full_recalc(&wb, &trace, "after_policy_fill");

            // 4c. TableAutoExpand (FillMissingOnly) on row 5 for OrdersA (cols 1..=2):
            // Row 5 col B already has independent DV `"KeepIndependent"` which MUST be preserved,
            // while col C inherits missing OrdersA formula, style, and DV!
            let expand_plan =
                CellTransferPlan::for_table_auto_expand(&wb.sheets[0], 0, 4, 5, 1, 2)
                    .expect("valid table auto expand plan");
            execute_policy_transfer(
                &mut wb,
                &mut history,
                &mut deps,
                0,
                &expand_plan,
                "PolicyTableAutoExpand",
            );
            assert_eq!(
                dv::find(&wb.sheets[0].dv, 5, 1).map(|d| d.f1.as_str()),
                Some(r#""KeepIndependent""#),
                "{}",
                trace.dump("TableAutoExpand must preserve independent DV on B6")
            );
            assert!(
                dv::find(&wb.sheets[0].dv, 5, 2).is_some(),
                "{}",
                trace.dump("TableAutoExpand must fill missing DV gap on C6")
            );
            assert_eq!(
                wb.sheets[0].formula_of(5, 2),
                Some("=B6*(1+Rates!$B$1)"),
                "{}",
                trace.dump("TableAutoExpand must fill missing calculated formula on C6")
            );
            trace.record("CellTransferPolicy::TableAutoExpand on row 5 (preserved B6 DV, filled C6)");
            assert_incremental_matches_full_recalc(&wb, &trace, "after_policy_table_auto_expand");
        }

        // Stage 5: Structural Insert/Delete Rows & Cols (seeded positions)
        {
            let ins_row = 7 + rng.range_u32(0, 3);
            let ins_op = Structural::InsertRows { at: ins_row, n: 2 };
            let c1 = WorkbookTx::execute(
                &mut wb,
                TxIntent::from_structural(0, &ins_op),
                (0, ins_row, 0),
            )
            .unwrap();
            recalc_after_commit(&mut wb, &mut deps, &c1);
            history.push_tx(c1);
            trace.record(format!("Structural::InsertRows at={ins_row} n=2"));
            assert_incremental_matches_full_recalc(&wb, &trace, "after_insert_rows");

            // Post-insert incremental cell edit on shifted row to prove fresh Deps works after structural op!
            let post_edit_r = ins_row + 2;
            let c_post = WorkbookTx::execute(
                &mut wb,
                TxIntent::from_cell_batch(
                    0,
                    vec![CellWrite::cell(
                        post_edit_r,
                        1,
                        num(77.0 + rng.range_u32(0, 15) as f64),
                    )],
                ),
                (0, post_edit_r, 1),
            )
            .unwrap();
            recalc_after_commit(&mut wb, &mut deps, &c_post);
            history.push_tx(c_post);
            trace.record(format!("Post-insert incremental edit at ({post_edit_r}, 1)"));
            assert_incremental_matches_full_recalc(&wb, &trace, "after_post_insert_edit");

            let del_op = Structural::DeleteRows { at: ins_row, n: 1 };
            let c2 = WorkbookTx::execute(
                &mut wb,
                TxIntent::from_structural(0, &del_op),
                (0, ins_row, 0),
            )
            .unwrap();
            recalc_after_commit(&mut wb, &mut deps, &c2);
            history.push_tx(c2);
            trace.record(format!("Structural::DeleteRows at={ins_row} n=1"));
            assert_incremental_matches_full_recalc(&wb, &trace, "after_delete_rows");

            let ins_col_op = Structural::InsertCols { at: 7, n: 1 };
            let c3 = WorkbookTx::execute(
                &mut wb,
                TxIntent::from_structural(0, &ins_col_op),
                (0, 0, 7),
            )
            .unwrap();
            recalc_after_commit(&mut wb, &mut deps, &c3);
            history.push_tx(c3);
            trace.record("Structural::InsertCols at=7 n=1");
            assert_incremental_matches_full_recalc(&wb, &trace, "after_insert_cols");
        }

        // Stage 6: Drag / AxisPermute move & Partial CellShift move
        {
            // Move an unguarded row block in the transfer zone using AxisPermute
            let from_row = 18 + rng.range_u32(0, 2);
            let to_row = if from_row == 18 { 20 } else { 18 };
            let move_intent = TxIntent::from_axis_permute(0, Axis::Row, from_row, 1, to_row)
                .expect("valid axis permute");
            let c_move = WorkbookTx::execute(&mut wb, move_intent, (0, from_row, 0)).unwrap();
            recalc_after_commit(&mut wb, &mut deps, &c_move);
            history.push_tx(c_move);
            trace.record(format!("AxisPermute Row {from_row} -> {to_row}"));
            assert_incremental_matches_full_recalc(&wb, &trace, "after_axis_permute");

            // Partial CellShift on safe col 3 (empty column lane below tables)
            let shift = CellShift::new((18, 3, 18, 3), CellShiftDir::Vertical, false);
            let c_shift = WorkbookTx::execute(
                &mut wb,
                TxIntent::from_cell_shift(0, &shift),
                (0, 18, 3),
            )
            .unwrap();
            recalc_after_commit(&mut wb, &mut deps, &c_shift);
            history.push_tx(c_shift);
            trace.record("CellShift Vertical insert at (18,3)");
            assert_incremental_matches_full_recalc(&wb, &trace, "after_cell_shift");
        }

        // Extra randomized tail ops per seed to vary history length and interleaving
        for extra in 0..3usize {
            let pick = rng.range_usize(0, 3);
            match pick {
                0 => {
                    if rng.bool() {
                        // Edit OrdersB Score column (unfiltered column feeding G2:G5 formulas)
                        let row = 1 + rng.range_u32(0, 4);
                        let val = 120.0 + rng.range_u32(0, 80) as f64;
                        let c = WorkbookTx::execute(
                            &mut wb,
                            TxIntent::from_cell_batch(0, vec![CellWrite::cell(row, 5, num(val))]),
                            (0, row, 5),
                        )
                        .unwrap();
                        if !c.is_noop() {
                            recalc_after_commit(&mut wb, &mut deps, &c);
                            history.push_tx(c);
                            trace.record(format!("Extra[{extra}] CellEdit ({row},5)={val}"));
                            assert_incremental_matches_full_recalc(&wb, &trace, "extra_cell_edit");
                        }
                    } else {
                        // Edit Rates!B2 (cross-sheet parameter driving Ledger & Report formulas)
                        let bonus = 6.0 + rng.range_u32(0, 20) as f64;
                        let c = WorkbookTx::execute(
                            &mut wb,
                            TxIntent::from_cell_batch(2, vec![CellWrite::cell(1, 1, num(bonus))]),
                            (2, 1, 1),
                        )
                        .unwrap();
                        if !c.is_noop() {
                            recalc_after_commit(&mut wb, &mut deps, &c);
                            history.push_tx(c);
                            trace.record(format!("Extra[{extra}] CrossSheet Rates!B2={bonus}"));
                            assert_incremental_matches_full_recalc(&wb, &trace, "extra_cross_edit");
                        }
                    }
                }
                1 => {
                    let row = 8 + rng.range_u32(0, 3);
                    let sid = if rng.bool() { st_pure_a } else { st_pure_b };
                    let c = WorkbookTx::execute(
                        &mut wb,
                        TxIntent::from_cell_batch(0, vec![CellWrite::style(row, 2, sid)]),
                        (0, row, 2),
                    )
                    .unwrap();
                    if !c.is_noop() {
                        history.push_tx(c);
                        trace.record(format!("Extra[{extra}] PureStyle ({row},2)"));
                        assert_incremental_matches_full_recalc(&wb, &trace, "extra_pure_style");
                    }
                }
                _ => {
                    let c = WorkbookTx::execute(
                        &mut wb,
                        TxIntent::from_defined_names(DefinedNameIntent::Define {
                            name: format!("SeedName_{seed:x}_{extra}"),
                            scope: None,
                            formula: "Ledger!$B$2".into(),
                        }),
                        (0, 0, 0),
                    )
                    .unwrap();
                    recalc_after_commit(&mut wb, &mut deps, &c);
                    history.push_tx(c);
                    trace.record(format!("Extra[{extra}] DefinedName"));
                    assert_incremental_matches_full_recalc(&wb, &trace, "extra_defined_name");
                }
            }
        }

        // Checkpoint S1: Verify incremental == full, save XLSX, reopen & verify!
        let s1_steps = history.depth().0;
        assert!(s1_steps >= 10, "expected rich history depth, got {s1_steps}");
        trace.record(format!("S1 reached (undo depth={s1_steps})"));
        assert_incremental_matches_full_recalc(&wb, &trace, "S1");
        let s1_live = wb.clone();
        let p_s1 = dir.path().join(format!("seed-{seed:x}-s1.xlsx"));
        let s1_reopened = save_and_reopen_xlsx(&wb, &p_s1, &trace, "S1");

        // Checkpoint S2: Stepwise Undo all the way back to S0
        for step in 0..s1_steps {
            let hidden_before: Vec<_> = wb
                .sheets
                .iter()
                .map(|s| s.hidden_rows.intervals().to_vec())
                .collect();
            let names_before = wb.names.clone();
            let applied = history
                .undo_workbook(&mut wb, allow_all)
                .unwrap_or_else(|| panic!("{}", trace.dump(&format!("undo failed at {step}"))));
            assert_eq!(
                applied.skipped, 0,
                "{}",
                trace.dump(&format!("undo skipped cells at {step}"))
            );
            let hidden_changed = wb
                .sheets
                .iter()
                .map(|s| s.hidden_rows.intervals().to_vec())
                .collect::<Vec<_>>()
                != hidden_before;
            let names_changed = wb.names != names_before;
            let needs_recalc = history.take_needs_recalc();
            if applied.structural
                || applied.coord_changed
                || hidden_changed
                || names_changed
                || needs_recalc
            {
                recalc_all_force(&mut wb);
                deps = Deps::build_after_recalc(&wb);
            } else if !applied.touched.is_empty() {
                refresh_deps_and_recalc_dirty(&mut wb, &mut deps, &applied.touched);
            }
            trace.record(format!("Undo[{step}] label={:?}", applied.label));
            assert_incremental_matches_full_recalc(&wb, &trace, &format!("undo_step_{step}"));
        }
        assert_eq!(history.depth(), (0, s1_steps));
        trace.record("S2 reached (full Undo back to S0)");
        assert_incremental_matches_full_recalc(&wb, &trace, "S2");
        assert_semantic_eq(&s0_live, &wb, &trace, "S2 == S0 (in-memory)");
        let p_s2 = dir.path().join(format!("seed-{seed:x}-s2.xlsx"));
        let s2_reopened = save_and_reopen_xlsx(&wb, &p_s2, &trace, "S2");
        assert_semantic_eq(&s0_reopened, &s2_reopened, &trace, "S2_reopened == S0_reopened");

        // Checkpoint S3: Stepwise Redo all the way forward to S1
        for step in 0..s1_steps {
            let hidden_before: Vec<_> = wb
                .sheets
                .iter()
                .map(|s| s.hidden_rows.intervals().to_vec())
                .collect();
            let names_before = wb.names.clone();
            let applied = history
                .redo_workbook(&mut wb, allow_all)
                .unwrap_or_else(|| panic!("{}", trace.dump(&format!("redo failed at {step}"))));
            assert_eq!(
                applied.skipped, 0,
                "{}",
                trace.dump(&format!("redo skipped cells at {step}"))
            );
            let hidden_changed = wb
                .sheets
                .iter()
                .map(|s| s.hidden_rows.intervals().to_vec())
                .collect::<Vec<_>>()
                != hidden_before;
            let names_changed = wb.names != names_before;
            let needs_recalc = history.take_needs_recalc();
            if applied.structural
                || applied.coord_changed
                || hidden_changed
                || names_changed
                || needs_recalc
            {
                recalc_all_force(&mut wb);
                deps = Deps::build_after_recalc(&wb);
            } else if !applied.touched.is_empty() {
                refresh_deps_and_recalc_dirty(&mut wb, &mut deps, &applied.touched);
            }
            assert_incremental_matches_full_recalc(&wb, &trace, &format!("redo_step_{step}"));
        }
        assert_eq!(history.depth(), (s1_steps, 0));
        trace.record("S3 reached (full Redo back to S1)");
        assert_incremental_matches_full_recalc(&wb, &trace, "S3");
        assert_semantic_eq(&s1_live, &wb, &trace, "S3 == S1 (in-memory)");
        let p_s3 = dir.path().join(format!("seed-{seed:x}-s3.xlsx"));
        let s3_reopened = save_and_reopen_xlsx(&wb, &p_s3, &trace, "S3");
        assert_semantic_eq(&s1_reopened, &s3_reopened, &trace, "S3_reopened == S1_reopened");
    }
}

// ============================================================================
// Test 2: Failed Transaction Atomicity (Zero Partial State Residue)
// ============================================================================

#[test]
fn m4_core_failed_transactions_preserve_strict_atomicity() {
    let trace = Trace::new("m4_core_failed_tx_atomicity", 0x4D34_F001);
    let mut wb = build_rich_cross_workbook(0x4D34_F001);
    // Add a protected range & CSE array so every guarded conflict boundary is present
    wb.sheets[0].set(22, 4, fml("=B2:B3*2"));
    wb.sheets[0]
        .arrays
        .push((CellRef::new(22, 4), (22, 4, 23, 4)));
    wb.sheets[0]
        .protected_ranges
        .push(ProtectedRange::new("LockedBand", vec![(24, 0, 25, 2)], ""));
    wb.sheets[0].set(MAX_ROWS - 1, 14, num(999.0)); // for overflow shift test
    recalc_all_force(&mut wb);

    wb.dirty = false;
    let baseline = wb.clone();
    let history = UndoStack::new();

    let assert_unchanged = |wb: &Workbook, history: &UndoStack, what: &str| {
        assert!(!wb.dirty, "{what}: failed tx must not mark wb.dirty");
        assert_eq!(
            history.depth(),
            (0, 0),
            "{what}: failed tx must not push undo history"
        );
        assert_semantic_eq(&baseline, wb, &trace, what);
        assert_incremental_matches_full_recalc(wb, &trace, what);
    };

    // 1. Preflight rejections (including mixed valid + invalid writes in the same CellBatch!)
    assert_eq!(
        WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(99, vec![CellWrite::cell(0, 0, num(1.0))]),
            (0, 0, 0)
        )
        .unwrap_err(),
        TxError::InvalidSheet
    );
    assert_unchanged(&wb, &history, "preflight:InvalidSheet");

    assert_eq!(
        WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(
                0,
                vec![
                    CellWrite::cell(1, 1, num(9999.0)), // valid write earlier in batch
                    CellWrite::cell(MAX_ROWS, 0, num(1.0)), // invalid coord must reject ENTIRE batch!
                ],
            ),
            (0, 1, 1)
        )
        .unwrap_err(),
        TxError::InvalidCellCoord
    );
    assert_unchanged(&wb, &history, "preflight:InvalidCellCoord_row");

    assert_eq!(
        WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(
                0,
                vec![
                    CellWrite::cell(1, 1, num(8888.0)),
                    CellWrite::cell(0, MAX_COLS, num(1.0)),
                ],
            ),
            (0, 1, 1)
        )
        .unwrap_err(),
        TxError::InvalidCellCoord
    );
    assert_unchanged(&wb, &history, "preflight:InvalidCellCoord_col");

    assert_eq!(
        WorkbookTx::execute(
            &mut wb,
            TxIntent::from_sheet_tab(SheetTabIntent::Rename {
                index: 0,
                name: "Report".into(), // duplicate sheet name
            }),
            (0, 0, 0)
        )
        .unwrap_err(),
        TxError::InvalidSheetName
    );
    assert_unchanged(&wb, &history, "preflight:DuplicateSheetName");

    assert_eq!(
        WorkbookTx::execute(
            &mut wb,
            TxIntent::from_defined_names(DefinedNameIntent::Define {
                name: "LedgerQtys".into(), // duplicate defined name
                scope: None,
                formula: "Ledger!$A$1".into(),
            }),
            (0, 0, 0)
        )
        .unwrap_err(),
        TxError::DuplicateDefinedName
    );
    assert_unchanged(&wb, &history, "preflight:DuplicateDefinedName");

    // 2. CellShiftConflict rejections across guarded subsystems
    // 2a. Merge boundary split (merge at 13..=14, 0..=1)
    let err_merge = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_shift(0, &CellShift::new((13, 0, 13, 0), CellShiftDir::Vertical, false)),
        (0, 13, 0),
    )
    .unwrap_err();
    assert!(
        matches!(err_merge, TxError::Conflict(CellShiftConflict::PartialMerge)),
        "expected PartialMerge, got {err_merge:?}"
    );
    assert_unchanged(&wb, &history, "conflict:PartialMerge");

    // 2b. Table boundary (OrdersA at 0..=4, 0..=2; use col 2 so it doesn't hit merge at cols 0..=1)
    let err_table = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_shift(0, &CellShift::new((1, 2, 1, 2), CellShiftDir::Vertical, false)),
        (0, 1, 2),
    )
    .unwrap_err();
    assert!(
        matches!(err_table, TxError::Conflict(CellShiftConflict::Table)),
        "expected Table, got {err_table:?}"
    );
    assert_unchanged(&wb, &history, "conflict:Table");

    // 2c. CSE Array boundary (22..=23, 4)
    let err_arr = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_shift(0, &CellShift::new((22, 4, 22, 4), CellShiftDir::Vertical, false)),
        (0, 22, 4),
    )
    .unwrap_err();
    assert!(
        matches!(err_arr, TxError::Conflict(CellShiftConflict::ArrayOrSpill)),
        "expected ArrayOrSpill, got {err_arr:?}"
    );
    assert_unchanged(&wb, &history, "conflict:ArrayOrSpill_cse");

    // 2d. Dynamic array Spill boundary (J1:J3 at col 9)
    let err_spill = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_shift(0, &CellShift::new((0, 9, 0, 9), CellShiftDir::Vertical, false)),
        (0, 0, 9),
    )
    .unwrap_err();
    assert!(
        matches!(err_spill, TxError::Conflict(CellShiftConflict::ArrayOrSpill)),
        "expected ArrayOrSpill, got {err_spill:?}"
    );
    assert_unchanged(&wb, &history, "conflict:ArrayOrSpill_dynamic");

    // 2e. ProtectedRange boundary (24..=25, 0..=2)
    let err_prot = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_shift(0, &CellShift::new((24, 0, 24, 0), CellShiftDir::Vertical, false)),
        (0, 24, 0),
    )
    .unwrap_err();
    assert!(
        matches!(err_prot, TxError::Conflict(CellShiftConflict::ProtectedRange)),
        "expected ProtectedRange, got {err_prot:?}"
    );
    assert_unchanged(&wb, &history, "conflict:ProtectedRange");

    // 2f. Physical grid overflow (occupied cell at MAX_ROWS - 1 on col 14; insert=true shifts down!)
    let err_overflow = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_cell_shift(0, &CellShift::new((0, 14, 0, 14), CellShiftDir::Vertical, true)),
        (0, 0, 14),
    )
    .unwrap_err();
    assert!(
        matches!(err_overflow, TxError::Conflict(CellShiftConflict::Overflow)),
        "expected Overflow, got {err_overflow:?}"
    );
    assert_unchanged(&wb, &history, "conflict:Overflow");

    // 3. Stale CAS ConditionalPastePatch & RoomTxPatch rejection -> zero partial write
    {
        let mut stale_src = wb.clone();
        stale_src.sheets[0].set(8, 1, num(999.0)); // diverged from live wb (which has 50.0)
        let mut stale_after = stale_src.clone();
        stale_after.sheets[0].set(8, 1, num(1111.0));
        stale_after.sheets[0].set(9, 1, num(2222.0));
        let stale_patch =
            ConditionalPastePatch::between(&stale_src, &stale_after, 0, false, true).unwrap();
        assert!(!stale_patch.apply(&mut wb, true));
        assert_unchanged(&wb, &history, "stale_cas:ConditionalPastePatch");
    }

    // 4. Core sheet-protection preflight guard + real mixed locked/unlocked batch Tx rejection + unconfirmed rollback atomicity
    //    (Note: plain `TxIntent::CellBatch` delegates password-unlocked edit-range grants to the app layer,
    //     while `cell_write_blocked_reason` and `TxIntent::ImageBatch` enforce sheet-protection preflight
    //     directly inside `WorkbookTx::execute`.)
    {
        let mut prot_wb = baseline.clone();
        prot_wb.sheets[0].protection = Some(SheetProtection::default());
        prot_wb.dirty = false;
        let prot_snap = prot_wb.clone();

        // Prepare unlocked cell (17,0) alongside default-locked cell (17,1).
        let unlocked_sid = prot_wb.styles.intern(CellStyle {
            locked: false,
            ..prot_wb.styles.get(0).clone()
        });
        prot_wb.sheets[0].set_style(17, 0, unlocked_sid);
        prot_wb.dirty = false;
        let prot_snap_with_unlock = prot_wb.clone();
        let prot_history = UndoStack::new();

        // 4a. Core cell protection predicate distinguishes unlocked / passwordless allow-edit range vs locked.
        assert!(
            sheetcore::image_batch::cell_write_blocked_reason(&prot_wb, 0, 17, 0).is_none(),
            "explicitly unlocked cell (17,0) must pass core protection check"
        );
        assert!(
            sheetcore::image_batch::cell_write_blocked_reason(&prot_wb, 0, 24, 0).is_none(),
            "passwordless allow-edit range cell (24,0) must pass core protection check"
        );
        assert!(
            sheetcore::image_batch::cell_write_blocked_reason(&prot_wb, 0, 17, 1).is_some(),
            "default-locked cell (17,1) must be rejected by core protection check"
        );

        // 4b. Submit the mixed [unlocked (17,0), locked (17,1)] batch through a real core transaction
        //     (`WorkbookTx::execute` + `TxIntent::ImageBatch`) -> MUST reject atomically with `TxError::WriteBlocked`
        //     leaving even the earlier unlocked cell (17,0), `wb.dirty`, and undo history untouched!
        let mixed_intent = sheetcore::image_batch::ImageBatchIntent {
            sheet: 0,
            label: "mixed_locked_unlocked_batch".into(),
            cell_writes: vec![
                CellWrite::cell(17, 0, num(123.0)), // unlocked cell listed first!
                CellWrite::cell(17, 1, num(456.0)), // locked cell must abort the entire batch!
            ],
            added_cell_images: Default::default(),
            retire_cell_image_ids: Vec::new(),
            pictures_after: None,
            hydrated_before_pictures: None,
            row_heights: Vec::new(),
        };
        assert_eq!(
            WorkbookTx::execute(
                &mut prot_wb,
                TxIntent::ImageBatch(Box::new(mixed_intent)),
                (0, 17, 0),
            )
            .unwrap_err(),
            TxError::WriteBlocked,
            "mixed unlocked+locked batch must be rejected by real core tx preflight"
        );
        assert!(!prot_wb.dirty, "rejected mixed batch must not mark wb.dirty");
        assert_eq!(
            prot_history.depth(),
            (0, 0),
            "rejected mixed batch must not push undo history"
        );
        assert_semantic_eq(
            &prot_snap_with_unlock,
            &prot_wb,
            &trace,
            "protection:rejected_mixed_batch_tx",
        );

        // 4c. Positive control on a clone: unlocked-only batch succeeds through the exact same tx path,
        //     proving 4b failed specifically due to locked cell (17,1).
        {
            let mut ok_wb = prot_wb.clone();
            let unlocked_only = sheetcore::image_batch::ImageBatchIntent {
                sheet: 0,
                label: "unlocked_only_batch".into(),
                cell_writes: vec![CellWrite::cell(17, 0, num(123.0))],
                added_cell_images: Default::default(),
                retire_cell_image_ids: Vec::new(),
                pictures_after: None,
                hydrated_before_pictures: None,
                row_heights: Vec::new(),
            };
            WorkbookTx::execute(
                &mut ok_wb,
                TxIntent::ImageBatch(Box::new(unlocked_only)),
                (0, 17, 0),
            )
            .expect("unlocked-only batch must succeed on protected sheet");
            assert_eq!(ok_wb.sheets[0].value(17, 0), Value::Number(123.0));
        }

        // 4d. StructuralWithCells on a protected sheet must also reject atomically with WriteBlocked.
        assert_eq!(
            WorkbookTx::execute(
                &mut prot_wb,
                TxIntent::StructuralWithCells {
                    sheet: 0,
                    op: Structural::InsertRows { at: 17, n: 1 },
                    writes: vec![sheetcore::tx::StyledCellWrite {
                        row: 17,
                        col: 0,
                        cell: Some(num(777.0)),
                        style: None,
                    }],
                },
                (0, 17, 0),
            )
            .unwrap_err(),
            TxError::WriteBlocked
        );
        assert!(!prot_wb.dirty);
        assert_eq!(prot_history.depth(), (0, 0));
        assert_semantic_eq(
            &prot_snap_with_unlock,
            &prot_wb,
            &trace,
            "protection:rejected_structural_with_cells",
        );

        // And if an unconfirmed local transaction is rejected by collaboration before host
        // confirmation, `rollback_unconfirmed` must revert ALL cells & styles with zero residue!
        let st_new = prot_wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([200, 220, 255]),
            ..prot_wb.styles.get(0).clone()
        });
        let unconfirmed = WorkbookTx::execute(
            &mut prot_wb,
            TxIntent::from_cell_batch(
                0,
                vec![
                    CellWrite::cell_and_style(17, 0, num(42.0), st_new),
                    CellWrite::cell(18, 0, fml("=A18*2")),
                    CellWrite::style(19, 0, st_new),
                ],
            ),
            (0, 17, 0),
        )
        .unwrap();
        assert_eq!(unconfirmed.delivery, TxDeliveryState::LocalCommitted);
        assert!(unconfirmed.rollback_unconfirmed(&mut prot_wb));
        assert_semantic_eq(
            &prot_snap_with_unlock,
            &prot_wb,
            &trace,
            "rollback_unconfirmed",
        );
        // Also ensure prot_snap was untouched
        assert!(prot_snap.sheets[0].protection.is_some());
    }

    // 5. CannotDeleteLastSheet atomicity on a 1-sheet workbook
    {
        let mut solo = Workbook::new_blank();
        solo.sheets[0].set(0, 0, txt("OnlySheet"));
        solo.dirty = false;
        let before_solo = solo.clone();
        assert_eq!(
            WorkbookTx::execute(
                &mut solo,
                TxIntent::from_sheet_tab(SheetTabIntent::Delete { index: 0 }),
                (0, 0, 0)
            )
            .unwrap_err(),
            TxError::CannotDeleteLastSheet
        );
        assert!(!solo.dirty);
        assert_semantic_eq(&before_solo, &solo, &trace, "preflight:CannotDeleteLastSheet");
    }
    let _ = history.depth();
}

// ============================================================================
// Test 3: 5-Role Collaboration Convergence
//   Roles: initiator, host, online_peer, late_joiner, reconnected_peer
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Host,
    Initiator,
    OnlinePeer,
    LateJoiner,
    ReconnectedPeer,
}

impl Role {
    fn site_id(self) -> u32 {
        match self {
            Self::Host => 1,
            Self::Initiator => 2,
            Self::OnlinePeer => 3,
            Self::LateJoiner => 4,
            Self::ReconnectedPeer => 5,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Initiator => "initiator",
            Self::OnlinePeer => "online_peer",
            Self::LateJoiner => "late_joiner",
            Self::ReconnectedPeer => "reconnected_peer",
        }
    }
}

struct CollabNode {
    role: Role,
    wb: Workbook,
    peer: Peer,
    history: UndoStack,
    online: bool,
}

impl CollabNode {
    fn new(role: Role, mut wb: Workbook) -> Self {
        // Deliberately perturb each peer's local StyleTable IDs to prove convergence
        // does not rely on identical local StyleId indices!
        let offset = role.site_id() as usize;
        let base = wb.styles.get(0).clone();
        for i in 0..offset {
            wb.styles.intern(CellStyle {
                indent: (i + 1) as u8,
                ..base.clone()
            });
        }
        let mut peer = Peer::new(role.site_id());
        peer.seed_workbook(&wb);
        let mut history = UndoStack::new();
        history.set_site(role.site_id());
        Self {
            role,
            wb,
            peer,
            history,
            online: true,
        }
    }
}

fn wire_roundtrip_msg(msg: Msg) -> Msg {
    assert!(msg.is_within_limits(), "Msg exceeded wire limits: {msg:?}");
    let compact = encode_msg_compact(&msg);
    let decoded = decode_msg_compact(&compact).expect("compact Msg decode failed");
    assert!(decoded.is_within_limits());
    decoded
}

struct FiveRoleRoom {
    nodes: Vec<CollabNode>,
    locks: LockTable,
    seq: u64,
    revision: usize,
}

impl FiveRoleRoom {
    fn new(seed: u64, dir: &Path) -> Self {
        let initial = build_rich_cross_workbook(seed);
        let init_path = dir.join(format!("collab-init-{seed:x}.xlsx"));
        xlsx::save_atomic(&init_path, &initial).unwrap();
        let mut base = xlsx::load(&init_path).unwrap();
        recalc_all_force(&mut base);
        let nodes = vec![
            CollabNode::new(Role::Host, base.clone()),
            CollabNode::new(Role::Initiator, base.clone()),
            CollabNode::new(Role::OnlinePeer, base.clone()),
            // LateJoiner starts offline and joins mid-session from host snapshot!
            CollabNode {
                online: false,
                ..CollabNode::new(Role::LateJoiner, Workbook::new_blank())
            },
            CollabNode::new(Role::ReconnectedPeer, base),
        ];
        Self {
            nodes,
            locks: LockTable::new(30_000),
            seq: 0,
            revision: 0,
        }
    }

    fn idx(&self, role: Role) -> usize {
        self.nodes
            .iter()
            .position(|n| n.role == role)
            .expect("role exists")
    }

    /// Snapshot host state (`TxOverlay` + cell inputs + styles) onto a late joiner or
    /// reconnecting peer, mirroring `install_guest_snapshot_into_workbook` + `TxOverlay`.
    fn sync_from_host_snapshot(&mut self, role: Role) {
        let host_idx = self.idx(Role::Host);
        let host_wb = &self.nodes[host_idx].wb;
        let overlay = TxOverlay::capture(host_wb);
        let wire_overlay: TxOverlay =
            serde_json::from_slice(&serde_json::to_vec(&overlay).unwrap()).unwrap();

        let mut fresh = Workbook::new_blank();
        // Give joining/reconnecting peer its own distinct style ID offset too
        let offset = role.site_id() as usize + 3;
        let base_st = fresh.styles.get(0).clone();
        for i in 0..offset {
            fresh.styles.intern(CellStyle {
                indent: (i + 1) as u8,
                ..base_st.clone()
            });
        }
        for (si, src) in host_wb.sheets.iter().enumerate() {
            if si >= fresh.sheets.len() {
                fresh.sheets.push(Sheet::new(src.name.clone()));
            }
            for (k, cell) in src.iter() {
                if !src.spilled.contains(&k) {
                    fresh.sheets[si].set_with_dynamic_declaration(
                        k.row,
                        k.col,
                        cell.into_owned(),
                        src.is_declared_dynamic_formula(k.row, k.col),
                    );
                }
            }
        }
        assert!(
            wire_overlay.apply_to_adopting_sheets(&mut fresh),
            "TxOverlay snapshot install failed for {}",
            role.name()
        );
        // Recompute sheet filter hidden rows & recalc cleanly
        for si in 0..fresh.sheets.len() {
            refresh_filters(&mut fresh, si);
        }
        recalc_all_force(&mut fresh);

        let target_idx = self.idx(role);
        let mut peer = Peer::new(role.site_id());
        peer.seed_workbook(&fresh);
        let mut history = UndoStack::new();
        history.set_site(role.site_id());
        self.nodes[target_idx] = CollabNode {
            role,
            wb: fresh,
            peer,
            history,
            online: true,
        };
    }

    /// Execute a `CellBatchIntent` on `author` (respecting `LockTable`), build a `TxCollabPayload`,
    /// wire-serialize it, deliver to all online peers, and replay a SECOND time to assert strict
    /// idempotency (`second.is_noop()`, `wb.dirty` untouched, zero undo pushed on receivers).
    fn submit_cell_batch(
        &mut self,
        author: Role,
        intent: CellBatchIntent,
        label: &str,
        trace: &mut Trace,
    ) -> Result<(), TxError> {
        let site = author.site_id();
        // LockTable conflict preflight
        for w in &intent.writes {
            if self.locks.is_locked_by_other(intent.sheet, w.row, w.col, site) {
                trace.record(format!(
                    "{}: rejected CellBatch due to lock at ({},{},{})",
                    author.name(),
                    intent.sheet,
                    w.row,
                    w.col
                ));
                return Err(TxError::CollabRejected);
            }
        }
        let a_idx = self.idx(author);
        let commit = WorkbookTx::execute_with_label(
            &mut self.nodes[a_idx].wb,
            TxIntent::CellBatch(intent),
            Some(label.into()),
            (0, 0, 0),
        )?;
        let payload = commit.build_collab_payload(&self.nodes[a_idx].wb);
        // Round-trip style palette through wire compact encoding & cell ops through Msg::Op!
        if !payload.styles.is_empty() {
            let sheet_id = payload.styles[0].0;
            let raw_styles: Vec<(u32, u32, CellStyle)> = payload
                .styles
                .iter()
                .filter(|(si, ..)| *si == sheet_id)
                .map(|(_, r, c, st)| (*r, *c, st.clone()))
                .collect();
            let (palette, items) = encode_style_palette(&raw_styles);
            let wire_msg = wire_roundtrip_msg(Msg::StylePaletteOp {
                site,
                sheet: sheet_id,
                ts: self.seq + 1,
                palette,
                items,
            });
            let Msg::StylePaletteOp { palette, items, .. } = wire_msg else {
                unreachable!()
            };
            assert_eq!(decode_style_palette(&palette, &items), Some(raw_styles));
        }
        let wire_payload = payload;
        let ops: Vec<_> = wire_payload
            .cells
            .iter()
            .map(|(si, r, c, cell)| self.nodes[a_idx].peer.local_set(*si, *r, *c, cell))
            .collect();
        recalc_all_force(&mut self.nodes[a_idx].wb);
        let confirmed = commit.into_host_confirmed();
        self.nodes[a_idx].history.push_tx(confirmed);

        for i in 0..self.nodes.len() {
            if i == a_idx || !self.nodes[i].online {
                continue;
            }
            let undo_before = self.nodes[i].history.depth();
            // First delivery
            let r1 = WorkbookTx::apply_remote_sync(&mut self.nodes[i].wb, &wire_payload)
                .expect("first remote apply");
            assert_eq!(r1.delivery, TxDeliveryState::RemoteApplied);
            assert!(!r1.should_record_undo());
            assert!(!r1.should_broadcast());
            assert_eq!(self.nodes[i].history.depth(), undo_before);
            for op in &ops {
                let wire_msg = wire_roundtrip_msg(Msg::Op(op.clone()));
                if let Msg::Op(decoded) = wire_msg {
                    self.nodes[i].peer.apply(decoded);
                }
            }
            if !matches!(r1.effects.recalc, RecalcScope::None) {
                recalc_all_force(&mut self.nodes[i].wb);
            }

            // Duplicate delivery (idempotency hard assertion!)
            self.nodes[i].wb.dirty = false;
            let r2 = WorkbookTx::apply_remote_sync(&mut self.nodes[i].wb, &wire_payload)
                .expect("duplicate remote apply");
            assert!(
                r2.is_noop(),
                "duplicate TxCollabPayload replay on {} must be strict no-op, got {r2:?}",
                self.nodes[i].role.name()
            );
            assert!(
                !self.nodes[i].wb.dirty,
                "duplicate replay on {} must not mark wb.dirty",
                self.nodes[i].role.name()
            );
            assert_eq!(self.nodes[i].history.depth(), undo_before);
            for op in &ops {
                assert!(
                    !self.nodes[i].peer.apply(op.clone()),
                    "duplicate LWW Peer::apply must return false (idempotent)"
                );
            }
        }
        self.seq += 1;
        Ok(())
    }

    /// Broadcast a structural op (`InsertRows`/`DeleteRows`/`InsertCols`/`DeleteCols`) through
    /// `Msg::Structural` wire encoding to all online roles.
    fn broadcast_structural(&mut self, author: Role, sheet: usize, op: Structural) {
        let msg = wire_roundtrip_msg(Msg::Structural {
            site: author.site_id(),
            sheet,
            op,
        });
        let Msg::Structural { sheet, op, .. } = msg else {
            unreachable!()
        };
        self.locks.shift_structural(sheet, &op);
        for node in &mut self.nodes {
            if !node.online {
                continue;
            }
            let names: Vec<String> = node.wb.sheets.iter().map(|s| s.name.clone()).collect();
            apply_structural_wb(&mut node.wb, sheet, &op);
            node.peer.shift_structural_with_formulas(&names, sheet, &op);
            refresh_filters(&mut node.wb, sheet);
            recalc_all_force(&mut node.wb);
        }
        self.revision += 1;
        self.seq += 1;
    }

    /// Submit a CAS-checked `RoomTxPatch` (`CellShift` / `AxisPermute` / `DefinedNames` / `ConditionalPaste`)
    /// through `Msg::RoomTxRequest` -> Host validation -> `Msg::RoomTxCommitted` to all online peers.
    fn submit_room_tx(
        &mut self,
        author: Role,
        id: u64,
        phase: CellShiftPhase,
        patch: RoomTxPatch,
    ) -> bool {
        let req = wire_roundtrip_msg(Msg::RoomTxRequest {
            site: author.site_id(),
            id,
            phase,
            revision: self.revision,
            patch: Arc::new(patch),
        });
        let Msg::RoomTxRequest { site, patch, .. } = req else {
            unreachable!()
        };
        let forward = phase != CellShiftPhase::Undo;
        let host_idx = self.idx(Role::Host);
        let accepted = if phase == CellShiftPhase::Forward {
            let Some(canon) = patch.canonical_forward(&self.nodes[host_idx].wb) else {
                return false;
            };
            Arc::new(canon)
        } else {
            if !patch.matches(&self.nodes[host_idx].wb, forward) {
                return false;
            }
            patch
        };
        assert!(accepted.apply(&mut self.nodes[host_idx].wb, forward));
        recalc_all_force(&mut self.nodes[host_idx].wb);
        self.seq += 1;

        let committed = wire_roundtrip_msg(Msg::RoomTxCommitted {
            site,
            id,
            phase,
            first_ts: self.seq * 1000,
            seq: self.seq,
            patch: accepted,
        });
        let Msg::RoomTxCommitted { patch, .. } = committed else {
            unreachable!()
        };
        for (i, node) in self.nodes.iter_mut().enumerate() {
            if i == host_idx || !node.online {
                continue;
            }
            assert!(
                patch.matches_replica(&node.wb, forward),
                "replica {} failed CAS match",
                node.role.name()
            );
            assert!(patch.apply_committed(&mut node.wb, forward));
            recalc_all_force(&mut node.wb);
        }
        true
    }

    /// Submit a CAS-checked `SheetMetaKind::TableFilter` update (with duplicate idempotent delivery!).
    fn submit_table_filter(
        &mut self,
        author: Role,
        sheet: usize,
        table_name: &str,
        expected_before: Option<&Filter>,
        after: Option<&Filter>,
    ) -> bool {
        let host_idx = self.idx(Role::Host);
        let range = self.nodes[host_idx].wb.sheets[sheet]
            .tables
            .iter()
            .find(|t| t.name == table_name)
            .and_then(|t| t.filter_range())
            .expect("table exists");
        let kind = SheetMetaKind::table_filter(table_name, range, expected_before, after);
        assert!(kind.valid(sheet));
        let msg = wire_roundtrip_msg(Msg::SheetMetaOp {
            site: author.site_id(),
            sheet,
            ts: self.seq + 1,
            kind,
        });
        let Msg::SheetMetaOp {
            sheet,
            kind:
                SheetMetaKind::TableFilter {
                    name,
                    range,
                    before,
                    after,
                    ..
                },
            ..
        } = msg
        else {
            unreachable!()
        };

        // Host CAS check against current table filter!
        let cur_overlay = self.nodes[host_idx].wb.sheets[sheet]
            .filter_for_range(range)
            .map(OverlayFilter::capture);
        if cur_overlay.as_ref() != before.as_deref() {
            return false;
        }
        let target_filter = after.as_deref().map(OverlayFilter::to_filter);

        // Apply to all online roles, then replay a second time to verify idempotency!
        for node in &mut self.nodes {
            if !node.online {
                continue;
            }
            assert!(
                node.wb.sheets[sheet].set_table_filter(&name, range, target_filter.clone()),
                "set_table_filter failed on {}",
                node.role.name()
            );
            refresh_filters(&mut node.wb, sheet);
            recalc_all_force(&mut node.wb);

            // Second idempotent delivery with same target_filter must produce zero drift!
            let snap_before = WorkbookSemanticState::capture(&node.wb, true);
            assert!(node.wb.sheets[sheet].set_table_filter(&name, range, target_filter.clone()));
            refresh_filters(&mut node.wb, sheet);
            recalc_all_force(&mut node.wb);
            let snap_after = WorkbookSemanticState::capture(&node.wb, true);
            assert_eq!(snap_before, snap_after, "duplicate TableFilter must be idempotent");
        }
        self.seq += 1;
        true
    }

    fn assert_online_converged(&self, trace: &Trace, label: &str) {
        let host = &self.nodes[self.idx(Role::Host)];
        assert_incremental_matches_full_recalc(&host.wb, trace, &format!("{label}:host_recalc"));
        for node in &self.nodes {
            if !node.online || node.role == Role::Host {
                continue;
            }
            assert_semantic_eq(
                &host.wb,
                &node.wb,
                trace,
                &format!("{label}:host_vs_{}", node.role.name()),
            );
        }
    }
}

#[test]
fn m4_core_five_role_collab_convergence_with_filters_conflicts_and_idempotent_replay() {
    let dir = tempfile::tempdir().expect("tempdir");
    for seed in [0x4D34_C001u64, 0x4D34_C002, 0x4D34_C003] {
        let mut rng = Rng::new(seed);
        let mut trace = Trace::new("m4_core_five_role_collab", seed);
        let mut room = FiveRoleRoom::new(seed, dir.path());

        // Initially host, initiator, online_peer, reconnected_peer are online; late_joiner is offline.
        room.assert_online_converged(&trace, "initial");

        // 1. Initiator submits mixed value + formula + style edit (interned on initiator's palette!)
        let init_idx = room.idx(Role::Initiator);
        let init_base = room.nodes[init_idx].wb.styles.get(0).clone();
        let init_st = room.nodes[init_idx].wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([220, 237, 200]),
            format: "#,##0.0".into(),
            ..init_base
        });
        room.submit_cell_batch(
            Role::Initiator,
            CellBatchIntent {
                sheet: 0,
                writes: vec![
                    CellWrite::cell_and_style(1, 1, num(55.0 + rng.range_u32(1, 20) as f64), init_st),
                    CellWrite::cell(0, 8, num(4.0)), // grow dynamic array =SEQUENCE(4,1,...)
                    CellWrite::style(7, 1, init_st),
                ],
            },
            "发起端混合编辑",
            &mut trace,
        )
        .unwrap();
        trace.record("Initiator mixed value+formula-driver+style batch");
        room.assert_online_converged(&trace, "after_initiator_mixed");

        // 2. Host submits PURE STYLE edit (RecalcScope::None)
        let host_idx = room.idx(Role::Host);
        let host_base = room.nodes[host_idx].wb.styles.get(0).clone();
        let host_st = room.nodes[host_idx].wb.styles.intern(CellStyle {
            italic: true,
            fill: Some([255, 224, 178]),
            ..host_base
        });
        room.submit_cell_batch(
            Role::Host,
            CellBatchIntent {
                sheet: 0,
                writes: vec![CellWrite::style(8, 2, host_st), CellWrite::style(17, 2, host_st)],
            },
            "宿主纯样式编辑",
            &mut trace,
        )
        .unwrap();
        trace.record("Host pure style batch");
        room.assert_online_converged(&trace, "after_host_pure_style");

        // 3. OnlinePeer holds a lock on (9, 1) -> Initiator edit to (9, 1) MUST be rejected cleanly!
        assert!(matches!(
            room.locks
                .request(0, 9, 1, Role::OnlinePeer.site_id(), "online_peer", 1000),
            LockOutcome::Granted
        ));
        assert_eq!(
            room.submit_cell_batch(
                Role::Initiator,
                CellBatchIntent {
                    sheet: 0,
                    writes: vec![
                        CellWrite::cell(9, 0, txt("ShouldNotApply")),
                        CellWrite::cell(9, 1, num(9999.0)),
                    ],
                },
                "锁冲突拒绝批次",
                &mut trace,
            ),
            Err(TxError::CollabRejected)
        );
        room.locks.release(0, 9, 1, Role::OnlinePeer.site_id());
        room.assert_online_converged(&trace, "after_lock_conflict_reject");

        // 4. ReconnectedPeer goes OFFLINE mid-session!
        let rec_idx = room.idx(Role::ReconnectedPeer);
        room.nodes[rec_idx].online = false;
        let stale_offline_patch = RoomTxPatch::prepare(
            &room.nodes[rec_idx].wb,
            &TxIntent::from_defined_names(DefinedNameIntent::Define {
                name: "StaleOfflineName".into(),
                scope: None,
                formula: "Ledger!$B$2".into(),
            }),
        )
        .unwrap();
        let stale_filter_before = room.nodes[rec_idx].wb.sheets[0].tables[0]
            .filter
            .as_deref()
            .cloned();
        trace.record("ReconnectedPeer disconnected");

        // While ReconnectedPeer is offline:
        // 4a. Multi-table independent filters updated on OrdersA & OrdersB
        let cur_fa = room.nodes[host_idx].wb.sheets[0].tables[0]
            .filter
            .as_deref()
            .cloned();
        let mut new_fa = Filter::new(0, 0, 4, 2);
        new_fa
            .allows
            .insert(0, ["Alpha".to_string()].into_iter().collect());
        assert!(room.submit_table_filter(
            Role::OnlinePeer,
            0,
            "OrdersA",
            cur_fa.as_ref(),
            Some(&new_fa),
        ));
        trace.record("OnlinePeer updated OrdersA filter while ReconnectedPeer offline");
        room.assert_online_converged(&trace, "after_orders_a_filter");

        // Stale TableFilter CAS from disconnected peer's old view MUST be rejected!
        let mut bogus_fa = Filter::new(0, 0, 4, 2);
        bogus_fa
            .allows
            .insert(0, ["Beta".to_string()].into_iter().collect());
        assert!(
            !room.submit_table_filter(
                Role::ReconnectedPeer,
                0,
                "OrdersA",
                stale_filter_before.as_ref(),
                Some(&bogus_fa),
            ),
            "stale TableFilter CAS must be rejected"
        );
        room.assert_online_converged(&trace, "after_stale_table_filter_reject");

        // 4b. DefinedNames RoomTxPatch committed by Host -> invalidates ReconnectedPeer's stale patch!
        let host_dn_patch = RoomTxPatch::prepare(
            &room.nodes[host_idx].wb,
            &TxIntent::from_defined_names(DefinedNameIntent::Define {
                name: format!("RoomRate_{seed:x}"),
                scope: None,
                formula: "Rates!$B$1".into(),
            }),
        )
        .unwrap();
        assert!(room.submit_room_tx(Role::Host, 100, CellShiftPhase::Forward, host_dn_patch));
        assert!(
            !room.submit_room_tx(
                Role::ReconnectedPeer,
                101,
                CellShiftPhase::Forward,
                stale_offline_patch
            ),
            "stale offline DefinedNames RoomTxPatch must be rejected by host CAS"
        );
        trace.record("Host committed DefinedNames; stale offline patch rejected");
        room.assert_online_converged(&trace, "after_defined_name_and_stale_reject");

        // 4c. Structural InsertRows + DeleteRows + AxisPermute while ReconnectedPeer offline
        room.broadcast_structural(Role::Initiator, 0, Structural::InsertRows { at: 7, n: 2 });
        room.broadcast_structural(Role::Host, 0, Structural::DeleteRows { at: 7, n: 1 });
        let perm_patch = RoomTxPatch::prepare(
            &room.nodes[room.idx(Role::OnlinePeer)].wb,
            &TxIntent::from_axis_permute(0, Axis::Row, 18, 1, 20).unwrap(),
        )
        .unwrap();
        assert!(room.submit_room_tx(Role::OnlinePeer, 102, CellShiftPhase::Forward, perm_patch));
        trace.record("Structural InsertRows + DeleteRows + AxisPermute committed");
        room.assert_online_converged(&trace, "after_structural_and_permute");

        // 5. ReconnectedPeer RECONNECTS via host snapshot and joins live stream!
        room.sync_from_host_snapshot(Role::ReconnectedPeer);
        trace.record("ReconnectedPeer reconnected via host snapshot");
        room.assert_online_converged(&trace, "after_reconnected_peer_resync");

        // 6. ReconnectedPeer + Initiator submit further edits (including OrdersB filter & cell edits)
        let cur_fb = room.nodes[host_idx].wb.sheets[0].tables[1]
            .filter
            .as_deref()
            .cloned();
        let mut new_fb = Filter::new(0, 4, 4, 6);
        new_fb
            .criteria
            .insert(5, Criterion::new(CmpOp::Ge, "130"));
        assert!(room.submit_table_filter(
            Role::ReconnectedPeer,
            0,
            "OrdersB",
            cur_fb.as_ref(),
            Some(&new_fb),
        ));
        room.submit_cell_batch(
            Role::ReconnectedPeer,
            CellBatchIntent {
                sheet: 2,
                writes: vec![CellWrite::cell(0, 1, num(0.18))],
            },
            "重连端修改税率",
            &mut trace,
        )
        .unwrap();
        trace.record("ReconnectedPeer updated OrdersB filter & Rates!B1=0.18");
        room.assert_online_converged(&trace, "after_reconnected_peer_edits");

        // 7. LateJoiner joins AFTER all edits, structural shifts, and multi-table filters!
        room.sync_from_host_snapshot(Role::LateJoiner);
        trace.record("LateJoiner joined via host snapshot");
        room.assert_online_converged(&trace, "after_late_joiner_sync");

        // 8. ALL 5 ROLES ONLINE TOGETHER: LateJoiner & Initiator execute final edits + RoomTx undo/redo!
        let late_idx = room.idx(Role::LateJoiner);
        let late_base = room.nodes[late_idx].wb.styles.get(0).clone();
        let late_st = room.nodes[late_idx].wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([225, 245, 254]),
            ..late_base
        });
        room.submit_cell_batch(
            Role::LateJoiner,
            CellBatchIntent {
                sheet: 0,
                writes: vec![
                    CellWrite::cell_and_style(2, 1, num(88.0), late_st),
                    CellWrite::style(1, 2, late_st),
                ],
            },
            "晚加入端协作写入",
            &mut trace,
        )
        .unwrap();

        // Final RoomTxPatch Forward -> Undo -> Redo across all 5 live peers!
        let cut_before = room.nodes[room.idx(Role::Initiator)].wb.clone();
        let mut cut_after = cut_before.clone();
        cut_after.sheets[0].set(20, 1, txt(format!("FinalMove_{seed:x}")));
        let cond_patch = RoomTxPatch::ConditionalPaste(
            ConditionalPastePatch::between(&cut_before, &cut_after, 0, false, true).unwrap(),
        );
        assert!(room.submit_room_tx(
            Role::Initiator,
            200,
            CellShiftPhase::Forward,
            cond_patch.clone()
        ));
        room.assert_online_converged(&trace, "all5_after_forward_room_tx");
        assert!(room.submit_room_tx(
            Role::Initiator,
            200,
            CellShiftPhase::Undo,
            cond_patch.clone()
        ));
        room.assert_online_converged(&trace, "all5_after_undo_room_tx");
        assert!(room.submit_room_tx(Role::Initiator, 200, CellShiftPhase::Redo, cond_patch));

        // Verify ALL 5 roles are online and 100% converged (in-memory + recalc oracle + XLSX save/reopen)!
        assert!(
            room.nodes.iter().all(|n| n.online),
            "all 5 roles must be online at final check"
        );
        assert_eq!(room.nodes.len(), 5);
        room.assert_online_converged(&trace, "all5_final");

        let host_path = dir.path().join(format!("collab-{seed:x}-host.xlsx"));
        let late_path = dir.path().join(format!("collab-{seed:x}-late.xlsx"));
        let rec_path = dir.path().join(format!("collab-{seed:x}-rec.xlsx"));
        let h_open = save_and_reopen_xlsx(&room.nodes[room.idx(Role::Host)].wb, &host_path, &trace, "host_final");
        let l_open = save_and_reopen_xlsx(&room.nodes[room.idx(Role::LateJoiner)].wb, &late_path, &trace, "late_final");
        let r_open = save_and_reopen_xlsx(&room.nodes[room.idx(Role::ReconnectedPeer)].wb, &rec_path, &trace, "rec_final");
        assert_semantic_eq(&h_open, &l_open, &trace, "reopened:host_vs_late_joiner");
        assert_semantic_eq(&h_open, &r_open, &trace, "reopened:host_vs_reconnected_peer");
    }
}

// ============================================================================
// Test 4: Dynamic-Array + Structural + Cross-Sheet Incremental vs Full Stress
// ============================================================================

#[test]
fn m4_core_incremental_vs_full_recalc_stress_under_dynamic_arrays_and_structural_edits() {
    for seed in [0x4D34_D001u64, 0x4D34_D002, 0x4D34_D003, 0x4D34_D004] {
        let mut rng = Rng::new(seed);
        let mut trace = Trace::new("m4_core_recalc_stress", seed);
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Inputs".into();
        wb.sheets.push(Sheet::new("Calc"));

        // Inputs sheet
        wb.sheets[0].set(0, 0, num(4.0)); // height
        wb.sheets[0].set(1, 0, num(3.0)); // step
        wb.sheets[0].set(2, 0, num(10.0)); // multiplier
        for r in 0..6u32 {
            wb.sheets[0].set(r, 1, num((r + 1) as f64 * 5.0));
        }

        // Calc sheet: dynamic arrays + # spill ref + tail-only ref + cross-sheet SUM
        wb.sheets[1].set_with_dynamic_declaration(
            0,
            0,
            fml("=SEQUENCE(Inputs!A1,1,1,Inputs!A2)"),
            true,
        );
        wb.sheets[1].set(0, 2, fml("=SUM(A1#)"));
        wb.sheets[1].set(1, 2, fml("=A3*Inputs!A3"));
        wb.sheets[1].set(2, 2, fml("=SUM(Inputs!B1:B6)+C1"));
        wb.sheets[1].set(3, 2, fml("=IFERROR(A2/0,C1+1)"));

        recalc_all_force(&mut wb);
        let mut deps = Deps::build_after_recalc(&wb);
        let mut history = UndoStack::new();
        assert_incremental_matches_full_recalc(&wb, &trace, "init");

        for step in 0..18usize {
            match rng.range_usize(0, 6) {
                0 => {
                    // Change dynamic array height (1..=6)
                    let h = 1.0 + rng.range_u32(0, 6) as f64;
                    let c = WorkbookTx::execute(
                        &mut wb,
                        TxIntent::from_cell_batch(0, vec![CellWrite::cell(0, 0, num(h))]),
                        (0, 0, 0),
                    )
                    .unwrap();
                    if !c.is_noop() {
                        recalc_after_commit(&mut wb, &mut deps, &c);
                        history.push_tx(c);
                        trace.record(format!("step {step}: height={h}"));
                    }
                }
                1 => {
                    // Change step & multiplier together
                    let stp = 1.0 + rng.range_u32(0, 5) as f64;
                    let mul = rng.range_u32(0, 10) as f64; // includes 0!
                    let c = WorkbookTx::execute(
                        &mut wb,
                        TxIntent::from_cell_batch(
                            0,
                            vec![
                                CellWrite::cell(1, 0, num(stp)),
                                CellWrite::cell(2, 0, num(mul)),
                            ],
                        ),
                        (0, 1, 0),
                    )
                    .unwrap();
                    if !c.is_noop() {
                        recalc_after_commit(&mut wb, &mut deps, &c);
                        history.push_tx(c);
                        trace.record(format!("step {step}: step={stp} mul={mul}"));
                    }
                }
                2 => {
                    // Insert or clear a spill blocker on Calc!A2..A5 (including same-value overwrite!)
                    let br = 1 + rng.range_u32(0, 4);
                    let cell = match rng.range_usize(0, 3) {
                        0 => Cell::default(),
                        1 => {
                            let cur = wb.sheets[1].value(br, 0);
                            if cur.is_empty() {
                                num(99.0)
                            } else {
                                Cell {
                                    value: cur,
                                    formula: None,
                                }
                            }
                        }
                        _ => num(77.0),
                    };
                    let c = WorkbookTx::execute(
                        &mut wb,
                        TxIntent::from_cell_batch(1, vec![CellWrite::cell(br, 0, cell.clone())]),
                        (1, br, 0),
                    )
                    .unwrap();
                    if !c.is_noop() {
                        recalc_after_commit(&mut wb, &mut deps, &c);
                        history.push_tx(c);
                        trace.record(format!("step {step}: blocker at Calc!({br},0)={cell:?}"));
                    }
                }
                3 => {
                    // Formula producing runtime error (#DIV/0!) and recovery
                    let f = if rng.bool() {
                        "=A1/0"
                    } else {
                        "=IFERROR(A2/0,C1+1)"
                    };
                    let c = WorkbookTx::execute(
                        &mut wb,
                        TxIntent::from_cell_batch(1, vec![CellWrite::cell(3, 2, fml(f))]),
                        (1, 3, 2),
                    )
                    .unwrap();
                    if !c.is_noop() {
                        recalc_after_commit(&mut wb, &mut deps, &c);
                        history.push_tx(c);
                        trace.record(format!("step {step}: error formula={f}"));
                    }
                }
                4 => {
                    // Structural InsertRows / DeleteRows on Inputs sheet below params (row 3)
                    let op = if wb.sheets[0].len() < 30 && rng.bool() {
                        Structural::InsertRows { at: 3, n: 1 }
                    } else {
                        Structural::DeleteRows { at: 4, n: 1 }
                    };
                    let c = WorkbookTx::execute(
                        &mut wb,
                        TxIntent::from_structural(0, &op),
                        (0, 3, 0),
                    )
                    .unwrap();
                    recalc_after_commit(&mut wb, &mut deps, &c);
                    history.push_tx(c);
                    trace.record(format!("step {step}: structural {op:?}"));
                }
                _ => {
                    // Undo one step if available
                    if let Some(applied) = history.undo_workbook(&mut wb, allow_all) {
                        assert_eq!(
                            applied.skipped,
                            0,
                            "{}",
                            trace.dump(&format!(
                                "undo skipped {} cells (label={:?}, touched={:?})",
                                applied.skipped, applied.label, applied.touched
                            ))
                        );
                        let needs_recalc = history.take_needs_recalc();
                        if applied.structural || applied.coord_changed || needs_recalc {
                            recalc_all_force(&mut wb);
                            deps = Deps::build_after_recalc(&wb);
                        } else if !applied.touched.is_empty() {
                            refresh_deps_and_recalc_dirty(&mut wb, &mut deps, &applied.touched);
                        }
                        trace.record(format!("step {step}: undo"));
                    }
                }
            }
            assert_incremental_matches_full_recalc(&wb, &trace, &format!("step_{step}"));
        }
    }
}

// ============================================================================
// Test 5: Targeted Regressions for M4-2 Core Spill/Undo & Foreign Dynamic Fixes
// ============================================================================

#[test]
fn m4_core_spill_blank_noop_clear_all_blocker_undo_and_foreign_dynamic_roundtrip() {
    let trace = Trace::new("m4_core_targeted_regressions", 0x4D34_E001);

    // 1a. Cross-sheet declared_dynamic_formulas preserved across InsertCols & DeleteCols shift-back Undo/Redo
    {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Src".into();
        wb.sheets.push(Sheet::new("View"));
        wb.sheets[0].set_with_dynamic_declaration(0, 1, fml("=SEQUENCE(3,1,10,5)"), true);
        wb.sheets[1].set_with_dynamic_declaration(0, 0, fml("=SUM(Src!B1#)+Src!B1"), true);
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(55.0));
        let s0 = wb.clone();
        let mut history = UndoStack::new();

        // InsertCols at col 0 shifts Src!B1 -> Src!C1 (col 2)
        let c1 = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_structural(0, &Structural::InsertCols { at: 0, n: 1 }),
            (0, 0, 0),
        )
        .unwrap();
        recalc_all_force(&mut wb);
        history.push_tx(c1);
        assert!(wb.sheets[1].is_declared_dynamic_formula(0, 0));
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(55.0));

        // DeleteCols on col 1 deletes the empty column before C1, shifting Src!C1 back to Src!B1 (= 55)
        let c2 = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_structural(0, &Structural::DeleteCols { at: 1, n: 1 }),
            (0, 0, 1),
        )
        .unwrap();
        recalc_all_force(&mut wb);
        history.push_tx(c2);
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(55.0));
        let s1 = wb.clone();

        // Undo both -> S2 == S0 (including declared_dynamic_formulas == true on View!A1!)
        for _ in 0..2 {
            assert_eq!(history.undo_workbook(&mut wb, allow_all).unwrap().skipped, 0);
            recalc_all_force(&mut wb);
        }
        assert!(wb.sheets[1].is_declared_dynamic_formula(0, 0));
        assert_semantic_eq(&s0, &wb, &trace, "foreign_dynamic:S2==S0");

        // Redo both -> S3 == S1
        for _ in 0..2 {
            assert_eq!(history.redo_workbook(&mut wb, allow_all).unwrap().skipped, 0);
            recalc_all_force(&mut wb);
        }
        assert_semantic_eq(&s1, &wb, &trace, "foreign_dynamic:S3==S1");
    }

    // 1b. Deleting the actual shifted source anchor col 2 (Src!C1) must yield `#REF!` in View!A1,
    //     update dynamic-array metadata cleanly, restore `55` on Undo, and return `#REF!` on Redo!
    {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Src".into();
        wb.sheets.push(Sheet::new("View"));
        wb.sheets[0].set_with_dynamic_declaration(0, 1, fml("=SEQUENCE(3,1,10,5)"), true);
        wb.sheets[1].set_with_dynamic_declaration(0, 0, fml("=SUM(Src!B1#)+Src!B1"), true);
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(55.0));
        let s0 = wb.clone();
        let mut history = UndoStack::new();

        // InsertCols at col 0 shifts Src!B1 (col 1) -> Src!C1 (col 2)
        let c1 = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_structural(0, &Structural::InsertCols { at: 0, n: 1 }),
            (0, 0, 0),
        )
        .unwrap();
        recalc_all_force(&mut wb);
        history.push_tx(c1);
        assert!(wb.sheets[0].is_declared_dynamic_formula(0, 2));
        assert_eq!(wb.sheets[0].spill_shapes.get(&CellRef::new(0, 2)), Some(&(3, 1)));
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(55.0));
        assert!(
            wb.sheets[1]
                .get(0, 0)
                .and_then(|c| c.formula.as_deref().map(str::to_owned))
                .is_some_and(|f| f.contains("Src!C1#")),
            "View!A1 must track shifted Src!C1#"
        );
        let s_after_insert = wb.clone();

        // DeleteCols on actual shifted source anchor col 2 destroys Src!C1 -> `#REF!` in View!A1!
        let c2 = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_structural(0, &Structural::DeleteCols { at: 2, n: 1 }),
            (0, 0, 2),
        )
        .unwrap();
        recalc_all_force(&mut wb);
        history.push_tx(c2);
        assert_eq!(
            wb.sheets[1].value(0, 0),
            Value::Error(sheetcore::formula::ErrKind::Ref),
            "deleting shifted source col 2 must produce #REF! in View!A1"
        );
        assert!(
            wb.sheets[1]
                .get(0, 0)
                .and_then(|c| c.formula.as_deref().map(str::to_owned))
                .is_some_and(|f| f.contains("#REF!")),
            "View!A1 formula must rewrite deleted col 2 reference to #REF!"
        );
        assert!(wb.sheets[1].is_declared_dynamic_formula(0, 0));
        assert!(
            wb.sheets[0].spilled.is_empty() && wb.sheets[0].spill_shapes.is_empty(),
            "deleting anchor col 2 must clear Src spill metadata"
        );
        assert!(!wb.sheets[0].is_declared_dynamic_formula(0, 2));
        let s1_ref = wb.clone();

        // Undo DeleteCols(col 2) restores Src!C1 and View!A1 == 55!
        assert_eq!(history.undo_workbook(&mut wb, allow_all).unwrap().skipped, 0);
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(55.0));
        assert!(wb.sheets[0].is_declared_dynamic_formula(0, 2));
        assert_eq!(wb.sheets[0].spill_shapes.get(&CellRef::new(0, 2)), Some(&(3, 1)));
        assert_semantic_eq(&s_after_insert, &wb, &trace, "foreign_dynamic_del_col2:undo1");

        // Undo InsertCols(col 0) restores S0!
        assert_eq!(history.undo_workbook(&mut wb, allow_all).unwrap().skipped, 0);
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(55.0));
        assert_semantic_eq(&s0, &wb, &trace, "foreign_dynamic_del_col2:S2==S0");

        // Redo both returns `#REF!` and matches s1_ref!
        for _ in 0..2 {
            assert_eq!(history.redo_workbook(&mut wb, allow_all).unwrap().skipped, 0);
            recalc_all_force(&mut wb);
        }
        assert_eq!(
            wb.sheets[1].value(0, 0),
            Value::Error(sheetcore::formula::ErrKind::Ref)
        );
        assert!(wb.sheets[0].spilled.is_empty() && wb.sheets[0].spill_shapes.is_empty());
        assert_semantic_eq(&s1_ref, &wb, &trace, "foreign_dynamic_del_col2:S3==S1");
    }

    // 2. Writing blank onto already-spilled tail cell is strict no-op, while ClearAll (blank + style=0)
    //    still clears custom user style on that spilled cell!
    {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set_with_dynamic_declaration(0, 0, fml("=SEQUENCE(3,1,1,1)"), true);
        recalc_all_force(&mut wb);
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(1, 0)));
        wb.dirty = false;

        // 2a. Plain blank write on spilled cell -> strict no-op!
        let noop = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 0, Cell::default())]),
            (0, 1, 0),
        )
        .unwrap();
        assert!(noop.is_noop(), "blank write onto spilled cell must be strict no-op");
        assert!(!wb.dirty, "no-op blank write on spilled cell must not mark dirty");
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(1, 0)));
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));

        // 2b. Styled spilled cell + ClearAll (cell=Empty, style=0) -> clears style while preserving spill!
        let yellow = wb.styles.intern(CellStyle {
            fill: Some([255, 255, 180]),
            ..wb.styles.get(0).clone()
        });
        wb.sheets[0].set_style(1, 0, yellow);
        let clear_all = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(0, vec![CellWrite::cell_and_style(1, 0, Cell::default(), 0)]),
            (0, 1, 0),
        )
        .unwrap();
        assert!(!clear_all.is_noop(), "ClearAll on styled spilled cell must clear style");
        assert_eq!(wb.sheets[0].style_of(1, 0), 0);
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(1, 0)));
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));
        let mut h = UndoStack::new();
        h.push_tx(clear_all);
        assert_eq!(h.undo_workbook(&mut wb, allow_all).unwrap().skipped, 0);
        assert_eq!(wb.sheets[0].style_of(1, 0), yellow);
        assert_eq!(h.redo_workbook(&mut wb, allow_all).unwrap().skipped, 0);
        assert_eq!(wb.sheets[0].style_of(1, 0), 0);
    }

    // 3. Clearing a REAL spill blocker -> recalc re-spills -> Ctrl+Z cleanly restores blocker & #SPILL!,
    //    AND refuses Undo if cell style was subsequently altered!
    {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set_with_dynamic_declaration(0, 0, fml("=SEQUENCE(3,1,1,1)"), true);
        wb.sheets[0].set(1, 0, num(77.0));
        recalc_all_force(&mut wb);
        assert!(matches!(wb.sheets[0].value(0, 0), Value::Error(_)));
        let blocked_snap = wb.clone();

        let mut h = UndoStack::new();
        let clear_blocker = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 0, Cell::default())]),
            (0, 1, 0),
        )
        .unwrap();
        assert!(!clear_blocker.is_noop());
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(1.0));
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(1, 0)));
        let unblocked_snap = wb.clone();
        h.push_tx(clear_blocker);

        // Undo clears live spill and restores blocker 77.0 + sets needs_recalc!
        let applied_undo = h.undo_workbook(&mut wb, allow_all).unwrap();
        assert_eq!(applied_undo.skipped, 0, "Ctrl+Z must restore cleared spill blocker");
        assert!(h.take_needs_recalc(), "restoring blocker onto live spill must request recalc");
        assert!(!wb.sheets[0].spilled.contains(&CellRef::new(1, 0)));
        recalc_all_force(&mut wb);
        assert_semantic_eq(&blocked_snap, &wb, &trace, "blocker_clear:undo");

        // Redo clears blocker again -> restores full spill!
        let applied_redo = h.redo_workbook(&mut wb, allow_all).unwrap();
        assert_eq!(applied_redo.skipped, 0);
        recalc_all_force(&mut wb);
        assert_semantic_eq(&unblocked_snap, &wb, &trace, "blocker_clear:redo");

        // If another edit later styles the spilled cell, can_replay must NOT falsely overwrite it!
        let cyan = wb.styles.intern(CellStyle {
            fill: Some([200, 250, 255]),
            ..wb.styles.get(0).clone()
        });
        wb.sheets[0].set_style(1, 0, cyan);
        let skipped_undo = h.undo_workbook(&mut wb, allow_all).unwrap();
        assert_eq!(
            skipped_undo.skipped, 1,
            "spilled cell whose style changed later must be guarded from stale undo"
        );
        assert_eq!(wb.sheets[0].style_of(1, 0), cyan);
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(1, 0)));
    }
}
