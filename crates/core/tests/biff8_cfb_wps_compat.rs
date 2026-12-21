//! Comprehensive tests for Phase 1 CFB sibling validators (`/Revision Log`, WPS `/ETExtData`
//! `0x0FF3..0x0FF6` + `extend_wps_etextdata_xfs` + style JamCRC), `xls_read` NOTE/OBJ/MSODRAWING
//! classification, and pure-Rust FIRST `.xls` open routing + `is_biff8_seamless_open`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sheetcore::model::{Cell, CellRef, Value, Workbook};
use sheetcore::notes::Note;
use sheetcore::office_compat::biff8_cfb_inspect as cfb_api;
use sheetcore::{office_compat, xls_read, xls_write, xlsx};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel)
}

fn push_rec(out: &mut Vec<u8>, tag: u16, body: &[u8]) {
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
}

fn build_empty_revision_log(user: Option<&str>, wide: bool) -> Vec<u8> {
    let mut out = Vec::new();
    // 0x0196 RRDHead (50B): version=0x0006, reserved=0, flag=0x0010, zero tail
    let mut head = [0u8; 50];
    head[0..2].copy_from_slice(&0x0006u16.to_le_bytes());
    head[4..6].copy_from_slice(&0x0010u16.to_le_bytes());
    push_rec(&mut out, 0x0196, &head);

    // 0x0195 RRDInfo (162B): strictly all-zero
    push_rec(&mut out, 0x0195, &[0u8; 162]);

    // Optional 0x0194 RRDUserView (162B)
    if let Some(name) = user {
        let mut uv = [0u8; 162];
        uv[0..4].copy_from_slice(&1u32.to_le_bytes());
        // Timestamp matching real WPS/Excel 2024-09-12 16:02:17
        uv[4..12].copy_from_slice(&[0xe8, 0x07, 0x09, 0x0c, 0x10, 0x02, 0x11, 0x04]);
        if wide {
            let units: Vec<u16> = name.encode_utf16().collect();
            uv[12..14].copy_from_slice(&(units.len() as u16).to_le_bytes());
            uv[14] = 1;
            let mut p = 15;
            for u in units {
                uv[p..p + 2].copy_from_slice(&u.to_le_bytes());
                p += 2;
            }
        } else {
            uv[12..14].copy_from_slice(&(name.len() as u16).to_le_bytes());
            uv[14] = 0;
            uv[15..15 + name.len()].copy_from_slice(name.as_bytes());
        }
        push_rec(&mut out, 0x0194, &uv);
    }

    push_rec(&mut out, 0x000A, &[]);
    out
}

fn build_0ff6_body(prefix: u16, sheet_idx: u16, sheet_name: &str, wide: bool) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&prefix.to_le_bytes());
    body.extend_from_slice(&sheet_idx.to_le_bytes());
    if wide {
        let units: Vec<u16> = sheet_name.encode_utf16().collect();
        body.extend_from_slice(&(units.len() as u16).to_le_bytes());
        body.push(1);
        for u in units {
            body.extend_from_slice(&u.to_le_bytes());
        }
    } else {
        body.extend_from_slice(&(sheet_name.len() as u16).to_le_bytes());
        body.push(0);
        body.extend_from_slice(sheet_name.as_bytes());
    }
    body.extend_from_slice(&[0u8; 6]);
    body
}

fn build_wps_etextdata_full(
    checksum: u32,
    xf_count: u16,
    sheet_count: u16,
    with_wps12_tail: bool,
    ff6_sheet_idx: u16,
    ff6_sheet_name: &str,
) -> Vec<u8> {
    let mut out = Vec::new();
    let bof = [
        0x01, 0x06, 0x00, 0x0f, 0x9a, 0x02, 0xd5, 0x07, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00,
        0x00,
    ];
    push_rec(&mut out, 0x0809, &bof);

    let mut payload = Vec::with_capacity(6 + usize::from(xf_count) * 8);
    payload.extend_from_slice(&checksum.to_le_bytes());
    payload.extend_from_slice(&xf_count.to_le_bytes());
    for i in 0..usize::from(xf_count) {
        let v = (i as u64).wrapping_mul(0x0101_0001).wrapping_add(0x00FF_C000);
        payload.extend_from_slice(&v.to_le_bytes());
    }
    for (idx, chunk) in payload.chunks(8224).enumerate() {
        push_rec(&mut out, if idx == 0 { 0x0FFB } else { 0x003C }, chunk);
    }

    for i in 0..sheet_count {
        let mut body = [0u8; 12];
        body[0..2].copy_from_slice(&i.to_le_bytes());
        body[2..4].copy_from_slice(&9u16.to_le_bytes());
        body[4..8].copy_from_slice(&0x0000_41c1u32.to_le_bytes());
        body[8..12].copy_from_slice(&0x0000_2e84u32.to_le_bytes());
        push_rec(&mut out, 0x0FF7, &body);
    }

    if with_wps12_tail {
        let ff6 = build_0ff6_body(0, ff6_sheet_idx, ff6_sheet_name, true);
        push_rec(&mut out, 0x0FF6, &ff6);
        push_rec(&mut out, 0x0FF5, &[0x01, 0x00, 0x01, 0x00]);
        push_rec(&mut out, 0x0FF4, &[0x03, 0x00]);
        push_rec(&mut out, 0x0FF3, &[0x03, 0x00, 0x02, 0x00]);
    }

    push_rec(&mut out, 0x000A, &[]);
    out
}

fn build_minimal_biff8_stream(extra_sheet_records: &[u8]) -> Vec<u8> {
    let mut globals = Vec::new();
    let mut bof_wb = [0u8; 16];
    bof_wb[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
    bof_wb[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
    push_rec(&mut globals, 0x0809, &bof_wb);

    let mut bs = Vec::new();
    bs.extend_from_slice(&0u32.to_le_bytes());
    bs.extend_from_slice(&0u16.to_le_bytes());
    bs.push(6);
    bs.push(0);
    bs.extend_from_slice(b"Sheet1");
    let patch_pos = globals.len() + 4;
    push_rec(&mut globals, 0x0085, &bs);
    push_rec(&mut globals, 0x000A, &[]);

    let sheet_offset = globals.len() as u32;
    globals[patch_pos..patch_pos + 4].copy_from_slice(&sheet_offset.to_le_bytes());

    let mut sheet = Vec::new();
    let mut bof_ws = [0u8; 16];
    bof_ws[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
    bof_ws[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
    push_rec(&mut sheet, 0x0809, &bof_ws);
    sheet.extend_from_slice(extra_sheet_records);
    push_rec(&mut sheet, 0x000A, &[]);

    let mut stream = globals;
    stream.extend_from_slice(&sheet);
    stream
}

fn count_wb_xfs_and_sheets(wb_stream: &[u8]) -> (usize, usize) {
    let mut xfs = 0usize;
    let mut sheets = 0usize;
    for (_, tag, _) in biff_records(wb_stream) {
        if tag == 0x00E0 {
            xfs += 1;
        } else if tag == 0x0085 {
            sheets += 1;
        } else if tag == 0x000A {
            break;
        }
    }
    (xfs, sheets)
}

#[test]
fn relocatable_cfb_path_allowlist_and_denylist() {
    for allowed in [
        "/",
        "/Workbook",
        "/workbook",
        "/Book",
        "/ETExtData",
        "/etextdata",
        "/\u{1}CompObj",
        "/\u{5}SummaryInformation",
        "/\u{5}DocumentSummaryInformation",
        "/Revision Log",
        "/revision log",
        "/_SX_DB_CUR",
        "/_SX_DB_CUR/0001",
        "/MsoDataStore",
        "/MsoDataStore/CustomXmlParts_Item(1)/Item",
        "/_VBA_PROJECT_CUR",
        "/_VBA_PROJECT_CUR/VBA/dir",
    ] {
        assert!(
            cfb_api::is_relocatable_cfb_path(Path::new(allowed)),
            "path must be allowed: {allowed:?}"
        );
    }

    for rejected in [
        "/VendorObjects",
        "/VendorObjects/attachment",
        "/Revision Log/nested",
        "/ETExtData/child",
        "/Workbook/sub",
        "/PrivateAttachment",
        "/_signatures",
        "/_xmlsignatures",
        "/EncryptedPackage",
        "/\u{6}DataSpaces",
        "/../Workbook",
    ] {
        assert!(
            !cfb_api::is_relocatable_cfb_path(Path::new(rejected)),
            "path must be rejected: {rejected:?}"
        );
    }
}

#[test]
fn revision_log_validator_accepts_empty_headers_and_rejects_active_changes() {
    // 1. Real-shaped 390-byte empty Revision Log (UTF-16LE "Administrator")
    let rev_390 = build_empty_revision_log(Some("Administrator"), true);
    assert_eq!(rev_390.len(), 390);
    cfb_api::validate_empty_revision_log(&rev_390).expect("390-byte empty Revision Log must pass");

    // 2. Empty Revision Log with 0 user views or compressed ASCII user
    let rev_0user = build_empty_revision_log(None, false);
    cfb_api::validate_empty_revision_log(&rev_0user).expect("0-user empty Revision Log must pass");
    let rev_ascii = build_empty_revision_log(Some("Alice"), false);
    cfb_api::validate_empty_revision_log(&rev_ascii)
        .expect("ASCII-user empty Revision Log must pass");

    // 3. Reject empty / truncated streams
    assert!(cfb_api::validate_empty_revision_log(&[]).is_err());
    assert!(cfb_api::validate_empty_revision_log(&rev_390[..386]).is_err());
    assert!(cfb_api::validate_empty_revision_log(&rev_390[..100]).is_err());

    // 4. Reject non-zero byte in 0x0195 RRDInfo
    let mut nonzero_info = rev_390.clone();
    nonzero_info[54 + 4 + 10] = 0x01;
    assert!(cfb_api::validate_empty_revision_log(&nonzero_info).is_err());

    // 5. Reject non-zero tail in 0x0196 RRDHead
    let mut nonzero_head = rev_390.clone();
    nonzero_head[4 + 20] = 0x01;
    assert!(cfb_api::validate_empty_revision_log(&nonzero_head).is_err());

    // 6. Reject actual tracked-change records (0x0138 RRDHead, 0x013B RRDChgCell, 0x013D RRDInsDel, 0x0137 RRInsertSh)
    for change_tag in [0x0138u16, 0x013B, 0x013D, 0x0137, 0x014B] {
        let mut with_change = rev_390[..rev_390.len() - 4].to_vec();
        push_rec(&mut with_change, change_tag, &[0u8; 16]);
        push_rec(&mut with_change, 0x000A, &[]);
        assert!(
            cfb_api::validate_empty_revision_log(&with_change).is_err(),
            "change tag 0x{change_tag:04X} must be rejected"
        );
    }

    // 7. Reject non-zero trailing padding in 0x0194
    let mut dirty_uv = rev_390.clone();
    dirty_uv[220 + 4 + 160] = 0xFF;
    assert!(cfb_api::validate_empty_revision_log(&dirty_uv).is_err());

    // 8. Reject trailing garbage after EOF
    let mut trailing = rev_390.clone();
    push_rec(&mut trailing, 0x000A, &[]);
    assert!(cfb_api::validate_empty_revision_log(&trailing).is_err());
}

#[test]
fn wps_etextdata_validates_wps12_tail_and_rejects_malformed_records() {
    // Valid WPS 12 ETExtData matching 货柜跟踪表.xls layout: 1227 XFs (8224 + 1598 CONTINUE),
    // 10 x 0x0FF7, 0x0FF6 (sheet 7 "已结清货柜"), 0x0FF5 (4B), 0x0FF4 (2B), 0x0FF3 (4B), 0x000A.
    let valid = build_wps_etextdata_full(0x4FA4_413D, 1227, 10, true, 7, "已结清货柜");
    assert_eq!(valid.len(), 10_063);
    let (xfs, sheets) = cfb_api::validate_wps_etextdata(&valid, Some(1227), Some(10))
        .expect("WPS 12 ETExtData with 0x0FF3..0x0FF6 must pass");
    assert_eq!((xfs, sheets), (1227, 10));

    // Reject wrong expected counts
    assert!(cfb_api::validate_wps_etextdata(&valid, Some(1226), Some(10)).is_err());
    assert!(cfb_api::validate_wps_etextdata(&valid, Some(1227), Some(9)).is_err());

    // Reject out-of-bounds 0x0FF6 sheet_idx (idx=10 when sheet_count=10)
    let bad_ff6_idx = build_wps_etextdata_full(0x4FA4_413D, 64, 10, true, 10, "越界表");
    assert!(cfb_api::validate_wps_etextdata(&bad_ff6_idx, Some(64), Some(10)).is_err());

    // Reject non-zero trailing 6 bytes in 0x0FF6
    let mut bad_ff6_tail = build_wps_etextdata_full(0x1122_3344, 64, 2, true, 1, "表2");
    let ff6_pos = 20 + (4 + 6 + 64 * 8) + 2 * 16;
    let ff6_len = usize::from(u16::from_le_bytes([
        bad_ff6_tail[ff6_pos + 2],
        bad_ff6_tail[ff6_pos + 3],
    ]));
    bad_ff6_tail[ff6_pos + 4 + ff6_len - 1] = 1;
    assert!(cfb_api::validate_wps_etextdata(&bad_ff6_tail, Some(64), Some(2)).is_err());

    // Reject wrong lengths on 0x0FF5 (must be 4B), 0x0FF4 (must be 2B), 0x0FF3 (must be 4B)
    for (tag, bad_body) in [
        (0x0FF5u16, vec![0u8; 6]),
        (0x0FF4, vec![0u8; 4]),
        (0x0FF3, vec![0u8; 2]),
        (0x0FF2, vec![0u8; 4]),
        (0x0FF8, vec![0u8; 4]),
    ] {
        let mut s = build_wps_etextdata_full(0x1122_3344, 64, 1, false, 0, "S1");
        let eof_pos = s.len() - 4;
        let mut inj = Vec::new();
        push_rec(&mut inj, tag, &bad_body);
        s.splice(eof_pos..eof_pos, inj);
        assert!(
            cfb_api::validate_wps_etextdata(&s, Some(64), Some(1)).is_err(),
            "tag 0x{tag:04X} with len {} must fail",
            bad_body.len()
        );
    }

    // Reject out-of-order tail (0x0FF3 before 0x0FF5)
    let mut ooo = build_wps_etextdata_full(0x1122_3344, 64, 1, false, 0, "S1");
    let eof_pos = ooo.len() - 4;
    let mut inj = Vec::new();
    push_rec(&mut inj, 0x0FF3, &[0; 4]);
    push_rec(&mut inj, 0x0FF5, &[0; 4]);
    ooo.splice(eof_pos..eof_pos, inj);
    assert!(cfb_api::validate_wps_etextdata(&ooo, Some(64), Some(1)).is_err());
}

#[test]
fn wps_style_checksum_matches_all_repo_wps_fixtures_and_extends_xfs_cleanly() {
    // 1. Verify exact JamCRC match against every WPS fixture in the repository!
    for rel in [
        "office-compat/native.et",
        "office-compat/native.ett",
        "xls-m0/wps_invoice_ledger.xls",
        "xls-m0/wps_recon_attendance.xls",
    ] {
        let path = fixture(rel);
        let mut cf = cfb::open(&path).unwrap();
        let mut wb = Vec::new();
        cf.open_stream("/Workbook").unwrap().read_to_end(&mut wb).unwrap();
        let mut et = Vec::new();
        cf.open_stream("/ETExtData").unwrap().read_to_end(&mut et).unwrap();

        let (wb_xfs, wb_sheets) = count_wb_xfs_and_sheets(&wb);
        let (et_xfs, et_sheets) =
            cfb_api::validate_wps_etextdata(&et, Some(wb_xfs), Some(wb_sheets)).unwrap();
        assert_eq!((et_xfs, et_sheets), (wb_xfs, wb_sheets), "{rel}");

        let stored_prefix = u32::from_le_bytes(et[24..28].try_into().unwrap());
        let computed = cfb_api::compute_wps_style_checksum(&wb).unwrap();
        assert_eq!(
            computed, stored_prefix,
            "{rel}: computed JamCRC 0x{computed:08X} != stored 0x{stored_prefix:08X}"
        );
    }

    // 2. Extend across the 8224-byte single-record -> CONTINUE boundary (1027 -> 1035 XFs)
    //    while preserving WPS 12 trailing records (0x0FF7..0x0FF3, 0x000A) byte-for-byte!
    let orig = build_wps_etextdata_full(0xCAFE_BABE, 1027, 4, true, 2, "明细表");
    // 6 + 1027 * 8 = 8222 <= 8224 (single 0x0FFB record, zero CONTINUE)
    assert_eq!(u16::from_le_bytes([orig[20], orig[21]]), 0x0FFB);
    assert_eq!(u16::from_le_bytes([orig[22], orig[23]]), 8222);
    let orig_tail_start = 20 + 4 + 8222;

    let extended = cfb_api::extend_wps_etextdata_xfs(&orig, 1027, 1035).unwrap();
    let (ext_xfs, ext_sheets) =
        cfb_api::validate_wps_etextdata(&extended, Some(1035), Some(4)).unwrap();
    assert_eq!((ext_xfs, ext_sheets), (1035, 4));
    // Must split into 8224-byte 0x0FFB + 62-byte 0x003C CONTINUE (6 + 1035*8 = 8286 = 8224 + 62)
    assert_eq!(u16::from_le_bytes([extended[20], extended[21]]), 0x0FFB);
    assert_eq!(u16::from_le_bytes([extended[22], extended[23]]), 8224);
    assert_eq!(&extended[24..28], &0xCAFE_BABEu32.to_le_bytes());
    assert_eq!(&extended[28..30], &1035u16.to_le_bytes());
    let cont_pos = 20 + 4 + 8224;
    assert_eq!(
        u16::from_le_bytes([extended[cont_pos], extended[cont_pos + 1]]),
        0x003C
    );
    assert_eq!(
        u16::from_le_bytes([extended[cont_pos + 2], extended[cont_pos + 3]]),
        62
    );
    // Original 1027*8 XF bytes preserved + last 8*8 = 64 bytes strictly zero
    let mut reassembled = Vec::new();
    reassembled.extend_from_slice(&extended[24..24 + 8224]);
    reassembled.extend_from_slice(&extended[cont_pos + 4..cont_pos + 4 + 62]);
    assert_eq!(&reassembled[6..6 + 1027 * 8], &orig[30..30 + 1027 * 8]);
    assert!(reassembled[6 + 1027 * 8..].iter().all(|&b| b == 0));
    // Trailing records (0x0FF7..0x0FF3, 0x000A) preserved byte-for-byte
    assert_eq!(&extended[cont_pos + 4 + 62..], &orig[orig_tail_start..]);

    // 3. With explicit checksum update on an already multi-chunk 1227 -> 1240 XF stream
    let big = build_wps_etextdata_full(0x4FA4_413D, 1227, 10, true, 7, "已结清货柜");
    let big_ext =
        cfb_api::extend_wps_etextdata_xfs_with_checksum(&big, 1227, 1240, Some(0x1234_5678))
            .unwrap();
    assert_eq!(
        cfb_api::validate_wps_etextdata(&big_ext, Some(1240), Some(10)).unwrap(),
        (1240, 10)
    );
    assert_eq!(&big_ext[24..28], &0x1234_5678u32.to_le_bytes());

    // 4. Reject shrinking or mismatched old_xf_count
    assert!(cfb_api::extend_wps_etextdata_xfs(&orig, 1027, 1026).is_err());
    assert!(cfb_api::extend_wps_etextdata_xfs(&orig, 1026, 1030).is_err());
}

fn replace_stream(path: &Path, name: &str, bytes: &[u8]) {
    let mut cf = cfb::open_rw(path).unwrap();
    cf.create_stream(name).unwrap().write_all(bytes).unwrap();
    cf.flush().unwrap();
}

fn sibling_streams(path: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut cf = cfb::open(path).unwrap();
    let paths: Vec<_> = cf.walk()
        .filter(|entry| entry.is_stream() && !entry.name().eq_ignore_ascii_case("Workbook"))
        .map(|entry| entry.path().to_owned())
        .collect();
    paths.into_iter().map(|part| {
        let mut bytes = Vec::new();
        cf.open_stream(&part).unwrap().read_to_end(&mut bytes).unwrap();
        (part, bytes)
    }).collect()
}

fn biff_records(bytes: &[u8]) -> impl Iterator<Item = (usize, u16, &[u8])> {
    let mut pos = 0;
    std::iter::from_fn(move || {
        let header = bytes.get(pos..pos + 4)?;
        let tag = u16::from_le_bytes([header[0], header[1]]);
        let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
        let start = pos;
        pos += 4 + len;
        Some((start, tag, &bytes[start + 4..pos]))
    })
}

fn global_xf_records(bytes: &[u8]) -> Vec<&[u8]> {
    biff_records(bytes).take_while(|&(_, tag, _)| tag != 0x000A)
        .filter_map(|(_, tag, body)| (tag == 0x00E0).then_some(body))
        .collect()
}

#[test]
fn wps_surplus_xfs_preserve_private_streams_across_cell_and_row_edits() {
    use sheetcore::structural::{Structural, apply_structural_wb};
    use sheetcore::style::CellStyle;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("surplus.xls");
    std::fs::copy(fixture("xls-m0/wps_invoice_ledger.xls"), &path).unwrap();
    let source = sheetcore::cfb::read_workbook_stream_file(&path).unwrap();
    let (xfs, sheets) = count_wb_xfs_and_sheets(&source);
    let checksum = cfb_api::compute_wps_style_checksum(&source).unwrap();
    let et = build_wps_etextdata_full(!checksum, xfs as u16 + 11, sheets as u16, false, 0, "");
    replace_stream(&path, "/ETExtData", &et);
    {
        let mut cf = cfb::open_rw(&path).unwrap();
        cf.create_storage_all("/MsoDataStore/CustomXmlParts_Item(1)").unwrap();
        cf.create_stream("/MsoDataStore/CustomXmlParts_Item(1)/Item")
            .unwrap().write_all(b"<allowEditUser/>").unwrap();
        cf.create_stream("/MsoDataStore/CustomXmlParts_Item(1)/Properties")
            .unwrap().write_all(b"<datastoreItem/>").unwrap();
    }

    let original_siblings = sibling_streams(&path);
    cfb_api::check_relocatable_cfb_file(&path, None, None).unwrap();
    let assert_preserved = || {
        let saved = sheetcore::cfb::read_workbook_stream_file(&path).unwrap();
        assert_eq!(count_wb_xfs_and_sheets(&saved), (xfs, sheets));
        assert_eq!(global_xf_records(&saved), global_xf_records(&source));
        assert_eq!(cfb_api::compute_wps_style_checksum(&saved).unwrap(), checksum);
        assert_eq!(sibling_streams(&path), original_siblings);
    };
    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(xlsx::is_biff8_seamless_open(&wb, &diag), "{diag:?}");
    let amount = Value::Number(123.5);
    let memo = Value::Text("surplus XF: a longer text with 汉字".into());
    wb.sheets[0].set(4, 4, Cell { value: amount.clone(), formula: None });
    wb.sheets[0].set(45, 1, Cell { value: memo.clone(), formula: None });
    xlsx::save_atomic_with_receipt(&path, &wb).unwrap().apply_to(&mut wb);
    assert_preserved();
    let (reopened, diag) = xlsx::load_diag(&path).unwrap();
    assert!(xlsx::is_biff8_seamless_open(&reopened, &diag));
    assert_eq!(reopened.sheets[0].value(4, 4), amount);
    assert_eq!(reopened.sheets[0].value(45, 1), memo);

    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 40, n: 1 });
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_preserved();
    let mut reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheets[0].value(4, 4), amount);
    assert_eq!(reopened.sheets[0].value(46, 1), memo);

    let saved = std::fs::read(&path).unwrap();
    let style_id = reopened.styles.intern(CellStyle {
        bold: true,
        format: "0.0000000\" synthetic units\"".into(),
        ..Default::default()
    });
    reopened.sheets[0].set_style(4, 4, style_id);
    let refusal = xlsx::save_atomic(&path, &reopened).unwrap_err();
    assert!(format!("{refusal:#}").contains("WPS"), "{refusal:#}");
    assert_eq!(std::fs::read(&path).unwrap(), saved);

    let mut rename_only = xlsx::load(&path).unwrap();
    assert!(sheetcore::sheet_ops::rename_sheet(&mut rename_only, 0, "Renamed"));
    let refusal = xlsx::save_atomic(&path, &rename_only).unwrap_err();
    assert!(format!("{refusal:#}").contains("ETExtData"), "{refusal:#}");
    assert_eq!(std::fs::read(&path).unwrap(), saved);
}

#[test]
fn wps_surplus_xfs_do_not_admit_short_truncated_or_wrong_sheet_extensions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("invalid.xls");
    std::fs::copy(fixture("xls-m0/wps_invoice_ledger.xls"), &path).unwrap();
    let source = sheetcore::cfb::read_workbook_stream_file(&path).unwrap();
    let (xfs, sheets) = count_wb_xfs_and_sheets(&source);
    let extension = |styles, sheets| build_wps_etextdata_full(0, styles, sheets, false, 0, "");
    // The BIFF8 style limit applies to real XFs. Opaque private slots may span CONTINUEs.
    replace_stream(&path, "/ETExtData", &extension(4096, sheets as u16));
    let (wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(xlsx::is_biff8_seamless_open(&wb, &diag));

    let mut truncated = extension(xfs as u16 + 11, sheets as u16);
    truncated.pop();
    for et in [
        extension(xfs as u16 - 1, sheets as u16),
        extension(xfs as u16 + 11, sheets as u16 + 1),
        truncated,
    ] {
        replace_stream(&path, "/ETExtData", &et);
        assert!(cfb_api::check_relocatable_cfb_file(&path, Some(xfs), Some(sheets)).is_err());
        assert!(cfb_api::check_relocatable_cfb_file(&path, None, None).is_err());
        let (wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(!xlsx::is_biff8_seamless_open(&wb, &diag), "{diag:?}");
    }
}

#[test]
fn wps_surplus_xfs_require_matching_workbook_xfcrc_and_valid_style_references() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad-xfcrc.xls");
    std::fs::copy(fixture("xls-m0/wps_invoice_ledger.xls"), &path).unwrap();
    let source = sheetcore::cfb::read_workbook_stream_file(&path).unwrap();
    let (xfs, sheets) = count_wb_xfs_and_sheets(&source);
    let et = build_wps_etextdata_full(0, xfs as u16 + 11, sheets as u16, false, 0, "");
    replace_stream(&path, "/ETExtData", &et);

    let find_record = |tag: u16| {
        biff_records(&source).find(|&(_, id, _)| id == tag)
            .unwrap_or_else(|| panic!("fixture is missing BIFF record {tag:04X}")).0
    };
    let pos = find_record(0x087C);
    // Changing the record type leaves every worksheet offset untouched but removes XFCRC.
    // Changing either its stored count or its checksum invalidates the existing XFCRC.
    for offset in [pos, pos + 4 + 14, pos + 4 + 16] {
        let mut damaged = source.clone();
        if offset == pos {
            damaged[pos..pos + 2].copy_from_slice(&0x0863u16.to_le_bytes()); // BOOKEXT
        } else {
            damaged[offset] ^= 1;
        }
        replace_stream(&path, "/Workbook", &damaged);
        let (wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(!xlsx::is_biff8_seamless_open(&wb, &diag), "{diag:?}");
    }

    // None of these references are covered by XFCRC. Each points inside the
    // private extension, one past the end of the main XF table.
    for (tag, field) in [
        (0x00FD, 4),  // LABELSST
        (0x00BE, 4),  // first styled blank in MULBLANK
        (0x0208, 14), // ROW
        (0x007D, 6),  // COLINFO
        (0x087D, 14), // XFExt
    ] {
        let body = find_record(tag) + 4;
        let mut invalid = source.clone();
        if tag == 0x0208 {
            invalid[body + 12] |= 0x80; // fGhostDirty makes ixfe a live row style
        }
        invalid[body + field..body + field + 2].copy_from_slice(&(xfs as u16).to_le_bytes());
        replace_stream(&path, "/Workbook", &invalid);
        let (wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(!xlsx::is_biff8_seamless_open(&wb, &diag), "tag {tag:04X}: {diag:?}");
    }

    // Unknown records or a nonzero trailer still prevent length-changing relocation.
    // Keep the style tables, XFCRC, cell references and known record positions intact.
    let mut unknown = source.clone();
    let header = find_record(0x0014); // worksheet HEADER
    unknown[header..header + 2].copy_from_slice(&0x7FB7u16.to_le_bytes());
    let mut trailer = source;
    trailer.push(1);
    for (case, damaged) in [("unknown record", unknown), ("nonzero trailer", trailer)] {
        replace_stream(&path, "/Workbook", &damaged);
        let (wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(!xlsx::is_biff8_seamless_open(&wb, &diag), "{case}: {diag:?}");
    }
}

#[test]
fn xls_read_classifies_modeled_notes_and_autofilter_objs_vs_unmodeled_shapes() {
    // 1. CELLAN-written workbook with classic plain NOTE (grbit=0, OBJ ot=25, MSODRAWING)
    //    must report ZERO false "批注" or "图形、图表或嵌入对象" unmodeled features!
    let dir = tempfile::tempdir().unwrap();
    let note_xls = dir.path().join("modeled_note.xls");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(100.0),
            formula: None,
        },
    );
    wb.sheets[0].notes.insert(
        CellRef::new(0, 0),
        Note {
            r: 0,
            c: 0,
            author: "审核员".into(),
            text: "标准批注内容".into(),
        },
    );
    xls_write::write(&note_xls, &wb).unwrap();
    let stream = sheetcore::cfb::read_workbook_stream_file(&note_xls).unwrap();
    let pre = xls_read::preflight_biff_stream(&stream);
    let fast = xls_read::load_biff_fast_stream(&note_xls, &stream, false, None).unwrap();
    assert!(
        pre.missing_features.is_empty(),
        "modeled NOTE + ot=25 OBJ + MSODRAWING must not flag unmodeled features: {:?}",
        pre.missing_features
    );
    assert_eq!(pre.missing_features, fast.missing_features);
    assert_eq!(
        fast.workbook.sheets[0].notes[&CellRef::new(0, 0)].text,
        "标准批注内容"
    );

    // 2. AutoFilter dropdown ComboBox OBJ (ot=20, FtSbs + passive FtLbsData lct=3) + msospt=201 MSODRAWING
    //    must NOT trigger "图形、图表或嵌入对象"!
    let mut af_obj = Vec::new();
    af_obj.extend_from_slice(&[
        0x15, 0x00, 0x12, 0x00, 0x14, 0x00, 0x02, 0x00, 0x01, 0x21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, // FtCmo ot=20
        0x0c, 0x00, 0x14, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0x64, 0, 1, 0, 0x0a, 0, 0, 0, 0x10, 0, 1,
        0, // FtSbs
        0x13, 0x00, 0x14, 0x00, 0, 0, 0, 0, 0x04, 0, 0x01, 0x03, 0, 0, 0x02, 0, 0x08, 0, 0x4e, 0,
        0, 0, 0, 0, // FtLbsData (cbFmla=0, lct=3) + FtEnd
    ]);
    let mut af_mso = Vec::new();
    // OfficeArtSpContainer (0xF004) containing OfficeArtFSP (msospt=201) + OfficeArtClientData (0xF011)
    let mut sp = Vec::new();
    sp.extend_from_slice(&((201u16 << 4) | 2).to_le_bytes());
    sp.extend_from_slice(&0xF00Au16.to_le_bytes());
    sp.extend_from_slice(&8u32.to_le_bytes());
    sp.extend_from_slice(&1025u32.to_le_bytes());
    sp.extend_from_slice(&0x0A00u32.to_le_bytes());
    sp.extend_from_slice(&0u16.to_le_bytes());
    sp.extend_from_slice(&0xF011u16.to_le_bytes());
    sp.extend_from_slice(&0u32.to_le_bytes());
    af_mso.extend_from_slice(&0x000Fu16.to_le_bytes());
    af_mso.extend_from_slice(&0xF004u16.to_le_bytes());
    af_mso.extend_from_slice(&(sp.len() as u32).to_le_bytes());
    af_mso.extend_from_slice(&sp);

    let mut af_extra = Vec::new();
    push_rec(&mut af_extra, 0x00EC, &af_mso);
    push_rec(&mut af_extra, 0x005D, &af_obj);
    let af_stream = build_minimal_biff8_stream(&af_extra);
    let af_pre = xls_read::preflight_biff_stream(&af_stream);
    let af_fast = xls_read::load_biff_fast_stream(Path::new("af.xls"), &af_stream, false, None).unwrap();
    assert!(
        af_pre.missing_features.is_empty(),
        "AutoFilter ot=20 OBJ + msospt=201 MSODRAWING must be modeled: {:?}",
        af_pre.missing_features
    );
    assert_eq!(af_pre.missing_features, af_fast.missing_features);

    // 3. Unmodeled NOTE (fShow=0x0002), Chart OBJ (ot=5), Shape OBJ (ot=30), and Form Control ComboBox
    //    (ot=20 with cbFmla > 0) MUST STILL be flagged as unmodeled!
    let mut fshow_note = Vec::new();
    fshow_note.extend_from_slice(&[0, 0, 0, 0, 0x02, 0x00, 1, 0, 1, 0, 0, b'A', 0]);
    let mut note_extra = Vec::new();
    push_rec(&mut note_extra, 0x001C, &fshow_note);
    let note_stream = build_minimal_biff8_stream(&note_extra);
    assert!(
        xls_read::preflight_biff_stream(&note_stream)
            .missing_features
            .contains(&"批注")
    );

    for ot in [5u16, 6, 8, 30] {
        let mut bad_obj = vec![0u8; 26];
        bad_obj[0..4].copy_from_slice(&[0x15, 0x00, 0x12, 0x00]);
        bad_obj[4..6].copy_from_slice(&ot.to_le_bytes());
        let mut extra = Vec::new();
        push_rec(&mut extra, 0x005D, &bad_obj);
        let s = build_minimal_biff8_stream(&extra);
        let pre_bad = xls_read::preflight_biff_stream(&s);
        let fast_bad = xls_read::load_biff_fast_stream(Path::new("bad.xls"), &s, false, None).unwrap();
        assert!(
            pre_bad.missing_features.contains(&"图形、图表或嵌入对象"),
            "OBJ ot={ot} must remain unmodeled"
        );
        assert_eq!(pre_bad.missing_features, fast_bad.missing_features);
    }

    // Form control ComboBox (ot=20 with linked formula cbFmla=4) must remain unmodeled!
    let mut form_combo = af_obj.clone();
    let lbs_off = 22 + 24;
    form_combo[lbs_off + 4..lbs_off + 6].copy_from_slice(&4u16.to_le_bytes());
    let mut fc_extra = Vec::new();
    push_rec(&mut fc_extra, 0x005D, &form_combo);
    let fc_stream = build_minimal_biff8_stream(&fc_extra);
    assert!(
        xls_read::preflight_biff_stream(&fc_stream)
            .missing_features
            .contains(&"图形、图表或嵌入对象")
    );
}

#[test]
fn cfb_relocatability_and_seamless_open_gate_for_revision_log_wps12_and_opaque_streams() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Healthy WPS 12 .xls with empty 390-byte /Revision Log + WPS 12 /ETExtData (0x0FF3..0x0FF6)
    let wps12_path = dir.path().join("wps12_healthy.xls");
    std::fs::copy(fixture("xls-m0/wps_recon_attendance.xls"), &wps12_path).unwrap();
    {
        let mut cf = cfb::open_rw(&wps12_path).unwrap();
        let mut wb_bytes = Vec::new();
        cf.open_stream("/Workbook")
            .unwrap()
            .read_to_end(&mut wb_bytes)
            .unwrap();
        let (xfs, sheets) = count_wb_xfs_and_sheets(&wb_bytes);
        let crc = cfb_api::compute_wps_style_checksum(&wb_bytes).unwrap();
        let et_wps12 = build_wps_etextdata_full(crc, xfs as u16, sheets as u16, true, 1, "考勤表");
        cf.remove_stream("/ETExtData").unwrap();
        cf.create_stream("/ETExtData")
            .unwrap()
            .write_all(&et_wps12)
            .unwrap();
        cf.create_stream("/Revision Log")
            .unwrap()
            .write_all(&build_empty_revision_log(Some("Administrator"), true))
            .unwrap();
        cf.flush().unwrap();
    }
    cfb_api::check_relocatable_cfb_file(&wps12_path, None, None)
        .expect("empty /Revision Log + WPS 12 /ETExtData must be relocatable");
    let (wb, diag) = xlsx::load_diag(&wps12_path).unwrap();
    assert!(wb.biff8_source.is_some());
    assert!(diag.biff8_relocatable);
    assert!(xlsx::can_save_compat_diagnostics(&wb, &diag));
    assert!(
        xlsx::is_biff8_seamless_open(&wb, &diag),
        "healthy WPS 12 .xls with empty /Revision Log must be seamless open: {diag:?}"
    );

    // 2. Non-empty /Revision Log (containing 0x013B RRDChgCell) MUST fail relocatability & seamless open!
    let dirty_rev_path = dir.path().join("dirty_revlog.xls");
    std::fs::copy(&wps12_path, &dirty_rev_path).unwrap();
    {
        let mut cf = cfb::open_rw(&dirty_rev_path).unwrap();
        let mut bad_rev = build_empty_revision_log(Some("Administrator"), true);
        let eof_pos = bad_rev.len() - 4;
        let mut chg = Vec::new();
        push_rec(&mut chg, 0x013B, &[0x01; 20]);
        bad_rev.splice(eof_pos..eof_pos, chg);
        cf.remove_stream("/Revision Log").unwrap();
        cf.create_stream("/Revision Log")
            .unwrap()
            .write_all(&bad_rev)
            .unwrap();
        cf.flush().unwrap();
    }
    assert!(cfb_api::check_relocatable_cfb_file(&dirty_rev_path, None, None).is_err());
    let (wb_dirty, diag_dirty) = xlsx::load_diag(&dirty_rev_path).unwrap();
    assert!(!diag_dirty.biff8_relocatable);
    assert!(!xlsx::is_biff8_seamless_open(&wb_dirty, &diag_dirty));

    // 3. Unknown private stream (/VendorObjects/attachment) MUST fail relocatability & seamless open!
    let opaque_path = dir.path().join("opaque_vendor.xls");
    std::fs::copy(fixture("office-compat/metadata.xls"), &opaque_path).unwrap();
    {
        let mut cf = cfb::open_rw(&opaque_path).unwrap();
        cf.create_storage("/VendorObjects").unwrap();
        cf.create_stream("/VendorObjects/attachment")
            .unwrap()
            .write_all(b"opaque")
            .unwrap();
        cf.flush().unwrap();
    }
    assert!(cfb_api::check_relocatable_cfb_file(&opaque_path, None, None).is_err());
    let (wb_opaque, diag_opaque) = xlsx::load_diag(&opaque_path).unwrap();
    assert!(wb_opaque.biff8_source.is_some());
    assert!(!diag_opaque.biff8_relocatable);
    assert!(!xlsx::is_biff8_seamless_open(&wb_opaque, &diag_opaque));

    // 4. Signed or password-encrypted .xls MUST NOT be seamless open!
    let signed_path = dir.path().join("signed.xls");
    std::fs::copy(fixture("office-compat/metadata.xls"), &signed_path).unwrap();
    cfb::open_rw(&signed_path)
        .unwrap()
        .create_storage("/_signatures")
        .unwrap();
    let (wb_sig, diag_sig) = xlsx::load_diag(&signed_path).unwrap();
    assert!(!diag_sig.biff8_relocatable);
    assert!(!xlsx::is_biff8_seamless_open(&wb_sig, &diag_sig));

    let (wb_enc, diag_enc) =
        xlsx::load_with_password_diag(&fixture("office-compat/real.xls"), "test-pass").unwrap();
    assert!(!diag_enc.biff8_relocatable);
    assert!(!xlsx::is_biff8_seamless_open(&wb_enc, &diag_enc));
}

/// Runs in an isolated subprocess so `office_compat::enable()` never leaks into parallel tests.
#[test]
fn pure_rust_xls_open_never_spawns_com_even_when_office_enabled() {
    let exe = std::env::current_exe().expect("current test binary");
    let inner = module_path!()
        .split_once("::")
        .map_or_else(
            || "pure_rust_xls_open_never_spawns_com_even_when_office_enabled_inner".to_owned(),
            |(_, sub)| format!("{sub}::pure_rust_xls_open_never_spawns_com_even_when_office_enabled_inner"),
        );
    let status = std::process::Command::new(exe)
        .args([
            "--exact",
            &inner,
            "--ignored",
            "--nocapture",
        ])
        .status()
        .expect("spawn isolated subprocess");
    assert!(
        status.success(),
        "isolated pure-Rust .xls open test failed with {status}"
    );
}

#[test]
#[ignore = "invoked in isolated subprocess by pure_rust_xls_open_never_spawns_com_even_when_office_enabled"]
fn pure_rust_xls_open_never_spawns_com_even_when_office_enabled_inner() {
    office_compat::enable();
    let dir = tempfile::tempdir().unwrap();

    // 1. Complex Excel .xls (metadata.xls) must open via pure Rust (biff8_source, zero COM!)
    let meta = dir.path().join("metadata.xls");
    std::fs::copy(fixture("office-compat/metadata.xls"), &meta).unwrap();
    let ctrl = Arc::new(xlsx::LoadControl::new());
    let (wb, diag) = xlsx::load_diag_with_control(&meta, Some(Arc::clone(&ctrl))).unwrap();
    assert_ne!(ctrl.stage(), xlsx::LOAD_STAGE_OFFICE_CONVERT);
    assert!(wb.office_source.is_none(), "must not route .xls through COM");
    assert!(wb.biff8_source.is_some());
    assert!(diag.biff8_relocatable);
    assert!(xlsx::is_biff8_seamless_open(&wb, &diag));

    // 2. Complex WPS .xls (wps_invoice_ledger.xls & wps_recon_attendance.xls) must open via pure Rust
    for rel in [
        "xls-m0/wps_invoice_ledger.xls",
        "xls-m0/wps_recon_attendance.xls",
    ] {
        let p = dir.path().join(Path::new(rel).file_name().unwrap());
        std::fs::copy(fixture(rel), &p).unwrap();
        let ctrl = Arc::new(xlsx::LoadControl::new());
        let (wb, diag) = xlsx::load_diag_with_control(&p, Some(Arc::clone(&ctrl))).unwrap();
        assert_ne!(ctrl.stage(), xlsx::LOAD_STAGE_OFFICE_CONVERT, "{rel}");
        assert!(wb.office_source.is_none(), "{rel} must not spawn COM");
        assert!(wb.biff8_source.is_some(), "{rel} must attach biff8_source");
        assert!(diag.biff8_relocatable, "{rel} must be relocatable");
        assert!(xlsx::is_biff8_seamless_open(&wb, &diag), "{rel} must be seamless");
    }

    // 3. Clean native .xls (real_excel.xls) stays on pure-Rust lazy_simple_biff (zero COM!)
    let plain = dir.path().join("real_excel.xls");
    std::fs::copy(fixture("real_excel.xls"), &plain).unwrap();
    let ctrl = Arc::new(xlsx::LoadControl::new());
    let (wb_plain, diag_plain) =
        xlsx::load_diag_with_control(&plain, Some(Arc::clone(&ctrl))).unwrap();
    assert_ne!(ctrl.stage(), xlsx::LOAD_STAGE_OFFICE_CONVERT);
    assert!(!diag_plain.has_fatal());
    assert!(
        wb_plain
            .office_source
            .as_ref()
            .is_some_and(|s| s.is_fast_native()),
        "clean native .xls must attach fast native lazy_simple_biff"
    );
}

/// Optional read-only verification against real external workbooks (copies to temp on D:, never mutates originals).
#[test]
#[ignore = "read-only probe against local external WPS 12 workbooks"]
fn real_external_wps12_workbooks_pass_cfb_validation_and_seamless_open() {
    let dir = tempfile::tempdir().unwrap();
    for src_str in [r"F:\两机共享\汇总附表.xls", r"F:\两机共享\货柜跟踪表.xls"] {
        let src = Path::new(src_str);
        if !src.is_file() {
            continue;
        }
        let copy = dir.path().join(src.file_name().unwrap());
        std::fs::copy(src, &copy).unwrap();

        let mut cf = cfb::open(&copy).unwrap();
        let mut wb_bytes = Vec::new();
        cf.open_stream("/Workbook")
            .unwrap()
            .read_to_end(&mut wb_bytes)
            .unwrap();
        let mut et_bytes = Vec::new();
        cf.open_stream("/ETExtData")
            .unwrap()
            .read_to_end(&mut et_bytes)
            .unwrap();
        let mut rev_bytes = Vec::new();
        cf.open_stream("/Revision Log")
            .unwrap()
            .read_to_end(&mut rev_bytes)
            .unwrap();
        drop(cf);

        let (wb_xfs, wb_sheets) = count_wb_xfs_and_sheets(&wb_bytes);
        cfb_api::validate_empty_revision_log(&rev_bytes)
            .unwrap_or_else(|e| panic!("{src_str} empty /Revision Log failed: {e:#}"));
        let (et_xfs, et_sheets) =
            cfb_api::validate_wps_etextdata(&et_bytes, Some(wb_xfs), Some(wb_sheets))
                .unwrap_or_else(|e| panic!("{src_str} /ETExtData failed: {e:#}"));
        assert_eq!((et_xfs, et_sheets), (wb_xfs, wb_sheets));

        let stored_crc = u32::from_le_bytes(et_bytes[24..28].try_into().unwrap());
        let computed_crc = cfb_api::compute_wps_style_checksum(&wb_bytes).unwrap();
        assert_eq!(computed_crc, stored_crc, "{src_str} 0x0FFB JamCRC mismatch");

        // Extending XFs on real ETExtData must preserve all trailing records & validate cleanly
        let ext = cfb_api::extend_wps_etextdata_xfs(&et_bytes, wb_xfs, wb_xfs + 5).unwrap();
        assert_eq!(
            cfb_api::validate_wps_etextdata(&ext, Some(wb_xfs + 5), Some(wb_sheets)).unwrap(),
            (wb_xfs + 5, wb_sheets)
        );

        cfb_api::check_relocatable_cfb_file(&copy, Some(wb_xfs), Some(wb_sheets))
            .unwrap_or_else(|e| panic!("{src_str} check_relocatable_cfb failed: {e:#}"));

        let (wb, diag) = xlsx::load_diag(&copy).unwrap();
        assert!(wb.biff8_source.is_some(), "{src_str} must attach biff8_source");
        assert!(diag.biff8_relocatable, "{src_str} must be relocatable");
        assert!(
            xlsx::is_biff8_seamless_open(&wb, &diag),
            "{src_str} must be seamless open: {diag:?}"
        );
    }
}
