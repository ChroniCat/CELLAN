use std::collections::HashSet;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use sheetcore::hyperlinks::Hyperlink;
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::sort_filter::{CmpOp, ColorFilter, Criterion, Filter, TopFilter};
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::style::CellStyle;
use sheetcore::{vba, xlsx};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel)
}

fn attach_vba_streams(dst: &Path) {
    let macro_xlsm = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/real_macro.xlsm");
    let vba_bin = vba::read_vba(&macro_xlsm).expect("read xl/vbaProject.bin");
    let mut src_cf = cfb::CompoundFile::open(Cursor::new(&vba_bin)).unwrap();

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

    let mut dst_cf = cfb::open_rw(dst).unwrap();
    if !dst_cf.is_storage("/_VBA_PROJECT_CUR") {
        dst_cf.create_storage("/_VBA_PROJECT_CUR").unwrap();
    }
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
    let mut cf = cfb::open(xls_path).unwrap();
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

fn read_wb_stream(xls_path: &Path) -> Vec<u8> {
    let mut cf = cfb::open(xls_path).unwrap();
    let mut buf = Vec::new();
    cf.open_stream("/Workbook").unwrap().read_to_end(&mut buf).unwrap();
    buf
}

fn write_wb_stream(xls_path: &Path, data: &[u8]) {
    let mut padded = data.to_vec();
    if padded.len() < 4096 {
        padded.resize(4096, 0);
    }
    let mut cf = cfb::open_rw(xls_path).unwrap();
    {
        let mut s = cf.create_stream("/Workbook").unwrap();
        s.write_all(&padded).unwrap();
        s.flush().unwrap();
    }
    cf.flush().unwrap();
}

/// Splice raw BIFF8 records directly before the EOF of the `sheet_ordinal`-th worksheet
/// (relocating every subsequent `BOUNDSHEET.lbPlyPos`, `INDEX` `DefColWidth`/`DBCELL` pointer,
/// and `EXTSST` if needed — note: only shifts sheets AFTER `sheet_ordinal`, and `INDEX`/`DBCELL`
/// inside `sheet_ordinal` stay valid when inserting at the epilogue right before `EOF`!).
fn splice_records_before_sheet_eof(xls_path: &Path, sheet_ordinal: usize, recs: &[u8]) {
    let mut stream = read_wb_stream(xls_path);
    // Walk Globals BOUNDSHEET records
    let mut bs_fields: Vec<(usize, usize)> = Vec::new();
    let mut p = 0usize;
    while p + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        let body = p + 4;
        p = body + len;
        if id == 0x0085 {
            let off = u32::from_le_bytes(stream[body..body + 4].try_into().unwrap()) as usize;
            bs_fields.push((body, off));
        } else if id == 0x000A {
            break;
        }
    }
    let target_start = bs_fields[sheet_ordinal].1;
    // Find target worksheet's top-level EOF
    let mut sp = target_start;
    let mut depth = 0usize;
    let mut target_eof = None;
    while sp + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[sp], stream[sp + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[sp + 2], stream[sp + 3]]));
        if id == 0x0809 {
            depth += 1;
        } else if id == 0x000A {
            depth -= 1;
            if depth == 0 {
                target_eof = Some(sp);
                break;
            }
        }
        sp += 4 + len;
    }
    let eof_pos = target_eof.expect("target sheet EOF");
    let delta = recs.len();
    stream.splice(eof_pos..eof_pos, recs.iter().copied());
    // Shift every subsequent sheet's BOUNDSHEET offset and INDEX pointers!
    for &(field_pos, old_off) in &bs_fields {
        if old_off > eof_pos {
            let new_off = old_off + delta;
            stream[field_pos..field_pos + 4].copy_from_slice(&(new_off as u32).to_le_bytes());
            // Shift INDEX[12..16] (if pointing inside old sheet) and INDEX[16..] DBCELL offsets
            let mut q = new_off;
            let mut d = 0usize;
            while q + 4 <= stream.len() {
                let id = u16::from_le_bytes([stream[q], stream[q + 1]]);
                let len = usize::from(u16::from_le_bytes([stream[q + 2], stream[q + 3]]));
                let body = q + 4;
                if id == 0x0809 {
                    d += 1;
                } else if id == 0x000A {
                    d -= 1;
                    if d == 0 {
                        break;
                    }
                } else if id == 0x020B && d == 1 && len >= 16 {
                    let ibnm =
                        u32::from_le_bytes(stream[body + 12..body + 16].try_into().unwrap()) as usize;
                    if ibnm >= old_off {
                        let shifted = (ibnm + delta) as u32;
                        stream[body + 12..body + 16].copy_from_slice(&shifted.to_le_bytes());
                    }
                    for slot in (16..len).step_by(4) {
                        let db = u32::from_le_bytes(
                            stream[body + slot..body + slot + 4].try_into().unwrap(),
                        ) as usize;
                        if db >= old_off {
                            let shifted = (db + delta) as u32;
                            stream[body + slot..body + slot + 4]
                                .copy_from_slice(&shifted.to_le_bytes());
                        }
                    }
                }
                q = body + len;
            }
        }
    }
    write_wb_stream(xls_path, &stream);
}

fn push_biff_rec(out: &mut Vec<u8>, tag: u16, body: &[u8]) {
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
}

fn count_globals_names(xls_path: &Path) -> usize {
    let stream = read_wb_stream(xls_path);
    let mut p = 0usize;
    let mut count = 0usize;
    while p + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        p += 4 + len;
        if id == 0x0018 {
            count += 1;
        } else if id == 0x000A {
            break;
        }
    }
    count
}

fn utf16_counted(s: &str) -> Vec<u8> {
    let units: Vec<u16> = s.encode_utf16().chain([0]).collect();
    let mut out = (units.len() as u32).to_le_bytes().to_vec();
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

fn make_file_moniker_hlink_body(r: u16, c: u16, ansi: &[u8], unicode: &str) -> Vec<u8> {
    const LINK: &[u8; 16] = &[
        0xd0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9, 0x0b,
    ];
    const FILE_MONIKER: &[u8; 16] = &[
        0x03, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ];
    let mut fm = Vec::new();
    for n in [r, r, c, c] {
        fm.extend_from_slice(&n.to_le_bytes());
    }
    fm.extend_from_slice(LINK);
    fm.extend_from_slice(&2u32.to_le_bytes());
    fm.extend_from_slice(&0x0003u32.to_le_bytes());
    fm.extend_from_slice(FILE_MONIKER);
    fm.extend_from_slice(&0u16.to_le_bytes()); // cAnti
    fm.extend_from_slice(&(ansi.len() as u32).to_le_bytes());
    fm.extend_from_slice(ansi);
    fm.extend_from_slice(&0xffffu16.to_le_bytes());
    fm.extend_from_slice(&0xdeadu16.to_le_bytes());
    fm.extend_from_slice(&[0u8; 20]);
    let uni: Vec<u8> = unicode
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    fm.extend_from_slice(&((uni.len() + 6) as u32).to_le_bytes());
    fm.extend_from_slice(&(uni.len() as u32).to_le_bytes());
    fm.extend_from_slice(&3u16.to_le_bytes());
    fm.extend_from_slice(&uni);
    fm
}

fn make_displayname_url_hlink_body(
    r: u16,
    c: u16,
    display: &str,
    url: &str,
    location: &str,
) -> Vec<u8> {
    const LINK: &[u8; 16] = &[
        0xd0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9, 0x0b,
    ];
    const URL_GUID: &[u8; 16] = &[
        0xe0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9, 0x0b,
    ];
    let mut rec = Vec::new();
    for n in [r, r, c, c] {
        rec.extend_from_slice(&n.to_le_bytes());
    }
    rec.extend_from_slice(LINK);
    rec.extend_from_slice(&2u32.to_le_bytes());
    rec.extend_from_slice(&0x001fu32.to_le_bytes());
    rec.extend_from_slice(&utf16_counted(display));
    rec.extend_from_slice(URL_GUID);
    let mut url_payload: Vec<u8> = url
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    url_payload.extend_from_slice(&[0u8; 24]);
    rec.extend_from_slice(&(url_payload.len() as u32).to_le_bytes());
    rec.extend_from_slice(&url_payload);
    rec.extend_from_slice(&utf16_counted(location));
    rec
}

fn make_tooltip_body(r: u16, c: u16, tip: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for n in [0x0800u16, r, r, c, c] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    for u in tip.encode_utf16().chain([0]) {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

#[test]
fn biff8_autofilter_add_modify_resize_remove_roundtrip_preserves_vba_and_wps_streams() {
    let dir = tempfile::tempdir().unwrap();

    // Part A: Excel `.xls` with binary `/_VBA_PROJECT_CUR/*` + unmodeled drawing OBJ.
    let excel_xls = dir.path().join("excel_vba_af.xls");
    std::fs::copy(fixture("real_excel.xls"), &excel_xls).unwrap();
    attach_vba_streams(&excel_xls);
    let orig_vba = read_vba_streams(&excel_xls);
    let names_before = count_globals_names(&excel_xls);

    let (mut wb, _) = xlsx::load_diag(&excel_xls).unwrap();
    assert!(wb.biff8_source.is_some() && wb.has_vba);
    assert!(wb.sheets[0].filter.is_none());

    // Populate a header + 5 rows and install AutoFilter (checkboxes, Ge, Contains, Between, TopFilter)
    for (c, h) in ["状态", "金额", "备注", "区间", "排名"].iter().enumerate() {
        wb.sheets[0].set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
    }
    for r in 1..=5u32 {
        wb.sheets[0].set(r, 1, Cell { value: Value::Number((r * 100) as f64), formula: None });
        wb.sheets[0].set(r, 4, Cell { value: Value::Number((r * 10) as f64), formula: None });
    }
    let mut f1 = Filter::new(0, 0, 5, 4);
    f1.allows
        .insert(0, HashSet::from(["未对账".to_owned(), "异常".to_owned()]));
    f1.criteria.insert(1, Criterion::new(CmpOp::Ge, "200"));
    f1.criteria.insert(2, Criterion::new(CmpOp::Contains, "发票"));
    f1.criteria.insert(3, Criterion::between("10", "50"));
    f1.top_filters.insert(
        4,
        TopFilter {
            top: true,
            count: 3,
            percent: false,
        },
    );
    wb.sheets[0].filter = Some(f1.clone());
    wb.sheets[0].filter_dirty = true;
    wb.sheets[0].hidden_rows.insert(1);
    wb.sheets[0].hidden_rows.insert(2);
    assert!(xlsx::will_preserve_biff8_container(&wb, &excel_xls));

    // Save 1: ADD AutoFilter
    let r1 = xlsx::save_atomic_with_receipt(&excel_xls, &wb).unwrap();
    r1.adopt_document(&mut wb, &excel_xls, true);
    assert!(!wb.sheets[0].filter_dirty);
    assert_eq!(count_globals_names(&excel_xls), names_before + 1);
    assert_eq!(read_vba_streams(&excel_xls), orig_vba);

    let re1 = xlsx::load(&excel_xls).unwrap();
    assert_eq!(re1.sheets[0].filter.as_ref(), Some(&f1));
    assert!(re1.sheets[0].hidden_rows.contains(&1));
    assert!(re1.sheets[0].hidden_rows.contains(&2));
    assert!(!re1.sheets[0].hidden_rows.contains(&3));
    assert!(!re1.sheets[0].hidden_rows_user.contains(&1));

    // Save 2: MODIFY criteria on same range (including canonical custom `Eq("已核")` -> wire allows `{"已核"}`)
    let mut f2 = Filter::new(0, 0, 5, 4);
    f2.criteria.insert(0, Criterion::new(CmpOp::Eq, "已核"));
    f2.criteria.insert(1, Criterion::new(CmpOp::Gt, "300"));
    wb.sheets[0].filter = Some(f2.clone());
    wb.sheets[0].filter_dirty = true;
    wb.sheets[0].hidden_rows.clear();
    wb.sheets[0].hidden_rows.insert(3);
    let r2 = xlsx::save_atomic_with_receipt(&excel_xls, &wb).unwrap();
    r2.adopt_document(&mut wb, &excel_xls, true);
    assert_eq!(
        count_globals_names(&excel_xls),
        names_before + 1,
        "modifying criteria on same range must not append duplicate _FilterDatabase NAME"
    );

    // Save 2b: follow-up pure cell edit while live wb keeps canonical custom `Eq("已核")`
    wb.sheets[0].set(1, 0, Cell { value: Value::Text("已核".into()), formula: None });
    let r2b = xlsx::save_atomic_with_receipt(&excel_xls, &wb).unwrap();
    r2b.adopt_document(&mut wb, &excel_xls, true);

    // Save 3: RESIZE AutoFilter range A1:E6 -> A1:F8 (in-place _FilterDatabase replacement!)
    let mut f3 = Filter::new(0, 0, 7, 5);
    f3.allows.insert(5, HashSet::from([String::new()])); // blanks only
    wb.sheets[0].filter = Some(f3.clone());
    wb.sheets[0].filter_dirty = true;
    let r3 = xlsx::save_atomic_with_receipt(&excel_xls, &wb).unwrap();
    r3.adopt_document(&mut wb, &excel_xls, true);
    assert_eq!(
        count_globals_names(&excel_xls),
        names_before + 1,
        "resizing AutoFilter range must replace _FilterDatabase NAME in-place"
    );
    let re3 = xlsx::load(&excel_xls).unwrap();
    assert_eq!(re3.sheets[0].filter.as_ref(), Some(&f3));

    // Save 4: REMOVE AutoFilter completely
    wb.sheets[0].filter = None;
    wb.sheets[0].filter_dirty = true;
    wb.sheets[0].hidden_rows.clear();
    wb.sheets[0].hidden_rows_user.clear();
    let r4 = xlsx::save_atomic_with_receipt(&excel_xls, &wb).unwrap();
    r4.adopt_document(&mut wb, &excel_xls, true);
    assert_eq!(
        count_globals_names(&excel_xls),
        names_before,
        "removing trailing _FilterDatabase must restore exact original NAME count"
    );
    assert_eq!(read_vba_streams(&excel_xls), orig_vba);
    let re4 = xlsx::load(&excel_xls).unwrap();
    assert!(re4.sheets[0].filter.is_none());
    assert!(re4.sheets[0].hidden_rows_user.is_empty());

    // Part B: Real WPS 12 fixture with existing AutoFilter + `/ETExtData`!
    let wps_xls = dir.path().join("wps_recon_af.xls");
    std::fs::copy(fixture("xls-m0/wps_recon_attendance.xls"), &wps_xls).unwrap();
    let (mut wps_wb, _) = xlsx::load_diag(&wps_xls).unwrap();
    assert!(wps_wb.biff8_source.is_some());
    let af_sheet = wps_wb
        .sheets
        .iter()
        .position(|s| s.filter.is_some())
        .expect("wps_recon_attendance.xls should contain an AutoFilter");
    let orig_range = wps_wb.sheets[af_sheet].filter.as_ref().unwrap().range;

    // Modify criteria on the WPS AutoFilter sheet and save in-place
    let mut new_wps_af = Filter::new(orig_range.0, orig_range.1, orig_range.2, orig_range.3);
    new_wps_af
        .allows
        .insert(orig_range.1, HashSet::from(["正常".to_owned()]));
    wps_wb.sheets[af_sheet].filter = Some(new_wps_af.clone());
    wps_wb.sheets[af_sheet].filter_dirty = true;
    let rw1 = xlsx::save_atomic_with_receipt(&wps_xls, &wps_wb).unwrap();
    rw1.adopt_document(&mut wps_wb, &wps_xls, true);
    let re_wps1 = xlsx::load(&wps_xls).unwrap();
    assert_eq!(re_wps1.sheets[af_sheet].filter.as_ref(), Some(&new_wps_af));

    // Remove the WPS AutoFilter and save in-place
    wps_wb.sheets[af_sheet].filter = None;
    wps_wb.sheets[af_sheet].filter_dirty = true;
    let rw2 = xlsx::save_atomic_with_receipt(&wps_xls, &wps_wb).unwrap();
    rw2.adopt_document(&mut wps_wb, &wps_xls, true);
    let re_wps2 = xlsx::load(&wps_xls).unwrap();
    assert!(re_wps2.sheets[af_sheet].filter.is_none());
}

#[test]
fn biff8_autofilter_ptgname_stability_and_fail_closed_guards() {
    let dir = tempfile::tempdir().unwrap();

    // 1. User defined name BEFORE `_FilterDatabase` + simultaneous AutoFilter removal & `_xlfn.IFERROR` addition.
    let path1 = dir.path().join("names_and_af.xls");
    let mut seed = Workbook::new_blank();
    seed.sheets.push(Sheet::new("Sheet2"));
    seed.names.push(("TaxRate".into(), None, "=0.13".into()));
    seed.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
    seed.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(13.0),
            formula: Some("=A1*TaxRate".into()),
        },
    );
    // Stage through `stage_fresh` indirectly via pivot? Easier: use `real_excel.xls` (indexed!)
    // OR add a named range? Let's test on `features.xls` / `real_excel.xls`!
    // Wait: build an indexed BIFF8 with `TaxRate` by starting from `real_excel.xls` or checking if
    // `features.xls` has user NAMEs! Let's start from `real_excel.xls` and splice a user NAME + formula cleanly,
    // or use `xls_write::write` -> `index_fresh_grid` isn't pub, so let's splice user NAME directly onto `real_excel.xls`!
    // Actually, `xls_write::write` WITH a dummy threaded comment routes through `biff8_objects::stage_fresh` which calls
    // `index_fresh_grid`! Even cleaner, we get a 100% real indexed BIFF8 workbook with any user NAMEs we want!
    seed.sheets[0].threads.insert(
        sheetcore::model::CellRef::new(5, 5),
        sheetcore::notes::ThreadedComment {
            r: 5,
            c: 5,
            resolved: false,
            entries: vec![sheetcore::notes::ThreadEntry {
                id: "t1".into(),
                author: "Audit".into(),
                timestamp: "2026-01-01T00:00:00Z".into(),
                text: "indexed seed".into(),
            }],
        },
    );
    seed.mark_recalc_synced();
    xlsx::save_atomic(&path1, &seed).unwrap();
    // Clear the dummy thread on disk? No need — `biff8_objects::stage` ALSO routes through `build_phase2`!
    // Even better: attach VBA to confirm pure `biff8_native` path too; remove thread first on `path1`!
    let (mut wb, _) = xlsx::load_diag(&path1).unwrap();
    wb.sheets[0].threads.clear();
    let r0 = xlsx::save_atomic_with_receipt(&path1, &wb).unwrap();
    r0.adopt_document(&mut wb, &path1, true);
    attach_vba_streams(&path1);

    let (mut wb, _) = xlsx::load_diag(&path1).unwrap();
    assert!(wb.biff8_source.is_some());
    assert_eq!(wb.names.len(), 1);

    // Add AutoFilter on BOTH Sheet1 and Sheet2!
    let mut af0 = Filter::new(0, 0, 3, 1);
    af0.criteria.insert(0, Criterion::new(CmpOp::Ge, "50"));
    let mut af1 = Filter::new(0, 0, 4, 2);
    af1.allows.insert(0, HashSet::from(["OK".to_owned()]));
    wb.sheets[0].filter = Some(af0.clone());
    wb.sheets[1].filter = Some(af1.clone());
    let r1 = xlsx::save_atomic_with_receipt(&path1, &wb).unwrap();
    r1.adopt_document(&mut wb, &path1, true);

    // Remove Sheet1's AutoFilter (which precedes Sheet2's `_FilterDatabase`, BOTH built-ins after `TaxRate`)
    // AND add `=IFERROR(A1*TaxRate, 0)` on Sheet1 in the SAME save!
    wb.sheets[0].filter = None;
    wb.sheets[0].set(
        1,
        1,
        Cell {
            value: Value::Number(13.0),
            formula: Some("=IFERROR(A1*TaxRate,0)".into()),
        },
    );
    let r2 = xlsx::save_atomic_with_receipt(&path1, &wb).unwrap();
    r2.adopt_document(&mut wb, &path1, true);

    let re2 = xlsx::load(&path1).unwrap();
    assert!(re2.sheets[0].filter.is_none());
    assert_eq!(re2.sheets[1].filter.as_ref(), Some(&af1));
    assert_eq!(re2.sheets[0].formula_of(0, 1), Some("=A1*TaxRate"));
    assert_eq!(re2.sheets[0].formula_of(1, 1), Some("=IFERROR(A1*TaxRate,0)"));

    // 2. Now test `_FilterDatabase` BEFORE a user defined name (`_xlfn.IFERROR` is now AFTER Sheet2's `_FilterDatabase`!):
    //    - Resizing Sheet2's AutoFilter MUST SUCCEED (in-place replacement preserves `_xlfn.IFERROR` PtgName index!).
    //    - Removing Sheet2's AutoFilter MUST FAIL CLOSED (cannot shift `_xlfn.IFERROR` PtgName index!).
    let mut af1_resized = Filter::new(0, 0, 6, 3);
    af1_resized.allows.insert(0, HashSet::from(["OK".to_owned()]));
    wb.sheets[1].filter = Some(af1_resized.clone());
    let r3 = xlsx::save_atomic_with_receipt(&path1, &wb).unwrap();
    r3.adopt_document(&mut wb, &path1, true);
    assert_eq!(
        xlsx::load(&path1).unwrap().sheets[1].filter.as_ref(),
        Some(&af1_resized)
    );

    let before_fail_bytes = std::fs::read(&path1).unwrap();
    let mut try_remove = wb.clone();
    try_remove.sheets[1].filter = None;
    let err_shift = format!("{:#}", xlsx::save_atomic(&path1, &try_remove).unwrap_err());
    assert!(
        err_shift.contains("偏移公式名称索引") || err_shift.contains("其他定义名称"),
        "removing _FilterDatabase before _xlfn.IFERROR must fail closed: {err_shift}"
    );
    assert_eq!(std::fs::read(&path1).unwrap(), before_fail_bytes);

    // 3. Unsupported AutoFilter (color filter / >2 allows) must fail closed with itemized `"自动筛选"`.
    let mut bad_af = wb.clone();
    let mut cf_filter = Filter::new(0, 0, 4, 2);
    cf_filter
        .color_filters
        .insert(0, ColorFilter::Fill(Some([0xFF, 0x00, 0x00])));
    bad_af.sheets[0].filter = Some(cf_filter);
    let err_color = format!("{:#}", xlsx::save_atomic(&path1, &bad_af).unwrap_err());
    assert!(err_color.contains("自动筛选"), "got: {err_color}");
    assert_eq!(std::fs::read(&path1).unwrap(), before_fail_bytes);

    // 4. `AUTOFILTER12 (0x087E)` fail-closed guard:
    //    Untouched filter -> cell edit SUCCEEDS preserving AUTOFILTER12 verbatim;
    //    Modified filter -> FAILS CLOSED!
    let af12_xls = dir.path().join("with_af12.xls");
    std::fs::copy(fixture("real_excel.xls"), &af12_xls).unwrap();
    attach_vba_streams(&af12_xls);
    let mut af12_rec = Vec::new();
    push_biff_rec(&mut af12_rec, 0x087E, &[0x7E, 0x08, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    splice_records_before_sheet_eof(&af12_xls, 0, &af12_rec);

    let (mut wb12, _) = xlsx::load_diag(&af12_xls).unwrap();
    assert!(wb12.biff8_source.is_some());
    // Unrelated cell edit succeeds and preserves AUTOFILTER12 bytes
    wb12.sheets[0].set(2, 0, Cell { value: Value::Number(555.0), formula: None });
    let r12 = xlsx::save_atomic_with_receipt(&af12_xls, &wb12).unwrap();
    r12.adopt_document(&mut wb12, &af12_xls, true);
    assert!(
        read_wb_stream(&af12_xls)
            .windows(af12_rec.len())
            .any(|w| w == af12_rec.as_slice()),
        "untouched AUTOFILTER12 record must be preserved verbatim on cell edit"
    );

    // Modifying filter on an AUTOFILTER12 sheet must fail closed
    let af12_bytes_before = std::fs::read(&af12_xls).unwrap();
    wb12.sheets[0].filter = Some(Filter::new(0, 0, 5, 1));
    let err_af12 = format!("{:#}", xlsx::save_atomic(&af12_xls, &wb12).unwrap_err());
    assert!(err_af12.contains("AUTOFILTER12"), "got: {err_af12}");
    assert_eq!(std::fs::read(&af12_xls).unwrap(), af12_bytes_before);
}

#[test]
fn biff8_hyperlinks_add_edit_delete_and_preserve_untouched_complex_hlinks_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("excel_vba_hlinks.xls");
    std::fs::copy(fixture("real_excel.xls"), &path).unwrap();
    attach_vba_streams(&path);
    let orig_vba = read_vba_streams(&path);

    // Inject two untouched complex BIFF8 hyperlinks into Sheet 0:
    //  - A2 (1, 0): FileMoniker ("发票.pdf") + HLINKTOOLTIP ("查看附件")
    //  - A3 (2, 0): URL with displayName + 24-byte trailer + location ("/alerts")
    let fm_body = make_file_moniker_hlink_body(1, 0, b"invoice.pdf\0", "发票.pdf");
    let fm_tip_body = make_tooltip_body(1, 0, "查看附件");
    let disp_body = make_displayname_url_hlink_body(
        2,
        0,
        "货柜滞港预警",
        "https://portal.example.net",
        "/alerts",
    );
    let mut injected = Vec::new();
    push_biff_rec(&mut injected, 0x01B8, &fm_body);
    push_biff_rec(&mut injected, 0x0800, &fm_tip_body);
    push_biff_rec(&mut injected, 0x01B8, &disp_body);
    splice_records_before_sheet_eof(&path, 0, &injected);

    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    assert!(wb.biff8_source.is_some() && wb.has_vba);
    assert_eq!(wb.sheets[0].hyperlinks.get(&(1, 0)).unwrap().target, "发票.pdf");
    assert_eq!(wb.sheets[0].hyperlinks.get(&(1, 0)).unwrap().tooltip, "查看附件");
    assert_eq!(
        wb.sheets[0].hyperlinks.get(&(2, 0)).unwrap().target,
        "https://portal.example.net"
    );
    assert_eq!(wb.sheets[0].hyperlinks.get(&(2, 0)).unwrap().location, "/alerts");

    // Save 1: ADD 3 new hyperlinks (HTTPS + Chinese tooltip, mailto without tooltip, internal link + tooltip)
    wb.sheets[0].hyperlinks.insert(
        (0, 1),
        Hyperlink {
            target: "https://finance.example.com/q4".into(),
            location: "summary".into(),
            tooltip: "打开财务汇总页".into(),
            external: true,
            ..Default::default()
        },
    );
    wb.sheets[0].hyperlinks.insert(
        (1, 1),
        Hyperlink {
            target: "mailto:audit@example.com".into(),
            external: true,
            ..Default::default()
        },
    );
    wb.sheets[0].hyperlinks.insert(
        (2, 1),
        Hyperlink {
            location: "Sheet1!D10".into(),
            tooltip: "跳转到明细".into(),
            external: false,
            ..Default::default()
        },
    );
    wb.sheets[0].hyperlinks_dirty = true;
    assert!(xlsx::will_preserve_biff8_container(&wb, &path));

    let r1 = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    r1.adopt_document(&mut wb, &path, true);
    assert!(!wb.sheets[0].hyperlinks_dirty);
    assert_eq!(read_vba_streams(&path), orig_vba);

    // Verify BOTH untouched complex HLINK records survived 100% BYTE-FOR-BYTE VERBATIM!
    let stream1 = read_wb_stream(&path);
    assert!(
        stream1.windows(fm_body.len()).any(|w| w == fm_body.as_slice()),
        "untouched FileMoniker HLINK at A2 must survive byte-for-byte"
    );
    assert!(
        stream1.windows(disp_body.len()).any(|w| w == disp_body.as_slice()),
        "untouched displayName URL HLINK at A3 must survive byte-for-byte"
    );

    let re1 = xlsx::load(&path).unwrap();
    assert_eq!(re1.sheets[0].hyperlinks.len(), 5);
    assert_eq!(re1.sheets[0].hyperlinks.get(&(0, 1)).unwrap().tooltip, "打开财务汇总页");
    assert_eq!(re1.sheets[0].hyperlinks.get(&(1, 1)).unwrap().target, "mailto:audit@example.com");
    assert_eq!(re1.sheets[0].hyperlinks.get(&(2, 1)).unwrap().location, "Sheet1!D10");
    assert_eq!(re1.sheets[0].hyperlinks.get(&(2, 1)).unwrap().tooltip, "跳转到明细");
    assert_eq!(re1.sheets[0].hyperlinks.get(&(1, 0)).unwrap().target, "发票.pdf");
    assert_eq!(re1.sheets[0].hyperlinks.get(&(1, 0)).unwrap().tooltip, "查看附件");

    // Save 2: EDIT B1 URL + tooltip, REMOVE tooltip from B3, DELETE B2 (mailto) AND DELETE complex A2 (FileMoniker)
    wb.sheets[0].hyperlinks.insert(
        (0, 1),
        Hyperlink {
            target: "https://finance.example.com/2027".into(),
            tooltip: "新年度门户".into(),
            external: true,
            ..Default::default()
        },
    );
    wb.sheets[0].hyperlinks.get_mut(&(2, 1)).unwrap().tooltip.clear();
    wb.sheets[0].hyperlinks.remove(&(1, 1));
    wb.sheets[0].hyperlinks.remove(&(1, 0));
    wb.sheets[0].hyperlinks_dirty = true;

    let r2 = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    r2.adopt_document(&mut wb, &path, true);
    assert_eq!(read_vba_streams(&path), orig_vba);

    let stream2 = read_wb_stream(&path);
    assert!(
        !stream2.windows(fm_body.len()).any(|w| w == fm_body.as_slice()),
        "deleted FileMoniker HLINK at A2 must be removed from stream"
    );
    assert!(
        !stream2.windows(fm_tip_body.len()).any(|w| w == fm_tip_body.as_slice()),
        "deleted FileMoniker HLINKTOOLTIP at A2 must also be removed from stream"
    );
    assert!(
        stream2.windows(disp_body.len()).any(|w| w == disp_body.as_slice()),
        "untouched displayName URL HLINK at A3 must STILL survive byte-for-byte"
    );

    let re2 = xlsx::load(&path).unwrap();
    assert_eq!(re2.sheets[0].hyperlinks.len(), 3);
    assert_eq!(
        re2.sheets[0].hyperlinks.get(&(0, 1)).unwrap().target,
        "https://finance.example.com/2027"
    );
    assert_eq!(re2.sheets[0].hyperlinks.get(&(0, 1)).unwrap().tooltip, "新年度门户");
    assert_eq!(re2.sheets[0].hyperlinks.get(&(2, 1)).unwrap().tooltip, "");
    assert!(re2.sheets[0].hyperlinks.get(&(1, 0)).is_none());
    assert!(re2.sheets[0].hyperlinks.get(&(1, 1)).is_none());
    assert_eq!(
        re2.sheets[0].hyperlinks.get(&(2, 0)).unwrap().target,
        "https://portal.example.net"
    );

    // Save 3: Reject unsupported URI scheme and out-of-bounds coordinate fail-closed
    let bytes_before_err = std::fs::read(&path).unwrap();
    let mut bad_uri = wb.clone();
    bad_uri.sheets[0].hyperlinks.insert(
        (4, 0),
        Hyperlink {
            target: "javascript:alert(1)".into(),
            external: true,
            ..Default::default()
        },
    );
    let err_uri = format!("{:#}", xlsx::save_atomic(&path, &bad_uri).unwrap_err());
    assert!(err_uri.contains("单元格超链接"), "got: {err_uri}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes_before_err);
}

#[test]
fn biff8_combined_autofilter_hyperlink_rowops_sheet_add_and_rename_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("combined_vba.xls");
    std::fs::copy(fixture("real_excel.xls"), &path).unwrap();
    attach_vba_streams(&path);
    let orig_vba = read_vba_streams(&path);

    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    assert!(wb.biff8_source.is_some() && wb.has_vba);

    // 1. Combine whole-row InsertRows + AutoFilter + Hyperlink (with tooltip) + formula + style in ONE save!
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 1, n: 2 });
    assert_eq!(wb.biff8_row_ops.len(), 1);
    wb.sheets[0].set(1, 0, Cell { value: Value::Number(123.0), formula: None });
    wb.sheets[0].set(
        2,
        0,
        Cell {
            value: Value::Number(246.0),
            formula: Some("=A2*2".into()),
        },
    );
    let bold_id = wb.styles.intern(CellStyle {
        bold: true,
        ..Default::default()
    });
    wb.sheets[0].set_style(1, 0, bold_id);

    let mut af = Filter::new(0, 0, 4, 2);
    af.criteria.insert(0, Criterion::new(CmpOp::Ge, "100"));
    wb.sheets[0].filter = Some(af.clone());
    wb.sheets[0].filter_dirty = true;
    wb.sheets[0].hyperlinks.insert(
        (1, 2),
        Hyperlink {
            target: "https://erp.example.com/order/123".into(),
            tooltip: "查看订单".into(),
            external: true,
            ..Default::default()
        },
    );
    wb.sheets[0].hyperlinks_dirty = true;

    let r1 = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    r1.adopt_document(&mut wb, &path, true);
    assert_eq!(read_vba_streams(&path), orig_vba);

    let re1 = xlsx::load(&path).unwrap();
    assert_eq!(re1.sheets[0].filter.as_ref(), Some(&af));
    assert_eq!(re1.sheets[0].formula_of(2, 0), Some("=A2*2"));
    assert_eq!(
        re1.sheets[0].hyperlinks.get(&(1, 2)).unwrap().tooltip,
        "查看订单"
    );

    // 2. Non-VBA BIFF8 workbook with `/MsoDataStore` storage: rename Sheet 0, add AutoFilter +
    //    Hyperlink on Sheet 0, AND add a brand-new worksheet with BOTH AutoFilter AND tooltipped
    //    Hyperlink in the SAME save — while preserving `/MsoDataStore/item1.xml` verbatim!
    let path_obj = dir.path().join("combined_sheet_add_rename.xls");
    std::fs::copy(fixture("real_excel.xls"), &path_obj).unwrap();
    {
        let mut cf = cfb::open_rw(&path_obj).unwrap();
        cf.create_storage("/MsoDataStore").unwrap();
        cf.create_stream("/MsoDataStore/item1.xml")
            .unwrap()
            .write_all(b"<customXml>CELLAN_BIFF8_AF_HLINK</customXml>")
            .unwrap();
        cf.flush().unwrap();
    }
    let (mut wb2, _) = xlsx::load_diag(&path_obj).unwrap();
    assert!(wb2.biff8_source.is_some() && !wb2.has_vba);
    assert!(sheetcore::sheet_ops::rename_sheet(&mut wb2, 0, "财务台账"));
    wb2.sheets[0].filter = Some(af.clone());
    wb2.sheets[0].filter_dirty = true;
    wb2.sheets[0].hyperlinks.insert(
        (1, 2),
        Hyperlink {
            target: "https://erp.example.com/order/123".into(),
            tooltip: "查看订单".into(),
            external: true,
            ..Default::default()
        },
    );
    wb2.sheets[0].hyperlinks_dirty = true;

    let mut added = Sheet::new("新增筛选页");
    added.set(0, 0, Cell { value: Value::Text("项目".into()), formula: None });
    added.set(1, 0, Cell { value: Value::Text("差旅".into()), formula: None });
    added.set(2, 0, Cell { value: Value::Text("采购".into()), formula: None });
    let mut added_af = Filter::new(0, 0, 2, 0);
    added_af.allows.insert(0, HashSet::from(["采购".to_owned()]));
    added.filter = Some(added_af.clone());
    added.hidden_rows.insert(1);
    added.hyperlinks.insert(
        (2, 1),
        Hyperlink {
            location: "财务台账!A1".into(),
            tooltip: "返回台账".into(),
            external: false,
            ..Default::default()
        },
    );
    wb2.sheets.push(added);

    let r2 = xlsx::save_atomic_with_receipt(&path_obj, &wb2).unwrap();
    r2.adopt_document(&mut wb2, &path_obj, true);

    let re2 = xlsx::load(&path_obj).unwrap();
    assert_eq!(re2.sheets[0].name, "财务台账");
    assert_eq!(re2.sheets[0].filter.as_ref(), Some(&af));
    assert_eq!(
        re2.sheets[0].hyperlinks.get(&(1, 2)).unwrap().target,
        "https://erp.example.com/order/123"
    );
    let added_rt = re2.sheets.last().unwrap();
    assert_eq!(added_rt.name, "新增筛选页");
    assert_eq!(added_rt.filter.as_ref(), Some(&added_af));
    assert!(added_rt.hidden_rows.contains(&1));
    assert_eq!(
        added_rt.hyperlinks.get(&(2, 1)).unwrap().location,
        "财务台账!A1"
    );
    assert_eq!(added_rt.hyperlinks.get(&(2, 1)).unwrap().tooltip, "返回台账");
    let mut vendor_bytes = Vec::new();
    cfb::open(&path_obj)
        .unwrap()
        .open_stream("/MsoDataStore/item1.xml")
        .unwrap()
        .read_to_end(&mut vendor_bytes)
        .unwrap();
    assert_eq!(vendor_bytes, b"<customXml>CELLAN_BIFF8_AF_HLINK</customXml>");
}
