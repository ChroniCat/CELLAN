//! BIFF8 HLINK (0x01B8) and HLINKTOOLTIP (0x0800) records.
//!
//! `decode` parses standard MS-OSHARED 2.3.7.1 hyperlink records including URL
//! monikers, File monikers, UNC paths, optional displayName / targetFrameName /
//! textMark / GUID / FILETIME fields. `is_losslessly_encodable` preserves the
//! strict round-trip boundary for `encode` so BIFF8 write/compat checks still
//! know when auxiliary HLINK fields require Office/surgical preservation.
use crate::hyperlinks::Hyperlink;

const LINK: &[u8; 16] = &[
    0xd0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9, 0x0b,
];
const URL: &[u8; 16] = &[
    0xe0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9, 0x0b,
];
const FILE_MONIKER: &[u8; 16] = &[
    0x03, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

fn string(b: &[u8]) -> Option<String> {
    let units: Vec<_> = b
        .chunks_exact(2)
        .map(|v| u16::from_le_bytes([v[0], v[1]]))
        .take_while(|c| *c != 0)
        .collect();
    String::from_utf16(&units).ok()
}

fn read_utf16_str(data: &[u8], at: &mut usize) -> Option<String> {
    let cch = u32::from_le_bytes(data.get(*at..*at + 4)?.try_into().ok()?) as usize;
    let byte_len = cch.checked_mul(2)?;
    *at += 4;
    let slice = data.get(*at..at.checked_add(byte_len)?)?;
    *at += byte_len;
    string(slice)
}

fn decode_file_moniker(data: &[u8], at: &mut usize) -> Option<String> {
    let word = |p: usize| Some(u16::from_le_bytes(data.get(p..p + 2)?.try_into().ok()?));
    let dword = |p: usize| Some(u32::from_le_bytes(data.get(p..p + 4)?.try_into().ok()?));
    let c_anti = word(*at)? as usize;
    *at += 2;
    let ansi_len = dword(*at)? as usize;
    *at += 4;
    let ansi_bytes = data.get(*at..at.checked_add(ansi_len)?)?;
    *at += ansi_len;
    // endServer(2) + versionNumber(2) + reserved(20)
    *at = at.checked_add(24)?;
    if *at > data.len() {
        return None;
    }
    let unicode_block_len = dword(*at)? as usize;
    *at += 4;
    let unicode_block = data.get(*at..at.checked_add(unicode_block_len)?)?;
    *at += unicode_block_len;

    let path = if unicode_block.len() >= 6 {
        let char_bytes = u32::from_le_bytes(unicode_block[0..4].try_into().ok()?) as usize;
        let key_val = u16::from_le_bytes([unicode_block[4], unicode_block[5]]);
        if key_val == 3 && char_bytes <= unicode_block.len().saturating_sub(6) {
            prepend_c_anti(string(&unicode_block[6..6 + char_bytes])?, c_anti)
        } else {
            decode_ansi_file_path(ansi_bytes, c_anti)
        }
    } else {
        decode_ansi_file_path(ansi_bytes, c_anti)
    };
    (!path.is_empty()).then_some(path)
}

fn is_relative_file_moniker_path(path: &str) -> bool {
    let b = path.as_bytes();
    if b.is_empty() {
        return false;
    }
    if b[0] == b'\\' || b[0] == b'/' {
        return false;
    }
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return false;
    }
    true
}

fn prepend_c_anti(decoded: String, c_anti: usize) -> String {
    if c_anti == 0 || !is_relative_file_moniker_path(&decoded) {
        return decoded;
    }
    let mut out = String::with_capacity(c_anti.saturating_mul(3).saturating_add(decoded.len()));
    for _ in 0..c_anti {
        out.push_str("..\\");
    }
    out.push_str(&decoded);
    out
}

fn decode_ansi_file_path(ansi_bytes: &[u8], c_anti: usize) -> String {
    let trimmed = match ansi_bytes.iter().position(|&b| b == 0) {
        Some(pos) => &ansi_bytes[..pos],
        None => ansi_bytes,
    };
    let (decoded, _) = encoding_rs::GBK.decode_without_bom_handling(trimmed);
    prepend_c_anti(decoded.into_owned(), c_anti)
}

pub(crate) fn decode(data: &[u8]) -> Option<((u32, u32), Hyperlink)> {
    let word = |at| {
        Some(u32::from(u16::from_le_bytes(
            data.get(at..at + 2)?.try_into().ok()?,
        )))
    };
    let dword = |at| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let (r, c) = (word(0)?, word(4)?);
    let (r2, c2) = (word(2)?, word(6)?);
    if r2 < r || c2 < c || c2 >= 256 || data.get(8..24)? != LINK || dword(24)? != 2 {
        return None;
    }
    let flags = dword(28)?;
    let mut at = 32;
    let mut h = Hyperlink {
        span: (r2 - r, c2 - c),
        ..Default::default()
    };
    // 1. displayName (bit 4: 0x10)
    if flags & 0x10 != 0 {
        let _display = read_utf16_str(data, &mut at)?;
    }
    // 2. targetFrameName (bit 7: 0x80)
    if flags & 0x80 != 0 {
        let _frame = read_utf16_str(data, &mut at)?;
    }
    // 3. UNC path (bit 8: 0x0100) or OLE moniker (bit 0: 0x01)
    if flags & 0x0100 != 0 {
        h.target = read_utf16_str(data, &mut at)?;
        h.external = true;
    } else if flags & 0x01 != 0 {
        let clsid = data.get(at..at + 16)?;
        at += 16;
        if clsid == URL {
            let n = dword(at)? as usize;
            at += 4;
            h.target = string(data.get(at..at.checked_add(n)?)?)?;
            at += n;
            h.external = true;
        } else if clsid == FILE_MONIKER {
            h.target = decode_file_moniker(data, &mut at)?;
            h.external = true;
        } else {
            return None;
        }
    }
    // 4. textMark / location (bit 3: 0x08)
    if flags & 0x08 != 0 {
        h.location = read_utf16_str(data, &mut at)?;
    }
    // 5. Optional GUID (bit 5: 0x20) + FILETIME (bit 6: 0x40)
    if flags & 0x20 != 0 {
        at = at.checked_add(16)?;
        if at > data.len() {
            return None;
        }
    }
    if flags & 0x40 != 0 {
        at = at.checked_add(8)?;
        if at > data.len() {
            return None;
        }
    }
    (!h.target.is_empty() || !h.location.is_empty()).then_some(((r, c), h))
}

/// Decode BIFF8 `HLINKTOOLTIP (0x0800)` ScreenTip record (`[MS-XLS]` 2.4.139).
pub(crate) fn decode_tooltip(data: &[u8]) -> Option<((u32, u32), String)> {
    let word = |at| {
        Some(u32::from(u16::from_le_bytes(
            data.get(at..at + 2)?.try_into().ok()?,
        )))
    };
    if word(0)? != 0x0800 {
        return None;
    }
    let (r, r2, c, c2) = (word(2)?, word(4)?, word(6)?, word(8)?);
    if r2 < r || c2 < c || c2 >= 256 {
        return None;
    }
    let tip = string(data.get(10..)?)?;
    (!tip.is_empty()).then_some(((r, c), tip))
}

/// True only when this HLINK record can be losslessly round-tripped by `encode`.
pub(crate) fn is_losslessly_encodable(data: &[u8]) -> bool {
    let Some(flags_bytes) = data.get(28..32) else {
        return false;
    };
    let flags = u32::from_le_bytes(flags_bytes.try_into().unwrap());
    if !matches!(flags, 8 | 3 | 11) {
        return false;
    }
    let Some(((r, c), link)) = decode(data) else {
        return false;
    };
    encode(r, c, &link).as_deref() == Some(data)
}

fn encode_hlink_body(r: u32, c: u32, h: &Hyperlink) -> Option<Vec<u8>> {
    let r2 = r.checked_add(h.span.0)?;
    let c2 = c.checked_add(h.span.1)?;
    if r2 > 65535 || c2 > 255 || !h.attributes.is_empty() {
        return None;
    }
    let external = h.external && !h.target.is_empty();
    if (external
        && !["http://", "https://", "mailto:", "ftp://"]
            .iter()
            .any(|p| h.target.to_ascii_lowercase().starts_with(p)))
        || (!external && (!h.target.is_empty() || h.location.is_empty()))
    {
        return None;
    }
    let mut out = Vec::new();
    for n in [r, r2, c, c2] {
        out.extend((n as u16).to_le_bytes());
    }
    out.extend(LINK);
    out.extend(2u32.to_le_bytes());
    let flags = (if external { 3u32 } else { 0 }) | if !h.location.is_empty() { 8 } else { 0 };
    out.extend(flags.to_le_bytes());
    if external {
        out.extend(URL);
        let text: Vec<u8> = h
            .target
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        out.extend((text.len() as u32).to_le_bytes());
        out.extend(text);
    }
    if !h.location.is_empty() {
        let text: Vec<u8> = h
            .location
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        out.extend(((text.len() / 2) as u32).to_le_bytes());
        out.extend(text);
    }
    (out.len() <= 8224).then_some(out)
}

/// Encode BIFF8 `HLINKTOOLTIP (0x0800)` ScreenTip record body (`[MS-XLS]` §2.4.139).
pub(crate) fn encode_tooltip(r: u32, c: u32, h: &Hyperlink) -> Option<Vec<u8>> {
    if h.tooltip.is_empty() {
        return None;
    }
    let r2 = r.checked_add(h.span.0)?;
    let c2 = c.checked_add(h.span.1)?;
    if r2 > 65535 || c2 > 255 {
        return None;
    }
    let mut out = Vec::with_capacity(10 + (h.tooltip.len() + 1) * 2);
    out.extend_from_slice(&0x0800u16.to_le_bytes());
    for n in [r, r2, c, c2] {
        out.extend_from_slice(&(n as u16).to_le_bytes());
    }
    for u in h.tooltip.encode_utf16().chain([0]) {
        out.extend_from_slice(&u.to_le_bytes());
    }
    (out.len() <= 8224).then_some(out)
}

/// Encode a BIFF8 `HLINK (0x01B8)` body plus optional `HLINKTOOLTIP (0x0800)` body
/// for lossless variable-length BIFF8 container patching.
pub(crate) fn encode_biff8_pair(r: u32, c: u32, h: &Hyperlink) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let hlink = encode_hlink_body(r, c, h)?;
    let tooltip = if h.tooltip.is_empty() {
        None
    } else {
        Some(encode_tooltip(r, c, h)?)
    };
    Some((hlink, tooltip))
}

/// Only promise to round-trip URL kinds represented without auxiliary BIFF records.
pub(crate) fn encode(r: u32, c: u32, h: &Hyperlink) -> Option<Vec<u8>> {
    if !h.tooltip.is_empty() {
        return None;
    }
    encode_hlink_body(r, c, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16_counted(s: &str) -> Vec<u8> {
        let units: Vec<u16> = s.encode_utf16().chain([0]).collect();
        let mut out = (units.len() as u32).to_le_bytes().to_vec();
        for u in units {
            out.extend(u.to_le_bytes());
        }
        out
    }

    #[test]
    fn decodes_url_hlink_with_display_name_location_and_tooltip() {
        // Real-world Excel/WPS .xls URL hyperlink: flags = 0x1F (Moniker|Abs|SiteDisplay|Location|DisplayName)
        let mut rec = Vec::new();
        for n in [40u16, 40, 1, 1] {
            rec.extend(n.to_le_bytes());
        }
        rec.extend(LINK);
        rec.extend(2u32.to_le_bytes());
        rec.extend(0x001fu32.to_le_bytes());
        rec.extend(utf16_counted("货柜滞港预警"));
        rec.extend(URL);
        let mut url_payload: Vec<u8> = "https://designer-manage.hollantex.net"
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        // Append optional 24-byte URL moniker trailer (GUID + version + flags)
        url_payload.extend([0u8; 24]);
        rec.extend((url_payload.len() as u32).to_le_bytes());
        rec.extend(url_payload);
        rec.extend(utf16_counted("/alerts"));

        let (pos, link) = decode(&rec).expect("must decode Excel/WPS HLINK with displayName");
        assert_eq!(pos, (40, 1));
        assert!(link.external);
        assert_eq!(link.target, "https://designer-manage.hollantex.net");
        assert_eq!(link.location, "/alerts");
        assert!(
            !is_losslessly_encodable(&rec),
            "HLINK with displayName must remain flagged for lossless round-trip checks"
        );

        // HLINKTOOLTIP (0x0800)
        let mut tip_rec = Vec::new();
        for n in [0x0800u16, 40, 40, 1, 1] {
            tip_rec.extend(n.to_le_bytes());
        }
        for u in "打开预警系统".encode_utf16().chain([0]) {
            tip_rec.extend(u.to_le_bytes());
        }
        assert_eq!(
            decode_tooltip(&tip_rec),
            Some(((40, 1), "打开预警系统".to_string()))
        );
    }

    #[test]
    fn decodes_unc_and_file_moniker_hlinks() {
        // UNC hyperlink (flags = 0x103)
        let mut unc = Vec::new();
        for n in [2u16, 2, 3, 3] {
            unc.extend(n.to_le_bytes());
        }
        unc.extend(LINK);
        unc.extend(2u32.to_le_bytes());
        unc.extend(0x0103u32.to_le_bytes());
        unc.extend(utf16_counted(r"\\fileserver\finance\report.xlsx"));
        let (pos, link) = decode(&unc).expect("must decode UNC HLINK");
        assert_eq!(pos, (2, 3));
        assert!(link.external);
        assert_eq!(link.target, r"\\fileserver\finance\report.xlsx");

        // File moniker with Unicode block (flags = 0x03)
        let mut fm = Vec::new();
        for n in [5u16, 5, 0, 0] {
            fm.extend(n.to_le_bytes());
        }
        fm.extend(LINK);
        fm.extend(2u32.to_le_bytes());
        fm.extend(0x0003u32.to_le_bytes());
        fm.extend(FILE_MONIKER);
        fm.extend(0u16.to_le_bytes()); // cAnti
        let ansi = b"invoice.pdf\0";
        fm.extend((ansi.len() as u32).to_le_bytes());
        fm.extend(ansi);
        fm.extend(0xffffu16.to_le_bytes()); // endServer
        fm.extend(0xdeadu16.to_le_bytes()); // version
        fm.extend([0u8; 20]); // reserved
        let uni: Vec<u8> = "发票.pdf"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        fm.extend(((uni.len() + 6) as u32).to_le_bytes());
        fm.extend((uni.len() as u32).to_le_bytes());
        fm.extend(3u16.to_le_bytes());
        fm.extend(uni);
        let (pos, link) = decode(&fm).expect("must decode FileMoniker HLINK");
        assert_eq!(pos, (5, 0));
        assert!(link.external);
        assert_eq!(link.target, "发票.pdf");
    }

    #[test]
    fn decodes_unicode_relative_file_moniker_with_c_anti_traversal() {
        let make_fm = |c_anti: u16, ansi: &[u8], unicode: &str| -> Vec<u8> {
            let mut fm = Vec::new();
            for n in [1u16, 1, 2, 2] {
                fm.extend(n.to_le_bytes());
            }
            fm.extend(LINK);
            fm.extend(2u32.to_le_bytes());
            fm.extend(0x0003u32.to_le_bytes());
            fm.extend(FILE_MONIKER);
            fm.extend(c_anti.to_le_bytes());
            fm.extend((ansi.len() as u32).to_le_bytes());
            fm.extend(ansi);
            fm.extend(0xffffu16.to_le_bytes());
            fm.extend(0xdeadu16.to_le_bytes());
            fm.extend([0u8; 20]);
            let uni: Vec<u8> = unicode
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            fm.extend(((uni.len() + 6) as u32).to_le_bytes());
            fm.extend((uni.len() as u32).to_le_bytes());
            fm.extend(3u16.to_le_bytes());
            fm.extend(uni);
            fm
        };

        let (_, rel1) = decode(&make_fm(1, b"sub\\book.xlsx\0", r"附件\预算表.xlsx")).unwrap();
        assert_eq!(rel1.target, r"..\附件\预算表.xlsx");

        let (_, rel2) = decode(&make_fm(2, b"sub\\book.xlsx\0", r"共享\2026报表.xlsx")).unwrap();
        assert_eq!(rel2.target, r"..\..\共享\2026报表.xlsx");

        let (_, rel0) = decode(&make_fm(0, b"book.xlsx\0", "发票.pdf")).unwrap();
        assert_eq!(rel0.target, "发票.pdf");

        // Absolute Unicode paths must never be corrupted with leading `..\`.
        let (_, abs_drive) =
            decode(&make_fm(1, b"D:\\book.xlsx\0", r"D:\财务\预算表.xlsx")).unwrap();
        assert_eq!(abs_drive.target, r"D:\财务\预算表.xlsx");

        let (_, abs_unc) =
            decode(&make_fm(2, b"\\\\srv\\s\\a.xlsx\0", r"\\srv\share\预算表.xlsx")).unwrap();
        assert_eq!(abs_unc.target, r"\\srv\share\预算表.xlsx");
    }

    #[test]
    fn encodes_and_decodes_biff8_pair_with_tooltip_roundtrip() {
        let h = Hyperlink {
            target: "https://finance.example.com/report".into(),
            location: "tab1".into(),
            tooltip: "点击打开财务报表".into(),
            external: true,
            span: (0, 0),
            ..Default::default()
        };
        assert!(encode(3, 2, &h).is_none(), "strict encode without tooltip record stays None");
        let (hlink_body, tip_body) =
            encode_biff8_pair(3, 2, &h).expect("encode_biff8_pair must encode URL + tooltip");
        let ((r, c), mut decoded) = decode(&hlink_body).expect("decode HLINK");
        assert_eq!((r, c), (3, 2));
        let ((tr, tc), tip) =
            decode_tooltip(tip_body.as_ref().expect("expected HLINKTOOLTIP")).expect("decode tooltip");
        assert_eq!((tr, tc), (3, 2));
        decoded.tooltip = tip;
        assert_eq!(decoded, h);
    }
}
