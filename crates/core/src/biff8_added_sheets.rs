//! Append ordinary report worksheets to an existing BIFF8 stream. Preserve
//! opaque workbook records and the original worksheet bytes, including their
//! physical ordering. Only absolute offsets may change in an old worksheet.

use crate::biff8_reloc::{
    BOUNDSHEET, FormulaGlobalsAppender, GlobalsAppend, RelocOptions, SUPBOOK, SheetRewrite,
    SstAppender, StyleAppender, WorkbookLayout,
};
use crate::biff8_rowblock::{CellPatch, CellValuePatch, WorksheetPatch, rewrite_worksheet_patch};
use crate::model::{Sheet, Workbook};
use crate::style::CellStyle;
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

type Edit = (Range<usize>, Vec<u8>);
type ProjectedStyles = Vec<HashMap<(u32, u32), CellStyle>>;

/// Splice whole BIFF records without changing the original SST, cell blocks or
/// sheet directory entries. Map the address of each pointer and its target
/// independently: a globals edit moves every sheet while a drawing edit may
/// move only the following sheets. DBCELL's internal offsets are relative.
/// Use [`splice_checked`] when the structure of the result is needed next.
pub(crate) fn relocate(data: &[u8], layout: &WorkbookLayout, edits: Vec<Edit>) -> Result<Vec<u8>> {
    Ok(splice_checked(data, layout, edits)?.0)
}

/// [`relocate`], returning the layout its self-check parsed from those bytes.
pub(crate) fn splice_checked(
    data: &[u8],
    layout: &WorkbookLayout,
    mut edits: Vec<Edit>,
) -> Result<(Vec<u8>, WorkbookLayout)> {
    layout.ensure_relocatable()?;
    ensure!(data.len() == layout.original_len, "工作簿流长度已变化");
    edits.sort_by_key(|(span, _)| (span.start, span.end));
    let mut offsets = Vec::with_capacity(edits.len());
    let mut cursor = 0;
    let mut len = data.len();
    let sst_block = layout.sst_and_extsst_range();
    let mut removed = HashSet::new();
    for (span, bytes) in &edits {
        ensure!(
            cursor <= span.start && span.start <= span.end && span.end <= layout.trailing_start,
            "工作簿补丁越界或重叠"
        );
        ensure!(
            sst_block
                .as_ref()
                .is_none_or(|r| span.end <= r.start || span.start >= r.end),
            "工作簿补丁覆盖了共享字符串表"
        );
        len = len
            .checked_sub(span.len())
            .and_then(|n| n.checked_add(bytes.len()))
            .context("工作簿流长度溢出")?;
        if bytes.is_empty() && !span.is_empty() {
            removed.insert(span.clone());
        }
        offsets.push((span.clone(), len as i64 - data.len() as i64));
        cursor = span.end;
    }
    ensure!(len <= u32::MAX as usize, "工作簿流超出 .xls 偏移上限");
    let mapped = |old: usize| -> Result<usize> {
        let n = offsets.partition_point(|(span, _)| span.start <= old);
        if n == 0 {
            return Ok(old);
        }
        let (span, shift) = &offsets[n - 1];
        ensure!(old >= span.end, "工作簿补丁覆盖了原有记录指针");
        Ok(usize::try_from(old as i64 + shift)?)
    };

    let mut out = Vec::with_capacity(len.max(4096));
    cursor = 0;
    for (span, bytes) in edits {
        out.extend_from_slice(&data[cursor..span.start]);
        out.extend_from_slice(&bytes);
        cursor = span.end;
    }
    out.extend_from_slice(&data[cursor..]);
    if out.len() < 4096 {
        out.resize(4096, 0);
    }
    let mut point = |field: usize, target: usize| -> Result<()> {
        let field = mapped(field)?;
        let target = u32::try_from(mapped(target)?)?;
        out.get_mut(field..field + 4)
            .context("工作簿指针越界")?
            .copy_from_slice(&target.to_le_bytes());
        Ok(())
    };
    for sub in &layout.substreams {
        let bof = sub.range.start;
        if removed.contains(&sub.range) {
            let header = sub.boundsheet_pos_field - 4;
            let size = u16::from_le_bytes(data[header + 2..header + 4].try_into()?);
            ensure!(
                removed.contains(&(header..header + 4 + usize::from(size))),
                "删除的工作表与目录记录不匹配"
            );
            continue;
        }
        point(sub.boundsheet_pos_field, bof)?;
        if let Some(index) = &sub.index {
            let index_body = bof + index.record_rel + 4;
            if index.ibnm_is_defcol {
                point(
                    index_body + 12,
                    bof + index.defcol_rel.context("缺少默认列宽记录")?,
                )?;
            }
            for (k, rel) in index.dbcell_rels.iter().enumerate() {
                point(index_body + 16 + 4 * k, bof + rel)?;
            }
        }
    }
    if let (Some(sst), Some(ext)) = (&layout.sst_range, &layout.extsst_range) {
        // ExtSST's cb is relative to its SST/CONTINUE owner. Only ib is absolute.
        // Some WPS files have stale advisory bucket pointers. Moving the SST by
        // a constant delta also preserves such buckets for the normal SST rebuild.
        let shift = mapped(sst.start)? as i64 - sst.start as i64;
        for field in (ext.start + 6..ext.end).step_by(8) {
            let ib = u32::from_le_bytes(data[field..field + 4].try_into()?);
            let new_field = mapped(field)?;
            out[new_field..new_field + 4]
                .copy_from_slice(&u32::try_from(i64::from(ib) + shift)?.to_le_bytes());
        }
    }
    let saved = WorkbookLayout::parse(&out)?;
    saved.ensure_relocatable()?;
    Ok((out, saved))
}

fn check_added_sheet(sheet: &Sheet) -> Result<()> {
    let name = &sheet.name;
    ensure!(
        (1..=31).contains(&name.encode_utf16().count())
            && !name.contains([':', '\\', '/', '?', '*', '[', ']', '\0'])
            && !name.starts_with('\'')
            && !name.ends_with('\''),
        "新增工作表名称「{name}」不符合 .xls 文件格式"
    );
    ensure!(
        sheet.protection.is_none()
            && sheet.protected_ranges.is_empty()
            && sheet.tables.is_empty()
            && sheet.cf.blocks.is_empty()
            && sheet.dv.is_empty()
            && crate::xls_autofilter::can_write_sheet(sheet)
            && sheet.sparklines.is_empty()
            && sheet.scenarios.is_empty()
            && sheet.textboxes.is_empty()
            && sheet.display_shapes.is_empty()
            && sheet.foreign_anchors.is_empty()
            && sheet.charts.is_empty()
            && sheet.pictures.is_empty()
            && sheet.rich.is_empty()
            && sheet.spilled.is_empty()
            && sheet.arrays.is_empty()
            && sheet.dynamic_formula_declarations().is_empty()
            && crate::xls_layout::valid_outline(sheet)
            && sheet.ignored_errors.is_empty()
            && sheet.tab_color.is_none()
            && sheet.row_styles.is_empty()
            && sheet.col_styles.is_empty()
            && sheet.rows.default_size() == crate::layout::DEFAULT_ROW_H
            && sheet.cols.default_size() == crate::layout::DEFAULT_COL_W,
        "新增工作表「{name}」包含暂不支持原包写回的对象或格式，请另存为 .xlsx"
    );
    let page = &sheet.page;
    ensure!(
        page.print_area.is_none()
            && page.title_rows.is_none()
            && page.title_cols.is_none()
            && !page.watermark.is_active()
            && !page.different_first_page
            && !page.different_odd_even
            && page.first_header.is_empty()
            && page.first_footer.is_empty()
            && page.even_header.is_empty()
            && page.even_footer.is_empty()
            && (10..=400).contains(&page.scale)
            && page.print_comments <= 2
            && page.print_errors <= 3
            && page.row_breaks.iter().all(|r| (1..=65535).contains(r))
            && page.col_breaks.iter().all(|c| (1..=255).contains(c))
            && page.header.encode_utf16().count() <= 4096
            && page.footer.encode_utf16().count() <= 4096
            && page.first_page_number.is_none_or(|n| n <= 65535),
        "新增工作表「{name}」的打印设置无法原包写回，请另存为 .xlsx"
    );
    ensure!(
        sheet.rows.spans().last().is_none_or(|s| s.end <= 65535)
            && sheet.cols.spans().last().is_none_or(|s| s.end <= 255)
            && sheet
                .hidden_rows_user
                .intervals()
                .last()
                .is_none_or(|p| p.1 <= 65535)
            && sheet
                .hidden_rows
                .intervals()
                .last()
                .is_none_or(|p| p.1 <= 65535)
            && sheet
                .hidden_cols
                .intervals()
                .last()
                .is_none_or(|p| p.1 <= 255)
            && sheet
                .styles
                .max_coords()
                .is_none_or(|(r, c)| r <= 65535 && c <= 255)
            && sheet
                .used_bounds()
                .is_none_or(|(_, _, r, c)| r <= 65535 && c <= 255)
            && sheet
                .hyperlinks
                .keys()
                .all(|&(r, c)| r <= 65535 && c <= 255),
        "新增工作表「{name}」超出 .xls 行列范围，请另存为 .xlsx"
    );
    Ok(())
}

/// Install empty indexed substreams before compiling cells. This lets the
/// existing formula writer resolve new sheets through the normal SUPBOOK/XTI
/// tables, and lets the normal relocation pass build all INDEX slots.
fn install_shells(
    data: &[u8],
    layout: &WorkbookLayout,
    wb: &Workbook,
    first: usize,
) -> Result<(Vec<u8>, WorkbookLayout)> {
    let mut edits = Vec::new();
    let n = u16::try_from(wb.sheets.len())?;
    let mut pos = 0;
    let mut added_ids_len = 0;
    while pos < layout.globals_eof_pos {
        let id = u16::from_le_bytes(data[pos..pos + 2].try_into()?);
        let len = usize::from(u16::from_le_bytes(data[pos + 2..pos + 4].try_into()?));
        let end = pos + 4 + len;
        let body = &data[pos + 4..end];
        match id {
            // TabId contains one persistent sheet identity per tab.
            0x013d => {
                // Older CELLAN files copied the single-tab template verbatim,
                // even for multiple sheets. Only expand that exact template.
                let legacy = len == 2
                    && body == [1, 0]
                    && data.starts_with(crate::xls_write::TPL_PREFIX)
                    && layout.substreams.iter().all(|sub| sub.index.is_none());
                ensure!(
                    (len == 2 * first || legacy) && added_ids_len == 0,
                    "原表工作表标识数量不一致"
                );
                let mut used: HashSet<u16> = body
                    .chunks_exact(2)
                    .map(|p| u16::from_le_bytes([p[0], p[1]]))
                    .collect();
                let mut replacement = (2 * n).to_le_bytes().to_vec();
                replacement.extend_from_slice(body);
                let mut next = 1u16;
                for _ in len / 2..wb.sheets.len() {
                    while !used.insert(next) {
                        next = next.checked_add(1).context("工作表编号已用尽")?;
                    }
                    replacement.extend_from_slice(&next.to_le_bytes());
                }
                added_ids_len = replacement.len() - 2 - len;
                edits.push((pos + 2..end, replacement));
            }
            SUPBOOK if len == 4 && body[2..] == 0x0401u16.to_le_bytes() => {
                edits.push((pos + 4..pos + 6, n.to_le_bytes().to_vec()));
            }
            _ => {}
        }
        pos = end;
    }
    let mut bounds = Vec::new();
    let mut sheets = Vec::new();
    let mut patches = Vec::new();
    for sheet in &wb.sheets[first..] {
        let units = sheet.name.encode_utf16().count() as u8;
        bounds.extend_from_slice(&BOUNDSHEET.to_le_bytes());
        bounds.extend_from_slice(&(8 + 2 * u16::from(units)).to_le_bytes());
        patches.push((bounds.len(), sheets.len()));
        bounds.extend_from_slice(&[0; 4]);
        bounds.push(match sheet.visibility() {
            crate::SheetVisibility::Visible => 0,
            crate::SheetVisibility::Hidden => 1,
            crate::SheetVisibility::VeryHidden => 2,
        });
        bounds.extend_from_slice(&[0, units, 1]);
        for u in sheet.name.encode_utf16() {
            bounds.extend_from_slice(&u.to_le_bytes());
        }
        sheets.extend_from_slice(&crate::xls_write::added_worksheet_shell(
            sheet,
            wb.calc_manual,
        )?);
    }
    let first_bof = layout.trailing_start + added_ids_len + bounds.len();
    for (field, rel) in patches {
        bounds[field..field + 4].copy_from_slice(&u32::try_from(first_bof + rel)?.to_le_bytes());
    }
    let at = layout.last_boundsheet_end.context("缺少工作表目录")?;
    edits.push((at..at, bounds));
    edits.push((layout.trailing_start..layout.trailing_start, sheets));
    splice_checked(data, layout, edits)
}

/// The caller first stages edits to original sheets. Cell notes and pivot
/// definitions are emitted separately against the resulting full directory.
pub(crate) fn append(
    data: &[u8],
    wb: &Workbook,
    first_new: usize,
) -> Result<(Vec<u8>, ProjectedStyles)> {
    let old = WorkbookLayout::parse(data)?;
    old.ensure_relocatable()?;
    ensure!(
        first_new > 0
            && first_new <= wb.sheets.len()
            && old.bof_sheet_names.len() == first_new
            && old
                .bof_sheet_names
                .iter()
                .zip(&wb.sheets)
                .all(|(a, b)| a == &b.name)
            && old.substreams.iter().all(|s| s.dt == 0),
        "此 .xls 仅支持在保留原工作表的基础上新增普通工作表"
    );
    ensure!(wb.sheets.len() <= 255, ".xls 最多 255 张工作表");
    let mut projected = vec![HashMap::new(); wb.sheets.len()];
    if first_new == wb.sheets.len() {
        return Ok((data.to_vec(), projected));
    }
    let mut names = HashSet::new();
    for s in &wb.sheets {
        ensure!(names.insert(s.name.to_lowercase()), "工作表重名");
    }
    for s in &wb.sheets[first_new..] {
        check_added_sheet(s)?;
    }
    let (staged, layout) = install_shells(data, &old, wb, first_new)?;
    let mut styles = StyleAppender::from_stream(&staged, &layout)?;
    let mut formulas = FormulaGlobalsAppender::from_stream(&staged, &layout)?;
    let mut sst = SstAppender::from_stream(&staged, &layout)?;
    let mut rewrites = vec![SheetRewrite::Unchanged; layout.substreams.len()];
    let mut new_filter_dbs: Vec<(usize, (u32, u32, u32, u32))> = Vec::new();
    let range_names = crate::xls_array::RangeNames::new(wb);
    for (si, sheet) in wb.sheets.iter().enumerate().skip(first_new) {
        let autofilter = sheet.filter.as_ref().map(|f| {
            new_filter_dbs.push((si, f.range));
            let mut recs = Vec::new();
            crate::xls_autofilter::encode_sheet_autofilter(sheet, &mut |tag, body| {
                recs.push((tag, body.to_vec()));
            });
            Some(recs)
        });
        let mut patch = WorksheetPatch {
            default_cell_xf: styles.default_cell_xf(),
            merges: (!sheet.merges.is_empty()).then(|| sheet.merges.to_vec()),
            freeze: sheet.freeze.map(Some),
            zoom_scale: (sheet.zoom_scale != 100).then_some(sheet.zoom_scale),
            autofilter,
            ..Default::default()
        };
        for (r, px) in sheet.rows.custom_pairs() {
            patch.rows.entry(r).or_default().height_px = Some(Some(px));
        }
        for (c, px) in sheet.cols.custom_pairs() {
            patch.cols.entry(c).or_default().width_px = Some(Some(px));
        }
        for &r in sheet.hidden_rows_user.iter() {
            patch.rows.entry(r).or_default().hidden = Some(true);
        }
        for &r in sheet.hidden_rows.iter() {
            patch.rows.entry(r).or_default().hidden = Some(true);
        }
        for &c in sheet.hidden_cols.iter() {
            patch.cols.entry(c).or_default().hidden = Some(true);
        }
        for (&row, &level) in &sheet.row_levels {
            patch.rows.entry(row).or_default().outline_level = Some(level);
        }
        for (&col, &level) in &sheet.col_levels {
            patch.cols.entry(col).or_default().outline_level = Some(level);
        }
        for (pos, cell, style) in sheet.iter_with_styles() {
            let ixfe = style
                .map(|sid| styles.resolve_or_append_style_id(&wb.styles, sid))
                .transpose()?;
            if let Some(xf) = ixfe {
                projected[si].insert((pos.row, pos.col), styles.projected_style(xf));
            }
            let value = match cell {
                None => CellValuePatch::KeepValue,
                Some(cell) => match cell.formula() {
                    Some(f) => {
                        let cached = cell.value().into_owned();
                        let at = (pos.row, pos.col);
                        let array = crate::xls_array::scalar_needs_array(
                            wb, &range_names, si, at, f, &cached,
                        );
                        let (rgce, rgcb) = formulas.compile_formula(si, f, array)?;
                        CellValuePatch::Formula {
                            rgce,
                            rgcb,
                            array,
                            cached,
                        }
                    }
                    None => CellValuePatch::Constant(cell.value().into_owned()),
                },
            };
            patch
                .cells
                .insert((pos.row, pos.col), CellPatch { value, ixfe });
        }
        let idx = layout.sheet_by_name[&sheet.name];
        let original = &staged[layout.substreams[idx].range.clone()];
        let updated = rewrite_worksheet_patch(original, &patch, None, &mut |s| sst.intern(s))
            .with_context(|| format!("无法写入新增工作表「{}」", sheet.name))?;
        sst.adjust_total_refs(updated.sst_ref_delta);
        rewrites[idx] = SheetRewrite::Replaced(updated.bytes);
    }
    for (bof_idx, range) in new_filter_dbs {
        formulas.append_new_filter_database(bof_idx, range)?;
    }
    let mut globals = GlobalsAppend::default();
    styles.apply_to_globals_append(&mut globals);
    formulas.apply_to_globals_append(&mut globals);
    let saved = layout
        .relocate_with_globals(&staged, &sst, &globals, &rewrites, RelocOptions::default())?
        .bytes;
    Ok((saved, projected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Value};
    use std::io::Read;
    use std::path::Path;

    fn fixture(name: &str) -> (Vec<u8>, Workbook) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        let mut cf = cfb::open(&path).unwrap();
        let mut bytes = Vec::new();
        cf.open_stream("/Workbook")
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        let wb = crate::xls_read::load_biff_fast_stream(&path, &bytes, false, None)
            .unwrap()
            .workbook;
        (bytes, wb)
    }

    #[test]
    fn append_indexed_report_preserves_original_biff8_sheets_and_reopens() {
        for fixture_name in ["real_excel.xls", "xls-m0/wps_invoice_ledger.xls"] {
            let (data, mut wb) = fixture(fixture_name);
            let first = wb.sheets.len();
            let mut report = Sheet::new("月度汇总");
            let bold = wb.styles.intern(crate::style::CellStyle {
                bold: true,
                fill: Some([255, 235, 156]),
                format: "#,##0.00".into(),
                ..Default::default()
            });
            report.set(
                0,
                0,
                Cell {
                    value: Value::text("合计"),
                    formula: None,
                },
            );
            report.set(
                64,
                1,
                Cell {
                    value: Value::Number(42.5),
                    formula: None,
                },
            );
            report.set_style(64, 1, bold);
            report.set_style(31, 2, bold);
            report.freeze = Some((1, 0));
            report.zoom_scale = 115;
            report.merges.push((0, 0, 0, 1));
            report.cols.set(0, 128.0);
            report.row_levels.extend([(31, 1), (32, 2)]);
            report.col_levels.extend([(0, 1), (1, 2)]);
            report.outline_summary_below = false;
            report.outline_symbols = false;
            wb.sheets.push(report);
            let mut linked = Sheet::new("链接");
            linked.set(
                0,
                0,
                Cell {
                    value: Value::Number(42.5),
                    formula: Some("='月度汇总'!B65".into()),
                },
            );
            wb.sheets.push(linked);
            let (appended, projected) = append(&data, &wb, first).unwrap();
            let before = WorkbookLayout::parse(&data).unwrap();
            let after = WorkbookLayout::parse(&appended).unwrap();
            after.ensure_relocatable().unwrap();
            for (original, saved) in before.substreams.iter().zip(&after.substreams) {
                let original_bytes = &data[original.range.clone()];
                let saved_bytes = &appended[saved.range.clone()];
                if let Some(idx) = &original.index {
                    let at = idx.record_rel;
                    let end = at + 4 + idx.body_len;
                    assert_eq!(&original_bytes[..at], &saved_bytes[..at]);
                    assert_eq!(&original_bytes[end..], &saved_bytes[end..]);
                } else {
                    assert_eq!(original_bytes, saved_bytes);
                }
            }
            assert_eq!(
                after.substreams[first]
                    .index
                    .as_ref()
                    .unwrap()
                    .dbcell_rels
                    .len(),
                3
            );
            let result = crate::xls_read::load_biff_fast_stream(
                Path::new("probe.xls"),
                &appended,
                false,
                None,
            )
            .unwrap();
            assert!(result.formulas_complete, "{:?}", result.formula_issues);
            let saved = result.workbook;
            let report = saved.sheet(first);
            assert_eq!(report.name, "月度汇总");
            assert_eq!(report.value(0, 0), Value::text("合计"));
            assert_eq!(report.value(64, 1), Value::Number(42.5));
            assert!(saved.styles.get(report.style_of(64, 1)).bold);
            assert!(saved.styles.get(report.style_of(31, 2)).bold);
            assert_eq!(
                saved.styles.get(report.style_of(64, 1)),
                &projected[first][&(64, 1)]
            );
            assert_eq!(
                saved.styles.get(report.style_of(31, 2)),
                &projected[first][&(31, 2)]
            );
            assert_eq!(report.freeze, Some((1, 0)));
            assert_eq!(report.zoom_scale, 115);
            assert_eq!(report.merges.to_vec(), vec![(0, 0, 0, 1)]);
            assert_eq!(report.row_levels, wb.sheet(first).row_levels);
            assert_eq!(report.col_levels, wb.sheet(first).col_levels);
            assert!(!report.outline_summary_below && !report.outline_symbols);
            assert!(
                saved
                    .sheet(first + 1)
                    .formula_of(0, 0)
                    .unwrap()
                    .contains("月度汇总")
            );
        }
    }

    #[test]
    fn append_repairs_only_recognized_single_id_template_and_preserves_empty_index() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("原第二表"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.xls");
        crate::xls_write::write_atomic_payload(&path, &wb).unwrap();
        let cf = crate::cfb::Compound::open(std::fs::read(&path).unwrap()).unwrap();
        let data = cf.stream_by_path("Workbook").unwrap();
        let old = WorkbookLayout::parse(&data).unwrap();
        let offset = data
            .windows(8)
            .position(|b| b == [0x3d, 1, 4, 0, 1, 0, 2, 0])
            .unwrap();
        let mut legacy = relocate(
            &data,
            &old,
            vec![(offset..offset + 8, vec![0x3d, 1, 2, 0, 1, 0])],
        )
        .unwrap();
        assert!(legacy.starts_with(crate::xls_write::TPL_PREFIX));
        wb.sheets.push(Sheet::new("空报表"));
        let (saved, _) = append(&legacy, &wb, 2).unwrap();
        assert_eq!(
            &saved[offset..offset + 10],
            &[0x3d, 1, 6, 0, 1, 0, 2, 0, 3, 0]
        );
        let layout = WorkbookLayout::parse(&saved).unwrap();
        assert!(
            layout.substreams[2]
                .index
                .as_ref()
                .unwrap()
                .dbcell_rels
                .is_empty()
        );
        legacy[8] ^= 1;
        assert!(
            append(&legacy, &wb, 2)
                .unwrap_err()
                .to_string()
                .contains("工作表标识")
        );
    }

    #[test]
    fn append_refuses_overflow_unsupported_objects_and_reordered_originals() {
        let (data, mut wb) = fixture("real_excel.xls");
        let first = wb.sheets.len();
        let mut report = Sheet::new("报表");
        report.set(
            65536,
            0,
            Cell {
                value: Value::text("范围外"),
                formula: None,
            },
        );
        wb.sheets.push(report);
        assert!(append(&data, &wb, first).is_err());
        wb.sheets[first] = Sheet::new("报表");
        wb.sheets[first].dv.push(Default::default());
        assert!(append(&data, &wb, first).is_err());
        wb.sheets[first].dv.clear();
        wb.sheets.swap(0, first);
        assert!(append(&data, &wb, first).is_err());
    }
}
