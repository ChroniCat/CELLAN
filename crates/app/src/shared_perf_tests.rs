//! Loopback only. Both users and all workbooks are created inside TestEnv.
use super::*;
use crate::net::Net;
use sheetcore::sync::{Cursor, Op, Peer, ValueWire};
use std::time::{Duration, Instant};
fn cursor(site: u32, row: u32) -> Cursor {
    Cursor {
        site,
        name: format!("test{site}"),
        color: 1,
        sheet: 0,
        row,
        col: 0,
        end_row: None,
        end_col: None,
    }
}
fn op(row: u32, ts: u64, site: u32) -> Op {
    Op {
        sheet: 0,
        row,
        col: 0,
        site,
        ts,
        value: ValueWire::Number(ts as f64),
        formula: None,
    }
}
fn make_book(n: u32) -> sheetcore::Workbook {
    let mut wb = sheetcore::Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for row in 0..n {
        sh.set(
            row,
            0,
            Cell {
                value: Value::Number(row as f64 + 1.0),
                formula: None,
            },
        );
        sh.set(
            row,
            1,
            Cell {
                value: Value::Number(2.0),
                formula: None,
            },
        );
    }
    wb
}
fn start(ctx: &egui::Context) -> SheetApp {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.app.prefs.name_onboarded = true;
    a
}
fn nets(a: &SheetApp) -> Vec<&Net> {
    a.workspace
        .tabs
        .iter()
        .map(|tab| match tab {
            TabSlot::Active => a.net.as_ref().unwrap(),
            TabSlot::Parked(d) => d.core.net.as_ref().unwrap(),
        })
        .collect()
}
fn verify(a: &SheetApp, row: u32, want: f64) {
    for tab in &a.workspace.tabs {
        let sh = match tab {
            TabSlot::Active => a.wb.sheet(0),
            TabSlot::Parked(d) => d.core.wb.sheet(0),
        };
        assert_eq!(sh.value(row, 0), Value::Number(want));
    }
}
#[test]
fn three_shared_books_join_and_check_every_cell() {
    let env = crate::test_env::TestEnv::new("shared-join");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let rows = setting("ROWS", 8192, 4096, 500_000);
    let rounds = setting("ROUNDS", 1, 1, 1000);
    for round in 1..=rounds {
        for changed in [0u32, 1, 100_000.min(rows / 2), rows] {
            let wb = make_book(rows);
            let count = 3usize;
            let ctx = egui::Context::default();
            let mut a = start(&ctx);
            let mut hosts = Vec::new();
            for idx in 0..count {
                if idx != 0 {
                    a.new_document();
                }
                let name = format!("shared{idx}");
                let (host, port) = net::host_for_test(1, "H", &name, "pw");
                let mut peer = Peer::new(1);
                peer.seed_workbook(&wb);
                host.set_base_hash("base".into());
                host.seed_snapshot(&peer, &wb, cursor(1, 0));
                if changed > 0 {
                    host.broadcast_ops(
                        (0..changed)
                            .map(|r| op(r, 1_000_000 + u64::from(r), 1))
                            .collect(),
                    );
                    a.wb = wb.clone();
                }
                a.wb.path = Some(env.path(&format!("join{count}-{changed}-{idx}.xlsx")));
                a.doc.collab.peer = Some(Peer::new(2));
                a.undo.set_site(2);
                hosts.push((host, port, name));
            }
            let start_time = Instant::now();
            for (idx, (_, port, name)) in hosts.iter().enumerate() {
                let guest = net::join_with_base(
                    2,
                    "G".into(),
                    name.clone(),
                    &format!("127.0.0.1:{port}"),
                    "pw".into(),
                    if changed > 0 {
                        "base".into()
                    } else {
                        String::new()
                    },
                )
                .unwrap();
                guest.enable_fast_snapshot_handoff();
                if idx == a.workspace.active_tab {
                    a.net = Some(guest);
                } else if let TabSlot::Parked(d) = &mut a.workspace.tabs[idx] {
                    d.core.net = Some(guest);
                } else {
                    panic!("unexpected tab")
                }
            }
            assert_eq!(nets(&a).len(), count);
            let mut peak = 0.0f64;
            let mut final_steps = Vec::new();
            let mut busy = 0.0;
            let mut hit = 0;
            loop {
                let t = Instant::now();
                a.poll_net_frame(&ctx);
                let dt = t.elapsed().as_secs_f64() * 1000.0;
                busy += dt;
                peak = peak.max(dt);
                let mut ready = 0;
                for tab in &a.workspace.tabs {
                    let state = match tab {
                        TabSlot::Active => &a.doc.collab,
                        TabSlot::Parked(d) => &d.state.collab,
                    };
                    if state.joined_doc && !state.in_snapshot {
                        assert_eq!(state.snapshot_is_delta, changed != 0);
                        ready += 1;
                    }
                }
                if ready > hit {
                    final_steps.push((ready - hit, dt));
                    hit = ready;
                }
                if ready == count {
                    break;
                }
                assert!(
                    start_time.elapsed() < Duration::from_secs(90),
                    "timeout count={count} got={ready} status={:?}",
                    a.status
                );
                std::thread::sleep(Duration::from_millis(8));
            }
            println!(
                "SHARED_JOIN round={round} rooms={count} rows={rows} changed={changed} wall={:.2} poll_total={busy:.2} poll_peak={peak:.2} final_polls={final_steps:.2?}",
                start_time.elapsed().as_secs_f64() * 1000.0
            );
            for row in 0..rows {
                let expected = if row < changed {
                    1_000_000.0 + f64::from(row)
                } else {
                    f64::from(row + 1)
                };
                verify(&a, row, expected);
                for i in 0..3 {
                    assert_eq!(book(&a, i).sheet(0).value(row, 1), Value::Number(2.0));
                }
            }
            let limit = setting("JOIN_LIMIT_MS", 0, 0, 60_000);
            assert!(
                limit == 0 || peak <= f64::from(limit),
                "join peak {peak}ms exceeded {limit}ms"
            );
            for net in nets(&a) {
                net.shutdown();
            }
            for (h, _, _) in hosts {
                h.shutdown();
            }
        }
    }
}

fn draw(a: &mut SheetApp, ctx: &egui::Context) -> f64 {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let t = Instant::now();
    let _ = ctx.run(input, |ctx| eframe::App::update(a, ctx, &mut frame));
    t.elapsed().as_secs_f64() * 1000.0
}

fn setting(key: &str, default: u32, min: u32, max: u32) -> u32 {
    let value = std::env::var(format!("CELLAN_SHARED_{key}"))
        .map_or(default, |s| s.parse().expect("integer setting"));
    assert!((min..=max).contains(&value));
    value
}

fn book(app: &SheetApp, index: usize) -> &sheetcore::Workbook {
    match &app.workspace.tabs[index] {
        TabSlot::Active => &app.wb,
        TabSlot::Parked(doc) => &doc.core.wb,
    }
}

fn write_number(app: &mut SheetApp, row: u32, n: f64) {
    use sheetcore::tx::{CellBatchIntent, CellWrite};
    let cell = Cell {
        value: Value::Number(n),
        formula: None,
    };
    let intent = CellBatchIntent::new(0, vec![CellWrite::cell(row, 0, cell)]);
    let result = app
        .execute_cell_batch_edit(intent, "输入数值", (0, row, 0))
        .unwrap();
    assert_ne!(result.entry_id, 0);
}

fn paired_apps(
    env: &crate::test_env::TestEnv,
    contexts: &[egui::Context; 2],
    rows: u32,
    disk_fixture: bool,
    delegated: bool,
) -> [Box<SheetApp>; 2] {
    let mut host = Box::new(start(&contexts[0]));
    let mut guest = Box::new(start(&contexts[1]));
    let mut wb = make_book(rows);
    for r in 0..2 {
        wb.sheet_mut(0).set(
            r,
            1,
            Cell {
                value: Value::Number(2. * (r + 1) as f64),
                formula: Some(format!("=A{}*2", r + 1).into()),
            },
        );
    }
    let template = env.path("base.xlsx");
    if disk_fixture {
        sheetcore::xlsx::save(&template, &wb).unwrap();
    }
    for idx in 0..3 {
        let name = format!("pair-{idx}");
        for (site, app) in [(1, &mut host), (2, &mut guest)] {
            if idx > 0 {
                app.new_document();
            }
            let source = if delegated { 1 } else { site };
            let path = env.path(&format!("{name}-{source}.xlsx"));
            if disk_fixture {
                if site == source {
                    std::fs::copy(&template, &path).unwrap();
                }
                app.wb = sheetcore::xlsx::load(&path).unwrap();
            } else {
                app.wb = wb.clone();
                app.wb.path = Some(path);
            }
            app.set_deps(sheetcore::formula::deps::Deps::build(&app.wb).into());
            app.doc.collab.peer = Some(Peer::new(site));
            app.undo.set_site(site);
        }
        let (server, port) = net::host_for_test(1, "Host", &name, "pw");
        let peer = host.doc.collab.peer.as_mut().unwrap();
        peer.seed_workbook(&wb);
        server.set_base_hash("base".into());
        server.seed_snapshot(peer, &wb, cursor(1, 0));
        if disk_fixture {
            server.set_host_file_path(host.wb.path.clone());
        }
        host.net = Some(server);
        let client = net::join_with_base(
            2,
            "Guest".into(),
            name,
            &format!("127.0.0.1:{port}"),
            "pw".into(),
            "base".into(),
        )
        .unwrap();
        client.enable_fast_snapshot_handoff_with_styles(&guest.wb.styles);
        if delegated {
            // Welcome must see the original path before installing room data.
            assert_eq!(host.wb.path, guest.wb.path);
            guest.doc.collab.shared_client_source =
                Some((guest.doc_uid, guest.wb.path.clone().unwrap()));
        }
        guest.net = Some(client);
        let end = Instant::now() + Duration::from_secs(45);
        while !guest.doc.collab.joined_doc || guest.doc.collab.in_snapshot {
            host.poll_net_frame(&contexts[0]);
            guest.poll_net_frame(&contexts[1]);
            assert!(Instant::now() < end, "join timed out");
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(guest.doc.collab.snapshot_is_delta);
        if delegated {
            assert!(guest.is_delegated_collab_client());
        }
    }
    [host, guest]
}

fn check(wb: &sheetcore::Workbook, expected: [f64; 2], rows: u32) -> bool {
    (0..2).all(|i| {
        wb.sheet(0).value(i, 0) == Value::Number(expected[i as usize])
            && wb.sheet(0).value(i, 1) == Value::Number(2. * expected[i as usize])
    }) && wb.sheet(0).value(rows - 1, 0) == Value::Number(rows as f64)
}

// Same process as both loopback clients. Only run between edit rounds, never
// inside draw(), switch_tab() or the interval timed for convergence.
#[cfg(windows)]
pub(crate) fn process_resources() -> std::io::Result<ProcessResources> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
            Threading::{GetCurrentProcess, GetProcessHandleCount},
        },
    };

    let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = std::mem::size_of_val(&memory) as u32;
    let mut handles = 0;
    // SAFETY: both calls use the current process pseudo-handle and writable
    // outputs. The extended memory buffer is identified by its full byte size.
    unsafe {
        let process = GetCurrentProcess();
        if K32GetProcessMemoryInfo(process, (&raw mut memory).cast(), size) == 0
            || GetProcessHandleCount(process, &mut handles) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    // Measure handles before acquiring our own snapshot. OwnedHandle also
    // closes it on enumeration errors. Only retain the current PID's count.
    let threads = unsafe {
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if raw == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(raw);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snapshot.as_raw_handle(), &mut entry);
        while ok != 0 && entry.th32ProcessID != std::process::id() {
            ok = Process32NextW(snapshot.as_raw_handle(), &mut entry);
        }
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        entry.cntThreads
    };
    Ok(ProcessResources {
        rss_bytes: memory.WorkingSetSize,
        private_bytes: memory.PrivateUsage,
        threads,
        handles,
    })
}

#[derive(serde::Serialize)]
pub(crate) struct ProcessResources {
    rss_bytes: usize,
    private_bytes: usize,
    threads: u32,
    handles: u32,
}

#[cfg(not(windows))]
pub(crate) fn process_resources() -> std::io::Result<ProcessResources> {
    Err(std::io::Error::other("resource sampling requires Windows"))
}

fn sample_resources(pairs: usize) -> std::io::Result<()> {
    let ProcessResources { rss_bytes, private_bytes, threads, handles } = process_resources()?;
    let jobs = crate::recalc_sched::workload();
    println!(
        "SHARED_RESOURCE pairs={pairs} rss_bytes={} private_bytes={} threads={threads} handles={handles} calc_queued={} calc_running={} calc_finished={} calc_withdrawn={} silent_snapshots={} disposed_batches={}",
        rss_bytes, private_bytes, jobs.queued, jobs.running,
        jobs.finished, jobs.withdrawn, jobs.snapshots, jobs.disposed,
    );
    Ok(())
}

fn tab_tasks(app: &SheetApp, index: usize) -> &DocumentTasks {
    match &app.workspace.tabs[index] {
        TabSlot::Active => &app.tasks,
        TabSlot::Parked(doc) => &doc.core.tasks,
    }
}

// CPU accounting is coarse on Windows. Compare aggregates with elapsed time,
// not individual sub-millisecond samples.
#[cfg(windows)]
fn ui_cpu_us() -> u64 {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let (mut start, mut end, mut kernel, mut user) = Default::default();
    // SAFETY: the handle is for this thread and the four FILETIME outputs are writable.
    if unsafe { GetThreadTimes(GetCurrentThread(), &mut start, &mut end, &mut kernel, &mut user) } == 0 {
        return 0;
    }
    let ticks = |t: windows_sys::Win32::Foundation::FILETIME| {
        (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
    };
    (ticks(kernel) + ticks(user)) / 10
}

#[cfg(not(windows))]
fn ui_cpu_us() -> u64 { 0 }

// Keep at most one measurement window, even on multi-hour runs.
#[derive(Default)]
struct SaveSamples {
    host: Vec<f64>,
    guest: Vec<f64>,
    delivery: Vec<f64>,
    switch: Vec<f64>,
    edit: Vec<f64>,
    sync: Vec<f64>,
    save: Vec<f64>,
    calc: Vec<f64>,
    grid: Vec<f64>,
    draw: Vec<f64>,
}

impl SaveSamples {
    fn report(&mut self, busy: usize, pairs: usize) {
        for (metric, values) in [
            ("host", &mut self.host),
            ("guest", &mut self.guest),
            ("delivery", &mut self.delivery),
            ("switch", &mut self.switch),
            ("edit", &mut self.edit),
            ("sync", &mut self.sync),
            ("save", &mut self.save),
            ("calc", &mut self.calc),
            ("grid", &mut self.grid),
            ("draw", &mut self.draw),
        ] {
            let n = values.len();
            if n == 0 {
                continue;
            }
            values.sort_by(f64::total_cmp);
            println!(
                "AUTOSAVE_TIMING pairs={pairs} busy={busy} metric={metric} n={n} p95_ms={:.3} p99_ms={:.3} peak_ms={:.3} gt50={}",
                values[(n * 95).div_ceil(100) - 1],
                values[(n * 99).div_ceil(100) - 1],
                values[n - 1],
                values.iter().filter(|&&ms| ms > 50.).count(),
            );
            values.clear();
        }
    }
}

#[test]
fn two_editors_three_tabs_converge_and_reopen() {
    run_shared_edits(false);
}

#[test]
fn delegated_cell_batch_cannot_cover_an_earlier_local_only_change() {
    use sheetcore::tx::{CellBatchIntent, CellWrite};
    let env = crate::test_env::TestEnv::new("delegated-local-only");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let contexts = [egui::Context::default(), egui::Context::default()];
    let [host, mut guest] = paired_apps(&env, &contexts, 4096, true, true);
    write_number(&mut guest, 1, 234.);
    assert!(guest.host_receipt_covers_workbook());
    // A high room clock from another writer does not acknowledge this guest.
    doc_io::save::receive_host_save_with_receipts(
        &mut *guest, 0, u64::MAX, Some(u64::MAX), None, None,
    );
    assert!(guest.wb.dirty);
    let local = Cell { value: Value::Number(123.), formula: None };
    guest.execute_cell_batch_tx(
        CellBatchIntent::new(0, vec![CellWrite::cell(5, 0, local)]),
        None,
        (0, 5, 0),
    ).unwrap();
    assert!(!guest.host_receipt_covers_workbook());
    write_number(&mut guest, 1, 456.);
    assert!(!guest.host_receipt_covers_workbook());
    guest.receive_host_save_with_watermark(u64::MAX, Some(u64::MAX));
    assert!(guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).value(5, 0), Value::Number(123.));

    // A pending Save As temporarily clears dirty. If it fails, a concurrent
    // shared batch must not have certified the old local value for the host.
    let app = guest.as_mut();
    app.tasks.start_save_checked(
        &mut app.wb, env.path("failed-copy.xlsx"), None, None, None,
        |_| Some("simulated save error".into()),
    );
    assert!(!app.wb.dirty && app.tasks.saving.is_some());
    write_number(app, 1, 789.);
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.tasks.saving.is_some() {
        assert!(Instant::now() < deadline);
        app.poll_save();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.host_receipt_covers_workbook());
    app.receive_host_save_with_watermark(u64::MAX, Some(u64::MAX));
    assert!(app.wb.dirty);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(123.));
    for app in [&guest, &host] {
        for net in nets(app) {
            net.shutdown();
        }
    }
}

#[test]
fn three_shared_originals_delegate_autosave_and_reopen() {
    run_shared_edits(true);
}

fn run_shared_edits(delegated: bool) {
    let env = crate::test_env::TestEnv::new("shared-editors");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let rows = setting("ROWS", 8192, 4096, 500_000);
    let duration = Duration::from_secs(setting("SECONDS", 0, 0, 86400).into());
    let contexts = [egui::Context::default(), egui::Context::default()];
    // Unset preserves the in-memory reference workload. Explicit 0 and 1 use
    // identical on-disk books, with autosave enabled only for the host in 1.
    let disk_fixture = delegated || std::env::var_os("CELLAN_SHARED_ON").is_some();
    let autosave = delegated || setting("ON", 0, 0, 1) == 1;
    let mut apps = paired_apps(&env, &contexts, rows, disk_fixture, delegated);
    apps[0].app.autosave = autosave;
    let mut samples = [SaveSamples::default(), SaveSamples::default()];
    let mut values = [[1., 2.]; 3];
    let mut timings = Vec::new();
    let mut peak = 0.0f64;
    let mut switches = 0.0f64;
    let mut edits = 0.0f64;
    let mut delivery = Vec::new();
    let mut round = 0usize;
    let resources = setting("RESOURCES", 0, 0, 1) == 1;
    if resources {
        sample_resources(0).expect("initial process resource sample");
    }
    let started = Instant::now();
    let mut last = started;
    let mut ui_cpu = ui_cpu_us();
    let mut cpu = crate::slow_frame::cpu_ms();
    loop {
        // Classify the whole pair by host activity before either user edits.
        let busy = disk_fixture && (0..3).any(|i| tab_tasks(&apps[0], i).saving.is_some());
        let sample = &mut samples[usize::from(busy)];
        let start = Instant::now();
        let mut input_ms = [0.0; 2];
        for site in 0..2 {
            // Alternate same-file and cross-file edits. Each participant always
            // has two inactive workbooks receiving real TCP events.
            let idx = (round + site * ((round / 3) % 2)) % 3;
            let t = Instant::now();
            apps[site].switch_tab(idx);
            let switch_ms = t.elapsed().as_secs_f64() * 1000.;
            switches = switches.max(switch_ms);
            assert_eq!(apps[site].workspace.active_tab, idx);
            let value = 10_000. + (round * 10 + site) as f64;
            values[idx][site] = value;
            let edit = Instant::now();
            write_number(&mut apps[site], site as u32, value);
            let edit_ms = edit.elapsed().as_secs_f64() * 1000.;
            edits = edits.max(edit_ms);
            if disk_fixture {
                sample.switch.push(switch_ms);
                sample.edit.push(edit_ms);
            }
            apps[site]
                .net
                .as_ref()
                .unwrap()
                .broadcast_cursor(cursor(site as u32 + 1, site as u32));
            input_ms[site] = t.elapsed().as_secs_f64() * 1000.;
        }
        loop {
            for (site, (app, ctx)) in apps.iter_mut().zip(&contexts).enumerate() {
                // Count the synchronous tab switch and input against that
                // client's next frame, without charging it the other user's work.
                let draw_ms = draw(app, ctx);
                let dt = std::mem::take(&mut input_ms[site]) + draw_ms;
                if disk_fixture {
                    let phases = crate::slow_frame::TEST_PHASES.with(|slot| slot.take());
                    sample.sync.push(phases.sync.as_secs_f64() * 1000.);
                    sample.save.push(phases.save.as_secs_f64() * 1000.);
                    sample.calc.push(phases.calc.as_secs_f64() * 1000.);
                    sample.grid.push(phases.grid.as_secs_f64() * 1000.);
                    sample.draw.push(draw_ms);
                    if site == 0 {
                        sample.host.push(dt);
                    } else {
                        sample.guest.push(dt);
                    }
                }
                timings.push(dt);
                peak = peak.max(dt);
            }
            if apps
                .iter()
                .all(|a| (0..3).all(|i| check(book(a, i), values[i], rows)))
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "round {round}: input or dependent formula failed to converge"
            );
            std::thread::sleep(Duration::from_millis(4));
        }
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        delivery.push(elapsed);
        if disk_fixture {
            sample.delivery.push(elapsed);
        }
        round += 1;
        let finished = round >= 6 && started.elapsed() >= duration;
        if finished || last.elapsed() >= Duration::from_secs(30) {
            timings.sort_by(f64::total_cmp);
            let p95 = timings[(timings.len() * 95).div_ceil(100) - 1];
            delivery.sort_by(f64::total_cmp);
            let converge = delivery[(delivery.len() * 95).div_ceil(100) - 1];
            let now_cpu = crate::slow_frame::cpu_ms();
            println!(
                "SHARED_LIVE pairs={round} seconds={:.2} frames={} p95_ms={p95:.2} peak_ms={peak:.2} switch_peak_ms={switches:.2} edit_peak_ms={edits:.2} converge_p95_ms={converge:.2} gt50={} rss_mib={} process_cpu_ms={}",
                started.elapsed().as_secs_f64(),
                timings.len(),
                timings.iter().filter(|dt| **dt > 50.).count(),
                crate::slow_frame::working_set() / 1048576,
                now_cpu.saturating_sub(cpu)
            );
            if disk_fixture {
                let current = ui_cpu_us();
                println!("AUTOSAVE_CPU pairs={round} ui_us={}", current.saturating_sub(ui_cpu));
                ui_cpu = current;
                for (busy, sample) in samples.iter_mut().enumerate() {
                    sample.report(busy, round);
                }
            }
            if resources {
                sample_resources(round).expect("process resource sample after convergence");
            }
            let limit = setting("LIVE_P95_MS", 0, 0, 60_000);
            assert!(
                limit == 0 || p95 <= f64::from(limit),
                "p95 {p95}ms exceeds {limit}ms"
            );
            timings.clear();
            delivery.clear();
            cpu = now_cpu;
            last = Instant::now();
        }
        if finished {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if autosave {
        // Let the normal scheduler save later edits too. Checking the original
        // files below must not be masked by a final forced write.
        let drain = Instant::now();
        let mut observed = [None; 3];
        loop {
            let mut pending = 0;
            for i in 0..3 {
                let tasks = tab_tasks(&apps[0], i);
                assert!(tasks.autosave_retry_at.is_none(), "tab {i} save failed");
                let saving = tasks.saving.is_some();
                let dirty = book(&apps[0], i).dirty;
                let state = (saving, dirty, tasks.last_save_ms);
                if observed[i] != Some(state) {
                    observed[i] = Some(state);
                    println!(
                        "AUTOSAVE_STAGE tab={i} elapsed_ms={} saving={saving} dirty={dirty} last_save_ms={} quiet_ms={}",
                        drain.elapsed().as_millis(),
                        tasks.last_save_ms.unwrap_or_default(),
                        tasks.last_edit.map_or(0, |t| t.elapsed().as_millis())
                    );
                }
                if delegated {
                    let guest = tab_tasks(&apps[1], i);
                    assert!(guest.saving.is_none() && guest.last_save_ms.is_none());
                }
                if saving || dirty || tasks.last_save_ms.is_none() {
                    pending += 1;
                }
            }
            if pending == 0 {
                break;
            }
            assert!(
                drain.elapsed() < Duration::from_secs(150),
                "{pending} tabs still pending"
            );
            for (app, ctx) in apps.iter_mut().zip(&contexts) {
                draw(app, ctx);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        println!(
            "AUTOSAVE_DRAIN books=3 elapsed_ms={}",
            drain.elapsed().as_millis()
        );
        if delegated {
            let receipt_start = Instant::now();
            while (0..3).any(|i| book(&apps[1], i).dirty) {
                assert!(receipt_start.elapsed() < Duration::from_secs(10), "guest still dirty");
                for (app, ctx) in apps.iter_mut().zip(&contexts) {
                    draw(app, ctx);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            for i in 0..3 {
                assert!(tab_tasks(&apps[1], i).last_save_ms.is_none());
            }
        }
    }
    for app in apps.iter().rev() {
        for net in nets(app) {
            net.shutdown();
        }
    }
    for (i, want) in values.iter().enumerate() {
        let path = if autosave {
            env.path(&format!("pair-{i}-1.xlsx"))
        } else {
            let path = env.path(&format!("saved-{i}.xlsx"));
            sheetcore::xlsx::save(&path, book(&apps[0], i)).unwrap();
            path
        };
        let saved = sheetcore::xlsx::load(&path).unwrap();
        assert!(check(&saved, *want, rows));
        for r in 0..2 {
            let formula = format!("=A{}*2", r + 1);
            assert_eq!(saved.sheet(0).formula_of(r, 1), Some(formula.as_str()));
        }
    }
}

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

fn setting_or(specific: &str, fallback: &str, default: u32, min: u32, max: u32) -> u32 {
    let value = std::env::var(format!("CELLAN_SHARED_{specific}"))
        .or_else(|_| std::env::var(format!("CELLAN_SHARED_{fallback}")))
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
    let mut host = Box::new(start(&contexts[0]));
    let mut guest = Box::new(start(&contexts[1]));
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
    let books = setting_or("WIDE_BOOKS", "BOOKS", 3, 3, 10) as usize;
    let rows = setting_or("WIDE_ROWS", "ROWS", 3200, 512, 100_000);
    let rounds = setting_or("WIDE_ROUNDS", "ROUNDS", 8, 4, 200) as usize;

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
            if t.saving.is_some() || book(&apps[0], i).dirty || t.last_save_ms.is_none() {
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
    let mut host_total_snaps = 0usize;
    for (i, path) in paths.iter().enumerate() {
        let doc_id = sheetcore::backup::vault::doc_id_for_path(path);
        let snaps = vault.list_snapshots(&doc_id).unwrap();
        assert!(
            !snaps.is_empty(),
            "host BackupCenter must capture at least one PostSave snapshot for tab {i}"
        );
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
    let books = setting_or("FIVE_BOOKS", "BOOKS", 5, 5, 10) as usize;
    let rows = setting_or("FIVE_ROWS", "ROWS", 4096, 1024, 100_000);
    let rounds = setting_or("FIVE_ROUNDS", "ROUNDS", 10, 6, 200) as usize;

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
    forged.commits.last_mut().unwrap().sig_hex = "ff".repeat(64);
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
