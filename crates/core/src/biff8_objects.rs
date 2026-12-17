//! Compose native BIFF8 sheet, report and comment changes on a private copy.
//! Existing grid edits still pass the normal incremental diff and protection
//! checks. Validate the whole final package before returning a save receipt.
use super::pivot_storage::{self, Catalog};
use super::sheet_order::SheetOrder;
use super::*;

pub(in crate::xlsx) fn has_reports(wb: &Workbook) -> bool {
    !wb.pivots.is_empty() || wb.sheets.iter().any(|s| !s.threads.is_empty())
}

pub(in crate::xlsx) fn patch_source<'a>(wb: &'a Workbook, path: &Path) -> Option<&'a Path> {
    let source = wb.path.as_deref()?;
    wb.biff8_source?;
    if is_original(wb, path)
        || (path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("xls"))
            && (has_reports(wb) || wb.sheets.iter().any(|s| s.notes_dirty || s.threads_dirty))
            && wb.encryption.is_none()
            && wb.source_encryption.is_none()
            && !wb.has_vba
            && wb.file_sharing.is_none())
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
fn index_fresh_grid(data: Vec<u8>) -> Result<Vec<u8>> {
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
    let staged = crate::biff8_added_sheets::relocate(&data, &layout, edits)?;
    drop(data);
    let layout = WorkbookLayout::parse(&staged)?;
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
    layout.relocate(&staged, &sst, &rewrites, RelocOptions::default())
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
    crate::xls_write::write_atomic_payload(staged, &projected)?;
    if let Some(props) = wb
        .office_source
        .as_ref()
        .and_then(|s| s.native_properties.as_ref())
    {
        props.restore(staged)?;
    }
    let bytes = std::fs::read(staged)?;
    let (part, data, _) = workbook_stream_from_bytes(&bytes)?;
    let mut cf = cfb::CompoundFile::open(Cursor::new(bytes))?;
    let data = index_fresh_grid(data)?;
    let (data, expected) = pivot_storage::store(&mut cf, data, wb, None)?;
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
    }
    Ok(())
}

pub(super) fn needs_extension(
    wb: &Workbook,
    layout: &WorkbookLayout,
    base: Option<&Workbook>,
) -> bool {
    wb.sheets.len() > layout.sheet_by_name.len()
        || !wb.pivots.is_empty()
        || wb.sheets.iter().any(|s| !s.threads.is_empty())
        || (wb.biff8_row_ops.is_empty()
            && base.is_some_and(|base| {
                base.sheets.iter().zip(&wb.sheets).any(|(a, b)| {
                    a.notes != b.notes
                        && (a.notes.len() != b.notes.len()
                            || b.notes
                                .iter()
                                .any(|(k, n)| a.notes.get(k).is_none_or(|o| o.author != n.author)))
                })
            }))
}

fn sync_paper<F: Read + Seek + Write>(
    cf: &mut cfb::CompoundFile<F>,
    order: &SheetOrder,
) -> Result<()> {
    if order.original == order.slots.len() || !cf.is_stream("/ETExtData") {
        return Ok(());
    }
    let mut stream = cf.open_stream("/ETExtData")?;
    let data = crate::biff8_cfb::read_bounded_stream(
        &mut stream,
        crate::biff8_cfb::MAX_ETEXTDATA_BYTES,
        "ETExtData",
    )?;
    let info = crate::biff8_cfb::validate_wps_etextdata(&data, None, Some(order.original))?;
    let mut out = Vec::new();
    let mut p = 0;
    let mut papers = vec![Vec::new(); order.slots.len()];
    while p < data.len() {
        let start = p;
        let (tag, r) = record(&data, &mut p)?;
        if tag == 0xff7 {
            let i = usize::from(word(&data[r], 0)?);
            papers[order.slots[i]] = data[start..p].to_vec();
            if i + 1 == info.sheet_count {
                let default = papers[order.slots[0]].clone();
                for (n, paper) in papers.iter_mut().enumerate() {
                    if paper.is_empty() {
                        paper.clone_from(&default);
                    }
                    paper[4..6].copy_from_slice(&u16::try_from(n)?.to_le_bytes());
                    out.extend_from_slice(paper);
                }
            }
        } else if tag == 0xff6 {
            let mut entry = data[start..p].to_vec();
            let i = usize::from(word(&data[r], 0)?);
            entry[4..6].copy_from_slice(&u16::try_from(order.slots[i])?.to_le_bytes());
            out.extend_from_slice(&entry);
        } else {
            out.extend_from_slice(&data[start..p]);
        }
    }
    crate::biff8_cfb::validate_wps_etextdata(&out, None, Some(order.slots.len()))?;
    stream.rewind()?;
    stream.write_all(&out)?;
    stream.flush()?;
    Ok(())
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
) -> Result<([u8; 32], u64)> {
    layout.ensure_relocatable()?;
    let old_xfs = layout.xf_locked.len();
    check_relocatable_cfb_source(
        staged,
        raw.as_deref(),
        Some(old_xfs),
        Some(layout.substreams.len()),
    )?;
    ensure!(
        wb.biff8_row_ops.is_empty(),
        "同时增删整行和编辑透视表或批注时，请另存为 .xlsx"
    );
    let order = SheetOrder::plan(wb, &base)?;
    let mut physical = order.physical_copy(wb)?;
    pivot_storage::project_notes(&mut physical)?;
    let mut original = physical.clone();
    original.sheets.truncate(order.original);
    original.pivots.clear();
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
    if let Some(previous) = &catalog {
        for i in previous.affected_sheets() {
            check_object_protection(&base, i)?;
        }
        data = previous.remove_views(data, &layout, &base)?;
        layout = WorkbookLayout::parse(&data)?;
    }
    for p in &physical.pivots {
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
        let (out, proj) = build_phase2(&data, &layout, &base, &original, &diffs, false)?;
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
    let mut cf = cfb::CompoundFile::open(Cursor::new(match raw {
        Some(b) => b,
        None => std::fs::read(staged)?,
    }))?;
    let (data, expected) = pivot_storage::store(&mut cf, data, wb, catalog.as_ref())?;
    let final_layout = WorkbookLayout::parse(&data)?;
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
    sync_paper(&mut cf, &order)?;
    cf.flush()?;
    let bytes = cf.into_inner().into_inner();
    let mut verify = cfb::CompoundFile::open(Cursor::new(&bytes))?;
    check_relocatable_cfb(
        &mut verify,
        Some(final_layout.xf_locked.len()),
        Some(wb.sheets.len()),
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
        false,
        Some((&bytes, digest)),
        false,
    )
}
