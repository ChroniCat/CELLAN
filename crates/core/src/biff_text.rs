//! Portable BIFF8 character resources. Workbook-local FONT and PALETTE indices
//! are resolved at import, so a cell can cross workbooks and table orderings.

use crate::richtext::RichRun;
use crate::xls_style::DEFAULT_PALETTE;
use std::{borrow::Cow, collections::HashMap, sync::Arc};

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

    /// Slice source character runs, phonetic guides, and projection runs to the UTF-8 byte
    /// range `[start_byte, end_byte)` of `text`. Returns `None` when no source character
    /// resources survive on the sliced range (e.g. a blank Excel phonetic header or runs
    /// that only covered trimmed whitespace).
    pub(crate) fn trim_slice(
        &self,
        text: &str,
        start_byte: usize,
        end_byte: usize,
        keep_plain_projection: bool,
    ) -> Option<Arc<Self>> {
        if start_byte >= end_byte
            || end_byte > text.len()
            || !text.is_char_boundary(start_byte)
            || !text.is_char_boundary(end_byte)
        {
            return None;
        }
        let lead_u16 = u16::try_from(text[..start_byte].encode_utf16().count()).ok()?;
        let trim_u16 = u16::try_from(text[start_byte..end_byte].encode_utf16().count()).ok()?;
        let end_u16 = lead_u16.checked_add(trim_u16)?;

        let mut runs = Vec::with_capacity(self.runs.len());
        let mut active_before: Option<&Arc<BiffFont>> = None;
        for (offset, font) in &self.runs {
            if *offset <= lead_u16 {
                active_before = Some(font);
            } else if *offset < end_u16 {
                if let Some(prev) = active_before.take() {
                    runs.push((0, Arc::clone(prev)));
                }
                runs.push((*offset - lead_u16, Arc::clone(font)));
            }
        }
        if let Some(prev) = active_before {
            runs.push((0, Arc::clone(prev)));
        }
        let phonetics = self
            .phonetics
            .as_ref()
            .and_then(|p| p.trim_slice(lead_u16, end_u16));
        if runs.is_empty() && phonetics.is_none() {
            return None;
        }
        let projection = if self.projection.is_empty() || runs.is_empty() {
            Vec::new()
        } else {
            let sliced = crate::richtext::slice_runs_bytes(
                &self.projection,
                text,
                start_byte,
                end_byte,
            )?;
            if !keep_plain_projection && sliced.iter().all(RichRun::is_plain) {
                Vec::new()
            } else {
                sliced
            }
        };
        Some(Arc::new(Self {
            runs,
            phonetics,
            projection,
        }))
    }

    /// Split an authored run only where the source FONT actually changes. The
    /// usual aligned case borrows the original slice. UTF-8 byte cuts are found
    /// in one forward pass and copying text is linear in the cell length.
    pub(crate) fn split_edited_runs<'a>(
        &self,
        current: &'a [RichRun],
    ) -> anyhow::Result<std::borrow::Cow<'a, [RichRun]>> {
        use std::borrow::Cow;
        if !self.has_unmodeled_runs() || self.projection == current {
            return Ok(Cow::Borrowed(current));
        }
        let mut cuts = self.runs.iter().map(|r| usize::from(r.0)).peekable();
        let mut split: Option<Vec<RichRun>> = None;
        let mut offset = 0;
        for (index, run) in current.iter().enumerate() {
            let mut start = 0;
            for (byte, ch) in run.text.char_indices() {
                if let Some(&cut) = cuts.peek() {
                    anyhow::ensure!(cut >= offset, "源字体边界落在 UTF-16 代理对中间");
                    if cut == offset {
                        cuts.next();
                        if byte != 0 {
                            split
                                .get_or_insert_with(|| current[..index].to_vec())
                                .push(run_piece(run, &run.text[start..byte]));
                            start = byte;
                        }
                    }
                }
                offset += ch.len_utf16();
            }
            if let Some(output) = &mut split {
                output.push(run_piece(run, &run.text[start..]));
            }
        }
        Ok(split.map_or(Cow::Borrowed(current), Cow::Owned))
    }

    /// Intersect the source FONT ranges with both the original projection and
    /// the user's ranges. The text must be unchanged; equal lengths alone would
    /// incorrectly assign an original font to a replacement character.
    pub(crate) fn edited_special_fonts(
        &self,
        current: &[RichRun],
        end: u16,
        normal: &crate::style::CellStyle,
    ) -> anyhow::Result<Vec<(u16, u16, std::borrow::Cow<'_, BiffFont>)>> {
        use std::borrow::Cow;
        let source = self
            .runs
            .iter()
            .enumerate()
            .filter_map(|(i, (start, font))| {
                let stop = self.runs.get(i + 1).map_or(end, |r| r.0);
                font.has_unmodeled()
                    .then_some((*start, stop, font.as_ref()))
            });
        if !self.has_unmodeled_runs() || current == self.projection {
            return Ok(source.map(|(a, b, f)| (a, b, Cow::Borrowed(f))).collect());
        }
        let text_bytes = |runs: &[RichRun]| runs.iter().map(|r| r.text.len()).sum::<usize>();
        anyhow::ensure!(
            text_bytes(&self.projection) == text_bytes(current)
                && self
                    .projection
                    .iter()
                    .flat_map(|r| r.text.bytes())
                    .eq(current.iter().flat_map(|r| r.text.bytes())),
            "原始文字与当前富文本不一致，无法确定源字体的字符位置"
        );
        fn spans(runs: &[RichRun], end: u16) -> anyhow::Result<Vec<(u16, u16, &RichRun)>> {
            let mut offset = 0u16;
            let mut out = Vec::with_capacity(runs.len());
            for run in runs.iter().filter(|run| !run.text.is_empty()) {
                let width = u16::try_from(run.text.encode_utf16().count())?;
                let next = offset
                    .checked_add(width)
                    .ok_or_else(|| anyhow::anyhow!("富文本字符数超过 BIFF8 上限"))?;
                out.push((offset, next, run));
                offset = next;
            }
            anyhow::ensure!(offset == end, "原始文字与当前单元格长度不一致");
            Ok(out)
        }
        let original = spans(&self.projection, end)?;
        let edited = spans(current, end)?;
        let mut output = Vec::new();
        let (mut old, mut new) = (0, 0);
        for (mut start, stop, font) in source {
            while start < stop {
                while original.get(old).is_some_and(|r| r.1 <= start) {
                    old += 1;
                }
                while edited.get(new).is_some_and(|r| r.1 <= start) {
                    new += 1;
                }
                let &(os, oe, before) = original
                    .get(old)
                    .ok_or_else(|| anyhow::anyhow!("源字体的文字范围越界"))?;
                let &(ns, ne, after) = edited
                    .get(new)
                    .ok_or_else(|| anyhow::anyhow!("当前文字的字体范围越界"))?;
                let next = stop.min(oe).min(ne);
                let merged = ns < os || ne > oe;
                output.push((
                    start,
                    next,
                    font.edited(before, after, merged, normal)?,
                ));
                start = next;
            }
        }
        Ok(output)
    }
}

fn run_piece(run: &RichRun, text: &str) -> RichRun {
    RichRun {
        text: text.to_owned(),
        font: run.font.clone(),
        size: run.size,
        bold: run.bold,
        italic: run.italic,
        underline: run.underline,
        strikethrough: run.strikethrough,
        vert_align: run.vert_align,
        color: run.color,
    }
}

impl BiffFont {
    fn edited(
        &self,
        before: &RichRun,
        after: &RichRun,
        merged: bool,
        normal: &crate::style::CellStyle,
    ) -> anyhow::Result<std::borrow::Cow<'_, Self>> {
        use std::borrow::Cow;
        let mut result = Cow::Borrowed(self);
        anyhow::ensure!(self.body.len() >= 16, "源 FONT 记录不完整");
        if before.bold != after.bold {
            let weight = word(&self.body, 6).unwrap();
            // A toggle within one source range explicitly replaces its exact
            // weight. A merged range's single bool cannot identify which of
            // the original nonstandard weights the user meant to replace.
            if !merged || matches!(weight, 400 | 700) {
                let weight: u16 = if after.bold { 700 } else { 400 };
                result.to_mut().body[6..8].copy_from_slice(&weight.to_le_bytes());
            }
        }
        for (mask, old, new) in [
            (0x02, before.italic, after.italic),
            (0x08, before.strikethrough, after.strikethrough),
        ] {
            if old != new {
                let flags = &mut result.to_mut().body[2];
                if new {
                    *flags |= mask;
                } else {
                    *flags &= !mask;
                }
            }
        }
        // A merged run with no underline declaration cannot describe the
        // pre-existing double/accounting underline of only one source region.
        // A toggle within one original region does identify the desired state.
        if before.underline != after.underline
            && (!merged || after.underline || matches!(self.body[10], 0 | 1))
        {
            let body = &mut result.to_mut().body;
            body[10] = u8::from(after.underline);
            body[2] = (body[2] & !0x04) | (u8::from(after.underline) << 2);
        }
        if before.vert_align != after.vert_align {
            anyhow::ensure!(after.vert_align <= 2, "不支持的富文本上下标");
            result.to_mut().body[8..10].copy_from_slice(&u16::from(after.vert_align).to_le_bytes());
        }
        if before.color != after.color && (!merged || after.color.is_some()) {
            let font = result.to_mut();
            font.palette_rgb = after.color;
            let icv: u16 = if after.color.is_some() { 0 } else { 0x7fff };
            font.body[4..6].copy_from_slice(&icv.to_le_bytes());
        }
        if before.size != after.size && (!merged || after.size.is_some()) {
            let size = after.size.unwrap_or(if normal.size == 0.0 {
                11.0
            } else {
                normal.size
            });
            let twips = (size * 20.).round();
            anyhow::ensure!(
                (20.0..=8191.0).contains(&twips) && twips / 20.0 == size,
                "富文本字号无法用 .xls 的 1/20 磅单位表示"
            );
            result.to_mut().body[0..2].copy_from_slice(&(twips as u16).to_le_bytes());
        }
        if before.font != after.font && (!merged || after.font.is_some()) {
            let name = after.font.as_deref().unwrap_or(if normal.font.is_empty() {
                "宋体"
            } else {
                &normal.font
            });
            let count = name.encode_utf16().count();
            anyhow::ensure!(
                (1..=31).contains(&count) && !name.contains('\0'),
                "字体名称必须为 1 至 31 个 UTF-16 码元且不能含空字符"
            );
            let body = &mut result.to_mut().body;
            body.truncate(16);
            body[14] = count as u8;
            if body[15] == 0 && name.chars().all(|c| u32::from(c) <= 255) {
                body.extend(name.chars().map(|c| c as u8));
            } else {
                body[15] = 1;
                body.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
            }
        }
        if let Cow::Owned(font) = &mut result {
            // Palette RGB is kept independently of its workbook-specific ICV.
            // Classify the resulting font the same way a fresh import would.
            let logical_icv = word(&font.body, 4).unwrap();
            if font.palette_rgb.is_some() {
                font.body[4] = 8;
            }
            font.unmodeled = crate::xls_style::unmodeled_text_font(&font.body)
                .ok_or_else(|| anyhow::anyhow!("编辑后的 FONT 记录无效"))?;
            font.body[4..6].copy_from_slice(&logical_icv.to_le_bytes());
        }
        Ok(result)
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
    decodable_meta: Vec<(u16, bool, bool)>,
    xf_fonts: Vec<u16>,
    palette: Option<&'a [u8]>,
    resolved: HashMap<u16, Option<Arc<BiffFont>>>,
}

impl<'a> TextFonts<'a> {
    pub(crate) fn observe(&mut self, tag: u16, body: &'a [u8]) {
        match tag {
            0x0031 if self.bodies.len() < 1022 => {
                self.bodies.push((body, self.decodable));
                if body.len() >= 16 {
                    self.decodable += 1;
                    let height = word(body, 0).unwrap_or(0);
                    let grbit = word(body, 2).unwrap_or(0);
                    let weight = word(body, 6).unwrap_or(400);
                    self.decodable_meta
                        .push((height, weight >= 700, grbit & 2 != 0));
                }
            }
            0x00E0 if body.len() >= 16 => {
                if let Some(ifnt) = word(body, 0) {
                    self.xf_fonts.push(ifnt);
                }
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

    /// BiffStyleBuilder adds its compatibility slot at zero only for 1-based short tables
    /// and at four for regular tables. FormatRun always uses physical BIFF indices.
    pub(crate) fn projection_index(&self, index: u16) -> Option<usize> {
        let &(body, position) = self.bodies.get(Self::physical(index)?)?;
        let slot_zero = crate::xls_style::short_font_table_uses_one_based_slot_zero(
            &self.decodable_meta,
            &self.xf_fonts,
        );
        (body.len() >= 16).then_some(position + usize::from(slot_zero || position >= 4))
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
/// Excel/WPS also emit consecutive entries at identical offsets (zero-length
/// runs); keep only the last run at each offset while rejecting strictly
/// decreasing, out-of-bounds, or mid-surrogate-pair offsets.
pub(crate) fn checked_runs<'a>(
    units: &[u16],
    runs: &'a [(u16, u16)],
) -> Option<Cow<'a, [(u16, u16)]>> {
    let mut has_dup = false;
    for pair in runs.windows(2) {
        if pair[0].0 > pair[1].0 {
            return None;
        }
        if pair[0].0 == pair[1].0 {
            has_dup = true;
        }
    }
    if runs
        .iter()
        .any(|&(offset, _)| !boundary(units, usize::from(offset)))
    {
        return None;
    }
    if !has_dup {
        let terminal = runs.last().is_some_and(|r| usize::from(r.0) == units.len());
        return Some(Cow::Borrowed(&runs[..runs.len() - usize::from(terminal)]));
    }
    let mut out: Vec<(u16, u16)> = Vec::with_capacity(runs.len());
    for &(offset, font) in runs {
        if usize::from(offset) == units.len() {
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.0 == offset
        {
            last.1 = font;
        } else {
            out.push((offset, font));
        }
    }
    Some(Cow::Owned(out))
}

impl BiffPhonetics {
    /// MS-XLS §2.5.201 defines only the low four bits of Phs formatting.
    /// Native rewrites retain the raw bytes. Office may regenerate the unused bits.
    pub(crate) fn same_content(&self, other: &Self) -> bool {
        self.bytes.len() >= 8
            && other.bytes.len() >= 8
            && self.font == other.font
            && self.bytes[..6] == other.bytes[..6]
            && self.bytes[6] & 0x0f == other.bytes[6] & 0x0f
            && self.bytes[8..] == other.bytes[8..]
    }

    /// Shift explicit phonetic run offsets for the UTF-16 slice `[lead_u16, end_u16)`.
    /// Blank 16-byte Excel placeholder headers and guides overlapping trimmed whitespace
    /// return `None`.
    pub(crate) fn trim_slice(&self, lead_u16: u16, end_u16: u16) -> Option<Self> {
        let trim_u16 = end_u16.checked_sub(lead_u16)?;
        if trim_u16 == 0 {
            return None;
        }
        let runs = usize::from(word(&self.bytes, 8)?);
        let chars = usize::from(word(&self.bytes, 10)?);
        if runs == 0 && chars == 0 {
            return None;
        }
        if runs == 0 {
            return Some(self.clone());
        }
        let run_start = 14 + 2 * chars;
        if self.bytes.len() != run_start + 6 * runs {
            return None;
        }
        let mut bytes = self.bytes.clone();
        let mut total = 0usize;
        for at in (run_start..run_start + 6 * runs).step_by(6) {
            let mom = word(&bytes, at + 2)?;
            let len = word(&bytes, at + 4)?;
            let mom_end = mom.checked_add(len)?;
            if mom < lead_u16 || mom >= end_u16 || mom_end > end_u16 {
                return None;
            }
            total = total.checked_add(usize::from(len))?;
            if total > usize::from(trim_u16) {
                return None;
            }
            let shifted = mom - lead_u16;
            bytes[at + 2..at + 4].copy_from_slice(&shifted.to_le_bytes());
        }
        Some(Self {
            bytes,
            font: Arc::clone(&self.font),
        })
    }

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
    fn emphasis_edits_only_change_their_fields_in_a_source_font() {
        use std::borrow::Cow;
        let mut body = font(0);
        body[2] = 0x55; // An unused bit, underline, outline and condense.
        body[12] = 0x80; // SHIFTJIS_CHARSET
        let rgb = [61, 137, 229];
        let source_font = BiffFont {
            body: body.clone(),
            palette_rgb: Some(rgb),
            unmodeled: true,
        };
        let plain = RichRun::plain("🌱");
        let base = RichRun {
            underline: true,
            color: Some(rgb),
            ..RichRun::plain("字")
        };
        let mut source = BiffText {
            runs: vec![(2, Arc::new(source_font))],
            phonetics: None,
            projection: vec![plain, base],
        };
        let baseline = source.projection.clone();
        let normal = crate::style::CellStyle::default();
        assert!(matches!(
            &source.edited_special_fonts(&baseline, 3, &normal).unwrap()[0].2,
            Cow::Borrowed(_)
        ));
        let toggled = RichRun {
            bold: true,
            italic: true,
            strikethrough: true,
            ..baseline[1].clone()
        };
        let mut updated = vec![baseline[0].clone(), toggled];
        let mut expected = body.clone();
        expected[2] |= 0x0a;
        expected[6..8].copy_from_slice(&700u16.to_le_bytes());
        let output = source
            .edited_special_fonts(&updated, 3, &normal)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!((output.0, output.1), (2, 3));
        assert_eq!(output.2.body, expected);
        assert_eq!(output.2.palette_rgb, Some(rgb));
        source.runs[0].1 = Arc::new(output.2.into_owned());
        source.projection = updated.clone();
        let restored = source.edited_special_fonts(&baseline, 3, &normal).unwrap();
        assert_eq!(restored[0].2.body, body);
        Arc::make_mut(&mut source.runs[0].1).body[6..8].copy_from_slice(&725u16.to_le_bytes());
        updated[1].italic = false;
        let italic_only = source.edited_special_fonts(&updated, 3, &normal).unwrap();
        assert_eq!(word(&italic_only[0].2.body, 6), Some(725));
        updated[1].bold = false;
        let toggled_off = source.edited_special_fonts(&updated, 3, &normal).unwrap();
        let mut with_normal_weight = italic_only[0].2.body.clone();
        with_normal_weight[6..8].copy_from_slice(&400u16.to_le_bytes());
        assert_eq!(toggled_off[0].2.body, with_normal_weight);
    }

    #[test]
    fn clearing_font_and_size_uses_workbook_normal_but_keeps_charset_and_underline() {
        let mut body = font(0x7fff);
        body[12] = 0x80;
        let mut fonts = TextFonts::default();
        fonts.observe(0x31, &body);
        let before = RichRun {
            size: Some(10.0),
            font: Some("A".into()),
            underline: true,
            ..RichRun::plain("x")
        };
        let source = BiffText {
            runs: vec![(0, fonts.get(0).unwrap())],
            phonetics: None,
            projection: vec![before.clone()],
        };
        let normal = crate::style::CellStyle {
            font: "仿宋".into(),
            size: 17.5,
            ..Default::default()
        };
        let after = RichRun {
            font: None,
            size: None,
            ..before
        };
        let result = source.edited_special_fonts(&[after], 1, &normal).unwrap();
        let got = &result[0].2.body;
        assert_eq!(word(got, 0), Some(350));
        assert_eq!(&got[2..14], &body[2..14]);
        assert_eq!(&got[14..16], &[2, 1]);
        assert_eq!(
            &got[16..],
            "仿宋"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        );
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
        assert!(matches!(
            checked_runs(&units, &table),
            Some(Cow::Borrowed(runs)) if runs == &table[..2]
        ));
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

    #[test]
    fn checked_runs_tolerates_duplicate_offsets_and_rejects_invalid_ranges() {
        let nine: Vec<_> = "ABCDEFGHI".encode_utf16().collect();
        assert_eq!(
            checked_runs(&nine, &[(0, 0), (0, 0), (6, 18)]).as_deref(),
            Some(&[(0, 0), (6, 18)][..])
        );
        let seventeen: Vec<_> = "0123456789ABCDEFG".encode_utf16().collect();
        assert_eq!(
            checked_runs(&seventeen, &[(9, 33), (9, 33)]).as_deref(),
            Some(&[(9, 33)][..])
        );
        // Zero-length runs at the same offset are overridden by the last run at that offset.
        assert_eq!(
            checked_runs(&nine, &[(0, 5), (0, 8), (3, 12), (3, 15), (9, 99), (9, 100)]).as_deref(),
            Some(&[(0, 8), (3, 15)][..])
        );
        let surrogate: Vec<_> = "日🌱本".encode_utf16().collect();
        assert_eq!(
            checked_runs(&surrogate, &[(4, 1), (4, 2)]).as_deref(),
            Some(&[][..])
        );
        assert_eq!(
            checked_runs(&surrogate, &[(0, 1), (0, 2), (3, 5), (3, 6), (4, 9)]).as_deref(),
            Some(&[(0, 2), (3, 6)][..])
        );
        // Strictly decreasing, out-of-bounds, and mid-surrogate-pair offsets remain rejected.
        assert!(checked_runs(&nine, &[(0, 0), (0, 1), (3, 2), (2, 3)]).is_none());
        assert!(checked_runs(&nine, &[(10, 0)]).is_none());
        assert!(checked_runs(&nine, &[(0, 0), (10, 1), (10, 2)]).is_none());
        assert!(checked_runs(&surrogate, &[(0, 0), (2, 1), (2, 2)]).is_none());
    }

    #[test]
    fn biff_text_trim_slice_shifts_runs_phonetics_and_drops_blank_header() {
        let mut fonts = TextFonts::default();
        let f_a = font(8);
        let f_b = font(9);
        fonts.observe(0x31, &f_a);
        fonts.observe(0x31, &f_b);
        let font_a = fonts.get(0).unwrap();
        let font_b = fonts.get(1).unwrap();

        // 1) Blank 16-byte Excel ExtRst placeholder header with no format runs collapses to None.
        let blank_ext: Vec<u8> = [1u16, 12, 0, 0x37, 0, 0, 0, 0]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        let base_ws: Vec<u16> = "  华东  ".encode_utf16().collect();
        let blank_ph = BiffPhonetics::read(blank_ext, &base_ws, &mut fonts).unwrap();
        let blank_src = BiffText {
            runs: Vec::new(),
            phonetics: Some(blank_ph),
            projection: Vec::new(),
        };
        assert!(blank_src.trim_slice("  华东  ", 2, 8, false).is_none());

        // 2) Explicit phonetic runs and BIFF format runs shift cleanly to the trimmed UTF-16 range.
        let text = "  日本  ";
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut ext = Vec::new();
        for w in [1u16, 28, 0, 0x37, 2, 3, 3] {
            ext.extend(w.to_le_bytes());
        }
        // Readings: に (0), ほん (1..3); base offsets in "  日本  ": 日 at 2 (len 1), 本 at 3 (len 1).
        for w in "にほん".encode_utf16().chain([0, 2, 1, 1, 3, 1]) {
            ext.extend(w.to_le_bytes());
        }
        let ph = BiffPhonetics::read(ext, &units, &mut fonts).unwrap();
        let src = BiffText {
            runs: vec![(0, Arc::clone(&font_a)), (3, Arc::clone(&font_b))],
            phonetics: Some(ph),
            projection: vec![
                RichRun { bold: true, ..RichRun::plain("  日") },
                RichRun { underline: true, ..RichRun::plain("本  ") },
            ],
        };
        let trimmed = src.trim_slice(text, 2, 8, false).unwrap();
        assert_eq!(trimmed.runs.len(), 2);
        assert_eq!(trimmed.runs[0].0, 0);
        assert_eq!(trimmed.runs[0].1, font_a);
        assert_eq!(trimmed.runs[1].0, 1);
        assert_eq!(trimmed.runs[1].1, font_b);
        assert_eq!(trimmed.projection.len(), 2);
        assert_eq!(trimmed.projection[0].text, "日");
        assert_eq!(trimmed.projection[1].text, "本");
        let shifted_ph = trimmed.phonetics.as_ref().unwrap();
        let trimmed_units: Vec<u16> = "日本".encode_utf16().collect();
        let mut verify_bytes = shifted_ph.bytes.clone();
        verify_bytes[4..6].copy_from_slice(&0u16.to_le_bytes());
        let reparsed = BiffPhonetics::read(verify_bytes, &trimmed_units, &mut fonts).unwrap();
        assert!(shifted_ph.same_content(&reparsed));
        assert_eq!(word(&shifted_ph.bytes, 22), Some(0));
        assert_eq!(word(&shifted_ph.bytes, 28), Some(1));

        // 3) Phonetic guide overlapping trimmed leading whitespace is dropped cleanly.
        let mut bad_ext = Vec::new();
        for w in [1u16, 20, 0, 0x37, 1, 2, 2] {
            bad_ext.extend(w.to_le_bytes());
        }
        for w in "にほ".encode_utf16().chain([0, 1, 2]) {
            bad_ext.extend(w.to_le_bytes());
        }
        let overlap_ph = BiffPhonetics::read(bad_ext, &units, &mut fonts).unwrap();
        assert!(overlap_ph.trim_slice(2, 4).is_none());

        // 4) Format run solely on trimmed trailing spaces collapses to None.
        let trailing_only = BiffText {
            runs: vec![(2, Arc::clone(&font_b))],
            phonetics: None,
            projection: vec![
                RichRun::plain("日本"),
                RichRun { underline: true, ..RichRun::plain("  ") },
            ],
        };
        assert!(trailing_only.trim_slice("日本  ", 0, 6, false).is_none());
    }
}
