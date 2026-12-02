//! Reassign source workbook font and palette references before emitting BIFF8 text.
use super::{CONTINUE, FONT, MAX_BIFF_BODY, Palette, TPL_FONTS_XFS, Tables, begin_rec, end_rec};
use crate::{
    biff_text::{BiffFont, BiffPhonetics, BiffText},
    richtext::RichRun,
    style::CellStyle,
};
use anyhow::{Context, Result, ensure};
use std::{collections::HashMap, sync::Arc};

/// Plain entries have no StringFormat. Only decorated SST entries pay for this data.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct StringFormat {
    pub(super) runs: Arc<[(u16, u16)]>,
    pub(super) phonetics: Option<PhoneticBytes>,
}

impl StringFormat {
    pub(super) fn from_runs(runs: Vec<(u16, u16)>) -> Self {
        Self {
            runs: runs.into(),
            phonetics: None,
        }
    }

    pub(super) fn from_source(
        tables: &mut Tables,
        text: &str,
        source: &BiffText,
        current: Option<&[RichRun]>,
        normal: &CellStyle,
    ) -> Result<Self> {
        let current = current.unwrap_or_default();
        let runs = if current == source.projection && !source.runs.is_empty() {
            let tail = current.iter().try_fold(text, |remaining, run| {
                remaining.strip_prefix(run.text.as_str())
            });
            ensure!(
                current.is_empty() || tail == Some(""),
                "源格式段文本与当前单元格文本不一致"
            );
            source
                .runs
                .iter()
                .map(|(start, font)| {
                    Ok((
                        *start,
                        tables
                            .fonts
                            .import(font, &mut tables.palette, tables.base_fonts)?,
                    ))
                })
                .collect::<Result<Vec<_>>>()?
        } else if !current.is_empty() || source.has_unmodeled_runs() {
            let replacements = if source.has_unmodeled_runs() {
                let end = u16::try_from(text.encode_utf16().count())?;
                source
                    .edited_special_fonts(current, end, normal)?
                    .into_iter()
                    .map(|(start, _, font)| {
                        let id = match font {
                            std::borrow::Cow::Borrowed(f) => {
                                tables
                                    .fonts
                                    .import(f, &mut tables.palette, tables.base_fonts)?
                            }
                            std::borrow::Cow::Owned(f) => tables.fonts.import_value(
                                &f,
                                &mut tables.palette,
                                tables.base_fonts,
                            )?,
                        };
                        Ok((start, id))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                Vec::new()
            };
            let aligned = source.split_edited_runs(current)?;
            tables.rich_formats(text, &aligned, normal, &replacements)?
        } else {
            Vec::new()
        };
        let phonetics = source
            .phonetics
            .as_ref()
            .map(|p| PhoneticBytes::new(p, tables))
            .transpose()?;
        Ok(Self {
            runs: runs.into(),
            phonetics,
        })
    }
}

/// Keep numeric FONT indices cheap on the usual worksheet-style path. The
/// byte index (including the immutable Excel template) is built only on import.
#[derive(Default)]
pub(super) struct FontRecords {
    pub(super) added: Vec<Arc<[u8]>>,
    by_body: Option<HashMap<Arc<[u8]>, u16>>,
    // Each key refers to an Arc retained by the immutable source workbook.
    by_source: HashMap<*const BiffFont, u16>,
}

fn font_index(ordinal: usize) -> u16 {
    u16::try_from(ordinal + usize::from(ordinal >= 4)).unwrap_or(u16::MAX)
}

impl FontRecords {
    pub(super) fn from_existing(bodies: &[Vec<u8>]) -> Self {
        let mut by_body = HashMap::new();
        for (physical, body) in bodies.iter().enumerate() {
            by_body.entry(Arc::from(body.as_slice())).or_insert(font_index(physical));
        }
        Self { by_body: Some(by_body), ..Self::default() }
    }

    pub(super) fn add(&mut self, base: u16, body: Vec<u8>) -> u16 {
        if let Some(&id) = self
            .by_body
            .as_ref()
            .and_then(|map| map.get(body.as_slice()))
        {
            return id;
        }
        let id = font_index(usize::from(base) + self.added.len());
        let body: Arc<[u8]> = body.into();
        if let Some(map) = &mut self.by_body {
            map.insert(body.clone(), id);
        }
        self.added.push(body);
        id
    }

    // Only workbook-owned fonts have stable addresses across the entire export.
    fn import(&mut self, source: &BiffFont, palette: &mut Palette, base: u16) -> Result<u16> {
        let identity = std::ptr::from_ref(source);
        if let Some(&id) = self.by_source.get(&identity) {
            return Ok(id);
        }
        let id = self.import_value(source, palette, base)?;
        self.by_source.insert(identity, id);
        Ok(id)
    }

    fn import_value(&mut self, source: &BiffFont, palette: &mut Palette, base: u16) -> Result<u16> {
        self.by_body.get_or_insert_with(|| {
            let mut map = HashMap::new();
            let mut bytes = TPL_FONTS_XFS;
            let mut ordinal = 0;
            while bytes.len() >= 4 {
                let kind = u16::from_le_bytes([bytes[0], bytes[1]]);
                let len = usize::from(u16::from_le_bytes([bytes[2], bytes[3]]));
                let (body, rest) = bytes[4..].split_at(len);
                if kind == FONT {
                    map.entry(Arc::from(body)).or_insert(font_index(ordinal));
                    ordinal += 1;
                }
                bytes = rest;
            }
            for (index, body) in self.added.iter().enumerate() {
                map.entry(body.clone())
                    .or_insert(font_index(usize::from(base) + index));
            }
            map
        });
        let mut body = source.body.clone();
        ensure!(
            (16..=MAX_BIFF_BODY).contains(&body.len()),
            "源 FONT 记录长度无效"
        );
        if let Some(rgb) = source.palette_rgb {
            let index = palette.index(rgb);
            ensure!(
                palette.colors[usize::from(index)] == rgb,
                "调色板无法精确保存源字体颜色 #{:02X}{:02X}{:02X}",
                rgb[0],
                rgb[1],
                rgb[2]
            );
            body[4..6].copy_from_slice(&u16::from(index).to_le_bytes());
        }
        let id = self.add(base, body);
        ensure!(id <= 1022, "工作簿超出 .xls 的字体索引上限 1022");
        Ok(id)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct PhoneticBytes {
    bytes: Arc<[u8]>,
    chars_end: usize,
    runs_end: usize,
}

impl PhoneticBytes {
    /// An unrelated provider string retains its exact extension, including
    /// its original workbook-local font. Only long extensions need boundaries.
    pub(super) fn from_record(bytes: Vec<u8>) -> Result<Self> {
        let (chars_end, runs_end) = if bytes.len() > MAX_BIFF_BODY {
            let counts = bytes.get(8..12).context("长注音记录缺少边界")?;
            let chars_end = 14 + 2 * usize::from(u16::from_le_bytes([counts[2], counts[3]]));
            let runs_end = chars_end + 6 * usize::from(u16::from_le_bytes([counts[0], counts[1]]));
            ensure!(runs_end <= bytes.len(), "长注音记录边界超出长度");
            (chars_end, runs_end)
        } else {
            (0, 0)
        };
        Ok(Self { bytes: bytes.into(), chars_end, runs_end })
    }

    fn new(source: &BiffPhonetics, tables: &mut Tables) -> Result<Self> {
        let mut bytes = source.bytes.clone();
        let header = bytes.get(..14).context("源注音 ExtRst 头不完整")?;
        let run_count = usize::from(u16::from_le_bytes([header[8], header[9]]));
        let char_count = usize::from(u16::from_le_bytes([header[10], header[11]]));
        let chars_end = 14 + 2 * char_count;
        let runs_end = chars_end + 6 * run_count;
        ensure!(runs_end <= bytes.len(), "源注音文字或范围表不完整");
        let id = tables
            .fonts
            .import(&source.font, &mut tables.palette, tables.base_fonts)?;
        bytes[4..6].copy_from_slice(&id.to_le_bytes());
        Ok(Self {
            bytes: bytes.into(),
            chars_end,
            runs_end,
        })
    }

    pub(super) fn len(&self) -> u32 {
        self.bytes.len() as u32
    }

    pub(super) fn write(&self, out: &mut Vec<u8>, start: &mut usize) {
        // ExtRst continuations contain raw fields. Only the parent string's
        // character array can introduce an fHighByte continuation flag.
        if self.bytes.len() <= MAX_BIFF_BODY {
            write_part(out, start, &self.bytes, self.bytes.len(), false);
            return;
        }
        write_part(out, start, &self.bytes[..14], 14, false);
        write_part(out, start, &self.bytes[14..self.chars_end], 2, true);
        write_part(
            out,
            start,
            &self.bytes[self.chars_end..self.runs_end],
            6,
            false,
        );
        write_part(out, start, &self.bytes[self.runs_end..], 1, false);
    }
}

/// Keep fixed fields, UTF-16 characters and individual six-byte PhRuns intact.
fn write_part(out: &mut Vec<u8>, start: &mut usize, mut bytes: &[u8], width: usize, chars: bool) {
    while !bytes.is_empty() {
        let room = MAX_BIFF_BODY - (out.len() - *start);
        let mut take = room.min(bytes.len()) / width * width;
        if chars && take != 0 && take < bytes.len() && (0xd8..=0xdb).contains(&bytes[take - 1]) {
            take -= 2;
        }
        out.extend_from_slice(&bytes[..take]);
        bytes = &bytes[take..];
        if !bytes.is_empty() {
            end_rec(out, *start);
            *start = begin_rec(out, CONTINUE);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/support/stress.rs"]
mod stress;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xls_write::SST;

    #[test]
    fn temporary_edited_fonts_are_deduplicated_by_bytes() {
        let body = [
            220, 0, 4, 0, 0xff, 0x7f, 0x90, 1, 0, 0, 2, 2, 0x80, 0, 1, 1, b'A', 0,
        ];
        let mut source = crate::biff_text::TextFonts::default();
        source.observe(FONT, &body);
        let mut temp = source.get(0).unwrap().as_ref().clone();
        let mut tables = Tables::new();
        let mut import = |font: &BiffFont| {
            tables
                .fonts
                .import_value(font, &mut tables.palette, tables.base_fonts)
                .unwrap()
        };
        temp.body[2] |= 2;
        let italic = import(&temp);
        temp.body[2] ^= 2 | 8;
        let strike = import(&temp);
        temp.body[2] ^= 2 | 8;
        assert_ne!(italic, strike);
        assert_eq!(import(&temp), italic);
        assert_eq!(tables.fonts.added.len(), 2);
    }

    #[test]
    fn ext_rst_continuations_preserve_the_raw_bytes_and_character_boundaries() {
        for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 4) {
            let mut rng = stress::Rng::new(seed);
            let count = 1350 + rng.below(400) as u16;
            let mut units = "あ"
                .repeat(4032 + rng.below(128))
                .encode_utf16()
                .collect::<Vec<_>>();
            units.extend("🌱".encode_utf16().cycle().take(96 + 2 * rng.below(64)));
            let mut data = vec![0; 14];
            for unit in &units {
                data.extend_from_slice(&unit.to_le_bytes());
            }
            let chars_end = data.len();
            for i in 0..count {
                data.extend_from_slice(&i.to_le_bytes());
                data.extend_from_slice(&i.to_le_bytes());
                data.extend_from_slice(&1u16.to_le_bytes());
            }
            let runs_end = data.len();
            data[0..2].copy_from_slice(&1u16.to_le_bytes());
            data[2..4].copy_from_slice(&((runs_end - 4) as u16).to_le_bytes());
            data[4..6].copy_from_slice(&7u16.to_le_bytes());
            data[8..10].copy_from_slice(&count.to_le_bytes());
            data[10..12].copy_from_slice(&(units.len() as u16).to_le_bytes());
            data[12..14].copy_from_slice(&(units.len() as u16).to_le_bytes());
            let ext = PhoneticBytes {
                bytes: data.clone().into(),
                chars_end,
                runs_end,
            };
            for step in 0..stress::count("CELLAN_STRESS_STEPS", 16) {
                let room = if step < 16 {
                    step
                } else {
                    rng.below(MAX_BIFF_BODY + 1)
                };
                let mut bytes = Vec::new();
                let mut start = begin_rec(&mut bytes, SST);
                bytes.resize(start + MAX_BIFF_BODY - room, 0xff);
                ext.write(&mut bytes, &mut start);
                end_rec(&mut bytes, start);

                let mut restored = Vec::new();
                let mut rest = bytes.as_slice();
                let mut first = true;
                while !rest.is_empty() {
                    let typ = u16::from_le_bytes(rest[..2].try_into().unwrap());
                    let len = usize::from(u16::from_le_bytes(rest[2..4].try_into().unwrap()));
                    assert_eq!(typ, if first { SST } else { CONTINUE });
                    assert!(len <= MAX_BIFF_BODY);
                    let skip = if first { MAX_BIFF_BODY - room } else { 0 };
                    restored.extend_from_slice(&rest[4 + skip..4 + len]);
                    let at = restored.len();
                    if at >= 14 && at < chars_end {
                        assert_eq!((at - 14) % 2, 0);
                        if at > 14 {
                            assert!(!(0xd8..=0xdb).contains(&restored[at - 1]));
                        }
                    } else if at >= chars_end {
                        assert_eq!((at - chars_end) % 6, 0);
                    }
                    first = false;
                    rest = &rest[4 + len..];
                }
                assert_eq!(restored, data, "seed {seed}, remaining capacity {room}");
            }
        }
    }
}
