//! BIFF8 HLINK records for an internal location or URL moniker. File, UNC,
//! display name and target-frame variants need preservation by a richer writer.
use crate::hyperlinks::Hyperlink;

const LINK: &[u8; 16] = &[
    0xd0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9, 0x0b,
];
const URL: &[u8; 16] = &[
    0xe0, 0xc9, 0xea, 0x79, 0xf9, 0xba, 0xce, 0x11, 0x8c, 0x82, 0, 0xaa, 0, 0x4b, 0xa9, 0x0b,
];

fn string(b: &[u8]) -> Option<String> {
    let units: Vec<_> = b
        .chunks_exact(2)
        .map(|v| u16::from_le_bytes([v[0], v[1]]))
        .take_while(|c| *c != 0)
        .collect();
    String::from_utf16(&units).ok()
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
    if !matches!(flags, 8 | 3 | 11) {
        return None;
    }
    let mut at = 32;
    let mut h = Hyperlink {
        span: (r2 - r, c2 - c),
        ..Default::default()
    };
    if flags & 1 != 0 {
        if data.get(at..at + 16)? != URL {
            return None;
        }
        let n = dword(at + 16)? as usize;
        at += 20;
        h.target = string(data.get(at..at.checked_add(n)?)?)?;
        at += n;
        h.external = true;
    }
    if flags & 8 != 0 {
        let n = (dword(at)? as usize).checked_mul(2)?;
        at += 4;
        h.location = string(data.get(at..at.checked_add(n)?)?)?;
    }
    Some(((r, c), h))
}

/// Only promise to round-trip URL kinds represented without auxiliary BIFF records.
pub(crate) fn encode(r: u32, c: u32, h: &Hyperlink) -> Option<Vec<u8>> {
    let r2 = r.checked_add(h.span.0)?;
    let c2 = c.checked_add(h.span.1)?;
    if r2 > 65535 || c2 > 255 || !h.tooltip.is_empty() || !h.attributes.is_empty() {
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
