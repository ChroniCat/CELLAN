//! Portable BIFF8 character resources. Workbook-local FONT and PALETTE indices
//! are resolved at import, so a cell can cross workbooks and table orderings.

use crate::richtext::RichRun;
use crate::xls_style::DEFAULT_PALETTE;
use std::{collections::HashMap, sync::Arc};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct BiffFont {
    /// Complete FONT payload. For palette colors the ICV is normalized to zero.
    pub(crate) body: Vec<u8>,
    pub(crate) palette_rgb: Option<[u8; 3]>,
    unmodeled: bool,
}

impl BiffFont {
    pub(crate) fn has_unmodeled(&self) -> bool {
        self.unmodeled
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct BiffPhonetics {
    /// Complete ExtRst payload, with Phs.ifnt at offset four normalized to zero.
    pub(crate) bytes: Vec<u8>,
    pub(crate) font: Arc<BiffFont>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BiffText {
    pub(crate) runs: Vec<(u16, Arc<BiffFont>)>,
    pub(crate) phonetics: Option<BiffPhonetics>,
    pub(crate) projection: Vec<RichRun>,
}

impl BiffText {
    pub(crate) fn has_unmodeled_runs(&self) -> bool {
        self.runs.iter().any(|(_, font)| font.has_unmodeled())
    }
}

fn word(input: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(input.get(at..at + 2)?.try_into().ok()?))
}

/// Raw records are borrowed during import. Only fonts actually used by source
/// text are decoded and shared; malformed records still occupy their index.
#[derive(Default)]
pub(crate) struct TextFonts<'a> {
    // Physical FONT position paired with its position among decodable styles.
    bodies: Vec<(&'a [u8], usize)>,
    decodable: usize,
    palette: Option<&'a [u8]>,
    resolved: HashMap<u16, Option<Arc<BiffFont>>>,
}

impl<'a> TextFonts<'a> {
    pub(crate) fn observe(&mut self, tag: u16, body: &'a [u8]) {
        match tag {
            0x0031 if self.bodies.len() < 1022 => {
                self.bodies.push((body, self.decodable));
                self.decodable += usize::from(body.len() >= 16);
            }
            0x0092 => self.palette = Some(body),
            _ => {}
        }
    }

    fn physical(index: u16) -> Option<usize> {
        if index == 4 || index > 1022 {
            return None;
        }
        Some(usize::from(index) - usize::from(index > 4))
    }

    /// BiffStyleBuilder adds its compatibility slot at zero for short tables
    /// and at four for regular tables. FormatRun always uses physical BIFF indices.
    pub(crate) fn projection_index(&self, index: u16) -> Option<usize> {
        let &(body, position) = self.bodies.get(Self::physical(index)?)?;
        (body.len() >= 16).then_some(position + usize::from(self.decodable < 4 || position >= 4))
    }

    pub(crate) fn get(&mut self, index: u16) -> Option<Arc<BiffFont>> {
        let physical = Self::physical(index)?;
        self.resolved
            .entry(index)
            .or_insert_with(|| {
                let &(src, _) = self.bodies.get(physical)?;
                let count = usize::from(*src.get(14)?);
                let wide = *src.get(15)?;
                if !(1..=31).contains(&count)
                    || wide > 1
                    || src.len() != 16 + count * (1 + usize::from(wide))
                    || !matches!(word(src, 0)?, 0 | 20..=8191)
                    || !matches!(word(src, 6)?, 0 | 100..=1000)
                    || word(src, 8)? > 2
                    || !matches!(src[10], 0..=2 | 0x21 | 0x22)
                    || src[11] > 5
                {
                    return None;
                }
                let name = &src[16..];
                if wide == 1 {
                    let units = name
                        .chunks_exact(2)
                        .map(|b| u16::from_le_bytes([b[0], b[1]]));
                    if char::decode_utf16(units).any(|ch| !matches!(ch, Ok(c) if c != '\0')) {
                        return None;
                    }
                } else if name.contains(&0) {
                    return None;
                }
                let icv = word(src, 4)?;
                let mut body = src.to_vec();
                let palette_rgb = match icv {
                    8..=63 => {
                        let rgb = if let Some(colors) = self.palette {
                            if word(colors, 0)? != 56 || colors.len() != 2 + 56 * 4 {
                                return None;
                            }
                            let at = 2 + usize::from(icv - 8) * 4;
                            [colors[at], colors[at + 1], colors[at + 2]]
                        } else {
                            DEFAULT_PALETTE[usize::from(icv)]
                        };
                        body[4..6].fill(0);
                        Some(rgb)
                    }
                    // MS-XLS Font permits zero in addition to IcvFont.
                    0 | 0x51 | 0x7fff => None,
                    _ => return None,
                };
                let unmodeled = crate::xls_style::unmodeled_text_font(src)?;
                Some(Arc::new(BiffFont {
                    body,
                    palette_rgb,
                    unmodeled,
                }))
            })
            .clone()
    }
}

fn boundary(units: &[u16], offset: usize) -> bool {
    offset <= units.len()
        && !units
            .get(offset)
            .is_some_and(|u| (0xdc00..=0xdfff).contains(u))
}

/// MS-XLS FormatRun ignores a terminal entry at cch, including its font.
pub(crate) fn checked_runs<'a>(units: &[u16], runs: &'a [(u16, u16)]) -> Option<&'a [(u16, u16)]> {
    if runs.windows(2).any(|r| r[0].0 >= r[1].0)
        || runs
            .iter()
            .any(|&(offset, _)| !boundary(units, usize::from(offset)))
    {
        return None;
    }
    let terminal = runs.last().is_some_and(|r| usize::from(r.0) == units.len());
    Some(&runs[..runs.len() - usize::from(terminal)])
}

impl BiffPhonetics {
    /// Validate the nested lengths, both UTF-16 texts and all run ranges before
    /// accepting a resource for export. Excel may pad an empty ExtRst by a word.
    pub(crate) fn read(
        mut bytes: Vec<u8>,
        base: &[u16],
        fonts: &mut TextFonts<'_>,
    ) -> Option<Self> {
        if word(&bytes, 0)? != 1 || usize::from(word(&bytes, 2)?) + 4 != bytes.len() {
            return None;
        }
        let runs = usize::from(word(&bytes, 8)?);
        let chars = usize::from(word(&bytes, 10)?);
        if runs > 32767 || chars > 32767 || usize::from(word(&bytes, 12)?) != chars {
            return None;
        }
        let run_start = 14 + 2 * chars;
        let empty_padding = runs == 0 && chars == 0 && bytes.get(14..) == Some(&[0, 0]);
        if !empty_padding && bytes.len() != run_start + 6 * runs {
            return None;
        }
        let phonetic: Vec<_> = bytes
            .get(14..run_start)?
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        if char::decode_utf16(phonetic.iter().copied()).any(|ch| ch.is_err()) {
            return None;
        }
        let mut prev = None;
        let mut total = 0;
        for at in (run_start..run_start + 6 * runs).step_by(6) {
            let first = usize::from(word(&bytes, at)?);
            let mom = usize::from(word(&bytes, at + 2)?);
            let len = usize::from(word(&bytes, at + 4)?);
            total += len;
            if first >= phonetic.len()
                || mom >= base.len()
                || len > 32767
                || total > base.len()
                || !boundary(&phonetic, first)
                || !boundary(base, mom)
                || !boundary(base, mom + len)
                || prev.is_some_and(|(fp, mp)| first <= fp || mom <= mp)
            {
                return None;
            }
            prev = Some((first, mom));
        }
        let font = fonts.get(word(&bytes, 4)?)?;
        bytes[4..6].fill(0);
        Some(Self { bytes, font })
    }
}

#[cfg(test)]
mod character_resource_tests {
    use super::*;

    fn font(icv: u16) -> Vec<u8> {
        let mut font = vec![
            200, 0, 4, 0, 0, 0, 0x90, 1, 0, 0, 2, 2, 0x86, 0, 1, 1, b'A', 0,
        ];
        font[4..6].copy_from_slice(&icv.to_le_bytes());
        font
    }

    #[test]
    fn normalized_font_preserves_color_identity_across_source_tables() {
        let a = font(8);
        let b = font(13);
        let fixed = font(0);
        let auto = font(0x7fff);
        let mut first = TextFonts::default();
        first.observe(0x31, &a);
        let mut palette = vec![0xff; 226];
        palette[..2].copy_from_slice(&56u16.to_le_bytes());
        palette[22..25].fill(0); // entry 13, the same RGB as default entry 8
        let mut second = TextFonts::default();
        for body in [&fixed, &auto, &b, &b, &b] {
            second.observe(0x31, body);
        }
        second.observe(0x92, &palette);
        assert_eq!(first.get(0), second.get(5));
        assert_ne!(second.get(0), second.get(5));
        assert_ne!(second.get(1), second.get(0));
        assert!(second.get(4).is_none());
        assert!(second.get(6).is_none());
        assert!(second.get(5).unwrap().has_unmodeled());
        let mut short = a.clone();
        short.pop();
        let unknown_color = font(0x52);
        let short_palette = &palette[..225];
        for bad in [&short, &unknown_color] {
            let mut set = TextFonts::default();
            set.observe(0x31, bad);
            assert!(set.get(0).is_none());
        }
        let mut set = TextFonts::default();
        set.observe(0x31, &a);
        set.observe(0x92, short_palette);
        assert!(set.get(0).is_none());
    }

    #[test]
    fn pronunciation_and_format_ranges_use_utf16_character_boundaries() {
        let units: Vec<_> = "日🌱本".encode_utf16().collect();
        let table = [(0, 0), (3, 1), (4, 4)];
        assert_eq!(checked_runs(&units, &table), Some(&table[..2]));
        assert!(checked_runs(&units, &[(2, 0)]).is_none());
        assert!(checked_runs(&units, &[(3, 0), (1, 1)]).is_none());
        let body = font(8);
        let mut fonts = TextFonts::default();
        for _ in 0..5 {
            fonts.observe(0x31, &body);
        }
        let mut ext = Vec::new();
        for word in [1u16, 30, 5, 0x37, 2, 4, 4] {
            ext.extend(word.to_le_bytes());
        }
        for unit in "に🌱ん".encode_utf16().chain([0, 0, 1, 1, 1, 3]) {
            ext.extend(unit.to_le_bytes());
        }
        let before = ext.clone();
        let captured = BiffPhonetics::read(ext.clone(), &units, &mut fonts).unwrap();
        assert_eq!(&captured.bytes[6..], &before[6..]);
        assert_eq!(&captured.bytes[4..6], &[0, 0]);
        assert_eq!(captured.font, fonts.get(5).unwrap());
        for (at, altered) in [(0, 0), (2, 31), (4, 4), (12, 1), (28, 2), (30, 2), (32, 4)] {
            let mut invalid = ext.clone();
            invalid[at] = altered;
            assert!(
                BiffPhonetics::read(invalid, &units, &mut fonts).is_none(),
                "field {at}"
            );
        }
        ext.pop();
        assert!(BiffPhonetics::read(ext, &units, &mut fonts).is_none());
    }
}
