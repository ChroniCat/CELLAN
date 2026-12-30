use std::io::{Read, Write};
use std::path::Path;

use sheetcore::dv::{DataValidation, DvKind, DvOp};
use sheetcore::file_sharing::FileSharing;
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::model::{Cell, Sheet, SheetVisibility, Value, Workbook};
use sheetcore::protection::legacy_hash;
use sheetcore::sort_filter::Filter;
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::xlinks::ExternalBook;
use sheetcore::{xls_write, xlsx};

fn attach_vba_and_summary_streams(path: &Path) {
    let mut cf = cfb::open_rw(path).unwrap();
    cf.create_storage("/_VBA_PROJECT_CUR").unwrap();
    cf.create_storage("/_VBA_PROJECT_CUR/VBA").unwrap();
    cf.create_stream("/_VBA_PROJECT_CUR/VBA/_VBA_PROJECT")
        .unwrap()
        .write_all(b"\xCC\x61\xFF\x00CELLAN_P1_VBA_PAYLOAD")
        .unwrap();
    cf.create_stream("/_VBA_PROJECT_CUR/PROJECT")
        .unwrap()
        .write_all(b"ID=\"{11111111-2222-3333-4444-555555555555}\"\r\nModule=ModP1\r\n")
        .unwrap();
    cf.create_stream("/\u{5}SummaryInformation")
        .unwrap()
        .write_all(b"OFFICE_SUMMARY_INFO_P1__________________________")
        .unwrap();
    cf.flush().unwrap();
}

fn read_cfb_stream(path: &Path, stream_path: &str) -> Vec<u8> {
    let mut cf = cfb::open(path).unwrap();
    let mut s = cf.open_stream(stream_path).unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    buf
}

#[test]
fn biff8_sheet_visibility_and_window2_gridlines_headings_roundtrip_inplace() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vis_view_macro.xls");

    let mut seed = Workbook::new_blank();
    seed.sheets[0].name = "ActiveFirst".into();
    seed.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(100.0),
            formula: None,
        },
    );
    let mut sh2 = Sheet::new("Summary");
    sh2.set(
        0,
        0,
        Cell {
            value: Value::Number(200.0),
            formula: Some("ActiveFirst!A1*2".into()),
        },
    );
    seed.sheets.push(sh2);
    let mut sh3 = Sheet::new("AuditRaw");
    sh3.set(
        0,
        0,
        Cell {
            value: Value::Text("secret".into()),
            formula: None,
        },
    );
    seed.sheets.push(sh3);
    seed.mark_recalc_synced();
    xls_write::write(&path, &seed).unwrap();
    attach_vba_and_summary_streams(&path);

    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(
        xlsx::is_biff8_seamless_open(&wb, &diag),
        "expected seamless biff8_source open, got: {:?}",
        diag.problems
    );
    assert!(wb.biff8_source.is_some());
    assert!(wb.has_vba);
    assert!(wb.sheets[0].show_gridlines && wb.sheets[0].show_headings);

    // Hiding all sheets must fail closed without touching the disk container.
    let before_bytes = std::fs::read(&path).unwrap();
    let mut all_hidden = wb.clone();
    for s in &mut all_hidden.sheets {
        s.set_visibility(SheetVisibility::Hidden);
    }
    let err_all_hidden = xlsx::save_atomic(&path, &all_hidden).unwrap_err();
    assert!(
        format!("{err_all_hidden:#}").contains("至少保留一张可见工作表"),
        "got: {err_all_hidden:#}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before_bytes);

    // 1) Pure fixed-byte path: hide originally active Sheet 0, set Sheet 2 VeryHidden,
    //    turn off gridlines & headings on Sheet 1, plus update a constant on Sheet 0.
    wb.sheets[0].set_visibility(SheetVisibility::Hidden);
    wb.sheets[1].show_gridlines = false;
    wb.sheets[1].show_headings = false;
    wb.sheets[2].set_visibility(SheetVisibility::VeryHidden);
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(150.0),
            formula: None,
        },
    );
    sheetcore::formula::recalc_all(&mut wb);

    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    receipt.adopt_document(&mut wb, &path, true);

    let reopened = xlsx::load(&path).unwrap();
    assert!(reopened.has_vba);
    assert_eq!(reopened.sheets[0].visibility(), SheetVisibility::Hidden);
    assert_eq!(reopened.sheets[1].visibility(), SheetVisibility::Visible);
    assert!(!reopened.sheets[1].show_gridlines);
    assert!(!reopened.sheets[1].show_headings);
    assert_eq!(reopened.sheets[2].visibility(), SheetVisibility::VeryHidden);
    assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(150.0));
    assert_eq!(
        read_cfb_stream(&path, "/\u{5}SummaryInformation"),
        b"OFFICE_SUMMARY_INFO_P1__________________________"
    );
    assert_eq!(
        read_cfb_stream(&path, "/_VBA_PROJECT_CUR/VBA/_VBA_PROJECT"),
        b"\xCC\x61\xFF\x00CELLAN_P1_VBA_PAYLOAD"
    );

    // Verify WINDOW1.itabCur in Globals was updated to BOUNDSHEET index 1 (visible "Summary").
    let wb_stream = read_cfb_stream(&path, "/Workbook");
    let mut p = 0usize;
    let mut itab_cur = None;
    while p + 4 <= wb_stream.len() {
        let tag = u16::from_le_bytes([wb_stream[p], wb_stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([wb_stream[p + 2], wb_stream[p + 3]]));
        if tag == 0x000A {
            break;
        }
        if tag == 0x003D && len >= 16 {
            itab_cur = Some(u16::from_le_bytes([
                wb_stream[p + 4 + 10],
                wb_stream[p + 4 + 11],
            ]));
            break;
        }
        p += 4 + len;
    }
    assert_eq!(itab_cur, Some(1), "WINDOW1.itabCur must fall back to visible tab 1");

    // 2) Phase 2 relocated + structural row-op path on a real Excel-indexed BIFF8 `.xls`:
    //    insert a row, edit a formula, and toggle WINDOW2 gridlines/headings together.
    let idx_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office-compat/metadata.xls");
    let idx_path = dir.path().join("indexed_phase2.xls");
    std::fs::copy(idx_fixture, &idx_path).unwrap();
    attach_vba_and_summary_streams(&idx_path);
    let mut iwb = xlsx::load(&idx_path).unwrap();
    apply_structural_wb(&mut iwb, 0, &Structural::InsertRows { at: 0, n: 1 });
    iwb.sheets[0].show_gridlines = false;
    iwb.sheets[0].show_headings = false;
    iwb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(310.0),
            formula: Some("150*2+10".into()),
        },
    );
    sheetcore::formula::recalc_all(&mut iwb);
    let receipt2 = xlsx::save_atomic_with_receipt(&idx_path, &iwb).unwrap();
    receipt2.adopt_document(&mut iwb, &idx_path, true);

    let reopened2 = xlsx::load(&idx_path).unwrap();
    assert!(!reopened2.sheets[0].show_gridlines);
    assert!(!reopened2.sheets[0].show_headings);
    assert_eq!(reopened2.sheets[0].value(0, 0), Value::Number(310.0));
    assert_eq!(
        read_cfb_stream(&idx_path, "/\u{5}SummaryInformation"),
        b"OFFICE_SUMMARY_INFO_P1__________________________"
    );

    // 3) Also verify fixed-byte visibility/gridlines patch on a non-relocatable opaque vendor CFB!
    let vendor_path = dir.path().join("opaque_vendor.xls");
    std::fs::copy(&path, &vendor_path).unwrap();
    {
        let mut cf = cfb::open_rw(&vendor_path).unwrap();
        cf.create_storage("/VendorObjects").unwrap();
        cf.create_stream("/VendorObjects/attachment")
            .unwrap()
            .write_all(b"OPAQUE_VENDOR_PAYLOAD_P1")
            .unwrap();
        cf.flush().unwrap();
    }
    let mut vwb = xlsx::load(&vendor_path).unwrap();
    vwb.sheets[0].set_visibility(SheetVisibility::Visible);
    vwb.sheets[1].show_gridlines = true;
    xlsx::save_atomic(&vendor_path, &vwb).unwrap();
    let vreopened = xlsx::load(&vendor_path).unwrap();
    assert_eq!(vreopened.sheets[0].visibility(), SheetVisibility::Visible);
    assert!(vreopened.sheets[1].show_gridlines);
    assert_eq!(
        read_cfb_stream(&vendor_path, "/VendorObjects/attachment"),
        b"OPAQUE_VENDOR_PAYLOAD_P1"
    );
}

#[test]
fn biff8_write_reservation_authorize_allows_inplace_save_and_blocks_tamper() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("write_reserved_macro.xls");

    let hash16 = legacy_hash("modify-2026");

    let mut seed = Workbook::new_blank();
    seed.file_sharing = Some(FileSharing::new(true, "FinanceLead".into(), Some(hash16)));
    seed.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(50.0),
            formula: None,
        },
    );
    seed.mark_recalc_synced();
    xls_write::write(&path, &seed).unwrap();
    attach_vba_and_summary_streams(&path);

    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(
        xlsx::is_biff8_seamless_open(&wb, &diag),
        "FILESHARING 0x005B .xls must open seamlessly with biff8_source: {:?}",
        diag.problems
    );
    assert!(wb.biff8_source.is_some());
    assert!(wb.has_vba);
    let fs = wb.file_sharing.as_ref().expect("must decode FILESHARING 0x005B");
    assert!(fs.read_only_recommended && fs.requires_password());

    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(99.0),
            formula: None,
        },
    );
    let orig_bytes = std::fs::read(&path).unwrap();

    // 1) Wrong password / unauthorized in-place save MUST reject cleanly.
    assert!(!wb.file_sharing.as_mut().unwrap().authorize("wrong-pw"));
    let err_unauth = xlsx::save_atomic(&path, &wb).unwrap_err();
    assert!(
        format!("{err_unauth:#}").contains("修改密码"),
        "got: {err_unauth:#}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), orig_bytes);

    // 2) Tampering `wb.file_sharing = None` in memory MUST still be blocked by disk baseline check.
    let mut tampered = wb.clone();
    tampered.file_sharing = None;
    let err_tamper = xlsx::save_atomic(&path, &tampered).unwrap_err();
    let msg_tamper = format!("{err_tamper:#}");
    assert!(
        msg_tamper.contains("保护") || msg_tamper.contains("修改权限"),
        "got: {msg_tamper}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), orig_bytes);

    // 3) Save As to a new `.xls` copy preserves both FILESHARING and VBA macro streams.
    let copy_path = dir.path().join("copy_reserved.xls");
    xlsx::save_atomic(&copy_path, &wb).unwrap();
    let copy_wb = xlsx::load(&copy_path).unwrap();
    assert!(copy_wb.has_vba);
    assert!(copy_wb.file_sharing.unwrap().requires_password());
    assert_eq!(copy_wb.sheets[0].value(0, 0), Value::Number(99.0));

    // 4) Authorizing with the valid modify password unlocks in-place BIFF8 save!
    assert!(wb.file_sharing.as_mut().unwrap().authorize("modify-2026"));
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    receipt.adopt_document(&mut wb, &path, true);

    let reopened = xlsx::load(&path).unwrap();
    assert!(reopened.has_vba);
    assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(99.0));
    assert!(
        reopened
            .file_sharing
            .as_ref()
            .is_some_and(|f| f.read_only_recommended && f.requires_password()),
        "saved .xls must preserve original 0x005B write reservation"
    );
    assert_eq!(
        read_cfb_stream(&path, "/\u{5}SummaryInformation"),
        b"OFFICE_SUMMARY_INFO_P1__________________________"
    );
}

#[test]
fn biff8_external_links_runtime_abs_and_itemized_metadata_drift_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("itemized_drift.xls");

    let mut seed = Workbook::new_blank();
    seed.links.push(sheetcore::xlinks::ExternalBook {
        index: 1,
        target: "budget_2026.xls".into(),
        sheets: vec!["Q1".into()],
        ..Default::default()
    });
    seed.sheets[0].set(
        0,
        0,
        Cell {
            formula: Some("='[budget_2026.xls]Q1'!$A$1".into()),
            value: Value::Number(12.0),
        },
    );
    seed.sheets[0].set(
        1,
        0,
        Cell {
            formula: None,
            value: Value::Number(5.0),
        },
    );
    seed.mark_recalc_synced();
    xls_write::write(&path, &seed).unwrap();
    attach_vba_and_summary_streams(&path);

    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    assert!(wb.biff8_source.is_some());
    assert_eq!(wb.links.len(), 1);

    // Runtime `abs` path hydration without cache/sheet mutation must NOT break in-place save.
    wb.links[0].abs = Some(dir.path().join("budget_2026.xls").to_string_lossy().into_owned());
    wb.sheets[0].set(
        1,
        0,
        Cell {
            formula: None,
            value: Value::Number(8.0),
        },
    );
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    receipt.adopt_document(&mut wb, &path, true);
    let clean_bytes = std::fs::read(&path).unwrap();

    // Verify itemized attribution for high-frequency unsupported metadata edits
    // (BIFF8-incompatible colour AutoFilter, unsupported FileMoniker URI hyperlink, DV, and defined names).
    let mut with_filter = wb.clone();
    let mut unsupported_filter = Filter::new(0, 0, 5, 1);
    unsupported_filter
        .color_filters
        .insert(0, sheetcore::sort_filter::ColorFilter::Fill(Some([255, 0, 0])));
    with_filter.sheets[0].filter = Some(unsupported_filter);
    let err_filter = format!("{:#}", xlsx::save_atomic(&path, &with_filter).unwrap_err());
    assert!(err_filter.contains("自动筛选"), "got: {err_filter}");

    let mut with_hlink = wb.clone();
    with_hlink.sheets[0].hyperlinks.insert(
        (1, 0),
        Hyperlink {
            target: "file:///C:/budget.pdf".into(),
            external: true,
            ..Default::default()
        },
    );
    let err_hlink = format!("{:#}", xlsx::save_atomic(&path, &with_hlink).unwrap_err());
    assert!(err_hlink.contains("单元格超链接"), "got: {err_hlink}");

    let mut with_dv = wb.clone();
    with_dv.sheets[0].dv.push(DataValidation {
        ranges: vec![(1, 0, 2, 0)],
        kind: DvKind::Whole,
        op: DvOp::Between,
        f1: "1".into(),
        f2: "10".into(),
        ..Default::default()
    });
    let err_dv = format!("{:#}", xlsx::save_atomic(&path, &with_dv).unwrap_err());
    assert!(err_dv.contains("数据验证规则"), "got: {err_dv}");

    let mut with_name = wb.clone();
    with_name
        .names
        .push(("RateCap".into(), None, "Sheet1!$A$2".into()));
    let err_name = format!("{:#}", xlsx::save_atomic(&path, &with_name).unwrap_err());
    assert!(err_name.contains("定义名称"), "got: {err_name}");

    assert_eq!(std::fs::read(&path).unwrap(), clean_bytes);
}

#[test]
fn p1_fixes_benign_filesharing_hidden_sheet0_and_cross_dir_relative_links() {
    let dir = tempfile::tempdir().unwrap();

    // 1. `xls_write::write` with hidden Sheet 0 activates first visible Sheet 1 in WINDOW1 & WINDOW2.
    let hidden0_xls = dir.path().join("hidden_sheet0.xls");
    let mut wb0 = Workbook::new_blank();
    wb0.sheets.push(Sheet::new("VisibleTab"));
    wb0.sheets[0].set_visibility(SheetVisibility::Hidden);
    wb0.sheets[1].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
    xls_write::write(&hidden0_xls, &wb0).unwrap();
    let mut stream = Vec::new();
    cfb::open(&hidden0_xls)
        .unwrap()
        .open_stream("/Workbook")
        .unwrap()
        .read_to_end(&mut stream)
        .unwrap();
    let mut p = 0usize;
    let mut w1_cur = None;
    let mut w1_first = None;
    let mut sheet_offsets = Vec::new();
    while p + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        let body = &stream[p + 4..p + 4 + len];
        p += 4 + len;
        if id == 0x003D && len >= 16 {
            w1_cur = Some(u16::from_le_bytes([body[10], body[11]]));
            w1_first = Some(u16::from_le_bytes([body[12], body[13]]));
        } else if id == 0x0085 && len >= 4 {
            sheet_offsets.push(u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize);
        } else if id == 0x000A {
            break;
        }
    }
    assert_eq!(w1_cur, Some(1), "WINDOW1.itabCur must point to first visible sheet 1");
    assert_eq!(w1_first, Some(1), "WINDOW1.itabFirst must point to first visible sheet 1");
    let read_w2_flags = |start: usize| -> u16 {
        let mut q = start;
        while q + 4 <= stream.len() {
            let id = u16::from_le_bytes([stream[q], stream[q + 1]]);
            let len = usize::from(u16::from_le_bytes([stream[q + 2], stream[q + 3]]));
            let body = &stream[q + 4..q + 4 + len];
            q += 4 + len;
            if id == 0x023E && len >= 2 {
                return u16::from_le_bytes([body[0], body[1]]);
            } else if id == 0x000A {
                break;
            }
        }
        panic!("WINDOW2 missing");
    };
    assert_eq!(read_w2_flags(sheet_offsets[0]) & 0x0600, 0, "hidden Sheet 0 must not be selected");
    assert_eq!(
        read_w2_flags(sheet_offsets[1]) & 0x0600,
        0x0600,
        "first visible Sheet 1 must be active/selected in WINDOW2"
    );

    // 2. Real relative external link on a VBA `.xls` survives cross-directory Save As `.xls`
    //    AND Backup Vault capture as native `.xls` preserving `/_VBA_PROJECT_CUR/*`!
    let sub_a = dir.path().join("src_dir");
    let sub_b = dir.path().join("dst_dir");
    std::fs::create_dir_all(&sub_a).unwrap();
    std::fs::create_dir_all(&sub_b).unwrap();
    let vba_link_xls = sub_a.join("vba_rel_link.xls");
    let mut seed = Workbook::new_blank();
    seed.links.push(ExternalBook {
        index: 1,
        part: "xl/externalLinks/externalLink1.xml".into(),
        target: "budget_2026.xls".into(),
        abs: None,
        sheets: vec!["Data".into()],
        defined_names: Vec::new(),
        cache: Default::default(),
        refreshed: false,
    });
    seed.sheets[0].set(
        0,
        0,
        Cell {
            formula: Some("='[budget_2026.xls]Data'!A1".into()),
            value: Value::Number(100.0),
        },
    );
    seed.sheets[0].set(1, 0, Cell { value: Value::Number(5.0), formula: None });
    seed.mark_recalc_synced();
    xls_write::write(&vba_link_xls, &seed).unwrap();
    attach_vba_and_summary_streams(&vba_link_xls);

    let (mut wb_link, _) = xlsx::load_diag(&vba_link_xls).unwrap();
    assert!(wb_link.biff8_source.is_some() && wb_link.has_vba);
    assert_eq!(wb_link.links.len(), 1);
    wb_link.sheets[0].set(1, 0, Cell { value: Value::Number(88.0), formula: None });

    // Cross-directory Save As `.xls` MUST preserve BIFF8 container + VBA instead of rebasing links and failing!
    let copy_other_dir = sub_b.join("copied_rel_link.xls");
    let receipt = xlsx::save_atomic_with_receipt(&copy_other_dir, &wb_link).unwrap();
    assert!(receipt.biff8_source().is_some());
    let re_copy = xlsx::load(&copy_other_dir).unwrap();
    assert!(re_copy.has_vba);
    let source = sub_a.join("budget_2026.xls");
    let link = sheetcore::xlinks::resolve_link_target_lexical(&re_copy.links[0], Some(&copy_other_dir));
    assert_eq!(link.as_deref(), Some(source.as_path()), "the source did not move");
    assert_eq!(stored_link_paths(&copy_other_dir), [from_drive_root(&source)]);
    assert_eq!(re_copy.sheets[0].value(1, 0), Value::Number(88.0));

    // Backup Vault capture (stages into `%TEMP%`!) MUST capture native `.xls` preserving VBA!
    let vault = sheetcore::backup::vault::Vault::open(dir.path().join("vault_rel")).unwrap();
    let cap = vault
        .capture_workbook(
            &wb_link,
            sheetcore::backup::vault::CaptureWorkbookRequest {
                doc_key: sheetcore::backup::vault::DocKey::Path(
                    sheetcore::backup::vault::normalize_doc_path(&vba_link_xls),
                ),
                title: "vba_rel_link.xls".into(),
                original_path: Some(vba_link_xls.clone()),
                ext: Some("xls".into()),
                trigger: sheetcore::backup::vault::BackupTrigger::Manual,
                note: String::new(),
            },
        )
        .unwrap();
    assert_eq!(
        cap.meta().ext,
        "xls",
        "Vault capture on VBA .xls with relative external link must stay native .xls"
    );
}

fn linked_package(path: &std::path::Path, target: &str) -> Workbook {
    let mut seed = Workbook::new_blank();
    let mut link = ExternalBook {
        index: 1,
        target: target.into(),
        sheets: vec!["Data".into()],
        ..Default::default()
    };
    link.cache.insert((0, 0, 0), Value::Number(321.0));
    seed.links.push(link);
    seed.names.push(("Rate".into(), None, "[1]Data!$A$1".into()));
    seed.sheets[0].set(0, 0, Cell { formula: Some("=[1]Data!A1".into()), value: Value::Number(321.0) });
    seed.sheets[0].set(1, 0, Cell { value: Value::Number(5.0), formula: None });
    seed.mark_recalc_synced();
    xls_write::write(path, &seed).unwrap();
    attach_vba_and_summary_streams(path);
    let wb = xlsx::load(path).unwrap();
    assert!(wb.biff8_source.is_some());
    wb
}

/// The external `VirtualPath` strings as they are stored in the file.
fn stored_link_paths(path: &Path) -> Vec<String> {
    let data = read_cfb_stream(path, "/Workbook");
    let word = |at: usize| usize::from(u16::from_le_bytes([data[at], data[at + 1]]));
    let (mut at, mut found) = (0, Vec::new());
    while word(at) != 0x0A {
        let body = at + 4;
        if word(at) == 0x01AE && word(at + 2) > 4 {
            let (units, text) = (word(body + 2), body + 5);
            found.push(if data[body + 4] & 1 == 0 {
                data[text..text + units].iter().map(|b| char::from(*b)).collect()
            } else {
                let units: Vec<_> = (0..units).map(|i| word(text + 2 * i) as u16).collect();
                String::from_utf16(&units).unwrap()
            });
        }
        at = body + word(at + 2);
    }
    found
}

/// What Excel and WPS store for a file of the same drive that is not below the workbook's folder.
/// They take the parent marker `0x04` for the workbook's own folder.
fn from_drive_root(file: &Path) -> String {
    format!("\u{1}\u{2}{}", file.to_str().unwrap()[3..].replace('\\', "\u{3}"))
}

#[test]
fn m3x164_moving_an_xls_keeps_its_links_on_the_same_workbook() {
    let dir = tempfile::tempdir().unwrap();
    let [one, two] = ["one", "two"].map(|n| {
        let d = dir.path().join(n);
        std::fs::create_dir_all(&d).unwrap();
        d
    });
    for (folder, value) in [(&one, 321.0), (&two, 876.0)] {
        let mut rates = Workbook::new_blank();
        rates.sheets[0].name = "Data".into();
        rates.sheets[0].set(0, 0, Cell { value: Value::Number(value), formula: None });
        xls_write::write(&folder.join("Rates.xls"), &rates).unwrap();
    }
    let source = |wb: &Workbook, at: &std::path::Path| {
        sheetcore::xlinks::resolve_link_target_lexical(&wb.links[0], Some(at)).unwrap()
    };
    let (home, away) = (one.join("Total.xls"), two.join("Total.xls"));
    let mut wb = linked_package(&home, "Rates.xls");
    let formula = wb.sheets[0].get(0, 0).unwrap().formula.clone();
    assert_eq!(source(&wb, &home), one.join("Rates.xls"));

    wb.sheets[0].set(1, 0, Cell { value: Value::Number(6.0), formula: None });
    let receipt = xlsx::save_atomic_with_receipt(&away, &wb).unwrap();
    assert!(receipt.biff8_source().is_some(), "still the original package");
    receipt.adopt_document(&mut wb, &away, true);
    let moved = xlsx::load(&away).unwrap();
    for wb in [&wb, &moved] {
        assert_eq!(source(wb, &away), one.join("Rates.xls"), "a namesake beside the copy is another file");
        assert_eq!(stored_link_paths(&away), [from_drive_root(&one.join("Rates.xls"))]);
        assert_eq!(wb.links[0].cache.get(&(0, 0, 0)), Some(&Value::Number(321.0)));
        assert_eq!(wb.sheets[0].get(0, 0).unwrap().formula, formula);
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(6.0));
    }
    assert!(moved.has_vba);
    assert_eq!(wb.names, moved.names, "later saves compare these");

    // The live workbook and a reopened one can both go on saving, there and back home.
    for (mut wb, value) in [(wb, 7.0), (moved, 8.0)] {
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(value), formula: None });
        if value == 7.0 {
            let receipt = xlsx::save_atomic_with_receipt(&away, &wb).unwrap();
            receipt.adopt_document(&mut wb, &away, true);
            assert_eq!(xlsx::load(&away).unwrap().sheets[0].value(1, 0), Value::Number(value));
        } else {
            wb = xlsx::load(&away).unwrap();
        }
        let back = one.join(format!("Back{value}.xls"));
        xlsx::save_atomic_with_receipt(&back, &wb).unwrap().adopt_document(&mut wb, &back, true);
        let back_wb = xlsx::load(&back).unwrap();
        assert_eq!(back_wb.links[0].target, "Rates.xls");
        assert_eq!(wb.links[0].target, "Rates.xls");
        assert_eq!(stored_link_paths(&back), ["\u{1}Rates.xls"]);
        assert_eq!(source(&back_wb, &back), one.join("Rates.xls"));
    }
}

#[test]
fn m3x164_a_link_path_that_cannot_be_written_stops_the_save_first() {
    let dir = tempfile::tempdir().unwrap();
    let [one, two] = ["one", "two"].map(|n| {
        let d = dir.path().join(n);
        std::fs::create_dir_all(&d).unwrap();
        d
    });
    // 251 characters fit in a SUPBOOK, the same path seen from the other folder does not.
    let target = format!("{}/{}/Rates.xls", "a".repeat(120), "b".repeat(120));
    let wb = linked_package(&one.join("Total.xls"), &target);
    let away = two.join("Total.xls");
    let err = format!("{:#}", xlsx::save_atomic(&away, &wb).unwrap_err());
    assert!(err.contains("外部链接") && err.contains(".xlsx"), "got: {err}");
    assert!(!away.exists());
    assert_eq!(std::fs::read_dir(&two).unwrap().count(), 0, "nothing is left behind");
    xlsx::save_atomic(&one.join("Copy.xls"), &wb).unwrap();
}

#[test]
fn m3x164_a_rebuilt_xls_keeps_the_folder_of_a_single_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Rebuilt.xls");
    let beside = dir.path().parent().unwrap().join("rates").join("Rates.xls");
    let rooted = beside.to_str().unwrap()[2..].to_owned();
    for (target, expected) in [
        ("rates/Rates.xls", r"rates\Rates.xls"),
        ("../rates/Rates.xls", rooted.as_str()),
        (rooted.as_str(), rooted.as_str()),
        ("file:///Q:/rates/Rates.xls", r"Q:\rates\Rates.xls"),
        ("file://server/share/Rates.xls", r"\\server\share\Rates.xls"),
        ("Rates.xls", "Rates.xls"),
    ] {
        let mut wb = Workbook::new_blank();
        let mut link = ExternalBook {
            index: 1,
            target: target.into(),
            sheets: vec!["Data".into()],
            ..Default::default()
        };
        link.cache.insert((0, 0, 0), Value::Number(9.0));
        wb.links.push(link);
        for (row, formula) in ["=[1]Data!A1", "='[Rates.xls]Data'!A1"].into_iter().enumerate() {
            wb.sheets[0].set(row as u32, 0, Cell { formula: Some(formula.into()), value: Value::Number(9.0) });
        }
        wb.mark_recalc_synced();
        xls_write::write(&path, &wb).unwrap();
        let mut back = xlsx::load(&path).unwrap();
        assert_eq!(back.links.len(), 1, "{target}");
        assert_eq!(back.links[0].target, expected);
        if expected == rooted {
            assert_eq!(stored_link_paths(&path), [from_drive_root(&beside)]);
        }
        sheetcore::formula::recalc_all_force(&mut back);
        for row in 0..2 {
            assert_eq!(back.sheets[0].value(row, 0), Value::Number(9.0), "{target}");
        }
    }
}
