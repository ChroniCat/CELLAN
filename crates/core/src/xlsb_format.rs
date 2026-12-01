//! BIFF12 cell formatting and geometry. Sheet parts are resolved through BrtBundleSh
//! and the workbook relationships because the part number need not equal sheet order.
use crate::model::{Sheet, Workbook};
use crate::style::{Border, CellStyle};
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

fn word(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn dword(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn wide(b: &[u8], at: usize) -> Option<(String, usize)> {
    let n = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize;
    let end = (at + 4).checked_add(n.checked_mul(2)?)?;
    let s = String::from_utf16(
        &b.get(at + 4..end)?
            .chunks_exact(2)
            .map(|v| word(v, 0))
            .collect::<Vec<_>>(),
    )
    .ok()?;
    Some((s, end))
}

fn records(mut stream: impl Read, mut visit: impl FnMut(u16, &[u8])) -> Result<()> {
    let mut body = Vec::new();
    let mut one = [0];
    while stream.read(&mut one)? == 1 {
        let mut id = u16::from(one[0] & 127);
        if one[0] & 128 != 0 {
            stream.read_exact(&mut one)?;
            ensure!(one[0] < 128, "无效的 XLSB 记录类型");
            id |= u16::from(one[0]) << 7;
        }
        let mut n = 0usize;
        for i in 0..4 {
            stream.read_exact(&mut one)?;
            n |= usize::from(one[0] & 127) << (7 * i);
            if one[0] < 128 {
                break;
            }
            ensure!(i < 3, "无效的 XLSB 记录长度");
        }
        // Grow only after those bytes have actually arrived from the ZIP stream.
        body.clear();
        stream.by_ref().take(n as u64).read_to_end(&mut body)?;
        ensure!(body.len() == n, "XLSB 记录被截断");
        visit(id, &body);
    }
    Ok(())
}

fn color(b: &[u8], palette: &[[u8; 3]]) -> Option<[u8; 3]> {
    let index = b[1] as usize;
    let rgb = match b[0] >> 1 {
        1 => *crate::style_theme::DEFAULT_INDEXED_PALETTE.get(index)?,
        2 => [b[4], b[5], b[6]],
        3 => *palette.get(crate::style_theme::scheme_index(b[1]))?,
        _ => return None,
    };
    let tint = word(b, 2) as i16;
    Some(crate::style_theme::tint_rgb(
        rgb,
        tint as f32 / if tint < 0 { 32768. } else { 32767. },
    ))
}

fn styles(data: impl Read, palette: &[[u8; 3]], wb: &mut Workbook) -> Result<Vec<u16>> {
    let mut fonts = Vec::new();
    let mut fills = Vec::new();
    let mut borders = Vec::new();
    let mut formats = HashMap::new();
    let mut ids = Vec::new();
    let mut in_xfs = false;
    records(data, |id, b| match id {
        0x2b if b.len() >= 25 => {
            let underline = b[8];
            let st = CellStyle {
                size: f32::from(word(b, 0)) / 20.,
                bold: word(b, 4) >= 700,
                italic: b[2] & 2 != 0,
                strikethrough: b[2] & 8 != 0,
                underline: underline != 0,
                double_underline: matches!(underline, 2 | 0x22),
                accounting_underline: matches!(underline, 0x21 | 0x22),
                vert_align: word(b, 6).min(2) as u8,
                font: wide(b, 21)
                    .map(|(s, _)| crate::style::normalize_font(&s))
                    .unwrap_or_default(),
                color: color(&b[12..20], palette).unwrap_or_default(),
                ..Default::default()
            };
            fonts.push(st);
        }
        0x2c if b.len() >= 6 => {
            if let Some((s, _)) = wide(b, 2) {
                formats.insert(word(b, 0), s);
            }
        }
        0x2d if b.len() >= 20 => {
            fills.push(
                (dword(b, 0) == 1)
                    .then(|| color(&b[4..12], palette))
                    .flatten(),
            );
        }
        0x2e if b.len() >= 51 => {
            let side = |at: usize| Border {
                style: crate::xls_style::map_border(b[at]),
                color: color(&b[at + 2..at + 10], palette).unwrap_or_default(),
            };
            borders.push([side(21), side(31), side(1), side(11)]);
        }
        0x269 => in_xfs = true,
        0x26a => in_xfs = false,
        0x2f if in_xfs && b.len() >= 16 => {
            let mut s = fonts
                .get(usize::from(word(b, 4)))
                .cloned()
                .unwrap_or_default();
            let fmt = word(b, 2);
            s.format = formats.get(&fmt).cloned().unwrap_or_else(|| {
                crate::xls_style::builtin_format(fmt)
                    .unwrap_or_default()
                    .to_owned()
            });
            s.fill = fills.get(usize::from(word(b, 6))).copied().flatten();
            s.border = borders
                .get(usize::from(word(b, 8)))
                .copied()
                .unwrap_or_default();
            s.halign = match b[12] & 7 {
                1..=3 => b[12] & 7,
                6 => 4,
                5 | 7 => 5,
                _ => 0,
            };
            s.valign = match (b[12] >> 3) & 7 {
                0 => 1,
                1 => 2,
                2 => 3,
                _ => 0,
            };
            s.wrap = b[12] & 0x40 != 0;
            s.shrink_to_fit = b[13] & 1 != 0;
            s.locked = b[13] & 16 != 0;
            s.hidden = b[13] & 32 != 0;
            s.vertical_text = b[10] == 255;
            s.rotation = match b[10] {
                0..=90 => b[10] as i16,
                91..=180 => 90 - i16::from(b[10]),
                _ => 0,
            };
            s.indent = b[11];
            ids.push(wb.styles.intern(s));
        }
        _ => {}
    })?;
    Ok(ids)
}

fn sheet(data: impl Read, sh: &mut Sheet, ids: &[u16]) -> Result<()> {
    let mut row = u32::MAX;
    let mut merges = Vec::new();
    records(data, |id, b| match id {
        0 if b.len() >= 13 => {
            row = dword(b, 0);
            if row < 1_048_576 {
                if b[11] & 0x10 != 0 {
                    sh.hidden_rows_user.insert(row);
                }
                if b[11] & 0x20 != 0 {
                    sh.rows
                        .set(row, crate::layout::pt_to_px(f32::from(word(b, 8)) / 20.));
                }
                if b[11] & 0x40 != 0
                    && let Some(&sid) = ids.get(dword(b, 4) as usize)
                {
                    sh.set_row_style_loaded(row, sid);
                }
            }
        }
        1..=0xb if row < 1_048_576 && b.len() >= 8 && dword(b, 0) < 16_384 => {
            let index = dword(b, 4) & 0xffffff;
            if index != 0
                && let Some(&sid) = ids.get(index as usize)
            {
                sh.set_style_loaded(row, dword(b, 0), sid);
            }
        }
        0x3c if b.len() >= 18 => {
            let (first, last) = (dword(b, 0), dword(b, 4));
            if first <= last && last < 16_384 {
                let px = crate::layout::col_width_to_px(dword(b, 8) as f32 / 256.);
                sh.cols.set_many((first..=last).map(|i| (i, px)));
                if b[16] & 1 != 0 {
                    sh.hidden_cols.insert_range(first, last);
                }
                if dword(b, 12) != 0
                    && let Some(&sid) = ids.get(dword(b, 12) as usize)
                {
                    for col in first..=last {
                        sh.set_col_style_loaded(col, sid);
                    }
                }
            }
        }
        0xb0 if b.len() == 16 => {
            let (r1, r2, c1, c2) = (dword(b, 0), dword(b, 4), dword(b, 8), dword(b, 12));
            if r1 <= r2 && r2 < 1_048_576 && c1 <= c2 && c2 < 16_384 {
                merges.push((r1, c1, r2, c2));
            }
        }
        _ => {}
    })?;
    sh.merges = merges.into();
    Ok(())
}

pub(super) fn apply(path: &Path, wb: &mut Workbook) -> Result<()> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let (sheets, style_part, precision_as_displayed, compatibility_version) = parts(&mut zip)?;
    wb.precision_as_displayed = precision_as_displayed;
    wb.compatibility_version = compatibility_version;
    let palette = crate::style_theme::load(path, &[]).palette;
    let ids = if let Some(part) = style_part {
        styles(zip.by_name(&part)?, &palette, wb)?
    } else {
        Vec::new()
    };
    for sh in &mut wb.sheets {
        let part = sheets.get(&sh.name).context("缺少 XLSB 工作表关系")?;
        sheet(zip.by_name(part)?, sh, &ids)?;
    }
    Ok(())
}

pub(super) fn parts(
    zip: &mut zip::ZipArchive<std::fs::File>,
) -> Result<(HashMap<String, String>, Option<String>, bool, u32)> {
    let mut rels = String::new();
    zip.by_name("xl/_rels/workbook.bin.rels")?
        .read_to_string(&mut rels)?;
    let doc = roxmltree::Document::parse(&rels)?;
    let mut targets = HashMap::new();
    let mut style_part = None;
    for n in doc.root_element().children().filter(|n| {
        n.is_element()
            && n.tag_name().name() == "Relationship"
            && n.attribute("TargetMode") != Some("External")
    }) {
        let (Some(rid), Some(target), Some(typ)) = (
            n.attribute("Id"),
            n.attribute("Target"),
            n.attribute("Type"),
        ) else {
            continue;
        };
        let part = if let Some(p) = target.strip_prefix('/') {
            p.to_owned()
        } else {
            format!("xl/{target}")
        };
        if typ.ends_with("/styles") {
            style_part = Some(part);
        } else if typ.ends_with("/worksheet") {
            targets.insert(rid.to_owned(), part);
        }
    }
    let mut sheets = HashMap::new();
    let mut precision_as_displayed = false;
    let mut compatibility_version = 1;
    records(zip.by_name("xl/workbook.bin")?, |id, b| {
        if id == 5135 && b.len() >= 12 {
            // BrtWorkbookCompatibilityVersion contains FRTHeader, dwWarnBelowVersion, dwSetVersion.
            compatibility_version = dword(b, 8);
        } else if id == 0x9d && b.len() >= 26 {
            // BrtCalcProp.fFullPrec is bit 3 of the flags word after cConcurrentCalc.
            precision_as_displayed = word(b, 24) & 0x0008 == 0;
        } else if id == 0x9c
            && let Some((rid, at)) = wide(b, 8)
            && let Some((name, _)) = wide(b, at)
            && let Some(part) = targets.get(&rid)
        {
            sheets.insert(name, part.clone());
        }
    })?;
    Ok((sheets, style_part, precision_as_displayed, compatibility_version))
}

#[cfg(test)]
mod tests {
    #[test]
    fn workbook_compatibility_version_from_biff12_record() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office-compat/real.xlsb");
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("compatibility.xlsb");
        std::fs::copy(&fixture, &path).unwrap();
        let mut body = crate::fixups::read_part_file(&path, "xl/workbook.bin").unwrap();
        assert!(body.ends_with(&[0x84, 0x01, 0])); // BrtEndBook
        let record = [0x8f, 0x28, 12, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0];
        body.splice(body.len()-3..body.len()-3, record);
        crate::patch::append_entry(&path, "xl/workbook.bin", &body).unwrap();
        let (wb, _) = super::super::load_xlsb(&path, false, None).unwrap();
        assert_eq!(wb.compatibility_version, 2);
        assert_eq!(crate::formula::eval_formula(&wb, 0, "=LEN(\"😀\")"), crate::formula::FValue::Number(1.0));
    }

    #[test]
    fn native_xlsb_import_reads_brt_calc_prop_full_precision() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("precision.xlsb");
        let mut body = crate::fixups::read_part_file(&fixture, "xl/workbook.bin").unwrap();
        let mut matches = body.windows(3).enumerate().filter(|(_, b)| *b == [0x9d, 0x01, 26]);
        let flags = matches.next().unwrap().0 + 3 + 24;
        assert!(matches.next().is_none());
        for (bit, displayed) in [(0, true), (8, false)] {
            std::fs::copy(&fixture, &path).unwrap();
            body[flags] = (body[flags] & !8) | bit;
            crate::patch::append_entry(&path, "xl/workbook.bin", &body).unwrap();
            let (workbook, _) = super::super::load_xlsb(&path, false, None).unwrap();
            assert_eq!(workbook.precision_as_displayed, displayed);
        }
    }
}
