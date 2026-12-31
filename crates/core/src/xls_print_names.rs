//! BIFF8 built-in `NAME (0x0018)` records for `Print_Area (0x06)` and `Print_Titles (0x07)`.
//!
//! Supports both standard Excel built-in form and WPS 12.0 literal-name form on read:
//! - Excel MS-XLS §2.4.150 (`Lbl`):
//!   `grbit = 0x0020` (`fBuiltin`), `cch = 1`, `flags = 0`, `name = [0x06]` (`Print_Area`) or `[0x07]` (`Print_Titles`), `itab = 1..=N`.
//! - WPS 12.0 quirk (verified on real WPS `.xls` files):
//!   `grbit = 0x0000` (`fBuiltin = 0`), `itab = 1..=N`, literal UTF-16LE (or 8-bit) `"Print_Area"` / `"Print_Titles"` (or `"_xlnm.Print_Area"` / `"_xlnm.Print_Titles"`).
//! - `rgce`:
//!   - `Print_Area`: single `PtgArea3d (0x3B)` (`$c1$r1:$c2$r2`)
//!   - `Print_Titles`:
//!     * row-only (`$r1:$r2`): `PtgArea3d (0x3B)` with `colFirst=0, colLast=255`
//!     * col-only (`$c1:$c2`): `PtgArea3d (0x3B)` with `rwFirst=0, rwLast=65535`
//!     * row+col union: `PtgMemFunc (0x29, 23)` + `PtgArea3d(cols)` + `PtgArea3d(rows)` + `PtgUnion (0x10)`

use crate::model::{Sheet, Workbook};
use crate::xls_formula::{DecodedExternSheet, DecodedSupBook, Externs};

pub(crate) const BUILTIN_PRINT_AREA: u8 = 0x06;
pub(crate) const BUILTIN_PRINT_TITLES: u8 = 0x07;
pub(crate) const BUILTIN_FILTER_DATABASE: u8 = 0x0D;
pub(crate) const BIFF8_MAX_ROW: u32 = 65535;
pub(crate) const BIFF8_MAX_COL: u32 = 255;

const PTG_UNION: u8 = 0x10;
const PTG_PAREN: u8 = 0x15;
const PTG_MEMFUNC: u8 = 0x29;
const PTG_AREA3D_REF: u8 = 0x3B;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuiltinNameKind {
    PrintArea,
    PrintTitles,
    FilterDatabase,
}

#[inline]
fn u16le(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

/// Encode an absolute BIFF8 `PtgArea3d (0x3B)` token (11 bytes).
pub(crate) fn encode_area3d_ptg(ixti: u16, r1: u16, r2: u16, c1: u16, c2: u16) -> [u8; 11] {
    let mut out = [0u8; 11];
    out[0] = PTG_AREA3D_REF;
    out[1..3].copy_from_slice(&ixti.to_le_bytes());
    out[3..5].copy_from_slice(&r1.to_le_bytes());
    out[5..7].copy_from_slice(&r2.to_le_bytes());
    out[7..9].copy_from_slice(&(c1 & 0x00FF).to_le_bytes());
    out[9..11].copy_from_slice(&(c2 & 0x00FF).to_le_bytes());
    out
}

/// Encode a BIFF8 built-in `NAME (0x0018)` record body (single-byte built-in code).
pub(crate) fn encode_builtin_name_body(
    grbit: u16,
    itab_1based: u16,
    builtin_code: u8,
    rgce: &[u8],
) -> Vec<u8> {
    let mut b = Vec::with_capacity(16 + rgce.len());
    b.extend_from_slice(&grbit.to_le_bytes());
    b.push(0); // chKey
    b.push(1); // cch = 1
    b.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes()); // ixals / reserved
    b.extend_from_slice(&itab_1based.to_le_bytes());
    b.extend_from_slice(&[0u8; 4]); // cchCustMenu, cchDescription, cchHelpTopic, cchStatusText
    b.push(0); // fHighByte = 0 (compressed 8-bit)
    b.push(builtin_code);
    b.extend_from_slice(rgce);
    b
}

fn decode_ascii_name(bytes: &[u8], wide: bool) -> Option<String> {
    if wide {
        if bytes.len() % 2 != 0 {
            return None;
        }
        let mut s = String::with_capacity(bytes.len() / 2);
        for chunk in bytes.chunks_exact(2) {
            let u = u16::from_le_bytes([chunk[0], chunk[1]]);
            if u > 0x7F {
                return None;
            }
            s.push(u as u8 as char);
        }
        Some(s)
    } else {
        if !bytes.is_ascii() {
            return None;
        }
        std::str::from_utf8(bytes).ok().map(str::to_owned)
    }
}

fn match_literal_builtin_name(name: &str) -> Option<BuiltinNameKind> {
    if name.eq_ignore_ascii_case("Print_Area") || name.eq_ignore_ascii_case("_xlnm.Print_Area") {
        Some(BuiltinNameKind::PrintArea)
    } else if name.eq_ignore_ascii_case("Print_Titles")
        || name.eq_ignore_ascii_case("_xlnm.Print_Titles")
    {
        Some(BuiltinNameKind::PrintTitles)
    } else if name.eq_ignore_ascii_case("_FilterDatabase")
        || name.eq_ignore_ascii_case("_xlnm._FilterDatabase")
    {
        Some(BuiltinNameKind::FilterDatabase)
    } else {
        None
    }
}

/// Identify whether a `NAME (0x0018)` record is `Print_Area`, `Print_Titles`, or `_FilterDatabase`
/// (in either Excel built-in `fBuiltin=1` form or WPS 12.0 sheet-scoped literal form),
/// returning `(kind, itab_1based, rgce_start)` regardless of whether `rgce` is modeled.
pub(crate) fn inspect_builtin_name_kind(body: &[u8]) -> Option<(BuiltinNameKind, u16, usize)> {
    if body.len() < 16 {
        return None;
    }
    let flags = u16le(body, 0)?;
    let cch = usize::from(body[3]);
    let itab = u16le(body, 8)?;
    let str_flags = body[14];
    if (str_flags & 0x0C) != 0 {
        return None;
    }
    let wide = (str_flags & 1) != 0;
    let name_bytes = cch.checked_mul(if wide { 2 } else { 1 })?;
    let name_end = 15usize.checked_add(name_bytes)?;
    let name_slice = body.get(15..name_end)?;

    if (flags & 0x0020) != 0 {
        if cch != 1 {
            return None;
        }
        let code = if wide {
            u8::try_from(u16::from_le_bytes([name_slice[0], name_slice[1]])).ok()?
        } else {
            name_slice[0]
        };
        let kind = match code {
            BUILTIN_PRINT_AREA => BuiltinNameKind::PrintArea,
            BUILTIN_PRINT_TITLES => BuiltinNameKind::PrintTitles,
            BUILTIN_FILTER_DATABASE => BuiltinNameKind::FilterDatabase,
            _ => return None,
        };
        Some((kind, itab, name_end))
    } else {
        // WPS 12.0 emits Print_Area / Print_Titles with grbit=0x0000 and literal sheet-scoped name.
        if itab == 0 || cch == 0 {
            return None;
        }
        let name = decode_ascii_name(name_slice, wide)?;
        let kind = match_literal_builtin_name(&name)?;
        Some((kind, itab, name_end))
    }
}

/// Strict parser for modeled `Print_Area` / `Print_Titles` / `_FilterDatabase` `NAME (0x0018)` records.
/// Rejects macro/func/vbasic/big flags, hotkey, extra menu/description strings, or trailing `rgcb`.
pub(crate) fn parse_builtin_name_strict(body: &[u8]) -> Option<(BuiltinNameKind, u16, &[u8])> {
    let (kind, itab, rgce_start) = inspect_builtin_name_kind(body)?;
    let flags = u16le(body, 0)?;
    // Disallow fFunc(0x0002), fVBasic(0x0004), fMacro(0x0008), fBig(0x1000)
    if (flags & 0x100E) != 0 {
        return None;
    }
    if body[2] != 0 || body[10..14] != [0, 0, 0, 0] || (body[14] & !1) != 0 {
        return None;
    }
    let cce = usize::from(u16le(body, 4)?);
    let rgce_end = rgce_start.checked_add(cce)?;
    if rgce_end != body.len() {
        return None;
    }
    Some((kind, itab, &body[rgce_start..rgce_end]))
}

/// Parse one `PtgArea3d` (`0x3B`/`0x5B`/`0x7B`) or `PtgRef3d` (`0x3A`/`0x5A`/`0x7A`) at `pos`.
/// Returns `(ixti, r1, c1, r2, c2)` and advances `pos`.
fn parse_one_area3d(rgce: &[u8], pos: &mut usize) -> Option<(u16, u32, u32, u32, u32)> {
    let ptg = *rgce.get(*pos)?;
    match ptg {
        0x3B | 0x5B | 0x7B => {
            let ixti = u16le(rgce, *pos + 1)?;
            let r1 = u32::from(u16le(rgce, *pos + 3)?);
            let r2 = u32::from(u16le(rgce, *pos + 5)?);
            let c1_raw = u16le(rgce, *pos + 7)?;
            let c2_raw = u16le(rgce, *pos + 9)?;
            if (c1_raw & 0x3F00) != 0 || (c2_raw & 0x3F00) != 0 {
                return None;
            }
            let c1 = u32::from(c1_raw & 0x00FF);
            let c2 = u32::from(c2_raw & 0x00FF);
            if r1 > r2 || c1 > c2 {
                return None;
            }
            *pos += 11;
            Some((ixti, r1, c1, r2, c2))
        }
        0x3A | 0x5A | 0x7A => {
            let ixti = u16le(rgce, *pos + 1)?;
            let r = u32::from(u16le(rgce, *pos + 3)?);
            let c_raw = u16le(rgce, *pos + 5)?;
            if (c_raw & 0x3F00) != 0 {
                return None;
            }
            let c = u32::from(c_raw & 0x00FF);
            *pos += 7;
            Some((ixti, r, c, r, c))
        }
        _ => None,
    }
}

/// Parse 1 area or a union of 2 areas from a built-in `NAME` `rgce` token stream.
/// Supports optional leading `PtgMemFunc (0x29)` and optional wrapping `PtgParen (0x15)`.
pub(crate) fn parse_area3d_list(rgce: &[u8]) -> Option<Vec<(u16, u32, u32, u32, u32)>> {
    let mut slice = rgce;
    while slice.last() == Some(&PTG_PAREN) && slice.len() > 1 {
        slice = &slice[..slice.len() - 1];
    }
    if slice.first() == Some(&PTG_MEMFUNC) {
        let sub_len = usize::from(u16le(slice, 1)?);
        if 3 + sub_len != slice.len() {
            return None;
        }
        slice = &slice[3..];
        while slice.last() == Some(&PTG_PAREN) && slice.len() > 1 {
            slice = &slice[..slice.len() - 1];
        }
    }

    let mut pos = 0usize;
    let first = parse_one_area3d(slice, &mut pos)?;
    if pos == slice.len() {
        return Some(vec![first]);
    }
    let second = parse_one_area3d(slice, &mut pos)?;
    if slice.get(pos) == Some(&PTG_UNION) && pos + 1 == slice.len() {
        return Some(vec![first, second]);
    }
    None
}

fn classify_print_titles(
    areas: &[(u16, u32, u32, u32, u32)],
) -> Option<(Option<(u32, u32)>, Option<(u32, u32)>)> {
    let mut rows = None;
    let mut cols = None;
    for &(_, r1, c1, r2, c2) in areas {
        let is_whole_rows = c1 == 0 && c2 == BIFF8_MAX_COL;
        let is_whole_cols = r1 == 0 && r2 == BIFF8_MAX_ROW;
        if is_whole_rows && !is_whole_cols {
            if rows.replace((r1, r2)).is_some() {
                return None;
            }
        } else if is_whole_cols && !is_whole_rows {
            if cols.replace((c1, c2)).is_some() {
                return None;
            }
        } else {
            return None;
        }
    }
    if rows.is_none() && cols.is_none() {
        return None;
    }
    Some((rows, cols))
}

/// Fast single-record predicate for `office_compat::preflight_biff`: returns `true` iff `body`
/// is a modeled `Print_Area` or `Print_Titles` `NAME (0x0018)` record (Excel or WPS form).
pub(crate) fn is_modeled_print_name(body: &[u8]) -> bool {
    let Some((kind, itab, rgce)) = parse_builtin_name_strict(body) else {
        return false;
    };
    if itab == 0 {
        return false;
    }
    match kind {
        BuiltinNameKind::PrintArea => parse_area3d_list(rgce).is_some_and(|a| a.len() == 1),
        BuiltinNameKind::PrintTitles => {
            parse_area3d_list(rgce).is_some_and(|a| classify_print_titles(&a).is_some())
        }
        BuiltinNameKind::FilterDatabase => false,
    }
}

/// Returns `true` if `body` is a `Print_Area` or `Print_Titles` `NAME (0x0018)` record
/// (Excel built-in or WPS sheet-scoped literal) regardless of whether its formula is modeled.
pub(crate) fn is_any_print_name(body: &[u8]) -> bool {
    matches!(
        inspect_builtin_name_kind(body),
        Some((BuiltinNameKind::PrintArea | BuiltinNameKind::PrintTitles, _, _))
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DecodedPrintName {
    PrintArea {
        ws_idx: usize,
        area: (u32, u32, u32, u32),
    },
    PrintTitles {
        ws_idx: usize,
        rows: Option<(u32, u32)>,
        cols: Option<(u32, u32)>,
    },
}

/// Resolve `ixti` against `extern_sheets` + `supbooks` and verify it refers to the exact
/// internal worksheet `target_bof_sheet_idx` (`itab - 1`).
pub(crate) fn verify_internal_ixti(
    ixti: u16,
    target_bof_sheet_idx: usize,
    extern_sheets: &[DecodedExternSheet],
    supbooks: &[DecodedSupBook],
) -> bool {
    let Some(entry) = extern_sheets.get(usize::from(ixti)) else {
        return false;
    };
    if !matches!(
        supbooks.get(usize::from(entry.supbook)),
        Some(DecodedSupBook::SelfBook)
    ) {
        return false;
    }
    let Ok(first) = usize::try_from(entry.first_sheet) else {
        return false;
    };
    let Ok(last) = usize::try_from(entry.last_sheet) else {
        return false;
    };
    first == target_bof_sheet_idx && last == target_bof_sheet_idx
}

/// Decode a `Print_Area` or `Print_Titles` `NAME (0x0018)` record (Excel or WPS form).
///
/// - Returns `None` if `body` is NOT a `Print_Area` / `Print_Titles` name.
/// - Returns `Some(Ok(DecodedPrintName))` if cleanly modeled and sheet-scoped to an internal worksheet.
/// - Returns `Some(Err(()))` if it IS a `Print_Area`/`Print_Titles` record with an unmodeled shape
///   (e.g., multi-area `Print_Area`, mismatched sheet ref, or extra `rgcb`), so the caller keeps the
///   compatibility diagnostic.
pub(crate) fn decode_print_name(
    body: &[u8],
    extern_sheets: &[DecodedExternSheet],
    supbooks: &[DecodedSupBook],
    bof_order_ws_idx: &[Option<usize>],
) -> Option<Result<DecodedPrintName, ()>> {
    if !is_any_print_name(body) {
        return None;
    }
    let Some((kind, itab, rgce)) = parse_builtin_name_strict(body) else {
        return Some(Err(()));
    };
    if itab == 0 {
        return Some(Err(()));
    }
    let bof_idx = usize::from(itab - 1);
    let Some(ws_idx) = bof_order_ws_idx.get(bof_idx).copied().flatten() else {
        return Some(Err(()));
    };
    let Some(areas) = parse_area3d_list(rgce) else {
        return Some(Err(()));
    };
    if !areas
        .iter()
        .all(|&(ixti, ..)| verify_internal_ixti(ixti, bof_idx, extern_sheets, supbooks))
    {
        return Some(Err(()));
    }
    match kind {
        BuiltinNameKind::PrintArea => {
            if areas.len() != 1 {
                return Some(Err(()));
            }
            let (_, r1, c1, r2, c2) = areas[0];
            Some(Ok(DecodedPrintName::PrintArea {
                ws_idx,
                area: (r1, c1, r2, c2),
            }))
        }
        BuiltinNameKind::PrintTitles => {
            let Some((rows, cols)) = classify_print_titles(&areas) else {
                return Some(Err(()));
            };
            Some(Ok(DecodedPrintName::PrintTitles { ws_idx, rows, cols }))
        }
        BuiltinNameKind::FilterDatabase => None,
    }
}

/// True iff this sheet's `print_area`, `title_rows`, and `title_cols` fit BIFF8 `65536 x 256`
/// bounds and are unambiguous when encoded into BIFF8 `Print_Titles` `PtgArea3d` records.
pub(crate) fn can_write_sheet(sheet: &Sheet) -> bool {
    if let Some((r1, c1, r2, c2)) = sheet.page.print_area
        && (r1 > r2 || c1 > c2 || r2 > BIFF8_MAX_ROW || c2 > BIFF8_MAX_COL)
    {
        return false;
    }
    if let Some((r1, r2)) = sheet.page.title_rows
        && (r1 > r2 || r2 > BIFF8_MAX_ROW || (r1 == 0 && r2 == BIFF8_MAX_ROW))
    {
        return false;
    }
    if let Some((c1, c2)) = sheet.page.title_cols
        && (c1 > c2 || c2 > BIFF8_MAX_COL || (c1 == 0 && c2 == BIFF8_MAX_COL))
    {
        return false;
    }
    true
}

/// True iff every worksheet's `Print_Area` / `Print_Titles` in `wb` can be written losslessly to BIFF8.
pub(crate) fn can_write(wb: &Workbook) -> bool {
    wb.sheets.iter().all(can_write_sheet)
}

/// Emit BIFF8 built-in `NAME (0x0018)` record bodies for every worksheet's `print_area` and
/// `title_rows`/`title_cols`. Registers required self-workbook entries into `externs` so
/// `SUPBOOK` + `EXTERNSHEET` are guaranteed present.
///
/// IMPORTANT: Caller MUST emit these built-in `NAME` records AFTER user-defined and `_xlfn.*`
/// `NAME` records so 1-based `PtgName` indices in formulas stay unchanged.
pub(crate) fn encode_builtin_print_names(wb: &Workbook, externs: &mut Externs) -> Vec<Vec<u8>> {
    let mut records = Vec::new();
    for (si, sheet) in wb.sheets.iter().enumerate() {
        let itab = (si + 1) as u16;
        if let Some((r1, c1, r2, c2)) = sheet.page.print_area
            && r1 <= r2
            && c1 <= c2
            && r2 <= BIFF8_MAX_ROW
            && c2 <= BIFF8_MAX_COL
        {
            let ixti = externs.add(0, si as u16, si as u16);
            let rgce = encode_area3d_ptg(ixti, r1 as u16, r2 as u16, c1 as u16, c2 as u16);
            records.push(encode_builtin_name_body(0x0020, itab, BUILTIN_PRINT_AREA, &rgce));
        }

        let valid_rows = sheet
            .page
            .title_rows
            .filter(|&(r1, r2)| r1 <= r2 && r2 <= BIFF8_MAX_ROW && !(r1 == 0 && r2 == BIFF8_MAX_ROW));
        let valid_cols = sheet
            .page
            .title_cols
            .filter(|&(c1, c2)| c1 <= c2 && c2 <= BIFF8_MAX_COL && !(c1 == 0 && c2 == BIFF8_MAX_COL));
        match (valid_rows, valid_cols) {
            (Some((r1, r2)), None) => {
                let ixti = externs.add(0, si as u16, si as u16);
                let rgce =
                    encode_area3d_ptg(ixti, r1 as u16, r2 as u16, 0, BIFF8_MAX_COL as u16);
                records.push(encode_builtin_name_body(
                    0x0020,
                    itab,
                    BUILTIN_PRINT_TITLES,
                    &rgce,
                ));
            }
            (None, Some((c1, c2))) => {
                let ixti = externs.add(0, si as u16, si as u16);
                let rgce =
                    encode_area3d_ptg(ixti, 0, BIFF8_MAX_ROW as u16, c1 as u16, c2 as u16);
                records.push(encode_builtin_name_body(
                    0x0020,
                    itab,
                    BUILTIN_PRINT_TITLES,
                    &rgce,
                ));
            }
            (Some((r1, r2)), Some((c1, c2))) => {
                let ixti = externs.add(0, si as u16, si as u16);
                let cols_ptg =
                    encode_area3d_ptg(ixti, 0, BIFF8_MAX_ROW as u16, c1 as u16, c2 as u16);
                let rows_ptg =
                    encode_area3d_ptg(ixti, r1 as u16, r2 as u16, 0, BIFF8_MAX_COL as u16);
                let mut rgce = Vec::with_capacity(26);
                rgce.push(PTG_MEMFUNC);
                rgce.extend_from_slice(&23u16.to_le_bytes()); // 11 + 11 + 1
                rgce.extend_from_slice(&cols_ptg);
                rgce.extend_from_slice(&rows_ptg);
                rgce.push(PTG_UNION);
                records.push(encode_builtin_name_body(
                    0x0020,
                    itab,
                    BUILTIN_PRINT_TITLES,
                    &rgce,
                ));
            }
            (None, None) => {}
        }
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Sheet, Workbook};

    fn make_wps_literal_name(itab: u16, name: &str, wide: bool, rgce: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&0x0000u16.to_le_bytes()); // WPS grbit = 0 (fBuiltin = 0!)
        b.push(0); // chKey
        b.push(name.chars().count() as u8); // cch
        b.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&itab.to_le_bytes());
        b.extend_from_slice(&[0u8; 4]);
        if wide {
            b.push(1);
            for u in name.encode_utf16() {
                b.extend_from_slice(&u.to_le_bytes());
            }
        } else {
            b.push(0);
            b.extend_from_slice(name.as_bytes());
        }
        b.extend_from_slice(rgce);
        b
    }

    #[test]
    fn roundtrip_print_area_and_all_title_modes() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].page.print_area = Some((0, 0, 44, 8));
        wb.sheets[0].page.title_rows = Some((0, 3));

        let mut s2 = Sheet::new("Sheet2");
        s2.page.title_cols = Some((0, 1));
        wb.sheets.push(s2);

        let mut s3 = Sheet::new("Sheet3");
        s3.page.print_area = Some((2, 1, 20, 6));
        s3.page.title_rows = Some((0, 1));
        s3.page.title_cols = Some((0, 0));
        wb.sheets.push(s3);

        assert!(can_write(&wb));

        let mut externs = Externs::default();
        let recs = encode_builtin_print_names(&wb, &mut externs);
        assert_eq!(recs.len(), 5);

        let supbooks = vec![DecodedSupBook::SelfBook];
        let decoded_externs: Vec<DecodedExternSheet> = externs
            .entries
            .iter()
            .map(|&(supbook, f, l)| DecodedExternSheet {
                supbook,
                first_sheet: f as i16,
                last_sheet: l as i16,
            })
            .collect();
        let bof_map = vec![Some(0), Some(1), Some(2)];
        let mut decoded = Vec::new();
        for body in &recs {
            assert!(is_modeled_print_name(body));
            let res = decode_print_name(body, &decoded_externs, &supbooks, &bof_map)
                .expect("should recognize print name")
                .expect("should decode cleanly");
            decoded.push(res);
        }

        assert_eq!(
            decoded,
            vec![
                DecodedPrintName::PrintArea { ws_idx: 0, area: (0, 0, 44, 8) },
                DecodedPrintName::PrintTitles { ws_idx: 0, rows: Some((0, 3)), cols: None },
                DecodedPrintName::PrintTitles { ws_idx: 1, rows: None, cols: Some((0, 1)) },
                DecodedPrintName::PrintArea { ws_idx: 2, area: (2, 1, 20, 6) },
                DecodedPrintName::PrintTitles {
                    ws_idx: 2,
                    rows: Some((0, 1)),
                    cols: Some((0, 0)),
                },
            ]
        );
    }

    #[test]
    fn decodes_wps12_literal_utf16_and_ascii_print_names() {
        let supbooks = vec![DecodedSupBook::SelfBook];
        let externs = vec![
            DecodedExternSheet { supbook: 0, first_sheet: 0, last_sheet: 0 },
            DecodedExternSheet { supbook: 0, first_sheet: 1, last_sheet: 1 },
        ];
        let bof_map = vec![Some(0), Some(1)];

        let area_rgce = encode_area3d_ptg(0, 0, 44, 0, 8);
        let wps_area = make_wps_literal_name(1, "Print_Area", true, &area_rgce);
        assert!(is_any_print_name(&wps_area));
        assert!(is_modeled_print_name(&wps_area));
        assert_eq!(
            decode_print_name(&wps_area, &externs, &supbooks, &bof_map),
            Some(Ok(DecodedPrintName::PrintArea {
                ws_idx: 0,
                area: (0, 0, 44, 8),
            }))
        );

        let titles_rgce = encode_area3d_ptg(1, 0, 3, 0, 255);
        let wps_titles = make_wps_literal_name(2, "_xlnm.Print_Titles", false, &titles_rgce);
        assert!(is_any_print_name(&wps_titles));
        assert!(is_modeled_print_name(&wps_titles));
        assert_eq!(
            decode_print_name(&wps_titles, &externs, &supbooks, &bof_map),
            Some(Ok(DecodedPrintName::PrintTitles {
                ws_idx: 1,
                rows: Some((0, 3)),
                cols: None,
            }))
        );

        // Workbook-scoped (itab=0) literal name must NOT be hijacked as a built-in print name.
        let global_literal = make_wps_literal_name(0, "Print_Area", true, &area_rgce);
        assert!(!is_any_print_name(&global_literal));
        assert!(!is_modeled_print_name(&global_literal));
        assert_eq!(decode_print_name(&global_literal, &externs, &supbooks, &bof_map), None);
    }

    #[test]
    fn multi_area_print_area_is_reported_unmodeled_and_out_of_bounds_rejected() {
        let a1 = encode_area3d_ptg(0, 0, 5, 0, 3);
        let a2 = encode_area3d_ptg(0, 10, 15, 0, 3);
        let mut rgce = Vec::new();
        rgce.push(PTG_MEMFUNC);
        rgce.extend_from_slice(&23u16.to_le_bytes());
        rgce.extend_from_slice(&a1);
        rgce.extend_from_slice(&a2);
        rgce.push(PTG_UNION);
        let body = encode_builtin_name_body(0x0020, 1, BUILTIN_PRINT_AREA, &rgce);
        assert!(is_any_print_name(&body));
        assert!(!is_modeled_print_name(&body));
        assert_eq!(
            decode_print_name(
                &body,
                &[DecodedExternSheet { supbook: 0, first_sheet: 0, last_sheet: 0 }],
                &[DecodedSupBook::SelfBook],
                &[Some(0)]
            ),
            Some(Err(()))
        );

        let mut wb = Workbook::new_blank();
        wb.sheets[0].page.print_area = Some((0, 0, 70_000, 5));
        assert!(!can_write(&wb));
    }
}
