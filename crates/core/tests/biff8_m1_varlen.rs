//! M1a (+ future M1b) pure-Rust BIFF8 (.xls) variable-length SST append & pointer relocation tests.
//!
//! All tests run with Office COM DISABLED (`!office_compat::enabled()`) and assert:
//! - Exact preservation of all sibling CFB streams (`/ETExtData`, `/_SX_DB_CUR/*`, `/MsoDataStore/*`,
//!   `/_VBA_PROJECT_CUR/*`, OLE document property streams) byte-for-byte.
//! - Append-only SST semantics (original SST indices `0..orig_unique` untouched).
//! - Valid `BOUNDSHEET`, `EXTSST`, and `INDEX` pointers (preserving WPS `ibnm=1829` vs Excel `DefColWidth`).
//! - 2 consecutive `save_atomic_with_receipt` saves on every fixture.
//! - Protection & negative safety invariants (rejected saves leave original file bytes 100% untouched).

use sheetcore::model::{Cell, Value};
use sheetcore::xlsx;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const FIXTURE_INVOICE: &str = "tests/fixtures/xls-m0/wps_invoice_ledger.xls";
const FIXTURE_RECON: &str = "tests/fixtures/xls-m0/wps_recon_attendance.xls";
const FIXTURE_FEATURES: &str = "tests/fixtures/qa01/formats/features.xls";
const FIXTURE_REAL_EXCEL: &str = "tests/fixtures/real_excel.xls";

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

fn u16le(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

/// Independent structural verifier for BIFF8 stream pointers (`BOUNDSHEET`, `INDEX`, `EXTSST`, `RECALCID`).
fn assert_biff8_pointers_valid(stream: &[u8], expect_wps_ibnm: bool, expect_recalc_zero: bool) {
    assert!(stream.len() >= 4096, "Workbook stream should stay >= 4096B regular sector");
    assert_eq!(u16le(stream, 0), 0x0809, "Workbook BOF");

    let mut pos = 0usize;
    let mut boundsheets = Vec::new();
    let mut sst_range = None;
    let mut extsst_body = None;
    let mut recalc_val = None;

    while pos + 4 <= stream.len() {
        let id = u16le(stream, pos);
        let len = usize::from(u16le(stream, pos + 2));
        let body = &stream[pos + 4..pos + 4 + len];
        match id {
            0x000A => {
                break;
            }
            0x0085 => {
                boundsheets.push((u32le(body, 0) as usize, body[5]));
            }
            0x00FC => {
                let sst_start = pos;
                let mut end = pos + 4 + len;
                while end + 4 <= stream.len() && u16le(stream, end) == 0x003C {
                    let clen = usize::from(u16le(stream, end + 2));
                    assert!(clen > 0 && clen <= 8224, "invalid SST CONTINUE len {clen}");
                    end += 4 + clen;
                }
                sst_range = Some(sst_start..end);
                pos = end;
                continue;
            }
            0x00FF => {
                extsst_body = Some(body.to_vec());
            }
            0x01C1 if len == 8 && u16le(body, 0) == 0x01C1 => {
                recalc_val = Some(u32le(body, 4));
            }
            _ => {}
        }
        pos += 4 + len;
    }

    if expect_recalc_zero {
        assert_eq!(recalc_val, Some(0), "RECALCID engine version must be zeroed");
    }

    // Verify EXTSST buckets point strictly to owning SST / CONTINUE records
    if let (Some(sr), Some(ext)) = (sst_range.as_ref(), extsst_body) {
        let dsst = usize::from(u16le(&ext, 0));
        let unique = u32le(stream, sr.start + 8) as usize;
        assert!(dsst > 0);
        assert_eq!((ext.len() - 2) / 8, unique.div_ceil(dsst));
        let mut prev_abs = None;
        for chunk in ext[2..].chunks_exact(8) {
            let abs = u32le(chunk, 0) as usize;
            let cb = usize::from(u16le(chunk, 4));
            let owner = abs - cb;
            let owner_tag = u16le(stream, owner);
            let owner_len = usize::from(u16le(stream, owner + 2));
            assert!(
                owner >= sr.start && owner < sr.end,
                "EXTSST owner {owner} outside SST {sr:?}"
            );
            assert_eq!(
                owner_tag,
                if owner == sr.start { 0x00FC } else { 0x003C },
                "EXTSST owner tag mismatch at {owner}"
            );
            assert!(cb >= if owner == sr.start { 12 } else { 4 } && cb < 4 + owner_len);
            assert!(prev_abs.is_none_or(|p| p < abs));
            prev_abs = Some(abs);
        }
    }

    // Verify every BOUNDSHEET offset, every top-level sheet INDEX, every DBCELL internal
    // offset (dbRtrw + rgwOff), and total LABELSST count vs SST.cstTotal.
    assert!(!boundsheets.is_empty());
    let mut total_labelsst = 0usize;
    for (sheet_start, dt) in boundsheets {
        assert_eq!(u16le(stream, sheet_start), 0x0809, "BOUNDSHEET must point to BOF");
        if dt != 0 {
            continue;
        }
        let mut p = sheet_start;
        let mut nested = 0usize;
        let mut index_body = None;
        let mut defcol_off = None;
        let mut dbcell_offs = Vec::new();
        let mut top_recs: Vec<(usize, u16, usize)> = Vec::new();
        loop {
            let id = u16le(stream, p);
            let len = usize::from(u16le(stream, p + 2));
            let body = &stream[p + 4..p + 4 + len];
            if id == 0x0809 && p != sheet_start {
                nested += 1;
            } else if id == 0x000A {
                if nested == 0 {
                    top_recs.push((p, id, len));
                    break;
                }
                nested -= 1;
            } else if nested == 0 {
                top_recs.push((p, id, len));
                match id {
                    0x020B => index_body = Some(body.to_vec()),
                    0x0055 => defcol_off = Some(p),
                    0x00D7 => dbcell_offs.push(p),
                    0x00FD => total_labelsst += 1,
                    _ => {}
                }
            }
            p += 4 + len;
        }
        if let Some(idx) = index_body {
            let ibnm = u32le(&idx, 12);
            if expect_wps_ibnm {
                assert_eq!(ibnm, 1829, "WPS INDEX[12..16] must stay constant 1829");
            } else if let Some(dc) = defcol_off {
                assert_eq!(
                    ibnm as usize, dc,
                    "Excel INDEX[12..16] must point to relocated DefColWidth"
                );
            }
            let slots = (idx.len() - 16) / 4;
            assert_eq!(slots, dbcell_offs.len(), "INDEX DBCELL count mismatch");
            for (k, &db_off) in dbcell_offs.iter().enumerate() {
                assert_eq!(
                    u32le(&idx, 16 + k * 4) as usize,
                    db_off,
                    "INDEX DBCELL[{k}] offset mismatch"
                );
                assert_eq!(u16le(stream, db_off), 0x00D7);
                let db_len = usize::from(u16le(stream, db_off + 2));
                let db_body = &stream[db_off + 4..db_off + 4 + db_len];
                let db_rtrw = u32le(db_body, 0) as usize;
                let first_row = db_off - db_rtrw;
                let block_recs: Vec<(usize, u16, usize)> = top_recs
                    .iter()
                    .copied()
                    .filter(|&(o, _, _)| o >= first_row && o < db_off)
                    .collect();
                let row_cnt = block_recs.iter().take_while(|&&(_, id, _)| id == 0x0208).count();
                assert!((1..=32).contains(&row_cnt), "invalid row block size {row_cnt}");
                assert_eq!(db_len, 4 + 2 * row_cnt, "DBCELL[{k}] rgwOff len mismatch");
                let row_ids: Vec<u16> = block_recs[..row_cnt]
                    .iter()
                    .map(|&(o, _, _)| u16le(stream, o + 4))
                    .collect();
                let mut row_lens: std::collections::HashMap<u16, usize> =
                    row_ids.iter().map(|&r| (r, 0)).collect();
                let mut cur_r = None;
                for &(o, id, l) in &block_recs[row_cnt..] {
                    assert_ne!(id, 0x0208, "ROW interleaved inside cell block");
                    if matches!(
                        id,
                        0x0201 | 0x00BE | 0x027E | 0x00BD | 0x0203 | 0x00FD | 0x0204 | 0x00D6
                            | 0x0205 | 0x0006
                    ) {
                        cur_r = Some(u16le(stream, o + 4));
                    }
                    *row_lens.get_mut(&cur_r.expect("orphan cell aux")).unwrap() += 4 + l;
                }
                let actual_rgw: Vec<u16> = db_body[4..]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let mut expected_rgw = vec![(20 * (row_cnt - 1)) as u16];
                for j in 0..row_cnt - 1 {
                    expected_rgw.push(row_lens[&row_ids[j]] as u16);
                }
                assert_eq!(actual_rgw, expected_rgw, "DBCELL[{k}] rgwOff mismatch");
            }
        }
    }
    if let Some(sr) = sst_range {
        let cst_total = u32le(stream, sr.start + 4) as usize;
        assert_eq!(
            cst_total, total_labelsst,
            "SST.cstTotal ({cst_total}) must match total LABELSST count ({total_labelsst})"
        );
    }
}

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

#[test]
fn m1a_wps_invoice_ledger_varlen_sst_append_two_consecutive_saves() {
    assert!(!sheetcore::office_compat::enabled());

    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("wps_invoice_ledger.xls");
    std::fs::copy(FIXTURE_INVOICE, &work).unwrap();
    let orig_siblings = non_workbook_streams(&work);
    let orig_wb_stream = read_workbook_stream(&work);
    assert!(orig_siblings.contains_key(Path::new("/ETExtData")));
    assert!(
        orig_siblings
            .keys()
            .any(|p| p.to_string_lossy().contains("_SX_DB_CUR"))
    );

    let (mut wb, _diag) = xlsx::load_diag(&work).unwrap();
    assert!(wb.biff8_source.is_some());
    assert_eq!(wb.sheets[0].value(4, 4), Value::Number(100.0)); // E5
    assert_eq!(wb.sheets[0].value(4, 8), Value::Text("急件".into())); // I5 unique
    assert_eq!(wb.sheets[0].value(5, 8), Value::Text("常规".into())); // I6 shared
    assert_eq!(wb.sheets[0].value(6, 8), Value::Text("常规".into())); // I7 shared sibling
    assert_eq!(wb.sheets[0].value(7, 8), Value::Text("常规".into())); // I8 shared sibling
    assert_eq!(wb.sheets[0].value(8, 8), Value::Text("OK".into())); // I9 ASCII
    assert_eq!(wb.sheets[0].value(34, 8), Value::Text("跨块".into())); // I35 2nd DBCELL block
    let orig_a2 = wb.sheets[0].value(1, 0);

    // Save #1: amount + unique short->long + shared->long + ASCII->Chinese + 2nd-DBCELL-block->long
    let i5_v1 = "紧急专票已核验-需财务总监复核并附合同扫描件2026-Q4";
    let i6_v1 = "共享字符串拆分测试-仅修改I6不影响I7和I8";
    let i9_v1 = "ASCII切换为UTF16中文备注已确认";
    let i35_v1 = "第二个DBCELL行块内短备注扩写为超长文本-2026-Q4";
    wb.sheets[0].set(4, 4, num(120.0));
    wb.sheets[0].set(4, 8, txt(i5_v1));
    wb.sheets[0].set(5, 8, txt(i6_v1));
    wb.sheets[0].set(8, 8, txt(i9_v1));
    wb.sheets[0].set(34, 8, txt(i35_v1));

    let r1 = xlsx::save_atomic_with_receipt(&work, &wb).expect("M1a save #1 on wps_invoice_ledger");
    r1.apply_to(&mut wb);

    let s1_stream = read_workbook_stream(&work);
    assert!(s1_stream.len() > orig_wb_stream.len(), "SST append should grow /Workbook");
    assert_eq!(non_workbook_streams(&work), orig_siblings, "all sibling CFB streams must stay byte-identical");
    assert_biff8_pointers_valid(&s1_stream, true, true);

    let (re1, _) = xlsx::load_diag(&work).unwrap();
    assert_eq!(re1.sheets[0].value(4, 4), Value::Number(120.0));
    assert_eq!(re1.sheets[0].value(4, 8), Value::Text(i5_v1.into()));
    assert_eq!(re1.sheets[0].value(5, 8), Value::Text(i6_v1.into()));
    assert_eq!(re1.sheets[0].value(6, 8), Value::Text("常规".into()));
    assert_eq!(re1.sheets[0].value(7, 8), Value::Text("常规".into()));
    assert_eq!(re1.sheets[0].value(8, 8), Value::Text(i9_v1.into()));
    assert_eq!(re1.sheets[0].value(34, 8), Value::Text(i35_v1.into()));
    assert_eq!(re1.sheets[0].value(1, 0), orig_a2);

    // Save #2: consecutive save on already-relocated stream (including Chinese->ASCII & reuse of "常规")
    let i5_v2 = "二次连续保存-更新后的长备注内容-已复核归档2026-Q4";
    let i9_v2 = "ASCII-OK-2";
    let i35_v2 = "二次保存第二行块长备注-验证连续重定位稳健性";
    wb.sheets[0].set(4, 4, num(130.0));
    wb.sheets[0].set(4, 8, txt(i5_v2));
    wb.sheets[0].set(5, 8, txt("常规")); // reuse existing plain SST entry!
    wb.sheets[0].set(8, 8, txt(i9_v2));
    wb.sheets[0].set(34, 8, txt(i35_v2));

    let r2 = xlsx::save_atomic_with_receipt(&work, &wb).expect("M1a save #2 on wps_invoice_ledger");
    r2.apply_to(&mut wb);

    let s2_stream = read_workbook_stream(&work);
    assert_eq!(non_workbook_streams(&work), orig_siblings);
    assert_biff8_pointers_valid(&s2_stream, true, true);

    let (re2, _) = xlsx::load_diag(&work).unwrap();
    assert_eq!(re2.sheets[0].value(4, 4), Value::Number(130.0));
    assert_eq!(re2.sheets[0].value(4, 8), Value::Text(i5_v2.into()));
    assert_eq!(re2.sheets[0].value(5, 8), Value::Text("常规".into()));
    assert_eq!(re2.sheets[0].value(6, 8), Value::Text("常规".into()));
    assert_eq!(re2.sheets[0].value(7, 8), Value::Text("常规".into()));
    assert_eq!(re2.sheets[0].value(8, 8), Value::Text(i9_v2.into()));
    assert_eq!(re2.sheets[0].value(34, 8), Value::Text(i35_v2.into()));
    assert_eq!(re2.sheets[0].value(1, 0), orig_a2);
}

#[test]
fn m1a_wps_recon_attendance_continue_sst_and_protected_sheet2_two_saves() {
    assert!(!sheetcore::office_compat::enabled());

    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("wps_recon_attendance.xls");
    std::fs::copy(FIXTURE_RECON, &work).unwrap();
    let orig_siblings = non_workbook_streams(&work);
    assert!(orig_siblings.contains_key(Path::new("/ETExtData")));

    let (mut wb, _diag) = xlsx::load_diag(&work).unwrap();
    assert!(wb.biff8_source.is_some());
    assert!(wb.sheets[1].protection.as_ref().is_some_and(|p| p.sheet));
    assert_eq!(wb.sheets[0].value(4, 4), Value::Number(100.0)); // E5
    assert_eq!(wb.sheets[0].value(4, 7), Value::Text("待查".into())); // H5 across 8224B SST+CONTINUE
    assert_eq!(wb.sheets[0].value(5, 7), Value::Text("无".into())); // H6 shared
    assert_eq!(wb.sheets[0].value(6, 7), Value::Text("无".into())); // H7 shared sibling
    let orig_dict_sample = wb.sheets[2].value(100, 0);

    // Save #1
    let h5_v1 = "已核查异常差额-对方财务已回执确认2026年12月-跨CONTINUE验证";
    let h6_v1 = "共享无备注拆分测试-仅更新H6保持H7为无";
    wb.sheets[0].set(4, 4, num(125.0));
    wb.sheets[0].set(4, 7, txt(h5_v1));
    wb.sheets[0].set(5, 7, txt(h6_v1));

    let r1 = xlsx::save_atomic_with_receipt(&work, &wb).expect("M1a save #1 on wps_recon_attendance");
    r1.apply_to(&mut wb);

    let s1_stream = read_workbook_stream(&work);
    assert_eq!(non_workbook_streams(&work), orig_siblings);
    assert_biff8_pointers_valid(&s1_stream, true, true);

    // Save #2: push a >9000-byte string into brand-new CONTINUE record!
    let h5_v2 = "二次保存跨CONTINUE超长对账核销说明-2026-Q4-".repeat(120);
    let h6_v2 = "二次保存更新H6备注-仍保持H7不变";
    wb.sheets[0].set(4, 4, num(140.0));
    wb.sheets[0].set(4, 7, txt(&h5_v2));
    wb.sheets[0].set(5, 7, txt(h6_v2));

    let r2 = xlsx::save_atomic_with_receipt(&work, &wb).expect("M1a save #2 on wps_recon_attendance");
    r2.apply_to(&mut wb);

    let s2_stream = read_workbook_stream(&work);
    assert_eq!(non_workbook_streams(&work), orig_siblings);
    assert_biff8_pointers_valid(&s2_stream, true, true);

    let (re2, _) = xlsx::load_diag(&work).unwrap();
    assert_eq!(re2.sheets[0].value(4, 4), Value::Number(140.0));
    assert_eq!(re2.sheets[0].value(4, 7), Value::Text(h5_v2.into()));
    assert_eq!(re2.sheets[0].value(5, 7), Value::Text(h6_v2.into()));
    assert_eq!(re2.sheets[0].value(6, 7), Value::Text("无".into()));
    assert!(re2.sheets[1].protection.as_ref().is_some_and(|p| p.sheet));
    assert_eq!(re2.sheets[2].value(100, 0), orig_dict_sample);
}

#[test]
fn m1a_features_xls_and_real_excel_xls_excel_defcolwidth_relocation() {
    assert!(!sheetcore::office_compat::enabled());

    // 1. features.xls (Excel 16.0 with empty-phonetic SST, Feature11/List12 Table, CF, DV, DefColWidth INDEX)
    let dir = tempfile::tempdir().unwrap();
    let feat = dir.path().join("features.xls");
    std::fs::copy(FIXTURE_FEATURES, &feat).unwrap();
    let orig_feat_siblings = non_workbook_streams(&feat);

    let (mut wb, _) = xlsx::load_diag(&feat).unwrap();
    assert!(wb.biff8_source.is_some());
    assert_eq!(wb.sheets[0].value(1, 0), Value::Text("甲".into())); // A2
    assert_eq!(wb.sheets[0].value(1, 1), Value::Number(10.0)); // B2

    let feat_has_formulas = wb.sheets.iter().any(|s| s.has_formulas());
    let a2_v1 = "甲类重点客户-超长中文与ASCII混合备注2026-Q4";
    wb.sheets[0].set(1, 0, txt(a2_v1));
    wb.sheets[0].set(1, 1, num(25.0));
    let r1 = xlsx::save_atomic_with_receipt(&feat, &wb).expect("features.xls save #1");
    r1.apply_to(&mut wb);
    assert_eq!(non_workbook_streams(&feat), orig_feat_siblings);
    assert_biff8_pointers_valid(&read_workbook_stream(&feat), false, feat_has_formulas);

    let a2_v2 = "二次连续保存更新甲类备注-Excel-DefColWidth校验";
    wb.sheets[0].set(1, 0, txt(a2_v2));
    wb.sheets[0].set(1, 1, num(30.0));
    let r2 = xlsx::save_atomic_with_receipt(&feat, &wb).expect("features.xls save #2");
    r2.apply_to(&mut wb);
    assert_eq!(non_workbook_streams(&feat), orig_feat_siblings);
    assert_biff8_pointers_valid(&read_workbook_stream(&feat), false, feat_has_formulas);

    let (re_feat, _diag_feat) = xlsx::load_diag(&feat).unwrap();
    assert_eq!(re_feat.sheets[0].value(1, 0), Value::Text(a2_v2.into()));
    assert_eq!(re_feat.sheets[0].value(1, 1), Value::Number(30.0));
    assert_eq!(re_feat.sheets[0].tables.len(), 1, "Table T1 must stay intact");
    assert_eq!(re_feat.sheets[0].tables[0].name, "T1");

    // 2. real_excel.xls with allowed /MsoDataStore storage so biff8_native relocates BOTH Sheet 1 & Sheet 2 INDEX!
    let rex = dir.path().join("real_excel.xls");
    std::fs::copy(FIXTURE_REAL_EXCEL, &rex).unwrap();
    {
        let mut cf = cfb::open_rw(&rex).unwrap();
        cf.create_storage("/MsoDataStore").unwrap();
        cf.create_stream("/MsoDataStore/Item1")
            .unwrap()
            .write_all(b"<customXml>keep-me-verbatim</customXml>")
            .unwrap();
        cf.flush().unwrap();
    }
    let orig_rex_siblings = non_workbook_streams(&rex);

    let (mut rwb, _) = xlsx::load_diag(&rex).unwrap();
    assert!(rwb.biff8_source.is_some(), "real_excel with /MsoDataStore should use biff8_native");
    let text_pos = rwb.sheets[0]
        .iter()
        .find(|(_, c)| c.formula.is_none() && matches!(c.value, Value::Text(_)))
        .map(|(p, _)| p)
        .expect("real_excel text cell");
    let num_pos = rwb.sheets[0]
        .iter()
        .find(|(_, c)| c.formula.is_none() && matches!(c.value, Value::Number(_)))
        .map(|(p, _)| p)
        .expect("real_excel number cell");

    let rex_has_formulas = rwb.sheets.iter().any(|s| s.has_formulas());
    let rx_v1 = "RealExcel-Sheet1长文本重定位测试-同时验证Sheet2的INDEX偏移";
    rwb.sheets[0].set(text_pos.row, text_pos.col, txt(rx_v1));
    rwb.sheets[0].set(num_pos.row, num_pos.col, num(777.0));
    let rr1 = xlsx::save_atomic_with_receipt(&rex, &rwb).expect("real_excel save #1");
    rr1.apply_to(&mut rwb);
    assert_eq!(non_workbook_streams(&rex), orig_rex_siblings);
    assert_biff8_pointers_valid(&read_workbook_stream(&rex), false, rex_has_formulas);

    let rx_v2 = "RealExcel-第二次连续保存验证-Sheet2全部指针完好";
    rwb.sheets[0].set(text_pos.row, text_pos.col, txt(rx_v2));
    rwb.sheets[0].set(num_pos.row, num_pos.col, num(888.0));
    let rr2 = xlsx::save_atomic_with_receipt(&rex, &rwb).expect("real_excel save #2");
    rr2.apply_to(&mut rwb);
    assert_eq!(non_workbook_streams(&rex), orig_rex_siblings);
    assert_biff8_pointers_valid(&read_workbook_stream(&rex), false, rex_has_formulas);

    let re_rex = xlsx::load(&rex).unwrap();
    assert_eq!(re_rex.sheets[0].value(text_pos.row, text_pos.col), Value::Text(rx_v2.into()));
    assert_eq!(re_rex.sheets[0].value(num_pos.row, num_pos.col), Value::Number(888.0));
}

#[test]
fn m1a_protection_and_safety_negative_cases_leave_original_untouched() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();

    // 1. Locked cell on protected Sheet 2 (`考勤表`) MUST reject with original bytes 100% untouched,
    //    while unlocked cell (XF locked=false) on protected Sheet 2 CAN be edited!
    let recon = dir.path().join("recon_prot.xls");
    std::fs::copy(FIXTURE_RECON, &recon).unwrap();
    let orig_recon = std::fs::read(&recon).unwrap();
    let (mut wb, _) = xlsx::load_diag(&recon).unwrap();

    let locked_cell = wb.sheets[1]
        .iter()
        .find(|(pos, c)| {
            c.formula.is_none()
                && matches!(c.value, Value::Text(_) | Value::Number(_))
                && wb.styles.get(wb.sheets[1].style_of(pos.row, pos.col)).locked
        })
        .map(|(p, c)| (p, c.value.clone()))
        .expect("expected a locked constant cell on protected Sheet 2");
    let unlocked_cell = wb.sheets[1]
        .iter()
        .find(|(pos, c)| {
            c.formula.is_none()
                && matches!(c.value, Value::Text(_) | Value::Number(_))
                && !wb.styles.get(wb.sheets[1].style_of(pos.row, pos.col)).locked
        })
        .map(|(p, c)| (p, c.value.clone()))
        .expect("expected an unlocked constant cell on protected Sheet 2");

    let mut wb_locked = wb.clone();
    match locked_cell.1 {
        Value::Text(_) => wb_locked.sheets[1].set(locked_cell.0.row, locked_cell.0.col, txt("非法修改锁定格")),
        Value::Number(_) => wb_locked.sheets[1].set(locked_cell.0.row, locked_cell.0.col, num(999.0)),
        _ => unreachable!(),
    }
    let err = xlsx::save_atomic_with_receipt(&recon, &wb_locked)
        .expect_err("locked cell on protected sheet MUST fail");
    assert!(format!("{err:#}").contains("保护"), "expected protection error, got: {err:#}");
    assert_eq!(std::fs::read(&recon).unwrap(), orig_recon, "rejected save must keep file untouched");

    // Unlocked cell on protected Sheet 2 succeeds while keeping Sheet 2 protection intact!
    let new_unlocked = match unlocked_cell.1 {
        Value::Text(_) => txt("允许修改的未锁定考勤备注-已更新"),
        Value::Number(_) => num(22.0),
        _ => unreachable!(),
    };
    let expected_val = new_unlocked.value.clone();
    wb.sheets[1].set(unlocked_cell.0.row, unlocked_cell.0.col, new_unlocked);
    xlsx::save_atomic_with_receipt(&recon, &wb).expect("unlocked cell on protected sheet should succeed");
    let re_prot = xlsx::load(&recon).unwrap();
    assert_eq!(re_prot.sheets[1].value(unlocked_cell.0.row, unlocked_cell.0.col), expected_val);
    assert!(re_prot.sheets[1].protection.as_ref().is_some_and(|p| p.sheet));

    // 2. Phase 2: replacing a SHRFMLA master formula cell (F5 = row 4, col 5) with a constant
    //    succeeds losslessly via pure Rust while materializing sibling SHRFMLA slaves; genuinely
    //    unsupported modern dynamic-array formulas (LAMBDA) still fail closed leaving bytes untouched.
    let inv = dir.path().join("inv_formula.xls");
    std::fs::copy(FIXTURE_INVOICE, &inv).unwrap();
    let orig_inv = std::fs::read(&inv).unwrap();
    let (mut wb_f, _) = xlsx::load_diag(&inv).unwrap();
    assert!(wb_f.sheets[0].get(4, 5).is_some_and(|c| c.formula.is_some()));
    let mut wb_bad_f = wb_f.clone();
    wb_bad_f.sheets[0].set(
        4,
        5,
        Cell {
            value: Value::Number(6.0),
            formula: Some("=LAMBDA(x,x+1)(5)".into()),
        },
    );
    let ferr = xlsx::save_atomic_with_receipt(&inv, &wb_bad_f)
        .expect_err("modern LAMBDA formula MUST fail closed on BIFF8");
    assert!(
        format!("{ferr:#}").contains("LAMBDA") || format!("{ferr:#}").contains("动态数组"),
        "expected unsupported formula error, got: {ferr:#}"
    );
    assert_eq!(std::fs::read(&inv).unwrap(), orig_inv);

    let orig_f6 = wb_f.sheets[0].get(5, 5).and_then(|c| c.formula.clone());
    wb_f.sheets[0].set(4, 5, num(12345.0));
    xlsx::save_atomic_with_receipt(&inv, &wb_f)
        .expect("Phase 2 replacing SHRFMLA master formula with constant should succeed");
    let re_inv_f = xlsx::load(&inv).unwrap();
    assert_eq!(re_inv_f.sheets[0].value(4, 5), Value::Number(12345.0));
    assert!(re_inv_f.sheets[0].get(4, 5).and_then(|c| c.formula.clone()).is_none());
    assert_eq!(re_inv_f.sheets[0].get(5, 5).and_then(|c| c.formula.clone()), orig_f6);

    // 3. Unknown opaque vendor CFB stream MUST block variable-length SST append
    let vendor = dir.path().join("vendor_opaque.xls");
    std::fs::copy(FIXTURE_FEATURES, &vendor).unwrap();
    {
        let mut cf = cfb::open_rw(&vendor).unwrap();
        cf.create_storage("/VendorObjects").unwrap();
        cf.create_stream("/VendorObjects/unknown.bin")
            .unwrap()
            .write_all(b"opaque-vendor-data")
            .unwrap();
        cf.flush().unwrap();
    }
    let orig_vendor = std::fs::read(&vendor).unwrap();
    let (mut wb_v, _) = xlsx::load_diag(&vendor).unwrap();
    wb_v.sheets[0].set(1, 0, txt("尝试在含未知私有流容器里扩写SST长文本"));
    assert!(
        xlsx::save_atomic_with_receipt(&vendor, &wb_v).is_err(),
        "unknown vendor CFB stream must block variable-length SST relocation"
    );
    assert_eq!(std::fs::read(&vendor).unwrap(), orig_vendor);
}

#[test]
fn m1b_wps_invoice_ledger_blank_fill_mulrk_widen_new_blocks_clear_two_saves() {
    assert!(!sheetcore::office_compat::enabled());

    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("wps_invoice_ledger_m1b.xls");
    std::fs::copy(FIXTURE_INVOICE, &work).unwrap();
    let orig_siblings = non_workbook_streams(&work);

    let (mut wb, _) = xlsx::load_diag(&work).unwrap();
    assert!(wb.biff8_source.is_some());

    // Capture original styles of styled BLANK cells and styled non-empty cells
    let orig_i10_style = wb.styles.get(wb.sheets[0].style_of(9, 8)).clone();
    let orig_e12_style = wb.styles.get(wb.sheets[0].style_of(11, 4)).clone();
    let orig_i8_style = wb.styles.get(wb.sheets[0].style_of(7, 8)).clone();
    let orig_e5_style = wb.styles.get(wb.sheets[0].style_of(4, 4)).clone();
    let orig_b43_style = wb.styles.get(wb.sheets[0].style_of(42, 1)).clone();
    let orig_f5_formula = wb.sheets[0].get(4, 5).unwrap().formula.clone();
    assert!(orig_f5_formula.is_some());
    assert_eq!(wb.sheets[0].value(9, 8), Value::Empty); // I10 styled BLANK
    assert_eq!(wb.sheets[0].value(11, 4), Value::Empty); // E12 styled BLANK
    assert_eq!(wb.sheets[0].value(7, 8), Value::Text("常规".into())); // I8 styled LABELSST
    assert_eq!(wb.sheets[0].value(4, 3), Value::Number(10.0)); // D5 (sibling in MULRK with E5)

    // Save #1:
    // - Fill styled BLANK I10 (text) & E12 (number)
    // - Split MULBLANK B43:C43 (fill B43) & A45:I45 (fill B45 & F45)
    // - Widen E5 (inside MULRK D5:E5) from RK 100 -> high-precision NUMBER 123.456789
    // - Type-switch I9 ("OK" LABELSST -> Bool(true))
    // - Clear styled I8 (must become BLANK preserving style!) & default-styled J5 (dropped)
    // - Insert new row in existing block 1 (A46/I46 = row 45)
    // - Insert brand-new row in BRAND-NEW 32-row block 2 (A65/C65 = row 64) -> INDEX grows +4B!
    wb.sheets[0].set(9, 8, txt("补填I10带边框备注-M1b"));
    wb.sheets[0].set(11, 4, num(250.0));
    wb.sheets[0].set(42, 1, txt("MULBLANK拆分B43"));
    wb.sheets[0].set(44, 1, num(9876.54321));
    wb.sheets[0].set(44, 5, Cell { value: Value::Bool(false), formula: None });
    wb.sheets[0].set(4, 4, num(123.456789));
    wb.sheets[0].set(8, 8, Cell { value: Value::Bool(true), formula: None });
    wb.sheets[0].set(7, 8, Cell::default()); // clear styled I8
    wb.sheets[0].remove(4, 9); // clear default-styled J5
    wb.sheets[0].set(45, 0, txt("A46同块新增行"));
    wb.sheets[0].set(45, 8, num(88.25));
    wb.sheets[0].set(64, 0, txt("A65全新第3个32行块"));
    wb.sheets[0].set(64, 2, Cell { value: Value::Error(sheetcore::formula::ErrKind::Na), formula: None });

    let r1 = xlsx::save_atomic_with_receipt(&work, &wb).expect("M1b save #1 on wps_invoice_ledger");
    r1.apply_to(&mut wb);

    let s1_stream = read_workbook_stream(&work);
    assert_eq!(non_workbook_streams(&work), orig_siblings);
    assert_biff8_pointers_valid(&s1_stream, true, true);

    let (re1, _) = xlsx::load_diag(&work).unwrap();
    assert_eq!(re1.sheets[0].value(9, 8), Value::Text("补填I10带边框备注-M1b".into()));
    assert_eq!(re1.sheets[0].value(11, 4), Value::Number(250.0));
    assert_eq!(re1.sheets[0].value(42, 1), Value::Text("MULBLANK拆分B43".into()));
    assert_eq!(re1.sheets[0].value(44, 1), Value::Number(9876.54321));
    assert_eq!(re1.sheets[0].value(44, 5), Value::Bool(false));
    assert_eq!(re1.sheets[0].value(4, 3), Value::Number(10.0));
    assert_eq!(re1.sheets[0].value(4, 4), Value::Number(123.456789));
    assert_eq!(re1.sheets[0].value(8, 8), Value::Bool(true));
    assert_eq!(re1.sheets[0].value(7, 8), Value::Empty);
    assert_eq!(re1.sheets[0].value(6, 8), Value::Text("常规".into())); // I7 untouched!
    assert_eq!(re1.sheets[0].value(4, 9), Value::Empty);
    assert_eq!(re1.sheets[0].value(45, 0), Value::Text("A46同块新增行".into()));
    assert_eq!(re1.sheets[0].value(45, 8), Value::Number(88.25));
    assert_eq!(re1.sheets[0].value(64, 0), Value::Text("A65全新第3个32行块".into()));
    assert_eq!(re1.sheets[0].value(64, 2), Value::Error(sheetcore::formula::ErrKind::Na));
    assert_eq!(re1.sheets[0].get(4, 5).unwrap().formula, orig_f5_formula);
    // Verify original cell styles survived blank-fill, MULBLANK split, MULRK widen, and clear!
    assert_eq!(*re1.styles.get(re1.sheets[0].style_of(9, 8)), orig_i10_style);
    assert_eq!(*re1.styles.get(re1.sheets[0].style_of(11, 4)), orig_e12_style);
    assert_eq!(*re1.styles.get(re1.sheets[0].style_of(7, 8)), orig_i8_style);
    assert_eq!(*re1.styles.get(re1.sheets[0].style_of(4, 4)), orig_e5_style);
    assert_eq!(*re1.styles.get(re1.sheets[0].style_of(42, 1)), orig_b43_style);

    // Save #2: consecutive save exercising refill of cleared styled BLANK I8, clear of I10,
    // RK->NUMBER widening on E12, and editing/appending inside the newly created block 2!
    wb.sheets[0].set(7, 8, txt("二次保存恢复I8带样式单元格"));
    wb.sheets[0].set(9, 8, Cell::default()); // clear I10 back to styled BLANK
    wb.sheets[0].set(11, 4, num(310.789123));
    wb.sheets[0].set(8, 8, txt("I9从布尔值切回文本"));
    wb.sheets[0].set(64, 0, txt("A65二次保存更新"));
    wb.sheets[0].set(65, 1, num(543.21));

    let r2 = xlsx::save_atomic_with_receipt(&work, &wb).expect("M1b save #2 on wps_invoice_ledger");
    r2.apply_to(&mut wb);

    let s2_stream = read_workbook_stream(&work);
    assert_eq!(non_workbook_streams(&work), orig_siblings);
    assert_biff8_pointers_valid(&s2_stream, true, true);

    let (re2, _) = xlsx::load_diag(&work).unwrap();
    assert_eq!(re2.sheets[0].value(7, 8), Value::Text("二次保存恢复I8带样式单元格".into()));
    assert_eq!(re2.sheets[0].value(9, 8), Value::Empty);
    assert_eq!(re2.sheets[0].value(11, 4), Value::Number(310.789123));
    assert_eq!(re2.sheets[0].value(8, 8), Value::Text("I9从布尔值切回文本".into()));
    assert_eq!(re2.sheets[0].value(64, 0), Value::Text("A65二次保存更新".into()));
    assert_eq!(re2.sheets[0].value(65, 1), Value::Number(543.21));
    assert_eq!(*re2.styles.get(re2.sheets[0].style_of(7, 8)), orig_i8_style);
    assert_eq!(*re2.styles.get(re2.sheets[0].style_of(9, 8)), orig_i10_style);
    assert_eq!(*re2.styles.get(re2.sheets[0].style_of(11, 4)), orig_e12_style);
}

#[test]
fn m1b_wps_recon_attendance_blank_fill_widen_new_block_clear_and_unlocked_prot_two_saves() {
    assert!(!sheetcore::office_compat::enabled());

    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("wps_recon_attendance_m1b.xls");
    std::fs::copy(FIXTURE_RECON, &work).unwrap();
    let orig_siblings = non_workbook_streams(&work);

    let (mut wb, _) = xlsx::load_diag(&work).unwrap();
    assert!(wb.biff8_source.is_some());
    let orig_h8_style = wb.styles.get(wb.sheets[0].style_of(7, 7)).clone();
    let orig_h7_style = wb.styles.get(wb.sheets[0].style_of(6, 7)).clone();
    let orig_j5_style = wb.styles.get(wb.sheets[1].style_of(4, 9)).clone();
    assert!(!orig_j5_style.locked, "Sheet 2 J5 should be unlocked BLANK");
    assert_eq!(wb.sheets[0].value(7, 7), Value::Empty); // H8 styled BLANK
    assert_eq!(wb.sheets[1].value(4, 9), Value::Empty); // 考勤表!J5 unlocked BLANK

    // Save #1:
    // - Fill H8 (styled BLANK) with long text appended after 8224B SST+CONTINUE
    // - Widen E5 (inside MULRK) -> 123.4567
    // - Clear H7 ("无") preserving border/fill BLANK
    // - Insert row 45 (brand-new block 1 on 对账单, growing INDEX from 1 -> 2 DBCELLs)
    // - Fill unlocked BLANK J5 on protected Sheet 2 考勤表!
    wb.sheets[0].set(7, 7, txt("补填对账单H8空白备注-跨CONTINUE追加验证"));
    wb.sheets[0].set(4, 4, num(123.4567));
    wb.sheets[0].set(6, 7, Cell::default());
    wb.sheets[0].set(45, 0, txt("A46新增第2个DBCELL块"));
    wb.sheets[0].set(45, 4, num(77.8899));
    wb.sheets[1].set(4, 9, txt("考勤表未锁定空白格补录"));

    let r1 = xlsx::save_atomic_with_receipt(&work, &wb).expect("M1b save #1 on wps_recon_attendance");
    r1.apply_to(&mut wb);

    let s1_stream = read_workbook_stream(&work);
    assert_eq!(non_workbook_streams(&work), orig_siblings);
    assert_biff8_pointers_valid(&s1_stream, true, true);

    // Save #2: consecutive save
    wb.sheets[0].set(7, 7, txt("二次保存更新H8备注-验证连续行块重写"));
    wb.sheets[0].set(4, 4, num(234.56789));
    wb.sheets[0].set(46, 1, num(999.0));
    wb.sheets[1].set(4, 9, txt("考勤表未锁定格二次更新"));

    let r2 = xlsx::save_atomic_with_receipt(&work, &wb).expect("M1b save #2 on wps_recon_attendance");
    r2.apply_to(&mut wb);

    let s2_stream = read_workbook_stream(&work);
    assert_eq!(non_workbook_streams(&work), orig_siblings);
    assert_biff8_pointers_valid(&s2_stream, true, true);

    let (re2, _diag2) = xlsx::load_diag(&work).unwrap();
    assert_eq!(re2.sheets[0].value(7, 7), Value::Text("二次保存更新H8备注-验证连续行块重写".into()));
    assert_eq!(re2.sheets[0].value(4, 4), Value::Number(234.56789));
    assert_eq!(re2.sheets[0].value(6, 7), Value::Empty);
    assert_eq!(re2.sheets[0].value(45, 0), Value::Text("A46新增第2个DBCELL块".into()));
    assert_eq!(re2.sheets[0].value(45, 4), Value::Number(77.8899));
    assert_eq!(re2.sheets[0].value(46, 1), Value::Number(999.0));
    assert_eq!(re2.sheets[1].value(4, 9), Value::Text("考勤表未锁定格二次更新".into()));
    assert!(re2.sheets[1].protection.as_ref().is_some_and(|p| p.sheet));
    assert_eq!(*re2.styles.get(re2.sheets[0].style_of(7, 7)), orig_h8_style);
    assert_eq!(*re2.styles.get(re2.sheets[0].style_of(6, 7)), orig_h7_style);
    assert_eq!(*re2.styles.get(re2.sheets[1].style_of(4, 9)), orig_j5_style);
    let table_sheet = re2
        .sheets
        .iter()
        .find(|s| s.name == "合同超级表")
        .expect("合同超级表 sheet must exist");
    assert_eq!(table_sheet.tables.len(), 1, "Table 合同台账表 must stay intact");
    assert_eq!(table_sheet.tables[0].name, "合同台账表");
    assert_eq!(table_sheet.tables[0].range, (0, 0, 8, 4));
}

#[test]
fn m1b_features_and_real_excel_index_growth_and_type_changes_two_saves() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();

    // 1. features.xls (Excel 16.0 DefColWidth INDEX): widen RK->NUMBER, clear cell, add new block
    let feat = dir.path().join("features_m1b.xls");
    std::fs::copy(FIXTURE_FEATURES, &feat).unwrap();
    let orig_feat_siblings = non_workbook_streams(&feat);
    let (mut wb, _) = xlsx::load_diag(&feat).unwrap();
    let feat_has_formulas = wb.sheets.iter().any(|s| s.has_formulas());

    wb.sheets[0].set(1, 1, num(123.456789)); // B2 RK -> NUMBER
    wb.sheets[0].set(1, 2, Cell::default()); // clear C2
    wb.sheets[0].set(40, 0, txt("新块A41")); // brand-new block 1 -> INDEX grows +4B
    wb.sheets[0].set(40, 1, num(42.125));
    let r1 = xlsx::save_atomic_with_receipt(&feat, &wb).expect("features M1b save #1");
    r1.apply_to(&mut wb);
    assert_eq!(non_workbook_streams(&feat), orig_feat_siblings);
    assert_biff8_pointers_valid(&read_workbook_stream(&feat), false, feat_has_formulas);

    wb.sheets[0].set(40, 0, txt("新块A41-二次保存"));
    wb.sheets[0].set(41, 0, Cell { value: Value::Bool(true), formula: None });
    let r2 = xlsx::save_atomic_with_receipt(&feat, &wb).expect("features M1b save #2");
    r2.apply_to(&mut wb);
    assert_eq!(non_workbook_streams(&feat), orig_feat_siblings);
    assert_biff8_pointers_valid(&read_workbook_stream(&feat), false, feat_has_formulas);

    let (re_f, _diag_f) = xlsx::load_diag(&feat).unwrap();
    assert_eq!(re_f.sheets[0].value(1, 1), Value::Number(123.456789));
    assert_eq!(re_f.sheets[0].value(1, 2), Value::Empty);
    assert_eq!(re_f.sheets[0].value(40, 0), Value::Text("新块A41-二次保存".into()));
    assert_eq!(re_f.sheets[0].value(41, 0), Value::Bool(true));
    assert_eq!(re_f.sheets[0].tables.len(), 1, "Table T1 must stay intact");
    assert_eq!(re_f.sheets[0].tables[0].name, "T1");

    // 2. real_excel.xls (+ /MsoDataStore): grow Sheet 1 into block 1, verify Sheet 2 INDEX & DefColWidth
    let rex = dir.path().join("real_excel_m1b.xls");
    std::fs::copy(FIXTURE_REAL_EXCEL, &rex).unwrap();
    {
        let mut cf = cfb::open_rw(&rex).unwrap();
        cf.create_storage("/MsoDataStore").unwrap();
        cf.create_stream("/MsoDataStore/Item1")
            .unwrap()
            .write_all(b"<customXml>m1b-verbatim</customXml>")
            .unwrap();
        cf.flush().unwrap();
    }
    let orig_rex_siblings = non_workbook_streams(&rex);
    let (mut rwb, _) = xlsx::load_diag(&rex).unwrap();
    let rex_has_formulas = rwb.sheets.iter().any(|s| s.has_formulas());

    rwb.sheets[0].set(50, 0, txt("Sheet1跨块新增A51"));
    rwb.sheets[0].set(50, 1, num(3.14159265));
    let rr1 = xlsx::save_atomic_with_receipt(&rex, &rwb).expect("real_excel M1b save #1");
    rr1.apply_to(&mut rwb);
    assert_eq!(non_workbook_streams(&rex), orig_rex_siblings);
    assert_biff8_pointers_valid(&read_workbook_stream(&rex), false, rex_has_formulas);

    rwb.sheets[0].set(50, 1, txt("A51数值切换为文本"));
    let rr2 = xlsx::save_atomic_with_receipt(&rex, &rwb).expect("real_excel M1b save #2");
    rr2.apply_to(&mut rwb);
    assert_eq!(non_workbook_streams(&rex), orig_rex_siblings);
    assert_biff8_pointers_valid(&read_workbook_stream(&rex), false, rex_has_formulas);

    let re_r = xlsx::load(&rex).unwrap();
    assert_eq!(re_r.sheets[0].value(50, 0), Value::Text("Sheet1跨块新增A51".into()));
    assert_eq!(re_r.sheets[0].value(50, 1), Value::Text("A51数值切换为文本".into()));
}

#[test]
fn m1b_negative_safety_formula_clear_add_locked_blank_and_out_of_bounds() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();

    // 1. Phase 2: clearing a SHRFMLA master formula cell (F5) or inserting a valid BIFF8 formula
    //    succeeds losslessly (materializing remaining slaves), while modern spill/dynamic formulas
    //    still fail closed with original file bytes 100% untouched.
    let inv = dir.path().join("inv_m1b_neg.xls");
    std::fs::copy(FIXTURE_INVOICE, &inv).unwrap();
    let orig_inv = std::fs::read(&inv).unwrap();
    let (wb_base, _) = xlsx::load_diag(&inv).unwrap();

    for bad_formula in ["=A1#", "=FILTER(A1:A5,A1:A5>0)"] {
        let mut wb_bad_f = wb_base.clone();
        wb_bad_f.sheets[0].set(
            45,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: Some(bad_formula.into()),
            },
        );
        assert!(
            xlsx::save_atomic_with_receipt(&inv, &wb_bad_f).is_err(),
            "unsupported modern formula {bad_formula} must fail closed"
        );
        assert_eq!(std::fs::read(&inv).unwrap(), orig_inv);
    }

    let inv_ok = dir.path().join("inv_phase2_formula_ok.xls");
    std::fs::copy(FIXTURE_INVOICE, &inv_ok).unwrap();
    let (mut wb_ok, _) = xlsx::load_diag(&inv_ok).unwrap();
    let orig_f6 = wb_ok.sheets[0].get(5, 5).and_then(|c| c.formula.clone());
    wb_ok.sheets[0].remove(4, 5); // clear SHRFMLA host F5
    wb_ok.sheets[0].set(
        45,
        0,
        Cell {
            value: Value::Number(2.0),
            formula: Some("=1+1".into()),
        },
    );
    xlsx::save_atomic_with_receipt(&inv_ok, &wb_ok)
        .expect("Phase 2 clearing SHRFMLA host + adding BIFF8 formula should succeed");
    let re_ok = xlsx::load(&inv_ok).unwrap();
    assert!(re_ok.sheets[0].get(4, 5).is_none());
    assert_eq!(re_ok.sheets[0].get(5, 5).and_then(|c| c.formula.clone()), orig_f6);
    assert_eq!(
        re_ok.sheets[0]
            .get(45, 0)
            .and_then(|c| c.formula.clone())
            .as_deref(),
        Some("=1+1")
    );

    // 2. Out-of-BIFF8-grid (row 65536 or col 256) and unsupported error (#SPILL!) must fail cleanly
    for (r, c, cell) in [
        (65_536, 0, num(1.0)),
        (0, 256, num(1.0)),
        (45, 0, Cell { value: Value::Error(sheetcore::formula::ErrKind::Spill), formula: None }),
    ] {
        let mut wb_bad = wb_base.clone();
        wb_bad.sheets[0].set(r, c, cell);
        assert!(
            xlsx::save_atomic_with_receipt(&inv, &wb_bad).is_err(),
            "invalid M1b edit ({r}, {c}) must fail"
        );
        assert_eq!(std::fs::read(&inv).unwrap(), orig_inv);
    }

    // 3. Filling a locked empty cell or clearing a locked cell on protected Sheet 2 (`考勤表`) MUST fail!
    let recon = dir.path().join("recon_m1b_neg.xls");
    std::fs::copy(FIXTURE_RECON, &recon).unwrap();
    let orig_recon = std::fs::read(&recon).unwrap();
    let (wb_r, _) = xlsx::load_diag(&recon).unwrap();

    let mut wb_lock_insert = wb_r.clone();
    wb_lock_insert.sheets[1].set(20, 0, txt("非法写入受保护表空白锁定格"));
    let err3 = xlsx::save_atomic_with_receipt(&recon, &wb_lock_insert)
        .expect_err("filling locked empty cell on protected sheet must fail");
    assert!(format!("{err3:#}").contains("保护"), "{err3:#}");
    assert_eq!(std::fs::read(&recon).unwrap(), orig_recon);

    let mut wb_lock_clear = wb_r.clone();
    wb_lock_clear.sheets[1].remove(3, 0); // A4 on 考勤表 is locked
    let err4 = xlsx::save_atomic_with_receipt(&recon, &wb_lock_clear)
        .expect_err("clearing locked cell on protected sheet must fail");
    assert!(format!("{err4:#}").contains("保护"), "{err4:#}");
    assert_eq!(std::fs::read(&recon).unwrap(), orig_recon);
}
