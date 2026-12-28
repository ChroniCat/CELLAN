//! M4 Expanded Real-Machine Release Matrix & Permanent BIFF8/XLS Regression Gate.
//!
//! Structure:
//! - Default (non-ignored) tests run 100% offline with Office COM disabled (`!office_compat::enabled()`),
//!   covering all 11 repository `.xls`/`.et`/`.ett` fixtures, an isolated VBA macro `.xls`
//!   (`/_VBA_PROJECT_CUR/*` byte-identical check), native `xls_write` M2+M3 structural workbooks,
//!   encrypted modes, pseudo-`.xls` imports, and all negative safety refusal guards.
//! - Ignored live host gate tests (invoked by `scripts/biff8_m4_gate.ps1 -Mode Full`):
//!   1. `m4_live_wps_and_excel_release_matrix` — pure CELLAN (COM disabled) verified against live
//!      WPS 12.0 (`KET.Application`, primary) and Excel 16.0 (`Excel.Application`, auxiliary),
//!      including external WPS/Excel `ReeditResave` -> CELLAN reopen -> 2nd-cycle save loops.
//!   2. `m4_live_office_com_assisted_boundary` — isolated subprocess with `office_compat::enable()`
//!      verifying the exact boundary between pure-CELLAN refusal and Office-COM-assisted writeback.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
use sheetcore::crypto::{self, EncryptionSettings};
use sheetcore::dv::{DataValidation, DvKind, DvOp};
use sheetcore::formula::recalc_all_force;
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::notes::Note;
use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::table::Table;
use sheetcore::{office_compat, vba, vba_src, xls_read, xls_write, xlsx};

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn fixture(rel: &str) -> PathBuf {
    fixtures_root().join(rel)
}

fn macro_xlsm_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/real_macro.xlsm")
}

fn sha256_file(path: &Path) -> [u8; 32] {
    Sha256::digest(std::fs::read(path).expect("read file for sha256")).into()
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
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

fn fml(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn read_cfb_streams_under(path: &Path, prefix: &str) -> BTreeMap<String, Vec<u8>> {
    let mut cf = cfb::open(path).expect("open cfb");
    let mut paths: Vec<String> = cf
        .walk()
        .filter(|e| e.is_stream())
        .map(|e| e.path().to_string_lossy().replace('\\', "/"))
        .filter(|p| {
            if prefix.is_empty() {
                true
            } else {
                p.eq_ignore_ascii_case(prefix)
                    || p.to_ascii_lowercase()
                        .starts_with(&format!("{}/", prefix.to_ascii_lowercase()))
            }
        })
        .collect();
    paths.sort();
    let mut out = BTreeMap::new();
    for p in paths {
        let mut buf = Vec::new();
        cf.open_stream(&p).unwrap().read_to_end(&mut buf).unwrap();
        out.insert(p, buf);
    }
    out
}

fn read_cfb_non_workbook_hashes(path: &Path) -> BTreeMap<String, [u8; 32]> {
    read_cfb_streams_under(path, "")
        .into_iter()
        .filter(|(p, _)| !p.eq_ignore_ascii_case("/Workbook") && !p.eq_ignore_ascii_case("/Book"))
        .map(|(p, b)| (p, sha256_bytes(&b)))
        .collect()
}

fn read_workbook_stream(path: &Path) -> Vec<u8> {
    let mut cf = cfb::open(path).expect("open cfb");
    let part = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    let mut buf = Vec::new();
    cf.open_stream(part).unwrap().read_to_end(&mut buf).unwrap();
    buf
}

fn find_dconref_first_range(path: &Path) -> Option<(u16, u16, u8, u8)> {
    let stream = read_workbook_stream(path);
    let mut p = 0usize;
    while p + 4 <= stream.len() {
        let tag = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        if p + 4 + len > stream.len() {
            break;
        }
        let body = &stream[p + 4..p + 4 + len];
        if tag == 0x0051 && body.len() >= 6 {
            return Some((
                u16::from_le_bytes([body[0], body[1]]),
                u16::from_le_bytes([body[2], body[3]]),
                body[4],
                body[5],
            ));
        }
        p += 4 + len;
        if tag == 0x000A {
            break;
        }
    }
    None
}

fn col_to_a1(row: u32, col: u32) -> String {
    let mut c = col + 1;
    let mut letters = Vec::new();
    while c > 0 {
        let rem = ((c - 1) % 26) as u8;
        letters.push((b'A' + rem) as char);
        c = (c - 1) / 26;
    }
    letters.reverse();
    let col_str: String = letters.into_iter().collect();
    format!("{col_str}{}", row + 1)
}

/// Scan every top-level `CONDFMT (0x01B0)` across all worksheet substreams and return their `ccf` values.
fn collect_all_condfmt_ccfs(path: &Path) -> Vec<u16> {
    let stream = read_workbook_stream(path);
    let mut out = Vec::new();
    let mut p = 0usize;
    while p + 4 <= stream.len() {
        let tag = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        if p + 4 + len > stream.len() {
            break;
        }
        let body = &stream[p + 4..p + 4 + len];
        if tag == 0x01B0 && body.len() >= 2 {
            out.push(u16::from_le_bytes([body[0], body[1]]));
        }
        p += 4 + len;
    }
    out
}

/// Inspect a worksheet substream (0-based worksheet index) and return its `INDEX` `(rwMic, rwMac, dbcell_slots)`.
fn read_sheet_index_bounds(path: &Path, ws_idx: usize) -> Option<(u32, u32, usize)> {
    let stream = read_workbook_stream(path);
    let mut bof_offsets = Vec::new();
    let mut p = 0usize;
    while p + 4 <= stream.len() {
        let tag = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        if p + 4 + len > stream.len() {
            break;
        }
        let body = &stream[p + 4..p + 4 + len];
        if tag == 0x0085 && body.len() >= 6 && body[5] == 0 {
            bof_offsets.push(u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize);
        }
        p += 4 + len;
        if tag == 0x000A {
            break;
        }
    }
    let mut q = *bof_offsets.get(ws_idx)?;
    let mut nested = 0usize;
    let mut first = true;
    while q + 4 <= stream.len() {
        let tag = u16::from_le_bytes([stream[q], stream[q + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[q + 2], stream[q + 3]]));
        if q + 4 + len > stream.len() {
            break;
        }
        let body = &stream[q + 4..q + 4 + len];
        q += 4 + len;
        if first {
            first = false;
            continue;
        }
        if tag == 0x0809 {
            nested += 1;
            continue;
        }
        if tag == 0x000A {
            if nested == 0 {
                break;
            }
            nested -= 1;
            continue;
        }
        if nested == 0 && tag == 0x020B && body.len() >= 16 {
            let rw_mic = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            let rw_mac = u32::from_le_bytes([body[8], body[9], body[10], body[11]]);
            let slots = (body.len() - 16) / 4;
            return Some((rw_mic, rw_mac, slots));
        }
    }
    None
}

/// Inject every storage and stream from `real_macro.xlsm`'s `xl/vbaProject.bin` CFB into `xls_path`
/// under `/_VBA_PROJECT_CUR/*`, creating an isolated VBA macro `.xls` without touching Office COM.
fn build_isolated_vba_xls_from_real_macro(dst: &Path) {
    std::fs::copy(fixture("real_excel.xls"), dst).expect("copy real_excel.xls");
    let vba_bin = vba::read_vba(&macro_xlsm_path()).expect("read xl/vbaProject.bin from real_macro.xlsm");
    let mut src_cf = cfb::CompoundFile::open(Cursor::new(&vba_bin)).expect("open vbaProject.bin CFB");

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

/// Re-pack `/_VBA_PROJECT_CUR/*` streams from an `.xls` file back into a standalone CFB buffer
/// so `sheetcore::vba_src::read_modules` can decode its VBA source directly.
fn extract_vba_project_cur_as_cfb(xls_path: &Path) -> Vec<u8> {
    let mut src_cf = cfb::open(xls_path).expect("open xls CFB");
    let mut storages = Vec::new();
    let mut streams: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in src_cf.walk() {
        let p = entry.path().to_string_lossy().replace('\\', "/");
        let Some(rest) = p.strip_prefix("/_VBA_PROJECT_CUR") else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        if entry.is_storage() {
            storages.push(rest.to_string());
        } else if entry.is_stream() {
            streams.push((rest.to_string(), Vec::new()));
        }
    }
    storages.sort_by_key(|s| s.matches('/').count());
    for (rel, buf) in &mut streams {
        src_cf
            .open_stream(format!("/_VBA_PROJECT_CUR{rel}"))
            .unwrap()
            .read_to_end(buf)
            .unwrap();
    }
    let mut out = Cursor::new(Vec::new());
    {
        let mut dst = cfb::CompoundFile::create(&mut out).unwrap();
        for st in &storages {
            dst.create_storage_all(st).unwrap();
        }
        for (rel, data) in &streams {
            let mut s = dst.create_stream(rel).unwrap();
            s.write_all(data).unwrap();
            s.flush().unwrap();
        }
        dst.flush().unwrap();
    }
    out.into_inner()
}

/// Build the rich M2+M3 native `xls_write` workbook with structural ops + all M2 objects.
fn build_native_m2_m3_structural_workbook() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "发票明细".into();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, txt("单号"));
        sh.set(0, 1, txt("类别"));
        sh.set(0, 2, txt("数量"));
        sh.set(0, 3, txt("单价"));
        sh.set(0, 4, txt("金额"));
        sh.set(0, 5, txt("税率"));

        for (i, (id, cat, qty, price)) in [
            ("INV-01", "A类", 2.0, 100.0),
            ("INV-02", "B类", 3.0, 200.0),
            ("INV-03", "A类", 4.0, 150.0),
            ("INV-04", "B类", 5.0, 80.0),
        ]
        .iter()
        .enumerate()
        {
            let r = (i + 1) as u32;
            let er = r + 1;
            sh.set(r, 0, txt(id));
            sh.set(r, 1, txt(cat));
            sh.set(r, 2, num(*qty));
            sh.set(r, 3, num(*price));
            sh.set(r, 4, fml(&format!("=C{er}*D{er}")));
            sh.set(r, 5, fml(&format!("=VLOOKUP(B{er},税率表!$A$2:$B$3,2,FALSE)")));
        }
        sh.set(5, 0, txt("合计"));
        sh.set(5, 4, fml("=SUM(E2:E5)"));
        sh.set(5, 5, fml("=SUBTOTAL(9,E2:E5)"));

        sh.page.print_area = Some((0, 0, 5, 5));
        sh.page.title_rows = Some((0, 0));
        sh.page.title_cols = Some((0, 0));
        sh.page.row_breaks = vec![4];
        sh.page.col_breaks = vec![3];

        let mut flt = Filter::new(0, 0, 4, 5);
        flt.allows.insert(1, HashSet::from(["A类".to_owned()]));
        flt.criteria.insert(4, Criterion::new(CmpOp::Ge, "100"));
        sh.filter = Some(flt);

        let dxf = sh.cf.dxfs.len();
        sh.cf.dxfs.push(Dxf {
            bold: true,
            fill: Some([255, 235, 156]),
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 4, 4, 4)],
            rules: vec![
                CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "400".into(),
                        b: String::new(),
                        dxf,
                    },
                    stop: true,
                    priority: 1,
                },
                CfRule {
                    kind: CfKind::Expr {
                        formula: "$E2>=200".into(),
                        dxf,
                    },
                    stop: false,
                    priority: 2,
                },
                CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Less,
                        a: "150".into(),
                        b: String::new(),
                        dxf,
                    },
                    stop: false,
                    priority: 3,
                },
            ],
            pivot: false,
        });

        sh.dv.push(DataValidation {
            ranges: vec![(1, 2, 4, 2)],
            kind: DvKind::Whole,
            op: DvOp::Between,
            f1: "1".into(),
            f2: "1000".into(),
            allow_blank: true,
            show_dropdown: true,
            ..Default::default()
        });
        sh.merges.push((5, 0, 5, 1));
        sh.freeze = Some((1, 1));
        sh.notes.insert(
            CellRef::new(4, 0),
            Note {
                r: 4,
                c: 0,
                author: "审计员".into(),
                text: "末尾明细批注".into(),
            },
        );
        sh.hyperlinks.insert(
            (5, 2),
            Hyperlink {
                target: "https://example.com/audit".into(),
                external: true,
                ..Default::default()
            },
        );
    }

    let mut rates = Sheet::new("税率表");
    rates.set(0, 0, txt("类别"));
    rates.set(0, 1, txt("税率"));
    rates.set(1, 0, txt("A类"));
    rates.set(1, 1, num(0.13));
    rates.set(2, 0, txt("B类"));
    rates.set(2, 1, num(0.06));
    rates.set(4, 1, fml("=SUM(LocalRates)"));
    rates.set(5, 1, fml("=LocalRatesSum"));
    // P1-4: 4 classic CellIs rules on one range -> MUST chunk into CONDFMT(ccf=3) + CONDFMT(ccf=1)
    let r_dxf = rates.cf.dxfs.len();
    rates.cf.dxfs.push(Dxf {
        bold: true,
        fill: Some([198, 239, 206]),
        ..Default::default()
    });
    rates.cf.blocks.push(CfBlock {
        ranges: vec![(1, 1, 2, 1)],
        rules: vec![
            CfRule {
                kind: CfKind::CellIs { op: CfOp::Greater, a: "0.01".into(), b: String::new(), dxf: r_dxf },
                stop: false,
                priority: 1,
            },
            CfRule {
                kind: CfKind::CellIs { op: CfOp::Greater, a: "0.05".into(), b: String::new(), dxf: r_dxf },
                stop: false,
                priority: 2,
            },
            CfRule {
                kind: CfKind::CellIs { op: CfOp::Greater, a: "0.10".into(), b: String::new(), dxf: r_dxf },
                stop: false,
                priority: 3,
            },
            CfRule {
                kind: CfKind::CellIs { op: CfOp::Greater, a: "0.12".into(), b: String::new(), dxf: r_dxf },
                stop: false,
                priority: 4,
            },
        ],
        pivot: false,
    });
    wb.sheets.push(rates);

    let mut tbl_sh = Sheet::new("合同表");
    tbl_sh.set(0, 0, txt("合同号"));
    tbl_sh.set(0, 1, txt("金额"));
    tbl_sh.set(0, 2, txt("状态"));
    tbl_sh.set(1, 0, txt("HT-01"));
    tbl_sh.set(1, 1, num(1000.0));
    tbl_sh.set(1, 2, txt("执行中"));
    tbl_sh.set(2, 0, txt("HT-02"));
    tbl_sh.set(2, 1, num(2000.0));
    tbl_sh.set(2, 2, txt("已完成"));
    tbl_sh.set(3, 0, txt("合计"));
    tbl_sh.set(3, 1, fml("=SUBTOTAL(109,B2:B3)"));
    let tbl = Table {
        name: "ContractTable".into(),
        display: "ContractTable".into(),
        range: (0, 0, 3, 2),
        columns: vec!["合同号".into(), "金额".into(), "状态".into()],
        column_ids: vec![1, 2, 3],
        header_row: true,
        totals_row: true,
        style_name: "TableStyleMedium2".into(),
        totals_fns: vec![String::new(), "sum".into(), String::new()],
        calculated_columns: BTreeMap::new(),
        filter: None,
    };
    tbl_sh.tables.push(tbl);
    wb.sheets.push(tbl_sh);

    wb.names.push(("LocalRates".into(), Some(1), "$B$2:$B$3".into()));
    wb.names
        .push(("LocalRatesSum".into(), Some(1), "SUM(LocalRates)".into()));

    // Apply InsertRows + DeleteRows + InsertCols + DeleteCols before export.
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 2, n: 2 });
    wb.sheets[0].set(2, 0, txt("INV-NEW1"));
    wb.sheets[0].set(2, 1, txt("A类"));
    wb.sheets[0].set(2, 2, num(10.0));
    wb.sheets[0].set(2, 3, num(50.0));
    wb.sheets[0].set(2, 4, fml("=C3*D3"));
    wb.sheets[0].set(2, 5, fml("=VLOOKUP(B3,税率表!$A$2:$B$3,2,FALSE)"));
    wb.sheets[0].set(3, 0, txt("INV-NEW2"));
    wb.sheets[0].set(3, 1, txt("B类"));
    wb.sheets[0].set(3, 2, num(5.0));
    wb.sheets[0].set(3, 3, num(100.0));
    wb.sheets[0].set(3, 4, fml("=C4*D4"));
    wb.sheets[0].set(3, 5, fml("=VLOOKUP(B4,税率表!$A$2:$B$3,2,FALSE)"));
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 3, n: 1 });
    apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 1, n: 1 });
    wb.sheets[0].set(0, 1, txt("临时列"));
    apply_structural_wb(&mut wb, 0, &Structural::DeleteCols { at: 1, n: 1 });

    apply_structural_wb(&mut wb, 2, &Structural::InsertRows { at: 2, n: 1 });
    wb.sheets[2].set(2, 0, txt("HT-NEW"));
    wb.sheets[2].set(2, 1, num(3000.0));
    wb.sheets[2].set(2, 2, txt("新增"));

    recalc_all_force(&mut wb);
    wb
}

fn write_gbk_html_pseudo_xls(path: &Path) {
    let html = concat!(
        "<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=gbk\">",
        "<style>.txt{mso-number-format:\"\\@\";}</style></head><body>",
        "<table>",
        "<tr><th>凭证号</th><th>银行卡号</th><th>金额</th><th>备注</th></tr>",
        "<tr><td class=\"txt\">001234</td><td class=\"txt\">6222021234567890123</td><td x:num=\"1580.5\">1,580.50</td><td>华东回款</td></tr>",
        "<tr><td class=\"txt\">009988</td><td class=\"txt\">6222029876543210987</td><td x:num=\"420\">420.00</td><td>季度费用</td></tr>",
        "</table></body></html>"
    );
    let (encoded, _, had_err) = encoding_rs::GB18030.encode(html);
    assert!(!had_err);
    std::fs::write(path, &*encoded).unwrap();
}

fn write_xmlss_2003_pseudo_xls(path: &Path) {
    let xml = concat!(
        "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<?mso-application progid=\"Excel.Sheet\"?>",
        "<Workbook xmlns=\"urn:schemas-microsoft-com:office:spreadsheet\" ",
        "xmlns:ss=\"urn:schemas-microsoft-com:office:spreadsheet\">",
        "<Worksheet ss:Name=\"发票明细\"><Table>",
        "<Row><Cell><Data ss:Type=\"String\">编码</Data></Cell><Cell><Data ss:Type=\"String\">数量</Data></Cell><Cell><Data ss:Type=\"String\">金额</Data></Cell></Row>",
        "<Row><Cell><Data ss:Type=\"String\">007766</Data></Cell><Cell><Data ss:Type=\"Number\">10</Data></Cell><Cell><Data ss:Type=\"Number\">2501</Data></Cell></Row>",
        "<Row><Cell><Data ss:Type=\"String\">007767</Data></Cell><Cell><Data ss:Type=\"Number\">5</Data></Cell><Cell ss:Formula=\"=RC[-1]*500+1\"><Data ss:Type=\"Number\">2501</Data></Cell></Row>",
        "</Table></Worksheet>",
        "<Worksheet ss:Name=\"汇总表\"><Table>",
        "<Row><Cell><Data ss:Type=\"String\">明细末行金额</Data></Cell><Cell ss:Formula=\"=发票明细!R3C3\"><Data ss:Type=\"Number\">2501</Data></Cell></Row>",
        "</Table></Worksheet>",
        "</Workbook>"
    );
    std::fs::write(path, xml.as_bytes()).unwrap();
}

fn write_utf16le_tsv_pseudo_xls(path: &Path) {
    let text = "账号\t证件号\t余额\r\n001234\t11010519900101123456\t9876.54\r\n009988\t6222021234567890123\t1234.50\r\n";
    let mut bytes = vec![0xFFu8, 0xFE];
    for u in text.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(path, bytes).unwrap();
}

// ============================================================================
// PART 1: OFFLINE PURE-RUST RELEASE MATRIX (ALWAYS RUNS, OFFICE COM DISABLED)
// ============================================================================

#[test]
fn m4_offline_all_11_corpus_fixtures_matrix() {
    assert!(!office_compat::enabled(), "offline M4 gate must run with Office COM disabled");
    let dir = tempfile::tempdir().unwrap();

    // 1. real_excel.xls (plain BIFF8) -> 2x consecutive varlen text + numeric saves
    {
        let p = dir.path().join("real_excel.xls");
        std::fs::copy(fixture("real_excel.xls"), &p).unwrap();
        let (mut wb, _diag) = xlsx::load_diag(&p).unwrap();
        let num_pos = wb.sheets[0]
            .iter()
            .find(|(_, c)| c.formula.is_none() && matches!(c.value, Value::Number(_)))
            .map(|(pos, _)| pos)
            .expect("numeric cell in real_excel.xls");
        wb.sheets[0].set(num_pos.row, num_pos.col, num(1234.56789));
        wb.sheets[0].set(20, 4, txt("M4纯Rust变长中文新增单元格内容"));
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        wb.sheets[0].set(num_pos.row, num_pos.col, num(9876.54321));
        wb.sheets[0].set(20, 4, txt("M4二次连续保存中文更新"));
        let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r2.apply_to(&mut wb);

        let reloaded = xlsx::load(&p).unwrap();
        assert_eq!(reloaded.sheets[0].value(num_pos.row, num_pos.col), Value::Number(9876.54321));
        assert_eq!(reloaded.sheets[0].value(20, 4), Value::Text("M4二次连续保存中文更新".into()));
    }

    // 2 & 3. gb2312-double-underline-validation.xls & -cf.xls (GB2312 + DV + CF + structural InsertRows)
    for (fname, expect_cf) in [
        ("office-compat/gb2312-double-underline-validation.xls", false),
        ("office-compat/gb2312-double-underline-validation-cf.xls", true),
    ] {
        let leaf = Path::new(fname).file_name().unwrap();
        let p = dir.path().join(leaf);
        std::fs::copy(fixture(fname), &p).unwrap();
        let (mut wb, diag) = xlsx::load_diag(&p).unwrap();
        assert!(!diag.has_fatal(), "{fname} unexpected fatal diag: {}", diag.summary());
        assert!(!wb.sheets[0].dv.is_empty(), "{fname} missing DV");
        if expect_cf {
            assert!(!wb.sheets[0].cf.blocks.is_empty(), "{fname} missing CF");
        }
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 1 });
        wb.sheets[0].set(0, 0, num(43.0));
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        let reloaded = xlsx::load(&p).unwrap();
        assert_eq!(reloaded.sheets[0].value(0, 0), Value::Number(43.0));
        assert!(!reloaded.sheets[0].dv.is_empty());
        if expect_cf {
            assert!(!reloaded.sheets[0].cf.blocks.is_empty());
        }
    }

    // 4. metadata.xls (Chart + AutoFilter + CF + DV + Note + HLink + Freeze + Hidden)
    {
        let p = dir.path().join("metadata.xls");
        std::fs::copy(fixture("office-compat/metadata.xls"), &p).unwrap();
        let (mut wb, _diag) = xlsx::load_diag(&p).unwrap();
        assert!(wb.biff8_source.is_some());
        wb.sheets[0].set(0, 0, txt("M4元数据模板变长文本更新"));
        wb.sheets[0].set(10, 2, num(555.25));
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        wb.sheets[0].set(10, 2, txt("二次保存类型切换文本"));
        let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r2.apply_to(&mut wb);

        let (reloaded, rdiag) = xlsx::load_diag(&p).unwrap();
        assert_eq!(reloaded.sheets[0].value(0, 0), Value::Text("M4元数据模板变长文本更新".into()));
        assert_eq!(reloaded.sheets[0].value(10, 2), Value::Text("二次保存类型切换文本".into()));
        assert!(reloaded.sheets[0].filter.is_some());
        assert!(!reloaded.sheets[0].cf.blocks.is_empty());
        assert_eq!(reloaded.sheets[0].freeze, Some((2, 0)));
        assert!(reloaded.sheets[0].notes.contains_key(&CellRef::new(1, 0)));
        assert_eq!(reloaded.sheets[0].hyperlinks.get(&(0, 2)).unwrap().target, "https://example.com/");
        assert!(rdiag.problems.iter().any(|pr| pr.detail.contains("图表")));

        // Phase 2 supports lossless freeze mutation on BIFF8, while genuinely unsupported
        // edits (invalid sheet name, modern LAMBDA formula) MUST still reject & keep bytes untouched.
        let mut freeze_wb = wb.clone();
        freeze_wb.sheets[0].freeze = None;
        let r3 = xlsx::save_atomic_with_receipt(&p, &freeze_wb).unwrap();
        r3.apply_to(&mut freeze_wb);
        assert_eq!(xlsx::load(&p).unwrap().sheets[0].freeze, None);

        assert!(sheetcore::sheet_ops::rename_sheet(&mut freeze_wb, 0, "RenamedSheet"));
        let receipt = xlsx::save_atomic_with_receipt(&p, &freeze_wb).unwrap();
        receipt.apply_to(&mut freeze_wb);
        assert_eq!(xlsx::load(&p).unwrap().sheets[0].name, "RenamedSheet");
        let before = sha256_file(&p);
        let mut tampered_rename = freeze_wb.clone();
        tampered_rename.sheets[0].name = "Invalid/Name".into();
        assert!(xlsx::save_atomic(&p, &tampered_rename).is_err());
        assert_eq!(sha256_file(&p), before);

        let mut tampered_lambda = freeze_wb.clone();
        tampered_lambda.sheets[0].set(0, 0, fml("=LAMBDA(x,x+1)(5)"));
        assert!(xlsx::save_atomic(&p, &tampered_lambda).is_err());
        assert_eq!(sha256_file(&p), before);
    }

    // 5. features.xls (Table T1 + CF12 ColorScale + DV + Freeze)
    {
        let p = dir.path().join("features.xls");
        std::fs::copy(fixture("qa01/formats/features.xls"), &p).unwrap();
        let (mut wb, _diag) = xlsx::load_diag(&p).unwrap();
        assert!(wb.biff8_source.is_some());
        assert_eq!(wb.sheets[0].tables.len(), 1);
        wb.sheets[0].set(1, 1, num(25.0));
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        wb.sheets[0].set(1, 1, num(30.0));
        wb.sheets[0].set(12, 0, txt("M4新增空白行备注"));
        let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r2.apply_to(&mut wb);

        let reloaded = xlsx::load(&p).unwrap();
        assert_eq!(reloaded.sheets[0].value(1, 1), Value::Number(30.0));
        assert_eq!(reloaded.sheets[0].value(12, 0), Value::Text("M4新增空白行备注".into()));
        assert_eq!(reloaded.sheets[0].tables.len(), 1);
        assert_eq!(reloaded.sheets[0].tables[0].name, "T1");
        assert!(reloaded.sheets[0].cf.unknown_ext);
        assert!(!reloaded.sheets[0].dv.is_empty());

        // Phase 2 CF12 relocation: InsertRows on CF12 ColorScale worksheet now succeeds losslessly.
        let mut structural_wb = wb.clone();
        apply_structural_wb(&mut structural_wb, 0, &Structural::InsertRows { at: 2, n: 1 });
        let r3 = xlsx::save_atomic_with_receipt(&p, &structural_wb).unwrap();
        r3.apply_to(&mut structural_wb);
        let reloaded_cf12 = xlsx::load(&p).unwrap();
        assert_eq!(reloaded_cf12.sheets[0].tables.len(), 1);
        assert_eq!(reloaded_cf12.sheets[0].tables[0].name, "T1");
        assert!(reloaded_cf12.sheets[0].cf.unknown_ext);
        assert!(!reloaded_cf12.sheets[0].dv.is_empty());

        // After a row insertion, rebind the original sheet and reject illegal names.
        assert!(sheetcore::sheet_ops::rename_sheet(&mut structural_wb, 0, "RenamedFeatures"));
        let receipt = xlsx::save_atomic_with_receipt(&p, &structural_wb).unwrap();
        receipt.apply_to(&mut structural_wb);
        assert_eq!(xlsx::load(&p).unwrap().sheets[0].name, "RenamedFeatures");
        let before = sha256_file(&p);
        let mut bad_rename = structural_wb.clone();
        bad_rename.sheets[0].name = "Invalid/Name".into();
        assert!(xlsx::save_atomic(&p, &bad_rename).is_err());
        assert_eq!(sha256_file(&p), before);
    }

    // 6. wps_invoice_ledger.xls (Pivot + Chart + PNG BLIP + Shapes + SHRFMLA + NOTE + HLINK + HPageBreaks)
    {
        let p = dir.path().join("wps_invoice_ledger.xls");
        std::fs::copy(fixture("xls-m0/wps_invoice_ledger.xls"), &p).unwrap();
        let orig_siblings = read_cfb_non_workbook_hashes(&p);
        assert!(orig_siblings.keys().any(|k| k.eq_ignore_ascii_case("/ETExtData")));
        assert!(orig_siblings.keys().any(|k| k.to_ascii_lowercase().starts_with("/_sx_db_cur/")));
        assert_eq!(find_dconref_first_range(&p), Some((3, 41, 0, 7)));

        let (mut wb, _diag) = xlsx::load_diag(&p).unwrap();
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 1 });
        wb.sheets[0].set(10, 0, txt("INV-M4-001"));
        wb.sheets[0].set(10, 1, num(45700.0));
        wb.sheets[0].set(10, 2, txt("华东"));
        wb.sheets[0].set(10, 3, num(10.0));
        wb.sheets[0].set(10, 4, num(200.0));
        wb.sheets[0].set(10, 5, fml("=D11*E11"));
        wb.sheets[0].set(10, 6, fml("=VLOOKUP(C11,辅助参数!$A$2:$C$5,3,FALSE)"));
        wb.sheets[0].set(10, 7, fml("=ROUND(F11*(1+G11),2)"));
        wb.sheets[0].set(10, 8, txt("M4纯Rust插行明细"));
        recalc_all_force(&mut wb);

        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        assert_eq!(read_cfb_non_workbook_hashes(&p), orig_siblings);
        assert_eq!(find_dconref_first_range(&p), Some((3, 42, 0, 7)));

        // 2nd consecutive save: varlen Chinese remark edit
        wb.sheets[0].set(10, 8, txt("M4连续第二次纯Rust原包写回验证通过"));
        let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r2.apply_to(&mut wb);
        assert_eq!(read_cfb_non_workbook_hashes(&p), orig_siblings);

        // 3rd consecutive save: DeleteRows restores original DCONREF 3..41
        apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 10, n: 1 });
        let r3 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r3.apply_to(&mut wb);
        assert_eq!(read_cfb_non_workbook_hashes(&p), orig_siblings);
        assert_eq!(find_dconref_first_range(&p), Some((3, 41, 0, 7)));

        // Negative refusal guards (SXVIEW, DeleteRows on NOTE / Picture / MERGEDCELLS)
        let before = sha256_file(&p);
        for (sheet_idx, op, label) in [
            (1, Structural::InsertRows { at: 10, n: 1 }, "SXVIEW pivot destination"),
            (0, Structural::DeleteRows { at: 4, n: 1 }, "DeleteRows hitting NOTE"),
            (0, Structural::DeleteRows { at: 6, n: 1 }, "DeleteRows hitting Picture ClientAnchor"),
            (0, Structural::DeleteRows { at: 42, n: 1 }, "DeleteRows hitting MERGEDCELLS"),
        ] {
            let mut bad = xlsx::load_diag(&p).unwrap().0;
            apply_structural_wb(&mut bad, sheet_idx, &op);
            assert!(
                xlsx::save_atomic(&p, &bad).is_err(),
                "guard `{label}` must reject"
            );
            assert_eq!(sha256_file(&p), before, "guard `{label}` mutated source!");
        }
    }

    // 7. wps_recon_attendance.xls (SST 8224+CONTINUE + AF + CF + DV + Protected Sheet 1 + Table)
    {
        let p = dir.path().join("wps_recon_attendance.xls");
        std::fs::copy(fixture("xls-m0/wps_recon_attendance.xls"), &p).unwrap();
        let orig_siblings = read_cfb_non_workbook_hashes(&p);
        assert!(orig_siblings.keys().any(|k| k.eq_ignore_ascii_case("/ETExtData")));
        assert!(orig_siblings.keys().any(|k| k.to_ascii_lowercase().starts_with("/msodatastore/")));

        let (mut wb, _diag) = xlsx::load_diag(&p).unwrap();
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 2 });
        wb.sheets[0].set(10, 0, txt("DZ-M4-01"));
        wb.sheets[0].set(10, 4, num(6500.0));
        apply_structural_wb(&mut wb, 3, &Structural::InsertRows { at: 4, n: 1 });
        wb.sheets[3].set(4, 0, txt("HT-M4-01"));
        wb.sheets[3].set(4, 2, num(600.0));
        wb.sheets[3].set(4, 3, num(120.0));
        recalc_all_force(&mut wb);

        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        wb.sheets[0].set(10, 7, txt("M4跨CONTINUE-SST超长对账核验备注信息保存通过"));
        let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r2.apply_to(&mut wb);
        assert_eq!(read_cfb_non_workbook_hashes(&p), orig_siblings);

        let reloaded = xlsx::load(&p).unwrap();
        assert_eq!(reloaded.sheets[0].filter.as_ref().unwrap().range, (3, 0, 23, 7));
        assert_eq!(reloaded.sheets[3].tables[0].range, (0, 0, 9, 4));
        assert_eq!(reloaded.sheets[3].get(4, 4).unwrap().formula.as_deref(), Some("=C5-D5"));
        assert!(
            wb.styles.get(wb.sheets[3].style_of(4, 4)).format.contains("#,##0.00"),
            "live wb E5 must preserve currency format after SaveReceipt::apply_to: {:?}",
            wb.styles.get(wb.sheets[3].style_of(4, 4)).format
        );
        assert!(
            reloaded.styles.get(reloaded.sheets[3].style_of(4, 4)).format.contains("#,##0.00"),
            "reloaded E5 must preserve currency format: {:?}",
            reloaded.styles.get(reloaded.sheets[3].style_of(4, 4)).format
        );

        // Negative refusal guard: protected Sheet 1 (考勤表) InsertRows
        let before = sha256_file(&p);
        let mut bad = xlsx::load_diag(&p).unwrap().0;
        apply_structural_wb(&mut bad, 1, &Structural::InsertRows { at: 5, n: 1 });
        assert!(xlsx::save_atomic(&p, &bad).is_err());
        assert_eq!(sha256_file(&p), before);
    }

    // 8. real.xls (CryptoAPI RC4 v4.2, password "test-pass")
    {
        let p = fixture("office-compat/real.xls");
        assert!(crypto::needs_password(&p));
        assert!(xlsx::load(&p).is_err());
        assert!(xlsx::load_with_password(&p, "wrong-pass").is_err());
        let mut wb = xlsx::load_with_password(&p, "test-pass").unwrap();
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(17.0));
        wb.sheets[0].set(0, 0, num(42.0));
        recalc_all_force(&mut wb);
        let out_xls = dir.path().join("real_saved.xls");
        xlsx::save_atomic(&out_xls, &wb).unwrap();
        assert!(crypto::needs_password(&out_xls));
        let re = xlsx::load_with_password(&out_xls, "test-pass").unwrap();
        assert_eq!(re.sheets[0].value(0, 0), Value::Number(42.0));
        assert_eq!(re.sheets[0].value(0, 1), Value::Number(84.0));
    }

    // 9. xor.xls (Legacy XOR 0x0000, password "123456789012345")
    {
        let p = fixture("office-compat/xor.xls");
        assert!(crypto::needs_password(&p));
        assert!(xlsx::load_with_password(&p, "wrong").is_err());
        let mut wb = xlsx::load_with_password(&p, "123456789012345").unwrap();
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(77.0));
        wb.sheets[0].set(0, 0, num(88.0));
        let out_xor = dir.path().join("xor_kept.xls");
        xlsx::save_atomic(&out_xor, &wb).unwrap();
        assert_eq!(
            xlsx::load_with_password(&out_xor, "123456789012345").unwrap().sheets[0].value(0, 0),
            Value::Number(88.0)
        );
        // Upgrade XOR -> CryptoAPI RC4 with >15-char non-ASCII password
        let long_pw = "中文超长财务密码升级CryptoAPI2026";
        wb.encryption = Some(EncryptionSettings::new(long_pw));
        let out_rc4 = dir.path().join("xor_upgraded_rc4.xls");
        xlsx::save_atomic(&out_rc4, &wb).unwrap();
        assert!(crypto::needs_password(&out_rc4));
        assert_eq!(
            xlsx::load_with_password(&out_rc4, long_pw).unwrap().sheets[0].value(0, 0),
            Value::Number(88.0)
        );
    }

    // 10 & 11. native.et & native.ett (WPS native formats)
    for name in ["office-compat/native.et", "office-compat/native.ett"] {
        let leaf = Path::new(name).file_name().unwrap().to_string_lossy().to_string();
        let p = dir.path().join(&leaf);
        std::fs::copy(fixture(name), &p).unwrap();
        let before = sha256_file(&p);
        let (mut wb, _diag) = xlsx::load_diag(&p).unwrap();
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(17.0));
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(34.0));
        // Direct overwrite of .et/.ett without Office COM MUST refuse & preserve original bytes.
        assert!(xlsx::save_atomic(&p, &wb).is_err(), "{leaf} direct overwrite must refuse offline");
        assert_eq!(sha256_file(&p), before);
        // Save As .xls and .xlsx MUST succeed cleanly.
        wb.sheets[0].set(0, 0, num(25.0));
        recalc_all_force(&mut wb);
        let out_xls = dir.path().join(format!("{leaf}.saveas.xls"));
        let out_xlsx = dir.path().join(format!("{leaf}.saveas.xlsx"));
        xlsx::save_atomic(&out_xls, &wb).unwrap();
        xlsx::save_atomic(&out_xlsx, &wb).unwrap();
        assert_eq!(xlsx::load(&out_xls).unwrap().sheets[0].value(0, 1), Value::Number(50.0));
        assert_eq!(xlsx::load(&out_xlsx).unwrap().sheets[0].value(0, 1), Value::Number(50.0));
    }
}

#[test]
fn m4_offline_isolated_vba_xls_preserves_vba_project_cur_byte_for_byte() {
    assert!(!office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("isolated_vba.xls");
    build_isolated_vba_xls_from_real_macro(&p);

    let orig_vba_streams = read_cfb_streams_under(&p, "/_VBA_PROJECT_CUR");
    assert!(
        orig_vba_streams.len() >= 4,
        "expected genuine /_VBA_PROJECT_CUR streams, got {}",
        orig_vba_streams.len()
    );

    let (mut wb, _diag) = xlsx::load_diag(&p).unwrap();
    assert!(wb.has_vba, "isolated VBA .xls must detect has_vba=true");
    assert!(
        wb.biff8_source.is_some(),
        "isolated VBA .xls must attach biff8_source for pure-Rust preservation"
    );

    // Save #1: varlen Chinese text + blank-cell numeric insert
    wb.sheets[0].set(15, 0, txt("M4隔离VBA宏工程纯Rust原包写回验证"));
    wb.sheets[0].set(15, 1, num(2026.75));
    let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
    r1.apply_to(&mut wb);

    // Save #2: 2nd consecutive save widening text + updating number
    wb.sheets[0].set(15, 0, txt("M4连续二次保存且VBA宏流逐字节零损坏"));
    wb.sheets[0].set(15, 1, num(98765.4321));
    let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
    r2.apply_to(&mut wb);

    // Verify EVERY /_VBA_PROJECT_CUR/* stream is byte-for-byte identical!
    let after_vba_streams = read_cfb_streams_under(&p, "/_VBA_PROJECT_CUR");
    assert_eq!(after_vba_streams, orig_vba_streams);

    // Verify VBA modules still parse cleanly and CELLAN reloads edited values + has_vba=true.
    let repacked = extract_vba_project_cur_as_cfb(&p);
    let mods = vba_src::read_modules(&repacked).expect("VBA modules must still decode cleanly");
    assert!(!mods.is_empty());

    let (reloaded, _rdiag) = xlsx::load_diag(&p).unwrap();
    assert!(reloaded.has_vba);
    assert_eq!(
        reloaded.sheets[0].value(15, 0),
        Value::Text("M4连续二次保存且VBA宏流逐字节零损坏".into())
    );
    assert_eq!(reloaded.sheets[0].value(15, 1), Value::Number(98765.4321));

    // Refusal guard: unsupported metadata change (sheet rename) on VBA .xls must reject & preserve bytes untouched.
    let before = sha256_file(&p);
    let mut bad = reloaded;
    bad.sheets[0].name = "RenamedVBA".into();
    assert!(xlsx::save_atomic(&p, &bad).is_err());
    assert_eq!(sha256_file(&p), before);
}

#[test]
fn m4_offline_native_xls_write_encrypted_and_pseudo_xls_matrix() {
    assert!(!office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();

    // 1. Native xls_write M2+M3 structural workbook roundtrip (incl. P1-4 3-rule + 4-rule CF)
    {
        let wb = build_native_m2_m3_structural_workbook();
        let p = dir.path().join("native_m2_m3.xls");
        xls_write::write(&p, &wb).unwrap();
        let ccfs = collect_all_condfmt_ccfs(&p);
        assert_eq!(ccfs, vec![3, 3, 1], "every CONDFMT.ccf must be in 1..=3 (3-rule + 4-rule split)");
        let raw = read_workbook_stream(&p);
        let loaded = xls_read::load_biff_fast_stream(&p, &raw, false, None).unwrap();
        assert!(loaded.formulas_complete, "issues: {:?}", loaded.formula_issues);
        assert_eq!(loaded.workbook.sheets[0].value(6, 4), Value::Number(2300.0));
        assert_eq!(loaded.workbook.sheets[1].value(4, 1), Value::Number(0.19));
        assert_eq!(loaded.workbook.sheets[1].value(5, 1), Value::Number(0.19));
        let s1_rules: usize = loaded.workbook.sheets[1].cf.blocks.iter().map(|b| b.rules.len()).sum();
        assert_eq!(s1_rules, 4, "4-rule CF block must roundtrip all 4 rules");
        assert_eq!(loaded.workbook.sheets[2].tables[0].range, (0, 0, 4, 2));
        assert!(loaded.workbook.sheets[2].tables[0].totals_row);
    }

    // 2. VelvetSweatshop transparent encrypted .xls
    {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, txt("透明加密"));
        wb.sheets[0].set(0, 1, num(314.15));
        wb.encryption = Some(EncryptionSettings::new("VelvetSweatshop"));
        let p = dir.path().join("velvet.xls");
        xlsx::save_atomic(&p, &wb).unwrap();
        let (re, diag) = xlsx::load_diag(&p).expect("VelvetSweatshop must open transparently");
        assert!(!diag.has_fatal(), "unexpected fatal diag: {}", diag.summary());
        assert_eq!(re.sheets[0].value(0, 0), Value::Text("透明加密".into()));
        assert_eq!(re.sheets[0].value(0, 1), Value::Number(314.15));
    }

    // 3. Pseudo-.xls (GBK HTML, XMLSS 2003, UTF-16LE TSV) -> C14 direct overwrite refused + Save As .xls/.xlsx
    let cases: [(&str, fn(&Path)); 3] = [
        ("gbk_html.xls", write_gbk_html_pseudo_xls),
        ("xmlss_2003.xls", write_xmlss_2003_pseudo_xls),
        ("utf16_tsv.xls", write_utf16le_tsv_pseudo_xls),
    ];
    for (fname, writer) in cases {
        let p = dir.path().join(fname);
        writer(&p);
        let before = sha256_file(&p);
        let (wb, diag) = xlsx::load_diag(&p).unwrap();
        assert!(wb.load_incomplete, "{fname} must set load_incomplete=true");
        assert!(diag.has_fatal(), "{fname} must emit fatal LoadDiag");
        assert!(
            xlsx::save_atomic(&p, &wb).is_err(),
            "{fname} direct overwrite must be blocked by C14"
        );
        assert_eq!(sha256_file(&p), before);

        let as_xls = dir.path().join(format!("{fname}.real.xls"));
        let as_xlsx = dir.path().join(format!("{fname}.real.xlsx"));
        xlsx::save_atomic(&as_xls, &wb).unwrap();
        xlsx::save_atomic(&as_xlsx, &wb).unwrap();
        let re_xls = xlsx::load(&as_xls).unwrap();
        let re_xlsx = xlsx::load(&as_xlsx).unwrap();
        match fname {
            "gbk_html.xls" => {
                assert_eq!(re_xls.sheets[0].value(1, 0), Value::Text("001234".into()));
                assert_eq!(re_xlsx.sheets[0].value(1, 0), Value::Text("001234".into()));
            }
            "xmlss_2003.xls" => {
                assert_eq!(re_xls.sheets[1].name, "汇总表");
                assert_eq!(re_xls.sheets[1].value(0, 1), Value::Number(2501.0));
                assert_eq!(re_xlsx.sheets[1].value(0, 1), Value::Number(2501.0));
            }
            "utf16_tsv.xls" => {
                assert_eq!(re_xls.sheets[0].value(1, 1), Value::Text("11010519900101123456".into()));
                assert_eq!(re_xlsx.sheets[0].value(1, 1), Value::Text("11010519900101123456".into()));
            }
            _ => unreachable!(),
        }
    }
}

// ============================================================================
// PART 2: LIVE HOST RELEASE MATRIX (WPS 12.0 PRIMARY + EXCEL 16.0 AUXILIARY)
// ============================================================================

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct LedgerRow {
    id: String,
    category: String,
    fixture: String,
    scenario: String,
    pure_cellan: String,
    office_com: String,
    // Stable v1 status keys. These are not measured version strings.
    wps12: String,
    excel16: String,
    external_resave_cycle: String,
    notes: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct LedgerFile {
    schema_version: u32,
    mode: String,
    rows: Vec<LedgerRow>,
}

fn write_ledger_if_requested(mode: &str, rows: &[LedgerRow]) {
    eprintln!("\n=== M4 RELEASE MATRIX LEDGER ({mode}, {} rows) ===", rows.len());
    for r in rows {
        eprintln!(
            "| {} | {} | {} | pure={} | com={} | WPS={} | Excel={} | cycle={} | {} |",
            r.id,
            r.category,
            r.fixture,
            r.pure_cellan,
            r.office_com,
            r.wps12,
            r.excel16,
            r.external_resave_cycle,
            r.notes
        );
    }
    if let Ok(out_path) = std::env::var("CELLAN_M4_LEDGER_OUT")
        && !out_path.trim().is_empty()
    {
        let p = PathBuf::from(out_path);
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).unwrap();
        }
        let payload = LedgerFile {
            schema_version: 1,
            mode: mode.to_string(),
            rows: rows.to_vec(),
        };
        let json = serde_json::to_string_pretty(&payload).unwrap();
        std::fs::write(&p, json.as_bytes()).expect("write CELLAN_M4_LEDGER_OUT");
    }
}

struct ReadonlyCleanup(PathBuf);

impl Drop for ReadonlyCleanup {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::metadata(&self.0) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(&self.0, perms);
            }
        }
        let _ = std::fs::remove_file(&self.0);
    }
}

fn run_host_verify_with_timeout(
    workbook: &Path,
    provider: &str,
    mode: &str,
    extra_args: &[&str],
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("biff8_host_verify.ps1");

    // Always stage a fresh isolated copy in a temporary directory so:
    // 1. Tracked repo fixtures are NEVER opened directly by WPS/Excel COM.
    // 2. In `Snapshot` mode, NTFS ReadOnly is enforced on the staged copy so WPS 12.0
    //    cannot overwrite WRITEACCESS (0x005C) / CFB timestamps during read-only open.
    let stage_dir = tempfile::tempdir().map_err(|e| format!("create verify stage dir: {e}"))?;
    let file_name = workbook
        .file_name()
        .unwrap_or_else(|| OsStr::new("workbook.xls"));
    let stage_wb = stage_dir.path().join(file_name);
    std::fs::copy(workbook, &stage_wb)
        .map_err(|e| format!("copy workbook to stage {}: {e}", stage_wb.display()))?;
    let _ro_cleanup = if mode == "Snapshot" {
        let mut perms = std::fs::metadata(&stage_wb)
            .map_err(|e| format!("stat staged workbook: {e}"))?
            .permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&stage_wb, perms)
            .map_err(|e| format!("set NTFS readonly on staged workbook: {e}"))?;
        Some(ReadonlyCleanup(stage_wb.clone()))
    } else {
        None
    };

    let json_out = stage_dir.path().join("verify.json");
    let open_phase = stage_dir.path().join("password-open.phase");
    let watch_password = provider == "KET.Application"
        && mode == "Snapshot"
        && timeout == Duration::from_secs(20)
        && extra_args.contains(&"-Password");
    let stdout_path = stage_dir.path().join("stdout.log");
    let stderr_path = stage_dir.path().join("stderr.log");
    let mut child = {
        let stdout_file = std::fs::File::create(&stdout_path)
            .map_err(|e| format!("create stdout log: {e}"))?;
        let stderr_file = std::fs::File::create(&stderr_path)
            .map_err(|e| format!("create stderr log: {e}"))?;

        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            script.to_str().unwrap(),
            "-WorkbookPath",
            stage_wb.to_str().unwrap(),
            "-Provider",
            provider,
            "-Mode",
            mode,
            "-ForceRecalc",
            "-RefreshPivots",
            "-JsonOut",
            json_out.to_str().unwrap(),
        ]);
        if watch_password {
            cmd.arg("-OpenPhasePath").arg(&open_phase);
        }
        cmd.args(extra_args);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::from(stdout_file));
        cmd.stderr(Stdio::from(stderr_file));
        cmd.spawn().map_err(|e| format!("launch verifier: {e}"))?
    };
    let start = Instant::now();
    let mut opening_since = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                // Give WPS a full 20s inside Workbooks.Open. An earlier stall
                // (including a held mutex) or later hang must fail the gate.
                let in_password_open = watch_password
                    && matches!(std::fs::read_to_string(&open_phase).as_deref(), Ok("opening"));
                let prompt_timeout = in_password_open
                    && opening_since.get_or_insert_with(Instant::now).elapsed() >= timeout;
                let deadline = if watch_password { Duration::from_secs(120) } else { timeout };
                if prompt_timeout || start.elapsed() >= deadline {
                    // Terminating powershell.exe closes its VerifyOfficeJob handle,
                    // which immediately kills the bound WPS/Excel COM host process.
                    let _ = child.kill();
                    let _ = child.wait();
                    std::thread::sleep(Duration::from_millis(500));
                    let out_s = std::fs::read_to_string(&stdout_path).unwrap_or_default();
                    let err_s = std::fs::read_to_string(&stderr_path).unwrap_or_default();
                    let phase = if prompt_timeout { " during password open" } else { "" };
                    return Err(format!(
                        "host verify ({provider} {mode}) timed out after {}s{phase} for {}:\nstdout:\n{out_s}\nstderr:\n{err_s}",
                        if prompt_timeout { timeout } else { deadline }.as_secs(),
                        workbook.display(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("wait verifier: {e}"));
            }
        }
    };

    if !status.success() {
        let out_s = std::fs::read_to_string(&stdout_path).unwrap_or_default();
        let err_s = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        return Err(format!(
            "host verify ({provider} {mode}) failed for {}:\nstdout:\n{out_s}\nstderr:\n{err_s}",
            workbook.display(),
        ));
    }
    let raw = std::fs::read_to_string(&json_out).map_err(|e| format!("read json out: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse json: {e}"))
}

fn run_host_verify(
    workbook: &Path,
    provider: &str,
    mode: &str,
    extra_args: &[&str],
) -> Result<serde_json::Value, String> {
    run_host_verify_with_timeout(workbook, provider, mode, extra_args, Duration::from_secs(90))
}

pub(super) fn must_host_verify(
    workbook: &Path,
    provider: &str,
    mode: &str,
    extra_args: &[&str],
) -> serde_json::Value {
    run_host_verify(workbook, provider, mode, extra_args).unwrap_or_else(|e| panic!("{e}"))
}

fn sheet_by_name<'a>(snap: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    snap["sheets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("sheet `{name}` not found in host snapshot: {snap}"))
}

fn parse_host_version_major(version: &str) -> Option<u32> {
    let v = version.trim();
    if v.is_empty() {
        return None;
    }
    let mut parts = v.split('.');
    let first = parts.next()?;
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    first.parse::<u32>().ok()
}

/// Returns `true` ONLY when `err` from `run_host_verify_with_timeout` represents the known
/// WPS 12.0 >15-char `.xls` password limitation:
/// 1. The bounded 20s timeout while WPS hangs on its invisible password prompt during `Snapshot`
///    (with no harness/PowerShell error in stderr), OR
/// 2. An explicit WPS COM `Workbooks.Open` password rejection message.
///
/// Any verifier spawn error, JSON parse failure, mutex timeout, pre-existing process refusal,
/// script syntax error, or unrelated open/crash failure returns `false` so real regressions panic
/// instead of hiding as `LIMITATION`.
fn is_expected_wps_long_password_limitation(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();

    let forbidden_infra_markers = [
        "create verify stage dir:",
        "copy workbook to stage",
        "stat staged workbook:",
        "set ntfs readonly",
        "create stdout log:",
        "create stderr log:",
        "launch verifier:",
        "wait verifier:",
        "read json out:",
        "parse json:",
        "timed out acquiring host verification mutex",
        "refusing to attach to pre-existing",
        "process timestamp mismatch",
        "jobobject unavailable",
        "assignprocesstojobobject failed",
        "read-only host verification unexpectedly modified",
        "parsererror",
        "unexpectedtoken",
        "missingclosing",
        "retrieving the com class factory",
        "cannot load com type",
        "add-type :",
        "syntax error",
    ];
    if forbidden_infra_markers.iter().any(|m| lower.contains(m)) {
        return false;
    }

    if lower.starts_with("host verify (ket.application snapshot) timed out after 20s during password open for ") {
        let stderr_part = lower
            .split_once("\nstderr:\n")
            .map(|(_, s)| s)
            .unwrap_or("");
        let timeout_stderr_error_markers = [
            "categoryinfo",
            "fullyqualifiederrorid",
            "exception",
            "is not recognized",
            "parsererror",
            "error:",
        ];
        return !timeout_stderr_error_markers
            .iter()
            .any(|m| stderr_part.contains(m));
    }

    if lower.contains("host verify (ket.application snapshot) failed for") {
        let has_open_ctx = lower.contains("workbooks.open")
            || lower.contains("exception calling \"open\"")
            || lower.contains("open(");
        // Match explicit password-rejection diagnostics only; never match bare "password"
        // because PowerShell echoes `$Password` from the source line even for unrelated errors.
        let explicit_pw_rejection_markers = [
            "password you supplied is not correct",
            "password is not correct",
            "password is incorrect",
            "incorrect password",
            "invalid password",
            "wrong password",
            "password is too long",
            "password length",
            "password cannot exceed",
            "longer than 15",
            "15 characters",
            "密码不正确",
            "密码错误",
            "密码无效",
            "密码过长",
            "密码长度",
            "口令不正确",
            "口令错误",
            "口令过长",
            "口令长度",
        ];
        if has_open_ctx
            && explicit_pw_rejection_markers
                .iter()
                .any(|m| lower.contains(m))
        {
            return true;
        }
    }

    false
}

pub(super) fn assert_host_clean_open(snap: &serde_json::Value, prov: &str, ctx: &str) {
    assert_eq!(
        snap["provider"].as_str(),
        Some(prov),
        "{prov} {ctx}: snapshot provider mismatch: {}",
        snap["provider"]
    );
    let version = snap["version"].as_str().map(str::trim).unwrap_or("");
    let major = parse_host_version_major(version).unwrap_or_else(|| {
        panic!("{prov} {ctx}: expected non-empty numeric host version, got {version:?}")
    });
    match prov {
        "Excel.Application" => assert!(
            major >= 15,
            "{prov} {ctx}: expected Excel major version >= 15 (e.g. 16.0), got {version:?}"
        ),
        "KET.Application" => assert!(
            major >= 11,
            "{prov} {ctx}: expected WPS major version >= 11 (e.g. 12.0), got {version:?}"
        ),
        other => panic!("unexpected host provider `{other}` in {ctx}"),
    }

    let known = snap["repairModeKnown"].as_bool()
        .unwrap_or_else(|| panic!("{prov} {ctx}: missing repairModeKnown"));
    if prov == "Excel.Application" {
        // An unavailable COM property is not proof of a clean open. Require
        // explicit xlNormalLoad in that case. Neither repair nor extraction is allowed.
        if !known || !snap["excelCorruptLoad"].is_null() {
            assert_eq!(snap["excelCorruptLoad"].as_i64(), Some(0),
                "{prov} {ctx}: no evidence of xlNormalLoad");
        }
    }
    if known {
        assert_eq!(
            snap["repairMode"].as_bool(),
            Some(false),
            "{prov} {ctx}: repairMode != false"
        );
    } else {
        assert!(
            snap["repairMode"].is_null(),
            "{prov} {ctx}: repairModeKnown=false must report null repairMode, got {}",
            snap["repairMode"]
        );
    }
}

fn m4_02_evidence(snap: &serde_json::Value, provider: &str, sheet: &str) -> Result<String, String> {
    assert_host_clean_open(snap, provider, "M4-02");
    let s0 = sheet_by_name(snap, sheet);
    let cells = &s0["probes"];
    if !cells["A1"]["value"].as_f64().is_some_and(|n| (n - 43.0).abs() < 1e-6)
        || cells["A2"]["value"].as_str() != Some("日本")
        || cells["B3"]["dvType"].as_i64() != Some(3)
        || s0["cfCount"].as_u64().unwrap_or(0) < 1
    {
        return Err(format!("{provider} M4-02 content, validation or conditional format mismatch: {s0}"));
    }
    // Rich text can have a null aggregate Font.Underline. Check both runs.
    let lines = &cells["A2"]["fontUnderlineByCharacter"];
    if lines != &serde_json::json!([-4142, -4119]) {
        return Err(format!("{provider} M4-02 A2 expected none then double underline, got {lines}"));
    }
    Ok(snap["version"].as_str().unwrap().trim().to_owned())
}

#[test]
fn m4_02_requires_character_underline_and_measured_host_version() {
    use serde_json::json;
    let excel = "Excel.Application";
    let wps = "KET.Application";
    let mut snap = json!({
        "provider": excel, "version":"15.0", "repairModeKnown":true,
        "repairMode":false,"excelCorruptLoad":0, "sheetCount":1,
        "sheets":[{"name":"Sheet1","cfCount":1,"probes":{
            "A1":{"value":43}, "A2":{"value":"日本","fontUnderlineActive":true,
              "fontUnderlineByCharacter":[-4142, -4119]}, "B3":{"dvType":3}
        }}]
    });
    assert_host_clean_open(&snap, excel, "M4-02");
    assert_eq!(m4_02_evidence(&snap, excel, "Sheet1").unwrap(), "15.0");
    // Keep the whole-cell flag true in every case. Neither single underline
    // nor transposed runs may pass on the strength of the aggregate flag.
    for bad in [
        json!(null), json!([]), json!([-4142]), json!([-4142, null]),
        json!([-4142, 2]), json!([-4119, -4142]), json!([-4142, -4142]),
    ] {
        let mut changed = snap.clone();
        changed["sheets"][0]["probes"]["A2"]["fontUnderlineByCharacter"] = bad;
        assert!(m4_02_evidence(&changed, excel, "Sheet1").is_err());
    }
    snap["version"] = json!("16.0");
    assert_eq!(m4_02_evidence(&snap, excel, "Sheet1").unwrap(), "16.0");
    snap["provider"] = json!(wps);
    snap["version"] = json!("11.0");
    assert_host_clean_open(&snap, wps, "M4-02");
    assert_eq!(m4_02_evidence(&snap, wps, "Sheet1").unwrap(), "11.0");
    // Both live hosts use xlUnderlineStyleNone and xlUnderlineStyleDouble.
    snap["sheets"][0]["probes"]["A2"]["fontUnderlineByCharacter"] = json!(null);
    assert!(m4_02_evidence(&snap, wps, "Sheet1").is_err());
}

/// Live Desktop Release Gate (Pure CELLAN — Office COM DISABLED) verified in BOTH
/// WPS 12.0 (`KET.Application`, PRIMARY) and Excel 16.0 (`Excel.Application`, AUXILIARY).
// A healthy open (RepairMode=false) does not prove that the host decoded
// NAME tokens. Check results after a forced recalc in both independent engines.
fn verify_same_sheet_names(dir: &Path) {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "First".into();
    wb.sheets.push(Sheet::new("Second"));
    for (sheet, base) in wb.sheets.iter_mut().zip([100.0, 300.0]) {
        sheet.set(0, 0, num(base));
        sheet.set(1, 0, num(5.0));
        sheet.set(0, 1, fml("=TotalBase*2"));
        sheet.set(0, 2, fml("=SUM(TotalArea)"));
        sheet.set(0, 3, fml("=TotalRel*2"));
        sheet.set(0, 4, fml("=TotalMixed"));
        sheet.set(0, 5, fml("=ExplicitBase*2"));
        sheet.set(0, 6, fml("=ExplicitRel*2"));
        sheet.set(0, 7, fml("=LocalTotal"));
    }
    for (name, expr) in [
        ("TotalBase", "$A$1"), ("TotalArea", "$A$1:$A$2"),
        ("TotalRel", "A1"), ("TotalMixed", "SUM($A1:A$2)"),
        ("ExplicitBase", "First!$A$1"), ("ExplicitRel", "First!A1"),
    ] {
        wb.names.push((name.into(), None, expr.into()));
    }
    for si in 0..2 {
        wb.names.push(("LocalTotal".into(), Some(si), "SUM(A1:A2)".into()));
    }
    let path = dir.join("same_sheet_names.xls");
    xls_write::write(&path, &wb).unwrap();
    let probes = r#"{"First":["B1","C1","D1","E1","F1","G1","H1"],"Second":["B1","C1","D1","E1","F1","G1","H1"]}"#;
    for provider in ["Excel.Application", "KET.Application"] {
        let snap = must_host_verify(&path, provider, "Snapshot", &["-ProbeCellsJson", probes]);
        assert_host_clean_open(&snap, provider, "same-sheet names");
        for (sheet, base) in [("First", 100.0), ("Second", 300.0)] {
            let cells = &sheet_by_name(&snap, sheet)["probes"];
            for (addr, expected) in [
                ("B1", base * 2.0), ("C1", base + 5.0), ("D1", base * 2.0),
                ("E1", base + 5.0), ("F1", 200.0),
                ("G1", 200.0), ("H1", base + 5.0),
            ] {
                assert!(
                    cells[addr]["formula"].as_str().is_some_and(|f| f.starts_with('=')),
                    "{provider} {sheet}!{addr} lost its formula: {}", cells[addr]
                );
                assert_eq!(cells[addr]["value"].as_f64(), Some(expected),
                    "{provider} {sheet}!{addr} = {}. Names: {}", cells[addr], snap["names"]);
            }
        }
    }
}

#[test]
#[ignore = "requires desktop Excel and WPS"]
fn live_same_sheet_name_recalculation() {
    verify_same_sheet_names(tempfile::tempdir().unwrap().path());
}

#[test]
#[ignore = "requires local desktop WPS 12.0 (KET.Application) and Excel 16.0 (Excel.Application)"]
fn m4_live_wps_and_excel_release_matrix() {
    assert!(!office_compat::enabled(), "pure-CELLAN live gate must have Office COM disabled");
    let dir = tempfile::tempdir().unwrap();
    let mut rows: Vec<LedgerRow> = Vec::new();
    let providers = ["KET.Application", "Excel.Application"];

    verify_same_sheet_names(dir.path());

    // --- M4-01: real_excel.xls (Plain BIFF8 + 2x saves + WPS ReeditResave -> CELLAN 2nd cycle) ---
    {
        let p = dir.path().join("m4_01_real_excel.xls");
        std::fs::copy(fixture("real_excel.xls"), &p).unwrap();
        let (mut wb, _) = xlsx::load_diag(&p).unwrap();
        let sh0_name = wb.sheets[0].name.clone();
        wb.sheets[0].set(12, 0, txt("M4纯Rust新增变长中文"));
        wb.sheets[0].set(12, 1, num(1234.56789));
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        wb.sheets[0].set(12, 1, num(5432.125));
        let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r2.apply_to(&mut wb);

        let probes = format!(r#"{{"{sh0_name}":["A13","B13"]}}"#);
        for prov in providers {
            let snap = must_host_verify(&p, prov, "Snapshot", &["-ProbeCellsJson", &probes]);
            assert_host_clean_open(&snap, prov, "M4-01");
            let s0 = sheet_by_name(&snap, &sh0_name);
            assert_eq!(s0["probes"]["A13"]["value"].as_str(), Some("M4纯Rust新增变长中文"));
            assert!((s0["probes"]["B13"]["value"].as_f64().unwrap() - 5432.125).abs() < 1e-6);
        }
        // External WPS ReeditResave -> CELLAN reopen -> 2nd-cycle CELLAN edit & save -> WPS+Excel verify
        let wps_out = dir.path().join("m4_01_wps_resaved.xls");
        let resave_snap = must_host_verify(
            &p,
            "KET.Application",
            "ReeditResave",
            &[
                "-ExternalEditSheet", &sh0_name,
                "-ExternalEditCell", "B13",
                "-ExternalEditValue", "7777.5",
                "-OutPath", wps_out.to_str().unwrap(),
            ],
        );
        assert_host_clean_open(&resave_snap, "KET.Application", "M4-01 ReeditResave");
        let (mut wb2, _) = xlsx::load_diag(&wps_out).unwrap();
        assert_eq!(wb2.sheets[0].value(12, 1), Value::Number(7777.5));
        wb2.sheets[0].set(12, 1, num(8888.25));
        let r3 = xlsx::save_atomic_with_receipt(&wps_out, &wb2).unwrap();
        r3.apply_to(&mut wb2);
        for prov in providers {
            let snap = must_host_verify(&wps_out, prov, "Snapshot", &["-ProbeCellsJson", &probes]);
            assert_host_clean_open(&snap, prov, "M4-01 resave");
            let s0 = sheet_by_name(&snap, &sh0_name);
            assert!((s0["probes"]["B13"]["value"].as_f64().unwrap() - 8888.25).abs() < 1e-6);
        }
        rows.push(LedgerRow {
            id: "M4-01".into(),
            category: "plain".into(),
            fixture: "real_excel.xls".into(),
            scenario: "2x pure-CELLAN varlen/numeric saves + WPS ReeditResave -> CELLAN 2nd-cycle save".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "WPS+CELLAN".into(),
            notes: "Clean opens across 2 saves + WPS resave + CELLAN 2nd-cycle save".into(),
        });
    }

    // --- M4-02: gb2312-double-underline-validation-cf.xls (GB2312 + DV + CF + InsertRows) ---
    {
        let p = dir.path().join("m4_02_gb2312_dv_cf.xls");
        std::fs::copy(fixture("office-compat/gb2312-double-underline-validation-cf.xls"), &p).unwrap();
        let (mut wb, _) = xlsx::load_diag(&p).unwrap();
        let sh0_name = wb.sheets[0].name.clone();
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 1 });
        wb.sheets[0].set(0, 0, num(43.0));
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        let probes = format!(r#"{{"{sh0_name}":["A1","A2","B3"]}}"#);
        let [wps, excel] = providers.map(|prov| {
            let snap = must_host_verify(
                &p, prov, "Snapshot", &["-ProbeCellsJson", &probes, "-UnderlineProbe", "A2"],
            );
            let version = m4_02_evidence(&snap, prov, &sh0_name).unwrap();
            eprintln!("{prov} {version} M4-02 A2 character underline [-4142, -4119], DV + CF intact");
            version
        });
        rows.push(LedgerRow {
            id: "M4-02".into(),
            category: "gb2312".into(),
            fixture: "gb2312-double-underline-validation-cf.xls".into(),
            scenario: "GB2312 rich text + DV + CF + InsertRows pure-CELLAN save".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "NA".into(),
            notes: format!("GB2312 second character double underline + DV + CF verified in WPS {wps} & Excel {excel}"),
        });
    }

    // --- M4-03: metadata.xls (Chart + AutoFilter + CF + DV + Note + HLink + Freeze) ---
    {
        let p = dir.path().join("m4_03_metadata.xls");
        std::fs::copy(fixture("office-compat/metadata.xls"), &p).unwrap();
        let (mut wb, _) = xlsx::load_diag(&p).unwrap();
        let sh0_name = wb.sheets[0].name.clone();
        wb.sheets[0].set(0, 0, txt("M4图表筛选批注保真"));
        wb.sheets[0].set(10, 2, num(321.5));
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        wb.sheets[0].set(10, 2, txt("二次保存文本"));
        let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r2.apply_to(&mut wb);

        let probes = format!(r#"{{"{sh0_name}":["A1","B2","C11"]}}"#);
        for prov in providers {
            let snap = must_host_verify(&p, prov, "Snapshot", &["-ProbeCellsJson", &probes]);
            assert_host_clean_open(&snap, prov, "M4-03");
            let s0 = sheet_by_name(&snap, &sh0_name);
            assert_eq!(s0["probes"]["A1"]["value"].as_str(), Some("M4图表筛选批注保真"));
            assert_eq!(s0["probes"]["C11"]["value"].as_str(), Some("二次保存文本"));
            assert_eq!(
                s0["probes"]["B2"]["dvType"].as_i64(),
                Some(3),
                "{prov} M4-03 lost DV on B2: {}",
                s0["probes"]["B2"]
            );
            assert_eq!(s0["chartsCount"].as_u64(), Some(1));
            assert_eq!(s0["autoFilterMode"].as_bool(), Some(true));
            assert_eq!(s0["commentsCount"].as_u64(), Some(1));
            assert_eq!(s0["hyperlinksCount"].as_u64(), Some(1));
            assert!(s0["cfCount"].as_u64().unwrap_or(0) >= 1);
            assert_eq!(s0["freezePanes"].as_bool(), Some(true));
        }
        let wps_out = dir.path().join("m4_03_wps_resaved.xls");
        let resave_snap = must_host_verify(
            &p,
            "KET.Application",
            "ReeditResave",
            &[
                "-ExternalEditSheet", &sh0_name,
                "-ExternalEditCell", "C11",
                "-ExternalEditValue", "999",
                "-OutPath", wps_out.to_str().unwrap(),
            ],
        );
        assert_host_clean_open(&resave_snap, "KET.Application", "M4-03 ReeditResave");
        let reopened = xlsx::load(&wps_out).unwrap();
        assert_eq!(reopened.sheets[0].value(10, 2), Value::Number(999.0));
        assert!(reopened.sheets[0].filter.is_some());

        rows.push(LedgerRow {
            id: "M4-03".into(),
            category: "chart_af_note".into(),
            fixture: "metadata.xls".into(),
            scenario: "2x pure-CELLAN varlen/type-switch saves + WPS ReeditResave -> CELLAN reopen".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "WPS+CELLAN".into(),
            notes: "Chart + AutoFilter + CF + DV + Note + HLink + Freeze preserved".into(),
        });
    }

    // --- M4-04: features.xls (Table T1 + CF12 ColorScale + DV) ---
    {
        let p = dir.path().join("m4_04_features.xls");
        std::fs::copy(fixture("qa01/formats/features.xls"), &p).unwrap();
        let (mut wb, _) = xlsx::load_diag(&p).unwrap();
        let sh0_name = wb.sheets[0].name.clone();
        assert_eq!(wb.sheets[0].tables.len(), 1);
        assert_eq!(wb.sheets[0].tables[0].name, "T1");
        assert!(wb.sheets[0].cf.unknown_ext, "features.xls must carry CF12 ColorScale");
        let dv_addr = wb.sheets[0]
            .dv
            .first()
            .and_then(|d| d.ranges.first())
            .map(|&(r, c, _, _)| col_to_a1(r, c))
            .expect("features.xls must contain at least one DV range");

        wb.sheets[0].set(1, 1, num(25.0));
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        wb.sheets[0].set(1, 1, num(30.0));
        let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r2.apply_to(&mut wb);

        let probes = format!(r#"{{"{sh0_name}":["B2","{dv_addr}"]}}"#);
        for prov in providers {
            let snap = must_host_verify(&p, prov, "Snapshot", &["-ProbeCellsJson", &probes]);
            assert_host_clean_open(&snap, prov, "M4-04");
            let s0 = sheet_by_name(&snap, &sh0_name);
            assert!((s0["probes"]["B2"]["value"].as_f64().unwrap() - 30.0).abs() < 1e-6);
            assert_eq!(s0["listObjectsCount"].as_u64(), Some(1));
            assert_eq!(
                s0["listObjects"][0]["name"].as_str(),
                Some("T1"),
                "{prov} features.xls lost Table T1 name"
            );
            let cf_rules = s0["cfRules"].as_array().unwrap();
            assert!(
                cf_rules.len() >= 2,
                "{prov} features.xls expected >=2 CF rules (CellIs + CF12 ColorScale), got {cf_rules:?}"
            );
            assert!(
                cf_rules.iter().any(|r| r["type"].as_i64() == Some(3)),
                "{prov} features.xls lost CF12 ColorScale (xlColorScale=3): {cf_rules:?}"
            );
            assert!(
                s0["probes"][&dv_addr]["dvType"].as_i64().is_some_and(|t| t > 0),
                "{prov} features.xls lost DV on {dv_addr}: {}",
                s0["probes"][&dv_addr]
            );
        }
        rows.push(LedgerRow {
            id: "M4-04".into(),
            category: "table_cf12".into(),
            fixture: "features.xls".into(),
            scenario: "2x pure-CELLAN edits preserving Table T1 + CF12 ColorScale + DV".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "NA".into(),
            notes: "Table T1 name, CF12 ColorScale (type=3), and DV verified in WPS & Excel; InsertRows on CF12 guarded in M4-12".into(),
        });
    }

    // --- M4-05: wps_invoice_ledger.xls (Pivot + Chart + Media/PNG + SHRFMLA + P2-1 sparse A100 + P1-1B Save->Undo->Save->Redo->Save + WPS+Excel+CELLAN cycle) ---
    {
        let p = dir.path().join("m4_05_wps_invoice_ledger.xls");
        std::fs::copy(fixture("xls-m0/wps_invoice_ledger.xls"), &p).unwrap();
        let orig_siblings = read_cfb_non_workbook_hashes(&p);
        let probes_orig = r#"{"发票明细":["H43","F43"],"汇总分析":["B9"]}"#;
        let base_snap = must_host_verify(&p, "KET.Application", "Snapshot", &["-ProbeCellsJson", probes_orig]);
        assert_host_clean_open(&base_snap, "KET.Application", "M4-05 baseline");
        let orig_h43 = sheet_by_name(&base_snap, "发票明细")["probes"]["H43"]["value"].as_f64().unwrap();
        let orig_f43 = sheet_by_name(&base_snap, "发票明细")["probes"]["F43"]["value"].as_f64().unwrap();

        let (mut wb, _) = xlsx::load_diag(&p).unwrap();
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 1 });
        wb.sheets[0].set(10, 0, txt("INV-M4-LIVE"));
        wb.sheets[0].set(10, 1, num(45700.0));
        wb.sheets[0].set(10, 2, txt("华东"));
        wb.sheets[0].set(10, 3, num(10.0));
        wb.sheets[0].set(10, 4, num(200.0));
        wb.sheets[0].set(10, 5, fml("=D11*E11"));
        wb.sheets[0].set(10, 6, fml("=VLOOKUP(C11,辅助参数!$A$2:$C$5,3,FALSE)"));
        wb.sheets[0].set(10, 7, fml("=ROUND(F11*(1+G11),2)"));
        wb.sheets[0].set(10, 8, txt("M4实机验证新增明细"));
        // P2-1 sparse A100 on Sheet 2 (辅助参数) -> rwMic=0, rwMac=100, 4 DBCELL blocks (2 empty 4-byte DBCELLs)
        wb.sheets[2].set(99, 0, txt("M41稀疏A100验证"));
        recalc_all_force(&mut wb);
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        wb.sheets[0].set(10, 8, txt("M4连续二次保存备注更新"));
        let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r2.apply_to(&mut wb);
        assert_eq!(read_cfb_non_workbook_hashes(&p), orig_siblings);
        assert_eq!(
            read_sheet_index_bounds(&p, 2),
            Some((0, 100, 4)),
            "辅助参数 sparse A100 INDEX must have rwMic=0, rwMac=100, 4 DBCELL slots"
        );

        let probes_new = r#"{"发票明细":["F11","G11","H11","F44","H44","I44"],"汇总分析":["B9","B36"],"辅助参数":["A100"]}"#;
        for prov in providers {
            let snap = must_host_verify(&p, prov, "Snapshot", &["-ProbeCellsJson", probes_new]);
            assert_host_clean_open(&snap, prov, "M4-05");
            let s0 = sheet_by_name(&snap, "发票明细");
            let s1 = sheet_by_name(&snap, "汇总分析");
            let s2 = sheet_by_name(&snap, "辅助参数");
            assert!((s0["probes"]["F11"]["value"].as_f64().unwrap() - 2000.0).abs() < 1e-4);
            assert!((s0["probes"]["G11"]["value"].as_f64().unwrap() - 0.13).abs() < 1e-6);
            assert!((s0["probes"]["H11"]["value"].as_f64().unwrap() - 2260.0).abs() < 1e-4);
            assert!((s0["probes"]["H44"]["value"].as_f64().unwrap() - (orig_h43 + 2260.0)).abs() < 1e-2);
            assert!((s1["probes"]["B9"]["value"].as_f64().unwrap() - (orig_f43 + 2000.0)).abs() < 1e-2);
            assert_eq!(s2["probes"]["A100"]["value"].as_str(), Some("M41稀疏A100验证"));
            assert_eq!(s0["commentsCount"].as_u64(), Some(2));
            assert_eq!(s0["hyperlinksCount"].as_u64(), Some(2));
            assert!(
                s0["shapesCount"].as_u64().unwrap_or(0) >= 2,
                "{prov} expected >=2 shapes (picture + shape), got {}",
                s0["shapesCount"]
            );
            let h_breaks = s0["pageSetup"]["hPageBreakRows"].as_array().unwrap();
            if !h_breaks.is_empty() {
                assert!(
                    h_breaks.iter().any(|r| r.as_i64() == Some(26)),
                    "{prov} expected shifted HPageBreak at row 26, got {h_breaks:?}"
                );
            }
            assert!(s0["mergedAreas"].as_array().unwrap().iter().any(|m| m.as_str() == Some("A44:C44")));
            assert_eq!(s1["chartsCount"].as_u64(), Some(1));
            assert!(!s1["charts"][0]["seriesFormulas"].as_array().unwrap().is_empty());
            assert_eq!(s1["pivotTablesCount"].as_u64(), Some(1));
            assert_eq!(s1["pivots"][0]["refreshed"].as_bool(), Some(true));
            assert_eq!(s1["pivots"][0]["refresh"]["returned"].as_bool(), Some(true));
            assert_eq!(snap["recalculation"].as_str(), Some("CalculateFull"));
            let pt_src = s1["pivots"][0]["sourceData"].as_str().unwrap_or("");
            assert!(pt_src.contains("43"), "{prov} expected Pivot sourceData row 43, got {pt_src}");
            let pt_vals = s1["pivots"][0]["dataAfter"].as_array().unwrap();
            assert!(
                pt_vals.iter().filter_map(|v| v.as_f64()).any(|v| (v - (orig_f43 + 2000.0)).abs() < 1e-2),
                "{prov} Pivot RefreshTable missing updated total {}: {pt_vals:?}",
                orig_f43 + 2000.0
            );
        }

        // Leg 1: External WPS ReeditResave (E11: 200 -> 300) -> CELLAN reopen -> 2nd-cycle CELLAN save (300 -> 400) -> WPS 12.0 verify.
        // Note: WPS 12.0 RefreshTable() + SaveAs(56) on a PivotTable .xls is a known WPS->Excel host quirk
        // (reproduced even on untouched wps_invoice_ledger.xls), so the WPS-resaved pivot leg is verified in WPS 12.0.
        let wps_out = dir.path().join("m4_05_wps_resaved.xls");
        let wps_resave_snap = must_host_verify(
            &p,
            "KET.Application",
            "ReeditResave",
            &[
                "-ExternalEditSheet", "发票明细",
                "-ExternalEditCell", "E11",
                "-ExternalEditValue", "300",
                "-OutPath", wps_out.to_str().unwrap(),
            ],
        );
        assert_host_clean_open(&wps_resave_snap, "KET.Application", "M4-05 WPS ReeditResave");
        let (mut wb2, _) = xlsx::load_diag(&wps_out).unwrap();
        assert_eq!(wb2.sheets[0].value(10, 4), Value::Number(300.0));
        wb2.sheets[0].set(10, 4, num(400.0));
        let r3 = xlsx::save_atomic_with_receipt(&wps_out, &wb2).unwrap();
        r3.apply_to(&mut wb2);
        {
            let snap = must_host_verify(&wps_out, "KET.Application", "Snapshot", &["-ProbeCellsJson", probes_new]);
            assert_host_clean_open(&snap, "KET.Application", "M4-05 WPS resave");
            let s0 = sheet_by_name(&snap, "发票明细");
            assert!((s0["probes"]["F11"]["value"].as_f64().unwrap() - 4000.0).abs() < 1e-4);
            assert!((s0["probes"]["H44"]["value"].as_f64().unwrap() - (orig_h43 + 4520.0)).abs() < 1e-2);
        }

        // Leg 2: External Excel 16.0 ReeditResave starting from CELLAN's pure-Rust saved `&p` (E11: 200 -> 500)
        // -> CELLAN reopen -> 2nd-cycle CELLAN save (500 -> 600) -> verify in BOTH WPS 12.0 & Excel 16.0!
        let xl_out = dir.path().join("m4_05_excel_resaved.xls");
        let xl_resave_snap = must_host_verify(
            &p,
            "Excel.Application",
            "ReeditResave",
            &[
                "-ExternalEditSheet", "发票明细",
                "-ExternalEditCell", "E11",
                "-ExternalEditValue", "500",
                "-OutPath", xl_out.to_str().unwrap(),
            ],
        );
        assert_host_clean_open(&xl_resave_snap, "Excel.Application", "M4-05 Excel ReeditResave");
        let (mut wb3, _) = xlsx::load_diag(&xl_out).unwrap();
        assert_eq!(wb3.sheets[0].value(10, 4), Value::Number(500.0));
        wb3.sheets[0].set(10, 4, num(600.0));
        let r4 = xlsx::save_atomic_with_receipt(&xl_out, &wb3).unwrap();
        r4.apply_to(&mut wb3);
        for prov in providers {
            let snap = must_host_verify(&xl_out, prov, "Snapshot", &["-ProbeCellsJson", probes_new]);
            assert_host_clean_open(&snap, prov, "M4-05 Excel resave");
            let s0 = sheet_by_name(&snap, "发票明细");
            assert!((s0["probes"]["F11"]["value"].as_f64().unwrap() - 6000.0).abs() < 1e-4);
            assert!((s0["probes"]["H44"]["value"].as_f64().unwrap() - (orig_h43 + 6780.0)).abs() < 1e-2);
        }

        // Leg 3 (P1-1B): InsertRows -> Save #1 -> Undo -> Save #2 -> Redo -> Save #3 live host roundtrip!
        let p_undo = dir.path().join("m4_05_undo_redo.xls");
        std::fs::copy(fixture("xls-m0/wps_invoice_ledger.xls"), &p_undo).unwrap();
        let (mut wbu, _) = xlsx::load_diag(&p_undo).unwrap();
        let mut stack = sheetcore::undo::UndoStack::default();
        let op = Structural::InsertRows { at: 10, n: 1 };
        let snap_before = sheetcore::undo::snapshot_structure(&wbu, 0, &op);
        apply_structural_wb(&mut wbu, 0, &op);
        let snap_after = snap_before.capture_after(&wbu);
        stack.push_structure("插入行", snap_before, snap_after, (0, 10, 0));
        recalc_all_force(&mut wbu);
        let ru1 = xlsx::save_atomic_with_receipt(&p_undo, &wbu).unwrap();
        ru1.apply_to(&mut wbu);
        assert!(stack.undo_workbook(&mut wbu, |_, _, _, _| true).is_some());
        recalc_all_force(&mut wbu);
        let ru2 = xlsx::save_atomic_with_receipt(&p_undo, &wbu).unwrap();
        ru2.apply_to(&mut wbu);
        for prov in providers {
            let snap = must_host_verify(&p_undo, prov, "Snapshot", &["-ProbeCellsJson", probes_orig]);
            assert_host_clean_open(&snap, prov, "M4-05 P1-1B Undo->Save2");
            let s0 = sheet_by_name(&snap, "发票明细");
            assert!((s0["probes"]["H43"]["value"].as_f64().unwrap() - orig_h43).abs() < 1e-2);
        }
        assert!(stack.redo_workbook(&mut wbu, |_, _, _, _| true).is_some());
        recalc_all_force(&mut wbu);
        let ru3 = xlsx::save_atomic_with_receipt(&p_undo, &wbu).unwrap();
        ru3.apply_to(&mut wbu);
        let probes_redo = r#"{"发票明细":["H44"]}"#;
        for prov in providers {
            let snap = must_host_verify(&p_undo, prov, "Snapshot", &["-ProbeCellsJson", probes_redo]);
            assert_host_clean_open(&snap, prov, "M4-05 P1-1B Redo->Save3");
            let s0 = sheet_by_name(&snap, "发票明细");
            assert!((s0["probes"]["H44"]["value"].as_f64().unwrap() - orig_h43).abs() < 1e-2);
        }

        rows.push(LedgerRow {
            id: "M4-05".into(),
            category: "pivot_media_shrfmla".into(),
            fixture: "wps_invoice_ledger.xls".into(),
            scenario: "InsertRows+VLOOKUP/ROUND + sparse A100 + Save/Undo/Save/Redo/Save + Pivot RefreshTable + WPS & Excel ReeditResave".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "WPS+EXCEL+CELLAN".into(),
            notes: "DCONREF R4C1:R43C8 Pivot RefreshTable +2000 exact; sparse 辅助参数!A100 INDEX(4 DBCELLs) & Undo/Redo post-save verified in WPS & Excel; /ETExtData & /_SX_DB_CUR/0001 byte-identical".into(),
        });
    }

    // --- M4-06: wps_recon_attendance.xls (SST 8224+CONT + AF + CF + DV + Protect + Table + P1-2 E5 XF64 + WPS+CELLAN cycle) ---
    {
        let p = dir.path().join("m4_06_wps_recon_attendance.xls");
        std::fs::copy(fixture("xls-m0/wps_recon_attendance.xls"), &p).unwrap();
        let orig_siblings = read_cfb_non_workbook_hashes(&p);
        let (mut wb, _) = xlsx::load_diag(&p).unwrap();
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 2 });
        wb.sheets[0].set(10, 0, txt("DZ-M4-LIVE"));
        wb.sheets[0].set(10, 4, num(6000.0));
        apply_structural_wb(&mut wb, 3, &Structural::InsertRows { at: 4, n: 1 });
        wb.sheets[3].set(4, 0, txt("HT-M4-LIVE"));
        wb.sheets[3].set(4, 2, num(600.0));
        wb.sheets[3].set(4, 3, num(120.0));
        recalc_all_force(&mut wb);
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r1.apply_to(&mut wb);
        wb.sheets[0].set(10, 7, txt("M4跨CONTINUE长备注二次保存"));
        let r2 = xlsx::save_atomic_with_receipt(&p, &wb).unwrap();
        r2.apply_to(&mut wb);
        assert_eq!(read_cfb_non_workbook_hashes(&p), orig_siblings);

        let probes = r#"{"对账单":["E25","C24"],"合同超级表":["E5","E10"]}"#;
        for prov in providers {
            let snap = must_host_verify(&p, prov, "Snapshot", &["-ProbeCellsJson", probes]);
            assert_host_clean_open(&snap, prov, "M4-06");
            let s0 = sheet_by_name(&snap, "对账单");
            let s1 = sheet_by_name(&snap, "考勤表");
            let s3 = sheet_by_name(&snap, "合同超级表");
            assert_eq!(s0["probes"]["E25"]["formula"].as_str(), Some("=SUBTOTAL(9,E5:E24)"));
            assert_eq!(s0["autoFilterMode"].as_bool(), Some(true));
            assert_eq!(s0["cfCount"].as_u64(), Some(3));
            assert_eq!(s0["probes"]["C24"]["dvType"].as_i64(), Some(3));
            assert_eq!(s1["protectContents"].as_bool(), Some(true));
            assert_eq!(s3["listObjectsCount"].as_u64(), Some(1));
            assert_eq!(s3["listObjects"][0]["range"].as_str(), Some("A1:E10"));
            assert!((s3["probes"]["E5"]["value"].as_f64().unwrap() - 480.0).abs() < 1e-4);
            let e5_nf = s3["probes"]["E5"]["numberFormat"].as_str().unwrap_or("");
            assert!(
                e5_nf.contains("#,##0.00"),
                "{prov} 合同超级表!E5 lost currency format (expected #,##0.00): got {e5_nf:?}"
            );
        }

        // WPS ReeditResave (合同超级表!C5: 600 -> 700) -> CELLAN reopen -> 2nd-cycle CELLAN save (700 -> 800) -> WPS+Excel verify
        let wps_out = dir.path().join("m4_06_wps_resaved.xls");
        let resave_snap = must_host_verify(
            &p,
            "KET.Application",
            "ReeditResave",
            &[
                "-ExternalEditSheet", "合同超级表",
                "-ExternalEditCell", "C5",
                "-ExternalEditValue", "700",
                "-OutPath", wps_out.to_str().unwrap(),
            ],
        );
        assert_host_clean_open(&resave_snap, "KET.Application", "M4-06 ReeditResave");
        let (mut wb2, _) = xlsx::load_diag(&wps_out).unwrap();
        assert_eq!(wb2.sheets[3].value(4, 2), Value::Number(700.0));
        wb2.sheets[3].set(4, 2, num(800.0));
        let r3 = xlsx::save_atomic_with_receipt(&wps_out, &wb2).unwrap();
        r3.apply_to(&mut wb2);
        for prov in providers {
            let snap = must_host_verify(&wps_out, prov, "Snapshot", &["-ProbeCellsJson", probes]);
            assert_host_clean_open(&snap, prov, "M4-06 resave");
            let s3 = sheet_by_name(&snap, "合同超级表");
            assert!((s3["probes"]["E5"]["value"].as_f64().unwrap() - 680.0).abs() < 1e-4);
            assert_eq!(s3["listObjects"][0]["range"].as_str(), Some("A1:E10"));
            let e5_nf = s3["probes"]["E5"]["numberFormat"].as_str().unwrap_or("");
            assert!(
                e5_nf.contains("#,##0.00"),
                "{prov} 合同超级表!E5 lost currency format after resave: got {e5_nf:?}"
            );
        }

        rows.push(LedgerRow {
            id: "M4-06".into(),
            category: "sst_protect_table".into(),
            fixture: "wps_recon_attendance.xls".into(),
            scenario: "Multi-sheet InsertRows (AF/CF/DV/Table) + E5 currency XF64 + 2x saves + WPS ReeditResave + CELLAN 2nd cycle".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "WPS+CELLAN".into(),
            notes: "SUBTOTAL/CF=3/DV/Protect/Table A1:E10 & E5 ¥#,##0.00 currency format verified in WPS & Excel; /ETExtData & /MsoDataStore byte-identical".into(),
        });
    }

    // --- M4-07: Isolated VBA Macro .xls (genuine real_macro.xlsm -> .xls via WPS, then pure-CELLAN 2x saves) ---
    {
        let vba_xls = dir.path().join("m4_07_real_vba.xls");
        let init_resave_snap = must_host_verify(
            &macro_xlsm_path(),
            "KET.Application",
            "ReeditResave",
            &["-SaveFormat", "56", "-OutPath", vba_xls.to_str().unwrap()],
        );
        assert_host_clean_open(&init_resave_snap, "KET.Application", "M4-07 xlsm->xls ReeditResave");
        let orig_vba = read_cfb_streams_under(&vba_xls, "/_VBA_PROJECT_CUR");
        assert!(orig_vba.len() >= 4, "expected genuine /_VBA_PROJECT_CUR streams");

        let (mut wb, _) = xlsx::load_diag(&vba_xls).unwrap();
        assert!(wb.has_vba && wb.biff8_source.is_some());
        let sh0_name = wb.sheets[0].name.clone();
        wb.sheets[0].set(1, 0, num(123.45));
        wb.sheets[0].set(5, 0, txt("M4纯Rust修改VBA宏工作簿变长文本"));
        let r1 = xlsx::save_atomic_with_receipt(&vba_xls, &wb).unwrap();
        r1.apply_to(&mut wb);
        wb.sheets[0].set(1, 0, num(678.9));
        let r2 = xlsx::save_atomic_with_receipt(&vba_xls, &wb).unwrap();
        r2.apply_to(&mut wb);

        assert_eq!(
            read_cfb_streams_under(&vba_xls, "/_VBA_PROJECT_CUR"),
            orig_vba,
            "/_VBA_PROJECT_CUR streams must stay byte-for-byte identical"
        );
        let probes = format!(r#"{{"{sh0_name}":["A2","A6"]}}"#);
        for prov in providers {
            let snap = must_host_verify(&vba_xls, prov, "Snapshot", &["-ProbeCellsJson", &probes]);
            assert_host_clean_open(&snap, prov, "M4-07 VBA");
            if prov == "Excel.Application" {
                assert_eq!(snap["hasVBProject"].as_bool(), Some(true), "{prov} lost VBProject");
            }
            let s0 = sheet_by_name(&snap, &sh0_name);
            assert!((s0["probes"]["A2"]["value"].as_f64().unwrap() - 678.9).abs() < 1e-4);
            assert_eq!(s0["probes"]["A6"]["value"].as_str(), Some("M4纯Rust修改VBA宏工作簿变长文本"));
        }

        let wps_out = dir.path().join("m4_07_vba_wps_resaved.xls");
        let resave_snap = must_host_verify(
            &vba_xls,
            "KET.Application",
            "ReeditResave",
            &[
                "-ExternalEditSheet", &sh0_name,
                "-ExternalEditCell", "A2",
                "-ExternalEditValue", "999.5",
                "-OutPath", wps_out.to_str().unwrap(),
            ],
        );
        assert_host_clean_open(&resave_snap, "KET.Application", "M4-07 ReeditResave");
        let (re_vba, _) = xlsx::load_diag(&wps_out).unwrap();
        assert!(re_vba.has_vba);
        assert_eq!(re_vba.sheets[0].value(1, 0), Value::Number(999.5));

        rows.push(LedgerRow {
            id: "M4-07".into(),
            category: "vba_macro".into(),
            fixture: "real_macro.xlsm->.xls".into(),
            scenario: "Isolated VBA .xls: 2x pure-CELLAN varlen/numeric saves + WPS ReeditResave -> CELLAN reopen".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "WPS+CELLAN".into(),
            notes: "hasVBProject=true in Excel; clean opens in WPS & Excel; every /_VBA_PROJECT_CUR/* stream byte-identical".into(),
        });
    }

    // --- M4-08: Native xls_write M2+M3 Structural Workbook (incl. P1-4 3-rule + 4-rule CF split) ---
    {
        let p = dir.path().join("m4_08_native_m2_m3.xls");
        let wb = build_native_m2_m3_structural_workbook();
        xls_write::write(&p, &wb).unwrap();
        assert_eq!(
            collect_all_condfmt_ccfs(&p),
            vec![3, 3, 1],
            "native xls_write must chunk 4-rule CF into CONDFMT(ccf=3)+CONDFMT(ccf=1)"
        );
        let probes = r#"{"发票明细":["E7","F7"],"税率表":["B5","B6"],"合同表":["B5"]}"#;
        for prov in providers {
            let snap = must_host_verify(&p, prov, "Snapshot", &["-ProbeCellsJson", probes]);
            assert_host_clean_open(&snap, prov, "M4-08");
            let s0 = sheet_by_name(&snap, "发票明细");
            let s1 = sheet_by_name(&snap, "税率表");
            let s2 = sheet_by_name(&snap, "合同表");
            assert!((s0["probes"]["E7"]["value"].as_f64().unwrap() - 2300.0).abs() < 1e-4);
            assert!((s1["probes"]["B5"]["value"].as_f64().unwrap() - 0.19).abs() < 1e-6);
            assert!((s1["probes"]["B6"]["value"].as_f64().unwrap() - 0.19).abs() < 1e-6);
            assert_eq!(s0["autoFilterMode"].as_bool(), Some(true));
            assert_eq!(s0["cfCount"].as_u64(), Some(3));
            assert_eq!(s1["cfCount"].as_u64(), Some(4), "{prov} expected 4-rule split CF on 税率表");
            assert_eq!(s0["commentsCount"].as_u64(), Some(1));
            assert_eq!(s0["hyperlinksCount"].as_u64(), Some(1));
            assert_eq!(s0["freezePanes"].as_bool(), Some(true));
            assert_eq!(s2["listObjectsCount"].as_u64(), Some(1));
            assert_eq!(s2["listObjects"][0]["showTotals"].as_bool(), Some(true));
            assert!((s2["probes"]["B5"]["value"].as_f64().unwrap() - 6000.0).abs() < 1e-4);
        }
        let wps_out = dir.path().join("m4_08_wps_resaved.xls");
        let resave_snap = must_host_verify(
            &p,
            "KET.Application",
            "ReeditResave",
            &[
                "-ExternalEditSheet", "合同表",
                "-ExternalEditCell", "B3",
                "-ExternalEditValue", "4000",
                "-OutPath", wps_out.to_str().unwrap(),
            ],
        );
        assert_host_clean_open(&resave_snap, "KET.Application", "M4-08 ReeditResave");
        let re = xlsx::load(&wps_out).unwrap();
        assert!(re.sheets[2].tables[0].totals_row);
        assert_eq!(re.sheets[2].value(4, 1), Value::Number(7000.0));

        rows.push(LedgerRow {
            id: "M4-08".into(),
            category: "native_xls_write".into(),
            fixture: "native_m2_m3_structural.xls".into(),
            scenario: "Native xls_write Insert/Delete Rows+Cols + M2 objects + Table totals + sheet-scoped NAMEs + WPS resave".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "WPS+CELLAN".into(),
            notes: "All M2 objects, 3-rule + 4-rule split CF (CONDFMT ccf<=3), Table totalsRow, and 3D sheet-scoped NAMEs verified in WPS & Excel".into(),
        });
    }

    // --- M4-09a & M4-09b: Encrypted .xls (RC4 / XOR / 15-char Unicode upgrade / >15-char Excel boundary) ---
    {
        // Standard RC4 (real.xls), Legacy XOR (xor.xls), and 15-char Unicode XOR -> CryptoAPI RC4 upgrade
        let p_real = fixture("office-compat/real.xls");
        let p_xor = fixture("office-compat/xor.xls");
        let p_rc4 = dir.path().join("m4_09_unicode_rc4.xls");
        let mut wb = xlsx::load_with_password(&p_xor, "123456789012345").unwrap();
        let sh0_name = wb.sheets[0].name.clone();
        wb.sheets[0].set(0, 0, txt("加密明细"));
        wb.sheets[0].set(0, 1, num(8888.5));
        let pw15 = "中文密码升级CryptoAPI"; // 15 chars -> fits both WPS 12.0 & Excel 16.0!
        wb.encryption = Some(EncryptionSettings::new(pw15));
        xlsx::save_atomic(&p_rc4, &wb).unwrap();

        let probes_rc4 = format!(r#"{{"{sh0_name}":["A1","B1"]}}"#);
        // Legacy XOR [0, 0] (`xor.xls`): WPS 12.0 opens cleanly (repairMode=false, sheetCount=1; note WPS's
        // legacy XOR decoder mangles the last byte of BOUNDSHEET whereas CELLAN decrypts "Sheet1" accurately
        // and CELLAN's upgraded 128-bit CryptoAPI RC4 output opens cleanly as "Sheet1" in both WPS & Excel);
        // Excel 16.0 blocks obsolete XOR [0, 0].
        let s_xor_wps = must_host_verify(
            &p_xor,
            "KET.Application",
            "Snapshot",
            &["-Password", "123456789012345"],
        );
        assert_host_clean_open(&s_xor_wps, "KET.Application", "M4-09a xor.xls");
        assert_eq!(s_xor_wps["sheetCount"].as_u64(), Some(1));
        // CryptoAPI RC4 (`real.xls`) and 15-char Unicode XOR->RC4 upgrade (`p_rc4`) open cleanly in BOTH WPS 12.0 & Excel 16.0.
        for prov in providers {
            let s_real = must_host_verify(&p_real, prov, "Snapshot", &["-Password", "test-pass"]);
            assert_host_clean_open(&s_real, prov, "M4-09a real.xls");
            let s_u15 = must_host_verify(
                &p_rc4,
                prov,
                "Snapshot",
                &["-Password", pw15, "-ProbeCellsJson", &probes_rc4],
            );
            assert_host_clean_open(&s_u15, prov, "M4-09a unicode_rc4_15");
            let sh0 = sheet_by_name(&s_u15, &sh0_name);
            assert_eq!(sh0["probes"]["A1"]["value"].as_str(), Some("加密明细"));
            assert!((sh0["probes"]["B1"]["value"].as_f64().unwrap() - 8888.5).abs() < 1e-4);
        }
        rows.push(LedgerRow {
            id: "M4-09a".into(),
            category: "encrypted".into(),
            fixture: "real.xls + xor.xls + unicode_rc4_15.xls".into(),
            scenario: "Encrypted .xls: CryptoAPI RC4, Legacy XOR, and 15-char Unicode XOR->RC4 upgrade".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "NA".into(),
            notes: "real.xls (RC4) & 15-char Unicode XOR->RC4 upgrade PASS in WPS & Excel; legacy XOR xor.xls PASS in CELLAN & WPS (Excel blocks obsolete XOR [0,0])".into(),
        });

        // >15-char Unicode password (Excel 16.0 + CELLAN pass; WPS 12.0 hangs on invisible password prompt for >15-char .xls passwords -> bounded 20s timeout records LIMITATION)
        let p_long = dir.path().join("m4_09_unicode_rc4_25.xls");
        let pw25 = "财务超长加密密码测试二十五位2026ABCDE";
        wb.encryption = Some(EncryptionSettings::new(pw25));
        xlsx::save_atomic(&p_long, &wb).unwrap();
        assert_eq!(
            xlsx::load_with_password(&p_long, pw25).unwrap().sheets[0].value(0, 1),
            Value::Number(8888.5)
        );
        let s_xl = must_host_verify(
            &p_long,
            "Excel.Application",
            "Snapshot",
            &["-Password", pw25, "-ProbeCellsJson", &probes_rc4],
        );
        assert_host_clean_open(&s_xl, "Excel.Application", "M4-09b");
        {
            let sh0 = sheet_by_name(&s_xl, &sh0_name);
            assert_eq!(sh0["probes"]["A1"]["value"].as_str(), Some("加密明细"));
            assert!((sh0["probes"]["B1"]["value"].as_f64().unwrap() - 8888.5).abs() < 1e-4);
        }
        let wps_long_status = match run_host_verify_with_timeout(
            &p_long,
            "KET.Application",
            "Snapshot",
            &["-Password", pw25, "-ProbeCellsJson", &probes_rc4],
            Duration::from_secs(20),
        ) {
            Ok(s) => {
                assert_host_clean_open(&s, "KET.Application", "M4-09b");
                let sh0 = sheet_by_name(&s, &sh0_name);
                assert_eq!(
                    sh0["probes"]["A1"]["value"].as_str(),
                    Some("加密明细"),
                    "KET.Application M4-09b A1 mismatch"
                );
                let b1 = sh0["probes"]["B1"]["value"].as_f64().unwrap_or_else(|| {
                    panic!(
                        "KET.Application M4-09b B1 missing numeric value: {}",
                        sh0["probes"]["B1"]
                    )
                });
                assert!(
                    (b1 - 8888.5).abs() < 1e-4,
                    "KET.Application M4-09b B1 expected 8888.5, got {b1}"
                );
                "PASS"
            }
            Err(e) if is_expected_wps_long_password_limitation(&e) => "LIMITATION",
            Err(e) => panic!(
                "KET.Application M4-09b failed with unexpected error (not known >15-char WPS password limitation): {e}"
            ),
        };
        rows.push(LedgerRow {
            id: "M4-09b".into(),
            category: "encrypted".into(),
            fixture: "unicode_rc4_25.xls".into(),
            scenario: "Encrypted .xls with >15-char Unicode password (CryptoAPI RC4 upgrade)".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: wps_long_status.into(),
            excel16: "PASS".into(),
            external_resave_cycle: "NA".into(),
            notes: "CELLAN + Excel PASS; WPS caps .xls open password length at 15 chars".into(),
        });
    }

    // --- M4-10: Pseudo-.xls (GBK HTML, Multi-sheet XMLSS 2003, UTF-16LE TSV) -> C14 block + Save As .xls/.xlsx ---
    {
        let p_html = dir.path().join("m4_10_gbk_html.xls");
        let p_xml = dir.path().join("m4_10_xmlss.xls");
        let p_tsv = dir.path().join("m4_10_tsv.xls");
        write_gbk_html_pseudo_xls(&p_html);
        write_xmlss_2003_pseudo_xls(&p_xml);
        write_utf16le_tsv_pseudo_xls(&p_tsv);

        for (src, tag, explicit_sheet, check_cell, expect_text, expect_num) in [
            (&p_html, "html", None, "A2", Some("001234"), None),
            (&p_xml, "xmlss", Some("汇总表"), "B1", None, Some(2501.0)),
            (&p_tsv, "tsv", None, "B2", Some("11010519900101123456"), None),
        ] {
            let before = sha256_file(src);
            let (wb, diag) = xlsx::load_diag(src).unwrap();
            assert!(wb.load_incomplete && diag.has_fatal());
            assert!(xlsx::save_atomic(src, &wb).is_err());
            assert_eq!(sha256_file(src), before);

            let check_sheet = explicit_sheet
                .map(str::to_string)
                .unwrap_or_else(|| wb.sheets[0].name.clone());
            let probe_json = format!(r#"{{"{check_sheet}":["{check_cell}"]}}"#);
            for ext in ["xls", "xlsx"] {
                let out_path = dir.path().join(format!("m4_10_{tag}_out.{ext}"));
                xlsx::save_atomic(&out_path, &wb).unwrap();
                for prov in providers {
                    let snap = must_host_verify(&out_path, prov, "Snapshot", &["-ProbeCellsJson", &probe_json]);
                    assert_host_clean_open(&snap, prov, &format!("M4-10 {tag}.{ext}"));
                    let sh = sheet_by_name(&snap, &check_sheet);
                    if let Some(t) = expect_text {
                        assert_eq!(
                            sh["probes"][check_cell]["value"].as_str(),
                            Some(t),
                            "{prov} {tag}.{ext} {check_cell} string value"
                        );
                    }
                    if let Some(v) = expect_num {
                        assert!(
                            (sh["probes"][check_cell]["value"].as_f64().unwrap() - v).abs() < 1e-4,
                            "{prov} {tag}.{ext} {check_cell} num"
                        );
                    }
                }
            }
        }
        rows.push(LedgerRow {
            id: "M4-10".into(),
            category: "pseudo_xls".into(),
            fixture: "gbk_html.xls + xmlss_2003.xls + utf16_tsv.xls".into(),
            scenario: "Pseudo-.xls C14 overwrite refusal + Save As genuine .xls & .xlsx".into(),
            pure_cellan: "PURE_CELLAN_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "NA".into(),
            notes: "C14 blocks direct overwrite; Save As .xls & .xlsx preserve leading zeros, >15-digit IDs, and XMLSS 3D formula (2501.0) in WPS & Excel".into(),
        });
    }

    // --- M4-11: native.et & native.ett (Direct overwrite refused offline + Save As .xls/.xlsx verified) ---
    {
        for name in ["office-compat/native.et", "office-compat/native.ett"] {
            let leaf = Path::new(name).file_name().unwrap().to_string_lossy().to_string();
            let p = dir.path().join(format!("m4_11_{leaf}"));
            std::fs::copy(fixture(name), &p).unwrap();
            let before = sha256_file(&p);
            let (mut wb, _) = xlsx::load_diag(&p).unwrap();
            assert!(xlsx::save_atomic(&p, &wb).is_err());
            assert_eq!(sha256_file(&p), before);

            wb.sheets[0].set(0, 0, num(25.0));
            recalc_all_force(&mut wb);
            let sh0 = wb.sheets[0].name.clone();
            let probes = format!(r#"{{"{sh0}":["A1","B1"]}}"#);
            for ext in ["xls", "xlsx"] {
                let out = dir.path().join(format!("m4_11_{leaf}.{ext}"));
                xlsx::save_atomic(&out, &wb).unwrap();
                for prov in providers {
                    let snap = must_host_verify(&out, prov, "Snapshot", &["-ProbeCellsJson", &probes]);
                    assert_host_clean_open(&snap, prov, &format!("M4-11 {leaf}.{ext}"));
                    let s0 = sheet_by_name(&snap, &sh0);
                    assert!((s0["probes"]["B1"]["value"].as_f64().unwrap() - 50.0).abs() < 1e-4);
                }
            }
        }
        rows.push(LedgerRow {
            id: "M4-11".into(),
            category: "wps_et".into(),
            fixture: "native.et + native.ett".into(),
            scenario: "WPS .et/.ett offline direct-overwrite refusal + Save As .xls/.xlsx".into(),
            pure_cellan: "PROTECTED_REFUSE_PASS".into(),
            office_com: "NA".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "NA".into(),
            notes: "Direct .et/.ett overwrite refused without Office COM (original untouched); Save As .xls/.xlsx PASS in WPS & Excel".into(),
        });
    }

    // --- M4-12: Negative Safety Guard Refusal Matrix (original bytes 100% untouched) ---
    {
        let p_inv = dir.path().join("m4_12_invoice.xls");
        std::fs::copy(fixture("xls-m0/wps_invoice_ledger.xls"), &p_inv).unwrap();
        let inv_sha = sha256_file(&p_inv);
        for (si, op) in [
            (1, Structural::InsertRows { at: 10, n: 1 }),
            (0, Structural::DeleteRows { at: 4, n: 1 }),
            (0, Structural::DeleteRows { at: 6, n: 1 }),
            (0, Structural::DeleteRows { at: 42, n: 1 }),
        ] {
            let mut wb = xlsx::load_diag(&p_inv).unwrap().0;
            apply_structural_wb(&mut wb, si, &op);
            assert!(xlsx::save_atomic(&p_inv, &wb).is_err());
            assert_eq!(sha256_file(&p_inv), inv_sha);
        }

        let p_rec = dir.path().join("m4_12_recon.xls");
        std::fs::copy(fixture("xls-m0/wps_recon_attendance.xls"), &p_rec).unwrap();
        let rec_sha = sha256_file(&p_rec);
        let mut wb_rec = xlsx::load_diag(&p_rec).unwrap().0;
        apply_structural_wb(&mut wb_rec, 1, &Structural::InsertRows { at: 5, n: 1 });
        assert!(xlsx::save_atomic(&p_rec, &wb_rec).is_err());
        assert_eq!(sha256_file(&p_rec), rec_sha);

        let p_feat = dir.path().join("m4_12_features.xls");
        std::fs::copy(fixture("qa01/formats/features.xls"), &p_feat).unwrap();
        let feat_sha = sha256_file(&p_feat);
        let mut wb_feat = xlsx::load_diag(&p_feat).unwrap().0;
        apply_structural_wb(&mut wb_feat, 0, &Structural::InsertRows { at: 2, n: 65_530 });
        assert!(xlsx::save_atomic(&p_feat, &wb_feat).is_err());
        assert_eq!(sha256_file(&p_feat), feat_sha);

        rows.push(LedgerRow {
            id: "M4-12".into(),
            category: "guard_refusal".into(),
            fixture: "wps_invoice_ledger + wps_recon_attendance + features.xls".into(),
            scenario: "Protected sheet, SXVIEW pivot, BIFF8 row-overflow, DeleteRows on NOTE/Picture/Merge guards".into(),
            pure_cellan: "PROTECTED_REFUSE_PASS".into(),
            office_com: "NA".into(),
            wps12: "NA".into(),
            excel16: "NA".into(),
            external_resave_cycle: "NA".into(),
            notes: "Pure-Rust pre-write guards (no host COM invoked); all 6 unsafe structural edits rejected cleanly with original SHA-256 100% untouched".into(),
        });
    }

    write_ledger_if_requested("live_pure_cellan", &rows);
}

/// Isolated Office-COM-Assisted Boundary Gate (`office_compat::enable()` stays strictly inside
/// this dedicated test subprocess so global COM state never leaks into pure-CELLAN tests).
#[test]
#[ignore = "requires local desktop WPS 12.0 / Excel 16.0 COM automation (run in separate process)"]
fn m4_live_office_com_assisted_boundary() {
    office_compat::enable();
    assert!(office_compat::enabled());

    let dir = tempfile::tempdir().unwrap();
    let mut rows: Vec<LedgerRow> = Vec::new();
    let providers = ["KET.Application", "Excel.Application"];

    // --- M4-COM-01: metadata.xls general formula + style edit via Office COM writeback ---
    {
        let p = dir.path().join("m4_com_01_metadata.xls");
        std::fs::copy(fixture("office-compat/metadata.xls"), &p).unwrap();
        let (mut wb, diag) = xlsx::load_diag(&p).unwrap();
        assert!(wb.office_source.is_some(), "expected office_source: {}", diag.summary());
        let sh0_name = wb.sheets[0].name.clone();

        // Adding a new formula + bold/underline style on an unmodeled-object BIFF8 workbook is
        // refused by pure-CELLAN biff8_native, and handled seamlessly by Office-COM-assisted writeback.
        wb.sheets[0].set(
            8,
            7,
            Cell {
                value: Value::Number(6.0),
                formula: Some("=2*3".into()),
            },
        );
        wb.sheets[0].set(9, 7, txt("COM辅助复核"));
        let mut st = wb.styles.get(wb.sheets[0].style_of(9, 7)).clone();
        st.bold = true;
        st.underline = true;
        let sid = wb.styles.intern(st);
        wb.sheets[0].set_style(9, 7, sid);

        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).expect("Office COM assisted save on metadata.xls");
        r1.apply_to(&mut wb);

        let probes = format!(r#"{{"{sh0_name}":["B2","H9","H10"]}}"#);
        for prov in providers {
            let snap = must_host_verify(&p, prov, "Snapshot", &["-ProbeCellsJson", &probes]);
            assert_host_clean_open(&snap, prov, "M4-COM-01");
            let s0 = sheet_by_name(&snap, &sh0_name);
            assert_eq!(
                s0["probes"]["H9"]["formula"].as_str(),
                Some("=2*3"),
                "{prov} M4-COM-01 H9 formula mismatch: {}",
                s0["probes"]["H9"]
            );
            assert!((s0["probes"]["H9"]["value"].as_f64().unwrap() - 6.0).abs() < 1e-6);
            assert_eq!(s0["probes"]["H10"]["value"].as_str(), Some("COM辅助复核"));
            assert_eq!(
                s0["probes"]["H10"]["fontBold"].as_bool(),
                Some(true),
                "{prov} M4-COM-01 H10 lost bold style: {}",
                s0["probes"]["H10"]
            );
            assert_eq!(
                s0["probes"]["H10"]["fontUnderlineActive"].as_bool(),
                Some(true),
                "{prov} M4-COM-01 H10 lost underline style: {}",
                s0["probes"]["H10"]
            );
            assert!(
                s0["probes"]["H10"]["fontUnderline"]
                    .as_i64()
                    .is_some_and(|u| u != -4142 && u != 0),
                "{prov} M4-COM-01 H10 fontUnderline expected active code (not -4142/0): {}",
                s0["probes"]["H10"]
            );
            assert_eq!(s0["chartsCount"].as_u64(), Some(1));
            assert_eq!(s0["autoFilterMode"].as_bool(), Some(true));
            assert_eq!(s0["commentsCount"].as_u64(), Some(1));
            assert_eq!(s0["hyperlinksCount"].as_u64(), Some(1));
            assert!(
                s0["cfCount"].as_u64().unwrap_or(0) >= 1,
                "{prov} M4-COM-01 lost CF: {}",
                s0["cfCount"]
            );
            assert_eq!(
                s0["probes"]["B2"]["dvType"].as_i64(),
                Some(3),
                "{prov} M4-COM-01 lost DV on B2: {}",
                s0["probes"]["B2"]
            );
        }

        // Concurrent external modification conflict guard MUST still refuse even with Office COM enabled!
        let mut bytes = std::fs::read(&p).unwrap();
        bytes.extend_from_slice(b"concurrent-external-touch");
        std::fs::write(&p, &bytes).unwrap();
        let tampered_sha = sha256_file(&p);
        assert!(xlsx::save_atomic_with_receipt(&p, &wb).is_err());
        assert_eq!(sha256_file(&p), tampered_sha);

        rows.push(LedgerRow {
            id: "M4-COM-01".into(),
            category: "office_com_boundary".into(),
            fixture: "metadata.xls".into(),
            scenario: "General formula + style edit on unmodeled-object BIFF8 via Office COM + source-conflict guard".into(),
            pure_cellan: "PROTECTED_REFUSE_PASS".into(),
            office_com: "OFFICE_COM_ASSISTED_PASS".into(),
            wps12: "PASS".into(),
            excel16: "PASS".into(),
            external_resave_cycle: "NA".into(),
            notes: "Pure CELLAN refuses formula/style edit on unmodeled BIFF8; Office COM writes back preserving Chart/AF/CF/DV/Note/HLink; concurrent-edit conflict still refused".into(),
        });
    }

    // --- M4-COM-02: native.et direct in-place save via Office COM (WPS) ---
    {
        let p = dir.path().join("m4_com_02_native.et");
        std::fs::copy(fixture("office-compat/native.et"), &p).unwrap();
        let (mut wb, diag) = xlsx::load_diag(&p).unwrap();
        assert!(wb.office_source.is_some(), "expected office_source on native.et: {}", diag.summary());
        let sh0_name = wb.sheets[0].name.clone();
        wb.sheets[0].set(8, 2, txt("WPS原生ET辅助写回"));
        let r1 = xlsx::save_atomic_with_receipt(&p, &wb).expect("Office COM assisted in-place save on native.et");
        r1.apply_to(&mut wb);

        let re = xlsx::load(&p).unwrap();
        assert_eq!(re.sheets[0].value(8, 2), Value::Text("WPS原生ET辅助写回".into()));
        assert_eq!(re.sheets[0].value(0, 0), Value::Number(17.0));

        let probes = format!(r#"{{"{sh0_name}":["A1","C9"]}}"#);
        let snap = must_host_verify(&p, "KET.Application", "Snapshot", &["-ProbeCellsJson", &probes]);
        assert_host_clean_open(&snap, "KET.Application", "M4-COM-02");
        let s0 = sheet_by_name(&snap, &sh0_name);
        assert!((s0["probes"]["A1"]["value"].as_f64().unwrap() - 17.0).abs() < 1e-6);
        assert_eq!(s0["probes"]["C9"]["value"].as_str(), Some("WPS原生ET辅助写回"));

        rows.push(LedgerRow {
            id: "M4-COM-02".into(),
            category: "office_com_boundary".into(),
            fixture: "native.et".into(),
            scenario: "Direct in-place edit & save of WPS .et via Office COM".into(),
            pure_cellan: "PROTECTED_REFUSE_PASS".into(),
            office_com: "OFFICE_COM_ASSISTED_PASS".into(),
            wps12: "PASS".into(),
            excel16: "SKIP".into(),
            external_resave_cycle: "NA".into(),
            notes: "Pure CELLAN refuses direct .et overwrite (Save As .xls/.xlsx works); WPS COM handles in-place .et save".into(),
        });
    }

    write_ledger_if_requested("live_office_com_assisted", &rows);
}

#[test]
fn m4_offline_wps_long_password_limitation_classifier() {
    // 1. Expected known limitation: WPS 12.0 >15-char invisible password prompt hitting 20s timeout
    assert!(is_expected_wps_long_password_limitation(
        "host verify (KET.Application Snapshot) timed out after 20s during password open for C:\\tmp\\m4_09_unicode_rc4_25.xls:\nstdout:\n\nstderr:\n"
    ));

    // 2. Expected known limitation: explicit English / Chinese COM Workbooks.Open password rejection
    assert!(is_expected_wps_long_password_limitation(
        "host verify (KET.Application Snapshot) failed for C:\\tmp\\m4_09_unicode_rc4_25.xls:\nstdout:\n\nstderr:\nException calling \"Open\" with \"5\" argument(s): \"The password you supplied is not correct.\"\n+ $wb = $app.Workbooks.Open($WorkbookPath, 0, $openReadOnly, [Type]::Missing, $Password)"
    ));
    assert!(is_expected_wps_long_password_limitation(
        "host verify (KET.Application Snapshot) failed for C:\\tmp\\m4_09_unicode_rc4_25.xls:\nstdout:\n\nstderr:\nException calling \"Open\" with \"5\" argument(s): \"密码不正确\"\n+ $wb = $app.Workbooks.Open($WorkbookPath, 0, $openReadOnly, [Type]::Missing, $Password)"
    ));
    assert!(is_expected_wps_long_password_limitation(
        "host verify (KET.Application Snapshot) failed for C:\\tmp\\m4_09_unicode_rc4_25.xls:\nstdout:\n\nstderr:\nException calling \"Open\" with \"5\" argument(s): \"密码长度不能超过15个字符\"\n+ $wb = $app.Workbooks.Open($WorkbookPath, 0, $openReadOnly, [Type]::Missing, $Password)"
    ));

    // 3. Unexpected errors MUST NEVER be classified as LIMITATION!
    let must_reject = [
        "host verify (KET.Application Snapshot) timed out after 20s for x.xls:\nstdout:\n\nstderr:\n",
        "host verify (KET.Application Snapshot) timed out after 120s for x.xls:\nstdout:\n\nstderr:\n",
        "host verify (KET.Application Snapshot) timed out after 20s during password open for x.xls:\nstdout:\n\nstderr:\nCategoryInfo : InvalidOperation",
        "launch verifier: program not found",
        "wait verifier: broken pipe",
        "read json out: The system cannot find the file specified",
        "parse json: expected value at line 1 column 1",
        "host verify (KET.Application Snapshot) failed for x.xls:\nstdout:\n\nstderr:\nTimed out acquiring host verification mutex for KET.Application",
        "host verify (KET.Application Snapshot) timed out after 20s for x.xls:\nstdout:\n\nstderr:\nTimed out acquiring host verification mutex for KET.Application",
        "host verify (KET.Application Snapshot) failed for x.xls:\nstdout:\n\nstderr:\nRefusing to attach to pre-existing KET.Application process (PID=1234)",
        "host verify (KET.Application Snapshot) failed for x.xls:\nstdout:\n\nstderr:\nAt biff8_host_verify.ps1:530 char:5\n+ UnexpectedToken / ParserError in host script",
        "host verify (KET.Application Snapshot) failed for x.xls:\nstdout:\n\nstderr:\nException calling \"Open\" with \"5\" argument(s): \"The file format and extension do not match or file is corrupt.\"\n+ $wb = $app.Workbooks.Open($WorkbookPath, 0, $openReadOnly, [Type]::Missing, $Password)",
        "host verify (Excel.Application Snapshot) timed out after 20s for x.xls:\nstdout:\n\nstderr:\n",
        "host verify (KET.Application Snapshot) timed out after 90s for x.xls:\nstdout:\n\nstderr:\n",
        "host verify (KET.Application Snapshot) timed out after 20s for x.xls:\nstdout:\n\nstderr:\nCategoryInfo : InvalidOperation\nFullyQualifiedErrorId : ComMethodTargetInvocation",
    ];
    for err in must_reject {
        assert!(
            !is_expected_wps_long_password_limitation(err),
            "unexpected error must NOT be hidden as LIMITATION: {err}"
        );
    }
}

#[test]
fn m4_offline_assert_host_clean_open_enforces_version_and_repair_mode() {
    assert_host_clean_open(
        &serde_json::json!({
            "provider": "Excel.Application", "version": "16.0",
            "repairModeKnown": false, "repairMode": null, "excelCorruptLoad": 0
        }),
        "Excel.Application", "unit-excel-explicit-normal-load",
    );
    // Valid Excel 16.0 / 15.0 and WPS 12.0 (both repairModeKnown=true/false)
    assert_host_clean_open(
        &serde_json::json!({
            "provider": "Excel.Application",
            "version": "16.0",
            "repairModeKnown": true,
            "repairMode": false
        }),
        "Excel.Application",
        "unit-excel-16",
    );
    assert_host_clean_open(
        &serde_json::json!({
            "provider": "Excel.Application",
            "version": "15.0",
            "repairModeKnown": true,
            "repairMode": false
        }),
        "Excel.Application",
        "unit-excel-15",
    );
    assert_host_clean_open(
        &serde_json::json!({
            "provider": "KET.Application",
            "version": "12.0",
            "repairModeKnown": true,
            "repairMode": false
        }),
        "KET.Application",
        "unit-wps-known",
    );
    assert_host_clean_open(
        &serde_json::json!({
            "provider": "KET.Application",
            "version": "12.1.0.17150",
            "repairModeKnown": false,
            "repairMode": null
        }),
        "KET.Application",
        "unit-wps-unknown-null",
    );

    // Invalid snapshots MUST panic!
    let bad_cases = [
        (
            "Excel.Application",
            serde_json::json!({"provider":"Excel.Application","version":"16.0","repairModeKnown":false,"repairMode":null}),
            "excel unknown without explicit normal load",
        ),
        (
            "Excel.Application",
            serde_json::json!({"provider":"Excel.Application","version":"16.0","repairModeKnown":false,"repairMode":null,"excelCorruptLoad":1}),
            "excel requested repair",
        ),
        (
            "Excel.Application",
            serde_json::json!({"provider":"Excel.Application","version":"16.0","repairModeKnown":true,"repairMode":true,"excelCorruptLoad":0}),
            "normal load must not mask repair",
        ),
        (
            "Excel.Application",
            serde_json::json!({"provider":"Excel.Application","version":"16.0","repairModeKnown":true,"repairMode":true}),
            "excel repairMode=true",
        ),
        (
            "KET.Application",
            serde_json::json!({"provider":"KET.Application","version":"12.0","repairModeKnown":true,"repairMode":true}),
            "wps repairMode=true",
        ),
        (
            "KET.Application",
            serde_json::json!({"provider":"KET.Application","version":"12.0","repairModeKnown":false,"repairMode":true}),
            "wps unknown repairMode=true",
        ),
        (
            "KET.Application",
            serde_json::json!({"provider":"KET.Application","version":"12.0","repairModeKnown":false,"repairMode":false}),
            "wps unknown non-null repairMode",
        ),
        (
            "Excel.Application",
            serde_json::json!({"provider":"Excel.Application","version":"","repairModeKnown":true,"repairMode":false}),
            "empty version",
        ),
        (
            "KET.Application",
            serde_json::json!({"provider":"KET.Application","version":"12.x","repairModeKnown":false,"repairMode":null}),
            "non-numeric version",
        ),
        (
            "Excel.Application",
            serde_json::json!({"provider":"Excel.Application","version":"12.0","repairModeKnown":true,"repairMode":false}),
            "excel wrong major version",
        ),
        (
            "KET.Application",
            serde_json::json!({"provider":"KET.Application","version":"10.0","repairModeKnown":false,"repairMode":null}),
            "wps wrong major version",
        ),
        (
            "Excel.Application",
            serde_json::json!({"provider":"KET.Application","version":"16.0","repairModeKnown":true,"repairMode":false}),
            "provider mismatch",
        ),
    ];
    for (prov, snap, label) in bad_cases {
        let res = std::panic::catch_unwind(|| assert_host_clean_open(&snap, prov, label));
        assert!(res.is_err(), "expected assert_host_clean_open to panic for `{label}`");
    }
}

#[test]
fn m4_offline_metadata_xls_dv_probe_address_is_b2() {
    // Confirm directly against the BIFF8 DV (0x01BE) record in metadata.xls that Sheet 0's
    // data validation resides on B2 (row=1, col=1, valType=3 List), matching M4-03 & M4-COM-01 probes.
    let stream = read_workbook_stream(&fixture("office-compat/metadata.xls"));
    let mut p = 0usize;
    let mut found = Vec::new();
    while p + 4 <= stream.len() {
        let tag = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        if p + 4 + len > stream.len() {
            break;
        }
        let body = &stream[p + 4..p + 4 + len];
        if tag == 0x01BE && body.len() >= 18 {
            let flags = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
            let val_type = flags & 0x0F;
            // Walk 4 XLUnicodeString fields + 2 formula blocks to reach sqref CellRangeAddressList.
            let mut off = 4usize;
            for _ in 0..4 {
                let cch = usize::from(u16::from_le_bytes([body[off], body[off + 1]]));
                let grbit = body[off + 2];
                off += 3 + cch * if (grbit & 1) != 0 { 2 } else { 1 };
            }
            for _ in 0..2 {
                let cce = usize::from(u16::from_le_bytes([body[off], body[off + 1]]));
                off += 4 + cce;
            }
            let count = usize::from(u16::from_le_bytes([body[off], body[off + 1]]));
            off += 2;
            for _ in 0..count {
                let r1 = u32::from(u16::from_le_bytes([body[off], body[off + 1]]));
                let r2 = u32::from(u16::from_le_bytes([body[off + 2], body[off + 3]]));
                let c1 = u32::from(u16::from_le_bytes([body[off + 4], body[off + 5]]));
                let c2 = u32::from(u16::from_le_bytes([body[off + 6], body[off + 7]]));
                off += 8;
                found.push((val_type, col_to_a1(r1, c1), col_to_a1(r2, c2)));
            }
        }
        p += 4 + len;
    }
    assert_eq!(found, vec![(3, "B2".to_string(), "B2".to_string())]);
}
