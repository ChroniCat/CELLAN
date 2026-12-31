#![cfg(test)]

use std::collections::HashMap;
use std::path::Path;

use crate::biff8_reloc::{
    BOF, BOUNDSHEET, CONTINUE, EOF, FONT, FORMAT, LABELSST, MAX_BIFF_BODY, WorkbookLayout, XF,
};
use crate::csv::{self, Encoding};
use crate::external;
use crate::formula::{ErrKind, recalc_all_force};
use crate::model::{BiffRowOp, Cell, CellRef, DateSystem, Sheet, Value, Workbook};
use crate::notes::Note;
use crate::office_compat;
use crate::print::{self, HeaderContext};
use crate::style::CellStyle;
use crate::{cfb, ole_write, xls_cf, xls_formula, xls_print_names, xls_style, xls_write, xlsx};

const NUMBER_REC: u16 = 0x0203;
const LABEL_REC: u16 = 0x0204;
const RK_REC: u16 = 0x027E;
const DIMENSIONS_REC: u16 = 0x0200;
const WINDOW1_REC: u16 = 0x003D;
const WINDOW2_REC: u16 = 0x023E;
const CODEPAGE_REC: u16 = 0x0042;
const SST_REC: u16 = 0x00FC;
const SUPBOOK_REC: u16 = 0x01AE;

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn push_rec(out: &mut Vec<u8>, tag: u16, body: &[u8]) {
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
}

fn bof_body(dt: u16) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
    b[2..4].copy_from_slice(&dt.to_le_bytes());
    b
}

fn ref8u(r1: u16, r2: u16, c1: u16, c2: u16) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[0..2].copy_from_slice(&r1.to_le_bytes());
    b[2..4].copy_from_slice(&r2.to_le_bytes());
    b[4..6].copy_from_slice(&c1.to_le_bytes());
    b[6..8].copy_from_slice(&c2.to_le_bytes());
    b
}

fn build_font_record(height_twips: u16, bold: bool, name: &str, wide: bool) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&height_twips.to_le_bytes());
    body.extend_from_slice(&u16::from(bold).to_le_bytes()); // grbit
    body.extend_from_slice(&0x7FFFu16.to_le_bytes()); // icv automatic
    body.extend_from_slice(&(if bold { 700u16 } else { 400u16 }).to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes()); // sss
    body.push(0); // uls
    body.push(xls_style::FONT_FAMILY);
    body.push(xls_style::FONT_CHARSET);
    body.push(0); // reserved
    if wide {
        let units: Vec<u16> = name.encode_utf16().collect();
        body.push(units.len() as u8);
        body.push(1);
        for u in units {
            body.extend_from_slice(&u.to_le_bytes());
        }
    } else {
        body.push(name.len() as u8);
        body.push(0);
        body.extend_from_slice(name.as_bytes());
    }
    let mut out = Vec::new();
    push_rec(&mut out, FONT, &body);
    out
}

fn build_minimal_biff_stream(extra_globals: &[u8], extra_sheet: &[u8]) -> Vec<u8> {
    let mut g = Vec::new();
    push_rec(&mut g, BOF, &bof_body(0x0005));
    push_rec(&mut g, CODEPAGE_REC, &1200u16.to_le_bytes());
    let mut w1 = [0u8; 18];
    w1[14..16].copy_from_slice(&1u16.to_le_bytes()); // ctabSel = 1
    push_rec(&mut g, WINDOW1_REC, &w1);
    g.extend_from_slice(extra_globals);
    let bs_patch = g.len() + 4;
    let mut bs = Vec::new();
    bs.extend_from_slice(&0u32.to_le_bytes());
    bs.extend_from_slice(&0u16.to_le_bytes());
    bs.push(6);
    bs.push(0);
    bs.extend_from_slice(b"Sheet1");
    push_rec(&mut g, BOUNDSHEET, &bs);
    push_rec(&mut g, EOF, &[]);

    let sheet_off = g.len() as u32;
    g[bs_patch..bs_patch + 4].copy_from_slice(&sheet_off.to_le_bytes());

    push_rec(&mut g, BOF, &bof_body(0x0010));
    let mut dim = [0u8; 14];
    dim[4..8].copy_from_slice(&2u32.to_le_bytes());
    dim[10..12].copy_from_slice(&2u16.to_le_bytes());
    push_rec(&mut g, DIMENSIONS_REC, &dim);
    g.extend_from_slice(extra_sheet);
    let mut w2 = [0u8; 18];
    w2[0..2].copy_from_slice(&0x06B6u16.to_le_bytes());
    push_rec(&mut g, WINDOW2_REC, &w2);
    push_rec(&mut g, EOF, &[]);

    if g.len() < 4096 {
        g.resize(4096, 0);
    }
    g
}

fn decode_biff_format_string(body: &[u8]) -> (u16, String) {
    let id = u16le(body, 0);
    let cch = usize::from(u16le(body, 2));
    let wide = (body[4] & 1) != 0;
    let end = (5 + cch * if wide { 2 } else { 1 }).min(body.len());
    let s = if wide {
        let units: Vec<u16> = body[5..end]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        body[5..end].iter().map(|&b| char::from(b)).collect()
    };
    (id, s)
}

fn inspect_xls_formats_xfs_and_cell_xf(
    path: &Path,
    target_row: u16,
    target_col: u16,
) -> (HashMap<u16, String>, Vec<Vec<u8>>, u16) {
    let stream = cfb::read_workbook_stream_file(path).expect("read /Workbook stream");
    let mut formats = HashMap::new();
    let mut xfs = Vec::new();
    let mut cell_xf = None;
    let mut pos = 0usize;
    let mut in_globals = true;
    while pos + 4 <= stream.len() {
        let tag = u16le(&stream, pos);
        let len = usize::from(u16le(&stream, pos + 2));
        if tag == 0 && len == 0 && stream[pos..].iter().all(|&b| b == 0) {
            break;
        }
        let body = &stream[pos + 4..pos + 4 + len];
        pos += 4 + len;
        if in_globals {
            match tag {
                FORMAT if body.len() >= 5 => {
                    let (id, s) = decode_biff_format_string(body);
                    formats.insert(id, s);
                }
                XF => xfs.push(body.to_vec()),
                EOF => in_globals = false,
                _ => {}
            }
        } else if matches!(tag, NUMBER_REC | RK_REC | LABELSST | 0x0204 | 0x0201)
            && body.len() >= 6
            && u16le(body, 0) == target_row
            && u16le(body, 2) == target_col
        {
            cell_xf = Some(u16le(body, 4));
            break;
        }
    }
    (
        formats,
        xfs,
        cell_xf.expect("target cell record must exist in first worksheet"),
    )
}

fn inspect_xls_window_state(path: &Path) -> (u16, Vec<u16>) {
    let stream = cfb::read_workbook_stream_file(path).expect("read /Workbook stream");
    let mut itab_cur = None;
    let mut sheet_offsets = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= stream.len() {
        let tag = u16le(&stream, pos);
        let len = usize::from(u16le(&stream, pos + 2));
        let body = &stream[pos + 4..pos + 4 + len];
        pos += 4 + len;
        if tag == WINDOW1_REC && body.len() >= 16 && itab_cur.is_none() {
            itab_cur = Some(u16le(body, 10));
        } else if tag == BOUNDSHEET && body.len() >= 8 && body[5] == 0 {
            let off = u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize;
            sheet_offsets.push(off);
        } else if tag == EOF {
            break;
        }
    }
    let mut w2_flags = Vec::new();
    for off in sheet_offsets {
        let mut p = off;
        let mut depth = 0i32;
        while p + 4 <= stream.len() {
            let tag = u16le(&stream, p);
            let len = usize::from(u16le(&stream, p + 2));
            let body = &stream[p + 4..p + 4 + len];
            p += 4 + len;
            if tag == BOF {
                depth += 1;
            } else if tag == EOF {
                depth -= 1;
                if depth <= 0 {
                    break;
                }
            } else if tag == WINDOW2_REC && depth == 1 && body.len() >= 2 {
                w2_flags.push(u16le(body, 0));
                break;
            }
        }
    }
    (itab_cur.expect("WINDOW1 must exist"), w2_flags)
}

// ============================================================================
// #248 — Short BIFF8 font table (2 or 3 FONT records) 0-based vs 1-based
// ============================================================================

#[test]
fn m5p3a_248_short_biff8_font_table_resolves_zero_based_and_one_based_fonts() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Standard 0-based BIFF8 files trimmed to 2, 3, 4, and 5 FONT records
    //    (FONT[0] = normal 400, FONT[1] = bold 700, D11 XF references font index 1).
    let base_path = dir.path().join("base.xls");
    let mut base_wb = Workbook::new_blank();
    base_wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::text("Plain"),
            formula: None,
        },
    );
    let bold_sid = base_wb.styles.intern(CellStyle {
        bold: true,
        ..CellStyle::default_dark()
    });
    base_wb.sheet_mut(0).set(
        10,
        3,
        Cell {
            value: Value::text("BoldD11"),
            formula: None,
        },
    );
    base_wb.sheet_mut(0).set_style(10, 3, bold_sid);
    xls_write::write(&base_path, &base_wb).unwrap();

    let raw = cfb::read_workbook_stream_file(&base_path).unwrap();
    let mut pos = 0usize;
    let mut fonts = Vec::new();
    let mut xfs = Vec::new();
    let mut sel = None;
    while pos + 4 <= raw.len() {
        let tag = u16le(&raw, pos);
        let len = usize::from(u16le(&raw, pos + 2));
        if tag == 0 && len == 0 && raw[pos..].iter().all(|&b| b == 0) {
            break;
        }
        match tag {
            FONT => fonts.push(raw[pos..pos + 4 + len].to_vec()),
            XF => xfs.push(usize::from(u16le(&raw, pos + 4))),
            LABELSST | LABEL_REC | NUMBER_REC | RK_REC
                if len >= 6 && u16le(&raw, pos + 4) == 10 && u16le(&raw, pos + 6) == 3 =>
            {
                sel = Some(usize::from(u16le(&raw, pos + 8)));
            }
            _ => {}
        }
        pos += 4 + len;
    }
    let sel = sel.expect("D11 cell record must exist");
    let fi = xfs[sel];
    let bold_phys = fi - usize::from(fi > 4);
    assert_eq!(
        u16le(&fonts[bold_phys], 10),
        700,
        "selected font must have bold weight 700"
    );

    for nf in [2usize, 3, 4, 5] {
        let mut out = Vec::new();
        let mut supplied = false;
        let mut p = 0usize;
        let mut ixfe = 0usize;
        while p + 4 <= raw.len() {
            let tag = u16le(&raw, p);
            let n = usize::from(u16le(&raw, p + 2));
            if tag == 0 && n == 0 && raw[p..].iter().all(|&b| b == 0) {
                break;
            }
            let mut chunk = raw[p..p + 4 + n].to_vec();
            p += 4 + n;
            if tag == FONT {
                if !supplied {
                    for k in 0..nf {
                        out.extend_from_slice(&fonts[if k == 1 { bold_phys } else { 0 }]);
                    }
                    supplied = true;
                }
                continue;
            }
            if tag == XF {
                chunk[4..6].copy_from_slice(&u16::from(ixfe == sel).to_le_bytes());
                ixfe += 1;
            }
            if tag == BOUNDSHEET {
                let addr = u32::from_le_bytes(chunk[4..8].try_into().unwrap()) as isize;
                let delta = (out.len() + 4 + n) as isize - p as isize;
                let new_addr = u32::try_from(addr + delta).unwrap();
                chunk[4..8].copy_from_slice(&new_addr.to_le_bytes());
            }
            out.extend_from_slice(&chunk);
        }
        if out.len() < 4096 {
            out.resize(4096, 0);
        }
        let path = dir.path().join(format!("fontshort_{nf}.xls"));
        ole_write::write(&path, &out).unwrap();
        let (loaded, _diag) = xlsx::load_diag(&path).unwrap();
        let d11_st = loaded.styles.get(loaded.sheet(0).style_of(10, 3));
        let a1_st = loaded.styles.get(loaded.sheet(0).style_of(0, 0));
        assert!(
            d11_st.bold,
            "nf={nf}: D11 XF referencing 0-based font 1 (bold 700) must resolve as bold"
        );
        assert!(
            !a1_st.bold,
            "nf={nf}: A1 XF referencing 0-based font 0 must remain non-bold"
        );
    }

    // 2. Rich-text SST FormatRun referencing 0-based font index 1 (bold 700) across nf = 2..=5
    //    must stay aligned between `BiffStyleBuilder` and `biff_text::TextFonts::projection_index`.
    for nf in [2usize, 3, 4, 5] {
        let mut globals = Vec::new();
        for k in 0..nf {
            globals.extend_from_slice(&build_font_record(220, k == 1, "Arial", false));
        }
        for k in 0..16u16 {
            let mut xf = [0u8; 20];
            xf[4] = if k < 15 { 0x04 } else { 0x01 };
            push_rec(&mut globals, XF, &xf);
        }
        let mut sst = Vec::new();
        sst.extend_from_slice(&1u32.to_le_bytes()); // cstTotal
        sst.extend_from_slice(&1u32.to_le_bytes()); // cstUnique
        sst.extend_from_slice(&9u16.to_le_bytes()); // cch("HelloBold")
        sst.push(0x08); // fRichSt = 1, compressed 8-bit
        sst.extend_from_slice(&1u16.to_le_bytes()); // cRun = 1
        sst.extend_from_slice(b"HelloBold");
        sst.extend_from_slice(&5u16.to_le_bytes()); // ich = 5 ("Bold")
        sst.extend_from_slice(&1u16.to_le_bytes()); // ifnt = 1 (bold font)
        push_rec(&mut globals, SST_REC, &sst);

        let mut sheet = Vec::new();
        let mut lbl = Vec::new();
        lbl.extend_from_slice(&0u16.to_le_bytes());
        lbl.extend_from_slice(&0u16.to_le_bytes());
        lbl.extend_from_slice(&15u16.to_le_bytes());
        lbl.extend_from_slice(&0u32.to_le_bytes());
        push_rec(&mut sheet, LABELSST, &lbl);

        let stream = build_minimal_biff_stream(&globals, &sheet);
        let path = dir.path().join(format!("rich_fontshort_{nf}.xls"));
        ole_write::write(&path, &stream).unwrap();
        let (loaded, _diag) = xlsx::load_diag(&path).unwrap();
        assert_eq!(loaded.sheet(0).value(0, 0), Value::text("HelloBold"));
        let runs = loaded
            .sheet(0)
            .rich
            .get(&(0, 0))
            .unwrap_or_else(|| panic!("nf={nf}: rich text runs must be decoded"));
        assert!(
            runs.iter().any(|r| r.text == "Bold" && r.bold),
            "nf={nf}: rich FormatRun referencing font 1 must decode as bold, got {runs:?}"
        );
    }

    // 3. Synthetic 1-based font tables remain supported:
    //    (a) `reads_font_xf_and_cell_style` layout: FONT[0]=22pt bold, FONT[1]=11pt regular, XF[1].ifnt=1.
    //    (b) Explicit 1-based evidence (XF referencing `ifnt == fonts.len()` = 2).
    {
        let mut s = Vec::new();
        push_rec(&mut s, BOF, &[0u8; 4]);
        s.extend_from_slice(&build_font_record(440, true, "宋体", true));
        s.extend_from_slice(&build_font_record(220, false, "宋体", true));
        push_rec(&mut s, XF, &[0u8; 20]);
        let mut xf1 = [0u8; 20];
        xf1[0] = 1;
        push_rec(&mut s, XF, &xf1);
        let mut bs = Vec::new();
        bs.extend_from_slice(&0u32.to_le_bytes());
        bs.extend_from_slice(&0u16.to_le_bytes());
        bs.push(2);
        bs.push(0);
        bs.extend_from_slice(b"S1");
        let off = (s.len() + 4 + bs.len() + 4) as u32;
        bs[0..4].copy_from_slice(&off.to_le_bytes());
        push_rec(&mut s, BOUNDSHEET, &bs);
        push_rec(&mut s, EOF, &[]);
        push_rec(&mut s, BOF, &[0u8; 4]);
        let mut cell = Vec::new();
        cell.extend_from_slice(&0u16.to_le_bytes());
        cell.extend_from_slice(&0u16.to_le_bytes());
        cell.extend_from_slice(&1u16.to_le_bytes());
        cell.extend_from_slice(&0u32.to_le_bytes());
        push_rec(&mut s, LABELSST, &cell);
        push_rec(&mut s, EOF, &[]);

        let parsed = xls_style::parse(&s);
        let (_, _, st) = &parsed.sheets[0].cells[0];
        assert!(st.bold && (st.size - 22.0).abs() < 0.1);
    }
    {
        let mut s = Vec::new();
        push_rec(&mut s, BOF, &[0u8; 4]);
        s.extend_from_slice(&build_font_record(220, false, "宋体", true));
        s.extend_from_slice(&build_font_record(280, true, "宋体", true));
        push_rec(&mut s, XF, &[0u8; 20]);
        let mut xf1 = [0u8; 20];
        xf1[0] = 1;
        push_rec(&mut s, XF, &xf1);
        let mut xf2 = [0u8; 20];
        xf2[0] = 2; // explicit 1-based reference (`ifnt == fonts.len()`)
        push_rec(&mut s, XF, &xf2);
        let mut bs = Vec::new();
        bs.extend_from_slice(&0u32.to_le_bytes());
        bs.extend_from_slice(&0u16.to_le_bytes());
        bs.push(2);
        bs.push(0);
        bs.extend_from_slice(b"S1");
        let off = (s.len() + 4 + bs.len() + 4) as u32;
        bs[0..4].copy_from_slice(&off.to_le_bytes());
        push_rec(&mut s, BOUNDSHEET, &bs);
        push_rec(&mut s, EOF, &[]);
        push_rec(&mut s, BOF, &[0u8; 4]);
        let mut cell = Vec::new();
        cell.extend_from_slice(&0u16.to_le_bytes());
        cell.extend_from_slice(&0u16.to_le_bytes());
        cell.extend_from_slice(&2u16.to_le_bytes());
        cell.extend_from_slice(&0u32.to_le_bytes());
        push_rec(&mut s, LABELSST, &cell);
        push_rec(&mut s, EOF, &[]);

        let parsed = xls_style::parse(&s);
        let (_, _, st) = &parsed.sheets[0].cells[0];
        assert!(
            st.bold && (st.size - 14.0).abs() < 0.1,
            "explicit 1-based ifnt=2 on 2-font table must resolve to FONT[1] (14pt bold)"
        );
    }
}

// ============================================================================
// #252 — BIFF8 Print_Titles ambiguous full-axis rejection
// ============================================================================

#[test]
fn m5p3a_252_print_titles_rejects_ambiguous_full_axis_and_keeps_valid_ranges() {
    let dir = tempfile::tempdir().unwrap();

    // Ambiguous full-axis titles (1:65536 and A:IV encode identically in BIFF8 PtgArea3d)
    // MUST be rejected by `can_write_sheet` and reported by `xls_write::compatibility_warnings`.
    let rejected_cases = [
        ("full_rows_1_65536", Some((0u32, 65535u32)), None),
        ("full_cols_A_IV", None, Some((0u32, 255u32))),
        ("mixed_full_cols", Some((0, 1)), Some((0, 255))),
        ("mixed_full_rows", Some((0, 65535)), Some((0, 1))),
    ];
    for (label, rows, cols) in rejected_cases {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].page.title_rows = rows;
        wb.sheets[0].page.title_cols = cols;
        assert!(
            !xls_print_names::can_write_sheet(&wb.sheets[0]),
            "{label}: full-axis BIFF8 Print_Titles must be rejected by can_write_sheet"
        );
        let warns = xls_write::compatibility_warnings(&wb);
        assert!(
            !warns.is_empty(),
            "{label}: compatibility_warnings must report ambiguous full-axis Print_Titles"
        );
    }

    // Valid non-full-axis titles MUST still pass `can_write_sheet`, emit zero warnings,
    // and roundtrip cleanly through fresh XLS write + load_diag with zero diagnostics.
    let valid_cases = [
        ("cols_A_IU", None, Some((0u32, 254u32))),
        ("rows_1_65535", Some((0u32, 65534u32)), None),
        ("rows_2_65536", Some((1u32, 65535u32)), None),
        ("mixed_valid", Some((0u32, 2u32)), Some((0u32, 1u32))),
    ];
    for (label, rows, cols) in valid_cases {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].page.title_rows = rows;
        wb.sheets[0].page.title_cols = cols;
        assert!(
            xls_print_names::can_write_sheet(&wb.sheets[0]),
            "{label}: valid Print_Titles must be accepted by can_write_sheet"
        );
        assert!(
            xls_write::compatibility_warnings(&wb).is_empty(),
            "{label}: valid Print_Titles must not emit compatibility warnings"
        );
        let path = dir.path().join(format!("{label}.xls"));
        xls_write::write(&path, &wb).unwrap();
        let (loaded, diag) = xlsx::load_diag(&path).unwrap();
        assert!(
            diag.problems.is_empty(),
            "{label}: reload must have zero diagnostics, got {:?}",
            diag.problems
        );
        assert_eq!(loaded.sheet(0).page.title_rows, rows, "{label} title_rows");
        assert_eq!(loaded.sheet(0).page.title_cols, cols, "{label} title_cols");
    }
}

// ============================================================================
// #257 — Classic CONDFMT ccf bounds (1..=3) enforced consistently
// ============================================================================

#[test]
fn m5p3a_257_classic_condfmt_ccf_bounds_enforced_consistently() {
    let make_condfmt = |ccf: u16| -> Vec<u8> {
        let mut b = Vec::with_capacity(22);
        b.extend_from_slice(&ccf.to_le_bytes());
        b.extend_from_slice(&((1u16 << 1) | 1).to_le_bytes()); // nid = 1
        b.extend_from_slice(&ref8u(0, 0, 0, 0)); // bbox
        b.extend_from_slice(&1u16.to_le_bytes()); // cref = 1
        b.extend_from_slice(&ref8u(0, 0, 0, 0));
        b
    };
    let make_cf = |val: u16| -> Vec<u8> {
        let mut b = Vec::new();
        b.push(1); // ct = cellIs
        b.push(5); // cp = greaterThan
        b.extend_from_slice(&3u16.to_le_bytes()); // cbf1
        b.extend_from_slice(&0u16.to_le_bytes()); // cbf2
        b.extend_from_slice(&0x803F_FFFFu32.to_le_bytes());
        b.extend_from_slice(&0x8002u16.to_le_bytes());
        b.push(0x1E); // PtgInt
        b.extend_from_slice(&val.to_le_bytes());
        b
    };

    let mut ctx = xls_formula::DecodeContext::default();
    ctx.sheets = vec!["Sheet1".into()];

    for ccf in [0u16, 1, 3, 4] {
        let expected_ok = (1..=3).contains(&ccf);
        let condfmt = make_condfmt(ccf);

        assert_eq!(
            xls_cf::is_modeled_cf_record(xls_cf::CONDFMT, &condfmt),
            expected_ok,
            "is_modeled_cf_record(CONDFMT) for ccf={ccf} must be {expected_ok}"
        );

        let mut coll = xls_cf::Collection::default();
        assert_eq!(
            coll.observe(xls_cf::CONDFMT, &condfmt),
            expected_ok,
            "Collection::observe(CONDFMT) for ccf={ccf} must be {expected_ok}"
        );

        let mut stream = Vec::new();
        push_rec(&mut stream, xls_cf::CONDFMT, &condfmt);
        for k in 0..ccf {
            push_rec(&mut stream, xls_cf::CF, &make_cf(10 + k));
        }
        let (decoded, all_modeled) =
            xls_cf::decode_sheet_cf(&stream, &xls_style::DEFAULT_PALETTE, &[], &ctx);
        assert_eq!(
            all_modeled, expected_ok,
            "decode_sheet_cf all_modeled for ccf={ccf} must be {expected_ok}"
        );
        if expected_ok {
            assert_eq!(decoded.blocks.len(), 1);
            assert_eq!(decoded.blocks[0].rules.len(), usize::from(ccf));
        }
    }
}

// ============================================================================
// #285 — Truncated FORMULA / SHRFMLA / ARRAY preflight completion flags
// ============================================================================

#[test]
fn m5p3a_285_preflight_truncated_formula_records_mark_incomplete_consistently() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Valid passive FORMULA control must pass preflight cleanly.
    let mut valid_formula = vec![0u8; 25];
    valid_formula[20..22].copy_from_slice(&3u16.to_le_bytes()); // cce = 3
    valid_formula[22..25].copy_from_slice(&[0x1E, 5, 0]); // PtgInt(5)
    let mut valid_rec = Vec::new();
    push_rec(&mut valid_rec, 0x0006, &valid_formula);

    let ok_path = dir.path().join("valid_formula.xls");
    ole_write::write(&ok_path, &build_minimal_biff_stream(&[], &valid_rec)).unwrap();
    let pf_ok = office_compat::preflight_biff(&ok_path).unwrap().unwrap();
    assert!(!pf_ok.formula_scan_incomplete);
    assert!(pf_ok.can_use_office_directly());

    // Control with preservable add-in SUPBOOK + valid passive FORMULA sets preserved_references_only.
    let mut supbook_addin = Vec::new();
    push_rec(&mut supbook_addin, SUPBOOK_REC, &[1, 0, 1, 0x3A]);
    let ok_ref_path = dir.path().join("valid_formula_with_ref.xls");
    ole_write::write(
        &ok_ref_path,
        &build_minimal_biff_stream(&supbook_addin, &valid_rec),
    )
    .unwrap();
    let pf_ok_ref = office_compat::preflight_biff(&ok_ref_path).unwrap().unwrap();
    assert!(!pf_ok_ref.formula_scan_incomplete);
    assert!(
        pf_ok_ref.preserved_references_only,
        "control with valid passive FORMULA + preservable SUPBOOK must set preserved_references_only"
    );

    // 2. All 6 truncated variants (header truncated OR cce truncated for FORMULA / SHRFMLA / ARRAY)
    //    must set BOTH `formula_scan_incomplete = true` AND `reference_records_complete = false`
    //    so `can_use_office_directly() == false` AND `preserved_references_only == false`.
    let mut formula_cce_trunc = vec![0u8; 23];
    formula_cce_trunc[20..22].copy_from_slice(&10u16.to_le_bytes());

    let mut shrfmla_cce_trunc = vec![0u8; 11];
    shrfmla_cce_trunc[8..10].copy_from_slice(&10u16.to_le_bytes());

    let mut array_cce_trunc = vec![0u8; 15];
    array_cce_trunc[12..14].copy_from_slice(&10u16.to_le_bytes());

    let cases: [(&str, u16, Vec<u8>); 6] = [
        ("formula_hdr_trunc", 0x0006, vec![0u8; 20]),
        ("formula_cce_trunc", 0x0006, formula_cce_trunc),
        ("shrfmla_hdr_trunc", 0x04BC, vec![0u8; 8]),
        ("shrfmla_cce_trunc", 0x04BC, shrfmla_cce_trunc),
        ("array_hdr_trunc", 0x0221, vec![0u8; 12]),
        ("array_cce_trunc", 0x0221, array_cce_trunc),
    ];

    for (label, tag, body) in cases {
        let mut sheet_rec = Vec::new();
        push_rec(&mut sheet_rec, tag, &body);

        let plain_path = dir.path().join(format!("{label}.xls"));
        ole_write::write(&plain_path, &build_minimal_biff_stream(&[], &sheet_rec)).unwrap();
        let pf = office_compat::preflight_biff(&plain_path).unwrap().unwrap();
        assert!(
            pf.formula_scan_incomplete,
            "{label}: formula_scan_incomplete must be true"
        );
        assert!(
            !pf.can_use_office_directly(),
            "{label}: can_use_office_directly() must be false"
        );

        let ref_path = dir.path().join(format!("{label}_ref.xls"));
        ole_write::write(
            &ref_path,
            &build_minimal_biff_stream(&supbook_addin, &sheet_rec),
        )
        .unwrap();
        let pf_ref = office_compat::preflight_biff(&ref_path).unwrap().unwrap();
        assert!(
            pf_ref.formula_scan_incomplete,
            "{label} (with ref): formula_scan_incomplete must be true"
        );
        assert!(
            !pf_ref.preserved_references_only,
            "{label} (with ref): preserved_references_only must be false"
        );
    }
}

// ============================================================================
// #302 — XLS in-place save preserves active sheet + hidden fallback + grouped guard
// ============================================================================

#[test]
fn m5p3a_302_xls_inplace_save_preserves_active_sheet_and_guards_hidden_and_grouped() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Plain fresh XLS, in-place named XLS (cell edit), and in-place named XLS (note add)
    //    must all reopen on active sheet 1 (`Next`) after `sync_active_sheet_for_save(1)`.
    for (idx, kind) in ["plain", "named_cell", "named_note"].iter().enumerate() {
        let path = dir.path().join(format!("active_{kind}.xls"));
        let mut w = Workbook::new_blank();
        w.sheets.push(Sheet::new("Next"));
        if idx > 0 {
            w.names.push(("Rate".into(), None, "0.07".into()));
        }
        xlsx::save_atomic(&path, &w).unwrap();

        let mut live = xlsx::load(&path).unwrap();
        if idx > 0 {
            assert!(
                live.biff8_source.is_some(),
                "{kind}: defined name must trigger native in-place BIFF8 source"
            );
        }
        assert_eq!(live.effective_active_sheet(), 0);

        live.sync_active_sheet_for_save(1);
        live.sheet_mut(1).set(
            0,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );
        if idx == 2 {
            live.sheet_mut(1).notes.insert(
                CellRef::new(0, 0),
                Note {
                    r: 0,
                    c: 0,
                    text: "note".into(),
                    author: "A".into(),
                },
            );
        }
        live.dirty = true;
        let receipt = xlsx::save_atomic_with_receipt(&path, &live).unwrap();
        receipt.adopt_document(&mut live, &path, true);
        assert!(
            !live.active_sheet_dirty,
            "{kind}: adopt_document must clear active_sheet_dirty after committing active tab"
        );

        let reopened = xlsx::load(&path).unwrap();
        assert_eq!(
            reopened.effective_active_sheet(),
            1,
            "{kind}: reopened XLS must keep active sheet 1 (Next)"
        );
        assert_eq!(reopened.sheet(1).value(0, 0), Value::Number(42.0));
        if idx == 2 {
            assert_eq!(reopened.sheet(1).notes.len(), 1);
        }
        let (itab_cur, w2_flags) = inspect_xls_window_state(&path);
        assert_eq!(itab_cur, 1, "{kind}: WINDOW1.itabCur must be 1");
        assert_eq!(
            w2_flags[0] & 0x0600,
            0,
            "{kind}: inactive Sheet1 WINDOW2 active/selected bits must be clear"
        );
        assert_eq!(
            w2_flags[1] & 0x0600,
            0x0600,
            "{kind}: active Next WINDOW2 active/selected bits must be set"
        );
    }

    // 2. Active-sheet-only switch (without cell edits) on in-place XLS persists to disk.
    let named_path = dir.path().join("active_named_cell.xls");
    let mut tab_only = xlsx::load(&named_path).unwrap();
    assert_eq!(tab_only.effective_active_sheet(), 1);
    tab_only.sync_active_sheet_for_save(0);
    tab_only.dirty = true;
    let receipt = xlsx::save_atomic_with_receipt(&named_path, &tab_only).unwrap();
    receipt.adopt_document(&mut tab_only, &named_path, true);
    assert!(!tab_only.active_sheet_dirty);
    let reopened = xlsx::load(&named_path).unwrap();
    assert_eq!(
        reopened.effective_active_sheet(),
        0,
        "tab-switch-only in-place save must switch active tab back to 0"
    );

    // 3. Hiding the currently active sheet on in-place XLS falls back to the first visible sheet.
    let hide_path = dir.path().join("active_hide_fallback.xls");
    let mut w = Workbook::new_blank();
    w.sheets.push(Sheet::new("VisibleNext"));
    w.names.push(("Rate".into(), None, "0.07".into()));
    xlsx::save_atomic(&hide_path, &w).unwrap();
    let mut hide_live = xlsx::load(&hide_path).unwrap();
    assert!(hide_live.biff8_source.is_some());
    hide_live.sheet_mut(0).hidden = true;
    hide_live.dirty = true;
    let hide_receipt = xlsx::save_atomic_with_receipt(&hide_path, &hide_live).unwrap();
    hide_receipt.adopt_document(&mut hide_live, &hide_path, true);
    let hide_reopened = xlsx::load(&hide_path).unwrap();
    assert!(hide_reopened.sheet(0).is_hidden());
    assert_eq!(
        hide_reopened.effective_active_sheet(),
        1,
        "hiding active sheet 0 must fall back to visible sheet 1"
    );

    // 4. Grouped sheet selection (`WINDOW1.ctabSel = 2`) must still refuse hiding the active sheet.
    let grouped_path = dir.path().join("active_grouped_guard.xls");
    let mut gw = Workbook::new_blank();
    gw.sheets.push(Sheet::new("Next"));
    gw.names.push(("Rate".into(), None, "0.07".into()));
    xlsx::save_atomic(&grouped_path, &gw).unwrap();
    let mut stream = cfb::read_workbook_stream_file(&grouped_path).unwrap();
    let mut p = 0usize;
    let mut patched_w1 = false;
    while p + 4 <= stream.len() {
        let tag = u16le(&stream, p);
        let len = usize::from(u16le(&stream, p + 2));
        if tag == WINDOW1_REC && len >= 16 {
            stream[p + 4 + 14..p + 4 + 16].copy_from_slice(&2u16.to_le_bytes());
            patched_w1 = true;
            break;
        }
        if tag == EOF {
            break;
        }
        p += 4 + len;
    }
    assert!(patched_w1, "WINDOW1 must exist to simulate grouped selection");
    ole_write::write(&grouped_path, &stream).unwrap();

    let mut grouped_live = xlsx::load(&grouped_path).unwrap();
    assert!(grouped_live.biff8_source.is_some());
    grouped_live.sheet_mut(0).hidden = true;
    grouped_live.dirty = true;
    let err = xlsx::save_atomic_with_receipt(&grouped_path, &grouped_live)
        .err()
        .expect("hiding active sheet while WINDOW1.ctabSel > 1 must be refused");
    assert!(
        format!("{err:#}").contains("组合选择"),
        "unexpected grouped-selection error: {err:#}"
    );
}

// ============================================================================
// #307 — Classic CONDFMT spanning CONTINUE on row insert/delete
// ============================================================================

#[test]
fn m5p3a_307_row_ops_handle_continued_classic_condfmt_and_empty_wipe() {
    let build_stream = |count: u16| -> Vec<u8> {
        let mut sheet = Vec::new();
        let mut condfmt = Vec::with_capacity(14 + usize::from(count) * 8);
        condfmt.extend_from_slice(&1u16.to_le_bytes()); // ccf = 1
        condfmt.extend_from_slice(&((1u16 << 1) | 1).to_le_bytes()); // nid = 1
        condfmt.extend_from_slice(&ref8u(0, count - 1, 0, 0)); // bbox
        condfmt.extend_from_slice(&count.to_le_bytes());
        for r in 0..count {
            condfmt.extend_from_slice(&ref8u(r, r, 0, 0));
        }
        let first_end = condfmt.len().min(14 + 1026 * 8); // 8222
        push_rec(&mut sheet, xls_cf::CONDFMT, &condfmt[..first_end]);
        let mut off = first_end;
        while off < condfmt.len() {
            let end = (off + MAX_BIFF_BODY).min(condfmt.len());
            push_rec(&mut sheet, CONTINUE, &condfmt[off..end]);
            off = end;
        }

        let mut cf_body = Vec::new();
        cf_body.push(1); // ct = cellIs
        cf_body.push(5); // cp = greaterThan
        cf_body.extend_from_slice(&3u16.to_le_bytes());
        cf_body.extend_from_slice(&0u16.to_le_bytes());
        cf_body.extend_from_slice(&0x803F_FFFFu32.to_le_bytes());
        cf_body.extend_from_slice(&0x8002u16.to_le_bytes());
        cf_body.extend_from_slice(&[0x1E, 10, 0]); // PtgInt(10)
        push_rec(&mut sheet, xls_cf::CF, &cf_body);

        build_minimal_biff_stream(&[], &sheet)
    };

    let mut ctx = xls_formula::DecodeContext::default();
    ctx.sheets = vec!["Sheet1".into()];

    for count in [1u16, 1026, 1027, 1030] {
        let stream = build_stream(count);
        let shifted = crate::biff8_structural::apply_row_ops_to_stream(
            &stream,
            &[BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 0,
                count: 1,
            }],
            &["Sheet1".into()],
            &[HashMap::new()],
            false,
        )
        .unwrap_or_else(|e| panic!("count={count}: row insert over CONDFMT failed: {e:#}"));

        let layout = WorkbookLayout::parse(&shifted).unwrap();
        let ws = &shifted[layout.substreams[0].range.clone()];
        let mut p = 0usize;
        let mut cf_chunk_lens = Vec::new();
        let mut last_tag = 0u16;
        while p + 4 <= ws.len() {
            let tag = u16le(ws, p);
            let len = usize::from(u16le(ws, p + 2));
            assert!(
                len <= MAX_BIFF_BODY,
                "count={count}: emitted record 0x{tag:04X} exceeded MAX_BIFF_BODY ({len})"
            );
            if tag == xls_cf::CONDFMT {
                cf_chunk_lens.push(len);
                last_tag = xls_cf::CONDFMT;
            } else if tag == CONTINUE && last_tag == xls_cf::CONDFMT {
                cf_chunk_lens.push(len);
            } else {
                last_tag = tag;
            }
            p += 4 + len;
        }
        if count <= 1026 {
            assert_eq!(cf_chunk_lens, vec![14 + usize::from(count) * 8]);
        } else {
            assert_eq!(
                cf_chunk_lens,
                vec![8222, usize::from(count - 1026) * 8],
                "count={count}: CONDFMT must split strictly on 8-byte Ref8U boundaries"
            );
        }

        let (decoded, all_modeled) =
            xls_cf::decode_sheet_cf(ws, &xls_style::DEFAULT_PALETTE, &[], &ctx);
        assert!(all_modeled, "count={count}: shifted CONDFMT must decode cleanly");
        assert_eq!(decoded.blocks.len(), 1);
        assert_eq!(decoded.blocks[0].ranges.len(), usize::from(count));
        assert_eq!(decoded.blocks[0].ranges[0], (1, 0, 1, 0));
        assert_eq!(
            decoded.blocks[0].ranges[usize::from(count - 1)],
            (u32::from(count), 0, u32::from(count), 0)
        );
    }

    // Deleting all 1,030 ranges down to 0 must cleanly drain and remove CONDFMT + CONTINUE + CF.
    let stream_1030 = build_stream(1030);
    let wiped = crate::biff8_structural::apply_row_ops_to_stream(
        &stream_1030,
        &[BiffRowOp::DeleteRows {
            sheet_idx: 0,
            at: 0,
            count: 1030,
        }],
        &["Sheet1".into()],
        &[HashMap::new()],
        false,
    )
    .expect("deleting all ranges of continued CONDFMT down to 0 must succeed");
    let layout = WorkbookLayout::parse(&wiped).unwrap();
    let ws = &wiped[layout.substreams[0].range.clone()];
    let mut p = 0usize;
    while p + 4 <= ws.len() {
        let tag = u16le(ws, p);
        let len = usize::from(u16le(ws, p + 2));
        assert!(
            !matches!(tag, xls_cf::CONDFMT | xls_cf::CF | CONTINUE),
            "wiped continued CONDFMT must not leave orphan record 0x{tag:04X}"
        );
        p += 4 + len;
    }
    let (decoded, all_modeled) =
        xls_cf::decode_sheet_cf(ws, &xls_style::DEFAULT_PALETTE, &[], &ctx);
    assert!(all_modeled);
    assert!(decoded.blocks.is_empty());
}

// ============================================================================
// #312 — XLS roundtrip preserves XF f123Prefix (quote_prefix)
// ============================================================================

#[test]
fn m5p3a_312_xls_roundtrip_preserves_quote_prefix_on_read_write_and_inplace_save() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Fresh XLS write + raw XF f123Prefix bit (0x0008 at offset 4..6) + reload.
    let fresh_path = dir.path().join("quote_fresh.xls");
    let mut wb = Workbook::new_blank();
    let quoted_default = wb.styles.intern_with_quote(CellStyle::default_dark(), true);
    let quoted_bold = wb.styles.intern_with_quote(
        CellStyle {
            bold: true,
            ..CellStyle::default_dark()
        },
        true,
    );
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::text("00123"),
            formula: None,
        },
    );
    wb.sheet_mut(0).set_style(0, 0, quoted_default);
    wb.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::text("00123"),
            formula: None,
        },
    );
    wb.sheet_mut(0).set(
        1,
        0,
        Cell {
            value: Value::text("00456"),
            formula: None,
        },
    );
    wb.sheet_mut(0).set_style(1, 0, quoted_bold);
    xls_write::write(&fresh_path, &wb).unwrap();

    let (_, xfs, a1_ixfe) = inspect_xls_formats_xfs_and_cell_xf(&fresh_path, 0, 0);
    let (_, _, b1_ixfe) = inspect_xls_formats_xfs_and_cell_xf(&fresh_path, 0, 1);
    assert_ne!(
        u16le(&xfs[usize::from(a1_ixfe)], 4) & 0x0008,
        0,
        "fresh XLS write must set XF f123Prefix bit 3 (0x0008) for quoted A1"
    );
    assert_eq!(
        u16le(&xfs[usize::from(b1_ixfe)], 4) & 0x0008,
        0,
        "fresh XLS write must keep XF f123Prefix clear for unquoted B1"
    );

    let reloaded = xlsx::load(&fresh_path).unwrap();
    assert_eq!(reloaded.sheet(0).value(0, 0), Value::text("00123"));
    assert!(
        reloaded.styles.quote_of(reloaded.sheet(0).style_of(0, 0)),
        "fresh XLS reload must preserve quote_prefix on default-styled A1"
    );
    assert!(
        !reloaded.styles.quote_of(reloaded.sheet(0).style_of(0, 1)),
        "fresh XLS reload must keep B1 unquoted"
    );
    assert!(
        reloaded.styles.quote_of(reloaded.sheet(0).style_of(1, 0))
            && reloaded.styles.get(reloaded.sheet(0).style_of(1, 0)).bold,
        "fresh XLS reload must preserve quote_prefix + bold on A2"
    );

    // 2. Direct BIFF8 read of an external XF carrying f123Prefix (0x0008) at offset 4..6.
    let ext_path = dir.path().join("quote_external_xf.xls");
    let mut ext_wb = Workbook::new_blank();
    let italic_sid = ext_wb.styles.intern(CellStyle {
        italic: true,
        ..CellStyle::default_dark()
    });
    ext_wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::text("00789"),
            formula: None,
        },
    );
    ext_wb.sheet_mut(0).set_style(0, 0, italic_sid);
    ext_wb.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::text("00789"),
            formula: None,
        },
    );
    xls_write::write(&ext_path, &ext_wb).unwrap();
    let (_, _, ext_a1_ixfe) = inspect_xls_formats_xfs_and_cell_xf(&ext_path, 0, 0);
    let mut ext_stream = cfb::read_workbook_stream_file(&ext_path).unwrap();
    let mut p = 0usize;
    let mut xf_idx = 0u16;
    while p + 4 <= ext_stream.len() {
        let tag = u16le(&ext_stream, p);
        let len = usize::from(u16le(&ext_stream, p + 2));
        if tag == XF {
            if xf_idx == ext_a1_ixfe {
                ext_stream[p + 4 + 4] |= 0x08; // set f123Prefix bit 3
                break;
            }
            xf_idx += 1;
        }
        if tag == EOF {
            break;
        }
        p += 4 + len;
    }
    ole_write::write(&ext_path, &ext_stream).unwrap();
    let ext_loaded = xlsx::load(&ext_path).unwrap();
    assert!(
        ext_loaded.styles.quote_of(ext_loaded.sheet(0).style_of(0, 0)),
        "BIFF8 reader must decode XF f123Prefix (0x0008) into StyleTable quote_prefix"
    );
    assert!(!ext_loaded.styles.quote_of(ext_loaded.sheet(0).style_of(0, 1)));

    // 3. In-place XLS reloc save toggling quote_prefix false -> true -> false.
    let inplace_path = dir.path().join("quote_inplace.xls");
    let mut base = Workbook::new_blank();
    base.names.push(("KeepNative".into(), None, "1".into()));
    base.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::text("00123"),
            formula: None,
        },
    );
    base.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::text("00999"),
            formula: None,
        },
    );
    xlsx::save_atomic(&inplace_path, &base).unwrap();

    let mut live = xlsx::load(&inplace_path).unwrap();
    assert!(live.biff8_source.is_some());
    assert!(!live.styles.quote_of(live.sheet(0).style_of(0, 0)));

    let q_sid = live.styles.intern_with_quote(CellStyle::default_dark(), true);
    live.sheet_mut(0).set_style(0, 0, q_sid);
    live.dirty = true;
    let r1 = xlsx::save_atomic_with_receipt(&inplace_path, &live).unwrap();
    r1.adopt_document(&mut live, &inplace_path, true);

    let after_set = xlsx::load(&inplace_path).unwrap();
    assert_eq!(after_set.sheet(0).value(0, 0), Value::text("00123"));
    assert!(
        after_set.styles.quote_of(after_set.sheet(0).style_of(0, 0)),
        "in-place XLS reloc save must persist quote_prefix = true"
    );
    assert!(!after_set.styles.quote_of(after_set.sheet(0).style_of(0, 1)));

    live.sheet_mut(0).set_style(0, 0, 0);
    live.dirty = true;
    let r2 = xlsx::save_atomic_with_receipt(&inplace_path, &live).unwrap();
    r2.adopt_document(&mut live, &inplace_path, true);

    let after_clear = xlsx::load(&inplace_path).unwrap();
    assert_eq!(after_clear.sheet(0).value(0, 0), Value::text("00123"));
    assert!(
        !after_clear.styles.quote_of(after_clear.sheet(0).style_of(0, 0)),
        "in-place XLS reloc save must persist quote_prefix = false after clearing"
    );
}

// ============================================================================
// #318 — Quoted single-column empty/space CSV rows across core entry points
// ============================================================================

#[test]
fn m5p3a_318_csv_quoted_empty_and_space_rows_across_core_entry_points() {
    let dir = tempfile::tempdir().unwrap();

    let cases: [(&str, &str, char, Vec<Vec<&str>>); 7] = [
        ("empty_ascii", "a\n\"\"\nb", '"', vec![vec!["a"], vec![""], vec!["b"]]),
        ("empty_fullwidth", "a\n＂＂\nb", '＂', vec![vec!["a"], vec![""], vec!["b"]]),
        ("empty_curly", "a\n““\nb", '“', vec![vec!["a"], vec![""], vec!["b"]]),
        ("space_ascii", "a\n\" \"\nb", '"', vec![vec!["a"], vec![" "], vec!["b"]]),
        ("space_fullwidth", "a\n＂ ＂\nb", '＂', vec![vec!["a"], vec![" "], vec!["b"]]),
        ("trailing_no_lf", "a\n\"\"", '"', vec![vec!["a"], vec![""]]),
        ("trailing_with_lf", "a\n\"\"\n", '"', vec![vec!["a"], vec![""]]),
    ];

    for (label, text, quote, expected_ref) in cases {
        let expected: Vec<Vec<String>> = expected_ref
            .iter()
            .map(|r| r.iter().map(|s| (*s).to_owned()).collect())
            .collect();
        let path = dir.path().join(format!("{label}.csv"));
        std::fs::write(&path, text).unwrap();

        // 1. Quick header preview
        let (head_rows, _, _, _) =
            csv::read_preview_head_with_delim(&path, None, quote, 8, Some(','))
                .unwrap_or_else(|| panic!("{label}: read_preview_head_with_delim returned None"));
        assert_eq!(head_rows, expected, "{label}: quick header preview mismatch");

        // 2. Wizard summary
        let summary =
            csv::scan_summary_bounded(text, ',', quote, Encoding::Utf8, 8, (100, 100), || true)
                .unwrap_or_else(|e| panic!("{label}: scan_summary_bounded failed: {e}"));
        assert_eq!(summary.row_count, expected.len(), "{label}: summary row_count");
        assert_eq!(summary.preview_rows, expected, "{label}: summary preview_rows");

        // 3. Strict records
        let strict = csv::records_strict_q(text, ',', quote)
            .unwrap_or_else(|e| panic!("{label}: records_strict_q failed: {e}"));
        assert_eq!(strict, expected, "{label}: records_strict_q mismatch");

        // 4. Bounded records (for ASCII double-quote)
        if quote == '"' {
            let bounded = csv::bounded_records(text, ',', 20, 20, 400, || true)
                .unwrap_or_else(|e| panic!("{label}: bounded_records failed: {e}"));
            assert_eq!(bounded, expected, "{label}: bounded_records mismatch");
        }

        // 5. Formal import write
        let mut wb = Workbook::new_blank();
        let imp = external::import_csv_str_parallel_with_key_limit(
            wb.sheet_mut(0),
            text,
            ',',
            quote,
            false,
            &[],
            (0, 0),
            (0, 0),
            None,
            None,
            &|| true,
        )
        .unwrap_or_else(|e| panic!("{label}: formal CSV import failed: {e}"));
        assert_eq!(imp.rows as usize, expected.len(), "{label}: formal import row count");
        assert_eq!(wb.sheet(0).value(0, 0), Value::text("a"), "{label}: A1");
        if expected[1][0].is_empty() {
            assert_eq!(wb.sheet(0).value(1, 0), Value::Empty, "{label}: A2 empty");
        } else {
            assert_eq!(
                wb.sheet(0).value(1, 0),
                Value::text(expected[1][0].as_str()),
                "{label}: A2 space"
            );
        }
        if expected.len() == 3 {
            assert_eq!(
                wb.sheet(0).value(2, 0),
                Value::text("b"),
                "{label}: A3 must stay on row 3 (not shifted to A2)"
            );
        }
    }
}

// ============================================================================
// #1691 — Pseudo-XLS (XMLSS & HTML) OOB R1C1 references become #REF!
// ============================================================================

#[test]
fn m5p3a_1691_pseudo_xls_oob_r1c1_becomes_ref_error_in_xmlss_and_html() {
    let dir = tempfile::tempdir().unwrap();

    let xmlss = r#"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet" xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
<Worksheet ss:Name="Data"><Table>
<Row><Cell><Data ss:Type="Number">80</Data></Cell><Cell ss:Formula="=R[-1]C[-1]"/><Cell ss:Formula="=R0C1"/><Cell ss:Formula="=SUM(R[-1]C[-1]:RC[-1])"/></Row>
<Row><Cell><Data ss:Type="Number">90</Data></Cell><Cell ss:Formula="=R[-1]C[-1]"/></Row>
</Table></Worksheet></Workbook>"#;

    let html = r#"<html xmlns:x="urn:schemas-microsoft-com:office:excel"><head><meta charset="utf-8"></head><body><table><tr><td>80</td><td x:fmla="=R[-1]C[-1]">0</td><td x:fmla="=R0C1">0</td><td x:fmla="=SUM(R[-1]C[-1]:RC[-1])">0</td></tr><tr><td>90</td><td x:fmla="=R[-1]C[-1]">0</td></tr></table></body></html>"#;

    for (kind, payload) in [("xmlss", xmlss), ("html", html)] {
        let path = dir.path().join(format!("pseudo_oob_{kind}.xls"));
        std::fs::write(&path, payload).unwrap();
        let (mut wb, _diag) = xlsx::load_diag(&path).unwrap();
        recalc_all_force(&mut wb);

        // B1 (`=R[-1]C[-1]` at row 0) is out-of-bounds -> must become `=#REF!` and evaluate to #REF!
        assert_eq!(
            wb.sheet(0).formula_of(0, 1),
            Some("=#REF!"),
            "{kind}: B1 OOB R[-1]C[-1] must rewrite to =#REF!, not clamp to =A1"
        );
        assert_eq!(
            wb.sheet(0).value(0, 1),
            Value::Error(ErrKind::Ref),
            "{kind}: B1 must evaluate to #REF!, not 80"
        );

        // C1 (`=R0C1`) absolute row 0 is out-of-bounds -> =#REF!
        assert_eq!(wb.sheet(0).formula_of(0, 2), Some("=#REF!"), "{kind}: C1");
        assert_eq!(wb.sheet(0).value(0, 2), Value::Error(ErrKind::Ref), "{kind}: C1 val");

        // D1 (`=SUM(R[-1]C[-1]:RC[-1])`) range with OOB endpoint -> =SUM(#REF!)
        assert_eq!(wb.sheet(0).formula_of(0, 3), Some("=SUM(#REF!)"), "{kind}: D1");
        assert_eq!(wb.sheet(0).value(0, 3), Value::Error(ErrKind::Ref), "{kind}: D1 val");

        // B2 (`=R[-1]C[-1]` at row 1) is in-bounds -> stays `=A1` = 80
        assert_eq!(wb.sheet(0).formula_of(1, 1), Some("=A1"), "{kind}: B2 formula");
        assert_eq!(wb.sheet(0).value(1, 1), Value::Number(80.0), "{kind}: B2 val");
    }
}

// ============================================================================
// #309 — Explicit "yyyy-mm-dd h:mm" writes custom FORMAT (>= 164), not built-in 22
// ============================================================================

#[test]
fn m5p3a_309_xls_explicit_datetime_format_writes_custom_format_not_builtin_22() {
    let dir = tempfile::tempdir().unwrap();
    let fmt = "yyyy-mm-dd h:mm";

    // 1. Fresh XLS write
    let fresh_path = dir.path().join("dt_fresh.xls");
    let mut wb = Workbook::new_blank();
    let dt_sid = wb.styles.intern(CellStyle {
        format: fmt.into(),
        ..CellStyle::default_dark()
    });
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(45440.5),
            formula: None,
        },
    );
    wb.sheet_mut(0).set_style(0, 0, dt_sid);
    xls_write::write(&fresh_path, &wb).unwrap();

    let (formats, xfs, ixfe) = inspect_xls_formats_xfs_and_cell_xf(&fresh_path, 0, 0);
    let ifmt = u16le(&xfs[usize::from(ixfe)], 2);
    assert!(
        ifmt >= 164,
        "fresh XLS write must emit custom FORMAT (>= 164) for explicit \"{fmt}\", not built-in {ifmt}"
    );
    assert_eq!(
        formats.get(&ifmt).map(String::as_str),
        Some(fmt),
        "fresh XLS write FORMAT[{ifmt}] must store \"{fmt}\" verbatim"
    );
    let reloaded = xlsx::load(&fresh_path).unwrap();
    assert_eq!(reloaded.styles.get(reloaded.sheet(0).style_of(0, 0)).format, fmt);
    assert_eq!(reloaded.display_cell(0, 0, 0), "2024-05-28 12:00");
    assert_eq!(reloaded.sheet(0).value(0, 0), Value::Number(45440.5));

    // 2. Incremental / reloc in-place XLS save
    let inplace_path = dir.path().join("dt_inplace.xls");
    let mut base = Workbook::new_blank();
    base.names.push(("KeepNative".into(), None, "1".into()));
    base.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(1.0),
            formula: None,
        },
    );
    xlsx::save_atomic(&inplace_path, &base).unwrap();

    let mut live = xlsx::load(&inplace_path).unwrap();
    assert!(live.biff8_source.is_some());
    let live_dt_sid = live.styles.intern(CellStyle {
        format: fmt.into(),
        ..CellStyle::default_dark()
    });
    live.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(45440.5),
            formula: None,
        },
    );
    live.sheet_mut(0).set_style(0, 0, live_dt_sid);
    live.dirty = true;
    let receipt = xlsx::save_atomic_with_receipt(&inplace_path, &live).unwrap();
    receipt.adopt_document(&mut live, &inplace_path, true);

    let (formats2, xfs2, ixfe2) = inspect_xls_formats_xfs_and_cell_xf(&inplace_path, 0, 0);
    let ifmt2 = u16le(&xfs2[usize::from(ixfe2)], 2);
    assert!(
        ifmt2 >= 164,
        "in-place XLS reloc save must emit custom FORMAT (>= 164) for explicit \"{fmt}\", not built-in {ifmt2}"
    );
    assert_eq!(
        formats2.get(&ifmt2).map(String::as_str),
        Some(fmt),
        "in-place XLS reloc FORMAT[{ifmt2}] must store \"{fmt}\" verbatim"
    );
    let reloaded2 = xlsx::load(&inplace_path).unwrap();
    assert_eq!(reloaded2.styles.get(reloaded2.sheet(0).style_of(0, 0)).format, fmt);
    assert_eq!(reloaded2.display_cell(0, 0, 0), "2024-05-28 12:00");
}

// ============================================================================
// #1274 — Print HeaderContext date/time uses real local timezone, not UTC+8
// ============================================================================

#[test]
fn m5p3a_1274_print_header_datetime_uses_local_timezone_not_hardcoded_utc8() {
    let serial_to_ym_hm = |serial: f64| -> (String, String) {
        let (y, m, d) = crate::formula::functions::serial_to_date_in(DateSystem::D1900, serial)
            .expect("valid local serial date");
        let rem_secs = ((serial - serial.floor()) * 86_400.0).floor().clamp(0.0, 86_399.0) as u32;
        let hh = rem_secs / 3600;
        let mm = (rem_secs % 3600) / 60;
        (format!("{y:04}-{m:02}-{d:02}"), format!("{hh:02}:{mm:02}"))
    };

    // 1. Runtime parity with the OS local wall clock used by NOW()/TODAY().
    let wb = Workbook::new_blank();
    let before = serial_to_ym_hm(crate::formula::functions::now_serial_uncached_in(DateSystem::D1900));
    let ctx = HeaderContext::for_workbook(&wb, 0);
    let (_, expanded, _) = print::header_parts_with_ctx("&D|&T", 1, 1, None);
    let after = serial_to_ym_hm(crate::formula::functions::now_serial_uncached_in(DateSystem::D1900));

    let got = (ctx.date_str.clone(), ctx.time_str.clone());
    assert!(
        got == before || got == after,
        "HeaderContext::for_workbook must match local wall clock: got={got:?}, expected {before:?} or {after:?}"
    );
    let before_joined = format!("{}|{}", before.0, before.1);
    let after_joined = format!("{}|{}", after.0, after.1);
    assert!(
        expanded == before_joined || expanded == after_joined,
        "header_parts_with_ctx(&D|&T, None) must match local wall clock: got={expanded:?}"
    );

    // 2. Explicit UTC offset formatting across negative, zero, positive, half-hour, and
    //    midnight / year / leap-day crossings.
    assert_eq!(
        print::format_date_time_with_offset(1_781_531_520, 0),
        ("2026-06-15".into(), "13:52".into()),
        "UTC+0 must keep 13:52"
    );
    assert_eq!(
        print::format_date_time_with_offset(1_781_531_520, 8 * 3600),
        ("2026-06-15".into(), "21:52".into()),
        "UTC+8 must format 21:52"
    );
    assert_eq!(
        print::format_date_time_with_offset(1_772_328_600, -5 * 3600),
        ("2026-02-28".into(), "20:30".into()),
        "negative offset crossing midnight backward (2026-03-01 01:30 UTC at -05:00)"
    );
    assert_eq!(
        print::format_date_time_with_offset(1_767_233_700, -8 * 3600),
        ("2025-12-31".into(), "18:15".into()),
        "negative offset crossing year boundary backward (2026-01-01 02:15 UTC at -08:00)"
    );
    assert_eq!(
        print::format_date_time_with_offset(1_709_163_000, 2 * 3600),
        ("2024-02-29".into(), "01:30".into()),
        "positive offset crossing midnight forward into leap day (2024-02-28 23:30 UTC at +02:00)"
    );
    assert_eq!(
        print::format_date_time_with_offset(1_709_237_700, 5 * 3600 + 30 * 60),
        ("2024-03-01".into(), "01:45".into()),
        "positive half-hour offset crossing leap day forward (2024-02-29 20:15 UTC at +05:30)"
    );
    assert_eq!(
        print::format_date_time_with_offset(1_781_531_520, 14 * 3600),
        ("2026-06-16".into(), "03:52".into()),
        "UTC+14 crossing midnight forward"
    );

    // 3. Source-level guard so this test fails RED even on UTC+8 hosts while `secs + 8 * 3600`
    //    remains hardcoded in `print.rs::current_date_time_strings`.
    let print_src = include_str!("print.rs");
    let fn_start = print_src
        .find("fn current_date_time_strings")
        .expect("print.rs must define current_date_time_strings");
    let fn_tail = &print_src[fn_start..];
    let fn_end = fn_tail
        .find("\nimpl HeaderContext")
        .unwrap_or(fn_tail.len().min(2000));
    let fn_body = &fn_tail[..fn_end];
    assert!(
        !fn_body.contains("8 * 3600") && !fn_body.contains("28_800") && !fn_body.contains("28800"),
        "current_date_time_strings must use real local timezone offset, not hardcoded UTC+8:\n{fn_body}"
    );
}
