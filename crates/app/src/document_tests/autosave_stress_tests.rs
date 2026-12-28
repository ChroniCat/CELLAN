//! Realistic multi-book, wide styled & 5-tab audited shared autosave stress & invariant tests.
//!
//! Kept in a dedicated test module outside `shared_perf_tests` so the official
//! `scripts/test-shared-performance.ps1` scorecard parser runs only its 4 fixed scorecard tests.
//! All workbooks and loopback rooms live inside `crate::test_env::TestEnv`.

use super::super::*;
use crate::net::Net;
use crate::shared_perf_tests::{book, cursor, draw, nets, process_resources, start, tab_tasks};
use sheetcore::sync::Peer;
use std::time::{Duration, Instant};

#[cfg(windows)]
fn process_io_bytes() -> (u64, u64) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS,
    };
    let mut counters = IO_COUNTERS::default();
    // SAFETY: current process pseudo-handle and writable IO_COUNTERS struct.
    if unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut counters) } == 0 {
        return (0, 0);
    }
    (counters.ReadTransferCount, counters.WriteTransferCount)
}

#[cfg(not(windows))]
fn process_io_bytes() -> (u64, u64) {
    (0, 0)
}

fn tab_doc_uid(app: &SheetApp, index: usize) -> u64 {
    match &app.workspace.tabs[index] {
        TabSlot::Active => app.doc_uid,
        TabSlot::Parked(doc) => doc.core.doc_uid,
    }
}

fn tab_tasks_mut(app: &mut SheetApp, index: usize) -> &mut DocumentTasks {
    match &mut app.workspace.tabs[index] {
        TabSlot::Active => &mut app.tasks,
        TabSlot::Parked(doc) => &mut doc.core.tasks,
    }
}

fn autosave_due_past() -> Instant {
    Instant::now()
        .checked_sub(Duration::from_secs(65))
        .unwrap_or_else(Instant::now)
}

/// Monotonically rewind `last_edit` and `autosave_dirty_since` (never advancing them forward)
/// so adaptive large/shared quiet windows, `max_ms` ceilings, and bounded `bg_recalc` grace
/// all clear deterministically even across repeated loop ticks.
fn rewind_autosave_due(tasks: &mut DocumentTasks, past: Instant) {
    tasks.last_edit = Some(tasks.last_edit.map_or(past, |cur| cur.min(past)));
    tasks.autosave_dirty_since = Some(
        tasks
            .autosave_dirty_since
            .map_or(past, |cur| cur.min(past)),
    );
}

fn tab_audit_state(app: &SheetApp, index: usize) -> &crate::audit_ui::DocAuditState {
    match &app.workspace.tabs[index] {
        TabSlot::Active => &app.doc.audit.audit_state,
        TabSlot::Parked(doc) => &doc.state.audit.audit_state,
    }
}

fn tab_net(app: &SheetApp, index: usize) -> &Net {
    match &app.workspace.tabs[index] {
        TabSlot::Active => app.net.as_ref().unwrap(),
        TabSlot::Parked(doc) => doc.core.net.as_ref().unwrap(),
    }
}

fn percentile_ms(values: &[f64], pct: usize) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[(sorted.len() * pct).div_ceil(100) - 1]
}

fn setting_only(key: &str, default: u32, min: u32, max: u32) -> u32 {
    let value = std::env::var(format!("CELLAN_SHARED_{key}"))
        .map_or(default, |s| s.parse().expect("integer setting"));
    assert!((min..=max).contains(&value));
    value
}

fn make_wide_styled_book(rows: u32) -> sheetcore::Workbook {
    let mut wb = sheetcore::Workbook::new_blank();
    wb.sheets[0].name = "Ledger".into();
    wb.sheets.push(sheetcore::Sheet::new("Summary"));
    wb.sheets.push(sheetcore::Sheet::new("ArchiveData"));

    let header_sid = wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        fill: Some([220, 230, 245]),
        ..Default::default()
    });
    let zebra_sid = wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([246, 248, 252]),
        ..Default::default()
    });
    let currency_sid = wb.styles.intern(sheetcore::style::CellStyle {
        format: "#,##0.00".into(),
        ..Default::default()
    });
    let pct_sid = wb.styles.intern(sheetcore::style::CellStyle {
        format: "0.0%".into(),
        ..Default::default()
    });
    let accent_sid = wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        italic: true,
        fill: Some([255, 244, 214]),
        ..Default::default()
    });

    // Sheet 0: wide 12-column styled sheet with mixed types, formulas, styles, widths, merges & autofilter.
    {
        let sh = wb.sheet_mut(0);
        let headers = [
            "ID", "Region", "Dept", "Qty", "Price", "TaxRate", "Amount", "Status", "Owner",
            "Quarter", "Notes", "Code",
        ];
        sh.row_styles.insert(0, header_sid);
        sh.col_styles.insert(4, currency_sid);
        sh.col_styles.insert(5, pct_sid);
        for (c, title) in headers.iter().enumerate() {
            sh.set(
                0,
                c as u32,
                Cell {
                    value: Value::text(*title),
                    formula: None,
                },
            );
            sh.set_style(0, c as u32, header_sid);
            sh.cols.set(c as u32, 96.0 + (c as f32) * 8.0);
        }

        let regions = ["North", "South", "East", "West"];
        let depts = ["Finance", "Ops", "Sales", "Supply"];
        let owners = ["Alice", "Bob", "Carol", "Dave"];
        for r in 1..=rows {
            let idx = (r as usize) % 4;
            let qty = (r % 50 + 1) as f64;
            let price = 10.0 + (r % 25) as f64;
            let tax = 0.05 + (idx as f64) * 0.01;
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            sh.set(r, 1, Cell { value: Value::text(regions[idx]), formula: None });
            sh.set(r, 2, Cell { value: Value::text(depts[idx]), formula: None });
            sh.set(r, 3, Cell { value: Value::Number(qty), formula: None });
            sh.set(r, 4, Cell { value: Value::Number(price), formula: None });
            sh.set(r, 5, Cell { value: Value::Number(tax), formula: None });
            if r <= 16 {
                let f = format!("=D{}*E{}*(1+F{})", r + 1, r + 1, r + 1);
                sh.set(
                    r,
                    6,
                    Cell {
                        value: Value::Number(qty * price * (1.0 + tax)),
                        formula: Some(f.into()),
                    },
                );
            } else {
                sh.set(
                    r,
                    6,
                    Cell {
                        value: Value::Number(qty * price * (1.0 + tax)),
                        formula: None,
                    },
                );
            }
            sh.set(r, 7, Cell { value: Value::Bool(r % 2 == 0), formula: None });
            sh.set(r, 8, Cell { value: Value::text(owners[idx]), formula: None });
            sh.set(
                r,
                9,
                Cell {
                    value: Value::text(format!("Q{}", (r % 4) + 1)),
                    formula: None,
                },
            );
            sh.set(
                r,
                10,
                Cell {
                    value: Value::text(format!("Memo-{r}")),
                    formula: None,
                },
            );
            sh.set(
                r,
                11,
                Cell {
                    value: Value::text(format!("C{:05}", r)),
                    formula: None,
                },
            );
            if r % 2 == 0 {
                sh.set_style(r, 1, zebra_sid);
                sh.set_style(r, 6, currency_sid);
            }
            if r <= 4 {
                sh.set_style(r, 0, accent_sid);
            }
        }
        sh.merges.push((0, 10, 0, 11));
        sh.merges.push((1, 10, 1, 11));
        sh.filter = Some(sheetcore::sort_filter::Filter {
            range: (0, 0, rows, 9),
            ..Default::default()
        });
    }

    // Sheet 1: cross-sheet formula summary sheet.
    {
        let sh = wb.sheet_mut(1);
        sh.set(0, 0, Cell { value: Value::text("Metric"), formula: None });
        sh.set(0, 1, Cell { value: Value::text("Value"), formula: None });
        sh.set_style(0, 0, header_sid);
        sh.set_style(0, 1, header_sid);
        sh.cols.set(0, 160.0);
        sh.cols.set(1, 130.0);
        for (r, (label, formula)) in [
            ("HostRowAmount", "=Ledger!G2"),
            ("GuestRowAmount", "=Ledger!G3"),
            ("TopFourTotal", "=SUM(Ledger!G2:G5)"),
            ("EditableQtySum", "=Ledger!D2+Ledger!D3"),
        ]
        .into_iter()
        .enumerate()
        {
            let row = (r + 1) as u32;
            sh.set(row, 0, Cell { value: Value::text(label), formula: None });
            sh.set(
                row,
                1,
                Cell {
                    value: Value::Number(0.0),
                    formula: Some(formula.into()),
                },
            );
        }
    }

    // Sheet 2: untouched large data sheet (must stay byte-identical across autosaves of Ledger).
    {
        let sh = wb.sheet_mut(2);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(((r + 1) * 7) as f64), formula: None });
            sh.set(r, 2, Cell { value: Value::text(format!("Arch-{}", r % 64)), formula: None });
            sh.set(r, 3, Cell { value: Value::Bool(r % 3 == 0), formula: None });
        }
    }

    sheetcore::formula::recalc_all(&mut wb);
    wb
}

fn make_five_tab_book(rows: u32) -> sheetcore::Workbook {
    let mut wb = sheetcore::Workbook::new_blank();
    wb.sheets[0].name = "Main".into();
    wb.sheets.push(sheetcore::Sheet::new("Ref"));
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(3.0), formula: None });
            sh.set(r, 2, Cell { value: Value::text(format!("K{}", r % 32)), formula: None });
            sh.set(r, 3, Cell { value: Value::Number((r % 100) as f64), formula: None });
        }
        for r in 0..2u32 {
            sh.set(
                r,
                1,
                Cell {
                    value: Value::Number(0.0),
                    formula: Some(format!("=A{}*3", r + 1).into()),
                },
            );
        }
    }
    {
        let sh = wb.sheet_mut(1);
        sh.set(0, 0, Cell { value: Value::text("Total"), formula: None });
        sh.set(
            0,
            1,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=Main!B1+Main!B2".into()),
            },
        );
        sh.set(1, 0, Cell { value: Value::Number(99.0), formula: None });
    }
    sheetcore::formula::recalc_all(&mut wb);
    wb
}

fn configure_realistic_prefs(app: &mut SheetApp, host: bool) {
    app.app.autosave = true;
    app.app.prefs.backup_enabled = true;
    app.app.prefs.backup_on_save = true;
    app.app.prefs.backup_interval_secs = 60;
    app.app.prefs.local_history = true;
    app.app.prefs.autorecover = true;
    app.app.prefs.autorecover_secs = 10;
    app.app.my_name = if host { "HostUser".into() } else { "GuestUser".into() };
}

fn paired_disk_apps_from_template(
    env: &crate::test_env::TestEnv,
    contexts: &[egui::Context; 2],
    template_wb: &sheetcore::Workbook,
    prefix: &str,
    count: usize,
) -> ([Box<SheetApp>; 2], Vec<PathBuf>, PathBuf) {
    let mut host = start(&contexts[0]);
    let mut guest = start(&contexts[1]);
    configure_realistic_prefs(&mut host, true);
    configure_realistic_prefs(&mut guest, false);

    let template_path = env.path(&format!("{prefix}-template.xlsx"));
    sheetcore::xlsx::save_atomic(&template_path, template_wb).unwrap();

    let mut paths = Vec::with_capacity(count);
    for idx in 0..count {
        let room_name = format!("{prefix}-{idx}");
        let path = env.path(&format!("{room_name}.xlsx"));
        std::fs::copy(&template_path, &path).unwrap();
        paths.push(path.clone());

        for (site, app) in [(1u32, &mut host), (2u32, &mut guest)] {
            if idx > 0 {
                app.new_document();
            }
            app.wb = sheetcore::xlsx::load(&path).unwrap();
            app.set_deps(sheetcore::formula::deps::Deps::build(&app.wb).into());
            app.doc.collab.peer = Some(Peer::new(site));
            app.undo.set_site(site);
        }

        let (server, port) = net::host_for_test(1, "HostUser", &room_name, "pw");
        let peer = host.doc.collab.peer.as_mut().unwrap();
        peer.seed_workbook(&host.wb);
        server.set_base_hash("base".into());
        server.seed_snapshot(peer, &host.wb, cursor(1, 0));
        server.set_host_file_path(host.wb.path.clone());
        host.net = Some(server);

        let client = net::join_with_base(
            2,
            "GuestUser".into(),
            room_name,
            &format!("127.0.0.1:{port}"),
            "pw".into(),
            "base".into(),
        )
        .unwrap();
        client.enable_fast_snapshot_handoff_with_styles(&guest.wb.styles);
        assert_eq!(host.wb.path, guest.wb.path);
        guest.doc.collab.shared_client_source =
            Some((guest.doc_uid, guest.wb.path.clone().unwrap()));
        guest.net = Some(client);

        let end = Instant::now() + Duration::from_secs(45);
        while !guest.doc.collab.joined_doc || guest.doc.collab.in_snapshot {
            host.poll_net_frame(&contexts[0]);
            guest.poll_net_frame(&contexts[1]);
            assert!(Instant::now() < end, "join timed out for {prefix}-{idx}");
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(guest.doc.collab.snapshot_is_delta);
        assert!(guest.is_delegated_collab_client());
    }
    ([host, guest], paths, template_path)
}

fn write_cell_on_sheet(app: &mut SheetApp, sheet: usize, row: u32, col: u32, cell: Cell) {
    use sheetcore::tx::{CellBatchIntent, CellWrite};
    let intent = CellBatchIntent::new(sheet, vec![CellWrite::cell(row, col, cell)]);
    let result = app
        .execute_cell_batch_edit(intent, "编辑单元格", (sheet, row, col))
        .unwrap();
    assert_ne!(result.entry_id, 0);
}

fn assert_approx(actual: Value, expected: f64, label: &str) {
    match actual {
        Value::Number(v) => assert!(
            (v - expected).abs() < 1e-6,
            "{label}: expected {expected}, got {v}"
        ),
        other => panic!("{label}: expected Number({expected}), got {other:?}"),
    }
}

/// Realistic multi-book, wide styled 3-sheet shared autosave stress & invariant test:
/// - Covers wide 12-column styled `Ledger` (mixed types, formulas, explicit + row/col styles,
///   column widths, merges, autofilter), cross-sheet formula `Summary`, and untouched `ArchiveData`.
/// - Runs continuous interleaved Host + Guest edits (values, formulas, styles, column widths)
///   while real autosaves + BackupCenter + AutoRecover are active.
/// - Asserts 100% Host/Guest/disk convergence, P0-1 fast-path preservation (`used_cell_delta == true`,
///   cleared dirty flags, byte-identical untouched sheet ZIP entry), and P0-2 BackupCenter coalescing
///   + delegated Guest timed-backup/recovery skip.
#[test]
fn wide_styled_multi_sheet_shared_autosave_preserves_fast_path_and_converges() {
    let env = crate::test_env::TestEnv::new("wide-styled-autosave-stress");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let books = setting_only("WIDE_BOOKS", 3, 3, 10) as usize;
    let rows = setting_only("WIDE_ROWS", 3200, 512, 100_000);
    let rounds = setting_only("WIDE_ROUNDS", 8, 4, 200) as usize;

    let template_wb = make_wide_styled_book(rows);
    let contexts = [egui::Context::default(), egui::Context::default()];
    let (mut apps, paths, template_path) =
        paired_disk_apps_from_template(&env, &contexts, &template_wb, "wide", books);
    let orig_sheet3_xml = sheetcore::xlsx::read_part(&template_path, "xl/worksheets/sheet3.xml")
        .expect("template must contain xl/worksheets/sheet3.xml");

    // Track expected per-book live state across all interleaved edit rounds.
    #[derive(Clone, Debug)]
    struct ExpectedWideBook {
        host_qty: f64,
        guest_qty: f64,
        row3_bonus: f64,
        host_bold: bool,
        guest_italic: bool,
        host_fill: Option<[u8; 3]>,
        col2_width: f32,
        col3_width: f32,
    }
    let init_col2_w = book(&apps[0], 0).sheet(0).cols.size(2);
    let init_col3_w = book(&apps[0], 0).sheet(0).cols.size(3);
    let mut expected: Vec<ExpectedWideBook> = (0..books)
        .map(|_| ExpectedWideBook {
            host_qty: 2.0,
            guest_qty: 3.0,
            row3_bonus: 0.0,
            host_bold: false,
            guest_italic: false,
            host_fill: None,
            col2_width: init_col2_w,
            col3_width: init_col3_w,
        })
        .collect();

    let expected_row_amount = |wb: &sheetcore::Workbook, r: u32, qty: f64, bonus: f64| -> f64 {
        let price = match wb.sheet(0).value(r, 4) {
            Value::Number(v) => v,
            other => panic!("unexpected price at row {r}: {other:?}"),
        };
        let tax = match wb.sheet(0).value(r, 5) {
            Value::Number(v) => v,
            other => panic!("unexpected tax at row {r}: {other:?}"),
        };
        qty * price * (1.0 + tax) + bonus
    };
    let check_wide_book = |wb: &sheetcore::Workbook, exp: &ExpectedWideBook| -> bool {
        let s0 = wb.sheet(0);
        let s1 = wb.sheet(1);
        let g2 = expected_row_amount(wb, 1, exp.host_qty, 0.0);
        let g3 = expected_row_amount(wb, 2, exp.guest_qty, 0.0);
        let g4 = expected_row_amount(wb, 3, 4.0, exp.row3_bonus);
        let g5 = expected_row_amount(wb, 4, 5.0, 0.0);
        let approx = |v: Value, want: f64| matches!(v, Value::Number(x) if (x - want).abs() < 1e-6);
        let st_host = wb.styles.get(s0.style_of(1, 1));
        let st_guest = wb.styles.get(s0.style_of(2, 1));
        approx(s0.value(1, 3), exp.host_qty)
            && approx(s0.value(2, 3), exp.guest_qty)
            && approx(s0.value(1, 6), g2)
            && approx(s0.value(2, 6), g3)
            && approx(s0.value(3, 6), g4)
            && approx(s1.value(1, 1), g2)
            && approx(s1.value(2, 1), g3)
            && approx(s1.value(3, 1), g2 + g3 + g4 + g5)
            && approx(s1.value(4, 1), exp.host_qty + exp.guest_qty)
            && st_host.bold == exp.host_bold
            && st_host.fill == exp.host_fill
            && st_guest.italic == exp.guest_italic
            && (s0.cols.size(2) - exp.col2_width).abs() < 1.5
            && (s0.cols.size(3) - exp.col3_width).abs() < 1.5
    };

    let half_rounds = (rounds / 2).max(2).min(rounds.saturating_sub(2).max(2));
    let mut stage_a_checked = false;
    let mut timings = Vec::new();
    let mut host_max_backup_pending = 0usize;
    let mut autosaves_seen_in_flight = 0usize;
    let run_started = Instant::now();
    let cpu_start = crate::slow_frame::cpu_ms();
    let (io_read_start, io_write_start) = process_io_bytes();

    let mut edited = vec![false; books];
    for round in 1..=rounds {
        let include_cell_styles = round > half_rounds;
        // Trigger real background autosaves mid-run so subsequent rounds edit while saves are in flight.
        if round >= 2 {
            let past = autosave_due_past();
            for i in 0..books {
                if book(&apps[0], i).dirty {
                    rewind_autosave_due(tab_tasks_mut(&mut apps[0], i), past);
                }
            }
            apps[0].workspace.autosave_pace = crate::doc_io::save::AutosavePace::default();
            let dt = draw(&mut apps[0], &contexts[0]);
            timings.push(dt);
            if (0..books).any(|i| tab_tasks(&apps[0], i).saving.is_some()) {
                autosaves_seen_in_flight += 1;
            }
        }

        let host_tab = (round - 1) % books;
        let guest_tab = round % books;
        edited[host_tab] = true;
        edited[guest_tab] = true;

        // Host edits: Qty value + formula + column width (+ explicit cell styles in Stage B) on host_tab.
        apps[0].switch_tab(host_tab);
        apps[0].sheet_idx = 0;
        let new_host_qty = 100.0 + (round as f64) * 7.0;
        expected[host_tab].host_qty = new_host_qty;
        write_cell_on_sheet(
            &mut apps[0],
            0,
            1,
            3,
            Cell {
                value: Value::Number(new_host_qty),
                formula: None,
            },
        );
        let new_bonus = (round as f64) * 1.5;
        expected[host_tab].row3_bonus = new_bonus;
        write_cell_on_sheet(
            &mut apps[0],
            0,
            3,
            6,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=D4*E4*(1+F4)+{new_bonus}").into()),
            },
        );
        if include_cell_styles {
            let want_bold = round % 2 == 1;
            let want_fill = [220 + (round as u8 % 5) * 6, 235, 250];
            expected[host_tab].host_bold = want_bold;
            expected[host_tab].host_fill = Some(want_fill);
            apps[0].sel = (1, 1);
            apps[0].sel_end = (1, 1);
            apps[0].apply_style(|st| {
                st.bold = want_bold;
                st.fill = Some(want_fill);
            });
        }
        let new_w2 = 120.0 + (round as f32) * 3.0;
        expected[host_tab].col2_width = new_w2;
        apps[0].apply_col_widths_undoable(vec![(2, new_w2)], "调整列宽".into());

        // Guest edits: Qty value + column width (+ explicit italic style in Stage B) on guest_tab.
        apps[1].switch_tab(guest_tab);
        apps[1].sheet_idx = 0;
        let new_guest_qty = 200.0 + (round as f64) * 9.0;
        expected[guest_tab].guest_qty = new_guest_qty;
        write_cell_on_sheet(
            &mut apps[1],
            0,
            2,
            3,
            Cell {
                value: Value::Number(new_guest_qty),
                formula: None,
            },
        );
        if include_cell_styles {
            let want_italic = round % 2 == 0;
            expected[guest_tab].guest_italic = want_italic;
            apps[1].sel = (2, 1);
            apps[1].sel_end = (2, 1);
            apps[1].apply_style(|st| {
                st.italic = want_italic;
            });
        }
        let new_w3 = 132.0 + (round as f32) * 2.5;
        expected[guest_tab].col3_width = new_w3;
        apps[1].apply_col_widths_undoable(vec![(3, new_w3)], "访客调整列宽".into());

        // Pump UI frames until both Host and Guest converge on all tabs touched so far.
        let conv_start = Instant::now();
        loop {
            for (site, (app, ctx)) in apps.iter_mut().zip(&contexts).enumerate() {
                let dt = draw(app, ctx);
                timings.push(dt);
                if site == 0 {
                    host_max_backup_pending = host_max_backup_pending
                        .max(app.app.backup_center.pending_job_count_for_test());
                } else {
                    for i in 0..books {
                        let gt = tab_tasks(app, i);
                        assert!(
                            gt.saving.is_none() && gt.last_save_ms.is_none(),
                            "delegated guest must never locally autosave tab {i}"
                        );
                    }
                }
            }
            let converged = apps.iter().all(|a| {
                (0..books).all(|i| {
                    // Only enforce strict check on tabs that have received at least one edit.
                    let touched = i <= round || round >= books;
                    !touched || check_wide_book(book(a, i), &expected[i])
                })
            });
            if converged {
                break;
            }
            if conv_start.elapsed() >= Duration::from_secs(20) {
                let mut diag = String::new();
                for (si, a) in apps.iter().enumerate() {
                    for i in 0..books {
                        let touched = i <= round || round >= books;
                        if touched && !check_wide_book(book(a, i), &expected[i]) {
                            let wb = book(a, i);
                            let s0 = wb.sheet(0);
                            let s1 = wb.sheet(1);
                            let st_h = wb.styles.get(s0.style_of(1, 1));
                            let st_g = wb.styles.get(s0.style_of(2, 1));
                            diag.push_str(&format!(
                                "\n  site={si} tab={i} exp={:?} got=(qty_h={:?}, qty_g={:?}, g2={:?}, g3={:?}, g4={:?}, sum_b2={:?}, sum_b3={:?}, sum_b4={:?}, sum_b5={:?}, bold={}, fill={:?}, italic={}, w2={:.2}, w3={:.2})",
                                expected[i],
                                s0.value(1, 3),
                                s0.value(2, 3),
                                s0.value(1, 6),
                                s0.value(2, 6),
                                s0.value(3, 6),
                                s1.value(1, 1),
                                s1.value(2, 1),
                                s1.value(3, 1),
                                s1.value(4, 1),
                                st_h.bold,
                                st_h.fill,
                                st_g.italic,
                                s0.cols.size(2),
                                s0.cols.size(3),
                            ));
                        }
                    }
                }
                panic!("round {round} failed to converge on wide styled books:{diag}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        // At round 1 (first saved checkpoint) and round == half_rounds (second+ checkpoint),
        // drain Host autosaves + Guest Msg::Saved receipts. The first checkpoint initializes
        // Guest `takeover.saved`; subsequent checkpoints must incrementally reuse untouched
        // sheets (`ArchiveData`) with `saved_reuses > 0`, and synced delegated Guest must skip
        // timed BackupCenter & AutoRecover before Stage B adds explicit cell style edits.
        if round == 1 || round == half_rounds {
            let stage_drain = Instant::now();
            let past = autosave_due_past();
            loop {
                let mut pending = 0usize;
                for i in 0..books {
                    let t = tab_tasks(&apps[0], i);
                    assert!(
                        t.autosave_retry_at.is_none(),
                        "wide tab {i} hit autosave_retry_at in stage A round {round}"
                    );
                    if t.saving.is_some() || book(&apps[0], i).dirty {
                        pending += 1;
                        if book(&apps[0], i).dirty && t.saving.is_none() {
                            rewind_autosave_due(tab_tasks_mut(&mut apps[0], i), past);
                        }
                    }
                }
                if pending == 0 {
                    break;
                }
                assert!(
                    stage_drain.elapsed() < Duration::from_secs(90),
                    "{pending} wide tabs failed to drain stage A autosaves at round {round}"
                );
                for (app, ctx) in apps.iter_mut().zip(&contexts) {
                    timings.push(draw(app, ctx));
                }
                host_max_backup_pending = host_max_backup_pending
                    .max(apps[0].app.backup_center.pending_job_count_for_test());
                std::thread::sleep(Duration::from_millis(10));
            }
            let rcpt_start = Instant::now();
            while (0..books).any(|i| book(&apps[1], i).dirty) {
                if rcpt_start.elapsed() >= Duration::from_secs(15) {
                    let dirty_tabs: Vec<(usize, bool, bool)> = (0..books)
                        .map(|i| {
                            let wb = book(&apps[1], i);
                            (i, wb.dirty, tab_tasks(&apps[1], i).saving.is_some())
                        })
                        .collect();
                    panic!("guest remained dirty after stage A round {round} drain: {dirty_tabs:?}");
                }
                for (app, ctx) in apps.iter_mut().zip(&contexts) {
                    timings.push(draw(app, ctx));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if round == half_rounds {
                let stage_a_reuses: usize = (0..books)
                    .map(|i| tab_net(&apps[1], i).takeover.saved_reuses)
                    .sum();
                assert!(
                    stage_a_reuses > 0,
                    "guest incremental remember_saved_inputs must reuse untouched sheets across Msg::Saved"
                );

                // Synced delegated Guest must skip timed BackupCenter & AutoRecover.
                apps[1]
                    .app
                    .backup_center
                    .rewind_timed_tick_for_test(Duration::from_secs(120));
                apps[1].app.recovery_last_tick = Instant::now() - Duration::from_secs(30);
                apps[1].tick_backup_center(&contexts[1]);
                apps[1].tick_recovery(&contexts[1]);
                assert!(
                    !apps[1].app.backup_center.is_busy()
                        && apps[1].app.backup_center.pending_job_count_for_test() == 0,
                    "delegated Guest must not schedule timed local backups for synced shared books"
                );
                for i in 0..books {
                    let g_uid = tab_doc_uid(&apps[1], i);
                    assert!(
                        apps[1]
                            .app
                            .backup_center
                            .last_captured_fp_for_test(g_uid)
                            .is_none(),
                        "delegated Guest tab {i} must have no local timed backup capture"
                    );
                }
                assert!(
                    apps[1].app.recovery_inflight_gen.is_empty()
                        && apps[1].app.recovery_saved_gen.is_empty(),
                    "synced delegated Guest must not schedule or write local AutoRecover drafts"
                );
                stage_a_checked = true;
            }
        }
    }
    assert!(stage_a_checked, "stage A receipt & skip checks must run");

    // Drain all Host autosaves through the normal scheduler.
    let drain_start = Instant::now();
    loop {
        let mut pending = 0usize;
        for i in 0..books {
            let t = tab_tasks(&apps[0], i);
            assert!(
                t.autosave_retry_at.is_none(),
                "wide tab {i} hit autosave_retry_at"
            );
            if t.saving.is_some() || book(&apps[0], i).dirty || (edited[i] && t.last_save_ms.is_none()) {
                pending += 1;
            }
            let gt = tab_tasks(&apps[1], i);
            assert!(gt.saving.is_none() && gt.last_save_ms.is_none());
        }
        if pending == 0 {
            break;
        }
        assert!(
            drain_start.elapsed() < Duration::from_secs(120),
            "{pending} wide tabs failed to drain autosaves"
        );
        for (app, ctx) in apps.iter_mut().zip(&contexts) {
            timings.push(draw(app, ctx));
        }
        host_max_backup_pending =
            host_max_backup_pending.max(apps[0].app.backup_center.pending_job_count_for_test());
        std::thread::sleep(Duration::from_millis(15));
    }
    let drain_ms = drain_start.elapsed().as_millis();

    // P0-2 BackupCenter drain & coalescing verification on Host.
    let bc_drain = Instant::now();
    while apps[0].app.backup_center.is_busy()
        || apps[0].app.backup_center.pending_job_count_for_test() > 0
    {
        assert!(
            bc_drain.elapsed() < Duration::from_secs(60),
            "host BackupCenter failed to drain PostSave jobs"
        );
        apps[0].tick_backup_center(&contexts[0]);
        std::thread::sleep(Duration::from_millis(10));
    }
    let vault = sheetcore::backup::vault::Vault::open(
        crate::backup_center::storage_root().expect("isolated BackupCenter storage_root"),
    )
    .expect("open isolated BackupCenter vault");
    let max_expected_snaps = 3 + 2 * (run_started.elapsed().as_secs() / 55) as usize;
    assert_eq!(edited.iter().filter(|&&v| v).count(), (rounds + 1).min(books));
    let mut host_total_snaps = 0usize;
    for (i, path) in paths.iter().enumerate() {
        let doc_id = sheetcore::backup::vault::doc_id_for_path(path);
        let snaps = vault.list_snapshots(&doc_id).unwrap();
        let post_save = snaps.iter().any(|s| matches!(
            s.trigger, sheetcore::backup::vault::BackupTrigger::PostSave
        ));
        assert_eq!(post_save, edited[i], "PostSave capture for tab {i}");
        assert_eq!(tab_tasks(&apps[0], i).last_save_ms.is_some(), edited[i],
                   "host receipts must correspond to tabs actually edited, tab {i}");
        assert!(
            snaps.len() <= max_expected_snaps,
            "host BackupCenter PostSave must coalesce/throttle across {rounds} rounds on tab {i} (got {} snapshots, cap {max_expected_snaps})",
            snaps.len(),
        );
        host_total_snaps += snaps.len();
    }
    assert!(
        host_max_backup_pending <= books * 2,
        "host BackupCenter PostSave queue must stay coalesced/bounded (observed peak {host_max_backup_pending} for {books} books)"
    );

    // P0-1 fast-path assertions on live Host tabs (all sheet dirty flags cleared + untouched sheet preserved).
    for i in 0..books {
        let wb = book(&apps[0], i);
        assert!(!wb.dirty, "host tab {i} must be clean after drain");
        for (si, sh) in wb.sheets.iter().enumerate() {
            assert!(
                !sh.edited
                    && !sh.styles_dirty
                    && sh.style_edits.is_empty()
                    && sh.cleared.is_empty()
                    && !sh.row_styles_dirty
                    && !sh.col_styles_dirty
                    && !sh.layout_dirty
                    && !sh.merges_dirty
                    && !sh.filter_dirty,
                "host tab {i} sheet {si} leaked dirty flags after autosave"
            );
        }
    }

    // Refresh Guest incremental remember_saved_inputs reuse total.
    let total_guest_reuses: usize = (0..books)
        .map(|i| tab_net(&apps[1], i).takeover.saved_reuses)
        .sum();

    // Shut down loopback sessions before disk reopen & delta fast-path probe.
    for app in apps.iter().rev() {
        for net in nets(app) {
            net.shutdown();
        }
    }

    // Reopen every saved workbook from disk and verify full fidelity + untouched sheet ZIP identity.
    for (i, path) in paths.iter().enumerate() {
        let saved = sheetcore::xlsx::load(path).unwrap();
        assert!(
            check_wide_book(&saved, &expected[i]),
            "reopened wide disk file {i} did not match converged values/formulas/styles/widths"
        );
        assert!(saved.sheet(0).merges.contains(&(0, 10, 0, 11)));
        assert!(saved.sheet(0).merges.contains(&(1, 10, 1, 11)));
        assert_eq!(
            saved.sheet(0).filter.as_ref().map(|f| f.range),
            Some((0, 0, rows, 9)),
            "autofilter must survive wide autosave roundtrip"
        );
        assert_eq!(
            saved.sheet(2).value(rows - 1, 0),
            Value::Number(rows as f64),
            "untouched ArchiveData tail row must survive intact"
        );
        let saved_sheet3_xml = sheetcore::xlsx::read_part(path, "xl/worksheets/sheet3.xml")
            .expect("saved file must retain xl/worksheets/sheet3.xml");
        assert_eq!(
            saved_sheet3_xml, orig_sheet3_xml,
            "untouched ArchiveData sheet XML must remain byte-identical across autosaves of Ledger"
        );
    }

    // Probe live Host tab 0 with a single post-autosave cell edit to prove `clean_shell` and
    // `non_canonical_xfs` survived ALL style/col-width/formula autosaves (`used_cell_delta == true`).
    let mut delta_probe = book(&apps[0], 0).clone();
    delta_probe.sheet_mut(0).set(
        5,
        3,
        Cell {
            value: Value::Number(9876.0),
            formula: None,
        },
    );
    let probe_rcpt = sheetcore::xlsx::save_atomic_with_receipt(&paths[0], &delta_probe).unwrap();
    assert!(
        probe_rcpt.used_cell_delta,
        "subsequent single-cell edit after style/layout/formula autosaves must retain used_cell_delta fast path"
    );

    let p95 = percentile_ms(&timings, 95);
    let peak = timings.iter().copied().fold(0.0f64, f64::max);
    let gt50 = timings.iter().filter(|&&ms| ms > 50.0).count();
    let cpu_ms = crate::slow_frame::cpu_ms().saturating_sub(cpu_start);
    let (io_read_end, io_write_end) = process_io_bytes();
    let read_mib = io_read_end.saturating_sub(io_read_start) as f64 / (1024.0 * 1024.0);
    let write_mib = io_write_end.saturating_sub(io_write_start) as f64 / (1024.0 * 1024.0);
    println!(
        "WIDE_AUTOSAVE_METRICS books={books} rows={rows} rounds={rounds} in_flight_overlaps={autosaves_seen_in_flight} frames={} p95_ms={p95:.2} peak_ms={peak:.2} gt50={gt50} drain_ms={drain_ms} process_cpu_ms={cpu_ms} read_mib={read_mib:.2} write_mib={write_mib:.2} host_backup_peak_pending={host_max_backup_pending} host_backup_snaps={host_total_snaps} guest_saved_reuses={total_guest_reuses} delta_alive=true",
        timings.len(),
    );
}

/// 5 shared workbooks with continuous edits across active & parked tabs + audit mode enabled:
/// - Verifies fair multi-tab autosave persistence (zero parked-tab starvation, zero retry failures).
/// - Verifies Host async `AuditSync` + Guest bounded verifier converge cleanly across active & parked
///   tabs without thread storms, while still rejecting tampered `AuditSync` payloads.
/// - Verifies Guest incremental `remember_saved_inputs` stays consistent across all 5 tabs.
#[test]
fn five_shared_tabs_continuous_edits_fair_autosave_drain_and_audit_mode() {
    let env = crate::test_env::TestEnv::new("five-tabs-fair-autosave-audit");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let books = setting_only("FIVE_BOOKS", 5, 5, 10) as usize;
    let rows = setting_only("FIVE_ROWS", 4096, 1024, 100_000);
    let rounds = setting_only("FIVE_ROUNDS", 10, 6, 200) as usize;

    let template_wb = make_five_tab_book(rows);
    let contexts = [egui::Context::default(), egui::Context::default()];
    let (mut apps, paths, _) =
        paired_disk_apps_from_template(&env, &contexts, &template_wb, "five", books);

    // Enable Edit Audit on active tab 0 (normal) and parked tab 2 (strict) on Host.
    let audited_tabs = [0usize, 2usize];
    apps[0].switch_tab(2);
    apps[0].opt_in_audit_for_current_workbook(true);
    apps[0].switch_tab(0);
    apps[0].opt_in_audit_for_current_workbook(false);

    let mut expected = vec![[1.0f64, 2.0f64]; books];
    let check_five_book = |wb: &sheetcore::Workbook, want: [f64; 2]| -> bool {
        let s0 = wb.sheet(0);
        let s1 = wb.sheet(1);
        s0.value(0, 0) == Value::Number(want[0])
            && s0.value(1, 0) == Value::Number(want[1])
            && s0.value(0, 1) == Value::Number(want[0] * 3.0)
            && s0.value(1, 1) == Value::Number(want[1] * 3.0)
            && s1.value(0, 1) == Value::Number((want[0] + want[1]) * 3.0)
            && s0.value(rows - 1, 0) == Value::Number(rows as f64)
    };

    // Seed an initial edit on every tab so all 5 start dirty.
    for i in 0..books {
        apps[0].switch_tab(i);
        let v = 50.0 + i as f64;
        expected[i][0] = v;
        write_cell_on_sheet(
            &mut apps[0],
            0,
            0,
            0,
            Cell {
                value: Value::Number(v),
                formula: None,
            },
        );
    }
    apps[0].switch_tab(0);

    let threads_before = process_resources().map(|r| r.threads).unwrap_or(0);
    let mut peak_threads = threads_before;
    let mut timings = Vec::new();
    let cpu_start = crate::slow_frame::cpu_ms();
    let (io_read_start, io_write_start) = process_io_bytes();

    // Keep Host active on tab 0 editing continuously while Guest edits parked tabs 1..books
    // (and Host periodically edits parked tabs too), with autosaves firing mid-burst.
    for round in 1..=rounds {
        if round % 2 == 0 {
            let past = autosave_due_past();
            for i in 0..books {
                if book(&apps[0], i).dirty {
                    rewind_autosave_due(tab_tasks_mut(&mut apps[0], i), past);
                }
            }
            apps[0].workspace.autosave_pace = crate::doc_io::save::AutosavePace::default();
            timings.push(draw(&mut apps[0], &contexts[0]));
        }
        // At mid-run, let the audited tabs complete at least one real autosave commit so
        // subsequent rounds + final drain exercise multi-commit audit chaining (head_seq >= 2)
        // and Host/Guest AuditSync burst coalescing.
        if round == rounds / 2 {
            let mid_start = Instant::now();
            let past = autosave_due_past();
            while audited_tabs
                .iter()
                .any(|&ti| book(&apps[0], ti).audit.log.is_none())
            {
                for &ti in &audited_tabs {
                    if book(&apps[0], ti).dirty {
                        rewind_autosave_due(tab_tasks_mut(&mut apps[0], ti), past);
                    }
                }
                for (app, ctx) in apps.iter_mut().zip(&contexts) {
                    timings.push(draw(app, ctx));
                }
                assert!(
                    mid_start.elapsed() < Duration::from_secs(30),
                    "mid-run audit checkpoint timed out"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        // Host continuously edits active tab 0 (and every 3rd round also edits a parked tab).
        let host_tab = if round % 3 == 0 { round % books } else { 0 };
        apps[0].switch_tab(host_tab);
        let hv = 1000.0 + (round * 10 + host_tab) as f64;
        expected[host_tab][0] = hv;
        write_cell_on_sheet(
            &mut apps[0],
            0,
            0,
            0,
            Cell {
                value: Value::Number(hv),
                formula: None,
            },
        );
        if host_tab != 0 {
            apps[0].switch_tab(0);
        }

        // Guest cycles across all 5 tabs (mostly parked on Host!).
        let guest_tab = round % books;
        apps[1].switch_tab(guest_tab);
        let gv = 2000.0 + (round * 10 + guest_tab) as f64;
        expected[guest_tab][1] = gv;
        write_cell_on_sheet(
            &mut apps[1],
            0,
            1,
            0,
            Cell {
                value: Value::Number(gv),
                formula: None,
            },
        );

        let conv_start = Instant::now();
        loop {
            for (app, ctx) in apps.iter_mut().zip(&contexts) {
                timings.push(draw(app, ctx));
            }
            if apps
                .iter()
                .all(|a| (0..books).all(|i| check_five_book(book(a, i), expected[i])))
            {
                break;
            }
            assert!(
                conv_start.elapsed() < Duration::from_secs(20),
                "five-tab round {round} failed to converge"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Ok(r) = process_resources() {
            peak_threads = peak_threads.max(r.threads);
        }
    }

    // Drain all 5 tabs on Host fairly (no parked tab starved, zero autosave retries).
    let drain_start = Instant::now();
    let mut tab_saved_at_ms = vec![None::<u128>; books];
    loop {
        let mut pending = 0usize;
        for i in 0..books {
            let t = tab_tasks(&apps[0], i);
            assert!(
                t.autosave_retry_at.is_none(),
                "five-tab {i} hit autosave_retry_at"
            );
            let done = t.saving.is_none() && !book(&apps[0], i).dirty && t.last_save_ms.is_some();
            if done {
                tab_saved_at_ms[i].get_or_insert_with(|| drain_start.elapsed().as_millis());
            } else {
                pending += 1;
            }
            let gt = tab_tasks(&apps[1], i);
            assert!(gt.saving.is_none() && gt.last_save_ms.is_none());
        }
        if pending == 0 {
            break;
        }
        assert!(
            drain_start.elapsed() < Duration::from_secs(120),
            "{pending} of {books} tabs starved/pending during drain (saved_at={tab_saved_at_ms:?})"
        );
        for (app, ctx) in apps.iter_mut().zip(&contexts) {
            timings.push(draw(app, ctx));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let drain_ms = drain_start.elapsed().as_millis();

    // Drain Guest Msg::Saved receipts AND async AuditSync verifications across active + parked tabs.
    let sync_start = Instant::now();
    loop {
        let all_clean = (0..books).all(|i| !book(&apps[1], i).dirty);
        let audits_converged = audited_tabs.iter().all(|&ti| {
            let h_log = book(&apps[0], ti).audit.log.as_ref();
            let g_log = book(&apps[1], ti).audit.log.as_ref();
            let g_tasks = tab_tasks(&apps[1], ti);
            let g_ver = tab_audit_state(&apps[1], ti).verification.as_ref();
            match (h_log, g_log, g_ver) {
                (Some(hl), Some(gl), Some(gv)) => {
                    hl.head_seq() >= 2
                        && gl.doc_id == hl.doc_id
                        && gl.head_seq() == hl.head_seq()
                        && gv.severity != sheetcore::audit::AuditSeverity::Tampered
                        && gv.issues.iter().all(|iss| {
                            iss.kind == sheetcore::audit::AuditIssueKind::UnattestedCollabEdits
                        })
                        && g_tasks.audit_sync_rx.is_none()
                        && !tab_audit_state(&apps[1], ti)
                            .audit_sync_verifier
                            .has_pending()
                }
                _ => false,
            }
        });
        if all_clean && audits_converged {
            break;
        }
        if sync_start.elapsed() >= Duration::from_secs(20) {
            let mut diag = String::new();
            for i in 0..books {
                let h_seq = book(&apps[0], i).audit.log.as_ref().map(|l| l.head_seq());
                let g_seq = book(&apps[1], i).audit.log.as_ref().map(|l| l.head_seq());
                let g_ver = tab_audit_state(&apps[1], i)
                    .verification
                    .as_ref()
                    .map(|v| (v.severity, v.issues.len()));
                let g_rx = tab_tasks(&apps[1], i).audit_sync_rx.is_some();
                let g_pend = tab_audit_state(&apps[1], i)
                    .audit_sync_verifier
                    .has_pending();
                diag.push_str(&format!(
                    "\n  tab={i} g_dirty={} h_seq={h_seq:?} g_seq={g_seq:?} g_ver={g_ver:?} g_rx={g_rx} g_pend={g_pend}",
                    book(&apps[1], i).dirty
                ));
            }
            panic!("guest failed to drain Msg::Saved or AuditSync across 5 tabs:{diag}");
        }
        for (app, ctx) in apps.iter_mut().zip(&contexts) {
            timings.push(draw(app, ctx));
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // Verify Guest saved-input snapshot consistency across all 5 tabs.
    for i in 0..books {
        let g_wb = book(&apps[1], i);
        let saved = &tab_net(&apps[1], i).takeover.saved;
        assert_eq!(
            saved.len(),
            g_wb.sheets.len(),
            "guest takeover.saved sheet count mismatch on tab {i}"
        );
        for (si, sh) in g_wb.sheets.iter().enumerate() {
            assert_eq!(saved[si].identity, sh.identity);
            assert_eq!(saved[si].cell_version(), sh.cell_version());
        }
    }

    // Verify tamper detection still works on Guest audited tab 0 after burst coalescing.
    apps[1].switch_tab(0);
    let valid_log = apps[1]
        .wb
        .audit
        .log
        .as_ref()
        .expect("guest tab 0 must hold verified AuditLog")
        .clone();
    let valid_seq = valid_log.head_seq();
    let mut forged = (*valid_log).clone();
    std::sync::Arc::make_mut(forged.commits.last_mut().unwrap()).sig_hex = "ff".repeat(64);
    let forged_b64 = forged.encode_base64().unwrap();
    apps[1].status.clear();
    apps[1].on_receive_audit_sync(&forged_b64);
    let tamper_deadline = Instant::now() + Duration::from_secs(10);
    while apps[1].tasks.audit_sync_rx.is_some() && Instant::now() < tamper_deadline {
        apps[1].poll_audit_async();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        apps[1].status.contains("已拒绝"),
        "tampered AuditSync must be rejected on guest tab 0, got status: {}",
        apps[1].status
    );
    assert_eq!(
        apps[1].wb.audit.log.as_ref().map(|l| l.head_seq()),
        Some(valid_seq),
        "tampered AuditSync must not overwrite verified AuditLog"
    );

    // Drain Host BackupCenter cleanly before shutdown & disk inspection.
    let bc_drain = Instant::now();
    while apps[0].app.backup_center.is_busy()
        || apps[0].app.backup_center.pending_job_count_for_test() > 0
    {
        assert!(bc_drain.elapsed() < Duration::from_secs(60));
        apps[0].tick_backup_center(&contexts[0]);
        std::thread::sleep(Duration::from_millis(10));
    }

    // Confirm thread count stayed bounded (no unbounded AuditSync spawn storm).
    let thread_growth = peak_threads.saturating_sub(threads_before);
    assert!(
        thread_growth <= 48,
        "thread count grew unexpectedly ({threads_before} -> {peak_threads}, delta={thread_growth})"
    );

    let audit_head_seqs: Vec<u64> = audited_tabs
        .iter()
        .map(|&ti| book(&apps[0], ti).audit.log.as_ref().unwrap().head_seq())
        .collect();

    for app in apps.iter().rev() {
        for net in nets(app) {
            net.shutdown();
        }
    }

    // Reopen all 5 disk files and verify converged values, formulas, and cryptographic audit integrity.
    for (i, path) in paths.iter().enumerate() {
        let reopened = sheetcore::xlsx::load(path).unwrap();
        assert!(
            check_five_book(&reopened, expected[i]),
            "reopened five-tab disk file {i} failed value/formula verification"
        );
        assert_approx(reopened.sheet(1).value(1, 0), 99.0, "Ref!A2 preserved");
        if audited_tabs.contains(&i) {
            let v = sheetcore::audit::verify_workbook_audit(&reopened)
                .expect("audited disk file must retain embedded AuditLog");
            assert_ne!(
                v.severity,
                sheetcore::audit::AuditSeverity::Tampered,
                "reopened audited tab {i} must not be Tampered: {:?}",
                v.issues
            );
            assert!(
                v.issues.iter().all(|iss| {
                    iss.kind == sheetcore::audit::AuditIssueKind::UnattestedCollabEdits
                }),
                "reopened audited tab {i} unexpected integrity issues: {:?}",
                v.issues
            );
            if i == 2 {
                assert!(v.strict_tamper_alert, "tab 2 must retain strict tamper alert");
            }
        }
    }

    let p95 = percentile_ms(&timings, 95);
    let peak = timings.iter().copied().fold(0.0f64, f64::max);
    let gt50 = timings.iter().filter(|&&ms| ms > 50.0).count();
    let cpu_ms = crate::slow_frame::cpu_ms().saturating_sub(cpu_start);
    let (io_read_end, io_write_end) = process_io_bytes();
    let read_mib = io_read_end.saturating_sub(io_read_start) as f64 / (1024.0 * 1024.0);
    let write_mib = io_write_end.saturating_sub(io_write_start) as f64 / (1024.0 * 1024.0);
    println!(
        "FIVE_TAB_AUTOSAVE_METRICS books={books} rows={rows} rounds={rounds} frames={} p95_ms={p95:.2} peak_ms={peak:.2} gt50={gt50} drain_ms={drain_ms} process_cpu_ms={cpu_ms} read_mib={read_mib:.2} write_mib={write_mib:.2} threads_before={threads_before} peak_threads={peak_threads} audit_head_seqs={audit_head_seqs:?}",
        timings.len(),
    );
}
