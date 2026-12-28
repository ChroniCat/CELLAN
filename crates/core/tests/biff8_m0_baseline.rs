//! M0 BIFF8 (.xls) baseline contract, Feature11/List12 detection, and WPS-primary / Excel-aux matrix.

use sheetcore::model::{Cell, Value};
use sheetcore::xlsx;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;

const FIXTURE_INVOICE: &str = "tests/fixtures/xls-m0/wps_invoice_ledger.xls";
const FIXTURE_RECON: &str = "tests/fixtures/xls-m0/wps_recon_attendance.xls";
const FIXTURE_REAL_EXCEL: &str = "tests/fixtures/real_excel.xls";
const FIXTURE_FEATURES: &str = "tests/fixtures/qa01/formats/features.xls";

fn read_cfb_entries_and_workbook(path: &Path) -> (Vec<String>, Vec<u8>) {
    let mut cf = cfb::open(path).unwrap_or_else(|e| panic!("open CFB {}: {e}", path.display()));
    let names: Vec<String> = cf
        .walk()
        .map(|e| e.path().to_string_lossy().replace('\\', "/"))
        .collect();
    let mut wb = Vec::new();
    let part = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    cf.open_stream(part)
        .expect("open Workbook stream")
        .read_to_end(&mut wb)
        .expect("read Workbook stream");
    (names, wb)
}

fn parse_biff_records(stream: &[u8]) -> Vec<(usize, u16, Vec<u8>)> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[at], stream[at + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[at + 2], stream[at + 3]]));
        if id == 0 && len == 0 && stream[at..].iter().all(|&b| b == 0) {
            break;
        }
        let end = (at + 4 + len).min(stream.len());
        out.push((at, id, stream[at + 4..end].to_vec()));
        at = end;
    }
    out
}

fn count_records(recs: &[(usize, u16, Vec<u8>)]) -> BTreeMap<u16, usize> {
    let mut map = BTreeMap::new();
    for &(_, id, _) in recs {
        *map.entry(id).or_default() += 1;
    }
    map
}

fn index_dbcell_counts(recs: &[(usize, u16, Vec<u8>)]) -> Vec<(u32, usize)> {
    recs.iter()
        .filter(|(_, id, _)| *id == 0x020B)
        .map(|(_, _, body)| {
            let ibnm = u32::from_le_bytes(body[12..16].try_into().unwrap());
            let dbcells = (body.len().saturating_sub(16)) / 4;
            (ibnm, dbcells)
        })
        .collect()
}

fn append_record(buf: &mut Vec<u8>, id: u16, body: &[u8]) {
    buf.extend_from_slice(&id.to_le_bytes());
    buf.extend_from_slice(&(body.len() as u16).to_le_bytes());
    buf.extend_from_slice(body);
}

fn inject_record_before_first_sheet_eof(src: &Path, dst: &Path, rec_id: u16, rec_body: &[u8]) {
    std::fs::copy(src, dst).expect("copy base xls");
    let (_, orig) = read_cfb_entries_and_workbook(dst);
    let recs = parse_biff_records(&orig);

    // Locate first worksheet BOF offset via BOUNDSHEET (0x0085)
    let first_bs = recs
        .iter()
        .find(|(_, id, _)| *id == 0x0085)
        .expect("BOUNDSHEET");
    let sheet_bof = u32::from_le_bytes(first_bs.2[0..4].try_into().unwrap()) as usize;

    // Find the EOF (0x000A) of that first worksheet
    let mut insert_at = None;
    for &(off, id, _) in &recs {
        if off > sheet_bof && id == 0x000A {
            insert_at = Some(off);
            break;
        }
    }
    let insert_at = insert_at.expect("first sheet EOF");

    let mut injected = Vec::new();
    append_record(&mut injected, rec_id, rec_body);

    let mut patched = Vec::with_capacity(orig.len() + injected.len());
    patched.extend_from_slice(&orig[..insert_at]);
    patched.extend_from_slice(&injected);
    patched.extend_from_slice(&orig[insert_at..]);

    // Shift subsequent BOUNDSHEET offsets if any exist after insert_at
    let delta = injected.len() as u32;
    for &(off, id, ref body) in &recs {
        if id == 0x0085 {
            let pos = u32::from_le_bytes(body[0..4].try_into().unwrap());
            if (pos as usize) > insert_at {
                let new_pos = pos + delta;
                patched[off + 4..off + 8].copy_from_slice(&new_pos.to_le_bytes());
            }
        }
    }
    while patched.len() < 4096 {
        patched.push(0);
    }

    let mut cf = cfb::open_rw(dst).expect("open rw cfb");
    let mut s = cf.create_stream("/Workbook").expect("replace Workbook");
    s.write_all(&patched).expect("write Workbook");
    s.flush().expect("flush Workbook");
}

#[test]
fn feature11_and_list12_are_detected_as_unmodeled_table_objects() {
    // 1. After M2, valid BIFF8 tables in features.xls (T1) and wps_recon_attendance.xls (合同台账表)
    //    are natively decoded into `Sheet.tables` (while both workbooks still retain fatal compat
    //    diagnostics from their remaining unmodeled features like CF12/drawings).
    for fixture in [FIXTURE_FEATURES, FIXTURE_RECON] {
        let (wb, diag) = xlsx::load_diag(Path::new(fixture))
            .unwrap_or_else(|e| panic!("load {fixture}: {e:#}"));
        assert!(diag.has_fatal(), "{fixture} should carry fatal compat diagnostic");
        let total_tables: usize = wb.sheets.iter().map(|s| s.tables.len()).sum();
        assert_eq!(
            total_tables, 1,
            "{fixture} should decode its BIFF8 Table object into Sheet.tables"
        );
    }

    // 2. A clean table-only .xls (no CF/DV/Filter/Pivot/Drawing) must STILL be flagged as fatal
    //    when either Feature11 (0x0872) or List12 (0x0877) is present.
    let dir = tempfile::tempdir().unwrap();
    let clean = dir.path().join("clean_base.xls");
    let mut wb = sheetcore::Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("表头".into()),
            formula: None,
        },
    );
    wb.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(100.0),
            formula: None,
        },
    );
    sheetcore::xls_write::write(&clean, &wb).expect("write clean xls");

    let (_clean_wb, clean_diag) = xlsx::load_diag(&clean).expect("load clean xls");
    assert!(
        !clean_diag.has_fatal(),
        "clean xls baseline must have no fatal diag, got: {}",
        clean_diag.summary()
    );

    for (tag, label) in [(0x0872u16, "Feature11"), (0x0877u16, "List12")] {
        let injected = dir.path().join(format!("only_{label}.xls"));
        // Minimal valid 20-byte FRT header body for Feature11/List12
        let mut body = vec![0u8; 20];
        body[0..2].copy_from_slice(&tag.to_le_bytes());
        inject_record_before_first_sheet_eof(&clean, &injected, tag, &body);

        let (_twb, tdiag) = xlsx::load_diag(&injected).expect("load injected table xls");
        assert!(
            tdiag.has_fatal(),
            "table-only .xls with {label} (0x{tag:04X}) must not open as clean native"
        );
        assert!(
            tdiag.summary().contains("表格对象"),
            "{label} diagnostic must mention 表格对象, got: {}",
            tdiag.summary()
        );
    }
}

#[test]
fn wps_m0_templates_binary_anatomy_and_complexity_contract() {
    // Template 1: wps_invoice_ledger.xls
    let (cfb1, wb1) = read_cfb_entries_and_workbook(Path::new(FIXTURE_INVOICE));
    assert!(
        cfb1.iter().any(|n| n.eq_ignore_ascii_case("/ETExtData")),
        "Template 1 must contain WPS /ETExtData stream: {cfb1:?}"
    );
    assert!(
        cfb1.iter().any(|n| n.contains("_SX_DB_CUR")),
        "Template 1 must contain PivotCache /_SX_DB_CUR storage: {cfb1:?}"
    );
    let recs1 = parse_biff_records(&wb1);
    let cnt1 = count_records(&recs1);
    assert_eq!(cnt1.get(&0x0085).copied(), Some(4), "Template 1 has 4 sheets");
    assert!(cnt1.get(&0x0809).copied().unwrap_or(0) >= 6, "Workbook + 4 sheets + Chart BOF");
    assert!(cnt1.get(&0x00B0).copied().unwrap_or(0) >= 1, "SXVIEW PivotTable");
    assert!(cnt1.get(&0x04BC).copied().unwrap_or(0) >= 1, "SHRFMLA shared formulas");
    assert!(cnt1.get(&0x00EB).copied().unwrap_or(0) == 1, "MSODRAWINGGROUP (BLIP/shapes)");
    assert!(cnt1.get(&0x00EC).copied().unwrap_or(0) >= 4, "MSODRAWING records");
    assert!(cnt1.get(&0x001C).copied().unwrap_or(0) >= 2, "NOTE comments");
    assert!(cnt1.get(&0x01B8).copied().unwrap_or(0) >= 2, "HLINK hyperlinks");
    assert!(cnt1.get(&0x0041).copied().unwrap_or(0) >= 1, "PANE freeze");
    assert!(cnt1.get(&0x001B).copied().unwrap_or(0) >= 1, "HPageBreaks");
    assert!(cnt1.get(&0x0201).copied().unwrap_or(0) + cnt1.get(&0x00BE).copied().unwrap_or(0) >= 1, "styled blank cells");
    let idx1 = index_dbcell_counts(&recs1);
    assert_eq!(idx1.len(), 4, "4 sheet INDEX records");
    assert!(idx1[0].1 >= 2, "Sheet 1 must span >= 2 DBCELL row blocks: {idx1:?}");
    assert!(idx1[1].1 >= 2, "Sheet 2 must span >= 2 DBCELL row blocks: {idx1:?}");

    // Template 2: wps_recon_attendance.xls
    let (cfb2, wb2) = read_cfb_entries_and_workbook(Path::new(FIXTURE_RECON));
    assert!(
        cfb2.iter().any(|n| n.eq_ignore_ascii_case("/ETExtData")),
        "Template 2 must contain WPS /ETExtData stream: {cfb2:?}"
    );
    let recs2 = parse_biff_records(&wb2);
    let cnt2 = count_records(&recs2);
    assert_eq!(cnt2.get(&0x0085).copied(), Some(4), "Template 2 has 4 sheets");
    // SST must hit 8224-byte BIFF8 record ceiling and spill into CONTINUE + EXTSST
    let sst_len = recs2
        .iter()
        .find(|(_, id, _)| *id == 0x00FC)
        .map(|(_, _, b)| b.len())
        .expect("SST record");
    assert_eq!(sst_len, 8224, "Template 2 SST must hit 8224-byte CONTINUE split boundary");
    assert!(cnt2.get(&0x003C).copied().unwrap_or(0) >= 1, "SST CONTINUE chunks");
    assert_eq!(cnt2.get(&0x00FF).copied(), Some(1), "EXTSST");
    assert!(cnt2.get(&0x01B0).copied().unwrap_or(0) >= 3, "CONDFMT rules");
    assert!(cnt2.get(&0x01B2).copied().unwrap_or(0) >= 2, "DVAL collections");
    assert!(cnt2.get(&0x01BE).copied().unwrap_or(0) >= 4, "DV rules");
    assert!(cnt2.get(&0x009D).copied().unwrap_or(0) >= 1, "AUTOFILTERINFO");
    assert!(cnt2.get(&0x009E).copied().unwrap_or(0) >= 1, "AUTOFILTER");
    assert!(cnt2.get(&0x0872).copied().unwrap_or(0) >= 1, "Feature11 table");
    assert!(cnt2.get(&0x0877).copied().unwrap_or(0) >= 1, "List12 table");
    assert!(cnt2.get(&0x0041).copied().unwrap_or(0) >= 1, "PANE freeze");
    assert!(cnt2.get(&0x001C).copied().unwrap_or(0) >= 1, "NOTE comment");
    assert!(cnt2.get(&0x01B8).copied().unwrap_or(0) >= 1, "HLINK hyperlink");
    assert!(cnt2.get(&0x0012).copied().unwrap_or(0) >= 1, "PROTECT");
    assert!(cnt2.get(&0x0013).copied().unwrap_or(0) >= 1, "PASSWORD");
    let idx2 = index_dbcell_counts(&recs2);
    assert!(idx2[2].1 >= 4, "Sheet 3 dictionary must span >= 4 DBCELL blocks: {idx2:?}");
}

#[derive(Debug)]
struct BaselineRow {
    fixture: &'static str,
    scenario: &'static str,
    mode: &'static str,
    outcome: &'static str,
    detail: String,
}

// The two-round cases edit literal cells in the first sheet. Read these values
// back from disk independently of the receipt installed in the working copy.
fn verify_saved_inputs(path: &Path, expected: &sheetcore::Workbook) {
    let actual = xlsx::load_diag(path).unwrap().0;
    for (pos, cell) in expected.sheet(0).iter() {
        if cell.formula.is_none() && matches!(cell.value, Value::Number(_) | Value::Text(_)) {
            assert_eq!(actual.sheet(0).value(pos.row, pos.col), cell.value,
                       "saved input differs at {pos:?}");
        }
    }
}

fn try_pure_cellan_edit(
    src_fixture: &Path,
    edit: impl FnOnce(&mut sheetcore::Workbook),
    second_edit: Option<impl FnOnce(&mut sheetcore::Workbook)>,
) -> (&'static str, String) {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join(src_fixture.file_name().unwrap());
    std::fs::copy(src_fixture, &work).unwrap();
    let orig_bytes = std::fs::read(&work).unwrap();

    let (mut wb, diag) = match xlsx::load_diag(&work) {
        Ok(pair) => pair,
        Err(e) => return ("OPEN_ERR", format!("{e:#}")),
    };
    let used_biff_source = wb.biff8_source.is_some();
    edit(&mut wb);

    match xlsx::save_atomic_with_receipt(&work, &wb) {
        Ok(receipt) => {
            receipt.apply_to(&mut wb);
            if let Some(edit2) = second_edit {
                let first_bytes = std::fs::read(&work).unwrap();
                verify_saved_inputs(&work, &wb);
                let first = wb.clone();
                edit2(&mut wb);
                match xlsx::save_atomic_with_receipt(&work, &wb) {
                    Ok(_) => {
                        verify_saved_inputs(&work, &wb);
                        (
                            if used_biff_source {
                                "PURE_CELLAN_PATCH_2X_OK"
                            } else {
                                "PURE_CELLAN_REBUILD_2X_OK"
                            },
                            format!("fatal_diag={}", diag.has_fatal()),
                        )
                    }
                    Err(e2) => {
                        assert_eq!(std::fs::read(&work).unwrap(), first_bytes,
                                   "a second rejection must preserve the first successful bytes");
                        verify_saved_inputs(&work, &first);
                        ("SECOND_SAVE_REJECTED", format!("1st ok, 2nd err: {e2:#}"))
                    }
                }
            } else {
                (
                    if used_biff_source {
                        "PURE_CELLAN_PATCH_OK"
                    } else {
                        "PURE_CELLAN_REBUILD_OK"
                    },
                    format!("fatal_diag={}", diag.has_fatal()),
                )
            }
        }
        Err(e) => {
            let after_bytes = std::fs::read(&work).unwrap();
            assert_eq!(
                orig_bytes, after_bytes,
                "rejected save MUST leave original .xls bytes 100% untouched"
            );
            ("REJECTED_ORIGINAL_PROTECTED", format!("{e:#}"))
        }
    }
}

#[test]
fn m0_baseline_ledger_pure_cellan_routes_and_protection() {
    // Ensure Office COM is NOT enabled in this unit test so we strictly measure pure CELLAN.
    assert!(
        !sheetcore::office_compat::enabled(),
        "pure baseline test expects office_compat disabled by default"
    );

    let mut rows = Vec::new();

    // --- 1. Template 1: wps_invoice_ledger.xls ---
    // 1a) Edit existing amount E5 (row 4, col 4): 100 -> 120, then 120 -> 135 (2 consecutive saves)
    let (out, det) = try_pure_cellan_edit(
        Path::new(FIXTURE_INVOICE),
        |wb| {
            wb.sheets[0].set(4, 4, Cell { value: Value::Number(120.0), formula: None });
        },
        Some(|wb: &mut sheetcore::Workbook| {
            wb.sheets[0].set(4, 4, Cell { value: Value::Number(135.0), formula: None });
        }),
    );
    rows.push(BaselineRow {
        fixture: "wps_invoice_ledger.xls",
        scenario: "改已有金额 E5(100->120->135) 连续2次保存",
        mode: "纯CELLAN",
        outcome: out,
        detail: det,
    });

    // 1b) Same-length remark edit I5 (row 4, col 8): "急件" -> "加急" (exposes ETExtData block!)
    let (out, det) = try_pure_cellan_edit(
        Path::new(FIXTURE_INVOICE),
        |wb| {
            wb.sheets[0].set(4, 8, Cell { value: Value::Text("加急".into()), formula: None });
        },
        None::<fn(&mut sheetcore::Workbook)>,
    );
    rows.push(BaselineRow {
        fixture: "wps_invoice_ledger.xls",
        scenario: "等长改备注 I5(急件->加急) [测ETExtData限制]",
        mode: "纯CELLAN",
        outcome: out,
        detail: det,
    });

    // 1c) M1a target: Grow short remark I5: "急件" -> long Chinese+ASCII remark
    let (out, det) = try_pure_cellan_edit(
        Path::new(FIXTURE_INVOICE),
        |wb| {
            wb.sheets[0].set(
                4,
                8,
                Cell {
                    value: Value::Text("紧急专票已核验-需财务总监复核并附合同扫描件2026-Q4".into()),
                    formula: None,
                },
            );
        },
        None::<fn(&mut sheetcore::Workbook)>,
    );
    rows.push(BaselineRow {
        fixture: "wps_invoice_ledger.xls",
        scenario: "M1a目标: 短备注改长备注 I5(2字->27字)",
        mode: "纯CELLAN",
        outcome: out,
        detail: det,
    });

    // 1d) M1b target: Fill previously blank styled remark cell I10 (row 9, col 8)
    let (out, det) = try_pure_cellan_edit(
        Path::new(FIXTURE_INVOICE),
        |wb| {
            wb.sheets[0].set(
                9,
                8,
                Cell {
                    value: Value::Text("空白备注格新增内容测试".into()),
                    formula: None,
                },
            );
        },
        None::<fn(&mut sheetcore::Workbook)>,
    );
    rows.push(BaselineRow {
        fixture: "wps_invoice_ledger.xls",
        scenario: "M1b目标: 空白格新填备注 I10",
        mode: "纯CELLAN",
        outcome: out,
        detail: det,
    });

    // --- 2. Template 2: wps_recon_attendance.xls ---
    // 2a) Edit existing amount E5 (row 4, col 4): 100 -> 120 -> 150
    let (out, det) = try_pure_cellan_edit(
        Path::new(FIXTURE_RECON),
        |wb| {
            wb.sheets[0].set(4, 4, Cell { value: Value::Number(120.0), formula: None });
        },
        Some(|wb: &mut sheetcore::Workbook| {
            wb.sheets[0].set(4, 4, Cell { value: Value::Number(150.0), formula: None });
        }),
    );
    rows.push(BaselineRow {
        fixture: "wps_recon_attendance.xls",
        scenario: "改已有金额 E5(100->120->150) 连续2次保存",
        mode: "纯CELLAN",
        outcome: out,
        detail: det,
    });

    // 2b) M1a target: Grow short remark H5 (row 4, col 7): "待查" -> long remark (across 8224B SST+CONTINUE!)
    let (out, det) = try_pure_cellan_edit(
        Path::new(FIXTURE_RECON),
        |wb| {
            wb.sheets[0].set(
                4,
                7,
                Cell {
                    value: Value::Text("已核查异常差额-对方财务已回执确认2026年12月".into()),
                    formula: None,
                },
            );
        },
        None::<fn(&mut sheetcore::Workbook)>,
    );
    rows.push(BaselineRow {
        fixture: "wps_recon_attendance.xls",
        scenario: "M1a目标: 跨CONTINUE-SST改长备注 H5",
        mode: "纯CELLAN",
        outcome: out,
        detail: det,
    });

    // 2c) M1b target: Fill previously blank remark H8 (row 7, col 7)
    let (out, det) = try_pure_cellan_edit(
        Path::new(FIXTURE_RECON),
        |wb| {
            wb.sheets[0].set(
                7,
                7,
                Cell {
                    value: Value::Text("补录对账说明".into()),
                    formula: None,
                },
            );
        },
        None::<fn(&mut sheetcore::Workbook)>,
    );
    rows.push(BaselineRow {
        fixture: "wps_recon_attendance.xls",
        scenario: "M1b目标: 空白格新填备注 H8",
        mode: "纯CELLAN",
        outcome: out,
        detail: det,
    });

    // --- 3. real_excel.xls ---
    let (out, det) = try_pure_cellan_edit(
        Path::new(FIXTURE_REAL_EXCEL),
        |wb| {
            let target = wb.sheets[0]
                .iter()
                .find(|(_, c)| c.formula.is_none() && matches!(c.value, Value::Number(_)))
                .map(|(p, _)| p);
            if let Some(pos) = target {
                wb.sheets[0].set(pos.row, pos.col, Cell { value: Value::Number(999.0), formula: None });
            }
        },
        Some(|wb: &mut sheetcore::Workbook| {
            let target = wb.sheets[0]
                .iter()
                .find(|(_, c)| c.formula.is_none() && matches!(c.value, Value::Number(_)))
                .map(|(p, _)| p);
            if let Some(pos) = target {
                wb.sheets[0].set(pos.row, pos.col, Cell { value: Value::Number(888.0), formula: None });
            }
        }),
    );
    rows.push(BaselineRow {
        fixture: "real_excel.xls",
        scenario: "改已有数值 连续2次保存",
        mode: "纯CELLAN",
        outcome: out,
        detail: det,
    });

    // --- 4. features.xls ---
    let (out, det) = try_pure_cellan_edit(
        Path::new(FIXTURE_FEATURES),
        |wb| {
            // B2 (row 1, col 1) = 10 -> 25 -> 30
            wb.sheets[0].set(1, 1, Cell { value: Value::Number(25.0), formula: None });
        },
        Some(|wb: &mut sheetcore::Workbook| {
            wb.sheets[0].set(1, 1, Cell { value: Value::Number(30.0), formula: None });
        }),
    );
    rows.push(BaselineRow {
        fixture: "features.xls",
        scenario: "改已有数值 B2(10->25->30) 连续2次保存",
        mode: "纯CELLAN",
        outcome: out,
        detail: det,
    });

    eprintln!("\n=== M0 PURE-CELLAN BASELINE LEDGER (origin/main b2262bd2) ===");
    for r in &rows {
        eprintln!("| {} | {} | {} | {} | {} |", r.fixture, r.scenario, r.mode, r.outcome, r.detail);
    }

    // Hard safety invariants that MUST hold already in M0:
    // Every rejected edit above has already asserted byte-for-byte original preservation.
    // Every fixture must open without panicking.
    for r in &rows {
        assert_ne!(r.outcome, "OPEN_ERR", "fixture {} failed to open: {}", r.fixture, r.detail);
    }
}

fn run_host_verify(
    workbook: &Path,
    provider: &str,
    mode: &str,
    extra_args: &[&str],
) -> serde_json::Value {
    // M4 stages a private read-only copy and checks the host's actual repair
    // signal. Some WPS builds have no RepairMode property. Keep that unknown
    // explicit, and require xlNormalLoad on Excel when the property is absent.
    let snap = super::biff8_m4_release_matrix::must_host_verify(workbook, provider, mode, extra_args);
    super::biff8_m4_release_matrix::assert_host_clean_open(&snap, provider, "M0");
    eprintln!("[M0] {provider} {} repairModeKnown={} repairMode={} xlCorruptLoad={}",
        snap["version"], snap["repairModeKnown"], snap["repairMode"], snap["excelCorruptLoad"]);
    snap
}

/// Live desktop WPS (primary) + Excel (auxiliary) M0 baseline matrix.
/// Run explicitly with:
/// `cargo test --offline -p sheetcore --test biff8_m0_baseline m0_host_baseline_wps_primary_and_excel_aux -- --ignored --nocapture`
#[test]
#[ignore = "requires local desktop WPS (KET.Application) and Excel (Excel.Application)"]
fn m0_host_baseline_wps_primary_and_excel_aux() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Test Template 1 (wps_invoice_ledger.xls) pure-CELLAN amount edit (E5: 100 -> 120, then 120 -> 130)
    //    and verify in WPS 12.0 (primary) + Excel 16.0 (auxiliary):
    //    - Formula F5 = 10 * 130 = 1300 (+300), F43 increases by +300, Sheet2 B9 increases by +300!
    //    - PivotTable RegionPivot after RefreshTable() total increases by +300 (201438.4068 -> 201738.4068)!
    //    - External WPS re-edit & re-save -> CELLAN re-open!
    let t1_work = dir.path().join("wps_invoice_ledger.xls");
    std::fs::copy(FIXTURE_INVOICE, &t1_work).unwrap();
    let probes_t1 = r#"{"发票明细":["E5","F5","F43","H43","I5"],"汇总分析":["B5","B9","B11","B36"]}"#;

    let wps_orig = run_host_verify(&t1_work, "KET.Application", "Snapshot", &["-ProbeCellsJson", probes_t1]);
    let orig_f43 = wps_orig["sheets"][0]["probes"]["F43"]["value"].as_f64().unwrap();
    let orig_b9 = wps_orig["sheets"][1]["probes"]["B9"]["value"].as_f64().unwrap();
    assert!((orig_f43 - orig_b9).abs() < 1e-6);

    let (mut wb, _diag) = xlsx::load_diag(&t1_work).unwrap();
    assert!(wb.biff8_source.is_some(), "Template 1 should attach biff8_source for pure-Rust patch");
    wb.sheets[0].set(4, 4, Cell { value: Value::Number(120.0), formula: None });
    let r1 = xlsx::save_atomic_with_receipt(&t1_work, &wb).expect("1st pure-CELLAN save E5=120");
    r1.apply_to(&mut wb);
    wb.sheets[0].set(4, 4, Cell { value: Value::Number(130.0), formula: None });
    let r2 = xlsx::save_atomic_with_receipt(&t1_work, &wb).expect("2nd pure-CELLAN save E5=130");
    r2.apply_to(&mut wb);

    for provider in ["KET.Application", "Excel.Application"] {
        let snap = run_host_verify(&t1_work, provider, "Snapshot", &["-ProbeCellsJson", probes_t1]);
        assert_eq!(snap["fileFormat"].as_i64(), Some(56));
        let e5 = snap["sheets"][0]["probes"]["E5"]["value"].as_f64().unwrap();
        let f5 = snap["sheets"][0]["probes"]["F5"]["value"].as_f64().unwrap();
        let f43 = snap["sheets"][0]["probes"]["F43"]["value"].as_f64().unwrap();
        let b9 = snap["sheets"][1]["probes"]["B9"]["value"].as_f64().unwrap();
        assert!((e5 - 130.0).abs() < 1e-6, "{provider} E5={e5}");
        assert!((f5 - 1300.0).abs() < 1e-6, "{provider} F5={f5}");
        assert!((f43 - (orig_f43 + 300.0)).abs() < 1e-4, "{provider} F43={f43} expected {}", orig_f43 + 300.0);
        assert!((b9 - (orig_b9 + 300.0)).abs() < 1e-4, "{provider} Sheet2!B9={b9} expected {}", orig_b9 + 300.0);
        assert_eq!(snap["sheets"][0]["commentsCount"].as_u64(), Some(2));
        assert_eq!(snap["sheets"][0]["hyperlinksCount"].as_u64(), Some(2));
        assert_eq!(snap["sheets"][1]["chartsCount"].as_u64(), Some(1));
        assert_eq!(snap["sheets"][1]["pivotTablesCount"].as_u64(), Some(1));
        assert_eq!(snap["sheets"][1]["pivots"][0]["refreshed"].as_bool(), Some(true));
        assert_eq!(snap["sheets"][1]["pivots"][0]["refresh"]["returned"].as_bool(), Some(true));
        assert_eq!(snap["recalculation"].as_str(), Some("CalculateFull"));
        let pt_vals = snap["sheets"][1]["pivots"][0]["dataAfter"].as_array().unwrap();
        let has_updated_total = pt_vals.iter().filter_map(|v| v.as_f64()).any(|v| (v - (orig_f43 + 300.0)).abs() < 1e-2);
        assert!(has_updated_total, "{provider} PivotTable after RefreshTable() missing updated total {}: {pt_vals:?}", orig_f43 + 300.0);
        eprintln!("[M0 HOST OK] {provider} on pure-CELLAN 2x-saved wps_invoice_ledger.xls: F43={f43}, Sheet2!B9={b9}, Pivot refreshed OK");
    }

    // External WPS re-edit & re-save -> CELLAN re-open loop!
    let t1_wps_resaved = dir.path().join("wps_invoice_ledger_wps_resaved.xls");
    let _resave_snap = run_host_verify(
        &t1_work,
        "KET.Application",
        "ReeditResave",
        &[
            "-ExternalEditSheet", "发票明细",
            "-ExternalEditCell", "E5",
            "-ExternalEditValue", "150",
            "-OutPath", t1_wps_resaved.to_str().unwrap(),
            "-ProbeCellsJson", probes_t1,
        ],
    );
    let (reopened, _rdiag) = xlsx::load_diag(&t1_wps_resaved).expect("CELLAN reopen after WPS external edit+save");
    assert_eq!(reopened.sheets[0].value(4, 4), Value::Number(150.0));
    eprintln!("[M0 HOST OK] External WPS re-edit(E5=150) + re-save -> CELLAN reopen verified!");

    // 2. Test Template 2 (wps_recon_attendance.xls) pure-CELLAN amount edit (E5: 100 -> 125 -> 140)
    //    and verify in WPS 12.0 + Excel 16.0 (including Table ListObject, AutoFilter, CF, DV, Protected Sheet 2!)
    let t2_work = dir.path().join("wps_recon_attendance.xls");
    std::fs::copy(FIXTURE_RECON, &t2_work).unwrap();
    let probes_t2 = r#"{"对账单":["E5","E23","G5","H5"],"考勤表":["I4","I12"]}"#;
    let t2_orig = run_host_verify(&t2_work, "KET.Application", "Snapshot", &["-ProbeCellsJson", probes_t2]);
    let orig_e23 = t2_orig["sheets"][0]["probes"]["E23"]["value"].as_f64().unwrap();

    let (mut wb2, _) = xlsx::load_diag(&t2_work).unwrap();
    wb2.sheets[0].set(4, 4, Cell { value: Value::Number(125.0), formula: None });
    let r1 = xlsx::save_atomic_with_receipt(&t2_work, &wb2).expect("1st pure-CELLAN save T2 E5=125");
    r1.apply_to(&mut wb2);
    wb2.sheets[0].set(4, 4, Cell { value: Value::Number(140.0), formula: None });
    let r2 = xlsx::save_atomic_with_receipt(&t2_work, &wb2).expect("2nd pure-CELLAN save T2 E5=140");
    r2.apply_to(&mut wb2);

    for provider in ["KET.Application", "Excel.Application"] {
        let snap = run_host_verify(&t2_work, provider, "Snapshot", &["-ProbeCellsJson", probes_t2]);
        assert_eq!(snap["fileFormat"].as_i64(), Some(56));
        let e5 = snap["sheets"][0]["probes"]["E5"]["value"].as_f64().unwrap();
        let e23 = snap["sheets"][0]["probes"]["E23"]["value"].as_f64().unwrap();
        assert!((e5 - 140.0).abs() < 1e-6);
        assert!((e23 - (orig_e23 + 40.0)).abs() < 1e-4, "{provider} SUBTOTAL E23={e23} expected {}", orig_e23 + 40.0);
        assert_eq!(snap["sheets"][0]["autoFilterMode"].as_bool(), Some(true));
        assert_eq!(snap["sheets"][0]["filterMode"].as_bool(), Some(true));
        assert_eq!(snap["sheets"][0]["hiddenRows"].as_u64(), Some(9));
        assert_eq!(snap["sheets"][0]["cfCount"].as_u64(), Some(3));
        assert_eq!(snap["sheets"][1]["protectContents"].as_bool(), Some(true));
        assert_eq!(snap["sheets"][3]["listObjectsCount"].as_u64(), Some(1));
        eprintln!("[M0 HOST OK] {provider} on pure-CELLAN 2x-saved wps_recon_attendance.xls: E23={e23}, AF/CF/DV/Prot/Table all intact!");
    }

    // 3. Also test WPS COM-assisted route (`office_compat::enable()`) for growing remark on Template 1 & Template 2
    //    so our M0 baseline ledger explicitly covers BOTH Pure-CELLAN AND WPS-COM-Assisted outcomes!
    sheetcore::office_compat::enable();
    for (name, fixture, row, col, new_text) in [
        ("wps_invoice_ledger.xls", FIXTURE_INVOICE, 4u32, 8u32, "WPS辅助测试-紧急专票已核验并归档2026-Q4"),
        ("wps_recon_attendance.xls", FIXTURE_RECON, 4u32, 7u32, "WPS辅助测试-异常差额已核查回执确认"),
        ("features.xls", FIXTURE_FEATURES, 1u32, 0u32, "甲-加长测试"),
    ] {
        let work = dir.path().join(format!("com_{name}"));
        std::fs::copy(fixture, &work).unwrap();
        let orig = std::fs::read(&work).unwrap();
        match xlsx::load_diag(&work) {
            Ok((mut wb, _)) => {
                wb.sheets[0].set(row, col, Cell { value: Value::Text(new_text.into()), formula: None });
                match xlsx::save_atomic_with_receipt(&work, &wb) {
                    Ok(_) => {
                        let snap = run_host_verify(&work, "KET.Application", "Snapshot", &[]);
                        let xsnap = run_host_verify(&work, "Excel.Application", "Snapshot", &[]);
                        eprintln!(
                            "[M0 COM-ASSISTED OK] {name} grow-remark => WPS fmt={}/repair={}, Excel fmt={}/repair={}",
                            snap["fileFormat"], snap["repairMode"], xsnap["fileFormat"], xsnap["repairMode"]
                        );
                    }
                    Err(e) => {
                        assert_eq!(orig, std::fs::read(&work).unwrap(), "COM save fail must keep original untouched");
                        eprintln!("[M0 COM-ASSISTED REJECTED/PROTECTED] {name} grow-remark => {e:#}");
                    }
                }
            }
            Err(e) => {
                eprintln!("[M0 COM-ASSISTED OPEN_ERR] {name} => {e:#}");
            }
        }
    }
}


#[test]
fn two_save_rejection_uses_the_first_successful_bytes() {
    fn edit(b: &mut sheetcore::Workbook, row: u32, v: f64) {
        b.sheet_mut(0).set(row, 0, Cell { value: Value::Number(v), formula: None });
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rounds.xls");
    let mut wb = sheetcore::Workbook::new_blank();
    edit(&mut wb, 0, 11.);
    sheetcore::xls_write::write(&path, &wb).unwrap();
    let seed = std::fs::read(&path).unwrap();
    for (r1, r2, expectation) in [(65_536, 0, "first"), (0, 65_536, "second"), (0, 0, "both")] {
        let mut ran_second = false;
        let (result, detail) = try_pure_cellan_edit(
            &path, |b| edit(b, r1, 22.),
            Some(|b: &mut sheetcore::Workbook| {
                ran_second = true;
                assert_eq!(b.sheet(0).value(0, 0), Value::Number(22.));
                edit(b, r2, 33.);
            }),
        );
        assert_eq!(ran_second, expectation != "first");
        match expectation {
            "first" => assert_eq!(result, "REJECTED_ORIGINAL_PROTECTED", "{detail}"),
            "second" => assert_eq!(result, "SECOND_SAVE_REJECTED", "{detail}"),
            _ => assert_eq!(result, "PURE_CELLAN_REBUILD_2X_OK", "{detail}"),
        }
        assert_eq!(std::fs::read(&path).unwrap(), seed);
    }
}
