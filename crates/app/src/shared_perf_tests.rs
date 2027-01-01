//! Loopback only. Both users and all workbooks are created inside TestEnv.
use super::*;
use crate::net::Net;
use sheetcore::sync::{Cursor, Op, Peer, ValueWire};
use std::time::{Duration, Instant};
pub(crate) fn cursor(site: u32, row: u32) -> Cursor {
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
pub(crate) fn start(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.app.prefs.name_onboarded = true;
    a
}
pub(crate) fn nets(a: &SheetApp) -> Vec<&Net> {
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

pub(crate) fn draw(a: &mut SheetApp, ctx: &egui::Context) -> f64 {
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

pub(crate) fn book(app: &SheetApp, index: usize) -> &sheetcore::Workbook {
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
    let mut host = start(&contexts[0]);
    let mut guest = start(&contexts[1]);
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
    pub(crate) threads: u32,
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

pub(crate) fn tab_tasks(app: &SheetApp, index: usize) -> &DocumentTasks {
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
    run_shared_edits(false, setting("ON", 0, 0, 1) == 1);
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
    guest.save(false);
    assert!(guest.doc.collab.delegated_save_pending.is_some());
    assert!(guest.doc.collab.delegated_save_covers.2 > 0);
    // A high room clock from another writer does not acknowledge this guest.
    doc_io::save::receive_host_save_with_receipts(
        &mut *guest, 0, u64::MAX, Some(u64::MAX), None, None,
    );
    assert!(guest.wb.dirty);
    assert!(guest.doc.collab.delegated_save_pending.is_some());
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
    run_shared_edits(true, true);
}

pub(crate) fn run_shared_edits(delegated: bool, autosave: bool) {
    let env = crate::test_env::TestEnv::new("shared-editors");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let rows = setting("ROWS", 8192, 4096, 500_000);
    let duration = Duration::from_secs(setting("SECONDS", 0, 0, 86400).into());
    let contexts = [egui::Context::default(), egui::Context::default()];
    // Unset preserves the in-memory reference workload. Explicit 0 and 1 use
    // identical on-disk books, with room AutoSave enabled in 1.
    let disk_fixture = delegated || std::env::var_os("CELLAN_SHARED_ON").is_some();
    let mut apps = paired_apps(&env, &contexts, rows, disk_fixture, delegated);
    apps[0].app.autosave = autosave;
    for room in nets(&apps[0]) {
        assert!(room.set_room_autosave(autosave));
    }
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
    if delegated && !autosave {
        // The small integrity run can finish before the debounce expires.
        // Exercise a due poll outside the measured interval in both clients.
        let past = Instant::now() - Duration::from_secs(65);
        for app in &mut apps {
            for tab in &mut app.workspace.tabs {
                let tasks = match tab {
                    TabSlot::Active => &mut app.tasks,
                    TabSlot::Parked(doc) => &mut doc.core.tasks,
                };
                tasks.last_edit = Some(past);
                tasks.autosave_dirty_since = Some(past);
            }
            app.tick_autosave(None);
        }
        let baseline = std::fs::read(env.path("base.xlsx")).unwrap();
        for i in 0..3 {
            for app in &apps {
                let tasks = tab_tasks(app, i);
                assert!(tasks.saving.is_none() && tasks.last_save_ms.is_none());
                assert!(tasks.autosave_retry_at.is_none() && book(app, i).dirty);
            }
            let original = std::fs::read(env.path(&format!("pair-{i}-1.xlsx"))).unwrap();
            assert!(original == baseline, "tab {i} wrote through with AutoSave off");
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
