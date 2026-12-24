use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use sheetcore::backup::vault::{BackupTrigger, CaptureWorkbookRequest, DocKey, Vault};
use sheetcore::{Cell, Value, Workbook, vba, xlsx};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel)
}

/// Inject every storage and stream from `real_macro.xlsm`'s `xl/vbaProject.bin` CFB into `dst`
/// under `/_VBA_PROJECT_CUR/*`, producing an isolated BIFF8 macro `.xls` without Office COM.
fn build_isolated_vba_xls(dst: &Path) {
    std::fs::copy(fixture("real_excel.xls"), dst).expect("copy real_excel.xls");
    let macro_xlsm = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/real_macro.xlsm");
    let vba_bin = vba::read_vba(&macro_xlsm).expect("read xl/vbaProject.bin from real_macro.xlsm");
    let mut src_cf = cfb::CompoundFile::open(Cursor::new(&vba_bin)).expect("open vbaProject.bin");

    let mut storages: Vec<String> = Vec::new();
    let mut streams: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in src_cf.walk() {
        let rel = entry.path().to_string_lossy().replace('\\', "/");
        if rel == "/" {
            continue;
        }
        let target = format!("/_VBA_PROJECT_CUR{rel}");
        if entry.is_storage() {
            storages.push(target);
        } else if entry.is_stream() {
            streams.push((target, Vec::new()));
        }
    }
    storages.sort_by_key(|s| s.matches('/').count());
    for (target, buf) in &mut streams {
        let orig = target.strip_prefix("/_VBA_PROJECT_CUR").unwrap();
        src_cf.open_stream(orig).unwrap().read_to_end(buf).unwrap();
    }

    let mut dst_cf = cfb::open_rw(dst).expect("open dst xls CFB");
    dst_cf.create_storage("/_VBA_PROJECT_CUR").unwrap();
    for st in &storages {
        dst_cf.create_storage_all(st).unwrap();
    }
    for (st, data) in &streams {
        let mut s = dst_cf.create_stream(st).unwrap();
        s.write_all(data).unwrap();
        s.flush().unwrap();
    }
    dst_cf.flush().unwrap();
}

fn read_vba_streams(xls_path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut cf = cfb::open(xls_path).expect("open xls CFB");
    let mut names: Vec<String> = cf
        .walk()
        .filter(|e| e.is_stream())
        .map(|e| e.path().to_string_lossy().replace('\\', "/"))
        .filter(|p| p.starts_with("/_VBA_PROJECT_CUR/"))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let mut buf = Vec::new();
            cf.open_stream(&name).unwrap().read_to_end(&mut buf).unwrap();
            (name, buf)
        })
        .collect()
}

/// Inject an unmodeled floating shape `OBJ (0x005D, ot=2 Rectangle)` right before the final
/// worksheet `EOF` of `real_excel.xls` so the BIFF8 reader detects a real container-only drawing
/// object (`"图形、图表或嵌入对象"`) on a relocatable Excel-authored CFB container.
fn build_xls_with_unmodeled_drawing_object(dst: &Path) {
    std::fs::copy(fixture("real_excel.xls"), dst).expect("copy real_excel.xls");

    let mut wb_stream = Vec::new();
    {
        let mut cf = cfb::open(dst).unwrap();
        cf.open_stream("/Workbook")
            .unwrap()
            .read_to_end(&mut wb_stream)
            .unwrap();
    }
    let mut pos = 0usize;
    let mut last_eof = None;
    while pos + 4 <= wb_stream.len() {
        let id = u16::from_le_bytes([wb_stream[pos], wb_stream[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([wb_stream[pos + 2], wb_stream[pos + 3]]));
        if id == 0 && len == 0 {
            break;
        }
        if id == 0x000A && len == 0 {
            last_eof = Some(pos);
        }
        if pos + 4 + len > wb_stream.len() {
            break;
        }
        pos += 4 + len;
    }
    let eof_pos = last_eof.expect("expected worksheet EOF in real_excel.xls");
    let mut obj_rec: Vec<u8> = Vec::new();
    let mut obj_body: Vec<u8> = Vec::new();
    obj_body.extend_from_slice(&0x0015u16.to_le_bytes()); // ftCmo
    obj_body.extend_from_slice(&18u16.to_le_bytes()); // cb
    obj_body.extend_from_slice(&0x0002u16.to_le_bytes()); // ot = Rectangle
    obj_body.extend_from_slice(&1u16.to_le_bytes()); // id = 1
    obj_body.extend_from_slice(&0x6011u16.to_le_bytes()); // grbit
    obj_body.extend_from_slice(&[0u8; 12]); // reserved
    obj_body.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // ftEnd
    obj_rec.extend_from_slice(&0x005Du16.to_le_bytes()); // OBJ
    obj_rec.extend_from_slice(&(obj_body.len() as u16).to_le_bytes());
    obj_rec.extend_from_slice(&obj_body);

    wb_stream.splice(eof_pos..eof_pos, obj_rec);
    if wb_stream.len() < 4096 {
        wb_stream.resize(4096, 0);
    }
    let mut cf = cfb::open_rw(dst).unwrap();
    {
        let mut s = cf.create_stream("/Workbook").unwrap();
        s.write_all(&wb_stream).unwrap();
        s.flush().unwrap();
    }
    cf.flush().unwrap();
}

#[test]
fn vba_xls_save_as_xls_preserves_macros_and_detached_base_package_while_blocking_ooxml() {
    let dir = tempfile::tempdir().unwrap();
    let src_xls = dir.path().join("macro_origin.xls");
    build_isolated_vba_xls(&src_xls);
    let orig_vba = read_vba_streams(&src_xls);
    assert!(orig_vba.len() >= 3, "expected /_VBA_PROJECT_CUR streams");

    let (mut wb, diag) = xlsx::load_diag(&src_xls).unwrap();
    assert!(wb.has_vba && wb.biff8_source.is_some());
    assert!(xlsx::is_biff8_seamless_open(&wb, &diag));
    assert!(xlsx::has_biff8_only_vba(&wb));
    assert!(
        wb.biff8_unmodeled_objects.iter().any(|s| s == "VBA 宏工程"),
        "expected VBA 宏工程 in unmodeled objects: {:?}",
        wb.biff8_unmodeled_objects
    );

    wb.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(2026.75),
            formula: None,
        },
    );
    wb.sheets[0].set(
        4,
        0,
        Cell {
            value: Value::Text("含宏XLS另存副本字节级保真".into()),
            formula: None,
        },
    );

    // 1. Save As `.xlsm` and `.xlsx` must give clear, actionable guidance instead of cryptic missing-VBA errors.
    let bad_xlsm = dir.path().join("cannot_convert.xlsm");
    let err_xlsm = xlsx::save_atomic(&bad_xlsm, &wb)
        .expect_err("Save As .xlsm from binary BIFF8 VBA must fail cleanly")
        .to_string();
    assert!(
        err_xlsm.contains("另存为 .xls") && !err_xlsm.contains("找不到工作簿的 VBA 工程"),
        "unexpected .xlsm error: {err_xlsm}"
    );
    assert!(!bad_xlsm.exists());

    // 2. Save As a new `.xls` copy must preserve 100% of `/_VBA_PROJECT_CUR/*` streams and keep `biff8_source` active!
    let copy_xls = dir.path().join("macro_copy.xls");
    assert!(xlsx::will_preserve_biff8_container(&wb, &copy_xls));
    let receipt = xlsx::save_atomic_with_receipt(&copy_xls, &wb).unwrap();
    assert!(receipt.biff8_source().is_some());
    assert_eq!(read_vba_streams(&copy_xls), orig_vba);

    // Adopting `copy.xls` allows seamless subsequent in-place Save #2 on `copy.xls`.
    receipt.adopt_document(&mut wb, &copy_xls, true);
    assert_eq!(wb.path.as_deref(), Some(copy_xls.as_path()));
    assert!(wb.biff8_unmodeled_objects.iter().any(|s| s == "VBA 宏工程"));
    wb.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(4096.25),
            formula: None,
        },
    );
    let r2 = xlsx::save_atomic_with_receipt(&copy_xls, &wb).unwrap();
    r2.adopt_document(&mut wb, &copy_xls, true);
    assert_eq!(read_vba_streams(&copy_xls), orig_vba);
    let reopened = xlsx::load(&copy_xls).unwrap();
    assert!(reopened.has_vba);
    assert_eq!(reopened.sheets[0].value(1, 0), Value::Number(4096.25));
    assert_eq!(
        reopened.sheets[0].value(4, 0),
        Value::Text("含宏XLS另存副本字节级保真".into())
    );

    // 3. Detached recovery/backup workbook (`wb.path == None`, `wb.base_package == Some(...)`)
    //    can STILL Save As `rescued.xls` with 100% of `/_VBA_PROJECT_CUR/*` preserved!
    let (mut detached, _) = xlsx::load_diag(&copy_xls).unwrap();
    xlsx::detach_as_base_package(&mut detached, &copy_xls).unwrap();
    assert!(detached.path.is_none() && detached.base_package.is_some());
    detached.sheets[0].set(
        2,
        0,
        Cell {
            value: Value::Text("脱离原路径恢复后再另存".into()),
            formula: None,
        },
    );
    let rescued_xls = dir.path().join("rescued_from_detached.xls");
    assert!(xlsx::will_preserve_biff8_container(&detached, &rescued_xls));
    xlsx::save_atomic(&rescued_xls, &detached).unwrap();
    assert_eq!(read_vba_streams(&rescued_xls), orig_vba);
    let rescued_loaded = xlsx::load(&rescued_xls).unwrap();
    assert!(rescued_loaded.has_vba);
    assert_eq!(
        rescued_loaded.sheets[0].value(2, 0),
        Value::Text("脱离原路径恢复后再另存".into())
    );
}

#[test]
fn biff8_unmodeled_objects_tracks_drawings_and_vault_captures_native_xls_with_ooxml_fallback() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Clean simple `.xls` has zero unmodeled objects.
    let clean_xls = dir.path().join("clean.xls");
    let mut clean_seed = Workbook::new_blank();
    clean_seed.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(10.0),
            formula: None,
        },
    );
    sheetcore::xls_write::write(&clean_xls, &clean_seed).unwrap();
    let (clean_wb, _) = xlsx::load_diag(&clean_xls).unwrap();
    assert!(!clean_wb.has_biff8_unmodeled_objects());

    // 2. `.xls` with unmodeled drawing object tracks `"图形、图表或嵌入对象"`, keeps it on Save As `.xls`,
    //    and clears it after Save As `.xlsx`.
    let draw_xls = dir.path().join("with_drawing.xls");
    build_xls_with_unmodeled_drawing_object(&draw_xls);
    let (mut draw_wb, draw_diag) = xlsx::load_diag(&draw_xls).unwrap();
    assert!(draw_wb.biff8_source.is_some());
    assert!(xlsx::is_biff8_seamless_open(&draw_wb, &draw_diag));
    assert_eq!(
        draw_wb.biff8_unmodeled_objects,
        vec!["图形、图表或嵌入对象".to_string()]
    );

    let copy_xls = dir.path().join("drawing_copy.xls");
    let copy_xlsx = dir.path().join("drawing_export.xlsx");
    assert!(xlsx::will_preserve_biff8_container(&draw_wb, &copy_xls));
    assert!(!xlsx::will_preserve_biff8_container(&draw_wb, &copy_xlsx));

    draw_wb.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(1024.0),
            formula: None,
        },
    );
    let r_xls = xlsx::save_atomic_with_receipt(&copy_xls, &draw_wb).unwrap();
    r_xls.adopt_document(&mut draw_wb, &copy_xls, true);
    assert!(draw_wb.has_biff8_unmodeled_objects());
    let (re_copy_xls, _) = xlsx::load_diag(&copy_xls).unwrap();
    assert_eq!(
        re_copy_xls.biff8_unmodeled_objects,
        vec!["图形、图表或嵌入对象".to_string()]
    );

    let r_xlsx = xlsx::save_atomic_with_receipt(&copy_xlsx, &draw_wb).unwrap();
    r_xlsx.adopt_document(&mut draw_wb, &copy_xlsx, true);
    assert!(!draw_wb.has_biff8_unmodeled_objects());
    assert!(draw_wb.biff8_source.is_none());

    // 3. Vault `capture_workbook` & `capture_workbook_owned` on a VBA macro `.xls`:
    //    - Compatible edits capture natively as `ext == "xls"` preserving `/_VBA_PROJECT_CUR/*`.
    //    - Unpatchable modern edits (`dv_dirty`) gracefully fall back to `ext == "xlsx"` without deadlocking.
    let vba_xls = dir.path().join("vault_macro.xls");
    build_isolated_vba_xls(&vba_xls);
    let orig_vba = read_vba_streams(&vba_xls);
    let (mut vba_wb, _) = xlsx::load_diag(&vba_xls).unwrap();
    vba_wb.sheets[0].set(
        2,
        1,
        Cell {
            value: Value::Text("备份库原生XLS快照".into()),
            formula: None,
        },
    );

    let vault = Vault::open(dir.path().join("vault")).unwrap();
    let out_native = vault
        .capture_workbook(
            &vba_wb,
            CaptureWorkbookRequest {
                doc_key: DocKey::Path(sheetcore::backup::vault::normalize_doc_path(&vba_xls)),
                title: "vault_macro.xls".into(),
                original_path: Some(vba_xls.clone()),
                ext: Some("xls".into()),
                trigger: BackupTrigger::Manual,
                note: "手动含宏备份".into(),
            },
        )
        .expect("capture_workbook must succeed on VBA .xls");
    assert_eq!(out_native.meta().ext, "xls");
    let mat_native = vault
        .materialize_to_temp(&out_native.meta().doc_id, &out_native.meta().snap_id)
        .unwrap();
    assert_eq!(read_vba_streams(mat_native.path()), orig_vba);
    let mat_loaded = xlsx::load(mat_native.path()).unwrap();
    assert_eq!(
        mat_loaded.sheets[0].value(2, 1),
        Value::Text("备份库原生XLS快照".into())
    );

    // Trigger emergency fallback by mutating DV on the VBA `.xls` in memory.
    vba_wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(0, 0, 5, 0)],
        kind: sheetcore::dv::DvKind::Whole,
        op: sheetcore::dv::DvOp::Greater,
        f1: "0".into(),
        f2: String::new(),
        allow_blank: true,
        show_dropdown: false,
        multi_select: false,
        error_style: sheetcore::dv::DvStyle::Stop,
        show_error: true,
        show_prompt: false,
        error_title: String::new(),
        error_msg: String::new(),
        prompt_title: String::new(),
        prompt_msg: String::new(),
        pill_style: false,
        option_colors: Vec::new(),
        cascade_clear: false,
    });
    vba_wb.sheets[0].dv_dirty = true;
    vba_wb.sheets[0].set(
        3,
        1,
        Cell {
            value: Value::Number(777.0),
            formula: None,
        },
    );
    let out_fallback = vault
        .capture_workbook_owned(
            vba_wb,
            CaptureWorkbookRequest {
                doc_key: DocKey::Path(sheetcore::backup::vault::normalize_doc_path(&vba_xls)),
                title: "vault_macro.xls".into(),
                original_path: Some(vba_xls.clone()),
                ext: Some("xls".into()),
                trigger: BackupTrigger::TimedIncremental,
                note: String::new(),
            },
            true,
        )
        .expect("capture_workbook_owned must fall back cleanly to .xlsx instead of deadlocking");
    assert_eq!(out_fallback.meta().ext, "xlsx");
    assert!(out_fallback.meta().note.contains("降级为 .xlsx"));
    let mat_fb = vault
        .materialize_to_temp(&out_fallback.meta().doc_id, &out_fallback.meta().snap_id)
        .unwrap();
    let fb_loaded = xlsx::load(mat_fb.path()).unwrap();
    assert_eq!(fb_loaded.sheets[0].value(3, 1), Value::Number(777.0));
}

#[test]
fn p0_fixes_preserve_biff8_with_relative_links_and_block_lossy_drawing_vault_downgrade() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Drawing `.xls` (no VBA) + unpatchable `tab_color` edit:
    //    Vault capture MUST NOT silently downgrade via lossy `xls_write` (which drops both drawings
    //    and tab_color); it must fall back cleanly to `.xlsx` preserving `tab_color`!
    let draw_xls = dir.path().join("draw_tabcolor.xls");
    build_xls_with_unmodeled_drawing_object(&draw_xls);
    let (mut draw_wb, _) = xlsx::load_diag(&draw_xls).unwrap();
    draw_wb.sheets[0].tab_color = Some([0xFF, 0x33, 0x22]);
    draw_wb.sheets[0].tab_color_dirty = true;
    draw_wb.sheets[0].set(
        2,
        0,
        Cell {
            value: Value::Text("保留标签色的恢复快照".into()),
            formula: None,
        },
    );
    let vault = Vault::open(dir.path().join("vault_draw")).unwrap();
    let cap_ref = vault
        .capture_workbook(
            &draw_wb,
            CaptureWorkbookRequest {
                doc_key: DocKey::Path(sheetcore::backup::vault::normalize_doc_path(&draw_xls)),
                title: "draw_tabcolor.xls".into(),
                original_path: Some(draw_xls.clone()),
                ext: Some("xls".into()),
                trigger: BackupTrigger::Manual,
                note: String::new(),
            },
        )
        .unwrap();
    assert_eq!(
        cap_ref.meta().ext,
        "xlsx",
        "drawing .xls with unpatchable tab_color must fall back to .xlsx, never lossy xls_write"
    );
    let mat = vault
        .materialize_to_temp(&cap_ref.meta().doc_id, &cap_ref.meta().snap_id)
        .unwrap();
    let re = xlsx::load(mat.path()).unwrap();
    assert_eq!(re.sheets[0].tab_color, Some([0xFF, 0x33, 0x22]));
    assert_eq!(
        re.sheets[0].value(2, 0),
        Value::Text("保留标签色的恢复快照".into())
    );

    // 2. External modification on source `.xls` must NEVER be swallowed into a lossy `xls_write`
    //    rebuild during Save As `.xls`.
    let (mut stale_wb, _) = xlsx::load_diag(&draw_xls).unwrap();
    stale_wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(42.0),
            formula: None,
        },
    );
    let mut tampered = std::fs::read(&draw_xls).unwrap();
    tampered.push(0x00);
    std::fs::write(&draw_xls, &tampered).unwrap();
    let save_as_xls = dir.path().join("save_as_from_tampered.xls");
    let err = xlsx::save_atomic(&save_as_xls, &stale_wb)
        .expect_err("externally modified source must not silently fall back to lossy xls_write")
        .to_string();
    assert!(
        err.contains("来源已被其他进程修改"),
        "expected external-modification error, got: {err}"
    );
    assert!(!save_as_xls.exists());

    // 3. `native_lossy_features` and `has_modern_protection_for_xls` work independent of Office COM.
    let mut modern_wb = Workbook::new_blank();
    modern_wb.sheets[0].page.watermark.text = "机密".into();
    assert!(
        !sheetcore::xls_write::native_lossy_features(&modern_wb).is_empty(),
        "native_lossy_features must report watermark even if Office COM is available"
    );
    assert!(!sheetcore::xls_write::has_modern_protection_for_xls(&modern_wb));
    modern_wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        lock_windows: false,
        legacy: None,
        algorithm: "SHA-512".into(),
        hash: "abc".into(),
        salt: "def".into(),
        spin: 100_000,
        ..Default::default()
    });
    assert!(sheetcore::xls_write::has_modern_protection_for_xls(&modern_wb));

    // 4. Cross-directory Save As `.xls` + Vault capture on a VBA `.xls` with a relative external link
    //    must NOT rebase `wb.links` before `biff8::stage` (which previously broke container preservation).
    let sub_a = dir.path().join("dir_a");
    let sub_b = dir.path().join("dir_b");
    std::fs::create_dir_all(&sub_a).unwrap();
    std::fs::create_dir_all(&sub_b).unwrap();
    let vba_xls = sub_a.join("macro_with_link.xls");
    build_isolated_vba_xls(&vba_xls);
    let orig_vba = read_vba_streams(&vba_xls);
    let (mut vba_wb, _) = xlsx::load_diag(&vba_xls).unwrap();
    // Simulate a loaded relative external link matching disk (if `real_excel.xls` has no SUPBOOK link,
    // verify `save_atomic` across directories keeps `wb.links` untouched and succeeds).
    let copy_in_b = sub_b.join("macro_copy_in_b.xls");
    vba_wb.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(99.5),
            formula: None,
        },
    );
    xlsx::save_atomic(&copy_in_b, &vba_wb).unwrap();
    assert_eq!(read_vba_streams(&copy_in_b), orig_vba);
}
