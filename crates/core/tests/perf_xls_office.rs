//! Integration, security, and performance tests for the optimized `.xls` routing
//! and pure-Rust Win32 COM pipeline (`office_compat`, `office_com_win`, `xlsx_office`, `xlsx`).

use sheetcore::model::CellRef;
use sheetcore::{Cell, Value, Workbook, office_compat, xlsx};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office-compat")
        .join(name)
}

fn build_clean_xls(path: &Path, rows: u32) {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).name = "Data".into();
    let mut bold = sheetcore::style::CellStyle::default();
    bold.bold = true;
    bold.format = "#,##0.00".into();
    let sid = wb.styles.intern(bold);
    for r in 0..rows {
        wb.sheet_mut(0).set(
            r,
            0,
            Cell {
                value: Value::Text(format!("Item-{r}").into()),
                formula: None,
            },
        );
        wb.sheet_mut(0).set(
            r,
            1,
            Cell {
                value: Value::Number((r as f64 + 1.0) * 12.5),
                formula: None,
            },
        );
        wb.sheet_mut(0).set(
            r,
            2,
            Cell {
                value: Value::Number((r as f64 + 1.0) * 25.0),
                formula: Some(format!("=B{}*2", r + 1).into()),
            },
        );
        wb.sheet_mut(0).set_style(r, 1, sid);
    }
    wb.sheet_mut(0).merges.push((0, 4, 0, 5));
    wb.sheet_mut(0).cols.set(0, 120.0);
    wb.sheet_mut(0).freeze = Some((1, 0));
    sheetcore::xls_write::write(path, &wb).unwrap();
}

#[test]
fn fast_native_xls_skips_office_com_on_open_and_save_and_guards_conflicts() {
    office_compat::enable();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clean_plain.xls");
    build_clean_xls(&path, 500);

    let ctrl = Arc::new(xlsx::LoadControl::new());
    let t_open = Instant::now();
    let (mut wb, diag) = xlsx::load_diag_with_control(&path, Some(Arc::clone(&ctrl))).unwrap();
    let open_ms = t_open.elapsed().as_millis();
    assert!(!diag.has_fatal(), "unexpected fatal diag: {diag:?}");
    // Stage must never have entered Office COM conversion!
    assert_ne!(
        ctrl.stage(),
        xlsx::LOAD_STAGE_OFFICE_CONVERT,
        "clean .xls should never enter Office COM conversion"
    );
    let src = wb
        .office_source
        .as_ref()
        .expect("clean .xls with office_compat enabled should carry lazy simple_biff_source");
    assert!(src.is_fast_native(), "clean .xls must report is_fast_native()");
    assert!(!src.has_private_parts());
    assert_eq!(wb.sheet(0).value(0, 0), Value::Text("Item-0".into()));
    assert_eq!(wb.sheet(0).value(499, 1), Value::Number(500.0 * 12.5));
    assert_eq!(wb.sheet(0).freeze, Some((1, 0)));
    assert_eq!(wb.sheet(0).merges.at(0, 4), Some((0, 4, 0, 5)));

    // Edit & save in-place must use fast native xls_write (no Office COM!).
    wb.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::Number(999.25),
            formula: None,
        },
    );
    let t_save = Instant::now();
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    let save_ms = t_save.elapsed().as_millis();
    receipt.apply_to(&mut wb);
    assert!(
        wb.office_source
            .as_ref()
            .is_some_and(|s| s.is_fast_native()),
        "simple native save must keep is_fast_native() true"
    );

    // Reopen and verify edit survived cleanly.
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(999.25));

    // Concurrent external modification must be detected even on the fast native save path!
    let before_bytes = std::fs::read(&path).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .and_then(|mut f| f.write_all(b"external-change"))
        .unwrap();
    let modified_bytes = std::fs::read(&path).unwrap();
    wb.sheet_mut(0).set(
        1,
        1,
        Cell {
            value: Value::Number(123.0),
            formula: None,
        },
    );
    assert!(
        xlsx::save_atomic_with_receipt(&path, &wb).is_err(),
        "fast native .xls overwrite must reject externally modified file"
    );
    assert_eq!(std::fs::read(&path).unwrap(), modified_bytes);
    assert_ne!(before_bytes, modified_bytes);

    eprintln!("[perf_xls_office] clean 500-row .xls: open={open_ms}ms save={save_ms}ms");
    assert!(
        open_ms < 2_000 && save_ms < 2_000,
        "clean .xls fast native path unexpectedly slow: open={open_ms}ms save={save_ms}ms"
    );
}

#[test]
fn load_control_stage_labels_and_precancel_work_for_biff() {
    let ctrl = Arc::new(xlsx::LoadControl::new());
    assert_eq!(ctrl.stage(), xlsx::LOAD_STAGE_NONE);
    assert_eq!(ctrl.stage_label(), None);
    ctrl.set_stage(xlsx::LOAD_STAGE_READING);
    assert_eq!(ctrl.stage_label(), Some("正在读取工作簿结构"));
    ctrl.set_stage(xlsx::LOAD_STAGE_OFFICE_CONVERT);
    assert_eq!(ctrl.stage_label(), Some("正在调用本机 Office 转换原生格式"));
    ctrl.set_stage(xlsx::LOAD_STAGE_PARSING);
    assert_eq!(ctrl.stage_label(), Some("正在解析工作表数据"));
    ctrl.set_stage(xlsx::LOAD_STAGE_VERIFYING);
    assert_eq!(ctrl.stage_label(), Some("正在核验工作簿完整性"));

    // 读字节时给百分比；读完改报阶段，不停在 100%
    let bytes = Arc::new(xlsx::LoadControl::new());
    bytes.total.store(200, std::sync::atomic::Ordering::Relaxed);
    bytes.done.store(50, std::sync::atomic::Ordering::Relaxed);
    assert_eq!((bytes.progress(), bytes.stage_label()), (Some(0.25), None));
    bytes.done.store(200, std::sync::atomic::Ordering::Relaxed);
    assert_eq!((bytes.progress(), bytes.stage_label()), (None, Some("正在准备显示")));

    ctrl.cancel();
    let err = xlsx::load_diag_with_control(&fixture("metadata.xls"), Some(ctrl)).unwrap_err();
    assert!(xlsx::is_load_cancelled_err(&err), "expected cancel error: {err:#}");
}

#[test]
fn unsafe_biff_formula_tokens_never_pass_to_office() {
    // Build a BIFF8 .xls whose FORMULA record encodes PtgFuncVar(CALL = 150)
    // alongside a NOTE record (which would normally trigger Office COM).
    // Even with office_compat enabled, it must never silently succeed via Office!
    office_compat::enable();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unsafe_call.xls");

    let push = |out: &mut Vec<u8>, tag: u16, body: &[u8]| {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&(body.len() as u16).to_le_bytes());
        out.extend_from_slice(body);
    };
    let mut wb = Vec::new();
    // BOF globals (BIFF8, type=5)
    let mut bof_g = [0u8; 16];
    bof_g[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
    bof_g[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
    push(&mut wb, 0x0809, &bof_g);
    let bs_pos = wb.len() + 4;
    let mut bs = vec![0u8; 10];
    bs[6] = 2;
    bs[8] = b'S';
    bs[9] = b'1';
    push(&mut wb, 0x0085, &bs);
    push(&mut wb, 0x000A, &[]);

    let sheet_off = wb.len() as u32;
    wb[bs_pos..bs_pos + 4].copy_from_slice(&sheet_off.to_le_bytes());

    let mut bof_s = [0u8; 16];
    bof_s[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
    bof_s[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
    push(&mut wb, 0x0809, &bof_s);
    // FORMULA at R0C0 with PtgFuncVar (0x22, cargs=0, iftab=150 = CALL)
    let mut fmla = vec![0u8; 26];
    fmla[20..22].copy_from_slice(&4u16.to_le_bytes()); // cce = 4
    fmla[22] = 0x22; // PtgFuncVar
    fmla[23] = 0x00; // cargs = 0
    fmla[24..26].copy_from_slice(&150u16.to_le_bytes()); // iftab = CALL
    push(&mut wb, 0x0006, &fmla);
    // NOTE record so it's non-simple and would try Office if not blocked
    push(&mut wb, 0x001C, &[0u8; 12]);
    push(&mut wb, 0x000A, &[]);

    let mut cf = cfb::create(&path).unwrap();
    cf.create_stream("/Workbook").unwrap().write_all(&wb).unwrap();
    drop(cf);

    let (loaded, _diag) = xlsx::load_diag(&path).unwrap();
    assert!(
        loaded.office_source.is_none(),
        "unsafe CALL() formula in BIFF8 must never be converted by Office COM"
    );
}

#[cfg(windows)]
#[test]
#[ignore = "requires isolated Excel automation provider"]
fn pure_rust_com_roundtrip_metadata_xls_and_lazy_upgrade() {
    office_compat::enable();
    let dir = tempfile::tempdir().unwrap();

    // 1. Complex metadata.xls (charts/CF/DV/filter/note/hyperlink/freeze/hidden)
    let meta_path = dir.path().join("metadata.xls");
    std::fs::copy(fixture("metadata.xls"), &meta_path).unwrap();
    let ctrl = Arc::new(xlsx::LoadControl::new());
    let t0 = Instant::now();
    let (mut wb, diag) = xlsx::load_diag_with_control(&meta_path, Some(Arc::clone(&ctrl))).unwrap();
    let open_ms = t0.elapsed().as_millis();
    assert!(wb.office_source.is_some(), "{}", diag.summary());
    assert!(!wb.office_source.as_ref().unwrap().is_fast_native());
    assert_eq!(ctrl.stage(), xlsx::LOAD_STAGE_VERIFYING);
    let sh = wb.sheet(0);
    assert_eq!(sh.freeze, Some((2, 0)));
    assert!(sh.hidden_cols.contains(&4) && sh.hidden_rows_user.contains(&5));
    assert!(sh.notes.contains_key(&CellRef::new(1, 0)));
    assert_eq!(sh.hyperlinks.get(&(0, 2)).unwrap().target, "https://example.com/");
    assert!(sh.filter.is_some() && !sh.cf.blocks.is_empty() && !sh.dv.is_empty() && !sh.charts.is_empty());

    wb.sheet_mut(0).set(
        8,
        7,
        Cell {
            value: Value::Number(6.0),
            formula: Some("=2*3".into()),
        },
    );
    let t1 = Instant::now();
    let receipt = xlsx::save_atomic_with_receipt(&meta_path, &wb).unwrap();
    let save_ms = t1.elapsed().as_millis();
    receipt.apply_to(&mut wb);

    let (reopened, diag2) = xlsx::load_diag(&meta_path).unwrap();
    assert!(reopened.office_source.is_some(), "{}", diag2.summary());
    assert_eq!(reopened.sheet(0).value(8, 7), Value::Number(6.0));
    assert!(reopened.sheet(0).formula_of(8, 7).is_some());
    assert_eq!(reopened.sheet(0).freeze, Some((2, 0)));
    assert!(!reopened.sheet(0).charts.is_empty());
    assert!(!reopened.sheet(0).dv.is_empty());
    assert!(!reopened.sheet(0).cf.blocks.is_empty());

    // 2. Clean .xls -> Fast Native open -> add Note -> automatic COM upgrade save!
    let upgrade_path = dir.path().join("upgrade_clean.xls");
    build_clean_xls(&upgrade_path, 30);
    let (mut clean_wb, _) = xlsx::load_diag(&upgrade_path).unwrap();
    assert!(clean_wb.office_source.as_ref().unwrap().is_fast_native());
    let key = CellRef::new(0, 0);
    clean_wb.sheet_mut(0).notes.insert(
        key,
        sheetcore::notes::Note {
            r: 0,
            c: 0,
            text: "升级批注".into(),
            author: "Audit".into(),
        },
    );
    clean_wb.sheet_mut(0).notes_dirty = true;
    let t2 = Instant::now();
    let up_receipt = xlsx::save_atomic_with_receipt(&upgrade_path, &clean_wb).unwrap();
    let upgrade_save_ms = t2.elapsed().as_millis();
    up_receipt.apply_to(&mut clean_wb);
    assert!(
        !clean_wb.office_source.as_ref().unwrap().is_fast_native(),
        "after adding note & saving via Office COM, source should no longer be simple"
    );
    let back = xlsx::load(&upgrade_path).unwrap();
    assert_eq!(back.sheet(0).notes[&key].text, "升级批注");
    assert_eq!(back.sheet(0).value(0, 0), Value::Text("Item-0".into()));

    // 3. Uncalced / missing-RECALCID .xls must not falsely claim declared_current after COM open.
    // `upgrade_path` was saved by Excel so it has RECALCID; strip RECALCID from a copy with a note
    // to ensure `declared_current == false` when opened via COM in manual mode!
    let uncalced_path = dir.path().join("no_recalcid.xls");
    std::fs::copy(&meta_path, &uncalced_path).unwrap();
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut cf = cfb::open_rw(&uncalced_path).unwrap();
        let mut s = cf.open_stream("Workbook").unwrap();
        let mut bytes = Vec::new();
        s.read_to_end(&mut bytes).unwrap();
        // Replace any RECALCID (0x01C1) body engine ID with 0 to simulate invalid RECALCID.
        let mut at = 0usize;
        while at + 4 <= bytes.len() {
            let id = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
            let len = usize::from(u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]));
            if id == 0x000A {
                break;
            }
            if id == 0x01C1 && len == 8 {
                bytes[at + 8..at + 12].copy_from_slice(&0u32.to_le_bytes());
            }
            at += 4 + len;
        }
        s.seek(SeekFrom::Start(0)).unwrap();
        s.write_all(&bytes).unwrap();
    }
    let (_uwb, udiag) = xlsx::load_diag(&uncalced_path).unwrap();
    assert!(
        !udiag.open_formula_cache.declared_current,
        "BIFF8 without valid RECALCID must NOT inherit Excel COM's synthetic calcId"
    );

    eprintln!(
        "[perf_xls_office] metadata.xls COM open={open_ms}ms save={save_ms}ms | lazy_upgrade_save={upgrade_save_ms}ms"
    );
}

#[cfg(windows)]
#[test]
#[ignore = "requires isolated Excel automation provider"]
fn private_attachment_roundtrip_and_midflight_cancel() {
    use sheetcore::structural::{Structural, apply_structural_wb};
    use std::io::Read;

    office_compat::enable();
    let dir = tempfile::tempdir().unwrap();

    // 1. Private attachment preservation through preflighted COM open + structural edit + save.
    let path = dir.path().join("attached_meta.xls");
    std::fs::copy(fixture("metadata.xls"), &path).unwrap();
    {
        let mut cf = cfb::open_rw(&path).unwrap();
        cf.create_storage("/VendorObjects").unwrap();
        cf.create_stream("/VendorObjects/attachment")
            .unwrap()
            .write_all(b"exact vendor payload")
            .unwrap();
    }
    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(
        wb.office_source
            .as_ref()
            .is_some_and(|s| s.has_private_parts() && !s.is_fast_native()),
        "{diag:?}"
    );
    let origin = wb.sheet(0).value(0, 0);
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(wb.sheet(0).value(1, 0), origin);
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    receipt.adopt_document(&mut wb, &path, true);
    let back = xlsx::load(&path).unwrap();
    assert_eq!(back.sheet(0).value(1, 0), origin);
    let mut payload = Vec::new();
    cfb::open(&path)
        .unwrap()
        .open_stream("/VendorObjects/attachment")
        .unwrap()
        .read_to_end(&mut payload)
        .unwrap();
    assert_eq!(payload, b"exact vendor payload");

    // 2. Mid-flight cancellation while Excel COM is active must terminate cleanly via Job Object.
    let ctrl = Arc::new(xlsx::LoadControl::new());
    let ctrl_bg = Arc::clone(&ctrl);
    let cancel_fired_before_finish = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let load_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_fired_bg = Arc::clone(&cancel_fired_before_finish);
    let load_finished_bg = Arc::clone(&load_finished);
    let cancel_thread = std::thread::spawn(move || {
        let start = Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(5) {
            if load_finished_bg.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            if ctrl_bg.stage() == xlsx::LOAD_STAGE_OFFICE_CONVERT {
                std::thread::sleep(std::time::Duration::from_millis(80));
                if !load_finished_bg.load(std::sync::atomic::Ordering::Acquire) {
                    cancel_fired_bg.store(true, std::sync::atomic::Ordering::Release);
                    ctrl_bg.cancel();
                }
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    let t_cancel = Instant::now();
    let res = xlsx::load_diag_with_control(&path, Some(ctrl));
    load_finished.store(true, std::sync::atomic::Ordering::Release);
    let cancel_ms = t_cancel.elapsed().as_millis();
    let _ = cancel_thread.join();
    let fired_before_finish =
        cancel_fired_before_finish.load(std::sync::atomic::Ordering::Acquire);
    match res {
        Err(e) => {
            assert!(
                xlsx::is_load_cancelled_err(&e),
                "expected LOAD_CANCELLED, got: {e:#}"
            );
            assert!(
                fired_before_finish,
                "LOAD_CANCELLED returned even though cancel was not triggered before finish"
            );
            assert!(
                cancel_ms < 10_000,
                "mid-flight COM cancel took too long: {cancel_ms}ms"
            );
            eprintln!("[perf_xls_office] mid-flight COM cancel fired before completion and exited in {cancel_ms}ms");
        }
        Ok(_) => {
            // Distinguish genuine early completion (COM finished before the 80ms cancel fired)
            // from ignored cancellation!
            assert!(
                !fired_before_finish,
                "cancel fired before COM completion yet load_diag_with_control still returned Ok in {cancel_ms}ms"
            );
            eprintln!(
                "[perf_xls_office] COM completed before 80ms cancel armed ({cancel_ms}ms; deterministic cancel is covered by m5p3d2_1606_*)"
            );
        }
    }
}

#[test]
fn m5p3d2_1606_office_mid_conversion_cancel_fires_before_completion_and_exits_bounded() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controlled_cancel_probe.et");
    build_clean_xls(&path, 50);

    // 1. Deterministic mid-conversion cancel: hook blocks on a barrier inside LOAD_STAGE_OFFICE_CONVERT,
    //    guarantees cancel() fires while conversion is in-flight, and verifies LOAD_CANCELLED + bounded exit.
    let entered = Arc::new(Barrier::new(2));
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let finished_without_cancel = Arc::new(AtomicBool::new(false));
    let entered_hook = Arc::clone(&entered);
    let saw_cancel_hook = Arc::clone(&saw_cancel);
    let finished_hook = Arc::clone(&finished_without_cancel);

    let _hook_guard = xlsx::install_office_convert_hook(&path, move |_input, _norm, ctrl| {
        let ctrl = ctrl.expect("LoadControl must reach office conversion stage");
        assert_eq!(
            ctrl.stage(),
            xlsx::LOAD_STAGE_OFFICE_CONVERT,
            "hook must execute while LoadControl stage is LOAD_STAGE_OFFICE_CONVERT"
        );
        entered_hook.wait();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if ctrl.is_cancelled() {
                saw_cancel_hook.store(true, Ordering::Release);
                return Err(xlsx::LOAD_CANCELLED_ERR.to_string());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        finished_hook.store(true, Ordering::Release);
        Ok(())
    });

    let ctrl = Arc::new(xlsx::LoadControl::new());
    let ctrl_bg = Arc::clone(&ctrl);
    let entered_bg = Arc::clone(&entered);
    let cancel_t0 = Arc::new(std::sync::Mutex::new(None::<Instant>));
    let cancel_t0_bg = Arc::clone(&cancel_t0);

    let canceller = std::thread::spawn(move || {
        entered_bg.wait();
        assert_eq!(ctrl_bg.stage(), xlsx::LOAD_STAGE_OFFICE_CONVERT);
        *cancel_t0_bg.lock().unwrap() = Some(Instant::now());
        ctrl_bg.cancel();
    });

    let res = xlsx::load_diag_with_control(&path, Some(Arc::clone(&ctrl)));
    let cancel_exit = cancel_t0
        .lock()
        .unwrap()
        .expect("canceller must have fired")
        .elapsed();
    canceller.join().unwrap();

    assert!(
        saw_cancel.load(Ordering::Acquire),
        "cancellation MUST fire while conversion is still in-flight"
    );
    assert!(
        !finished_without_cancel.load(Ordering::Acquire),
        "conversion must not complete without observing cancel"
    );
    let err = res.expect_err("mid-conversion cancel must return Err, never Ok");
    assert!(
        xlsx::is_load_cancelled_err(&err),
        "expected LOAD_CANCELLED error, got: {err:#}"
    );
    assert!(
        cancel_exit < Duration::from_secs(2),
        "cancelled conversion must exit in bounded time, took {cancel_exit:?}"
    );
    drop(_hook_guard);

    // 2. Positive control through the exact same hook path: without cancel, a valid converted xlsx loads cleanly.
    let mut converted_wb = Workbook::new_blank();
    converted_wb.sheet_mut(0).name = "Data".into();
    converted_wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Text("ConvertedOK".into()),
            formula: None,
        },
    );
    let converted_template = dir.path().join("converted_template.xlsx");
    xlsx::save_atomic(&converted_template, &converted_wb).unwrap();
    let converted_bytes = std::fs::read(&converted_template).unwrap();
    let _ok_guard = xlsx::install_office_convert_hook(&path, move |_input, norm, ctrl| {
        assert_eq!(ctrl.unwrap().stage(), xlsx::LOAD_STAGE_OFFICE_CONVERT);
        std::fs::write(norm, &converted_bytes).map_err(|e| format!("{e}"))
    });
    let ctrl_ok = Arc::new(xlsx::LoadControl::new());
    let (loaded_wb, diag) = xlsx::load_diag_with_control(&path, Some(ctrl_ok)).unwrap();
    assert!(!diag.has_fatal(), "positive control fatal: {}", diag.summary());
    assert_eq!(
        loaded_wb.sheet(0).value(0, 0),
        Value::Text("ConvertedOK".into())
    );
}

#[cfg(windows)]
#[test]
#[ignore = "benchmarks against D:\\cellan-xls-perf\\corpus when present"]
fn benchmark_corpus_open_and_save_timings() {
    let corpus = Path::new(r"D:\cellan-xls-perf\corpus");
    if !corpus.is_dir() {
        eprintln!("corpus dir not found, skipping");
        return;
    }
    office_compat::enable();
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        ("fixture_real_excel.xls", None, true),
        ("fixture_metadata.xls", None, true),
        ("fixture_features.xls", None, true),
        ("fixture_real.xls", Some("test-pass"), false),
        ("simple_medium.xls", None, true),
        ("sparse_outlier.xls", None, false),
        ("wps_ext.xls", None, true),
        ("scattered_dv_cf.xls", None, true),
        ("rich_layout.xls", None, true),
        ("formula_heavy.xls", None, false),
        ("large_data.xls", None, false),
    ];
    for (name, pw, test_save) in cases {
        let src = corpus.join(name);
        if !src.is_file() {
            continue;
        }
        let work = dir.path().join(name);
        std::fs::copy(&src, &work).unwrap();
        let size_kb = std::fs::metadata(&work).unwrap().len() / 1024;
        let t0 = Instant::now();
        let res = match pw {
            Some(p) => xlsx::load_with_password_diag(&work, p),
            None => xlsx::load_diag(&work),
        };
        let open_ms = t0.elapsed().as_millis();
        match res {
            Ok((mut wb, diag)) => {
                let mode = match wb.office_source.as_ref() {
                    Some(s) if s.is_fast_native() => "fast-native",
                    Some(_) => "office-com",
                    None if wb.biff8_source.is_some() => "biff8-patch",
                    None => "native-plain",
                };
                let cells: usize = wb.sheets.iter().map(|s| s.len()).sum();
                let save_info = if test_save && !wb.load_incomplete {
                    // Edit an existing numeric constant cell when present (avoid overwriting header/filter cells).
                    let target_cell = wb.sheets.iter().enumerate().find_map(|(si, sh)| {
                        sh.iter().find_map(|(pos, c)| match (&c.value, &c.formula) {
                            (Value::Number(n), None) => Some((si, pos.row, pos.col, *n)),
                            _ => None,
                        })
                    });
                    if let Some((si, r, c, v)) = target_cell {
                        wb.sheets[si].set(
                            r,
                            c,
                            Cell {
                                value: Value::Number(v + 1.0),
                                formula: None,
                            },
                        );
                    } else {
                        wb.sheet_mut(0).set(
                            0,
                            0,
                            Cell {
                                value: Value::Text("bench-edit".into()),
                                formula: None,
                            },
                        );
                    }
                    let ts = Instant::now();
                    match xlsx::save_atomic_with_receipt(&work, &wb) {
                        Ok(_) => format!("{}ms", ts.elapsed().as_millis()),
                        Err(e) => format!("ERR({e})"),
                    }
                } else {
                    "-".into()
                };
                eprintln!(
                    "[corpus] {name:<24} {size_kb:>6}KB  mode={mode:<12} open={open_ms:>5}ms  save={save_info:<8} sheets={:<2} cells={cells:<7} fatal={} diag={}",
                    wb.sheets.len(),
                    diag.has_fatal(),
                    diag.summary()
                );
                assert!(
                    !diag.has_fatal(),
                    "unexpected fatal diagnostic on {name}: {diag:?}"
                );
            }
            Err(e) => panic!("failed to load {name}: {e:#}"),
        }
    }
}
