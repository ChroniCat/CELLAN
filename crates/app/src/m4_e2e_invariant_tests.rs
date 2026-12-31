//! M4-2 App-Level End-to-End Invariant Suite (M1 + M2 + M3 Integrated):
//!
//! 1. Standalone full-lifecycle closure (`TestEnv`-isolated real `SheetApp`):
//!    Open -> Cell Edit -> Unified Find & Replace (M1-1) -> CellTransferPolicy Paste/Fill/
//!    TableAutoExpand (M3a) -> AI Batch Write via `tx_exec` (M3b) -> Multi-Tab Switching
//!    Zero Cross-Talk (M2-1, including real `.xls` BIFF8 roundtrip tab) ->
//!    Stepwise Undo to S0 -> Stepwise Redo to S1 -> Save XLSX & XLS -> Reopen ->
//!    Assert business state equivalence (S2 == S0, S3 == S1) + Incremental == Clean Full Recalc.
//! 2. Multi-role live TCP collaboration convergence (host, initiator, online_peer,
//!    reconnected_peer, late_joiner) + M3c old-generation protocol rejection closure
//!    (preserving unsaved edits, offline outbox, standalone editing, and auto-update channel).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::json;
use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
use sheetcore::dv::{self, DataValidation, DvKind, DvOp, DvStyle};
use sheetcore::formula::deps::Deps;
use sheetcore::formula::recalc_all_force;
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::notes::Note;
use sheetcore::style::CellStyle;
use sheetcore::sync::{
    Cursor, Msg, Op, PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED, Peer, ProtocolNegotiation,
    ProtocolRole, ValueWire,
};
use sheetcore::table::Table;
use sheetcore::tx::{CellBatchIntent, CellWrite};

use super::{NoticeAction, NoticeLevel, SheetApp, clear_test_clipboard};
use crate::ai_agent::ToolCallSpec;
use crate::test_env::TestEnv;

// ============================================================================
// Self-Contained Semantic Comparison & Clean Full Recalc Oracle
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
struct CellSnap {
    formula: Option<String>,
    value: CanonicalValue,
    declared_dynamic: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum CfKindSnap {
    CellIs {
        op: CfOp,
        a: String,
        b: String,
        dxf: Option<Dxf>,
    },
    Text {
        contains: String,
        dxf: Option<Dxf>,
    },
    TextMatch {
        op: sheetcore::cf::TextOp,
        text: String,
        dxf: Option<Dxf>,
    },
    TimePeriod {
        period: sheetcore::cf::TimePeriod,
        dxf: Option<Dxf>,
    },
    Blanks {
        blank: bool,
        dxf: Option<Dxf>,
    },
    Errors {
        error: bool,
        dxf: Option<Dxf>,
    },
    Dup {
        unique: bool,
        dxf: Option<Dxf>,
    },
    Top {
        top: bool,
        n: u32,
        percent: bool,
        dxf: Option<Dxf>,
    },
    Avg {
        above: bool,
        equal: bool,
        std_dev: i32,
        dxf: Option<Dxf>,
    },
    Expr {
        formula: String,
        dxf: Option<Dxf>,
    },
    Scale {
        points: Vec<(sheetcore::cf::Cfvo, [u8; 3])>,
    },
    Bar {
        color: [u8; 3],
        neg_color: Option<[u8; 3]>,
        min: sheetcore::cf::Cfvo,
        max: sheetcore::cf::Cfvo,
        show_value: bool,
    },
    IconSet {
        set: String,
        reverse: bool,
        thresholds: Vec<sheetcore::cf::Cfvo>,
        show_value: bool,
    },
}

impl CfKindSnap {
    fn capture(kind: &CfKind, dxfs: &[Dxf]) -> Self {
        let resolve = |idx: usize| dxfs.get(idx).cloned();
        let norm_expr = |s: &str| s.strip_prefix('=').unwrap_or(s).to_owned();
        match kind {
            CfKind::CellIs { op, a, b, dxf } => Self::CellIs {
                op: *op,
                a: norm_expr(a),
                b: norm_expr(b),
                dxf: resolve(*dxf),
            },
            CfKind::Text { contains, dxf } => Self::Text {
                contains: contains.clone(),
                dxf: resolve(*dxf),
            },
            CfKind::TextMatch { op, text, dxf } => Self::TextMatch {
                op: *op,
                text: text.clone(),
                dxf: resolve(*dxf),
            },
            CfKind::TimePeriod { period, dxf } => Self::TimePeriod {
                period: *period,
                dxf: resolve(*dxf),
            },
            CfKind::Blanks { blank, dxf } => Self::Blanks {
                blank: *blank,
                dxf: resolve(*dxf),
            },
            CfKind::Errors { error, dxf } => Self::Errors {
                error: *error,
                dxf: resolve(*dxf),
            },
            CfKind::Dup { unique, dxf } => Self::Dup {
                unique: *unique,
                dxf: resolve(*dxf),
            },
            CfKind::Top { top, n, percent, dxf } => Self::Top {
                top: *top,
                n: *n,
                percent: *percent,
                dxf: resolve(*dxf),
            },
            CfKind::Avg {
                above,
                dxf,
                equal,
                std_dev,
            } => Self::Avg {
                above: *above,
                equal: *equal,
                std_dev: *std_dev,
                dxf: resolve(*dxf),
            },
            CfKind::Expr { formula, dxf } => Self::Expr {
                formula: norm_expr(formula),
                dxf: resolve(*dxf),
            },
            CfKind::Scale { points } => Self::Scale {
                points: points.clone(),
            },
            CfKind::Bar {
                color,
                neg_color,
                min,
                max,
                show_value,
            } => Self::Bar {
                color: *color,
                neg_color: *neg_color,
                min: min.clone(),
                max: max.clone(),
                show_value: *show_value,
            },
            CfKind::IconSet {
                set,
                reverse,
                thresholds,
                show_value,
            } => Self::IconSet {
                set: set.clone(),
                reverse: *reverse,
                thresholds: thresholds.clone(),
                show_value: *show_value,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct CfRuleSnap {
    priority: u32,
    stop: bool,
    kind: CfKindSnap,
}

#[derive(Clone, Debug, PartialEq)]
struct CfBlockSnap {
    ranges: Vec<(u32, u32, u32, u32)>,
    pivot: bool,
    rules: Vec<CfRuleSnap>,
}

#[derive(Clone, Debug, PartialEq)]
struct SheetSnap {
    name: String,
    cells: BTreeMap<(u32, u32), CellSnap>,
    styles: BTreeMap<(u32, u32), CellStyle>,
    notes: BTreeMap<(u32, u32), Note>,
    hyperlinks: BTreeMap<(u32, u32), Hyperlink>,
    merges: Vec<(u32, u32, u32, u32)>,
    dv: Vec<DataValidation>,
    cf: Vec<CfBlockSnap>,
    tables: Vec<Table>,
    spilled: BTreeSet<CellRef>,
}

#[derive(Clone, Debug, PartialEq)]
struct WorkbookSnap {
    sheets: Vec<SheetSnap>,
    names: Vec<(String, Option<usize>, String)>,
}

fn canonical_style(mut st: CellStyle, default_font: &str) -> CellStyle {
    if st.font.is_empty() {
        st.font = default_font.to_owned();
    }
    st
}

impl WorkbookSnap {
    fn capture(wb: &Workbook) -> Self {
        let is_biff8 = wb.biff8_source.is_some()
            || wb
                .path
                .as_ref()
                .and_then(|p| p.extension())
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("xls"));
        let default_font = if is_biff8 { "宋体" } else { "Calibri" };
        let default_style = canonical_style(wb.styles.get(0).clone(), default_font);
        let sheets = wb
            .sheets
            .iter()
            .map(|sh| {
                let mut cells = BTreeMap::new();
                for (k, v) in sh.iter_views() {
                    let formula = v
                        .formula()
                        .map(|f| f.strip_prefix('=').unwrap_or(f).to_string());
                    let val = v.value();
                    if formula.is_none() && val.is_empty() {
                        continue;
                    }
                    cells.insert(
                        (k.row, k.col),
                        CellSnap {
                            formula,
                            value: CanonicalValue::from_value(val.as_ref()),
                            declared_dynamic: sh.is_declared_dynamic_formula(k.row, k.col),
                        },
                    );
                }
                let mut styles = BTreeMap::new();
                for (k, &sid) in sh.styles.iter() {
                    let st = canonical_style(wb.styles.get(sid).clone(), default_font);
                    if st != default_style {
                        styles.insert((k.row, k.col), st);
                    }
                }
                let notes = sh
                    .notes
                    .iter()
                    .map(|(k, v)| ((k.row, k.col), v.clone()))
                    .collect();
                let hyperlinks = sh
                    .hyperlinks
                    .iter()
                    .map(|(&k, v)| (k, v.clone()))
                    .collect();
                let mut merges: Vec<_> = sh
                    .merges
                    .iter()
                    .map(|&(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
                    .collect();
                merges.sort_unstable();
                let mut dv = sh.dv.clone();
                for d in &mut dv {
                    d.ranges.sort_unstable();
                }
                let mut cf: Vec<CfBlockSnap> = sh
                    .cf
                    .blocks
                    .iter()
                    .map(|b| {
                        let mut ranges: Vec<(u32, u32, u32, u32)> = b
                            .ranges
                            .iter()
                            .map(|&(r1, c1, r2, c2)| {
                                (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2))
                            })
                            .collect();
                        ranges.sort_unstable();
                        ranges.dedup();
                        let mut rules: Vec<CfRuleSnap> = b
                            .rules
                            .iter()
                            .map(|r| CfRuleSnap {
                                priority: r.priority,
                                stop: r.stop,
                                kind: CfKindSnap::capture(&r.kind, &sh.cf.dxfs),
                            })
                            .collect();
                        rules.sort_by_key(|r| r.priority);
                        CfBlockSnap {
                            ranges,
                            pivot: b.pivot,
                            rules,
                        }
                    })
                    .collect();
                cf.sort_by(|a, b| a.ranges.cmp(&b.ranges).then_with(|| a.pivot.cmp(&b.pivot)));
                let mut tables = sh.tables.clone();
                tables.sort_by(|a, b| a.name.cmp(&b.name));
                SheetSnap {
                    name: sh.name.clone(),
                    cells,
                    styles,
                    notes,
                    hyperlinks,
                    merges,
                    dv,
                    cf,
                    tables,
                    spilled: sh.spilled.iter().copied().collect(),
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
}

fn assert_wb_semantic_eq(expected: &Workbook, actual: &Workbook, label: &str) {
    let a = WorkbookSnap::capture(expected);
    let b = WorkbookSnap::capture(actual);
    if a != b {
        assert_eq!(a.names, b.names, "{label}: workbook names mismatch");
        assert_eq!(a.sheets.len(), b.sheets.len(), "{label}: sheet count mismatch");
        for (i, (sa, sb)) in a.sheets.iter().zip(&b.sheets).enumerate() {
            assert_eq!(sa.name, sb.name, "{label}: sheet[{i}] name");
            assert_eq!(sa.cells, sb.cells, "{label}: sheet[{i}:{}] cells", sa.name);
            assert_eq!(sa.styles, sb.styles, "{label}: sheet[{i}:{}] styles", sa.name);
            assert_eq!(sa.notes, sb.notes, "{label}: sheet[{i}:{}] notes", sa.name);
            assert_eq!(
                sa.hyperlinks, sb.hyperlinks,
                "{label}: sheet[{i}:{}] hyperlinks",
                sa.name
            );
            assert_eq!(sa.merges, sb.merges, "{label}: sheet[{i}:{}] merges", sa.name);
            assert_eq!(sa.dv, sb.dv, "{label}: sheet[{i}:{}] dv", sa.name);
            assert_eq!(sa.cf, sb.cf, "{label}: sheet[{i}:{}] cf", sa.name);
            assert_eq!(sa.tables, sb.tables, "{label}: sheet[{i}:{}] tables", sa.name);
            assert_eq!(sa.spilled, sb.spilled, "{label}: sheet[{i}:{}] spilled", sa.name);
        }
        panic!("{label}: workbook semantic mismatch");
    }
}

fn assert_incremental_matches_clean_full_recalc(wb: &Workbook, label: &str) {
    let mut clean = wb.clone();
    for sh in &mut clean.sheets {
        let spill_cells: Vec<CellRef> = sh.spilled.iter().copied().collect();
        for k in spill_cells {
            sh.remove(k.row, k.col);
        }
        sh.spilled.clear();
        sh.spill_shapes.clear();
        let formulas: Vec<(u32, u32, String, bool)> = sh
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
        for (r, c, f, dyn_decl) in formulas {
            sh.set_with_dynamic_declaration(
                r,
                c,
                Cell {
                    value: Value::Empty,
                    formula: Some(f.into()),
                },
                dyn_decl,
            );
        }
    }
    let _fresh = Deps::build(&clean);
    recalc_all_force(&mut clean);

    assert_eq!(wb.sheets.len(), clean.sheets.len(), "{label}: sheet count");
    for (si, (live, expected)) in wb.sheets.iter().zip(&clean.sheets).enumerate() {
        let live_cells: BTreeMap<(u32, u32), CellSnap> = live
            .iter_views()
            .filter(|(_, v)| v.formula().is_some() || !v.value().is_empty())
            .map(|(k, v)| {
                (
                    (k.row, k.col),
                    CellSnap {
                        formula: v
                            .formula()
                            .map(|f| f.strip_prefix('=').unwrap_or(f).to_string()),
                        value: CanonicalValue::from_value(v.value().as_ref()),
                        declared_dynamic: live.is_declared_dynamic_formula(k.row, k.col),
                    },
                )
            })
            .collect();
        let clean_cells: BTreeMap<(u32, u32), CellSnap> = expected
            .iter_views()
            .filter(|(_, v)| v.formula().is_some() || !v.value().is_empty())
            .map(|(k, v)| {
                (
                    (k.row, k.col),
                    CellSnap {
                        formula: v
                            .formula()
                            .map(|f| f.strip_prefix('=').unwrap_or(f).to_string()),
                        value: CanonicalValue::from_value(v.value().as_ref()),
                        declared_dynamic: expected.is_declared_dynamic_formula(k.row, k.col),
                    },
                )
            })
            .collect();
        assert_eq!(
            live_cells, clean_cells,
            "{label}: incremental vs clean full recalc mismatch on sheet[{si}:{}]",
            live.name
        );
        let live_spilled: BTreeSet<CellRef> = live.spilled.iter().copied().collect();
        let clean_spilled: BTreeSet<CellRef> = expected.spilled.iter().copied().collect();
        assert_eq!(
            live_spilled, clean_spilled,
            "{label}: incremental vs clean full recalc spilled set mismatch on sheet[{si}:{}]",
            live.name
        );
    }
}

fn wait_open(app: &mut SheetApp) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.tasks.open_rx.is_some() && Instant::now() < deadline {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.tasks.open_rx.is_none(), "open did not finish: {}", app.status);
    assert!(!app.wb.load_incomplete, "loaded workbook incomplete: {}", app.status);
    wait_recalc(app);
}

fn wait_save(app: &mut SheetApp) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.has_pending_save() && Instant::now() < deadline {
        app.poll_save();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.has_pending_save(), "save did not finish: {}", app.status);
}

fn wait_recalc(app: &mut SheetApp) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.tasks.recalc_pending() && Instant::now() < deadline {
        app.poll_silent_recalc();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.tasks.recalc_pending(), "silent recalc did not finish");
}

fn save_via_app(app: &mut SheetApp, env: &TestEnv, dest: &Path) {
    env.sc("SC_SAVE_AS", dest.to_str().unwrap());
    app.save(true);
    wait_save(app);
    assert!(
        dest.is_file(),
        "expected saved file at {}: status={}",
        dest.display(),
        app.status
    );
}

fn open_fresh_app(ctx: &egui::Context, path: &Path) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.open_path(path.to_path_buf());
    wait_open(&mut app);
    app
}

fn poll_many_until(
    apps: &mut [&mut SheetApp],
    timeout_secs: u64,
    what: &str,
    mut done: impl FnMut(&[&mut SheetApp]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while Instant::now() < deadline {
        for a in apps.iter_mut() {
            a.poll_net();
            a.poll_silent_recalc();
        }
        if done(apps) {
            return;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let diag: Vec<String> = apps
        .iter()
        .enumerate()
        .map(|(i, a)| {
            format!(
                "app[{i}](joined={}, in_snap={}, lost={}, status={})",
                a.doc.collab.joined_doc, a.doc.collab.in_snapshot, a.doc.collab.room_lost, a.status
            )
        })
        .collect();
    panic!("timeout waiting for {what}: {}", diag.join(" | "));
}

fn tick_ui_frame(app: &mut SheetApp) {
    app.poll_net();
    app.poll_open();
    app.poll_reorder();
    app.sync_history();
    app.sync_coord_epoch_side_effects();
}

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn fml(s: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(s.into()),
    }
}

/// Builds the XLSX fixture covering M1-1 Find/Replace, M3a Paste/Fill/TableAutoExpand,
/// M3b AI `set_cells`, dynamic arrays, cross-sheet formulas, DV, CF, notes, and hyperlinks.
fn build_e2e_xlsx_fixture() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sales".into();
    wb.sheets.push(Sheet::new("Summary"));

    let base = wb.styles.get(0).clone();
    let calc_sid = wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([228, 242, 255]),
        format: "#,##0.00".into(),
        ..base.clone()
    });
    let indep_sid = wb.styles.intern(CellStyle {
        italic: true,
        fill: Some([255, 245, 220]),
        ..base
    });

    {
        let sh = &mut wb.sheets[0];
        // Excel Table `Orders` at A1:C3 (rows 0..=2, cols 0..=2)
        sh.tables.push(Table {
            name: "Orders".into(),
            display: "Orders".into(),
            range: (0, 0, 2, 2),
            columns: vec!["Item".into(), "Price".into(), "Total".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: false,
            ..Default::default()
        });
        sh.set(0, 0, txt("Item"));
        sh.set(0, 1, txt("Price"));
        sh.set(0, 2, txt("Total"));
        sh.set(1, 0, txt("SKU_OLD_1"));
        sh.set(1, 1, num(10.0));
        sh.set(1, 2, fml("=B2*2"));
        sh.set_style(1, 2, calc_sid);
        sh.set(2, 0, txt("SKU_OLD_2"));
        sh.set(2, 1, num(20.0));
        sh.set(2, 2, fml("=B3*2"));
        sh.set_style(2, 2, calc_sid);

        // Table DV on cols B..=C (rows 1..=2), plus independent DV & style on expansion row 3!
        sh.dv.push(DataValidation {
            ranges: vec![(1, 1, 2, 2)],
            kind: DvKind::Whole,
            op: DvOp::Between,
            f1: "1".into(),
            f2: "1000".into(),
            allow_blank: true,
            show_dropdown: true,
            error_style: DvStyle::Stop,
            show_error: true,
            ..Default::default()
        });
        sh.dv.push(DataValidation {
            ranges: vec![(3, 1, 3, 1)],
            kind: DvKind::List,
            f1: r#""30,60,90""#.into(),
            allow_blank: true,
            show_dropdown: true,
            error_style: DvStyle::Stop,
            show_error: true,
            ..Default::default()
        });
        sh.set_style(3, 2, indep_sid);

        // Find/Replace target cells & CF/Notes/Hyperlinks in rows 6..=8
        sh.set(6, 0, txt("TAG_OLD_A"));
        sh.set(6, 1, num(100.0));
        sh.set(6, 2, fml("=B7+10"));
        sh.set_style(6, 2, calc_sid);
        sh.set(7, 0, txt("TAG_OLD_B"));
        sh.set(7, 1, num(200.0));
        sh.set(8, 0, txt("KEEP_ME"));
        sh.set(8, 1, num(300.0));

        sh.notes.insert(
            CellRef::new(6, 0),
            Note {
                r: 6,
                c: 0,
                author: "QA".into(),
                text: "Original note".into(),
            },
        );
        sh.hyperlinks.insert(
            (8, 0),
            Hyperlink {
                target: "https://example.invalid/keep".into(),
                external: true,
                tooltip: "Keep Link".into(),
                ..Default::default()
            },
        );
        sh.cf.dxfs.push(Dxf {
            bold: true,
            fill: Some([255, 230, 230]),
            ..Dxf::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(6, 1, 8, 1)],
            rules: vec![CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Greater,
                    a: "150".into(),
                    b: String::new(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });

        // Dynamic array & downstream readers (cols 7..=9)
        sh.set(0, 7, num(3.0)); // height
        sh.set_with_dynamic_declaration(0, 8, fml("=SEQUENCE(H1,1,10,5)"), true);
        sh.set(0, 9, fml("=SUM(I1#)"));
    }

    {
        let sh = &mut wb.sheets[1];
        sh.set(0, 0, txt("OrdersTotal"));
        sh.set(0, 1, fml("=SUM(Orders[Total])"));
        sh.set(1, 0, txt("SpillTotal"));
        sh.set(1, 1, fml("=Sales!J1+Sales!C7"));
    }

    recalc_all_force(&mut wb);
    wb
}

/// Builds a BIFF8-compatible `.xls` financial workbook for real App XLS roundtrip & multi-tab testing.
fn build_e2e_xls_fixture() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Budget".into();
    wb.sheets.push(Sheet::new("Totals"));

    let base = wb.styles.get(0).clone();
    let header_sid = wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([220, 235, 250]),
        ..base.clone()
    });
    let num_sid = wb.styles.intern(CellStyle {
        format: "#,##0.00".into(),
        ..base
    });

    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, txt("Dept"));
        sh.set(0, 1, txt("Q1"));
        sh.set(0, 2, txt("Q2"));
        sh.set(0, 3, txt("Sum"));
        for c in 0..4 {
            sh.set_style(0, c, header_sid);
        }
        sh.set(1, 0, txt("FIN_OLD_1"));
        sh.set(1, 1, num(120.0));
        sh.set(1, 2, num(180.0));
        sh.set(1, 3, fml("=B2+C2"));
        sh.set_style(1, 3, num_sid);

        sh.set(2, 0, txt("FIN_OLD_2"));
        sh.set(2, 1, num(250.0));
        sh.set(2, 2, num(350.0));
        sh.set(2, 3, fml("=B3+C3"));
        sh.set_style(2, 3, num_sid);

        sh.merges.push((5, 0, 5, 1));
        sh.set(5, 0, txt("BudgetFooter"));
        sh.set_style(5, 0, header_sid);
    }

    {
        let sh = &mut wb.sheets[1];
        sh.set(0, 0, txt("GrandTotal"));
        sh.set(0, 1, fml("=SUM(Budget!D2:D3)"));
        sh.set_style(0, 1, num_sid);
    }

    recalc_all_force(&mut wb);
    wb
}

// ============================================================================
// Test 1: Standalone M1 + M2 + M3 End-to-End Pipeline (S0 -> S1 -> S2 -> S3)
// ============================================================================

#[test]
fn m4_e2e_standalone_m1_m2_m3_pipeline_s0_s1_s2_s3_xlsx_xls_and_recalc_equivalence() {
    let env = TestEnv::new("m4-e2e-standalone-m1-m2-m3");
    clear_test_clipboard();
    let ctx = egui::Context::default();

    // Prepare S0 XLSX and S0 XLS baseline files on isolated TestEnv disk
    let s0_xlsx_path = env.path("s0_sales.xlsx");
    sheetcore::xlsx::save_atomic(&s0_xlsx_path, &build_e2e_xlsx_fixture()).unwrap();
    let s0_xls_path = env.path("s0_budget.xls");
    sheetcore::xlsx::save_atomic(&s0_xls_path, &build_e2e_xls_fixture()).unwrap();

    // 1. Open S0 XLSX through real SheetApp open pipeline
    let mut app = open_fresh_app(&ctx, &s0_xlsx_path);
    app.workspace.has_open_workbook = true;
    assert_eq!(app.undo.depth(), (0, 0));
    assert_incremental_matches_clean_full_recalc(&app.wb, "Tab0:S0");
    let s0_wb = app.wb.clone();

    // 2. Ordinary Cell Edit (update H1 dynamic array height 3 -> 4 + B7 value 100 -> 125)
    app.sel = (0, 7);
    app.sel_end = app.sel;
    app.begin_edit(Some("4".into()));
    assert!(app.commit_edit(None), "edit H1 failed: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 9), Value::Number(70.0)); // 10+15+20+25
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(180.0)); // 70 + 110

    app.sel = (6, 1);
    app.sel_end = app.sel;
    app.begin_edit(Some("125".into()));
    assert!(app.commit_edit(None), "edit B7 failed: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(6, 2), Value::Number(135.0));
    assert_incremental_matches_clean_full_recalc(&app.wb, "Tab0:after_cell_edits");

    // 3. M1-1 Unified Find & Replace (verify single-cell match & replace_all consistency)
    app.find.find = "TAG_OLD".into();
    app.find.replace = "TAG_NEW".into();
    app.find_summary(true);
    let hits = app.current_find_hits().expect("find hits ready");
    assert_eq!(hits.len(), 2, "expected 2 TAG_OLD hits, got {hits:?}");
    // Single-cell replace_current on non-matching cell (8,0) must NOT alter KEEP_ME!
    app.sel = (8, 0);
    app.sel_end = app.sel;
    app.replace_current();
    assert_eq!(app.wb.sheet(0).value(8, 0), Value::Text("KEEP_ME".into()));
    // Replace all replaces remaining TAG_OLD matches in 1 undo step without touching KEEP_ME
    let undo_before_replace = app.undo.depth().0;
    app.replace_all();
    assert_eq!(app.undo.depth().0, undo_before_replace + 1);
    assert_eq!(app.wb.sheet(0).value(6, 0), Value::Text("TAG_NEW_A".into()));
    assert_eq!(app.wb.sheet(0).value(7, 0), Value::Text("TAG_NEW_B".into()));
    assert_eq!(app.wb.sheet(0).value(8, 0), Value::Text("KEEP_ME".into()));
    assert_incremental_matches_clean_full_recalc(&app.wb, "Tab0:after_m1_find_replace");

    // 4. M3a CellTransferPolicy: PasteAll, PasteValues, Fill, and TableAutoExpand (FillMissingOnly)
    // 4a. PasteAll from A7:C7 -> A11:C11 (copies value, translated formula, style, note)
    app.sel = (6, 0);
    app.sel_end = (6, 2);
    app.clip_copy(false, &ctx);
    app.sel = (10, 0);
    app.sel_end = (10, 0);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheet(0).value(10, 0), Value::Text("TAG_NEW_A".into()));
    assert_eq!(app.wb.sheet(0).formula_of(10, 2), Some("=B11+10"));
    assert_eq!(app.wb.sheet(0).value(10, 2), Value::Number(135.0));
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(10, 0)));

    // 4b. PasteValues from A7:C7 -> A12:C12 (flattens formula to plain 135.0, preserves default style)
    app.sel = (11, 0);
    app.sel_end = (11, 0);
    app.clip_paste(true, None);
    assert_eq!(app.wb.sheet(0).formula_of(11, 2), None);
    assert_eq!(app.wb.sheet(0).value(11, 2), Value::Number(135.0));
    assert_eq!(app.wb.sheet(0).style_of(11, 2), 0);

    // 4c. Fill down B11:C11 -> B13:C13 (translates formula =B11+10 -> =B13+10 and copies style)
    app.sel = (10, 1);
    app.sel_end = (12, 2);
    app.fill_down();
    assert_eq!(app.wb.sheet(0).formula_of(12, 2), Some("=B13+10"));
    assert_eq!(app.wb.sheet(0).value(12, 2), Value::Number(135.0));
    assert_eq!(
        app.wb.sheet(0).style_of(12, 2),
        app.wb.sheet(0).style_of(10, 2)
    );

    // 4d. TableAutoExpand (FillMissingOnly) by entering SKU_NEW_3 into A4 (row 3, col 0)
    let indep_style_before = app.wb.sheet(0).style_of(3, 2);
    app.sel = (3, 0);
    app.sel_end = app.sel;
    app.begin_edit(Some("SKU_NEW_3".into()));
    assert!(app.commit_edit(None), "table expand failed: {}", app.status);
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.tables[0].range, (0, 0, 3, 2), "Orders table must expand to row 3");
        assert_eq!(sh.formula_of(3, 2), Some("=B4*2"), "calculated column filled");
        assert_eq!(
            sh.style_of(3, 2),
            indep_style_before,
            "FillMissingOnly must preserve existing explicit style on C4"
        );
        assert_eq!(
            dv::find(&sh.dv, 3, 1).map(|d| d.f1.as_str()),
            Some(r#""30,60,90""#),
            "FillMissingOnly must preserve independent DV on B4"
        );
        assert_eq!(
            dv::find(&sh.dv, 3, 2).map(|d| d.f2.as_str()),
            Some("1000"),
            "FillMissingOnly must fill missing table DV gap on C4"
        );
    }
    // Verify B4's preserved independent DV actively rejects out-of-list value "999", then accepts "30"!
    app.sel = (3, 1);
    app.sel_end = app.sel;
    app.begin_edit(Some("999".into()));
    assert!(!app.commit_edit(None), "independent List DV must reject 999");
    app.editing = None;
    app.begin_edit(Some("30".into()));
    assert!(app.commit_edit(None), "independent List DV must accept 30: {}", app.status);
    assert_eq!(app.wb.sheet(0).value(3, 2), Value::Number(60.0));
    assert_eq!(app.wb.sheet(1).value(0, 1), Value::Number(120.0)); // 20 + 40 + 60
    assert_incremental_matches_clean_full_recalc(&app.wb, "Tab0:after_m3a_transfer_and_expand");

    // 5. M3b AI Batch Write through unified `tx_exec` (value + formula + pure-style cell!)
    let undo_before_ai = app.undo.depth().0;
    let ai_tc = ToolCallSpec {
        name: "set_cells".into(),
        arguments: json!({
            "edits": [
                {"cell": "E1", "value": 40, "bold": true, "fill_hex": "#E0F2F1", "format": "0.00"},
                {"cell": "E2", "formula": "=E1*3+Sales!B2", "bold": true, "fill_hex": "#E0F2F1", "format": "0.00"},
                {"cell": "F1", "bold": true, "fill_hex": "#FFF9C4"}
            ]
        }),
    };
    let touched = app.apply_ai_write_tool_for_test(&ai_tc, true).unwrap();
    assert_eq!(
        touched,
        vec![(0, 0, 4), (0, 1, 4)],
        "pure-style cell F1 must be excluded from recalc seeds"
    );
    app.fast_recalc_cells(&touched);
    wait_recalc(&mut app);
    assert_eq!(app.undo.depth().0, undo_before_ai + 1, "AI batch must be 1 undo step");
    assert_eq!(app.wb.sheet(0).value(0, 4), Value::Number(40.0));
    assert_eq!(app.wb.sheet(0).value(1, 4), Value::Number(130.0)); // 40*3 + 10
    let f1_st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 5));
    assert!(f1_st.bold && f1_st.fill == Some([0xFF, 0xF9, 0xC4]));
    assert_incremental_matches_clean_full_recalc(&app.wb, "Tab0:after_m3b_ai_batch");

    // Snapshot Tab 0 DocSession state BEFORE multi-tab switching (M2-1 zero cross-talk check!)
    app.doc.view.extra_sel = vec![(1, 0, 1, 1)];
    let tab0_uid = app.doc_uid;
    let tab0_sheet_idx = app.sheet_idx;
    let tab0_sel = app.sel;
    let tab0_sel_end = app.sel_end;
    let tab0_doc_gen = app.doc_gen;
    let tab0_undo = app.undo.depth();
    let tab0_extra_sel = app.doc.view.extra_sel.clone();
    let tab0_s1_wb = app.wb.clone();

    // 6. M2-1 Multi-Tab Switching Zero Cross-Talk + Real BIFF8 `.xls` Save/Reopen Roundtrip!
    app.open_in_new_tab(s0_xls_path.clone());
    wait_open(&mut app);
    assert_ne!(app.doc_uid, tab0_uid, "Tab 1 must have distinct doc_uid");
    assert_eq!(app.wb.sheet(0).name, "Budget");
    assert_eq!(app.undo.depth(), (0, 0), "Tab 1 must start with clean undo stack");
    assert_incremental_matches_clean_full_recalc(&app.wb, "Tab1:XLS_S0");
    let tab1_s0_wb = app.wb.clone();

    // Edit Tab 1 (XLS): cell edit + M1-1 replace_all + M3a paste/fill + M3b AI set_cells
    app.sel = (1, 1);
    app.sel_end = app.sel;
    app.begin_edit(Some("150".into()));
    assert!(app.commit_edit(None));

    app.find.find = "FIN_OLD".into();
    app.find.replace = "FIN_NEW".into();
    app.replace_all();
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("FIN_NEW_1".into()));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("FIN_NEW_2".into()));

    app.sel = (1, 1);
    app.sel_end = (1, 3);
    app.clip_copy(false, &ctx);
    app.sel = (3, 1);
    app.sel_end = (3, 1);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheet(0).formula_of(3, 3), Some("=B4+C4"));
    assert_eq!(app.wb.sheet(0).value(3, 3), Value::Number(330.0));

    let xls_ai = ToolCallSpec {
        name: "set_cells".into(),
        arguments: json!({
            "edits": [
                {"cell": "E2", "formula": "=D2*2", "bold": true},
                {"cell": "E3", "value": 99, "fill_hex": "#FFF9C4"}
            ]
        }),
    };
    let xls_touched = app.apply_ai_write_tool_for_test(&xls_ai, true).unwrap();
    app.fast_recalc_cells(&xls_touched);
    wait_recalc(&mut app);
    assert_eq!(app.wb.sheet(0).value(1, 4), Value::Number(660.0));
    assert_incremental_matches_clean_full_recalc(&app.wb, "Tab1:XLS_S1");
    let tab1_s1_wb = app.wb.clone();

    // Save Tab 1 to BIFF8 `.xls` via real SheetApp save pipeline and reopen in a fresh SheetApp!
    let s1_xls_path = env.path("s1_budget_saved.xls");
    save_via_app(&mut app, &env, &s1_xls_path);
    let reopened_xls = open_fresh_app(&ctx, &s1_xls_path);
    assert_wb_semantic_eq(&tab1_s1_wb, &reopened_xls.wb, "Tab1:XLS_S1_reopened");
    assert_incremental_matches_clean_full_recalc(&reopened_xls.wb, "Tab1:XLS_S1_reopened_recalc");

    // Undo Tab 1 to S0_xls and Redo to S1_xls
    let tab1_steps = app.undo.depth().0;
    assert!(tab1_steps >= 4);
    for _ in 0..tab1_steps {
        assert!(app.apply_undo(false), "Tab1 undo failed: {}", app.status);
    }
    wait_recalc(&mut app);
    assert_wb_semantic_eq(&tab1_s0_wb, &app.wb, "Tab1:XLS_S2==S0");
    for _ in 0..tab1_steps {
        assert!(app.apply_undo(true), "Tab1 redo failed: {}", app.status);
    }
    wait_recalc(&mut app);
    assert_wb_semantic_eq(&tab1_s1_wb, &app.wb, "Tab1:XLS_S3==S1");

    // Switch back to Tab 0 -> HARD ZERO CROSS-TALK ASSERTION (M2-1 DocSession isolation)!
    app.switch_tab(0);
    assert_eq!(app.doc_uid, tab0_uid, "Tab 0 uid must be restored");
    assert_eq!(app.sheet_idx, tab0_sheet_idx, "Tab 0 active sheet must be untouched");
    assert_eq!(app.sel, tab0_sel, "Tab 0 selection must be untouched by Tab 1");
    assert_eq!(app.sel_end, tab0_sel_end, "Tab 0 sel_end must be untouched by Tab 1");
    assert_eq!(app.doc_gen, tab0_doc_gen, "Tab 0 doc_gen must not be bumped by Tab 1");
    assert_eq!(app.undo.depth(), tab0_undo, "Tab 0 undo depth must be untouched by Tab 1");
    assert_eq!(
        app.doc.view.extra_sel, tab0_extra_sel,
        "Tab 0 DocViewState extra_sel must be isolated from Tab 1"
    );
    assert_wb_semantic_eq(&tab0_s1_wb, &app.wb, "Tab0:zero_crosstalk_after_tab1");
    assert_incremental_matches_clean_full_recalc(&app.wb, "Tab0:S1_after_tab_switch");

    // 7. Save Tab 0 S1 to XLSX via real SheetApp save pipeline & reopen in fresh SheetApp
    let s1_xlsx_path = env.path("s1_sales_saved.xlsx");
    save_via_app(&mut app, &env, &s1_xlsx_path);
    let reopened_s1 = open_fresh_app(&ctx, &s1_xlsx_path);
    assert_wb_semantic_eq(&tab0_s1_wb, &reopened_s1.wb, "Tab0:XLSX_S1_reopened");
    assert_incremental_matches_clean_full_recalc(&reopened_s1.wb, "Tab0:XLSX_S1_reopened_recalc");

    // 8. Stepwise Undo Tab 0 all the way back to S2 (== S0)
    let tab0_steps = app.undo.depth().0;
    assert!(tab0_steps >= 8, "expected full M1+M3 history, got {tab0_steps}");
    for step in 0..tab0_steps {
        assert!(
            app.apply_undo(false),
            "Tab0 undo step {step} failed: {}",
            app.status
        );
        wait_recalc(&mut app);
        assert_incremental_matches_clean_full_recalc(&app.wb, &format!("Tab0:undo_{step}"));
    }
    assert_eq!(app.undo.depth(), (0, tab0_steps));
    assert_wb_semantic_eq(&s0_wb, &app.wb, "Tab0:S2==S0_in_memory");
    let s2_xlsx_path = env.path("s2_sales_undo.xlsx");
    save_via_app(&mut app, &env, &s2_xlsx_path);
    let reopened_s2 = open_fresh_app(&ctx, &s2_xlsx_path);
    assert_wb_semantic_eq(&s0_wb, &reopened_s2.wb, "Tab0:S2_reopened==S0");
    assert_incremental_matches_clean_full_recalc(&reopened_s2.wb, "Tab0:S2_reopened_recalc");

    // 9. Stepwise Redo Tab 0 all the way forward to S3 (== S1)
    for step in 0..tab0_steps {
        assert!(
            app.apply_undo(true),
            "Tab0 redo step {step} failed: {}",
            app.status
        );
        wait_recalc(&mut app);
        assert_incremental_matches_clean_full_recalc(&app.wb, &format!("Tab0:redo_{step}"));
    }
    assert_eq!(app.undo.depth(), (tab0_steps, 0));
    assert_wb_semantic_eq(&tab0_s1_wb, &app.wb, "Tab0:S3==S1_in_memory");
    let s3_xlsx_path = env.path("s3_sales_redo.xlsx");
    save_via_app(&mut app, &env, &s3_xlsx_path);
    let reopened_s3 = open_fresh_app(&ctx, &s3_xlsx_path);
    assert_wb_semantic_eq(&tab0_s1_wb, &reopened_s3.wb, "Tab0:S3_reopened==S1");
    assert_incremental_matches_clean_full_recalc(&reopened_s3.wb, "Tab0:S3_reopened_recalc");
}

// ============================================================================
// Test 2: App Multi-Role Collaboration (Online / Late Join / Reconnect)
//         + M3c Old-Generation Protocol Rejection Closure
// ============================================================================

#[test]
fn m4_e2e_collab_five_roles_convergence_and_m3c_protocol_generation_rejection() {
    let env = TestEnv::new("m4-e2e-collab-5roles-m3c");
    clear_test_clipboard();
    let ctx = egui::Context::default();

    let build_room_base = || {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Shared".into();
        wb.sheets.push(Sheet::new("Rollup"));
        let bold = wb.styles.intern(CellStyle {
            bold: true,
            ..wb.styles.get(0).clone()
        });
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, txt("Item"));
            sh.set(0, 1, txt("Qty"));
            sh.set(0, 2, txt("Total"));
            sh.set_style(0, 0, bold);
            sh.set(1, 0, txt("Alpha"));
            sh.set(1, 1, num(10.0));
            sh.set(1, 2, fml("=B2*5"));
            sh.set(2, 0, txt("Beta"));
            sh.set(2, 1, num(20.0));
            sh.set(2, 2, fml("=B3*5"));
        }
        {
            let sh = &mut wb.sheets[1];
            sh.set(0, 0, txt("AllTotal"));
            sh.set(0, 1, fml("=SUM(Shared!C2:C3)"));
        }
        recalc_all_force(&mut wb);
        wb
    };

    // 1. Start live Gen 3 Host (site 1)
    let mut host = SheetApp::new_with_context(&ctx, None);
    host.wb = build_room_base();
    host.wb.path = Some(env.path("host.xlsx"));
    let (host_net, port) = crate::net::host_for_test(1, "Host", "shared-doc", "room-pw");
    let mut host_peer = Peer::new(1);
    host_peer.seed_workbook(&host.wb);
    host_net.seed_snapshot(
        &host_peer,
        &host.wb,
        Cursor {
            site: 1,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.doc.collab.peer = Some(host_peer);
    host.net = Some(host_net);
    host.undo.begin_host_history(1);

    let addr = format!("127.0.0.1:{port}");
    let join_member = |site: u32, name: &str, file: &str| {
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb = build_room_base();
        app.wb.path = Some(env.path(file));
        app.net = Some(
            crate::net::join(site, name.into(), "shared-doc".into(), &addr, "room-pw".into())
                .unwrap(),
        );
        app.doc.collab.peer = Some(Peer::new(site));
        app.undo.set_site(site);
        app
    };

    // Join Initiator (site 2), OnlinePeer (site 3), ReconnectedPeer (site 4)
    let mut initiator = join_member(2, "Initiator", "initiator.xlsx");
    let mut online_peer = join_member(3, "OnlinePeer", "online.xlsx");
    let mut reconnected_peer = join_member(4, "ReconnectedPeer", "reconnect.xlsx");

    poll_many_until(
        &mut [&mut host, &mut initiator, &mut online_peer, &mut reconnected_peer],
        10,
        "initial 4 peers join",
        |apps| {
            apps[1..]
                .iter()
                .all(|g| g.doc.collab.joined_doc && !g.doc.collab.in_snapshot)
        },
    );

    // 2. Initiator commits mixed edit + pure style batch via unified `tx_exec` (M3b)
    let green_style = CellStyle {
        bold: true,
        fill: Some([220, 245, 220]),
        format: "#,##0.00".into(),
        ..initiator.wb.styles.get(0).clone()
    };
    let green_sid = initiator.wb.styles.intern(green_style.clone());
    initiator
        .execute_cell_batch_tx_opts(
            CellBatchIntent {
                sheet: 0,
                writes: vec![
                    CellWrite::cell_and_style(1, 1, num(30.0), green_sid),
                    CellWrite::style(2, 2, green_sid), // pure style edit!
                ],
            },
            Some("发起端批量编辑".into()),
            (0, 1, 1),
            false,
            true,
        )
        .unwrap();
    poll_many_until(
        &mut [&mut host, &mut initiator, &mut online_peer, &mut reconnected_peer],
        10,
        "initiator mixed + pure style broadcast",
        |apps| {
            apps.iter().all(|a| {
                a.wb.sheet(0).value(1, 1) == Value::Number(30.0)
                    && a.wb.sheet(0).value(1, 2) == Value::Number(150.0)
                    && a.wb.sheet(1).value(0, 1) == Value::Number(250.0)
                    && a.wb.styles.get(a.wb.sheet(0).style_of(2, 2)) == &green_style
            })
        },
    );

    // 3. ReconnectedPeer disconnects mid-session!
    reconnected_peer
        .net
        .as_ref()
        .unwrap()
        .disconnect_socket_for_test();
    poll_many_until(
        &mut [&mut host, &mut reconnected_peer],
        10,
        "reconnected_peer enters room_lost",
        |apps| apps[1].doc.collab.room_lost,
    );

    // While ReconnectedPeer is offline:
    // 3a. Host executes AI `set_cells` through unified `tx_exec` (M3b)
    let ai_tc = ToolCallSpec {
        name: "set_cells".into(),
        arguments: json!({
            "edits": [
                {"cell": "D2", "formula": "=C2+10", "italic": true, "fill_hex": "#FFF3E0"},
                {"cell": "D3", "value": 88, "bold": true}
            ]
        }),
    };
    let ai_touched = host.apply_ai_write_tool_for_test(&ai_tc, true).unwrap();
    host.fast_recalc_cells(&ai_touched);
    wait_recalc(&mut host);

    // 3b. OnlinePeer adds a note and edits B3=40
    online_peer
        .set_comment_cell(0, 2, 0, "Verified by online_peer", Some("OnlinePeer"), false)
        .unwrap();
    online_peer.sel = (2, 1);
    online_peer.sel_end = online_peer.sel;
    online_peer.begin_edit(Some("40".into()));
    assert!(online_peer.commit_edit(None));

    poll_many_until(
        &mut [&mut host, &mut initiator, &mut online_peer],
        10,
        "online peers converge during disconnect",
        |apps| {
            apps.iter().all(|a| {
                a.wb.sheet(0).value(1, 3) == Value::Number(160.0)
                    && a.wb.sheet(0).value(2, 3) == Value::Number(88.0)
                    && a.wb.sheet(0).value(2, 1) == Value::Number(40.0)
                    && a.wb.sheet(0).value(2, 2) == Value::Number(200.0)
                    && a.wb.sheet(1).value(0, 1) == Value::Number(350.0)
                    && a.wb
                        .sheet(0)
                        .notes
                        .get(&CellRef::new(2, 0))
                        .is_some_and(|n| n.text == "Verified by online_peer")
            })
        },
    );

    // 4. ReconnectedPeer automatically reconnects and receives full resync!
    poll_many_until(
        &mut [&mut host, &mut initiator, &mut online_peer, &mut reconnected_peer],
        10,
        "reconnected_peer reconnects and converges",
        |apps| {
            let r = &apps[3];
            r.doc.collab.joined_doc
                && !r.doc.collab.in_snapshot
                && !r.doc.collab.room_lost
                && r.wb.sheet(0).value(1, 3) == Value::Number(160.0)
                && r.wb.sheet(0).value(2, 3) == Value::Number(88.0)
                && r.wb.sheet(0).value(2, 1) == Value::Number(40.0)
                && r.wb.sheet(1).value(0, 1) == Value::Number(350.0)
                && r.wb
                    .sheet(0)
                    .notes
                    .get(&CellRef::new(2, 0))
                    .is_some_and(|n| n.text == "Verified by online_peer")
        },
    );

    // ReconnectedPeer edits E2 after reconnecting to prove full write participation!
    reconnected_peer.sel = (1, 4);
    reconnected_peer.sel_end = reconnected_peer.sel;
    reconnected_peer.begin_edit(Some("=D2+D3".into()));
    assert!(reconnected_peer.commit_edit(None));

    // 5. LateJoiner (site 5) joins AFTER all edits, styles, notes, AI writes, and reconnect!
    let mut late_joiner = join_member(5, "LateJoiner", "late.xlsx");
    poll_many_until(
        &mut [
            &mut host,
            &mut initiator,
            &mut online_peer,
            &mut reconnected_peer,
            &mut late_joiner,
        ],
        10,
        "all 5 live roles converge after late join",
        |apps| {
            apps.iter().all(|a| {
                (!a.net.as_ref().is_some_and(|n| !n.hosting)
                    || (a.doc.collab.joined_doc && !a.doc.collab.in_snapshot))
                    && a.wb.sheet(0).value(1, 4) == Value::Number(248.0) // 160 + 88
                    && a.wb.sheet(1).value(0, 1) == Value::Number(350.0)
                    && a.wb.styles.get(a.wb.sheet(0).style_of(2, 2)) == &green_style
            })
        },
    );

    // 6. M3c Live TCP Gen 1 Client Rejection against the live Gen 3 Host:
    //    Old client is cleanly rejected with upgrade message while the 5-role room stays healthy!
    {
        use std::io::{BufRead, BufReader, Write};
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut r = BufReader::new(stream);
        let mut ch_line = String::new();
        r.read_line(&mut ch_line).unwrap();
        let Msg::ChallengeSalt {
            nonce,
            salt,
            room_salt,
            protocol_gen,
            min_protocol_gen,
            ..
        } = serde_json::from_str(ch_line.trim()).unwrap()
        else {
            panic!("host must send ChallengeSalt");
        };
        assert_eq!(protocol_gen, PROTOCOL_GEN_CURRENT);
        assert_eq!(min_protocol_gen, PROTOCOL_GEN_MIN_SUPPORTED);
        let rk = sheetcore::wire::RoomKey::derive(
            "room-pw",
            &sheetcore::wire::b64_decode(&room_salt).unwrap(),
        );
        let mut sess = sheetcore::wire::Session::client_side(
            &rk,
            &sheetcore::wire::b64_decode(&salt).unwrap(),
        );
        let old_hello = json!({
            "t": "Hello",
            "site": 99,
            "name": "LegacyGen1Client",
            "doc": "shared-doc",
            "proof": rk.proof(nonce),
            "auth": "legacy-99",
            "protocol_gen": 1,
            "min_protocol_gen": 1,
            "reorder_tx": false
        });
        let mut sealed = sess.seal(&old_hello.to_string());
        sealed.push('\n');
        w.write_all(sealed.as_bytes()).unwrap();
        w.flush().unwrap();
        let mut resp_line = String::new();
        r.read_line(&mut resp_line).unwrap();
        let plain = sess.open(resp_line.trim()).unwrap();
        let resp: Msg = serde_json::from_str(&plain).unwrap();
        assert!(
            matches!(resp, Msg::Denied { ref reason } if sheetcore::sync::is_protocol_upgrade_message(reason)),
            "Gen 3 host must reject Gen 1 client with upgrade message, got {resp:?}"
        );
    }

    // LateJoiner commits one more edit AFTER Gen 1 rejection to prove live room is unaffected!
    late_joiner.sel = (2, 4);
    late_joiner.sel_end = late_joiner.sel;
    late_joiner.begin_edit(Some("=E2*2".into()));
    assert!(late_joiner.commit_edit(None));

    poll_many_until(
        &mut [
            &mut host,
            &mut initiator,
            &mut online_peer,
            &mut reconnected_peer,
            &mut late_joiner,
        ],
        10,
        "all 5 roles converge after late_joiner edit post-Gen1-reject",
        |apps| {
            apps.iter()
                .all(|a| a.wb.sheet(0).value(2, 4) == Value::Number(496.0))
        },
    );

    // Assert ALL 5 live roles have 100% semantically identical workbooks + clean full recalc!
    for (name, peer_app) in [
        ("initiator", &initiator),
        ("online_peer", &online_peer),
        ("reconnected_peer", &reconnected_peer),
        ("late_joiner", &late_joiner),
    ] {
        assert_wb_semantic_eq(&host.wb, &peer_app.wb, &format!("5role:host_vs_{name}"));
        assert_incremental_matches_clean_full_recalc(&peer_app.wb, &format!("5role:recalc_{name}"));
    }
    assert_incremental_matches_clean_full_recalc(&host.wb, "5role:recalc_host");

    // Verify XLSX save & reopen parity between host and late_joiner
    let host_out = env.path("final_host.xlsx");
    let late_out = env.path("final_late.xlsx");
    sheetcore::xlsx::save_atomic(&host_out, &host.wb).unwrap();
    sheetcore::xlsx::save_atomic(&late_out, &late_joiner.wb).unwrap();
    let h_open = open_fresh_app(&ctx, &host_out);
    let l_open = open_fresh_app(&ctx, &late_out);
    assert_wb_semantic_eq(&h_open.wb, &l_open.wb, "5role:reopened_host_vs_late");

    // 7. M3c Client-Side Safe Degradation on Protocol Rejection:
    //    Unsaved local edits + offline rejoin_outbox preserved, stale remote lock cleared,
    //    standalone editing works immediately (including undo/redo & save), auto-update unblocked!
    let mut rejected_client = join_member(6, "RejectedClient", "rejected.xlsx");
    poll_many_until(
        &mut [&mut host, &mut rejected_client],
        10,
        "rejected_client joins before simulated upgrade rejection",
        |apps| apps[1].doc.collab.joined_doc && !apps[1].doc.collab.in_snapshot,
    );
    rejected_client.doc.collab.auto_share = true;
    rejected_client.wb.sheet_mut(0).set(5, 0, txt("本地未保存草稿"));
    rejected_client.wb.dirty = true;
    let offline_op = Op {
        sheet: 0,
        row: 5,
        col: 1,
        value: ValueWire::Number(321.5),
        formula: None,
        ts: 777,
        site: 6,
    };
    rejected_client.doc.collab.rejoin_outbox = Some((rejected_client.doc_uid, vec![offline_op]));
    let _ = rejected_client
        .doc
        .collab
        .locks
        .request(0, 6, 0, 99, "远端同事", 10);
    rejected_client.doc.collab.room_lost = true;

    let negotiated = sheetcore::sync::negotiate_protocol(
        PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED, 5, 4,
    );
    assert_eq!(negotiated, ProtocolNegotiation::RejectedTooOld {
        local_gen: PROTOCOL_GEN_CURRENT, peer_gen: 5, min_required: PROTOCOL_GEN_MIN_SUPPORTED,
    });
    let deny_reason = negotiated.denial_message(ProtocolRole::Guest).unwrap();
    assert!(deny_reason.contains(&format!("第 {} 代", PROTOCOL_GEN_MIN_SUPPORTED)));
    assert!(deny_reason.contains("升级宿主"));
    let other = sheetcore::sync::negotiate_protocol(5, 4, PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED);
    assert_eq!(other, ProtocolNegotiation::RejectedTooOld {
        local_gen: 5, peer_gen: PROTOCOL_GEN_CURRENT, min_required: PROTOCOL_GEN_MIN_SUPPORTED,
    });
    assert!(other.denial_message(ProtocolRole::Host).unwrap().contains("升级宿主"));
    assert!(!sheetcore::sync::negotiate_protocol(
        PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED,
        PROTOCOL_GEN_MIN_SUPPORTED, PROTOCOL_GEN_MIN_SUPPORTED - 1,
    ).is_rejected());
    rejected_client
        .net
        .as_ref()
        .unwrap()
        .inject_event_for_test(crate::net::NetEvent::Denied(deny_reason));
    tick_ui_frame(&mut rejected_client);

    // Safe degradation hard assertions
    assert!(rejected_client.net.is_none(), "incompatible net handle must detach");
    assert!(!rejected_client.doc.collab.room_lost);
    assert!(!rejected_client.doc.collab.auto_share);
    assert!(
        rejected_client.doc.collab.locks.is_empty(),
        "stale remote locks must clear on rejection"
    );
    assert_eq!(
        rejected_client.wb.sheet(0).value(5, 0),
        Value::Text("本地未保存草稿".into()),
        "local unsaved edits must remain intact"
    );
    assert!(rejected_client.wb.dirty);
    assert_eq!(
        rejected_client
            .doc
            .collab
            .rejoin_outbox
            .as_ref()
            .map(|(_, ops)| ops.len()),
        Some(1),
        "offline rejoin_outbox must not be dropped"
    );
    let notice = rejected_client
        .doc
        .load
        .notice
        .as_ref()
        .expect("rejection must surface upgrade NoticeBanner");
    assert_eq!(notice.level, NoticeLevel::Warn);
    assert!(
        notice
            .actions
            .iter()
            .any(|(_, a)| matches!(a, NoticeAction::CheckUpdate)),
        "rejection banner must keep CheckUpdate action available"
    );

    // Standalone editing (on previously remote-locked cell A7!) + undo/redo + save works cleanly
    rejected_client.sel = (6, 0);
    rejected_client.sel_end = rejected_client.sel;
    rejected_client.begin_edit(Some("单机续编成功".into()));
    assert!(rejected_client.commit_edit(None));
    assert_eq!(
        rejected_client.wb.sheet(0).value(6, 0),
        Value::Text("单机续编成功".into())
    );
    assert!(rejected_client.apply_undo(false));
    assert_eq!(rejected_client.wb.sheet(0).value(6, 0), Value::Empty);
    assert!(rejected_client.apply_undo(true));
    assert_eq!(
        rejected_client.wb.sheet(0).value(6, 0),
        Value::Text("单机续编成功".into())
    );
    let rescued_xlsx = env.path("rescued_standalone.xlsx");
    save_via_app(&mut rejected_client, &env, &rescued_xlsx);
    let rescued_reopened = open_fresh_app(&ctx, &rescued_xlsx);
    assert_eq!(
        rescued_reopened.wb.sheet(0).value(5, 0),
        Value::Text("本地未保存草稿".into())
    );
    assert_eq!(
        rescued_reopened.wb.sheet(0).value(6, 0),
        Value::Text("单机续编成功".into())
    );

    // With a version already downloaded, rejection still leaves its update dialog available.
    rejected_client.app.update_ui.installed_ready_version = Some("9.99".into());
    rejected_client.check_update();
    assert!(
        rejected_client.app.update_ui.dialog_open,
        "auto-update dialog must open cleanly after protocol rejection"
    );

    // Cleanly tear down all live sessions
    late_joiner.leave_session();
    reconnected_peer.leave_session();
    online_peer.leave_session();
    initiator.leave_session();
    host.leave_session();
}

#[test]
fn m4_cf_semantic_snapshot_detects_missing_rule_and_normalizes_dxf_indices() {
    let base = build_e2e_xlsx_fixture();
    assert!(!base.sheets[0].cf.blocks.is_empty(), "fixture must include CF rules");

    // (a) Removing or altering CF rules must be caught as a semantic mismatch.
    let mut wiped = base.clone();
    wiped.sheets[0].cf.blocks.clear();
    assert_ne!(
        WorkbookSnap::capture(&base),
        WorkbookSnap::capture(&wiped),
        "wiping all CF rules must fail semantic workbook equality"
    );

    let mut mutated_rule = base.clone();
    mutated_rule.sheets[0].cf.blocks[0].rules[0].priority = 9;
    assert_ne!(
        WorkbookSnap::capture(&base),
        WorkbookSnap::capture(&mutated_rule),
        "mutating CF rule priority must fail semantic workbook equality"
    );

    let mut mutated_dxf = base.clone();
    mutated_dxf.sheets[0].cf.dxfs[0].fill = Some([180, 220, 255]);
    assert_ne!(
        WorkbookSnap::capture(&base),
        WorkbookSnap::capture(&mutated_dxf),
        "mutating resolved CF dxf style content must fail semantic workbook equality"
    );

    // (b) Renumbering equivalent dxf indices (e.g. prepending unused dxfs) must still compare equal.
    let mut renumbered = base.clone();
    let orig_dxf = renumbered.sheets[0].cf.dxfs[0].clone();
    renumbered.sheets[0].cf.dxfs = vec![
        Dxf {
            italic: true,
            ..Dxf::default()
        },
        Dxf {
            color: Some([10, 20, 30]),
            ..Dxf::default()
        },
        orig_dxf,
    ];
    match &mut renumbered.sheets[0].cf.blocks[0].rules[0].kind {
        CfKind::CellIs { dxf, .. } => *dxf = 2,
        other => panic!("expected CellIs CF rule in fixture, got {other:?}"),
    }
    assert_wb_semantic_eq(&base, &renumbered, "renumbered_equivalent_dxf_indices");
}

#[test]
fn m5p3d2_1687_mixed_locked_unlocked_batch_edit_rejected_atomically() {
    use sheetcore::protection::SheetProtection;
    use sheetcore::tx::TxError;

    let _env = TestEnv::new("m5p3d2-1687-mixed-lock-batch");
    clear_test_clipboard();
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let unlocked_sid = app.wb.styles.intern(CellStyle {
        locked: false,
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, txt("UNLOCKED_ORIG"));
        sh.set_style(0, 0, unlocked_sid);
        sh.set(1, 0, txt("LOCKED_ORIG"));
        // Copy source B1:B2 for paste-path check
        sh.set(0, 1, txt("PASTE_1"));
        sh.set(1, 1, txt("PASTE_2"));
        sh.protection = Some(SheetProtection {
            sheet: true,
            ..Default::default()
        });
    }
    app.undo = sheetcore::undo::UndoStack::new();
    app.wb.dirty = false;
    let gen_before = app.doc_gen;

    // 1) Direct execute_cell_batch_edit spanning unlocked A1 + locked A2 -> atomic rejection
    let mixed_intent = CellBatchIntent::new(
        0,
        vec![
            CellWrite::cell(0, 0, txt("MUTATED_UNLOCKED")),
            CellWrite::cell(1, 0, txt("MUTATED_LOCKED")),
        ],
    );
    let err = app
        .execute_cell_batch_edit(mixed_intent, "混合锁批改", (0, 0, 0))
        .expect_err("batch spanning unlocked A1 and locked A2 must be rejected atomically");
    assert_eq!(err, TxError::WriteBlocked);
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        Value::Text("UNLOCKED_ORIG".into()),
        "unlocked A1 must receive zero mutation when sibling A2 is locked"
    );
    assert_eq!(
        app.wb.sheet(0).value(1, 0),
        Value::Text("LOCKED_ORIG".into()),
        "locked A2 must remain unchanged"
    );
    assert_eq!(app.undo.depth(), (0, 0), "rejected batch must not touch undo history");
    assert!(!app.wb.dirty, "rejected batch must not mark workbook dirty");
    assert_eq!(app.doc_gen, gen_before, "rejected batch must not advance doc_gen");

    // 2) Real app-layer paste (Paste Values B1:B2 -> A1:A2 spanning unlocked A1 + locked A2) -> atomic rejection
    app.sel = (0, 1);
    app.sel_end = (1, 1);
    app.clip_copy(false, &ctx);
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clip_paste(true, app.clipboard.clip_stamp.clone());
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        Value::Text("UNLOCKED_ORIG".into()),
        "mixed unlocked+locked paste must not partially mutate unlocked A1"
    );
    assert_eq!(
        app.wb.sheet(0).value(1, 0),
        Value::Text("LOCKED_ORIG".into()),
        "mixed unlocked+locked paste must leave locked A2 intact"
    );
    assert_eq!(app.undo.depth(), (0, 0), "rejected paste must not push undo history");
    assert!(!app.wb.dirty, "rejected paste must not mark workbook dirty");
    assert_eq!(app.doc_gen, gen_before, "rejected paste must not advance doc_gen");

    // 3) Positive control: batch targeting ONLY unlocked A1 succeeds cleanly
    let unlocked_only = CellBatchIntent::new(0, vec![CellWrite::cell(0, 0, txt("ONLY_UNLOCKED"))]);
    assert!(
        app.execute_cell_batch_edit(unlocked_only, "仅解锁格批改", (0, 0, 0))
            .is_ok(),
        "batch targeting only unlocked A1 must succeed"
    );
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("ONLY_UNLOCKED".into()));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("LOCKED_ORIG".into()));
    assert_eq!(app.undo.depth(), (1, 0));
    assert!(app.wb.dirty);
}
