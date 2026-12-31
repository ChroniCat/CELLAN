//! Compose native BIFF8 sheet, report and comment changes on a private copy.
//! Existing grid edits still pass the normal incremental diff and protection
//! checks. Validate the whole final package before returning a save receipt.
use super::pivot_storage::{self, Catalog};
use super::sheet_order::SheetOrder;
use super::*;
use std::path::PathBuf;

pub(in crate::xlsx) fn has_reports(wb: &Workbook) -> bool {
    !wb.pivots.is_empty() || wb.sheets.iter().any(|s| !s.threads.is_empty())
}

pub(in crate::xlsx) fn source_file(wb: &Workbook) -> Option<PathBuf> {
    wb.path
        .clone()
        .or_else(|| wb.base_package.as_ref().and_then(|b| b.ready_path()))
        .filter(|p| p.is_file())
}

pub(in crate::xlsx) fn patch_source(wb: &Workbook, path: &Path) -> Option<PathBuf> {
    let source = source_file(wb)?;
    wb.biff8_source?;
    if is_original(wb, path)
        || (path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("xls"))
            && wb.document_signature_source.is_none()
            && wb.encryption.is_none()
            && wb.source_encryption.is_none()
            && super::meta::same_biff8_file_sharing(
                &wb.file_sharing,
                &wb.biff8_source_file_sharing,
            )
            && wb.audit.log.is_none()
            && !wb.protection_dirty
            && wb.protection.as_ref().is_none_or(|p| {
                !p.lock_structure && !p.lock_windows && p.legacy.is_none()
            }))
    {
        Some(source)
    } else {
        None
    }
}

pub(in crate::xlsx) fn can_create(wb: &Workbook) -> bool {
    wb.biff8_source.is_none()
        && !wb.load_incomplete
        && !wb.has_vba
        && wb
            .office_source
            .as_ref()
            .is_none_or(|s| s.simple_biff_source && s.attachments.is_none())
        && wb.encryption.is_none()
        && wb.source_encryption.is_none()
        && wb.file_sharing.is_none()
        && wb.protection.is_none()
        && wb.links.is_empty()
        && wb.sources.is_empty()
        && wb.external_pivots.is_empty()
        && wb.audit.log.is_none()
        && !wb.audit.has_anomaly()
        && wb.pivot_calc_fields.is_empty()
        && wb.chart_edits.is_empty()
        && wb.hidden_names.is_empty()
        && wb
            .sheets
            .iter()
            .all(|s| s.display_shapes.is_empty() && s.foreign_anchors.is_empty())
        && crate::xls_write::unsupported_grid_features(wb).is_empty()
}

fn check_object_protection(wb: &Workbook, index: usize) -> Result<()> {
    let sh = wb.sheets.get(index).context("工作表不存在")?;
    ensure!(
        sh.protection
            .as_ref()
            .is_none_or(|s| !s.sheet && !s.objects),
        "不能在受保护的工作表写入透视表或批注"
    );
    Ok(())
}

// The simple writer emits an unindexed sequence of cells. Make a newly
// generated grid incrementally editable before installing report records.
fn index_fresh_grid(data: Vec<u8>) -> Result<(Vec<u8>, WorkbookLayout)> {
    let layout = WorkbookLayout::parse(&data)?;
    let mut edits = Vec::new();
    for sub in &layout.substreams {
        ensure!(
            sub.dt == 0 && sub.index.is_none(),
            "新建 .xls 工作表目录异常"
        );
        let mut at = sub.range.start;
        ensure!(record(&data, &mut at)?.0 == 0x809, "缺少工作表 BOF");
        let mut empty = vec![0; 20];
        empty[..4].copy_from_slice(&[0x0b, 0x02, 0x10, 0x00]);
        edits.push((at..at, empty));
    }
    let (staged, layout) = crate::biff8_added_sheets::splice_checked(&data, &layout, edits)?;
    drop(data);
    let mut sst = SstAppender::from_stream(&staged, &layout)?;
    let mut rewrites = Vec::new();
    for sub in &layout.substreams {
        let updated =
            crate::biff8_rowblock::index_generated_sheet(&staged[sub.range.clone()], &mut |s| {
                sst.intern(s)
            })?;
        sst.adjust_total_refs(updated.sst_ref_delta);
        rewrites.push(SheetRewrite::Replaced(updated.bytes));
    }
    let indexed = layout.relocate_with_globals(
        &staged,
        &sst,
        &GlobalsAppend::default(),
        &rewrites,
        RelocOptions::default(),
    )?;
    Ok((indexed.bytes, indexed.layout))
}

pub(in crate::xlsx) fn stage_fresh(staged: &Path, wb: &Workbook) -> Result<([u8; 32], u64)> {
    ensure!(
        can_create(wb),
        "含无法安全转换的对象或保护设置，请另存为 .xlsx"
    );
    for p in &wb.pivots {
        check_object_protection(wb, p.target_sheet)?;
    }
    for (i, sh) in wb.sheets.iter().enumerate() {
        if !sh.threads.is_empty() {
            check_object_protection(wb, i)?;
        }
    }
    let mut projected = wb.clone();
    pivot_storage::project_notes(&mut projected)?;
    projected.pivots.clear();
    let bytes = match wb
        .office_source
        .as_ref()
        .and_then(|s| s.native_properties.as_ref())
    {
        Some(props) => {
            crate::xls_write::write_atomic_payload(staged, &projected)?;
            props.restore(staged)?;
            std::fs::read(staged)?
        }
        // Nothing has to be merged from another file. Only the finished
        // package goes to disk, where it is then verified and opened again.
        None => crate::xls_write::payload_bytes(&projected)?,
    };
    let (part, data, _) = workbook_stream_from_bytes(&bytes)?;
    let mut cf = cfb::CompoundFile::open(Cursor::new(bytes))?;
    let (data, layout) = index_fresh_grid(data)?;
    let (data, _, expected) = pivot_storage::store(&mut cf, data, layout, wb, None)?;
    replace_workbook_stream_in_cf(&mut cf, part, &data)?;
    cf.flush()?;
    let bytes = cf.into_inner().into_inner();
    let mut verify = cfb::CompoundFile::open(Cursor::new(&bytes))?;
    ensure!(
        Catalog::read(&mut verify, &data)? == expected,
        "透视表或批注回读不一致"
    );
    let digest = write_staged_bytes_and_digest(staged, &bytes)?;
    super::super::verify_saved_package_against(staged, None, Some(&projected))?;
    let (reopened, _) = super::super::load_diag(staged)?;
    ensure!(
        reopened.biff8_source == Some(digest)
            && reopened.pivots.len() == wb.pivots.len()
            && reopened.sheets.len() == wb.sheets.len()
            && reopened
                .sheets
                .iter()
                .zip(&wb.sheets)
                .all(|(a, b)| a.name == b.name && a.notes == b.notes && a.threads == b.threads),
        "写入 .xls 后工作表、透视表或批注不匹配"
    );
    Ok((digest, bytes.len() as u64))
}

pub(super) fn read_catalog(
    path: &Path,
    raw: Option<&[u8]>,
    data: &[u8],
) -> Result<Option<Catalog>> {
    match raw {
        Some(bytes) => Catalog::read(&mut cfb::CompoundFile::open(Cursor::new(bytes))?, data),
        None => Catalog::read(&mut cfb::open(path)?, data),
    }
}

pub(in crate::xlsx) fn restore(
    path: &Path,
    raw: Option<&[u8]>,
    data: &[u8],
    wb: &mut Workbook,
) -> Result<()> {
    if let Some(catalog) = read_catalog(path, raw, data)? {
        catalog.restore(wb, data)?;
    } else {
        let reports = match raw {
            Some(bytes) => crate::biff8_pivot_read::read(
                &mut cfb::CompoundFile::open(Cursor::new(bytes))?,
                data,
                wb,
            )?,
            None => crate::biff8_pivot_read::read(&mut cfb::open(path)?, data, wb)?,
        };
        if !reports.is_empty() {
            let streams: std::sync::Arc<[u16]> = reports.iter().map(|r| r.stream).collect();
            for s in &mut wb.sheets {
                s.biff8_imports = Some(streams.clone());
            }
            wb.pivots = reports.into_iter().map(|r| r.model).collect();
        }
    }
    Ok(())
}

/// Whether pivot reports or the worksheet directory must be dealt with before columns move.
pub(super) fn moves_columns_later(wb: &Workbook, layout: &WorkbookLayout) -> bool {
    SheetOrder::changed(wb, layout) || wb.sheets.iter().any(|s| s.biff8_imports.is_some())
}

pub(super) fn needs_extension(
    wb: &Workbook,
    layout: &WorkbookLayout,
    base: Option<&Workbook>,
) -> bool {
    SheetOrder::changed(wb, layout)
        || wb.sheets.iter().any(|s| s.biff8_imports.is_some())
        || !wb.pivots.is_empty()
        || wb.sheets.iter().any(|s| !s.threads.is_empty())
        || base.is_some_and(|base| {
            base.sheets
                .iter()
                .zip(&wb.sheets)
                .enumerate()
                .any(|(i, (a, b))| notes_need_object_writer(a, b, i, &wb.biff8_row_ops))
        })
}

// An automatic anchor shift can set notes_dirty too. Keep the original
// single-pass structural path for that case, including sheets without INDEX
// records and references pinned to the last row of a BIFF8 sheet.
fn notes_need_object_writer(
    before: &Sheet,
    after: &Sheet,
    sheet: usize,
    ops: &[BiffRowOp],
) -> bool {
    if before.notes == after.notes {
        return false;
    }
    if before.notes.len() != after.notes.len() {
        return true;
    }
    if ops.is_empty() {
        return after
            .notes
            .iter()
            .any(|(k, n)| before.notes.get(k).is_none_or(|o| o.author != n.author));
    }
    before.notes.iter().any(|(pos, old)| {
        let mut row = pos.row;
        for &op in ops {
            match op {
                BiffRowOp::InsertRows {
                    sheet_idx,
                    at,
                    count,
                } if sheet_idx == sheet && row >= at => {
                    row = row.saturating_add(count);
                }
                BiffRowOp::DeleteRows {
                    sheet_idx,
                    at,
                    count,
                } if sheet_idx == sheet && row >= at => {
                    if row - at < count {
                        return true;
                    }
                    row -= count;
                }
                _ => (),
            }
        }
        after
            .notes
            .get(&CellRef::new(row, pos.col))
            .is_none_or(|note| {
                note.author != old.author
                    || note.text != old.text
                    || note.r != row
                    || note.c != pos.col
            })
    })
}

/// Apply the same structural replay used by the grid writer, after removing
/// managed SXVIEWs. The records for unmanaged pivot areas stay protected.
/// Never infer an insertion from a changed cell count.
fn shift_original_rows(
    data: &[u8],
    layout: &WorkbookLayout,
    base: &Workbook,
    live: &Workbook,
    pin_bottom: bool,
) -> Result<(Vec<u8>, Workbook)> {
    let (mut expected, inserted, origins) = replay_row_ops(base, live, pin_bottom)?;
    ensure!(
        live.pivot_shifts == expected.pivot_shifts,
        "整行操作和透视表移位记录不一致"
    );
    let links = reconcile_restored_links(base, &mut expected, live);
    let mut edits = Vec::with_capacity(expected.sheets.len());
    let mut any_formula = false;
    let mut auto = !live.calc_manual;
    let range_names = crate::xls_array::RangeNames::new(&expected);
    for (si, sh) in expected.sheets.iter().enumerate() {
        let idx = layout
            .sheet_by_name
            .get(&sh.name)
            .context("整行操作缺少原表")?;
        worksheet_records(data, layout.substreams[*idx].range.start, |id, r| {
            if id == 0xd {
                auto &= word(&data[r], 0)? == 1;
            }
            any_formula |= id == 6;
            Ok(())
        })?;
        let mut synth = HashMap::new();
        if !inserted[si].is_empty() {
            for (pos, c) in sh.iter_views() {
                if inserted[si].contains(&pos.row) {
                    if let Some(expr) = c.formula() {
                        any_formula = true;
                        synth.insert(
                            (pos.row, pos.col),
                            StructuralCellEdit::Formula {
                                formula: expr.to_owned(),
                                array: crate::xls_array::scalar_needs_array(
                                    &expected, &range_names, si, (pos.row, pos.col), expr,
                                    c.value().as_ref(),
                                ),
                                cached: c.value().into_owned(),
                            },
                        );
                    } else if !matches!(c.value().as_ref(), Value::Empty) {
                        synth.insert(
                            (pos.row, pos.col),
                            StructuralCellEdit::Constant(c.value().into_owned()),
                        );
                    }
                }
            }
        }
        edits.push(synth);
    }
    if any_formula {
        ensure!(auto, "手动计算工作簿不能保证缓存更新");
        ensure!(!layout.recalc_malformed, "缺少可验证的自动重算记录");
    }
    let names = live
        .sheets
        .iter()
        .map(|s| s.name.clone())
        .collect::<Vec<_>>();
    let new_data = crate::biff8_structural::apply_row_ops_to_stream_with_style_origins(
        data,
        &live.biff8_row_ops,
        &names,
        &edits,
        &origins,
        any_formula,
        pin_bottom,
    )?;
    Ok((patch_restored_links(new_data, links)?, expected))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn stage(
    staged: &Path,
    part: &str,
    mut data: Vec<u8>,
    mut layout: WorkbookLayout,
    wb: &Workbook,
    base: Workbook,
    diag: LoadDiag,
    catalog: Option<Catalog>,
    raw: Option<Vec<u8>>,
    columns: Option<&super::column_ops::ColumnPlan>,
) -> Result<([u8; 32], u64)> {
    layout.ensure_relocatable()?;
    let old_xfs = layout.xf_locked.len();
    check_relocatable_cfb_source(staged, raw.as_deref(), &data, &layout)?;
    let mut cf = cfb::CompoundFile::open(Cursor::new(match raw {
        Some(b) => b,
        None => std::fs::read(staged)?,
    }))?;
    let mut keep_external = false;
    if catalog.is_none()
        && let Some(ids) = wb.sheets.iter().find_map(|s| s.biff8_imports.as_deref())
    {
        // Re-identify each native record on the actual verified input bytes.
        // Never use saved byte offsets, worksheet labels, or a live model to
        // authorize the removal of a foreign stream.
        let reports = crate::biff8_pivot_read::read(&mut cf, &data, &base)?;
        ensure!(
            reports.iter().map(|v| v.stream).eq(ids.iter().copied()),
            "原文件中的透视表缓存已变化，不能安全重写"
        );
        let same_reports = wb.biff8_row_ops.is_empty()
            && columns.is_none()
            && !SheetOrder::changed(wb, &layout)
            && reports.len() == wb.pivots.len()
            && reports.iter().zip(&wb.pivots).all(|(old, current)| {
                let mut model =
                    crate::pivot_sync::PortablePivotModel::from_model(&old.model, &base);
                model.id = current.id;
                model == crate::pivot_sync::PortablePivotModel::from_model(current, wb)
            });
        if same_reports {
            // A failed second recognition cannot grant permission to overwrite
            // cells in a foreign report. Source edits can stale a cached view,
            // but direct writes to the view itself must still be refused.
            let consistent =
                crate::biff8_pivot_read::read(&mut cf, &data, wb)?.len() == reports.len();
            if !consistent {
                for r in &reports {
                    let old = &base.sheets[r.model.target_sheet];
                    let live = &wb.sheets[r.model.target_sheet];
                    let (top, left, bottom, right) = r.model.rect;
                    for row in top..=bottom {
                        for col in left..=right {
                            ensure!(
                                old.get(row, col) == live.get(row, col),
                                "原透视表区域内的单元格已被独立修改，请撤销后通过透视表刷新"
                            );
                        }
                    }
                }
            }
            keep_external = consistent && !wb.sheets.iter().any(|s| !s.threads.is_empty());
        }
        if !keep_external {
            let mut edits = Vec::new();
            for r in reports {
                check_object_protection(&base, r.model.target_sheet)?;
                edits.push((r.globals, Vec::new()));
                edits.push((r.records, Vec::new()));
                pivot_storage::retire_cache(&mut cf, r.stream)?;
            }
            (data, layout) = crate::biff8_added_sheets::splice_checked(&data, &layout, edits)?;
        }
    }
    if let Some(previous) = &catalog {
        for i in previous.affected_sheets() {
            check_object_protection(&base, i)?;
        }
        (data, layout) = previous.remove_views(data, layout, &base)?;
    }
    let order = SheetOrder::plan(wb, &base)?;
    let (mut data, mut layout, mut base) = order.prepare(data, layout, base, wb)?;
    let mut physical = order.physical_copy(wb)?;
    pivot_storage::project_notes(&mut physical)?;
    let mut original = physical.clone();
    original.sheets.truncate(order.original);
    original.pivots.clear();
    if let Some(plan) = columns {
        let added: HashSet<&str> =
            physical.sheets[order.original..].iter().map(|s| s.name.as_str()).collect();
        let plan = plan.iter().filter(|(n, _)| !added.contains(n.as_str())).cloned().collect();
        data = super::column_ops::move_columns(&data, &base, &plan)?;
        layout = WorkbookLayout::parse(&data)?;
        base = load_biff_fast_for_stage(staged, &data, base.has_vba)?
            .context("插删列后的公式无法完整解析，请另存为 .xlsx")?
            .0;
    }
    let structural = !original.biff8_row_ops.is_empty();
    if structural {
        let shifted = shift_original_rows(&data, &layout, &base, &original, false);
        (data, base) = match shifted {
            Err(err)
                if original
                    .biff8_row_ops
                    .iter()
                    .any(|op| matches!(op, BiffRowOp::DeleteRows { .. })) =>
            {
                shift_original_rows(&data, &layout, &base, &original, true).map_err(|_| err)?
            }
            other => other?,
        };
        original.pivot_shifts.clear();
        layout = WorkbookLayout::parse(&data)?;
    }
    // Only properties handled independently below are separated from the
    // original-grid comparison. Never mask changes to permissions or names.
    check_original(&original, &base, &diag)?;
    ensure!(
        original.hidden_names == base.hidden_names,
        "隐藏名称发生变化，无法原包写回"
    );
    let mut patch_notes = physical.sheets[order.original..]
        .iter()
        .any(|s| !s.notes.is_empty());
    for (sh, before) in original.sheets.iter_mut().zip(&base.sheets) {
        patch_notes |= sh.notes != before.notes;
        sh.notes.clone_from(&before.notes);
    }
    for (i, sh) in physical.sheets.iter().enumerate() {
        if !wb.sheets[order.slots[i]].threads.is_empty() || sh.notes_dirty {
            check_object_protection(&physical, i)?;
        }
    }
    for p in physical.pivots.iter().filter(|_| !keep_external) {
        check_object_protection(&physical, p.target_sheet)?;
    }
    let styles = StyleEquiv::new(&base.styles, &original.styles);
    let mut diffs =
        base.sheets
            .iter()
            .zip(&original.sheets)
            .map(|(a, b)| {
                let def = layout.sheet_by_name.get(&b.name).and_then(|&i| {
                    worksheet_default_row_px(&data, layout.substreams[i].range.start)
                });
                diff_sheet_incremental_with_equiv(&base, &original, a, b, def, &styles)
            })
            .collect::<Result<Vec<_>>>()?;
    let mut projected = if diffs.iter().any(|d| !d.is_empty()) {
        let (out, proj, _) = build_phase2(&data, &layout, &base, &original, &diffs, false)?;
        data = out.bytes;
        proj
    } else {
        vec![HashMap::new(); order.original]
    };
    if physical.sheets.len() > order.original {
        let (out, added) = crate::biff8_added_sheets::append(&data, &physical, order.original)?;
        data = out;
        projected.extend(added.into_iter().skip(order.original));
    }
    if patch_notes {
        data = crate::biff8_note_add::patch(&data, &base, &physical)?;
    }
    order.remap(&mut data)?;
    drop(original);
    drop(base);
    let mut layout = WorkbookLayout::parse(&data)?;
    super::meta::apply_fixed_view_visibility_to_stream(&mut data, &layout, None, wb)?;
    let result_edits = crate::biff8_results::plan(&data, &layout, wb)?;
    let results_relocated = result_edits.changes_length();
    data = crate::biff8_results::apply(data, &layout, result_edits)?;
    if results_relocated {
        layout = WorkbookLayout::parse(&data)?;
    }
    let (data, final_layout, expected) = if keep_external {
        (data, layout, None)
    } else {
        pivot_storage::store(&mut cf, data, layout, wb, catalog.as_ref())?
    };
    final_layout.ensure_relocatable()?;
    ensure!(
        final_layout
            .bof_sheet_names
            .iter()
            .eq(wb.sheets.iter().map(|s| &s.name)),
        "保存后的工作表顺序不一致"
    );
    replace_workbook_stream_in_cf(&mut cf, part, &data)?;
    sync_wps_etextdata_xfs_in_cf(&mut cf, &data, old_xfs, final_layout.xf_locked.len())?;
    order.sync_paper(&mut cf, final_layout.xf_locked.len())?;
    cf.flush()?;
    let bytes = cf.into_inner().into_inner();
    let mut verify = cfb::CompoundFile::open(Cursor::new(&bytes))?;
    check_relocatable_cfb(
        &mut verify,
        Some(final_layout.xf_locked.len()),
        Some(wb.sheets.len()),
        Some(&data),
    )?;
    ensure!(
        Catalog::read(&mut verify, &data)? == expected,
        "透视表和批注记录回读不一致"
    );
    drop(verify);
    let digest = write_staged_bytes_and_digest(staged, &bytes)?;
    // Restore logical order for the cell-by-cell and note comparisons.
    diffs.resize_with(wb.sheets.len(), Default::default);
    projected.resize_with(wb.sheets.len(), Default::default);
    let mut ordered = physical;
    let mut logical_diffs = vec![SheetIncrementalDiff::default(); wb.sheets.len()];
    let mut logical_styles = vec![HashMap::new(); wb.sheets.len()];
    let physical_sheets = std::mem::take(&mut ordered.sheets);
    ordered.sheets = wb.sheets.clone();
    for (i, sh) in physical_sheets.into_iter().enumerate() {
        if i >= order.original {
            diffs[i].added_sheet = true;
            for (row, px) in sh.rows.custom_pairs() {
                diffs[i].rows.entry(row).or_default().height_px = Some(Some(px));
            }
            for (col, px) in sh.cols.custom_pairs() {
                diffs[i].cols.entry(col).or_default().width_px = Some(Some(px));
            }
        }
        let j = order.slots[i];
        ordered.sheets[j] = sh;
        logical_diffs[j] = std::mem::take(&mut diffs[i]);
        logical_styles[j] = std::mem::take(&mut projected[i]);
    }
    verify_incremental_roundtrip(
        staged,
        &data,
        &ordered,
        &logical_diffs,
        &logical_styles,
        true,
        64 * 1024 * 1024,
        structural || columns.is_some(),
        Some((&bytes, digest)),
        false,
    )
}
