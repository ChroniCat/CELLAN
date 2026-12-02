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

/// Compare the fonts covering each interval. Excel may join adjacent identical
/// runs; the starts of the records alone do not determine the character style.
fn same_fonts(
    expected: &[(u16, u16, std::borrow::Cow<'_, BiffFont>)],
    actual: &[(u16, std::sync::Arc<BiffFont>)],
    end: u16,
) -> bool {
    let mut painted = expected.iter().peekable();
    let mut written = actual.iter().peekable();
    let mut font: Option<&BiffFont> = None;
    let mut pos = 0;
    while pos < end {
        if written.peek().is_some_and(|(start, _)| *start == pos) {
            font = written.next().map(|(_, f)| f.as_ref());
        }
        if painted.peek().is_some_and(|(_, stop, _)| *stop == pos) {
            painted.next();
        }
        let expect = painted.peek().filter(|(start, _, _)| *start <= pos);
        let matches = match expect {
            Some((_, _, want)) => font == Some(want.as_ref()),
            None => font.is_none_or(|f| !f.has_unmodeled()),
        };
        if !matches {
            return false;
        }
        let next_expected = painted.peek().map_or(
            end,
            |(start, stop, _)| if *start > pos { *start } else { *stop },
        );
        let next = next_expected.min(written.peek().map_or(end, |(start, _)| *start));
        if next <= pos {
            return false;
        }
        pos = next;
    }
    true
}

fn check_literals(
    model: &Workbook,
    saved: &Workbook,
    mut mismatch: impl FnMut(usize, CellRef) -> Result<()>,
) -> Result<()> {
    for (si, pos, text, source) in literals(model) {
        let sheet = &model.sheets[si];
        let end = u16::try_from(text.encode_utf16().count()).context(".xls 字符串超长")?;
        let current = sheet
            .rich
            .get(&(pos.row, pos.col))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let expected_fonts = source
            .edited_special_fonts(current, end, model.styles.get(0))
            .with_context(|| {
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
        ensure!(
            saved_text == Some(text),
            "{}!{} 的文字常量与实际文件不符",
            sheet.name,
            cell_name(pos.row, pos.col)
        );
        let written = saved_text.and_then(CellText::biff_text);
        let phonetics = written.and_then(|f| f.phonetics.as_ref());
        let guides_match = match (source.phonetics.as_ref(), phonetics) {
            (Some(a), Some(b)) => a.same_content(b),
            (a, b) => a.is_none() && b.is_none(),
        };
        if !guides_match
            || !same_fonts(
                &expected_fonts,
                written.map_or(&[], |f| f.runs.as_slice()),
                end,
            )
        {
            mismatch(si, pos)?;
        }
    }
    Ok(())
}

pub(super) fn verify(model: &Workbook, saved: &Workbook) -> Result<()> {
    check_literals(model, saved, |si, pos| {
        anyhow::bail!(
            "{}!{} 的来源字体或注音未能通过 .xls 复开核验，原文件已保留",
            model.sheets[si].name,
            cell_name(pos.row, pos.col)
        )
    })
}

pub(super) fn finish_provider_output(staged: &Path, model: &Workbook) -> Result<()> {
    if !has_resources(model) {
        return Ok(());
    }
    crate::crypto::biff::rewrite_staged_stream(
        staged,
        model.encryption.as_ref().map(|s| s.password.as_str()),
        |stream, verified_header| {
            let saved = crate::xls_read::read_biff8_character_fonts(staged, stream)?;
            let mut cells = std::collections::HashSet::new();
            check_literals(model, &saved, |si, pos| {
                cells.insert((si, pos));
                Ok(())
            })?;
            if cells.is_empty() {
                return Ok(None);
            }
            drop(saved);
            let updated = crate::xls_write::restore_provider_characters(
                stream,
                model,
                cells,
                verified_header,
            )?;
            verify(
                model,
                &crate::xls_read::read_biff8_character_fonts(staged, &updated)?,
            )?;
            Ok(Some(updated))
        },
    )
}

pub(super) fn verify_provider_output(staged: &Path, model: &Workbook) -> Result<()> {
    if !has_resources(model) {
        return Ok(());
    }
    let stream = if let Some(settings) = &model.encryption {
        let plain = crate::crypto::decrypt(staged, &settings.password)?;
        crate::cfb::Compound::open(plain)?.stream_by_path("Workbook")
    } else {
        let mut bytes =
            crate::cfb::read_workbook_stream_file(staged).context("缺少 BIFF 工作簿流")?;
        crate::crypto::biff::decrypt_workbook_stream_if_default(&mut bytes)?;
        Some(bytes)
    }
    .context("无法核验 .xls 来源字符资源")?;
    verify(
        model,
        &crate::xls_read::read_biff8_character_fonts(staged, &stream)?,
    )
}

#[cfg(test)]
#[path = "../tests/support/stress.rs"]
mod stress;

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
    fn seeded_shared_sst_consumers_reopen_with_their_own_font() {
        use std::sync::Arc;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/gb2312-double-underline-validation.xls");
        let source = crate::xls_read::load(&fixture).unwrap();
        let cell = source.sheets[0].get(0, 0).unwrap();
        let Value::Text(text) = &cell.value else {
            panic!("text fixture")
        };
        let charsets = [0, 128, 134, 204];
        let variants: Vec<_> = charsets
            .into_iter()
            .map(|charset| {
                let mut fmt = text.biff_text().unwrap().clone();
                Arc::make_mut(&mut fmt.runs.last_mut().unwrap().1).body[12] = charset;
                Cell {
                    value: Value::Text(CellText::with_biff_text(Arc::from("日本"), Arc::new(fmt))),
                    formula: None,
                }
            })
            .collect();
        let rows = u32::try_from(stress::count("CELLAN_STRESS_STEPS", 6)).unwrap();
        let mut collapsed = Workbook::new_blank();
        collapsed.sheets.push(crate::model::Sheet::new("Copy"));
        for sheet in &mut collapsed.sheets {
            for row in 0..rows {
                sheet.set(row, 0, variants[0].clone());
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pooled.xls");
        crate::xls_write::write_atomic_payload(&file, &collapsed).unwrap();
        let original = std::fs::read(&file).unwrap();
        for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 4) {
            let mut rng = stress::Rng::new(seed);
            let mut desired = collapsed.clone();
            let mut expected = Vec::new();
            for sheet in &mut desired.sheets {
                for row in 0..rows {
                    let variant = rng.below(variants.len());
                    sheet.set(row, 0, variants[variant].clone());
                    expected.push(charsets[variant]);
                }
            }
            std::fs::write(&file, &original).unwrap();
            finish_provider_output(&file, &desired)
                .unwrap_or_else(|e| panic!("seed {seed}: {e:#}"));
            let stream = crate::cfb::read_workbook_stream_file(&file).unwrap();
            let actual = crate::xls_read::read_biff8_character_fonts(&file, &stream).unwrap();
            let mut expected = expected.into_iter();
            for sheet in &actual.sheets {
                for row in 0..rows {
                    let cell = sheet.get(row, 0).unwrap();
                    let Value::Text(text) = &cell.value else {
                        panic!("seed {seed}, row {row}")
                    };
                    assert_eq!(
                        Some(text.biff_text().unwrap().runs.last().unwrap().1.body[12]),
                        expected.next(),
                        "seed {seed}, {} row {row}",
                        sheet.name
                    );
                }
            }
            assert_eq!(expected.next(), None);
        }
    }

    #[test]
    fn shared_strings_split_by_destination_font_without_changing_neighbors_or_the_cipher() {
        use std::{
            io::{Read, Write},
            sync::Arc,
        };
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/gb2312-double-underline-validation.xls");
        let source = crate::xls_read::load(&fixture).unwrap();
        let full = source.sheets[0].get(0, 0).unwrap().into_owned();
        let Value::Text(literal) = &full.value else {
            panic!("text fixture")
        };
        let mut substitute = literal.biff_text().unwrap().clone();
        let (_, font) = substitute.runs.last_mut().unwrap();
        Arc::make_mut(font).body[12] = 0;
        let substitute = Cell {
            value: Value::Text(CellText::with_biff_text(
                Arc::from("日本"),
                Arc::new(substitute),
            )),
            formula: None,
        };
        let dir = tempfile::tempdir().unwrap();
        for password in [None, Some("font-test"), Some("VelvetSweatshop")] {
            let path = dir.path().join("shared.xls");
            let mut candidate = Workbook::new_blank();
            candidate.encryption = password.map(|pw| crate::crypto::EncryptionSettings {
                password: pw.into(),
                spin: 100_000,
            });
            for col in 0..4 {
                candidate.sheets[0].set(0, col, substitute.clone());
            }
            crate::xls_write::write_atomic_payload(&path, &candidate).unwrap();
            let old_mode = crate::crypto::biff::password_mode(&path).unwrap();
            let sentinel = b"contents owned by a different Office object";
            {
                let mut cf = cfb::open_rw(&path).unwrap();
                cf.create_stream("Sibling")
                    .unwrap()
                    .write_all(sentinel)
                    .unwrap();
                cf.flush().unwrap();
            }
            let mut desired = candidate;
            if password == Some("VelvetSweatshop") {
                desired.encryption = None;
            }
            desired.sheets[0].set(0, 0, full.clone());
            let mut heavier = literal.biff_text().unwrap().clone();
            Arc::make_mut(&mut heavier.runs.last_mut().unwrap().1).body[6..8]
                .copy_from_slice(&650u16.to_le_bytes());
            desired.sheets[0].set(
                0,
                2,
                Cell {
                    value: Value::Text(CellText::with_biff_text(
                        Arc::from("日本"),
                        Arc::new(heavier),
                    )),
                    formula: None,
                },
            );
            assert!(verify_provider_output(&path, &desired).is_err());
            finish_provider_output(&path, &desired).unwrap();
            verify_provider_output(&path, &desired).unwrap();
            let saved_once = std::fs::read(&path).unwrap();
            finish_provider_output(&path, &desired).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), saved_once);
            assert_eq!(crate::crypto::biff::password_mode(&path).unwrap(), old_mode);
            if let Some(password) = password {
                assert!(crate::crypto::verify_password(&path, "wrong").is_err());
                crate::crypto::verify_password(&path, password).unwrap();
            }
            let mut sibling = Vec::new();
            cfb::open(&path)
                .unwrap()
                .open_stream("Sibling")
                .unwrap()
                .read_to_end(&mut sibling)
                .unwrap();
            assert_eq!(sibling, sentinel);
        }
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
