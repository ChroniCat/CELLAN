//! Regression tests for M1–M4.1 BIFF8 structural & hyperlink review fixes:
//! - Issue 02: Table bottom InsertRows extends DV identically in memory and BIFF8 native writeback (no-totals & totals-row, multi-DV, wider DV, Save #2 parity).
//! - Issue 03: Cross-sheet internal hyperlinks update in memory & BIFF8 writeback consistently across structural row/col/move/delete-interval operations.
//! - Issue 04: External workbook hyperlinks (URL moniker, relative file/URL moniker, UNC path) NEVER have their `textMark` / `location` rewritten by local edits.
//! - Sec 6.1: Deeply nested Escher containers (> 64 levels) cleanly return `Err` instead of overflowing the stack.

use std::collections::BTreeMap;
use std::io::{Read, Seek, Write};
use std::path::Path;

use sheetcore::cells::Shift as CellShiftDir;
use sheetcore::dv::{DataValidation, DvKind, DvOp};
use sheetcore::formula::recalc_all_force;
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::structural::{
    CellShift, Structural, apply_structural_wb, delete_row_intervals_wb, move_cols_wb,
    move_rows_wb,
};
use sheetcore::table::Table;
use sheetcore::{xls_write, xlsx};

const HLINK_GUID: [u8; 16] = [
    0xd0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9, 0x0b,
];
const URL_MONIKER_GUID: [u8; 16] = [
    0xe0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9, 0x0b,
];
const OPAQUE_STORAGE: &str = "/MsoDataStore";
const OPAQUE_STREAM: &str = "/MsoDataStore/Item1";
const OPAQUE_PAYLOAD: &[u8] = b"CELLAN-REVIEW-OPAQUE-V1";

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

/// Write `wb` to `.xls` and attach an allowed opaque CFB sibling stream (`/MsoDataStore/Item1`)
/// so `xlsx::load_diag` activates native BIFF8 preservation (`wb.biff8_source.is_some()`).
fn write_native_biff8_fixture(path: &Path, wb: &Workbook) {
    xls_write::write(path, wb).expect("xls_write fixture");
    let mut cf = cfb::open_rw(path).expect("open cfb rw");
    cf.create_storage(OPAQUE_STORAGE)
        .expect("create opaque storage");
    {
        let mut s = cf.create_stream(OPAQUE_STREAM).expect("create opaque stream");
        s.write_all(OPAQUE_PAYLOAD).expect("write opaque");
    }
    cf.flush().expect("flush cfb");
}

fn read_cfb_stream(path: &Path, stream_name: &str) -> Vec<u8> {
    let mut cf = cfb::open(path).expect("open cfb");
    let mut buf = Vec::new();
    cf.open_stream(stream_name)
        .expect("open stream")
        .read_to_end(&mut buf)
        .expect("read stream");
    buf
}

fn read_workbook_stream(path: &Path) -> Vec<u8> {
    let mut cf = cfb::open(path).expect("open cfb");
    let name = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    let mut buf = Vec::new();
    cf.open_stream(name)
        .expect("open workbook stream")
        .read_to_end(&mut buf)
        .expect("read workbook stream");
    buf
}

fn write_workbook_stream(path: &Path, data: &[u8]) {
    let mut cf = cfb::open_rw(path).expect("open cfb rw");
    let name = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    {
        let mut s = cf.open_stream(name).expect("open workbook stream rw");
        s.set_len(data.len() as u64).expect("set_len");
        s.rewind().expect("rewind");
        s.write_all(data).expect("write workbook stream");
        s.flush().expect("flush stream");
    }
    cf.flush().expect("flush cfb");
}

/// Inject raw BIFF8 `(record_id, body)` records right before `EOF (0x000A)` of worksheet
/// `ws_idx` inside `/Workbook`, adjusting subsequent `BOUNDSHEET.lbPlyPos` offsets.
fn inject_records_before_sheet_eof(path: &Path, ws_idx: usize, extra_recs: &[(u16, Vec<u8>)]) {
    let mut stream = read_workbook_stream(path);

    // 1. Parse BOUNDSHEET entries in globals substream: (offset_of_lbPlyPos, lbPlyPos)
    let mut boundsheets: Vec<(usize, usize)> = Vec::new();
    let mut p = 0usize;
    while p + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        if id == 0x0085 && len >= 8 {
            let pos = u32::from_le_bytes(stream[p + 4..p + 8].try_into().unwrap()) as usize;
            boundsheets.push((p + 4, pos));
        }
        p += 4 + len;
        if id == 0x000A {
            break;
        }
    }
    assert!(ws_idx < boundsheets.len(), "worksheet index out of range");

    // 2. Find top-level EOF of worksheet `ws_idx`
    let ws_start = boundsheets[ws_idx].1;
    let mut q = ws_start;
    let mut depth = 0usize;
    let mut eof_pos = None;
    while q + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[q], stream[q + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[q + 2], stream[q + 3]]));
        if id == 0x0809 {
            depth += 1;
        } else if id == 0x000A {
            depth -= 1;
            if depth == 0 {
                eof_pos = Some(q);
                break;
            }
        }
        q += 4 + len;
    }
    let insert_at = eof_pos.expect("worksheet EOF not found");

    // 3. Serialize extra records
    let mut payload = Vec::new();
    for (id, body) in extra_recs {
        assert!(body.len() <= 8224, "injected record exceeds BIFF8 limit");
        payload.extend_from_slice(&id.to_le_bytes());
        payload.extend_from_slice(&(body.len() as u16).to_le_bytes());
        payload.extend_from_slice(body);
    }
    let delta = payload.len();

    // 4. Patch every BOUNDSHEET whose lbPlyPos > insert_at
    for &(field_off, old_pos) in &boundsheets {
        if old_pos > insert_at {
            let new_pos = (old_pos + delta) as u32;
            stream[field_off..field_off + 4].copy_from_slice(&new_pos.to_le_bytes());
        }
    }

    // 5. Splice payload before EOF and write back
    stream.splice(insert_at..insert_at, payload);
    write_workbook_stream(path, &stream);
}

/// Build a BIFF8 `HLINK (0x01B8)` body with a URL moniker (e.g. `other.xls` or `https://...`)
/// AND a `textMark` (`flags = 0x03 | 0x08 = 0x0B`).
fn build_url_hlink_body(r: u16, c: u16, url: &str, text_mark: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for n in [r, r, c, c] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.extend_from_slice(&HLINK_GUID);
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(0x03u32 | 0x08u32).to_le_bytes());
    out.extend_from_slice(&URL_MONIKER_GUID);
    let url_bytes: Vec<u8> = url
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    out.extend_from_slice(&(url_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&url_bytes);
    let tm_units: Vec<u16> = text_mark.encode_utf16().chain(std::iter::once(0)).collect();
    out.extend_from_slice(&(tm_units.len() as u32).to_le_bytes());
    for u in tm_units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// Build a BIFF8 `HLINK (0x01B8)` body with a UNC path (`flags = 0x01 | 0x0100 | 0x08 = 0x0109`)
/// AND a `textMark`.
fn build_unc_hlink_body(r: u16, c: u16, unc_path: &str, text_mark: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for n in [r, r, c, c] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.extend_from_slice(&HLINK_GUID);
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(0x01u32 | 0x0100u32 | 0x08u32).to_le_bytes());
    let unc_units: Vec<u16> = unc_path.encode_utf16().chain(std::iter::once(0)).collect();
    out.extend_from_slice(&(unc_units.len() as u32).to_le_bytes());
    for u in unc_units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    let tm_units: Vec<u16> = text_mark.encode_utf16().chain(std::iter::once(0)).collect();
    out.extend_from_slice(&(tm_units.len() as u32).to_le_bytes());
    for u in tm_units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// Parse all `HLINK (0x01B8)` records in worksheet `ws_idx`, returning
/// `(r1, c1, flags, text_mark)`.
fn extract_sheet_hlink_text_marks(path: &Path, ws_idx: usize) -> Vec<(u16, u16, u32, Option<String>)> {
    let stream = read_workbook_stream(path);
    let mut boundsheets = Vec::new();
    let mut p = 0usize;
    while p + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        if id == 0x0085 && len >= 8 {
            let pos = u32::from_le_bytes(stream[p + 4..p + 8].try_into().unwrap()) as usize;
            boundsheets.push(pos);
        }
        p += 4 + len;
        if id == 0x000A {
            break;
        }
    }

    let mut q = boundsheets[ws_idx];
    let mut depth = 0usize;
    let mut out = Vec::new();
    while q + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[q], stream[q + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[q + 2], stream[q + 3]]));
        let body = &stream[q + 4..q + 4 + len];
        if id == 0x0809 {
            depth += 1;
        } else if id == 0x000A {
            depth -= 1;
            if depth == 0 {
                break;
            }
        } else if depth == 1 && id == 0x01B8 && body.len() >= 32 {
            let r1 = u16::from_le_bytes([body[0], body[1]]);
            let c1 = u16::from_le_bytes([body[4], body[5]]);
            let flags = u32::from_le_bytes(body[28..32].try_into().unwrap());
            let mut at = 32usize;
            if flags & 0x10 != 0 {
                let cch = u32::from_le_bytes(body[at..at + 4].try_into().unwrap()) as usize;
                at += 4 + cch * 2;
            }
            if flags & 0x80 != 0 {
                let cch = u32::from_le_bytes(body[at..at + 4].try_into().unwrap()) as usize;
                at += 4 + cch * 2;
            }
            if flags & 0x01 != 0 {
                if flags & 0x0100 != 0 {
                    let cch = u32::from_le_bytes(body[at..at + 4].try_into().unwrap()) as usize;
                    at += 4 + cch * 2;
                } else {
                    let cb = u32::from_le_bytes(body[at + 16..at + 20].try_into().unwrap()) as usize;
                    at += 20 + cb;
                }
            }
            let tm = if flags & 0x08 != 0 {
                let cch = u32::from_le_bytes(body[at..at + 4].try_into().unwrap()) as usize;
                let units: Vec<u16> = body[at + 4..at + 4 + cch * 2]
                    .chunks_exact(2)
                    .map(|ch| u16::from_le_bytes([ch[0], ch[1]]))
                    .take_while(|&u| u != 0)
                    .collect();
                Some(String::from_utf16(&units).unwrap())
            } else {
                None
            };
            out.push((r1, c1, flags, tm));
        }
        q += 4 + len;
    }
    out
}

/// Build an Escher container payload nested `depth` levels deep around an 18-byte ClientAnchor.
fn build_nested_escher(depth: usize) -> Vec<u8> {
    let mut anchor = vec![0u8; 18];
    // rw1 = 5, rw2 = 6, flag = 0 (TwoCell)
    anchor[6..8].copy_from_slice(&5u16.to_le_bytes());
    anchor[14..16].copy_from_slice(&6u16.to_le_bytes());
    let mut cur = Vec::with_capacity(8 + anchor.len());
    cur.extend_from_slice(&0x0000u16.to_le_bytes()); // ver=0, inst=0
    cur.extend_from_slice(&0xF010u16.to_le_bytes()); // ClientAnchor
    cur.extend_from_slice(&(anchor.len() as u32).to_le_bytes());
    cur.extend_from_slice(&anchor);

    for _ in 0..depth {
        let mut parent = Vec::with_capacity(8 + cur.len());
        parent.extend_from_slice(&0x000Fu16.to_le_bytes()); // ver=0x0F (container)
        parent.extend_from_slice(&0xF002u16.to_le_bytes()); // DgContainer / SpContainer
        parent.extend_from_slice(&(cur.len() as u32).to_le_bytes());
        parent.extend_from_slice(&cur);
        cur = parent;
    }
    cur
}

// ============================================================================
// Issue 02: Table bottom InsertRows extends DV on BIFF8 structural writeback
// ============================================================================

#[test]
fn issue02_table_bottom_insert_without_totals_preserves_extended_dv_and_save2_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue02_no_totals.xls");

    // Table A1:C5 (rows 0..=4, header_row=true, totals_row=false), DV on C2:C5 (1,2,4,2)
    let mut seed = Workbook::new_blank();
    seed.sheets[0].name = "台账".into();
    {
        let sh = &mut seed.sheets[0];
        sh.set(0, 0, txt("编号"));
        sh.set(0, 1, txt("品名"));
        sh.set(0, 2, txt("状态"));
        for r in 1..=4 {
            sh.set(r, 0, txt(&format!("NO-{r}")));
            sh.set(r, 1, txt("货品"));
            sh.set(r, 2, txt("启用"));
        }
        sh.tables.push(Table {
            name: "ItemTable".into(),
            display: "ItemTable".into(),
            range: (0, 0, 4, 2),
            columns: vec!["编号".into(), "品名".into(), "状态".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: vec![String::new(); 3],
            calculated_columns: BTreeMap::new(),
            filter: None,
        });
        sh.dv.push(DataValidation {
            ranges: vec![(1, 2, 4, 2)],
            kind: DvKind::List,
            op: DvOp::Between,
            f1: "\"启用,停用\"".into(),
            ..Default::default()
        });
    }
    write_native_biff8_fixture(&path, &seed);

    let (mut wb, _diag) = xlsx::load_diag(&path).expect("load native xls");
    assert!(wb.biff8_source.is_some(), "must activate native BIFF8 path");

    // Insert row at table bottom: at == r2 + 1 == 5 (row C6)
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 5, n: 1 });
    wb.sheets[0].set(5, 0, txt("NO-5"));
    wb.sheets[0].set(5, 1, txt("新货品"));
    wb.sheets[0].set(5, 2, txt("停用"));

    assert_eq!(wb.sheets[0].tables[0].range, (0, 0, 5, 2));
    assert_eq!(wb.sheets[0].dv[0].ranges, vec![(1, 2, 5, 2)]);

    // Save #1: native BIFF8 structural writeback
    let r1 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #1 must succeed");
    r1.apply_to(&mut wb);
    assert!(wb.biff8_row_ops.is_empty());
    assert_eq!(read_cfb_stream(&path, OPAQUE_STREAM), OPAQUE_PAYLOAD);

    // Reload from disk and verify DV extended onto C6
    let (re1, _) = xlsx::load_diag(&path).expect("reload after Save #1");
    assert_eq!(re1.sheets[0].tables[0].range, (0, 0, 5, 2));
    assert_eq!(
        re1.sheets[0].dv[0].ranges,
        vec![(1, 2, 5, 2)],
        "BIFF8 DV on disk must extend to C6 (row 5)"
    );
    assert_eq!(re1.sheets[0].dv, wb.sheets[0].dv);

    // Save #2: subsequent scalar edit on live `wb` must NOT fail `before.dv == after.dv`!
    wb.sheets[0].set(1, 1, txt("已更新货品"));
    let r2 = xlsx::save_atomic_with_receipt(&path, &wb)
        .expect("Save #2 after table bottom DV extension must succeed");
    r2.apply_to(&mut wb);
    assert_eq!(read_cfb_stream(&path, OPAQUE_STREAM), OPAQUE_PAYLOAD);

    let (re2, _) = xlsx::load_diag(&path).expect("reload after Save #2");
    assert_eq!(re2.sheets[0].value(1, 1), Value::Text("已更新货品".into()));
    assert_eq!(re2.sheets[0].value(5, 2), Value::Text("停用".into()));
    assert_eq!(re2.sheets[0].dv[0].ranges, vec![(1, 2, 5, 2)]);
}

#[test]
fn issue02_table_bottom_insert_with_totals_row_preserves_extended_dv_and_save2_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue02_with_totals.xls");

    // Table A1:C6 (rows 0..=5, header_row=true, totals_row=true => data rows 1..=4, totals row 5)
    // DV on C2:C5 (1,2,4,2) with relative custom formula `=C2>0`
    let mut seed = Workbook::new_blank();
    seed.sheets[0].name = "预算表".into();
    {
        let sh = &mut seed.sheets[0];
        sh.set(0, 0, txt("科目"));
        sh.set(0, 1, txt("部门"));
        sh.set(0, 2, txt("金额"));
        for r in 1..=4 {
            sh.set(r, 0, txt(&format!("ACC-{r}")));
            sh.set(r, 1, txt("财务"));
            sh.set(r, 2, num((r * 100) as f64));
        }
        sh.set(5, 0, txt("合计"));
        sh.set(5, 2, fml("=SUBTOTAL(109,C2:C5)"));
        sh.tables.push(Table {
            name: "BudgetTable".into(),
            display: "BudgetTable".into(),
            range: (0, 0, 5, 2),
            columns: vec!["科目".into(), "部门".into(), "金额".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: true,
            style_name: "TableStyleMedium2".into(),
            totals_fns: vec![String::new(), String::new(), "sum".into()],
            calculated_columns: BTreeMap::new(),
            filter: None,
        });
        sh.dv.push(DataValidation {
            ranges: vec![(1, 2, 4, 2)],
            kind: DvKind::Custom,
            op: DvOp::Between,
            f1: "=C2>0".into(),
            ..Default::default()
        });
    }
    recalc_all_force(&mut seed);
    write_native_biff8_fixture(&path, &seed);

    let (mut wb, _diag) = xlsx::load_diag(&path).expect("load totals table fixture");
    assert!(wb.biff8_source.is_some());

    // Insert 2 rows right above totals row: at == data_end + 1 == 5 (r2)
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 5, n: 2 });
    wb.sheets[0].set(5, 0, txt("ACC-5"));
    wb.sheets[0].set(5, 2, num(500.0));
    wb.sheets[0].set(6, 0, txt("ACC-6"));
    wb.sheets[0].set(6, 2, num(600.0));
    recalc_all_force(&mut wb);

    assert_eq!(wb.sheets[0].tables[0].range, (0, 0, 7, 2));
    assert_eq!(wb.sheets[0].dv[0].ranges, vec![(1, 2, 6, 2)]);

    // Save #1
    let r1 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #1 totals table");
    r1.apply_to(&mut wb);
    assert!(wb.biff8_row_ops.is_empty());

    let (mut re1, _) = xlsx::load_diag(&path).expect("reload totals table");
    recalc_all_force(&mut re1);
    assert_eq!(re1.sheets[0].tables[0].range, (0, 0, 7, 2));
    assert!(re1.sheets[0].tables[0].totals_row);
    assert_eq!(re1.sheets[0].dv[0].ranges, vec![(1, 2, 6, 2)]);
    assert_eq!(re1.sheets[0].dv[0].f1, "C2>0");
    assert_eq!(re1.sheets[0].dv, wb.sheets[0].dv);
    assert_eq!(re1.sheets[0].value(5, 2), Value::Number(500.0));
    assert_eq!(re1.sheets[0].value(6, 2), Value::Number(600.0));
    // Both new records count: 1000 + 500 + 600.
    assert_eq!(re1.sheets[0].value(7, 2), Value::Number(2100.0));

    // Save #2 (scalar edit)
    wb.sheets[0].set(1, 2, num(150.0));
    recalc_all_force(&mut wb);
    let r2 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #2 totals table");
    r2.apply_to(&mut wb);
    assert_eq!(read_cfb_stream(&path, OPAQUE_STREAM), OPAQUE_PAYLOAD);

    let (mut re2, _) = xlsx::load_diag(&path).expect("reload after Save #2");
    recalc_all_force(&mut re2);
    assert_eq!(re2.sheets[0].dv[0].ranges, vec![(1, 2, 6, 2)]);
    assert_eq!(re2.sheets[0].value(7, 2), Value::Number(2150.0));
}

#[test]
fn issue02_wider_dv_and_overlapping_multi_dv_match_memory_and_consecutive_inserts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue02_multi_dv.xls");

    // Table on B1:C4 (cols 1..=2, rows 0..=3, no totals).
    // DV[0] covers wider A2:D4 (1,0,3,3) -> must append (4,1,4,2) rather than extending A5/D5.
    // DV[1] overlaps C2:C4 (1,2,3,2) -> DV[0] already owns (data_end, col=2), so DV[1] must NOT extend!
    let mut seed = Workbook::new_blank();
    {
        let sh = &mut seed.sheets[0];
        sh.set(0, 1, txt("列1"));
        sh.set(0, 2, txt("列2"));
        for r in 1..=3 {
            sh.set(r, 1, num(r as f64));
            sh.set(r, 2, num((r * 10) as f64));
        }
        sh.tables.push(Table {
            name: "MidTable".into(),
            display: "MidTable".into(),
            range: (0, 1, 3, 2),
            columns: vec!["列1".into(), "列2".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: vec![String::new(); 2],
            calculated_columns: BTreeMap::new(),
            filter: None,
        });
        sh.dv.push(DataValidation {
            ranges: vec![(1, 0, 3, 3)],
            kind: DvKind::Whole,
            op: DvOp::Greater,
            f1: "0".into(),
            ..Default::default()
        });
        sh.dv.push(DataValidation {
            ranges: vec![(1, 2, 3, 2)],
            kind: DvKind::Whole,
            op: DvOp::Less,
            f1: "100".into(),
            ..Default::default()
        });
    }
    write_native_biff8_fixture(&path, &seed);

    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    assert!(wb.biff8_source.is_some());

    // Two consecutive bottom inserts before Save #1: row 4, then row 5
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 4, n: 1 });
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 5, n: 1 });

    // In memory:
    // Op 1 appends (4, 1, 4, 2) to DV[0]; Op 2 extends (4, 1, 4, 2) in-place to (4, 1, 5, 2).
    // DV[1] stays untouched at [(1, 2, 3, 2)]!
    assert_eq!(wb.sheets[0].dv[0].ranges, vec![(1, 0, 3, 3), (4, 1, 5, 2)]);
    assert_eq!(wb.sheets[0].dv[1].ranges, vec![(1, 2, 3, 2)]);

    let r1 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #1 multi-DV");
    r1.apply_to(&mut wb);

    let (re1, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(re1.sheets[0].dv, wb.sheets[0].dv);

    // Save #2 scalar edit must succeed
    wb.sheets[0].set(1, 1, num(99.0));
    let r2 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #2 multi-DV");
    r2.apply_to(&mut wb);
}

// ============================================================================
// Issue 03: Cross-sheet internal hyperlink parity (memory + BIFF8 + Save #2)
// ============================================================================

#[test]
fn issue03_cross_sheet_internal_hyperlink_syncs_memory_and_biff8_and_save2_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue03_cross_sheet_hlink.xls");

    let mut seed = Workbook::new_blank();
    seed.sheets[0].name = "Data".into();
    // Duplicate string so xls_write emits SST + LABELSST (matching Excel/WPS) for Save #2 text edit.
    seed.sheets[0].set(0, 0, txt("Header"));
    seed.sheets[0].set(0, 1, txt("Header"));
    seed.sheets[0].set(8, 0, txt("TargetRow9"));
    seed.sheets[0].set(11, 1, txt("RangeEnd"));

    let mut links = Sheet::new("Links");
    links.set(0, 0, txt("Jump Data!A9"));
    links.hyperlinks.insert(
        (0, 0),
        Hyperlink {
            location: "Data!A9".into(),
            ..Default::default()
        },
    );
    links.set(1, 0, txt("Jump #Data!$A$9:$B$12"));
    links.hyperlinks.insert(
        (1, 0),
        Hyperlink {
            location: "#Data!$A$9:$B$12".into(),
            ..Default::default()
        },
    );
    // Unqualified A9 on `Links` targets `Links!A9`, NOT `Data!A9`, so it MUST NOT shift!
    links.set(2, 0, txt("Local A9"));
    links.hyperlinks.insert(
        (2, 0),
        Hyperlink {
            location: "A9".into(),
            ..Default::default()
        },
    );
    seed.sheets.push(links);
    write_native_biff8_fixture(&path, &seed);

    let (mut wb, _) = xlsx::load_diag(&path).expect("load cross-sheet hlink fixture");
    assert!(wb.biff8_source.is_some());

    // Insert 1 row before row 9 on `Data` (sheet 0)
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 2, n: 1 });

    // In-memory `Links` sheet must update qualified `Data!` links and mark dirty
    assert!(wb.sheets[1].hyperlinks_dirty);
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "Data!A10");
    assert_eq!(wb.sheets[1].hyperlinks[&(1, 0)].location, "#Data!$A$10:$B$13");
    assert_eq!(wb.sheets[1].hyperlinks[&(2, 0)].location, "A9");

    // Save #1: BIFF8 native structural writeback
    let r1 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #1 cross-sheet hlink");
    r1.apply_to(&mut wb);
    assert!(wb.biff8_row_ops.is_empty());

    let (re1, _) = xlsx::load_diag(&path).expect("reload after Save #1");
    assert_eq!(re1.sheets[1].hyperlinks[&(0, 0)].location, "Data!A10");
    assert_eq!(re1.sheets[1].hyperlinks[&(1, 0)].location, "#Data!$A$10:$B$13");
    assert_eq!(re1.sheets[1].hyperlinks[&(2, 0)].location, "A9");

    // Save #2: subsequent scalar edit must succeed (no hyperlinks metadata mismatch!)
    wb.sheets[0].set(0, 0, txt("Header-Updated"));
    let r2 = xlsx::save_atomic_with_receipt(&path, &wb)
        .expect("Save #2 after cross-sheet hyperlink rewrite must succeed");
    r2.apply_to(&mut wb);
    assert_eq!(read_cfb_stream(&path, OPAQUE_STREAM), OPAQUE_PAYLOAD);

    let (re2, _) = xlsx::load_diag(&path).expect("reload after Save #2");
    assert_eq!(re2.sheets[0].value(0, 0), Value::Text("Header-Updated".into()));
    assert_eq!(re2.sheets[1].hyperlinks[&(0, 0)].location, "Data!A10");
}

#[test]
fn issue03_cross_sheet_internal_hyperlink_all_in_memory_structural_ops() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "My Data".into();
    let mut links = Sheet::new("Links");
    links.hyperlinks.insert(
        (0, 0),
        Hyperlink {
            location: "'My Data'!B9".into(),
            ..Default::default()
        },
    );
    links.hyperlinks.insert(
        (1, 0),
        Hyperlink {
            location: "B9".into(),
            ..Default::default()
        },
    );
    wb.sheets.push(links);

    // InsertCols before col B -> B9 becomes C9
    apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 0, n: 1 });
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "'My Data'!C9");
    assert_eq!(wb.sheets[1].hyperlinks[&(1, 0)].location, "B9");

    // DeleteCols col A -> C9 returns to B9
    apply_structural_wb(&mut wb, 0, &Structural::DeleteCols { at: 0, n: 1 });
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "'My Data'!B9");

    // move_rows_wb: move row 8 (row 9, 1-based) to row 2 (row 3, 1-based)
    move_rows_wb(&mut wb, 0, 8, 1, 2);
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "'My Data'!B3");

    // move_cols_wb: move col 1 (B) to col 4 (E, drop index 5 => lands at col 4)
    move_cols_wb(&mut wb, 0, 1, 1, 5);
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "'My Data'!E3");

    // Multi-interval delete_row_intervals_wb deleting rows 0 and 2 -> shift row 6 -> row 4
    wb.sheets[1].hyperlinks.get_mut(&(0, 0)).unwrap().location = "'My Data'!E7".into();
    delete_row_intervals_wb(&mut wb, 0, &[(0, 0), (2, 2)]);
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "'My Data'!E5");
    assert_eq!(wb.sheets[1].hyperlinks[&(1, 0)].location, "B9");
}

// ============================================================================
// Issue 04: External hyperlink `textMark` / `location` NEVER shifted
// ============================================================================

#[test]
fn issue04_external_url_and_unc_hyperlinks_untouched_in_memory_and_biff8_and_save2_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue04_external_hlinks.xls");

    let mut seed = Workbook::new_blank();
    seed.sheets[0].name = "Data".into();
    // Duplicate string so xls_write emits SST + LABELSST (matching Excel/WPS) for Save #2 text edit.
    seed.sheets[0].set(0, 0, txt("Title"));
    seed.sheets[0].set(0, 1, txt("Title"));
    seed.sheets[0].set(5, 0, txt("Row6"));
    seed.sheets[0].set(8, 0, txt("Row9"));
    // Standard modeled HTTPS external hyperlink with sub-location `Data!A9` on `Data!C6`
    seed.sheets[0].hyperlinks.insert(
        (5, 2),
        Hyperlink {
            target: "https://example.com/other.xls".into(),
            location: "Data!A9".into(),
            external: true,
            ..Default::default()
        },
    );

    let mut links = Sheet::new("Links");
    links.set(0, 0, txt("HTTPS Ext"));
    links.hyperlinks.insert(
        (0, 0),
        Hyperlink {
            target: "https://example.com/other.xls".into(),
            location: "Data!A9".into(),
            external: true,
            ..Default::default()
        },
    );
    // Also place a true internal link on `Links!A5` to prove internal links DO still shift!
    links.set(4, 0, txt("Internal"));
    links.hyperlinks.insert(
        (4, 0),
        Hyperlink {
            location: "Data!A9".into(),
            ..Default::default()
        },
    );
    seed.sheets.push(links);
    write_native_biff8_fixture(&path, &seed);

    // Inject raw relative URL moniker (`other.xls` + `Data!A9`) and UNC (`\\server\share\other.xls` + `Data!A9`)
    // on BOTH `Data` (sheet 0, at row 5 cols 3 & 4) and `Links` (sheet 1, at row 1 & 2 col 0).
    inject_records_before_sheet_eof(
        &path,
        0,
        &[
            (0x01B8, build_url_hlink_body(5, 3, "other.xls", "Data!A9")),
            (0x01B8, build_unc_hlink_body(5, 4, r"\\server\share\other.xls", "Data!A9")),
        ],
    );
    inject_records_before_sheet_eof(
        &path,
        1,
        &[
            (0x01B8, build_url_hlink_body(1, 0, "other.xls", "Data!A9")),
            (0x01B8, build_unc_hlink_body(2, 0, r"\\server\share\other.xls", "Data!A9")),
        ],
    );

    let (mut wb, _diag) = xlsx::load_diag(&path).expect("load external hlinks fixture");
    assert!(wb.biff8_source.is_some());

    // Verify all decoded external links loaded as expected before row insert
    assert_eq!(wb.sheets[0].hyperlinks[&(5, 2)].location, "Data!A9");
    assert_eq!(wb.sheets[0].hyperlinks[&(5, 3)].location, "Data!A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "Data!A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(1, 0)].location, "Data!A9");

    // Insert 1 row at row 2 on `Data` (above row 5 and row 8)
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 2, n: 1 });

    // In-memory checks:
    // - On `Data`: anchor shifted from row 5 -> row 6, but external `location` stayed `Data!A9`!
    assert_eq!(wb.sheets[0].hyperlinks[&(6, 2)].location, "Data!A9");
    assert_eq!(wb.sheets[0].hyperlinks[&(6, 3)].location, "Data!A9");
    // - On `Links`: external links stayed `Data!A9`, while internal link shifted to `Data!A10`!
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "Data!A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(1, 0)].location, "Data!A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(4, 0)].location, "Data!A10");

    // Save #1: BIFF8 native structural writeback
    let r1 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #1 external hlinks");
    r1.apply_to(&mut wb);
    assert!(wb.biff8_row_ops.is_empty());

    // Inspect raw BIFF8 HLINK records on BOTH sheets directly from disk!
    let data_hlinks = extract_sheet_hlink_text_marks(&path, 0);
    assert_eq!(data_hlinks.len(), 3);
    for (r, c, flags, tm) in &data_hlinks {
        assert_eq!(*r, 6, "Data external HLINK anchor row should shift 5 -> 6");
        assert!(flags & 0x01 != 0, "expected external HLINK flags on Data col {c}");
        assert_eq!(
            tm.as_deref(),
            Some("Data!A9"),
            "external HLINK on Data col {c} (flags=0x{flags:X}) must keep textMark Data!A9"
        );
    }

    let links_hlinks = extract_sheet_hlink_text_marks(&path, 1);
    assert_eq!(links_hlinks.len(), 4);
    for (r, c, flags, tm) in &links_hlinks {
        if *r == 4 && *c == 0 {
            assert_eq!(flags & 0x01, 0);
            assert_eq!(tm.as_deref(), Some("Data!A10"));
        } else {
            assert!(flags & 0x01 != 0, "expected external HLINK flags at Links ({r},{c})");
            assert_eq!(
                tm.as_deref(),
                Some("Data!A9"),
                "external HLINK at Links ({r},{c}) (flags=0x{flags:X}) must keep textMark Data!A9"
            );
        }
    }

    // Save #2: subsequent scalar edit must succeed cleanly!
    wb.sheets[0].set(0, 0, txt("Title-2"));
    let r2 = xlsx::save_atomic_with_receipt(&path, &wb)
        .expect("Save #2 after external hyperlink preservation must succeed");
    r2.apply_to(&mut wb);
    assert_eq!(read_cfb_stream(&path, OPAQUE_STREAM), OPAQUE_PAYLOAD);
}

#[test]
fn issue04_in_memory_external_hyperlink_guards_across_move_delete_and_cell_shift() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    // External link with external=true, and also one with external=false but non-empty target
    wb.sheets[0].hyperlinks.insert(
        (0, 0),
        Hyperlink {
            target: "other.xls".into(),
            location: "Data!A9".into(),
            external: true,
            ..Default::default()
        },
    );
    wb.sheets[0].hyperlinks.insert(
        (0, 1),
        Hyperlink {
            target: "other.xls".into(),
            location: "A9".into(),
            external: false,
            ..Default::default()
        },
    );

    // 1. CellShift::apply (transform.rs::rewrite_target_hyperlink_locations)
    let cs = CellShift::new((2, 0, 2, 0), CellShiftDir::Vertical, true);
    assert!(cs.apply(&mut wb, 0));
    assert_eq!(wb.sheets[0].hyperlinks[&(0, 0)].location, "Data!A9");
    assert_eq!(wb.sheets[0].hyperlinks[&(0, 1)].location, "A9");

    // 2. move_rows_wb (structural.rs::move_axis_inner)
    move_rows_wb(&mut wb, 0, 8, 1, 2);
    assert_eq!(wb.sheets[0].hyperlinks[&(0, 0)].location, "Data!A9");
    assert_eq!(wb.sheets[0].hyperlinks[&(0, 1)].location, "A9");

    // 3. multi-interval delete_row_intervals_wb (structural.rs::delete_row_intervals)
    delete_row_intervals_wb(&mut wb, 0, &[(2, 2), (4, 4)]);
    assert_eq!(wb.sheets[0].hyperlinks[&(0, 0)].location, "Data!A9");
    assert_eq!(wb.sheets[0].hyperlinks[&(0, 1)].location, "A9");
}

// ============================================================================
// Sec 6.1: Escher container recursion depth limit
// ============================================================================

#[test]
fn sec6_1_deeply_nested_escher_container_returns_err_instead_of_stack_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sec6_1_deep_escher.xls");

    let mut seed = Workbook::new_blank();
    seed.sheets[0].set(0, 0, txt("A1"));
    seed.sheets[0].set(1, 0, num(10.0));
    write_native_biff8_fixture(&path, &seed);

    // 70 nested Escher containers (> MAX_ESCHER_DEPTH = 64)
    let deep_escher = build_nested_escher(70);
    assert!(deep_escher.len() <= 8224);
    inject_records_before_sheet_eof(&path, 0, &[(0x00EC, deep_escher)]);

    let (mut wb, _diag) = xlsx::load_diag(&path).expect("load fixture with deep MSODRAWING");
    assert!(wb.biff8_source.is_some());

    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 1, n: 1 });
    let err = xlsx::save_atomic_with_receipt(&path, &wb)
        .expect_err("Escher nesting > 64 levels must return clean Err");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("Escher 容器嵌套超过安全深度上限"),
        "unexpected error message: {msg}"
    );
}

#[test]
fn issue03_issue04_cross_sheet_hyperlinks_insert_save_undo_save_redo_save_roundtrip() {
    use sheetcore::model::BiffRowOp;
    use sheetcore::undo::{UndoStack, snapshot_structure};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue03_04_undo_redo_cycle.xls");

    let mut seed = Workbook::new_blank();
    seed.sheets[0].name = "Data".into();
    seed.sheets[0].set(0, 0, txt("Header"));
    seed.sheets[0].set(0, 1, txt("Header"));
    seed.sheets[0].set(8, 0, txt("Row9"));

    let mut links = Sheet::new("Links");
    links.set(0, 0, txt("IntCell"));
    links.hyperlinks.insert(
        (0, 0),
        Hyperlink {
            location: "Data!A9".into(),
            ..Default::default()
        },
    );
    links.set(1, 0, txt("IntRange"));
    links.hyperlinks.insert(
        (1, 0),
        Hyperlink {
            location: "#Data!$A$9:$B$12".into(),
            ..Default::default()
        },
    );
    links.set(2, 0, txt("LocalA9"));
    links.hyperlinks.insert(
        (2, 0),
        Hyperlink {
            location: "A9".into(),
            ..Default::default()
        },
    );
    links.set(3, 0, txt("HttpsExt"));
    links.hyperlinks.insert(
        (3, 0),
        Hyperlink {
            target: "https://example.com/other.xls".into(),
            location: "Data!A9".into(),
            external: true,
            ..Default::default()
        },
    );
    seed.sheets.push(links);
    write_native_biff8_fixture(&path, &seed);

    // Also inject raw relative URL moniker + UNC external hyperlinks on `Links` (rows 4 & 5)
    inject_records_before_sheet_eof(
        &path,
        1,
        &[
            (0x01B8, build_url_hlink_body(4, 0, "other.xls", "Data!A9")),
            (
                0x01B8,
                build_unc_hlink_body(5, 0, r"\\server\share\other.xls", "Data!A9"),
            ),
        ],
    );

    let (mut wb, _) = xlsx::load_diag(&path).expect("load undo/redo fixture");
    assert!(wb.biff8_source.is_some());
    let mut stack = UndoStack::new();

    let assert_disk_links = |expected_cell: &str, expected_range: &str| {
        let raw = extract_sheet_hlink_text_marks(&path, 1);
        assert_eq!(raw.len(), 6);
        let find = |r: u16| {
            raw.iter()
                .find(|(rr, cc, _, _)| *rr == r && *cc == 0)
                .and_then(|(_, _, _, tm)| tm.as_deref())
                .unwrap()
                .to_owned()
        };
        assert_eq!(find(0), expected_cell);
        assert_eq!(find(1), expected_range);
        assert_eq!(find(2), "A9");
        assert_eq!(find(3), "Data!A9");
        assert_eq!(find(4), "Data!A9");
        assert_eq!(find(5), "Data!A9");
    };

    // 1. InsertRows(at=2, n=1) on Data + push Undo entry
    let op = Structural::InsertRows { at: 2, n: 1 };
    let before = snapshot_structure(&wb, 0, &op);
    apply_structural_wb(&mut wb, 0, &op);
    let after = before.capture_after(&wb);
    stack.push_structure("插入行", before, after, (0, 2, 0));

    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "Data!A10");
    assert_eq!(wb.sheets[1].hyperlinks[&(1, 0)].location, "#Data!$A$10:$B$13");
    assert_eq!(wb.sheets[1].hyperlinks[&(2, 0)].location, "A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(3, 0)].location, "Data!A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(4, 0)].location, "Data!A9");

    // Save #1 (InsertRows)
    let r1 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #1 (InsertRows)");
    r1.apply_to(&mut wb);
    assert!(wb.biff8_row_ops.is_empty());
    assert_disk_links("Data!A10", "#Data!$A$10:$B$13");
    let (re1, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(re1.sheets[1].hyperlinks, wb.sheets[1].hyperlinks);

    // 2. Undo after Save #1 -> must revert BOTH Data & Links foreign hyperlinks + push DeleteRows
    assert!(
        stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some(),
        "Undo after Save #1 must succeed"
    );
    assert_eq!(
        wb.biff8_row_ops,
        vec![BiffRowOp::DeleteRows {
            sheet_idx: 0,
            at: 2,
            count: 1
        }]
    );
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "Data!A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(1, 0)].location, "#Data!$A$9:$B$12");
    assert_eq!(wb.sheets[1].hyperlinks[&(2, 0)].location, "A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(3, 0)].location, "Data!A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(4, 0)].location, "Data!A9");

    // Save #2 (Undo -> DeleteRows)
    let r2 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #2 (Undo -> DeleteRows)");
    r2.apply_to(&mut wb);
    assert!(wb.biff8_row_ops.is_empty());
    assert_disk_links("Data!A9", "#Data!$A$9:$B$12");
    let (re2, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(re2.sheets[1].hyperlinks, wb.sheets[1].hyperlinks);

    // 3. Redo after Save #2 -> must re-apply BOTH Data & Links foreign hyperlinks + push InsertRows
    assert!(
        stack.redo_workbook(&mut wb, |_, _, _, _| true).is_some(),
        "Redo after Save #2 must succeed"
    );
    assert_eq!(
        wb.biff8_row_ops,
        vec![BiffRowOp::InsertRows {
            sheet_idx: 0,
            at: 2,
            count: 1
        }]
    );
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "Data!A10");
    assert_eq!(wb.sheets[1].hyperlinks[&(1, 0)].location, "#Data!$A$10:$B$13");
    assert_eq!(wb.sheets[1].hyperlinks[&(2, 0)].location, "A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(3, 0)].location, "Data!A9");
    assert_eq!(wb.sheets[1].hyperlinks[&(4, 0)].location, "Data!A9");

    // Save #3 (Redo -> InsertRows)
    let r3 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #3 (Redo -> InsertRows)");
    r3.apply_to(&mut wb);
    assert!(wb.biff8_row_ops.is_empty());
    assert_disk_links("Data!A10", "#Data!$A$10:$B$13");
    let (re3, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(re3.sheets[1].hyperlinks, wb.sheets[1].hyperlinks);

    // Save #4 (subsequent scalar edit) confirms full metadata parity on disk
    wb.sheets[0].set(0, 0, txt("Header-After-Undo-Redo"));
    let r4 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #4 (scalar after Redo)");
    r4.apply_to(&mut wb);
    assert_eq!(read_cfb_stream(&path, OPAQUE_STREAM), OPAQUE_PAYLOAD);
    assert_disk_links("Data!A10", "#Data!$A$10:$B$13");
}

#[test]
fn lowercase_cross_sheet_link_matches_in_memory_and_on_disk_after_insert() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lowercase.xls");
    let mut seed = Workbook::new_blank();
    seed.sheets[0].name = "Data".into();
    seed.sheets[0].set(8, 0, num(9.0));
    let mut links = Sheet::new("Links");
    for (r, location) in [(0, "Data!a9"), (1, "#Data!$a$9:$b$19")] {
        links.set(r, 0, txt("Jump"));
        links.hyperlinks.insert(
            (r, 0),
            Hyperlink {
                location: location.into(),
                ..Default::default()
            },
        );
    }
    seed.sheets.push(links);
    write_native_biff8_fixture(&path, &seed);
    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(wb.sheets[1].hyperlinks[&(0, 0)].location, "Data!a9");
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 8, n: 1 });
    xlsx::save_atomic_with_receipt(&path, &wb)
        .unwrap()
        .apply_to(&mut wb);
    let (disk, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(disk.sheets[1].hyperlinks, wb.sheets[1].hyperlinks);
    assert_eq!(disk.sheets[1].hyperlinks[&(0, 0)].location, "Data!A10");
    assert_eq!(
        disk.sheets[1].hyperlinks[&(1, 0)].location,
        "#Data!$A$10:$B$20"
    );
}

#[test]
fn deleting_link_target_then_saving_and_undoing_restores_exact_internal_locations() {
    use sheetcore::undo::{UndoStack, snapshot_structure};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("undo-link-target.xls");
    let mut seed = Workbook::new_blank();
    seed.sheets[0].name = "Data".into();
    seed.sheets[0].set(9, 0, num(10.0));
    let mut links = Sheet::new("Links");
    for (r, location) in [(0, "Data!A9"), (1, "#Data!$A$9:$B$12"), (2, "Data!C10")] {
        links.set(r, 0, txt("Jump"));
        links.hyperlinks.insert(
            (r, 0),
            Hyperlink {
                location: location.into(),
                ..Default::default()
            },
        );
    }
    seed.sheets.push(links);
    write_native_biff8_fixture(&path, &seed);
    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    let original_links = wb.sheets[1].hyperlinks.clone();
    let mut history = UndoStack::new();
    let op = Structural::DeleteRows { at: 8, n: 1 };
    let before = snapshot_structure(&wb, 0, &op);
    apply_structural_wb(&mut wb, 0, &op);
    let after = before.capture_after(&wb);
    history.push_structure("删除目标行", before, after, (0, 8, 0));
    let deleted_links = wb.sheets[1].hyperlinks.clone();
    xlsx::save_atomic_with_receipt(&path, &wb)
        .unwrap()
        .apply_to(&mut wb);
    assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[1].hyperlinks, original_links);
    let mut unrelated = wb.clone();
    unrelated.sheets[1]
        .hyperlinks
        .get_mut(&(0, 0))
        .unwrap()
        .location = "Data!B9".into();
    // Undo restores links, but a link edited afterwards is saved as edited.
    let previous = std::fs::read(&path).unwrap();
    xlsx::save_atomic_with_receipt(&path, &unrelated).unwrap();
    let (edited, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(edited.sheets[1].hyperlinks, unrelated.sheets[1].hyperlinks);
    std::fs::write(&path, &previous).unwrap();
    let mut external = wb.clone();
    let changed = external.sheets[1].hyperlinks.get_mut(&(0, 0)).unwrap();
    changed.external = true;
    changed.target = "https://example.com/other.xls".into();
    xlsx::save_atomic_with_receipt(&path, &external).unwrap();
    let (edited, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(edited.sheets[1].hyperlinks, external.sheets[1].hyperlinks);
    std::fs::write(&path, &previous).unwrap();
    xlsx::save_atomic_with_receipt(&path, &wb)
        .unwrap()
        .apply_to(&mut wb);
    let (disk, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(disk.sheets[1].hyperlinks, original_links);
    assert_eq!(disk.sheets[0].value(9, 0), Value::Number(10.0));
    assert!(history.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    xlsx::save_atomic_with_receipt(&path, &wb)
        .unwrap()
        .apply_to(&mut wb);
    assert_eq!(
        xlsx::load_diag(&path).unwrap().0.sheets[1].hyperlinks,
        deleted_links
    );
    assert_eq!(read_cfb_stream(&path, OPAQUE_STREAM), OPAQUE_PAYLOAD);
}
