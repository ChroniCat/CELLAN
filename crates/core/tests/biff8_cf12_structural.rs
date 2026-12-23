//! Integration tests for Phase 1 BIFF8 `CONDFMT12 (0x0879)` / `CF12 (0x087A)` /
//! `CFEX (0x087B, fIsCF12 != 0)` structural row relocation (`InsertRows` / `DeleteRows`):
//! - Synthetic `CONDFMT12` + `CF12` (`CellIs`, `Expression`, `ColorScale`/`CFGradient`,
//!   `DataBar`/`CFDatabar`, `Filter`/`CFFilter`, `IconSet`/`CFMultistate`, `rgce3`/`fmlaActive`,
//!   both `cbDxf == 0` 6-byte `DXFN12` and `cbDxf > 0` with `DXFNumUsr` + `XFProps`,
//!   Excel `PtgRefN`/`PtgAreaN` and WPS `PtgRef`/`PtgArea` relative tokens) + `CFEX(fIsCF12!=0)`;
//! - Cross-sheet 3D references inside `CF12` formulas & `CFVO` formulas;
//! - `CONTINUE (0x003C)` splitting on `CONDFMT12` and `CF12`;
//! - Strict fail-closed guards for malformed/truncated/orphan/overflow/`ContinueFrt12` payloads;
//! - Real `features.xls` (`CF12` ColorScale) end-to-end `InsertRows` + `DeleteRows`;
//! - Real-structure probe against an isolated temp copy of `F:\两机共享\货柜跟踪表.xls`'s
//!   `/Workbook` stream (read-only source, zero business files committed).

use std::io::{Read, Seek, Write};
use std::path::Path;

use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::{xls_write, xlsx};

const CONTINUE: u16 = 0x003C;
const CONDFMT: u16 = 0x01B0;
const CF: u16 = 0x01B1;
const CONDFMT12: u16 = 0x0879;
const CF12: u16 = 0x087A;
const CFEX: u16 = 0x087B;
const CONTINUE_FRT12: u16 = 0x087F;

const OPAQUE_STORAGE: &str = "/MsoDataStore";
const OPAQUE_STREAM: &str = "/MsoDataStore/Item1";
const OPAQUE_PAYLOAD: &[u8] = b"CELLAN-CF12-STRUCT-TEST-V1";

fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn fml(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn write_native_biff8_fixture(path: &Path, wb: &Workbook) {
    xls_write::write(path, wb).expect("xls_write fixture");
    // Ensure Globals contains a valid RECALCID (0x01C1) record required by biff8_native when
    // formulas exist, shifting all BOUNDSHEET.lbPlyPos offsets accordingly.
    let mut stream = read_workbook_stream(path);
    let mut boundsheets: Vec<(usize, usize)> = Vec::new();
    let mut p = 0usize;
    let mut has_recalc_id = false;
    let mut globals_eof = None;
    while p + 4 <= stream.len() {
        let id = u16le(&stream, p);
        let len = usize::from(u16le(&stream, p + 2));
        if id == 0x0085 && len >= 8 {
            boundsheets.push((p + 4, u32le(&stream, p + 4) as usize));
        } else if id == 0x01C1 {
            has_recalc_id = true;
        } else if id == 0x000A {
            globals_eof = Some(p);
            break;
        }
        p += 4 + len;
    }
    if !has_recalc_id {
        let eof_pos = globals_eof.expect("Globals EOF not found");
        // RECALCID (0x01C1): rt(2) + grbitFrt(2) + dwBuild(4) = 8B body (+ 4B header = 12B)
        let mut rec = Vec::with_capacity(12);
        rec.extend_from_slice(&0x01C1u16.to_le_bytes());
        rec.extend_from_slice(&8u16.to_le_bytes());
        rec.extend_from_slice(&0x01C1u16.to_le_bytes());
        rec.extend_from_slice(&0u16.to_le_bytes());
        rec.extend_from_slice(&1u32.to_le_bytes());
        for &(off, old_pos) in &boundsheets {
            let new_pos = (old_pos + rec.len()) as u32;
            stream[off..off + 4].copy_from_slice(&new_pos.to_le_bytes());
        }
        stream.splice(eof_pos..eof_pos, rec);
        write_workbook_stream(path, &stream);
    }

    let mut cf = cfb::open_rw(path).expect("open cfb rw");
    cf.create_storage(OPAQUE_STORAGE)
        .expect("create opaque storage");
    {
        let mut s = cf.create_stream(OPAQUE_STREAM).expect("create opaque stream");
        s.write_all(OPAQUE_PAYLOAD).expect("write opaque");
    }
    cf.flush().expect("flush cfb");
}

fn read_workbook_stream(path: &Path) -> Vec<u8> {
    let mut cf = cfb::open(path).expect("open cfb");
    let part = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    let mut buf = Vec::new();
    cf.open_stream(part)
        .expect("open workbook stream")
        .read_to_end(&mut buf)
        .expect("read workbook stream");
    buf
}

fn write_workbook_stream(path: &Path, data: &[u8]) {
    let mut cf = cfb::open_rw(path).expect("open cfb rw");
    let part = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    {
        let mut s = cf.open_stream(part).expect("open workbook stream rw");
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

    let mut boundsheets: Vec<(usize, usize)> = Vec::new();
    let mut p = 0usize;
    while p + 4 <= stream.len() {
        let id = u16le(&stream, p);
        let len = usize::from(u16le(&stream, p + 2));
        if id == 0x0085 && len >= 8 {
            let pos = u32le(&stream, p + 4) as usize;
            boundsheets.push((p + 4, pos));
        }
        p += 4 + len;
        if id == 0x000A {
            break;
        }
    }
    assert!(ws_idx < boundsheets.len(), "worksheet index out of range");

    let ws_start = boundsheets[ws_idx].1;
    let mut q = ws_start;
    let mut depth = 0usize;
    let mut eof_pos = None;
    while q + 4 <= stream.len() {
        let id = u16le(&stream, q);
        let len = usize::from(u16le(&stream, q + 2));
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

    let mut payload = Vec::new();
    for (id, body) in extra_recs {
        assert!(body.len() <= 8224, "injected record exceeds BIFF8 limit");
        payload.extend_from_slice(&id.to_le_bytes());
        payload.extend_from_slice(&(body.len() as u16).to_le_bytes());
        payload.extend_from_slice(body);
    }
    let delta = payload.len();

    for &(field_off, old_pos) in &boundsheets {
        if old_pos > insert_at {
            let new_pos = (old_pos + delta) as u32;
            stream[field_off..field_off + 4].copy_from_slice(&new_pos.to_le_bytes());
        }
    }

    stream.splice(insert_at..insert_at, payload);
    write_workbook_stream(path, &stream);
}

/// Extract all top-level `(record_id, body)` records from worksheet `ws_idx`.
fn sheet_top_records(stream: &[u8], ws_idx: usize) -> Vec<(u16, Vec<u8>)> {
    let mut boundsheets = Vec::new();
    let mut p = 0usize;
    while p + 4 <= stream.len() {
        let id = u16le(stream, p);
        let len = usize::from(u16le(stream, p + 2));
        if id == 0x0085 && len >= 8 {
            boundsheets.push(u32le(stream, p + 4) as usize);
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
        let id = u16le(stream, q);
        let len = usize::from(u16le(stream, q + 2));
        let body = stream[q + 4..q + 4 + len].to_vec();
        q += 4 + len;
        if id == 0x0809 {
            depth += 1;
            if depth == 1 {
                out.push((id, body));
            }
        } else if id == 0x000A {
            depth -= 1;
            if depth == 0 {
                out.push((id, body));
                break;
            }
        } else if depth == 1 {
            out.push((id, body));
        }
    }
    out
}

/// Locate the `ixti` in `EXTERNSHEET (0x0017)` pointing to single self-book sheet `sheet_idx`.
fn find_self_ixti(stream: &[u8], sheet_idx: i16) -> u16 {
    let mut p = 0usize;
    let mut supbook_idx = 0u16;
    let mut self_sb = None;
    let mut externs: Vec<(u16, i16, i16)> = Vec::new();
    while p + 4 <= stream.len() {
        let id = u16le(stream, p);
        let len = usize::from(u16le(stream, p + 2));
        let body = &stream[p + 4..p + 4 + len];
        p += 4 + len;
        match id {
            0x000A => break,
            0x01AE => {
                if body.len() == 4 && u16le(body, 2) == 0x0401 {
                    self_sb = Some(supbook_idx);
                }
                supbook_idx += 1;
            }
            0x0017 => {
                let c = usize::from(u16le(body, 0));
                for k in 0..c {
                    let at = 2 + k * 6;
                    externs.push((
                        u16le(body, at),
                        u16le(body, at + 2) as i16,
                        u16le(body, at + 4) as i16,
                    ));
                }
            }
            _ => {}
        }
    }
    let sb = self_sb.expect("self SUPBOOK not found");
    externs
        .iter()
        .position(|&(s, f, l)| s == sb && f == sheet_idx && l == sheet_idx)
        .expect("matching EXTERNSHEET ixti not found") as u16
}

// ============================================================================
// MS-XLS Binary Builders for CONDFMT / CONDFMT12 / CF12 / CFEX / Ptgs
// ============================================================================

fn push_ref8u(out: &mut Vec<u8>, (r1, r2, c1, c2): (u16, u16, u16, u16)) {
    out.extend_from_slice(&r1.to_le_bytes());
    out.extend_from_slice(&r2.to_le_bytes());
    out.extend_from_slice(&c1.to_le_bytes());
    out.extend_from_slice(&c2.to_le_bytes());
}

fn bbox_of(ranges: &[(u16, u16, u16, u16)]) -> (u16, u16, u16, u16) {
    let mut br1 = u16::MAX;
    let mut br2 = 0u16;
    let mut bc1 = u16::MAX;
    let mut bc2 = 0u16;
    for &(r1, r2, c1, c2) in ranges {
        br1 = br1.min(r1);
        br2 = br2.max(r2);
        bc1 = bc1.min(c1);
        bc2 = bc2.max(c2);
    }
    (br1, br2, bc1, bc2)
}

fn build_condfmt(nid: u16, ccf: u16, ranges: &[(u16, u16, u16, u16)]) -> Vec<u8> {
    let bb = bbox_of(ranges);
    let mut out = Vec::with_capacity(14 + ranges.len() * 8);
    out.extend_from_slice(&ccf.to_le_bytes());
    out.extend_from_slice(&(nid << 1).to_le_bytes());
    push_ref8u(&mut out, bb);
    out.extend_from_slice(&(ranges.len() as u16).to_le_bytes());
    for &r in ranges {
        push_ref8u(&mut out, r);
    }
    out
}

fn build_minimal_cf_cellis_gt_zero() -> Vec<u8> {
    // ct=1 (CellIs), cp=5 (Greater), cbf1=3 (PtgInt 0), cbf2=0, empty DXFN (6B)
    let mut out = Vec::new();
    out.push(1);
    out.push(5);
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0x803F_FFFFu32.to_le_bytes()); // DXFN flags1 (no blocks)
    out.extend_from_slice(&0x8002u16.to_le_bytes()); // DXFN flags2
    out.extend_from_slice(&[0x1E, 0x00, 0x00]); // PtgInt(0)
    out
}

fn build_condfmt12(nid: u16, ccf: u16, ranges: &[(u16, u16, u16, u16)]) -> Vec<u8> {
    let bb = bbox_of(ranges);
    let mut out = Vec::with_capacity(26 + ranges.len() * 8);
    // FrtRefHeaderU (12B)
    out.extend_from_slice(&CONDFMT12.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // grbitFrt (fRef=1)
    push_ref8u(&mut out, bb);
    // ccf(2) + grbit(2) + refBound(8) + SqRefU
    out.extend_from_slice(&ccf.to_le_bytes());
    out.extend_from_slice(&(nid << 1).to_le_bytes());
    push_ref8u(&mut out, bb);
    out.extend_from_slice(&(ranges.len() as u16).to_le_bytes());
    for &r in ranges {
        push_ref8u(&mut out, r);
    }
    out
}

fn build_cfex_cf12(hdr_ref: (u16, u16, u16, u16), nid: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(18);
    out.extend_from_slice(&CFEX.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // grbitFrt
    push_ref8u(&mut out, hdr_ref);
    out.extend_from_slice(&1u32.to_le_bytes()); // fIsCF12 = 1
    out.extend_from_slice(&nid.to_le_bytes());
    out
}

fn build_cfex_non_cf12(hdr_ref: (u16, u16, u16, u16), nid: u16, icf: u16, priority: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(43);
    out.extend_from_slice(&CFEX.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    push_ref8u(&mut out, hdr_ref);
    out.extend_from_slice(&0u32.to_le_bytes()); // fIsCF12 = 0
    out.extend_from_slice(&nid.to_le_bytes());
    out.extend_from_slice(&icf.to_le_bytes());
    out.push(5); // cp = Greater
    out.push(0); // iTemplate = 0
    out.extend_from_slice(&priority.to_le_bytes());
    out.push(0x02); // grbit (stopIfTrue)
    out.push(0); // fHasDxf = 0
    out.push(16); // cbTemplateParm = 16
    out.extend_from_slice(&[0u8; 16]);
    out
}

/// Build a `DXFN12` payload (`DXFN` with `DXFNumUsr` + `DXFPat` + 1 `XFProp` color).
fn build_dxfn12_with_numusr_and_xfprops(fmt_ascii: &str) -> Vec<u8> {
    let mut inner = Vec::new();
    // flags1: FLAG_NFMT (1<<25) | FLAG_PATT (1<<29) | base
    let flags1: u32 = 0x803F_FFFF | (1 << 25) | (1 << 29);
    // flags2: bit 0 = 1 (DXFNumUsr)
    let flags2: u16 = 0x8001;
    inner.extend_from_slice(&flags1.to_le_bytes());
    inner.extend_from_slice(&flags2.to_le_bytes());
    // DXFNumUsr: cb(u16, includes cb) + XLUnicodeString(cch:u16 + flags:u8 + chars)
    let cb = (2 + 3 + fmt_ascii.len()) as u16;
    inner.extend_from_slice(&cb.to_le_bytes());
    inner.extend_from_slice(&(fmt_ascii.len() as u16).to_le_bytes());
    inner.push(0); // compressed ASCII
    inner.extend_from_slice(fmt_ascii.as_bytes());
    // DXFPat (4B)
    inner.extend_from_slice(&[0x00, 0x04, 0xC0, 0x16]);
    // XFProps header (8B) + 1 XFProp (20B)
    inner.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF, 0x00, 0x00, 0x01, 0x00]);
    let mut prop = [0u8; 20];
    prop[0..2].copy_from_slice(&5u16.to_le_bytes()); // XFPROP_FILL_BG
    prop[2..4].copy_from_slice(&20u16.to_le_bytes()); // cb=20
    prop[4..6].copy_from_slice(&2u16.to_le_bytes()); // RGB
    prop[8..12].copy_from_slice(&[0xFF, 0xC7, 0xCE, 0xFF]);
    inner.extend_from_slice(&prop);

    let mut dxf = Vec::with_capacity(4 + inner.len());
    dxf.extend_from_slice(&(inner.len() as u32).to_le_bytes());
    dxf.extend_from_slice(&inner);
    dxf
}

fn build_dxfn12_empty() -> Vec<u8> {
    // MS-XLS §2.5.94: when cbDxf == 0, DXFN12 is 6 bytes (cbDxf(4)=0 + reserved(2)=0)
    vec![0u8; 6]
}

fn build_cf12(
    ct: u8,
    cp: u8,
    dxf12: &[u8],
    rgce1: &[u8],
    rgce2: &[u8],
    rgce3: &[u8],
    priority: u16,
    template: u16,
    rgb_ct: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    // FrtHeader (12B)
    out.extend_from_slice(&CF12.to_le_bytes());
    out.extend_from_slice(&[0u8; 10]);
    out.push(ct);
    out.push(cp);
    out.extend_from_slice(&(rgce1.len() as u16).to_le_bytes());
    out.extend_from_slice(&(rgce2.len() as u16).to_le_bytes());
    out.extend_from_slice(dxf12);
    out.extend_from_slice(rgce1);
    out.extend_from_slice(rgce2);
    out.extend_from_slice(&(rgce3.len() as u16).to_le_bytes());
    out.extend_from_slice(rgce3);
    out.push(0x01); // flags
    out.extend_from_slice(&priority.to_le_bytes());
    out.extend_from_slice(&template.to_le_bytes());
    out.push(16); // cbTemplateParm = 16
    out.extend_from_slice(&[0u8; 16]); // rgbTemplateParms
    out.extend_from_slice(rgb_ct);
    out
}

fn ptg_ref(op: u8, rw: u16, col: u16, row_rel: bool, col_rel: bool) -> [u8; 5] {
    let cw = (col & 0x00FF)
        | if col_rel { 0x4000 } else { 0 }
        | if row_rel { 0x8000 } else { 0 };
    [
        op,
        rw as u8,
        (rw >> 8) as u8,
        cw as u8,
        (cw >> 8) as u8,
    ]
}

fn ptg_area(
    op: u8,
    r1: u16,
    r2: u16,
    c1: u16,
    c2: u16,
    r1_rel: bool,
    r2_rel: bool,
    c1_rel: bool,
    c2_rel: bool,
) -> [u8; 9] {
    let c1w = (c1 & 0x00FF)
        | if c1_rel { 0x4000 } else { 0 }
        | if r1_rel { 0x8000 } else { 0 };
    let c2w = (c2 & 0x00FF)
        | if c2_rel { 0x4000 } else { 0 }
        | if r2_rel { 0x8000 } else { 0 };
    [
        op,
        r1 as u8,
        (r1 >> 8) as u8,
        r2 as u8,
        (r2 >> 8) as u8,
        c1w as u8,
        (c1w >> 8) as u8,
        c2w as u8,
        (c2w >> 8) as u8,
    ]
}

fn ptg_ref3d(op: u8, ixti: u16, rw: u16, col: u16) -> [u8; 7] {
    [
        op,
        ixti as u8,
        (ixti >> 8) as u8,
        rw as u8,
        (rw >> 8) as u8,
        col as u8,
        (col >> 8) as u8,
    ]
}

fn push_cfvo_formula(out: &mut Vec<u8>, rgce: &[u8]) {
    out.push(0x07); // Formula
    out.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
    out.extend_from_slice(rgce);
}

fn push_cfvo_num(out: &mut Vec<u8>, cfvo_type: u8, val: f64) {
    out.push(cfvo_type);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&val.to_le_bytes());
}

fn build_cf_gradient(f_min: &[u8], f_max: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    // unused(2) + reserved(1) + cInterp(1)=3 + cGrad(1)=3 + flags(1)=3
    out.extend_from_slice(&[0x00, 0x00, 0x00, 3, 3, 3]);
    push_cfvo_formula(&mut out, f_min);
    out.extend_from_slice(&0.0f64.to_le_bytes()); // numDomain
    push_cfvo_num(&mut out, 0x05, 50.0); // Percentile 50
    out.extend_from_slice(&0.5f64.to_le_bytes());
    push_cfvo_formula(&mut out, f_max);
    out.extend_from_slice(&1.0f64.to_le_bytes());
    // 3 * CFGradientItem (numGrange(8) + CFColor(16))
    for (g, rgb) in [
        (0.0f64, [0xF8u8, 0x69, 0x6B, 0xFF]),
        (0.5f64, [0xFFu8, 0xEB, 0x84, 0xFF]),
        (1.0f64, [0x63u8, 0xBE, 0x7B, 0xFF]),
    ] {
        out.extend_from_slice(&g.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes()); // xclrType=RGB
        out.extend_from_slice(&rgb);
        out.extend_from_slice(&0.0f64.to_le_bytes()); // tint
    }
    out
}

fn build_cf_databar(f_min: &[u8], f_max: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    // unused(2) + reserved(1) + flags(1) + iPercentMin(1)=0 + iPercentMax(1)=100
    out.extend_from_slice(&[0, 0, 0, 0, 0, 100]);
    // CFColor (16B)
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&[0x63, 0x8E, 0xC6, 0xFF]);
    out.extend_from_slice(&0.0f64.to_le_bytes());
    push_cfvo_formula(&mut out, f_min);
    push_cfvo_formula(&mut out, f_max);
    out
}

fn build_cf_filter(top: bool, percent: bool, rank: u16) -> Vec<u8> {
    let flags = u8::from(top) | (u8::from(percent) << 1);
    let mut out = vec![0, 0, 0, flags];
    out.extend_from_slice(&rank.to_le_bytes());
    out
}

fn build_cf_multistate(f_mid: &[u8], f_hi: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    // unused(2) + reserved(1) + cStates(1)=3 + iIconSet(1)=3 + flags(1)=0
    out.extend_from_slice(&[0, 0, 0, 3, 3, 0]);
    push_cfvo_num(&mut out, 0x04, 0.0);
    out.extend_from_slice(&[1, 0, 0, 0, 0]); // fEqual=1 + unused(4)
    push_cfvo_formula(&mut out, f_mid);
    out.extend_from_slice(&[1, 0, 0, 0, 0]);
    push_cfvo_formula(&mut out, f_hi);
    out.extend_from_slice(&[1, 0, 0, 0, 0]);
    out
}

/// Coalesce consecutive `CONTINUE (0x003C)` records attached to `CONDFMT12` or `CF12` in a
/// sheet top-level record list.
fn coalesce_records(recs: &[(u16, Vec<u8>)]) -> Vec<(u16, Vec<u8>)> {
    let mut out: Vec<(u16, Vec<u8>)> = Vec::new();
    for (id, body) in recs {
        if *id == CONTINUE
            && let Some(prev) = out.last_mut()
            && matches!(prev.0, CONDFMT12 | CF12)
        {
            prev.1.extend_from_slice(body);
            continue;
        }
        out.push((*id, body.clone()));
    }
    out
}

/// Parse `(f1, f2, f3, cfvo_formulas)` from a valid `CF12` body for test assertions.
fn extract_cf12_formulas(body: &[u8]) -> (u8, Vec<u8>, Vec<u8>, Vec<u8>, Vec<Vec<u8>>) {
    let ct = body[12];
    let cce1 = usize::from(u16le(body, 14));
    let cce2 = usize::from(u16le(body, 16));
    let cb_dxf = u32le(body, 18) as usize;
    let mut pos = if cb_dxf == 0 { 24 } else { 22 + cb_dxf };
    let f1 = body[pos..pos + cce1].to_vec();
    pos += cce1;
    let f2 = body[pos..pos + cce2].to_vec();
    pos += cce2;
    let cce3 = usize::from(u16le(body, pos));
    pos += 2;
    let f3 = body[pos..pos + cce3].to_vec();
    pos += cce3;
    let cb_tp = usize::from(body[pos + 5]);
    pos += 6 + cb_tp;

    let read_cfvo = |p: &mut usize| -> Option<Vec<u8>> {
        let t = body[*p];
        *p += 1;
        let cce = usize::from(u16le(body, *p));
        *p += 2;
        let rg = body[*p..*p + cce].to_vec();
        *p += cce;
        if cce == 0 && !matches!(t, 0x02 | 0x03 | 0x07) {
            *p += 8;
        }
        (cce > 0).then_some(rg)
    };

    let mut cfvos = Vec::new();
    match ct {
        3 => {
            let ci = usize::from(body[pos + 3]);
            pos += 6;
            for _ in 0..ci {
                if let Some(f) = read_cfvo(&mut pos) {
                    cfvos.push(f);
                }
                pos += 8;
            }
        }
        4 => {
            pos += 22;
            for _ in 0..2 {
                if let Some(f) = read_cfvo(&mut pos) {
                    cfvos.push(f);
                }
            }
        }
        6 => {
            let cs = usize::from(body[pos + 3]);
            pos += 6;
            for _ in 0..cs {
                if let Some(f) = read_cfvo(&mut pos) {
                    cfvos.push(f);
                }
                pos += 5;
            }
        }
        _ => {}
    }
    (ct, f1, f2, f3, cfvos)
}

fn make_two_sheet_workbook() -> Workbook {
    let mut wb = Workbook::new_blank();
    let mut s0 = Sheet::new("Main");
    for r in 0..16u32 {
        s0.set(r, 0, num((r + 1) as f64 * 10.0));
        s0.set(r, 1, txt(&format!("row_{r}")));
        s0.set(r, 2, num((r + 1) as f64 * 5.0));
    }
    s0.set(1, 7, num(20.0)); // H2 (row 1, col 7)
    s0.set(9, 7, num(90.0)); // H10 (row 9, col 7)
    // Seed a cross-sheet formula so Globals has EXTERNSHEET entries for both Main & Params.
    s0.set(0, 8, fml("=Params!$B$6+Main!$H$2"));

    let mut s1 = Sheet::new("Params");
    for r in 0..10u32 {
        s1.set(r, 1, num((r + 1) as f64 * 100.0));
    }
    s1.set(0, 0, fml("=Main!$H$10"));

    wb.sheets = vec![s0, s1];
    wb
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn condfmt12_and_cf12_all_types_insert_and_delete_rows_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cf12_all_types.xls");
    let wb_init = make_two_sheet_workbook();
    write_native_biff8_fixture(&path, &wb_init);

    let base_stream = read_workbook_stream(&path);
    let ixti_main = find_self_ixti(&base_stream, 0);
    let ixti_params = find_self_ixti(&base_stream, 1);

    let dxf_rich = build_dxfn12_with_numusr_and_xfprops("#,##0.00");
    let dxf_empty = build_dxfn12_empty();

    // 1. CONDFMT12 (nid=10, ccf=2, multi-range: A5:A10 (4..9, 0) & A13:A15 (12..14, 0))
    let cm12_multi = build_condfmt12(10, 2, &[(4, 9, 0, 0), (12, 14, 0, 0)]);
    //   CF12 #1: CellIs Between $H$2 (row 1) and $H$10 (row 9)
    let cf12_cellis = build_cf12(
        1,
        1,
        &dxf_rich,
        &ptg_ref(0x44, 1, 7, false, false),
        &ptg_ref(0x44, 9, 7, false, false),
        &[],
        1,
        0,
        &[],
    );
    //   CF12 #2: Expression combining PtgRefN(dr=-1) + PtgAreaN(-1..+5) + PtgRef($H$10) + PtgRef3d(Params!$B$6)
    //            PLUS non-empty rgce3 (fmlaActive = $H$10)!
    let mut expr_f1 = Vec::new();
    expr_f1.extend_from_slice(&ptg_ref(0x4C, 0xFFFF, 0, true, false)); // PtgRefN dr=-1
    expr_f1.extend_from_slice(&ptg_ref(0x44, 9, 7, false, false)); // $H$10
    expr_f1.push(0x03); // +
    expr_f1.extend_from_slice(&ptg_area(0x2D, 0xFFFF, 5, 0, 0, true, true, false, false)); // PtgAreaN -1..+5
    expr_f1.extend_from_slice(&[0x19, 0x10, 0x00, 0x00]); // PtgAttrSum
    expr_f1.push(0x03); // +
    expr_f1.extend_from_slice(&ptg_ref3d(0x5A, ixti_params, 5, 1)); // Params!$B$6
    expr_f1.push(0x0D); // >
    let cf12_expr = build_cf12(
        2,
        0,
        &dxf_rich,
        &expr_f1,
        &[],
        &ptg_ref(0x44, 9, 7, false, false), // rgce3 ($H$10)
        2,
        1,
        &[],
    );

    // 2. CONDFMT12 (nid=11, ccf=1, C5:C10) + CF12 ColorScale (ct=3, cbDxf=0 -> 6B DXFN12)
    let cm12_cs = build_condfmt12(11, 1, &[(4, 9, 2, 2)]);
    let cf12_cs = build_cf12(
        3,
        0,
        &dxf_empty,
        &[],
        &[],
        &[],
        3,
        2,
        &build_cf_gradient(
            &ptg_ref3d(0x5A, ixti_main, 1, 7), // Main!$H$2
            &ptg_ref3d(0x5A, ixti_main, 9, 7), // Main!$H$10
        ),
    );

    // 3. CONDFMT12 (nid=12, ccf=1, D5:D10) + CF12 DataBar (ct=4, cbDxf=0)
    let cm12_db = build_condfmt12(12, 1, &[(4, 9, 3, 3)]);
    let cf12_db = build_cf12(
        4,
        0,
        &dxf_empty,
        &[],
        &[],
        &[],
        4,
        3,
        &build_cf_databar(
            &ptg_ref3d(0x5A, ixti_main, 1, 7),
            &ptg_ref3d(0x5A, ixti_main, 9, 7),
        ),
    );

    // 4. CONDFMT12 (nid=13, ccf=1, E5:E10) + CF12 Top10 Filter (ct=5)
    let cm12_flt = build_condfmt12(13, 1, &[(4, 9, 4, 4)]);
    let cf12_flt = build_cf12(
        5,
        0,
        &dxf_rich,
        &[],
        &[],
        &[],
        5,
        5,
        &build_cf_filter(true, true, 10),
    );

    // 5. CONDFMT12 (nid=14, ccf=1, F5:F10) + CF12 IconSet (ct=6, cbDxf=0)
    let cm12_ic = build_condfmt12(14, 1, &[(4, 9, 5, 5)]);
    let cf12_ic = build_cf12(
        6,
        0,
        &dxf_empty,
        &[],
        &[],
        &[],
        6,
        4,
        &build_cf_multistate(
            &ptg_ref3d(0x5A, ixti_main, 1, 7),
            &ptg_ref3d(0x5A, ixti_main, 9, 7),
        ),
    );

    // 6. Classic CONDFMT (nid=15, B5:B11) + CF + CFEx(0) + WPS-style CFEx(fIsCF12=1, hdrRef=(0,0,0,0))
    //    + WPS-style CF12 using PtgRef(0x44, rw=0, rRel=1) and PtgArea(0x25, -1..+5, rRel=(1,1))!
    let cm_classic = build_condfmt(15, 1, &[(4, 10, 1, 1)]);
    let cf_classic = build_minimal_cf_cellis_gt_zero();
    let cfex_non = build_cfex_non_cf12((4, 10, 1, 1), 15, 0, 7);
    let cfex_wps_cf12 = build_cfex_cf12((0, 0, 0, 0), 15);
    let mut wps_f1 = Vec::new();
    wps_f1.extend_from_slice(&ptg_ref(0x44, 0, 0, true, true)); // WPS PtgRef relative offset (0, 0)!
    wps_f1.extend_from_slice(&ptg_area(0x25, 0xFFFF, 5, 0xFF, 0xFF, true, true, true, true)); // WPS PtgArea (-1..+5)
    wps_f1.extend_from_slice(&[0x19, 0x10, 0x00, 0x00]); // PtgAttrSum
    wps_f1.push(0x0D); // >
    let cf12_wps = build_cf12(2, 0, &dxf_rich, &wps_f1, &[], &[], 8, 8, &[]);

    // 7. Extra CONDFMT12 (nid=16, G2:G2 row 1 only) + standalone CFEx(fIsCF12=1, nid=17, H2:H2)
    //    to test full wipe-out of BOTH CONDFMT12+CF12 and standalone CFEx(fIsCF12=1)+CF12 on DeleteRows!
    let cm12_drop = build_condfmt12(16, 1, &[(1, 1, 6, 6)]);
    let cf12_drop = build_cf12(
        1,
        5,
        &dxf_rich,
        &[0x1E, 0x05, 0x00],
        &[],
        &[],
        9,
        0,
        &[],
    );
    let cfex_drop = build_cfex_cf12((1, 1, 7, 7), 17);
    let cf12_cfex_drop = build_cf12(
        1,
        5,
        &dxf_empty,
        &[0x1E, 0x09, 0x00],
        &[],
        &[],
        10,
        0,
        &[],
    );

    inject_records_before_sheet_eof(
        &path,
        0,
        &[
            (CONDFMT, cm_classic),
            (CF, cf_classic),
            (CONDFMT12, cm12_multi),
            (CF12, cf12_cellis),
            (CF12, cf12_expr),
            (CONDFMT12, cm12_cs),
            (CF12, cf12_cs),
            (CONDFMT12, cm12_db),
            (CF12, cf12_db),
            (CONDFMT12, cm12_flt),
            (CF12, cf12_flt),
            (CONDFMT12, cm12_ic),
            (CF12, cf12_ic),
            (CONDFMT12, cm12_drop),
            (CF12, cf12_drop),
            (CFEX, cfex_non),
            (CFEX, cfex_wps_cf12),
            (CF12, cf12_wps),
            (CFEX, cfex_drop),
            (CF12, cf12_cfex_drop),
        ],
    );

    // --- Action A: InsertRows { at: 4, n: 2 } on Main ---
    let (mut wb, _diag) = xlsx::load_diag(&path).expect("load_diag");
    assert!(wb.biff8_source.is_some());
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 4, n: 2 });
    let rec = xlsx::save_atomic_with_receipt(&path, &wb).expect("InsertRows save must succeed");
    rec.apply_to(&mut wb);

    let after_ins = read_workbook_stream(&path);
    let recs = coalesce_records(&sheet_top_records(&after_ins, 0));

    let cm12s: Vec<&Vec<u8>> = recs
        .iter()
        .filter_map(|(id, b)| (*id == CONDFMT12).then_some(b))
        .collect();
    assert_eq!(cm12s.len(), 6);
    // Verify multi-range CONDFMT12 (nid=10): FrtRefHeaderU.ref8, refBound, and both sqrefs shifted!
    assert_eq!(
        (u16le(cm12s[0], 4), u16le(cm12s[0], 6), u16le(cm12s[0], 8), u16le(cm12s[0], 10)),
        (6, 16, 0, 0)
    );
    assert_eq!(
        (u16le(cm12s[0], 16), u16le(cm12s[0], 18), u16le(cm12s[0], 20), u16le(cm12s[0], 22)),
        (6, 16, 0, 0)
    );
    assert_eq!(u16le(cm12s[0], 24), 2);
    assert_eq!((u16le(cm12s[0], 26), u16le(cm12s[0], 28)), (6, 11));
    assert_eq!((u16le(cm12s[0], 34), u16le(cm12s[0], 36)), (14, 16));

    // Verify CFEX(fIsCF12=1, nid=15) updated from WPS (0,0,0,0) -> (6,12,1,1) and nid=17 stayed (1,1,7,7)!
    let cfex_cf12: Vec<&Vec<u8>> = recs
        .iter()
        .filter_map(|(id, b)| (*id == CFEX && b.len() == 18 && u32le(b, 12) == 1).then_some(b))
        .collect();
    assert_eq!(cfex_cf12.len(), 2);
    assert_eq!(
        (
            u16le(cfex_cf12[0], 4),
            u16le(cfex_cf12[0], 6),
            u16le(cfex_cf12[0], 8),
            u16le(cfex_cf12[0], 10)
        ),
        (6, 12, 1, 1)
    );
    assert_eq!(
        (
            u16le(cfex_cf12[1], 4),
            u16le(cfex_cf12[1], 6),
            u16le(cfex_cf12[1], 8),
            u16le(cfex_cf12[1], 10)
        ),
        (1, 1, 7, 7)
    );

    // Verify all 9 CF12 formula streams!
    let cf12s: Vec<&Vec<u8>> = recs
        .iter()
        .filter_map(|(id, b)| (*id == CF12).then_some(b))
        .collect();
    assert_eq!(cf12s.len(), 9);

    // CF12[0]: CellIs ($H$2 -> row 1, $H$10 -> row 11)
    let (ct0, f1_0, f2_0, _, _) = extract_cf12_formulas(cf12s[0]);
    assert_eq!(ct0, 1);
    assert_eq!(u16le(&f1_0, 1), 1);
    assert_eq!(u16le(&f2_0, 1), 11);

    // CF12[1]: Expression (PtgRefN dr=-1 -> -3 (0xFFFD), $H$10 -> 11, PtgAreaN -3..+5, Params!$B$6 -> 5, rgce3 $H$10 -> 11)
    let (ct1, f1_1, _, f3_1, _) = extract_cf12_formulas(cf12s[1]);
    assert_eq!(ct1, 2);
    assert_eq!(u16le(&f1_1, 1), 0xFFFD); // dr = -3
    assert_eq!(u16le(&f1_1, 6), 11); // $H$12
    assert_eq!(u16le(&f1_1, 12), 0xFFFD); // PtgAreaN r1 = -3
    assert_eq!(u16le(&f1_1, 14), 5); // PtgAreaN r2 = +5
    assert_eq!(u16le(&f1_1, 28), 5); // Params!$B$6 unchanged
    assert_eq!(u16le(&f3_1, 1), 11); // rgce3 shifted!

    // CF12[2] ColorScale, CF12[3] DataBar, CF12[5] IconSet: CFVO formulas ($H$2->1, $H$10->11)
    for (idx, exp_ct) in [(2usize, 3u8), (3, 4), (5, 6)] {
        let (ct, _, _, _, cfvos) = extract_cf12_formulas(cf12s[idx]);
        assert_eq!(ct, exp_ct);
        assert_eq!(cfvos.len(), 2);
        assert_eq!(u16le(&cfvos[0], 3), 1, "ct={exp_ct} min CFVO row");
        assert_eq!(u16le(&cfvos[1], 3), 11, "ct={exp_ct} max CFVO row");
    }

    // CF12[4]: Top10 Filter (ct=5) intact
    let (ct4, _, _, _, _) = extract_cf12_formulas(cf12s[4]);
    assert_eq!(ct4, 5);

    // CF12[7]: WPS CF12 via CFEX(fIsCF12=1)
    //   PtgRef(0x44, rw=0, rRel=1) MUST stay rw=0 (NOT shifted to 2!)
    //   PtgArea(0x25, r1=-1..r2=+5, rRel=(1,1)) MUST shift to r1=-3 (0xFFFD), r2=+5!
    let (ct7, f1_7, _, _, _) = extract_cf12_formulas(cf12s[7]);
    assert_eq!(ct7, 2);
    assert_eq!(f1_7[0], 0x44);
    assert_eq!(u16le(&f1_7, 1), 0, "WPS PtgRef(rRel=1, rw=0) must remain 0");
    assert_eq!(f1_7[5], 0x25);
    assert_eq!(u16le(&f1_7, 6), 0xFFFD, "WPS PtgArea(rRel=1, r1=-1) must shift to -3");
    assert_eq!(u16le(&f1_7, 8), 5, "WPS PtgArea(rRel=1, r2=+5) must remain +5");

    // --- Action B: DeleteRows { at: 1, n: 1 } on Main ---
    // Deletes row 1 ($H$2 AND completely wipes out CONDFMT12 nid=16 on G2:G2!).
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 1, n: 1 });
    let rec2 = xlsx::save_atomic_with_receipt(&path, &wb).expect("DeleteRows save must succeed");
    rec2.apply_to(&mut wb);

    let after_del = read_workbook_stream(&path);
    let recs_del = coalesce_records(&sheet_top_records(&after_del, 0));
    let cm12s_del: Vec<&Vec<u8>> = recs_del
        .iter()
        .filter_map(|(id, b)| (*id == CONDFMT12).then_some(b))
        .collect();
    // nid=16 (CONDFMT12) AND nid=17 (standalone CFEX(fIsCF12=1)) were completely deleted
    // -> 5 CONDFMT12, 1 CFEX(fIsCF12=1), and 7 CF12 remain!
    assert_eq!(cm12s_del.len(), 5, "wiped-out CONDFMT12 must be dropped cleanly");
    let cfex1_del: Vec<&Vec<u8>> = recs_del
        .iter()
        .filter_map(|(id, b)| (*id == CFEX && b.len() == 18 && u32le(b, 12) == 1).then_some(b))
        .collect();
    assert_eq!(cfex1_del.len(), 1, "wiped-out standalone CFEX(fIsCF12=1) must be dropped cleanly");
    assert_eq!(u16le(cfex1_del[0], 16), 15);
    let cf12s_del: Vec<&Vec<u8>> = recs_del
        .iter()
        .filter_map(|(id, b)| (*id == CF12).then_some(b))
        .collect();
    assert_eq!(
        cf12s_del.len(),
        7,
        "wiped-out CONDFMT12 and standalone CFEX(fIsCF12=1) CF12s must be dropped cleanly"
    );

    // Verify deleted $H$2 (row 1) converted cleanly to PtgRefErr (0x4A) in CellIs
    // and PtgRefErr3d (0x5C) in ColorScale / DataBar / IconSet CFVOs!
    let (_, f1_0_del, f2_0_del, _, _) = extract_cf12_formulas(cf12s_del[0]);
    assert_eq!(f1_0_del[0], 0x4A, "deleted $H$2 in CF12 CellIs must become PtgRefErrV");
    assert_eq!(u16le(&f2_0_del, 1), 10, "$H$12 must shift to row 10");

    for (idx, exp_ct) in [(2usize, 3u8), (3, 4), (5, 6)] {
        let (ct, _, _, _, cfvos) = extract_cf12_formulas(cf12s_del[idx]);
        assert_eq!(ct, exp_ct);
        assert_eq!(cfvos[0][0], 0x5C, "ct={exp_ct} deleted CFVO $H$2 must become PtgRefErr3dV");
        assert_eq!(u16le(&cfvos[1], 3), 10, "ct={exp_ct} surviving CFVO must shift 11 -> 10");
    }

    // --- Action C: DeleteRows trimming top row of surviving B6:B12 (now at 5..11) ---
    // Verify WPS PtgRef(0x44, rw=0, rRel=1) stays rw=0 (NOT falsely converted to PtgRefErr!).
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 5, n: 1 });
    let rec3 = xlsx::save_atomic_with_receipt(&path, &wb).expect("top-trim DeleteRows must succeed");
    rec3.apply_to(&mut wb);

    let after_trim = read_workbook_stream(&path);
    let recs_trim = coalesce_records(&sheet_top_records(&after_trim, 0));
    let cfex_trim: Vec<&Vec<u8>> = recs_trim
        .iter()
        .filter_map(|(id, b)| (*id == CFEX && b.len() == 18 && u32le(b, 12) == 1).then_some(b))
        .collect();
    assert_eq!(
        (u16le(cfex_trim[0], 4), u16le(cfex_trim[0], 6)),
        (5, 10),
        "trimmed CONDFMT/CFEX(fIsCF12=1) must shrink 5..11 -> 5..10"
    );
    let cf12_trim: Vec<&Vec<u8>> = recs_trim
        .iter()
        .filter_map(|(id, b)| (*id == CF12).then_some(b))
        .collect();
    let (_, wps_trimmed, _, _, _) = extract_cf12_formulas(cf12_trim.last().unwrap());
    assert_eq!(wps_trimmed[0], 0x44, "top-trim must NOT turn dr=0 relative ref into #REF!");
    assert_eq!(u16le(&wps_trimmed, 1), 0);

    // --- Action D: DeleteRows wiping out rows 5..=9 ---
    // Wipes out CONDFMT12 (nid=11..14) + their 4 CF12s AND wipes the 1st range of multi-range
    // CONDFMT12 (nid=10) so only nid=10's 2nd range survives (shrinking sqref 2 -> 1), while
    // classic CONDFMT(nid=15) + CFEx(fIsCF12=1) + WPS CF12 shrinks to row 5..=5!
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 5, n: 5 });
    let rec4 = xlsx::save_atomic_with_receipt(&path, &wb)
        .expect("wiping CONDFMT12s + 1st range of multi-range CONDFMT12 must succeed");
    rec4.apply_to(&mut wb);
    let after_wipe = read_workbook_stream(&path);
    let recs_wipe = coalesce_records(&sheet_top_records(&after_wipe, 0));
    let cfex_wipe: Vec<&Vec<u8>> = recs_wipe
        .iter()
        .filter_map(|(id, b)| (*id == CFEX && b.len() == 18 && u32le(b, 12) == 1).then_some(b))
        .collect();
    assert_eq!(cfex_wipe.len(), 1);
    assert_eq!(
        (u16le(cfex_wipe[0], 4), u16le(cfex_wipe[0], 6)),
        (5, 5),
        "CONDFMT(15)/CFEX(fIsCF12=1) must shrink 5..10 -> 5..5"
    );
    // Only the surviving multi-range CONDFMT12 (nid=10, whose 2nd range survived!) remains!
    let cm12s_wipe: Vec<&Vec<u8>> = recs_wipe
        .iter()
        .filter_map(|(id, b)| (*id == CONDFMT12).then_some(b))
        .collect();
    assert_eq!(cm12s_wipe.len(), 1);
    assert_eq!(u16le(cm12s_wipe[0], 14) >> 1, 10);
    assert_eq!(u16le(cm12s_wipe[0], 24), 1); // only 2nd range survived
    let cf12s_wipe: Vec<&Vec<u8>> = recs_wipe
        .iter()
        .filter_map(|(id, b)| (*id == CF12).then_some(b))
        .collect();
    assert_eq!(
        cf12s_wipe.len(),
        3,
        "only nid=10's 2 CF12 rules + nid=15's 1 WPS CF12 should survive"
    );
}

#[test]
fn cross_sheet_cf12_3d_refs_shift_when_target_sheet_inserts_or_deletes_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cf12_cross_sheet.xls");
    let wb_init = make_two_sheet_workbook();
    write_native_biff8_fixture(&path, &wb_init);

    let base_stream = read_workbook_stream(&path);
    let ixti_main = find_self_ixti(&base_stream, 0);
    let dxf_rich = build_dxfn12_with_numusr_and_xfprops("0.00");
    let dxf_empty = build_dxfn12_empty();

    // Inject CF12 rules on Sheet 1 ("Params") referencing Main!$H$10 (row 9)!
    let cm12 = build_condfmt12(1, 4, &[(0, 5, 1, 1)]);
    let cf_expr = build_cf12(
        2,
        0,
        &dxf_rich,
        &ptg_ref3d(0x5A, ixti_main, 9, 7),
        &[],
        &ptg_ref3d(0x5A, ixti_main, 9, 7),
        1,
        1,
        &[],
    );
    let cf_cs = build_cf12(
        3,
        0,
        &dxf_empty,
        &[],
        &[],
        &[],
        2,
        2,
        &build_cf_gradient(
            &ptg_ref3d(0x5A, ixti_main, 1, 7),
            &ptg_ref3d(0x5A, ixti_main, 9, 7),
        ),
    );
    let cf_db = build_cf12(
        4,
        0,
        &dxf_empty,
        &[],
        &[],
        &[],
        3,
        3,
        &build_cf_databar(
            &ptg_ref3d(0x5A, ixti_main, 1, 7),
            &ptg_ref3d(0x5A, ixti_main, 9, 7),
        ),
    );
    let cf_ic = build_cf12(
        6,
        0,
        &dxf_empty,
        &[],
        &[],
        &[],
        4,
        4,
        &build_cf_multistate(
            &ptg_ref3d(0x5A, ixti_main, 1, 7),
            &ptg_ref3d(0x5A, ixti_main, 9, 7),
        ),
    );

    inject_records_before_sheet_eof(
        &path,
        1,
        &[
            (CONDFMT12, cm12),
            (CF12, cf_expr),
            (CF12, cf_cs),
            (CF12, cf_db),
            (CF12, cf_ic),
        ],
    );

    // Insert 3 rows at row 2 on Sheet 0 ("Main") -> Main!$H$10 (row 9) becomes row 12; Main!$H$2 stays row 1.
    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 2, n: 3 });
    let rec = xlsx::save_atomic_with_receipt(&path, &wb).expect("cross-sheet InsertRows");
    rec.apply_to(&mut wb);

    let after = read_workbook_stream(&path);
    let s1_cf12: Vec<Vec<u8>> = sheet_top_records(&after, 1)
        .into_iter()
        .filter_map(|(id, b)| (id == CF12).then_some(b))
        .collect();
    assert_eq!(s1_cf12.len(), 4);

    let (_, f1, _, f3, _) = extract_cf12_formulas(&s1_cf12[0]);
    assert_eq!(u16le(&f1, 3), 12);
    assert_eq!(u16le(&f3, 3), 12);
    for idx in 1..4 {
        let (_, _, _, _, cfvos) = extract_cf12_formulas(&s1_cf12[idx]);
        assert_eq!(u16le(&cfvos[0], 3), 1);
        assert_eq!(u16le(&cfvos[1], 3), 12);
    }

    // Delete row 12 on Main -> all 4 cross-sheet refs to row 12 become PtgRefErr3dV (0x5C)!
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 12, n: 1 });
    let rec2 = xlsx::save_atomic_with_receipt(&path, &wb).expect("cross-sheet DeleteRows");
    rec2.apply_to(&mut wb);

    let after2 = read_workbook_stream(&path);
    let s1_cf12_2: Vec<Vec<u8>> = sheet_top_records(&after2, 1)
        .into_iter()
        .filter_map(|(id, b)| (id == CF12).then_some(b))
        .collect();
    let (_, f1_d, _, f3_d, _) = extract_cf12_formulas(&s1_cf12_2[0]);
    assert_eq!(f1_d[0], 0x5C);
    assert_eq!(f3_d[0], 0x5C);
    for idx in 1..4 {
        let (_, _, _, _, cfvos) = extract_cf12_formulas(&s1_cf12_2[idx]);
        assert_eq!(u16le(&cfvos[0], 3), 1);
        assert_eq!(cfvos[1][0], 0x5C);
    }
}

#[test]
fn cf12_and_condfmt12_with_continue_records_relocate_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cf12_continue.xls");
    let wb_init = make_two_sheet_workbook();
    write_native_biff8_fixture(&path, &wb_init);

    // Build a CONDFMT12 with 1030 Ref8U ranges (26 + 1030*8 = 8266 > 8224) split into CONDFMT12 + CONTINUE!
    let mut ranges = Vec::with_capacity(1030);
    for k in 0..1030u16 {
        let r = 4 + (k % 10);
        let c = k / 10;
        ranges.push((r, r, c, c));
    }
    let full_cm12 = build_condfmt12(20, 1, &ranges);
    assert!(full_cm12.len() > 8224);
    let cm12_split = 26 + 1024 * 8; // 8218

    // Build a CF12 whose DXFN12 + formula spans a CONTINUE record (> 8224 bytes via 415 XFProps of 20B = 8300B)
    let mut big_dxf_inner = Vec::new();
    big_dxf_inner.extend_from_slice(&0x803F_FFFFu32.to_le_bytes());
    big_dxf_inner.extend_from_slice(&0x8002u16.to_le_bytes());
    let n_props = 415u16;
    big_dxf_inner.extend_from_slice(&[0, 0, 0xFF, 0xFF, 0, 0]);
    big_dxf_inner.extend_from_slice(&n_props.to_le_bytes());
    for _ in 0..n_props {
        let mut prop = [0u8; 20];
        prop[0..2].copy_from_slice(&5u16.to_le_bytes());
        prop[2..4].copy_from_slice(&20u16.to_le_bytes());
        big_dxf_inner.extend_from_slice(&prop);
    }
    let mut big_dxf = Vec::with_capacity(4 + big_dxf_inner.len());
    big_dxf.extend_from_slice(&(big_dxf_inner.len() as u32).to_le_bytes());
    big_dxf.extend_from_slice(&big_dxf_inner);

    // Formula lies completely in the CONTINUE chunk!
    let full_cf12 = build_cf12(
        1,
        5,
        &big_dxf,
        &ptg_ref(0x44, 9, 7, false, false), // $H$10
        &[],
        &[],
        1,
        0,
        &[],
    );
    assert!(full_cf12.len() > 8224);

    inject_records_before_sheet_eof(
        &path,
        0,
        &[
            (CONDFMT12, full_cm12[..cm12_split].to_vec()),
            (CONTINUE, full_cm12[cm12_split..].to_vec()),
            (CF12, full_cf12[..8224].to_vec()),
            (CONTINUE, full_cf12[8224..].to_vec()),
        ],
    );

    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 2, n: 3 });
    let rec = xlsx::save_atomic_with_receipt(&path, &wb).expect("CONTINUE CONDFMT12/CF12 InsertRows");
    rec.apply_to(&mut wb);

    let after = read_workbook_stream(&path);
    let raw_recs = sheet_top_records(&after, 0);
    // Verify every emitted BIFF8 record stays <= 8224 bytes!
    assert!(raw_recs.iter().all(|(_, b)| b.len() <= 8224));

    let coalesced = coalesce_records(&raw_recs);
    let cm12_out = coalesced
        .iter()
        .find_map(|(id, b)| (*id == CONDFMT12).then_some(b))
        .expect("CONDFMT12 preserved");
    assert_eq!(u16le(cm12_out, 24), 1030);
    assert_eq!((u16le(cm12_out, 4), u16le(cm12_out, 6)), (7, 16)); // shifted +3
    assert_eq!((u16le(cm12_out, 16), u16le(cm12_out, 18)), (7, 16));
    // Check last range in CONTINUE chunk (index 1029: orig r = 4 + 9 = 13 -> 16)
    let last_at = 26 + 1029 * 8;
    assert_eq!((u16le(cm12_out, last_at), u16le(cm12_out, last_at + 2)), (16, 16));

    let cf12_out = coalesced
        .iter()
        .find_map(|(id, b)| (*id == CF12).then_some(b))
        .expect("CF12 preserved");
    let (_, f1, _, _, _) = extract_cf12_formulas(cf12_out);
    assert_eq!(u16le(&f1, 1), 12, "$H$10 inside CONTINUE chunk must shift 9 -> 12");
}

#[test]
fn cf12_fail_closed_guards_reject_malformed_overflow_and_continue_frt() {
    let wb_init = make_two_sheet_workbook();
    let dxf_empty = build_dxfn12_empty();
    let valid_cm12 = build_condfmt12(1, 1, &[(4, 9, 0, 0)]);
    let valid_cf12 = build_cf12(5, 0, &dxf_empty, &[], &[], &[], 1, 5, &build_cf_filter(true, false, 5));

    // Helper: create fresh fixture, inject records, attempt InsertRows, assert Err & disk bytes untouched!
    let assert_rejected = |label: &str, recs: Vec<(u16, Vec<u8>)>, insert_count: u32| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{label}.xls"));
        write_native_biff8_fixture(&path, &wb_init);
        inject_records_before_sheet_eof(&path, 0, &recs);
        let orig_bytes = std::fs::read(&path).unwrap();
        let (mut wb, _) = xlsx::load_diag(&path).unwrap();
        apply_structural_wb(
            &mut wb,
            0,
            &Structural::InsertRows {
                at: 2,
                n: insert_count,
            },
        );
        let res = xlsx::save_atomic(&path, &wb);
        assert!(res.is_err(), "{label}: must fail closed on InsertRows");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            orig_bytes,
            "{label}: on-disk bytes must remain 100% untouched"
        );
    };

    // 1. Unknown CF12 ct = 7
    let mut bad_ct = valid_cf12.clone();
    bad_ct[12] = 7;
    assert_rejected("unknown_ct", vec![(CONDFMT12, valid_cm12.clone()), (CF12, bad_ct)], 1);

    // 2. Truncated CF12 (short body)
    assert_rejected(
        "truncated_cf12",
        vec![(CONDFMT12, valid_cm12.clone()), (CF12, valid_cf12[..20].to_vec())],
        1,
    );

    // 3. Invalid cbTemplateParm != 16
    let mut bad_tp = build_cf12(1, 5, &dxf_empty, &[0x1E, 1, 0], &[], &[], 1, 0, &[]);
    let tp_off = 24 + 3 + 2 + 5;
    bad_tp[tp_off] = 8;
    assert_rejected("bad_cb_template", vec![(CONDFMT12, valid_cm12.clone()), (CF12, bad_tp)], 1);

    // 4. Invalid CFVO type (0x06) inside DataBar
    let mut bad_db_tail = build_cf_databar(&[0x1E, 1, 0], &[0x1E, 2, 0]);
    bad_db_tail[22] = 0x06;
    let bad_db = build_cf12(4, 0, &dxf_empty, &[], &[], &[], 1, 3, &bad_db_tail);
    assert_rejected("bad_cfvo_type", vec![(CONDFMT12, valid_cm12.clone()), (CF12, bad_db)], 1);

    // 5. Orphan CF12 without CONDFMT12 / CFEX(fIsCF12!=0)
    assert_rejected("orphan_cf12", vec![(CF12, valid_cf12.clone())], 1);

    // 6. Dangling CONDFMT12 (ccf=2 with only 1 CF12)
    assert_rejected(
        "dangling_condfmt12",
        vec![(CONDFMT12, build_condfmt12(1, 2, &[(4, 9, 0, 0)])), (CF12, valid_cf12.clone())],
        1,
    );

    // 7. Dangling CFEX(fIsCF12=1) without following CF12
    assert_rejected(
        "dangling_cfex_cf12",
        vec![(CFEX, build_cfex_cf12((4, 9, 0, 0), 99))],
        1,
    );

    // 8. Malformed CFEX(fIsCF12=1) with length != 18
    let mut bad_cfex = build_cfex_cf12((4, 9, 0, 0), 99);
    bad_cfex.extend_from_slice(&[0, 0]);
    assert_rejected(
        "bad_cfex_len",
        vec![(CFEX, bad_cfex), (CF12, valid_cf12.clone())],
        1,
    );

    // 9. ContinueFrt12 (0x087F) after CF12 -> fail closed
    let mut cont_frt12 = vec![0u8; 16];
    cont_frt12[0..2].copy_from_slice(&CONTINUE_FRT12.to_le_bytes());
    assert_rejected(
        "continue_frt12",
        vec![
            (CONDFMT12, valid_cm12.clone()),
            (CF12, valid_cf12.clone()),
            (CONTINUE_FRT12, cont_frt12),
        ],
        1,
    );

    // 10. 65536-row overflow on CONDFMT12 range:
    //     (a) bottom-pinned range whose r1 itself overflows 65535
    let near_max_cm12 = build_condfmt12(1, 1, &[(65_530, 65_535, 0, 0)]);
    assert_rejected(
        "condfmt12_r1_overflow",
        vec![(CONDFMT12, near_max_cm12), (CF12, valid_cf12.clone())],
        10,
    );
    //     (b) finite range whose r2 < 65535 overflows 65535
    let finite_max_cm12 = build_condfmt12(1, 1, &[(65_530, 65_534, 0, 0)]);
    assert_rejected(
        "condfmt12_finite_r2_overflow",
        vec![(CONDFMT12, finite_max_cm12), (CF12, valid_cf12)],
        2,
    );
}

#[test]
fn features_xls_cf12_colorscale_insert_and_delete_rows_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("features_cf12.xls");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/qa01/formats/features.xls"),
        &path,
    )
    .unwrap();

    let (mut wb, _diag) = xlsx::load_diag(&path).expect("load features.xls");
    assert!(wb.biff8_source.is_some());
    assert!(wb.sheets[0].cf.unknown_ext);

    // Insert 1 row inside B2:B5 (at row 2) -> CFEx(fIsCF12=1) shifts (1..4, 1..1) -> (1..5, 1..1)
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 2, n: 1 });
    wb.sheets[0].set(2, 1, num(42.0));
    let r1 = xlsx::save_atomic_with_receipt(&path, &wb).expect("features.xls InsertRows");
    r1.apply_to(&mut wb);

    let s1 = read_workbook_stream(&path);
    let recs1 = sheet_top_records(&s1, 0);
    let cfex1: Vec<(u16, u16, u16, u16)> = recs1
        .iter()
        .filter_map(|(id, b)| {
            (*id == CFEX && b.len() == 18 && u32le(b, 12) == 1)
                .then(|| (u16le(b, 4), u16le(b, 6), u16le(b, 8), u16le(b, 10)))
        })
        .collect();
    assert_eq!(cfex1, vec![(1, 5, 1, 1)]);
    assert_eq!(recs1.iter().filter(|(id, _)| *id == CF12).count(), 1);

    let reloaded1 = xlsx::load(&path).expect("reload features.xls after InsertRows");
    assert_eq!(reloaded1.sheets[0].value(2, 1), Value::Number(42.0));
    assert!(reloaded1.sheets[0].cf.unknown_ext);

    // Delete that inserted row -> CFEx(fIsCF12=1) returns to (1..4, 1..1)
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 2, n: 1 });
    let r2 = xlsx::save_atomic_with_receipt(&path, &wb).expect("features.xls DeleteRows");
    r2.apply_to(&mut wb);

    let s2 = read_workbook_stream(&path);
    let recs2 = sheet_top_records(&s2, 0);
    let cfex2: Vec<(u16, u16, u16, u16)> = recs2
        .iter()
        .filter_map(|(id, b)| {
            (*id == CFEX && b.len() == 18 && u32le(b, 12) == 1)
                .then(|| (u16le(b, 4), u16le(b, 6), u16le(b, 8), u16le(b, 10)))
        })
        .collect();
    assert_eq!(cfex2, vec![(1, 4, 1, 1)]);
    assert_eq!(recs2.iter().filter(|(id, _)| *id == CF12).count(), 1);
}

#[test]
fn real_huogui_workbook_stream_cf12_relocation_probe() {
    let real_path = Path::new(r"F:\两机共享\货柜跟踪表.xls");
    if !real_path.exists() {
        eprintln!(
            "Skipping real_huogui_workbook_stream_cf12_relocation_probe: {} not present",
            real_path.display()
        );
        return;
    }

    // Read ONLY `/Workbook` stream from real file (strictly read-only; NEVER mutate original!)
    // and extract ALL real CF/CONDFMT/CONDFMT12/CF12/CFEX records from Sheet 0 ("货柜跟踪表")
    // and Sheet 5 ("码数数据（2026.2.8日更新）") verbatim into a clean native BIFF8 test fixture.
    // This exercises ALL 875 real CF12, 1 real CONDFMT12, and 874 real CFEX(fIsCF12=1) records
    // without depending on unrelated WPS container / ExtSST patches on other branches.
    let orig_wb_stream = read_workbook_stream(real_path);
    let extract_cf_family = |ws_idx: usize| -> Vec<(u16, Vec<u8>)> {
        let all = sheet_top_records(&orig_wb_stream, ws_idx);
        let mut out: Vec<(u16, Vec<u8>)> = Vec::new();
        for (id, body) in all {
            if matches!(id, CONDFMT | CF | CONDFMT12 | CF12 | CFEX) {
                out.push((id, body));
            } else if id == CONTINUE
                && out
                    .last()
                    .is_some_and(|(pid, _)| matches!(*pid, CONDFMT | CF | CONDFMT12 | CF12 | CFEX))
            {
                out.push((id, body));
            }
        }
        out
    };
    let sh0_cf = extract_cf_family(0);
    let sh5_cf = extract_cf_family(5);
    assert_eq!(sh0_cf.iter().filter(|(id, _)| *id == CONDFMT12).count(), 1);
    assert_eq!(sh0_cf.iter().filter(|(id, _)| *id == CF12).count(), 9);
    assert_eq!(sh5_cf.iter().filter(|(id, _)| *id == CF12).count(), 866);

    let dir = tempfile::tempdir().unwrap();
    let temp_xls = dir.path().join("huogui_cf12_probe.xls");
    let wb_seed = make_two_sheet_workbook();
    write_native_biff8_fixture(&temp_xls, &wb_seed);
    inject_records_before_sheet_eof(&temp_xls, 0, &sh0_cf);
    inject_records_before_sheet_eof(&temp_xls, 1, &sh5_cf);

    let (mut wb, _diag) = xlsx::load_diag(&temp_xls).expect("load probe fixture with real CF12");
    assert!(wb.biff8_source.is_some());

    // 1. DeleteRows { at: 0, n: 1 } on Sheet 0 (ALL verbatim real Sheet 0 CF records:
    //    1 CONDFMT12 + 9 CF12 + 8 CFEX(fIsCF12=1) + all classic CONDFMT incl. 19..=65535):
    //    - CONDFMT12 (nid=23) shifts (12..12, 67..67) -> (11..11, 67..67)
    //    - All 8 CFEX(fIsCF12=1) shift & update ref8 from WPS (0,0,0,0) to shifted CONDFMT bbox
    //      (nid=27: 15->14, nid=33: 17->16, nid=52: (0..65535)->(0..65534))
    //    - All 8 WPS CF12 Expression formulas keep PtgRef(0x44, rw=0, rRel=1) == 0!
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 0, n: 1 });
    let r1 = xlsx::save_atomic_with_receipt(&temp_xls, &wb)
        .expect("货柜跟踪表.xls Sheet 0 real CF12 DeleteRows must succeed");
    r1.apply_to(&mut wb);

    let s1 = read_workbook_stream(&temp_xls);
    let sh0_recs = coalesce_records(&sheet_top_records(&s1, 0));
    let sh0_cm12: Vec<&Vec<u8>> = sh0_recs
        .iter()
        .filter_map(|(id, b)| (*id == CONDFMT12).then_some(b))
        .collect();
    assert_eq!(sh0_cm12.len(), 1);
    assert_eq!(
        (u16le(sh0_cm12[0], 4), u16le(sh0_cm12[0], 6), u16le(sh0_cm12[0], 8), u16le(sh0_cm12[0], 10)),
        (11, 11, 67, 67)
    );
    assert_eq!(
        (u16le(sh0_cm12[0], 16), u16le(sh0_cm12[0], 18), u16le(sh0_cm12[0], 20), u16le(sh0_cm12[0], 22)),
        (11, 11, 67, 67)
    );
    assert_eq!((u16le(sh0_cm12[0], 26), u16le(sh0_cm12[0], 28)), (11, 11));

    let sh0_cfex1: Vec<(u16, u16, u16, u16, u16)> = sh0_recs
        .iter()
        .filter_map(|(id, b)| {
            (*id == CFEX && b.len() == 18 && u32le(b, 12) == 1).then(|| {
                (
                    u16le(b, 16),
                    u16le(b, 4),
                    u16le(b, 6),
                    u16le(b, 8),
                    u16le(b, 10),
                )
            })
        })
        .collect();
    assert_eq!(sh0_cfex1.len(), 8);
    assert!(sh0_cfex1.contains(&(27, 14, 14, 13, 13)));
    assert!(sh0_cfex1.contains(&(33, 16, 16, 13, 13)));
    assert!(sh0_cfex1.contains(&(52, 0, 65534, 13, 13)));

    let mut sh0_wps_expr_checked = 0usize;
    for (id, b) in &sh0_recs {
        if *id == CF12 {
            let (ct, f1, _, _, _) = extract_cf12_formulas(b);
            if ct == 2 {
                let str_len = 3 + usize::from(f1[1]) * (1 + usize::from(f1[2]));
                assert_eq!(f1[str_len], 0x44);
                assert_eq!(
                    u16le(&f1, str_len + 1),
                    0,
                    "Sheet 0 WPS CF12 relative PtgRef rw must stay 0"
                );
                assert_eq!(u16le(&f1, str_len + 3), 0xC000);
                sh0_wps_expr_checked += 1;
            }
        }
    }
    assert_eq!(sh0_wps_expr_checked, 8);

    // 2. InsertRows { at: 0, n: 1 } on Sheet 0: shifts ALL real Sheet 0 CF12/CONDFMT12/CFEX(1)
    //    right back up by +1 (nid=23: 11->12, nid=27: 14->15, nid=33: 16->17,
    //    nid=52: (0..65534)->(1..65535))!
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 1 });
    let r2 = xlsx::save_atomic_with_receipt(&temp_xls, &wb)
        .expect("货柜跟踪表.xls Sheet 0 real CF12 InsertRows must succeed");
    r2.apply_to(&mut wb);

    let s2 = read_workbook_stream(&temp_xls);
    let sh0_recs2 = coalesce_records(&sheet_top_records(&s2, 0));
    let sh0_cm12_2: Vec<&Vec<u8>> = sh0_recs2
        .iter()
        .filter_map(|(id, b)| (*id == CONDFMT12).then_some(b))
        .collect();
    assert_eq!(sh0_cm12_2.len(), 1);
    assert_eq!((u16le(sh0_cm12_2[0], 4), u16le(sh0_cm12_2[0], 6)), (12, 12));
    assert_eq!(sh0_recs2.iter().filter(|(id, _)| *id == CF12).count(), 9);
    let sh0_cfex2: Vec<(u16, u16, u16)> = sh0_recs2
        .iter()
        .filter_map(|(id, b)| {
            (*id == CFEX && b.len() == 18 && u32le(b, 12) == 1)
                .then(|| (u16le(b, 16), u16le(b, 4), u16le(b, 6)))
        })
        .collect();
    assert!(sh0_cfex2.contains(&(27, 15, 15)));
    assert!(sh0_cfex2.contains(&(33, 17, 17)));
    assert!(sh0_cfex2.contains(&(52, 1, 65535)));

    // 3. DeleteRows { at: 0, n: 1 } then InsertRows { at: 0, n: 1 } on probe Sheet 1
    //    (ALL verbatim real Sheet 5 CF records: 866 CF12 + 866 CFEX(fIsCF12=1) + all CONDFMTs)!
    apply_structural_wb(&mut wb, 1, &Structural::DeleteRows { at: 0, n: 1 });
    let r3 = xlsx::save_atomic_with_receipt(&temp_xls, &wb)
        .expect("货柜跟踪表.xls Sheet 5 (866 real CF12) DeleteRows must succeed");
    r3.apply_to(&mut wb);

    let s3 = read_workbook_stream(&temp_xls);
    let sh5_recs_del = coalesce_records(&sheet_top_records(&s3, 1));
    let sh5_cfex_del: Vec<(u16, u16, u16, u16, u16)> = sh5_recs_del
        .iter()
        .filter_map(|(id, b)| {
            (*id == CFEX && b.len() == 18 && u32le(b, 12) == 1).then(|| {
                (
                    u16le(b, 16),
                    u16le(b, 4),
                    u16le(b, 6),
                    u16le(b, 8),
                    u16le(b, 10),
                )
            })
        })
        .collect();
    assert_eq!(sh5_cfex_del.len(), 866);
    assert!(sh5_cfex_del.contains(&(2360, 3323, 3323, 13, 13)));
    assert!(sh5_cfex_del.contains(&(5197, 0, 65534, 13, 13)));

    apply_structural_wb(&mut wb, 1, &Structural::InsertRows { at: 0, n: 1 });
    let r4 = xlsx::save_atomic_with_receipt(&temp_xls, &wb)
        .expect("货柜跟踪表.xls Sheet 5 (866 real CF12) InsertRows must succeed");
    r4.apply_to(&mut wb);

    let s4 = read_workbook_stream(&temp_xls);
    let sh5_recs = coalesce_records(&sheet_top_records(&s4, 1));
    let sh5_cfex1: Vec<(u16, u16, u16, u16, u16)> = sh5_recs
        .iter()
        .filter_map(|(id, b)| {
            (*id == CFEX && b.len() == 18 && u32le(b, 12) == 1).then(|| {
                (
                    u16le(b, 16),
                    u16le(b, 4),
                    u16le(b, 6),
                    u16le(b, 8),
                    u16le(b, 10),
                )
            })
        })
        .collect();
    assert_eq!(sh5_cfex1.len(), 866);
    assert!(sh5_cfex1.contains(&(2360, 3324, 3324, 13, 13)));
    assert!(sh5_cfex1.contains(&(5197, 1, 65535, 13, 13)));

    let mut sh5_wps_checked = 0usize;
    for (id, b) in &sh5_recs {
        if *id == CF12 {
            let (ct, f1, _, _, _) = extract_cf12_formulas(b);
            assert_eq!(ct, 2);
            let str_len = 3 + usize::from(f1[1]) * (1 + usize::from(f1[2]));
            assert_eq!(f1[str_len], 0x44);
            assert_eq!(u16le(&f1, str_len + 1), 0);
            assert_eq!(u16le(&f1, str_len + 3), 0xC000);
            sh5_wps_checked += 1;
        }
    }
    assert_eq!(sh5_wps_checked, 866);
}

#[test]
fn ocr_h7_biff8_classic_cf_and_dv_anchor_rebasing_on_row_and_col_delete() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    use sheetcore::dv::{DataValidation, DvKind};

    let dir = tempfile::tempdir().unwrap();
    let temp_xls = dir.path().join("ocr_h7_classic_cf_dv_rebase.xls");

    let mut wb_seed = make_two_sheet_workbook();
    let sh = &mut wb_seed.sheets[0];
    sh.cf.dxfs.push(Dxf {
        bold: true,
        ..Default::default()
    });
    // Row-anchor rule on B1:B10 referencing relative B1 and absolute $B$2:$B$10.
    sh.cf.blocks.push(CfBlock {
        ranges: vec![(0, 1, 9, 1)],
        rules: vec![CfRule {
            kind: CfKind::Expr {
                formula: "AND(COUNTIF($B$2:$B$10,B1)>1,NOT(ISBLANK(B1)))".into(),
                dxf: 0,
            },
            stop: false,
            priority: 1,
        }],
        pivot: false,
    });
    // Col-anchor rule on D4:G4 referencing relative D4 and absolute $A$2.
    sh.cf.blocks.push(CfBlock {
        ranges: vec![(3, 3, 3, 6)],
        rules: vec![CfRule {
            kind: CfKind::Expr {
                formula: "D4>$A$2".into(),
                dxf: 0,
            },
            stop: false,
            priority: 2,
        }],
        pivot: false,
    });
    // Row-anchor DV on C1:C10 referencing relative C1 and absolute $B$2.
    sh.dv.push(DataValidation {
        ranges: vec![(0, 2, 9, 2)],
        kind: DvKind::Custom,
        f1: "=C1>$B$2".into(),
        ..Default::default()
    });
    // Col-anchor DV on D5:G5 referencing relative D5 and absolute $A$2.
    sh.dv.push(DataValidation {
        ranges: vec![(4, 3, 4, 6)],
        kind: DvKind::Custom,
        f1: "=D5>$A$2".into(),
        ..Default::default()
    });

    write_native_biff8_fixture(&temp_xls, &wb_seed);

    let (mut wb, _diag) = xlsx::load_diag(&temp_xls).expect("load BIFF8 classic CF/DV fixture");
    assert!(wb.biff8_source.is_some());

    // 1. Delete row 1 (index 0): anchor row of B1:B10 CF and C1:C10 DV is deleted.
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 0, n: 1 });
    let r1 = xlsx::save_atomic_with_receipt(&temp_xls, &wb)
        .expect("BIFF8 in-place DeleteRows must keep classic CF/DV anchor rebasing in parity");
    r1.apply_to(&mut wb);

    let reopened1 = xlsx::load(&temp_xls).expect("reload after DeleteRows");
    let sh1 = &reopened1.sheets[0];
    assert_eq!(sh1.cf.blocks[0].ranges, vec![(0, 1, 8, 1)]);
    assert_eq!(
        sh1.cf.blocks[0].rules[0].kind,
        CfKind::Expr {
            formula: "AND(COUNTIF($B$1:$B$9,B1)>1,NOT(ISBLANK(B1)))".into(),
            dxf: 0,
        }
    );
    assert_eq!(sh1.dv[0].ranges, vec![(0, 2, 8, 2)]);
    assert_eq!(sh1.dv[0].f1.trim_start_matches('='), "C1>$B$1");

    // 2. Delete col D (index 3): anchor col of D3:G3 CF and D4:G4 DV is deleted.
    apply_structural_wb(&mut wb, 0, &Structural::DeleteCols { at: 3, n: 1 });
    let r2 = xlsx::save_atomic_with_receipt(&temp_xls, &wb)
        .expect("BIFF8 in-place DeleteCols must keep classic CF/DV anchor rebasing in parity");
    r2.apply_to(&mut wb);

    let reopened2 = xlsx::load(&temp_xls).expect("reload after DeleteCols");
    let sh2 = &reopened2.sheets[0];
    assert_eq!(sh2.cf.blocks[1].ranges, vec![(2, 3, 2, 5)]);
    assert_eq!(
        sh2.cf.blocks[1].rules[0].kind,
        CfKind::Expr {
            formula: "D3>$A$1".into(),
            dxf: 1,
        }
    );
    assert_eq!(sh2.dv[1].ranges, vec![(3, 3, 3, 5)]);
    assert_eq!(sh2.dv[1].f1.trim_start_matches('='), "D4>$A$1");
}
