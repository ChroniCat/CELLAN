//! Regression tests for CELLAN M1-M4.1 BIFF8 SST & structural post-save metadata review fixes:
//! - Issue 08: Existing SST entries with 16-byte blank `ExtRst` phonetic header must not be reused
//!   as plain strings (`plain_map` / `plain_strings`), preventing `"复开后单元格内容不一致"`.
//! - Issue 09: Replaced/cleared/deleted sensitive text must be scrubbed from `/Workbook` SST bytes
//!   while keeping live SST indices stable and sibling CFB streams byte-identical.
//! - Sec 6.3: Repeated unique edits to the same cell reclaim scrubbed slots so SST unique count
//!   and `/Workbook` byte size remain bounded.
//! - Post-save structural metadata parity: `stage_structural_row_ops` verifies modeled metadata
//!   (`dv`, `hyperlinks`, `tables`, `merges`, `cf`, `filter`, `page`, `freeze`, `notes`,
//!   `effective_hidden_rows`, `hidden_cols`, `names`) on reopen.

use sheetcore::model::{Cell, Value};
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::xlsx;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const FIXTURE_FEATURES: &str = "tests/fixtures/qa01/formats/features.xls";
const FIXTURE_INVOICE: &str = "tests/fixtures/xls-m0/wps_invoice_ledger.xls";
const FIXTURE_RECON: &str = "tests/fixtures/xls-m0/wps_recon_attendance.xls";

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn cfb_streams(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut cf = cfb::open(path).unwrap_or_else(|e| panic!("open CFB {}: {e}", path.display()));
    let paths: Vec<PathBuf> = cf
        .walk()
        .filter(|e| e.is_stream())
        .map(|e| e.path().to_owned())
        .collect();
    paths
        .into_iter()
        .map(|p| {
            let mut buf = Vec::new();
            cf.open_stream(&p).unwrap().read_to_end(&mut buf).unwrap();
            (p, buf)
        })
        .collect()
}

fn non_workbook_streams(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut all = cfb_streams(path);
    all.remove(Path::new("/Workbook"));
    all.remove(Path::new("/Book"));
    all
}

fn read_workbook_stream(path: &Path) -> Vec<u8> {
    let mut all = cfb_streams(path);
    all.remove(Path::new("/Workbook"))
        .or_else(|| all.remove(Path::new("/Book")))
        .expect("missing /Workbook or /Book stream")
}

fn read_sst_counts(stream: &[u8]) -> (u32, u32) {
    let mut pos = 0usize;
    while pos + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
        if id == 0x00FC {
            let total = u32::from_le_bytes(stream[pos + 4..pos + 8].try_into().unwrap());
            let unique = u32::from_le_bytes(stream[pos + 8..pos + 12].try_into().unwrap());
            return (total, unique);
        }
        if id == 0x000A {
            break;
        }
        pos += 4 + len;
    }
    panic!("SST record not found");
}

fn find_first_sheet_labelsst_pair(stream: &[u8], cell_a: (u16, u16), cell_b: (u16, u16)) -> (u32, u32) {
    let mut pos = 0usize;
    let mut sheet_bof = None;
    while pos + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
        if id == 0x0085 && sheet_bof.is_none() && stream[pos + 4 + 5] == 0 {
            sheet_bof = Some(u32::from_le_bytes(stream[pos + 4..pos + 8].try_into().unwrap()) as usize);
        }
        pos += 4 + len;
        if id == 0x000A {
            break;
        }
    }
    let mut p = sheet_bof.expect("first worksheet BOUNDSHEET");
    let mut nested = 0usize;
    let mut found_a = None;
    let mut found_b = None;
    let mut first = true;
    while p + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        let body = &stream[p + 4..p + 4 + len];
        if id == 0x0809 && !first {
            nested += 1;
        } else if id == 0x000A {
            if nested == 0 {
                break;
            }
            nested -= 1;
        } else if nested == 0 && id == 0x00FD && body.len() == 10 {
            let r = u16::from_le_bytes([body[0], body[1]]);
            let c = u16::from_le_bytes([body[2], body[3]]);
            let isst = u32::from_le_bytes(body[6..10].try_into().unwrap());
            if (r, c) == cell_a {
                found_a = Some(isst);
            }
            if (r, c) == cell_b {
                found_b = Some(isst);
            }
        }
        first = false;
        p += 4 + len;
    }
    (
        found_a.expect("cell_a LABELSST"),
        found_b.expect("cell_b LABELSST"),
    )
}

/// Read the `flags` byte of every entry in a single-record (non-CONTINUE) SST (e.g. `features.xls`).
fn read_single_rec_sst_entry_flags(stream: &[u8]) -> Vec<u8> {
    let mut pos = 0usize;
    let mut sst_body = None;
    while pos + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
        if id == 0x00FC {
            sst_body = Some(&stream[pos + 4..pos + 4 + len]);
            break;
        }
        if id == 0x000A {
            break;
        }
        pos += 4 + len;
    }
    let b = sst_body.expect("SST record");
    let unique = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    let mut p = 8usize;
    let mut flags_out = Vec::with_capacity(unique);
    for _ in 0..unique {
        let cch = usize::from(u16::from_le_bytes([b[p], b[p + 1]]));
        let flags = b[p + 2];
        flags_out.push(flags);
        p += 3;
        let wide = (flags & 0x01) != 0;
        let runs = if (flags & 0x08) != 0 {
            let n = usize::from(u16::from_le_bytes([b[p], b[p + 1]]));
            p += 2;
            n
        } else {
            0
        };
        let ext = if (flags & 0x04) != 0 {
            let n = u32::from_le_bytes(b[p..p + 4].try_into().unwrap()) as usize;
            p += 4;
            n
        } else {
            0
        };
        p += cch * if wide { 2 } else { 1 } + runs * 4 + ext;
    }
    assert_eq!(p, b.len(), "SST entries must consume entire body");
    flags_out
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn utf16le_bytes(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn assert_secret_absent(stream: &[u8], secret: &str, label: &str) {
    assert!(
        !contains_subslice(stream, secret.as_bytes()),
        "{label}: raw UTF-8/ASCII bytes of `{secret}` still present in /Workbook stream"
    );
    let u16_bytes = utf16le_bytes(secret);
    assert!(
        !contains_subslice(stream, &u16_bytes),
        "{label}: raw UTF-16LE bytes of `{secret}` still present in /Workbook stream"
    );
}

#[test]
fn issue_08_features_xls_edit_to_existing_extrst_text_and_blank_a101_two_saves() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();

    // Case 1: Change A2 ("甲") -> existing "乙" (which carries 16-byte blank ExtRst in features.xls),
    // then enter "乙" into blank A101 (M1b row-block path), then perform consecutive Save #3!
    let feat = dir.path().join("features_issue08.xls");
    std::fs::copy(FIXTURE_FEATURES, &feat).unwrap();
    let orig_siblings = non_workbook_streams(&feat);

    let (mut wb, _) = xlsx::load_diag(&feat).unwrap();
    assert!(wb.biff8_source.is_some());
    assert_eq!(wb.sheets[0].value(1, 0), Value::Text("甲".into())); // A2
    assert_eq!(wb.sheets[0].value(2, 0), Value::Text("乙".into())); // A3 (carries 16-byte ExtRst)

    // Save #1: A2 "甲" -> plain "乙" (must NOT reuse ExtRst entry!)
    wb.sheets[0].set(1, 0, txt("乙"));
    let r1 = xlsx::save_atomic_with_receipt(&feat, &wb)
        .expect("Issue 08 Save #1: changing A2 '甲' -> '乙' on features.xls must succeed");
    r1.apply_to(&mut wb);
    assert_eq!(non_workbook_streams(&feat), orig_siblings);

    // Binary-level check: untouched A3 still points to an SST entry carrying ExtRst (cb_ext==16),
    // while newly written A2 points to a DIFFERENT strictly plain SST entry (c_run==0 && cb_ext==0)!
    {
        let s1 = read_workbook_stream(&feat);
        let (a2_isst, a3_isst) = find_first_sheet_labelsst_pair(&s1, (1, 0), (2, 0));
        assert_ne!(
            a2_isst, a3_isst,
            "edited plain A2 must NOT share A3's ExtRst SST index"
        );
        let sst_flags = read_single_rec_sst_entry_flags(&s1);
        assert_eq!(
            sst_flags[a2_isst as usize] & 0x0C,
            0,
            "edited A2 SST entry must be strictly plain (no FormatRun/ExtRst)"
        );
        assert_ne!(
            sst_flags[a3_isst as usize] & 0x04,
            0,
            "untouched A3 SST entry must retain its original ExtRst flag"
        );
    }

    let (re1, _) = xlsx::load_diag(&feat).unwrap();
    assert_eq!(re1.sheets[0].value(1, 0), Value::Text("乙".into()));
    assert_eq!(re1.sheets[0].value(2, 0), Value::Text("乙".into()));
    assert_eq!(re1.sheets[0].tables.len(), 1);
    assert_eq!(re1.sheets[0].tables[0].name, "T1");

    // Save #2: enter existing "乙" into blank A101 (row 100, col 0 -> M1b rowblock)
    wb.sheets[0].set(100, 0, txt("乙"));
    let r2 = xlsx::save_atomic_with_receipt(&feat, &wb)
        .expect("Issue 08 Save #2: entering '乙' in blank A101 must succeed");
    r2.apply_to(&mut wb);
    assert_eq!(non_workbook_streams(&feat), orig_siblings);

    let (re2, _) = xlsx::load_diag(&feat).unwrap();
    assert_eq!(re2.sheets[0].value(1, 0), Value::Text("乙".into()));
    assert_eq!(re2.sheets[0].value(2, 0), Value::Text("乙".into()));
    assert_eq!(re2.sheets[0].value(100, 0), Value::Text("乙".into()));

    // Save #3: subsequent edit on A2 and B2 continues to save cleanly
    wb.sheets[0].set(1, 0, txt("二次更新后文本"));
    wb.sheets[0].set(1, 1, num(88.5));
    let r3 = xlsx::save_atomic_with_receipt(&feat, &wb)
        .expect("Issue 08 Save #3: consecutive save must succeed");
    r3.apply_to(&mut wb);
    assert_eq!(non_workbook_streams(&feat), orig_siblings);

    let (re3, _) = xlsx::load_diag(&feat).unwrap();
    assert_eq!(re3.sheets[0].value(1, 0), Value::Text("二次更新后文本".into()));
    assert_eq!(re3.sheets[0].value(1, 1), Value::Number(88.5));
    assert_eq!(re3.sheets[0].value(2, 0), Value::Text("乙".into()));
    assert_eq!(re3.sheets[0].value(100, 0), Value::Text("乙".into()));

    // Case 2: Fresh features.xls copy -> directly write "乙" into blank A101 on Save #1 -> Save #2
    let feat2 = dir.path().join("features_issue08_blank_first.xls");
    std::fs::copy(FIXTURE_FEATURES, &feat2).unwrap();
    let (mut wb2, _) = xlsx::load_diag(&feat2).unwrap();
    wb2.sheets[0].set(100, 0, txt("乙"));
    let r2_1 = xlsx::save_atomic_with_receipt(&feat2, &wb2)
        .expect("Issue 08 fresh copy: entering '乙' in blank A101 on Save #1 must succeed");
    r2_1.apply_to(&mut wb2);
    wb2.sheets[0].set(1, 0, txt("乙"));
    let r2_2 = xlsx::save_atomic_with_receipt(&feat2, &wb2)
        .expect("Issue 08 fresh copy: changing A2 '甲' -> '乙' on Save #2 must succeed");
    r2_2.apply_to(&mut wb2);
    let (re_f2, _) = xlsx::load_diag(&feat2).unwrap();
    assert_eq!(re_f2.sheets[0].value(1, 0), Value::Text("乙".into()));
    assert_eq!(re_f2.sheets[0].value(2, 0), Value::Text("乙".into()));
    assert_eq!(re_f2.sheets[0].value(100, 0), Value::Text("乙".into()));

    // Case 3: Non-relocatable container (unknown vendor CFB stream) with ExtRst entries rejects
    // cleanly without mutating the file instead of falsely reusing an ExtRst SST entry.
    let vendor = dir.path().join("features_vendor_nonreloc.xls");
    std::fs::copy(FIXTURE_FEATURES, &vendor).unwrap();
    {
        let mut cf = cfb::open_rw(&vendor).unwrap();
        cf.create_storage("/VendorObjects").unwrap();
        cf.create_stream("/VendorObjects/attachment")
            .unwrap()
            .write_all(b"opaque-vendor-bytes")
            .unwrap();
        cf.flush().unwrap();
    }
    let orig_vendor = std::fs::read(&vendor).unwrap();
    let (mut wb_v, _) = xlsx::load_diag(&vendor).unwrap();
    wb_v.sheets[0].set(1, 0, txt("乙"));
    let err = xlsx::save_atomic_with_receipt(&vendor, &wb_v)
        .expect_err("non-relocatable ExtRst edit must be rejected cleanly");
    assert!(
        !format!("{err:#}").contains("复开后单元格内容不一致"),
        "should reject upfront rather than failing roundtrip mismatch, got: {err:#}"
    );
    assert_eq!(
        std::fs::read(&vendor).unwrap(),
        orig_vendor,
        "rejected non-relocatable save must leave original file untouched"
    );
}

#[test]
fn issue_09_replaced_cleared_and_deleted_sensitive_text_scrubbed_from_workbook() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();

    // 1. Replace unique ASCII + Unicode secrets on wps_invoice_ledger.xls (with /ETExtData & /_SX_DB_CUR/0001)
    //    with new text ("clean" / "已脱敏")
    {
        let work = dir.path().join("issue09_replace_new.xls");
        std::fs::copy(FIXTURE_INVOICE, &work).unwrap();
        let orig_siblings = non_workbook_streams(&work);
        assert!(orig_siblings.contains_key(Path::new("/ETExtData")));
        assert!(orig_siblings.contains_key(Path::new("/_SX_DB_CUR/0001")));

        let (mut wb, _) = xlsx::load_diag(&work).unwrap();
        let secret_ascii = "TOP_SECRET_ID_99887766";
        let secret_cjk = "绝密财务账号_88776655";
        wb.sheets[0].set(4, 8, txt(secret_ascii)); // I5 (existing LABELSST)
        wb.sheets[0].set(9, 8, txt(secret_cjk)); // I10 (styled BLANK -> M1b)
        let r1 = xlsx::save_atomic_with_receipt(&work, &wb).expect("Save #1 writing secrets");
        r1.apply_to(&mut wb);

        let stream1 = read_workbook_stream(&work);
        assert!(
            contains_subslice(&stream1, secret_ascii.as_bytes())
                || contains_subslice(&stream1, &utf16le_bytes(secret_ascii)),
            "sanity: secret_ascii should exist after Save #1"
        );
        assert!(
            contains_subslice(&stream1, &utf16le_bytes(secret_cjk)),
            "sanity: secret_cjk should exist after Save #1"
        );

        // Save #2: replace both secrets with clean strings
        wb.sheets[0].set(4, 8, txt("clean"));
        wb.sheets[0].set(9, 8, txt("已脱敏"));
        let r2 = xlsx::save_atomic_with_receipt(&work, &wb).expect("Save #2 replacing secrets");
        r2.apply_to(&mut wb);

        let stream2 = read_workbook_stream(&work);
        assert_secret_absent(&stream2, secret_ascii, "replace-with-new ASCII");
        assert_secret_absent(&stream2, secret_cjk, "replace-with-new CJK");
        assert_eq!(
            non_workbook_streams(&work),
            orig_siblings,
            "/ETExtData and /_SX_DB_CUR/0001 must remain byte-identical"
        );

        let (re, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(re.sheets[0].value(4, 8), Value::Text("clean".into()));
        assert_eq!(re.sheets[0].value(9, 8), Value::Text("已脱敏".into()));
        assert_eq!(re.sheets[0].value(5, 8), Value::Text("常规".into()));
    }

    // 2. Replace unique secret with an ALREADY-EXISTING SST string ("常规") — must trigger
    //    relocation even though no new string is interned (`!sst.is_dirty()`), scrubbing the secret!
    {
        let work = dir.path().join("issue09_replace_existing.xls");
        std::fs::copy(FIXTURE_INVOICE, &work).unwrap();
        let orig_siblings = non_workbook_streams(&work);
        let (mut wb, _) = xlsx::load_diag(&work).unwrap();

        let secret = "TOP_SECRET_ID_99887766";
        wb.sheets[0].set(4, 8, txt(secret));
        let r1 = xlsx::save_atomic_with_receipt(&work, &wb).expect("Save #1 secret");
        r1.apply_to(&mut wb);

        // Replace I5 with "常规" (already in SST, shared by I6..I8!)
        wb.sheets[0].set(4, 8, txt("常规"));
        let r2 = xlsx::save_atomic_with_receipt(&work, &wb)
            .expect("Save #2 replacing secret with existing SST string");
        r2.apply_to(&mut wb);

        let stream2 = read_workbook_stream(&work);
        assert_secret_absent(&stream2, secret, "replace-with-existing-sst");
        assert_eq!(non_workbook_streams(&work), orig_siblings);

        let (re, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(re.sheets[0].value(4, 8), Value::Text("常规".into()));
        assert_eq!(re.sheets[0].value(5, 8), Value::Text("常规".into()));
        assert_eq!(re.sheets[0].value(6, 8), Value::Text("常规".into()));
    }

    // 3. Shared secret stays alive while another cell still references it, then gets scrubbed
    //    as soon as the last reference is cleared or replaced!
    {
        let work = dir.path().join("issue09_shared_refcount.xls");
        std::fs::copy(FIXTURE_INVOICE, &work).unwrap();
        let orig_siblings = non_workbook_streams(&work);
        let (mut wb, _) = xlsx::load_diag(&work).unwrap();

        let secret = "SHARED_SECRET_TOKEN_445566";
        wb.sheets[0].set(4, 8, txt(secret));
        wb.sheets[0].set(9, 8, txt(secret));
        let r1 = xlsx::save_atomic_with_receipt(&work, &wb).unwrap();
        r1.apply_to(&mut wb);

        // Clear only I5 -> I10 still references secret
        wb.sheets[0].set(4, 8, Cell::default());
        let r2 = xlsx::save_atomic_with_receipt(&work, &wb).unwrap();
        r2.apply_to(&mut wb);
        let (re2, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(re2.sheets[0].value(4, 8), Value::Empty);
        assert_eq!(re2.sheets[0].value(9, 8), Value::Text(secret.into()));

        // Now clear I10 -> secret has 0 references and must be scrubbed!
        wb.sheets[0].set(9, 8, Cell::default());
        let r3 = xlsx::save_atomic_with_receipt(&work, &wb).unwrap();
        r3.apply_to(&mut wb);
        let stream3 = read_workbook_stream(&work);
        assert_secret_absent(&stream3, secret, "clear-last-ref");
        assert_eq!(non_workbook_streams(&work), orig_siblings);
        let (re3, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(re3.sheets[0].value(9, 8), Value::Empty);
    }

    // 4. Structural DeleteRows removing a row containing a unique secret must also scrub it!
    {
        let work = dir.path().join("issue09_delete_row_scrub.xls");
        std::fs::copy(FIXTURE_INVOICE, &work).unwrap();
        let orig_siblings = non_workbook_streams(&work);
        let (mut wb, _) = xlsx::load_diag(&work).unwrap();

        let secret = "STRUCTURAL_ROW_SECRET_776655";
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 1 });
        wb.sheets[0].set(10, 8, txt(secret));
        let r1 = xlsx::save_atomic_with_receipt(&work, &wb).expect("Save #1 insert row with secret");
        r1.apply_to(&mut wb);

        apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 10, n: 1 });
        let r2 = xlsx::save_atomic_with_receipt(&work, &wb).expect("Save #2 delete row with secret");
        r2.apply_to(&mut wb);

        let stream2 = read_workbook_stream(&work);
        assert_secret_absent(&stream2, secret, "structural-delete-row");
        assert_eq!(non_workbook_streams(&work), orig_siblings);
    }

    // 5. Multi-CONTINUE 8224-byte SST fixture (`wps_recon_attendance.xls`): write secret, save,
    //    replace with "clean", save -> secret scrubbed across CONTINUE rebuild, /ETExtData intact!
    {
        let work = dir.path().join("issue09_continue_sst_recon.xls");
        std::fs::copy(FIXTURE_RECON, &work).unwrap();
        let orig_siblings = non_workbook_streams(&work);
        assert!(orig_siblings.contains_key(Path::new("/ETExtData")));

        let (mut wb, _) = xlsx::load_diag(&work).unwrap();
        let secret = "CONTINUE_SST_SECRET_55667788";
        wb.sheets[0].set(4, 7, txt(secret)); // H5
        let r1 = xlsx::save_atomic_with_receipt(&work, &wb).expect("Save #1 recon secret");
        r1.apply_to(&mut wb);

        wb.sheets[0].set(4, 7, txt("clean"));
        let r2 = xlsx::save_atomic_with_receipt(&work, &wb).expect("Save #2 recon clean");
        r2.apply_to(&mut wb);

        let stream2 = read_workbook_stream(&work);
        assert_secret_absent(&stream2, secret, "recon-continue-sst");
        assert_eq!(non_workbook_streams(&work), orig_siblings);
        let (re2, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(re2.sheets[0].value(4, 7), Value::Text("clean".into()));
        assert_eq!(re2.sheets[3].tables.len(), 1);
    }
}

#[test]
fn sec_6_3_fifty_repeated_unique_edits_keep_sst_unique_count_and_size_bounded() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("sec63_bounded_sst.xls");
    std::fs::copy(FIXTURE_INVOICE, &work).unwrap();
    let orig_siblings = non_workbook_streams(&work);
    let orig_stream = read_workbook_stream(&work);
    let (orig_total, orig_unique) = read_sst_counts(&orig_stream);

    let (mut wb, _) = xlsx::load_diag(&work).unwrap();

    for round in 0..50usize {
        let val = format!("第{round:02}轮财务核销唯一备注_UNIQUE_PAYLOAD_{round:04}_2026");
        wb.sheets[0].set(4, 8, txt(&val));
        let r = xlsx::save_atomic_with_receipt(&work, &wb)
            .unwrap_or_else(|e| panic!("round {round} save failed: {e:#}"));
        r.apply_to(&mut wb);
    }

    let final_stream = read_workbook_stream(&work);
    let (final_total, final_unique) = read_sst_counts(&final_stream);
    assert_eq!(final_total, orig_total, "SST cstTotal must stay unchanged for in-place text edits");
    assert!(
        final_unique <= orig_unique + 1,
        "SST unique count grew unboundedly: orig={orig_unique}, final={final_unique} after 50 edits"
    );
    assert!(
        final_stream.len() <= orig_stream.len() + 1024,
        "/Workbook stream size grew unboundedly: orig={}, final={} after 50 edits",
        orig_stream.len(),
        final_stream.len()
    );
    assert_eq!(non_workbook_streams(&work), orig_siblings);

    // Every superseded round's unique payload must be scrubbed from `/Workbook`!
    for old_round in 0..49usize {
        let stale = format!("UNIQUE_PAYLOAD_{old_round:04}_2026");
        assert_secret_absent(&final_stream, &stale, &format!("round {old_round} stale text"));
    }

    let (reloaded, _) = xlsx::load_diag(&work).unwrap();
    assert_eq!(
        reloaded.sheets[0].value(4, 8),
        Value::Text("第49轮财务核销唯一备注_UNIQUE_PAYLOAD_0049_2026".into())
    );
    assert_eq!(reloaded.sheets[0].value(5, 8), Value::Text("常规".into()));
}

#[test]
fn structural_metadata_parity_passes_real_fixtures_across_two_consecutive_saves() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();

    // Verify wps_recon_attendance.xls (AutoFilter + CF + DV + HLINK + Table + Protection)
    // passes the strengthened post-save metadata parity check on both Save #1 and Save #2!
    let work = dir.path().join("parity_recon.xls");
    std::fs::copy(FIXTURE_RECON, &work).unwrap();
    let orig_siblings = non_workbook_streams(&work);

    let (mut wb, _) = xlsx::load_diag(&work).unwrap();
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 1 });
    wb.sheets[0].set(10, 0, txt("PARITY-01"));
    wb.sheets[0].set(10, 4, num(321.5));
    let r1 = xlsx::save_atomic_with_receipt(&work, &wb)
        .expect("Save #1 on wps_recon_attendance must pass full metadata parity");
    r1.apply_to(&mut wb);

    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 10, n: 1 });
    let r2 = xlsx::save_atomic_with_receipt(&work, &wb)
        .expect("Save #2 (DeleteRows) on wps_recon_attendance must pass full metadata parity");
    r2.apply_to(&mut wb);
    assert_eq!(non_workbook_streams(&work), orig_siblings);
}

#[test]
fn truncating_workbook_erases_released_sectors_on_scalar_and_structural_saves() {
    let dir = tempfile::tempdir().unwrap();
    for structural in [false, true] {
        let path = dir.path().join(format!("released-{structural}.xls"));
        std::fs::copy(FIXTURE_INVOICE, &path).unwrap();
        let siblings = non_workbook_streams(&path);
        let (mut wb, _) = xlsx::load_diag(&path).unwrap();
        let marker = "SCRUB_RELEASED_SECTOR_251046";
        let payload = format!("{}{marker}", "X".repeat(28000));
        let row = if structural {
            apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 1 });
            10
        } else {
            4
        };
        wb.sheets[0].set(row, 8, txt(&payload));
        xlsx::save_atomic_with_receipt(&path, &wb)
            .unwrap()
            .apply_to(&mut wb);
        assert!(contains_subslice(
            &std::fs::read(&path).unwrap(),
            marker.as_bytes()
        ));
        if structural {
            apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: row, n: 1 });
        } else {
            wb.sheets[0].set(row, 8, txt("clean"));
        }
        xlsx::save_atomic_with_receipt(&path, &wb)
            .unwrap()
            .apply_to(&mut wb);
        assert_secret_absent(
            &std::fs::read(&path).unwrap(),
            marker,
            "whole CFB, including free sectors",
        );
        assert_eq!(non_workbook_streams(&path), siblings);
        xlsx::load_diag(&path).unwrap();
    }
}

#[test]
fn unknown_vendor_stream_blocks_orphaning_an_sst_slot_without_modifying_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("opaque-reuse.xls");
    std::fs::copy(FIXTURE_INVOICE, &path).unwrap();
    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    wb.sheets[0].set(4, 8, txt("SINGLE_USE_SECRET_07018"));
    xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    {
        let mut cf = cfb::open_rw(&path).unwrap();
        cf.create_storage("/VendorObjects").unwrap();
        cf.create_stream("/VendorObjects/unknown.bin")
            .unwrap()
            .write_all(b"opaque")
            .unwrap();
        cf.flush().unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    assert!(wb.biff8_source.is_some());
    wb.sheets[0].set(4, 8, txt("常规"));
    let err = xlsx::save_atomic_with_receipt(&path, &wb).expect_err("must fail closed");
    assert!(format!("{err:#}").contains("共享文本"), "{err:#}");
    assert_eq!(std::fs::read(&path).unwrap(), before);

    // A remaining reference to the old entry makes fixed-length reuse safe.
    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    wb.sheets[0].set(5, 8, txt("OK"));
    xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    let (disk, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(disk.sheets[0].value(5, 8), Value::Text("OK".into()));
    assert_eq!(disk.sheets[0].value(6, 8), Value::Text("常规".into()));
}

#[test]
fn incomplete_sst_accounting_allows_safe_edits_but_rejects_losing_last_known_reference() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("incomplete-count.xls");
    std::fs::copy(FIXTURE_INVOICE, &path).unwrap();
    let mut stream = read_workbook_stream(&path);
    let mut p = 0usize;
    loop {
        let id = u16::from_le_bytes(stream[p..p + 2].try_into().unwrap());
        let len = u16::from_le_bytes(stream[p + 2..p + 4].try_into().unwrap()) as usize;
        assert_ne!(id, 0x000a, "fixture needs an SST");
        if id == 0x00fc {
            let total = u32::from_le_bytes(stream[p + 4..p + 8].try_into().unwrap());
            stream[p + 4..p + 8].copy_from_slice(&(total + 1).to_le_bytes());
            break;
        }
        p += 4 + len;
    }
    {
        let mut cf = cfb::open_rw(&path).unwrap();
        cf.open_stream("/Workbook")
            .unwrap()
            .write_all(&stream)
            .unwrap();
        cf.flush().unwrap();
    }
    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    assert!(wb.biff8_source.is_some());
    wb.sheets[0].set(4, 4, num(125.0));
    wb.sheets[0].set(5, 8, txt("OK")); // I7 and I8 still refer to 常规.
    wb.sheets[0].set(9, 8, txt("brand-new text")); // Adding a reference is safe.
    xlsx::save_atomic_with_receipt(&path, &wb)
        .unwrap()
        .apply_to(&mut wb);
    let before = std::fs::read(&path).unwrap();
    assert_eq!(wb.sheets[0].value(4, 8), Value::Text("急件".into()));
    for replacement in [txt("常规"), txt("another new value"), Cell::default()] {
        let mut edit = wb.clone();
        edit.sheets[0].set(4, 8, replacement);
        let err = xlsx::save_atomic_with_receipt(&path, &edit)
            .expect_err("cannot scrub or leave a secret behind");
        assert!(format!("{err:#}").contains("共享文本"), "{err:#}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}
