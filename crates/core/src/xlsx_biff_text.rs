//! Carry BIFF character resources across Office normalization and verify them
//! on the staged file before a save replaces the destination.
use crate::biff_text::{BiffFont, BiffText};
use crate::model::{Cell, CellRef, CellText, Value, Workbook, cell_name};
use anyhow::{Context, Result, ensure};
use std::path::Path;

pub(super) fn literals(
    book: &Workbook,
) -> impl Iterator<Item = (usize, CellRef, &CellText, &BiffText)> {
    book.sheets.iter().enumerate().flat_map(|(si, sheet)| {
        sheet.iter_views().filter_map(move |(pos, view)| {
            let text = view.literal_text()?;
            Some((si, pos, text, text.biff_text()?))
        })
    })
}

pub(super) fn has_resources(book: &Workbook) -> bool {
    literals(book).next().is_some()
}

/// Called before the normalized workbook can be edited. Full fonts and
/// pronunciations are attached to their original literals, including those
/// which present as ordinary text after conversion.
pub(super) fn attach(source: &Workbook, normalized: &mut Workbook) -> Result<()> {
    for (si, pos, text, resource) in literals(source) {
        let sheet = normalized
            .sheets
            .get_mut(si)
            .filter(|s| s.name == source.sheets[si].name)
            .context("转换后分段字符所属的工作表发生变化")?;
        ensure!(
            sheet
                .get_view(pos.row, pos.col)
                .and_then(|v| v.literal_text())
                == Some(text),
            "{}!{} 的来源文字与转换结果不符",
            sheet.name,
            cell_name(pos.row, pos.col)
        );
        let key = (pos.row, pos.col);
        if resource.projection.is_empty() {
            sheet.rich.remove(&key);
        } else {
            sheet.rich.insert(key, resource.projection.clone());
        }
        sheet.cells.set(
            pos.row,
            pos.col,
            Cell {
                value: Value::Text(text.clone()),
                formula: None,
            },
        );
    }
    Ok(())
}

fn special_spans(source: &BiffText, end: u16) -> impl Iterator<Item = (u16, u16, &BiffFont)> {
    source
        .runs
        .iter()
        .enumerate()
        .filter_map(move |(i, (start, font))| {
            let next = source.runs.get(i + 1).map_or(end, |run| run.0);
            font.has_unmodeled()
                .then_some((*start, next, font.as_ref()))
        })
}

pub(super) fn verify(model: &Workbook, saved: &Workbook) -> Result<()> {
    for (si, pos, text, source) in literals(model) {
        let sheet = &model.sheets[si];
        let end = u16::try_from(text.encode_utf16().count()).context(".xls 字符串超长")?;
        let current = sheet
            .rich
            .get(&(pos.row, pos.col))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let expected_fonts = source.edited_special_fonts(current, end).with_context(|| {
            format!(
                "{}!{} 的原始字符范围与编辑不相符",
                sheet.name,
                cell_name(pos.row, pos.col)
            )
        })?;
        let saved_text = saved
            .sheets
            .get(si)
            .filter(|s| s.name == sheet.name)
            .and_then(|s| s.get_view(pos.row, pos.col))
            .and_then(|v| v.literal_text());
        let matches = saved_text
            .filter(|t| *t == text)
            .and_then(CellText::biff_text)
            .is_some_and(|out| {
                let phonetics_match = match (&source.phonetics, &out.phonetics) {
                    (Some(a), Some(b)) => a.same_content(b),
                    (a, b) => a.is_none() && b.is_none(),
                };
                phonetics_match
                    && expected_fonts
                        .iter()
                        .map(|(a, b, f)| (*a, *b, f.as_ref()))
                        .eq(special_spans(out, end))
            });
        ensure!(
            matches,
            "{}!{} 的来源字体或注音未能通过 .xls 复开核验，原文件已保留",
            sheet.name,
            cell_name(pos.row, pos.col)
        );
    }
    Ok(())
}

pub(super) fn verify_provider_output(staged: &Path, model: &Workbook) -> Result<()> {
    if !has_resources(model) {
        return Ok(());
    }
    let stream = if let Some(settings) = &model.encryption {
        let plain = crate::crypto::decrypt(staged, &settings.password)?;
        crate::cfb::Compound::open(plain)?.stream_by_path("Workbook")
    } else {
        crate::cfb::read_workbook_stream_file(staged)
    }
    .context("无法核验 .xls 来源字符资源")?;
    let result = crate::xls_read::load_biff_fast_stream(staged, &stream, false, None)?;
    verify(model, &result.workbook)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::biff_text::{BiffPhonetics, TextFonts};
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::sync::Arc;

    fn annotated(reading: u16) -> CellText {
        let mut fonts = TextFonts::default();
        let font = [
            220, 0, 0, 0, 0xff, 0x7f, 0x90, 1, 0, 0, 0, 2, 0x86, 0, 1, 0, b'A',
        ];
        fonts.observe(0x31, &font);
        let base = [0x65e5];
        let bytes = [1u16, 12, 0, 0, 0, 1, 1, reading]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        let phonetics = BiffPhonetics::read(bytes, &base, &mut fonts).unwrap();
        CellText::with_biff_text(
            "日".into(),
            Arc::new(BiffText {
                runs: Vec::new(),
                phonetics: Some(phonetics),
                projection: Vec::new(),
            }),
        )
    }

    fn book(text: CellText) -> Workbook {
        let mut book = Workbook::new_blank();
        book.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text(text),
                formula: None,
            },
        );
        book
    }

    #[test]
    fn equal_text_with_different_pronunciations_has_distinct_storage_identity() {
        let a = annotated(0x3072);
        let b = annotated(0x3073);
        let plain = CellText::from("日");
        let hash = |v: &CellText| {
            let mut h = DefaultHasher::new();
            v.hash(&mut h);
            h.finish()
        };
        assert_eq!(a, b);
        assert_eq!(a, plain);
        assert_eq!(hash(&a), hash(&plain));
        assert!(!a.same_stored_value(&b));
        assert!(!a.same_stored_value(&plain));
        assert!(a.same_stored_value(&annotated(0x3072)));
    }

    #[test]
    fn normalization_restores_resources_and_save_verification_detects_their_loss() {
        let source = book(annotated(0x3072));
        let mut normalized = book("日".into());
        assert!(verify(&source, &normalized).is_err());
        assert!(verify(&source, &book(annotated(0x3073))).is_err());
        attach(&source, &mut normalized).unwrap();
        verify(&source, &normalized).unwrap();
        assert!(attach(&source, &mut book("本".into())).is_err());
    }

    #[test]
    fn office_may_regenerate_unused_phs_bits_but_must_preserve_the_defined_fields() {
        let text = annotated(0x3072);
        let original = text.biff_text().unwrap().phonetics.as_ref().unwrap();
        let mut reopened = original.clone();
        reopened.bytes[6] ^= 0xf0;
        reopened.bytes[7] ^= 0xff;
        assert!(original.same_content(&reopened));
        for bit in [1, 2, 4, 8] {
            reopened.bytes[6] ^= bit;
            assert!(!original.same_content(&reopened));
            reopened.bytes[6] ^= bit;
        }
        reopened.bytes[14] ^= 1;
        assert!(!original.same_content(&reopened));
        reopened.bytes[14] ^= 1;
        Arc::make_mut(&mut reopened.font).body[12] ^= 1;
        assert!(!original.same_content(&reopened));
    }
}
