#[path = "xlsb_format.rs"]
mod format;
#[path = "xlsb_native.rs"]
pub(super) mod native;
use super::*;
use calamine::Xlsb;

fn read_sheet_formulas_sparse<RS: std::io::Read + std::io::Seek>(
    book: &mut Xlsb<RS>,
    name: &str,
) -> std::result::Result<Vec<(u32, u32, String)>, calamine::XlsbError> {
    let mut cells_reader = book.worksheet_cells_reader(name)?;
    let mut out = Vec::new();
    while let Some(cell) = cells_reader.next_formula()? {
        let f = cell.get_value();
        if !f.is_empty() {
            let (r, c) = cell.get_position();
            out.push((r, c, f.clone()));
        }
    }
    Ok(out)
}

fn load_one_sheet<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    smeta: &format::XlsbSheetMeta,
    styles: &format::XlsbStyles,
    sst: &format::XlsbSst,
    palette: &[[u8; 3]],
    control: Option<&LoadControl>,
) -> Result<(Sheet, bool)> {
    if control.is_some_and(LoadControl::is_cancelled) {
        anyhow::bail!(LOAD_CANCELLED_ERR);
    }
    let mut sh = Sheet::new_blank(smeta.name.clone());
    sh.loading = true;
    let (has_formulas, raw_links) = {
        let entry = zip.by_name(&smeta.part).with_context(|| {
            format!("缺少 XLSB 工作表部件 {}", smeta.part)
        })?;
        format::load_sheet_from_stream(entry, &mut sh, styles, sst, palette)?
    };
    if !raw_links.is_empty() {
        let rels = if raw_links.iter().any(|l| l.rid.is_some()) {
            crate::hyperlinks::read_rels_from_zip(zip, &smeta.part)
        } else {
            std::collections::HashMap::new()
        };
        sh.hyperlinks = crate::hyperlinks::resolve_links(raw_links, rels).into();
    }
    sh.loading = false;
    sh.edited = false;
    sh.hidden = smeta.hidden;
    sh.very_hidden = smeta.very_hidden;
    Ok((sh, has_formulas))
}

pub(super) fn load_xlsb(
    path: &Path,
    has_vba: bool,
    control: Option<&LoadControl>,
) -> Result<(Workbook, LoadDiag)> {
    if control.is_some_and(LoadControl::is_cancelled) {
        anyhow::bail!(LOAD_CANCELLED_ERR);
    }
    let (bytes, source_digest) = native::read_and_digest(path)?;
    load_xlsb_from_bytes(path, &bytes, source_digest, has_vba, control)
}

pub(super) fn load_xlsb_from_bytes(
    path: &Path,
    bytes: &[u8],
    source_digest: [u8; 32],
    has_vba: bool,
    control: Option<&LoadControl>,
) -> Result<(Workbook, LoadDiag)> {
    if control.is_some_and(LoadControl::is_cancelled) {
        anyhow::bail!(LOAD_CANCELLED_ERR);
    }
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let meta = format::read_book_meta(&mut zip)?;
    anyhow::ensure!(!meta.sheets.is_empty(), "XLSB 文件没有可导入的工作表");

    let mut wb = Workbook::new_blank();
    wb.path = Some(path.to_owned());
    wb.date_system = if meta.is_1904 {
        DateSystem::D1904
    } else {
        DateSystem::D1900
    };
    wb.has_vba = has_vba;
    wb.precision_as_displayed = meta.precision_as_displayed;
    wb.compatibility_version = meta.compatibility_version;
    wb.active_sheet = meta.active_sheet;
    wb.sheets.clear();

    let theme_palette = format::theme_palette_with_part(&mut zip, meta.theme_part.as_deref());
    let styles = format::read_styles_with_palette(
        &mut zip,
        meta.style_part.as_deref(),
        &theme_palette,
        &mut wb,
    )?;
    let sst = format::read_shared_strings(&mut zip, meta.sst_part.as_deref(), false, &styles.fonts)?;

    let sheet_count = meta.sheets.len();
    let mut sheet_has_formulas = Vec::with_capacity(sheet_count);
    let helpers = if sheet_count > 1 {
        Some(crate::parallel_budget::reserve_helpers(
            (sheet_count - 1).min(8),
        ))
    } else {
        None
    };
    let helper_count = helpers.as_ref().map_or(0, |h| h.count);

    if helper_count == 0 {
        for smeta in &meta.sheets {
            let (sh, has_formulas) =
                load_one_sheet(&mut zip, smeta, &styles, &sst, &theme_palette, control)?;
            wb.sheets.push(sh);
            sheet_has_formulas.push(has_formulas);
        }
    } else {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        drop(zip);
        let next_idx = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let slots: Vec<Mutex<Option<Result<(Sheet, bool)>>>> =
            (0..sheet_count).map(|_| Mutex::new(None)).collect();
        let meta_sheets = &meta.sheets;
        let styles_ref = &styles;
        let sst_ref = &sst;
        let palette_ref = &theme_palette;
        let slots_ref = &slots;
        let next_ref = &next_idx;
        let stop_ref = &stop;

        let worker = || {
            let mut local_zip = match zip::ZipArchive::new(std::io::Cursor::new(bytes)) {
                Ok(z) => z,
                Err(err) => {
                    stop_ref.store(true, Ordering::Relaxed);
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    if let Some(slot) = slots_ref.get(idx) {
                        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Err(err.into()));
                    }
                    return;
                }
            };
            loop {
                if stop_ref.load(Ordering::Relaxed)
                    || control.is_some_and(LoadControl::is_cancelled)
                {
                    break;
                }
                let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                if idx >= meta_sheets.len() {
                    break;
                }
                let res = load_one_sheet(
                    &mut local_zip,
                    &meta_sheets[idx],
                    styles_ref,
                    sst_ref,
                    palette_ref,
                    control,
                );
                if res.is_err() {
                    stop_ref.store(true, Ordering::Relaxed);
                }
                *slots_ref[idx].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
            }
        };

        std::thread::scope(|scope| {
            for _ in 0..helper_count {
                scope.spawn(worker);
            }
            worker();
        });
        drop(helpers);

        for slot in slots {
            let item = slot.into_inner().unwrap_or_else(|e| e.into_inner());
            match item {
                Some(Ok((sh, has_formulas))) => {
                    wb.sheets.push(sh);
                    sheet_has_formulas.push(has_formulas);
                }
                Some(Err(err)) => return Err(err),
                None => {
                    if control.is_some_and(LoadControl::is_cancelled) {
                        anyhow::bail!(LOAD_CANCELLED_ERR);
                    }
                    anyhow::bail!("XLSB 工作表并行加载未完成");
                }
            }
        }
    }

    let mut diag = LoadDiag::default();
    if sheet_has_formulas.iter().any(|&has| has) {
        if control.is_some_and(LoadControl::is_cancelled) {
            anyhow::bail!(LOAD_CANCELLED_ERR);
        }
        match calamine::open_workbook_from_rs::<Xlsb<_>, _>(std::io::Cursor::new(bytes)) {
            Ok(mut book) => {
                for (sh, (smeta, &has_formulas)) in wb
                    .sheets
                    .iter_mut()
                    .zip(meta.sheets.iter().zip(&sheet_has_formulas))
                {
                    if !has_formulas {
                        continue;
                    }
                    if control.is_some_and(LoadControl::is_cancelled) {
                        anyhow::bail!(LOAD_CANCELLED_ERR);
                    }
                    match read_sheet_formulas_sparse(&mut book, &sh.name) {
                        Ok(formulas) => {
                            sh.loading = true;
                            for (r, c, f) in formulas {
                                let mut cell = sh
                                    .get(r, c)
                                    .map(|c| c.into_owned())
                                    .unwrap_or_default();
                                let converted = format!("={}", f.trim_start_matches('='));
                                cell.formula = Some(crate::formula_from_ooxml(&converted).into());
                                sh.set(r, c, cell);
                            }
                            sh.loading = false;
                            sh.edited = false;
                        }
                        Err(e) => diag.push(
                            Some(&sh.name),
                            &smeta.part,
                            "全部公式",
                            format!("{e:#}"),
                            true,
                        ),
                    }
                }
            }
            Err(e) => {
                for (sh, (smeta, &has_formulas)) in wb
                    .sheets
                    .iter()
                    .zip(meta.sheets.iter().zip(&sheet_has_formulas))
                {
                    if has_formulas {
                        diag.push(
                            Some(&sh.name),
                            &smeta.part,
                            "全部公式",
                            format!("{e:#}"),
                            true,
                        );
                    }
                }
            }
        }
    }

    wb.xlsb_source = Some(source_digest);
    diag.push(None, "xl/workbook.bin", "XLSB 兼容导入", "已导入单元格、可解析的公式、常用样式、合并区域、行列尺寸和工作表可见性。可原位保存符合条件的原有数值、布尔值与纯文本编辑。其他改动请另存 XLSX，复杂填充、对象和保护设置可能不能完整转换。".into(), true);
    wb.load_incomplete = true;
    let diag_clean = diag
        .problems
        .iter()
        .all(|p| p.what == "XLSB 兼容导入" || p.what == "单元格样式");
    wb.xlsb_baseline = Some(crate::model::XlsbBaseline::capture(
        &wb,
        source_digest,
        diag_clean,
    ));
    Ok((wb, diag))
}

/// Emit the standard BIFF8 compatibility diagnostic from pre-collected missing feature labels.
pub(super) fn apply_biff_missing_features(missing: &[&'static str], diag: &mut LoadDiag) {
    if !missing.is_empty() {
        diag.push(
            None,
            "Workbook",
            "BIFF8 兼容导入",
            format!(
                "原文件包含{}，原生写入器无法完整重建这些记录。请另存副本。",
                missing.join("、")
            ),
            true,
        );
    }
}

/// BIFF records that the native XLS writer cannot reproduce from the grid.
/// Check the actual record headers so loss is still detected when the reader
/// never instantiated the object in the workbook model.
pub(super) fn diagnose_biff(stream: &[u8], diag: &mut LoadDiag) {
    let mut missing = std::collections::BTreeSet::new();
    let mut at = 0;
    while let Some(header) = stream.get(at..at + 4) {
        let id = u16::from_le_bytes([header[0], header[1]]);
        let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
        at += 4;
        if at + len > stream.len() {
            break;
        }
        if let Some(item) = crate::xls_read::biff_unmodeled_feature(id, &stream[at..at + len]) {
            missing.insert(item);
        }
        at += len;
    }
    let list: Vec<&'static str> = missing.into_iter().collect();
    apply_biff_missing_features(&list, diag);
}

/// Protection records in Globals use the same IDs as worksheet records and end at the first EOF.
pub(super) fn read_access(stream: &[u8], wb: &mut Workbook) {
    let mut protection = crate::protection::WorkbookProtection {
        lock_structure: false,
        ..Default::default()
    };
    let mut at = 0;
    while let Some(header) = stream.get(at..at + 4) {
        let id = u16::from_le_bytes([header[0], header[1]]);
        let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
        at += 4;
        let Some(body) = stream.get(at..at + len) else {
            break;
        };
        at += len;
        if id == 0xa {
            break;
        }
        let Some(first) = body.first_chunk::<2>().copied().map(u16::from_le_bytes) else {
            continue;
        };
        match id {
            0x12 => protection.lock_structure = first != 0,
            0x19 => protection.lock_windows = first != 0,
            0x13 => protection.legacy = (first != 0).then_some(first),
            0x5b if body.len() >= 6 => {
                let reservation = u16::from_le_bytes([body[2], body[3]]);
                let count = usize::from(u16::from_le_bytes([body[4], body[5]]));
                let user = if count == 0 {
                    String::new()
                } else if body.get(6).is_some_and(|v| v & 1 != 0) {
                    String::from_utf16_lossy(
                        &body
                            .get(7..7 + 2 * count)
                            .unwrap_or_default()
                            .chunks_exact(2)
                            .map(|u| u16::from_le_bytes([u[0], u[1]]))
                            .collect::<Vec<_>>(),
                    )
                } else {
                    body.get(7..7 + count)
                        .unwrap_or_default()
                        .iter()
                        .map(|&c| char::from(c))
                        .collect()
                };
                wb.file_sharing = Some(crate::file_sharing::FileSharing::new(
                    first != 0,
                    user,
                    (reservation != 0).then_some(reservation),
                ));
            }
            _ => {}
        }
    }
    wb.protection =
        (protection.lock_structure || protection.lock_windows || protection.has_password())
            .then_some(protection);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn push_biff12_record(out: &mut Vec<u8>, id: u16, body: &[u8]) {
        if id < 128 {
            out.push(id as u8);
        } else {
            out.push((id as u8 & 127) | 128);
            out.push((id >> 7) as u8);
        }
        let mut n = body.len();
        loop {
            let low = (n & 127) as u8;
            n >>= 7;
            if n == 0 {
                out.push(low);
                break;
            }
            out.push(low | 128);
        }
        out.extend_from_slice(body);
    }

    fn push_wide(out: &mut Vec<u8>, s: &str) {
        let units: Vec<u16> = s.encode_utf16().collect();
        out.extend_from_slice(&(units.len() as u32).to_le_bytes());
        for u in units {
            out.extend_from_slice(&u.to_le_bytes());
        }
    }

    fn push_row_hdr(out: &mut Vec<u8>, row: u32, hidden: bool, height_pt: Option<f32>) {
        let mut body = vec![0u8; 13];
        body[0..4].copy_from_slice(&row.to_le_bytes());
        if let Some(pt) = height_pt {
            body[8..10].copy_from_slice(&((pt * 20.0).round() as u16).to_le_bytes());
            body[11] |= 0x20;
        }
        if hidden {
            body[11] |= 0x10;
        }
        push_biff12_record(out, 0x0000, &body);
    }

    fn push_rk_cell(out: &mut Vec<u8>, col: u32, style_ref: u32, rk_val: u32) {
        let mut body = Vec::with_capacity(12);
        body.extend_from_slice(&col.to_le_bytes());
        body.extend_from_slice(&style_ref.to_le_bytes());
        body.extend_from_slice(&rk_val.to_le_bytes());
        push_biff12_record(out, 0x0002, &body);
    }

    #[test]
    fn xlsb_sparse_streaming_loader_multi_sheet_zero_formula_and_formula_parity() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/real.xlsb");
        let dir = tempfile::tempdir().unwrap();
        let multi_path = dir.path().join("multi_sparse.xlsb");

        // Build sheet2: 0-formula sheet with extreme sparse coordinates (0,0) and (500_000, 10_000)
        // which would OOM a dense matrix reader (5e9 cells) but loads sparsely in milliseconds.
        let mut sheet2 = Vec::new();
        push_biff12_record(&mut sheet2, 0x0081, &[]); // BrtBeginSheet
        push_biff12_record(&mut sheet2, 0x0091, &[]); // BrtBeginSheetData
        push_row_hdr(&mut sheet2, 0, false, None);
        push_rk_cell(&mut sheet2, 0, 0, native::rk(123.0).unwrap());
        push_row_hdr(&mut sheet2, 500_000, false, None);
        push_rk_cell(&mut sheet2, 10_000, 0, native::rk(45.25).unwrap());
        push_biff12_record(&mut sheet2, 0x0092, &[]); // BrtEndSheetData
        push_biff12_record(&mut sheet2, 0x0082, &[]); // BrtEndSheet

        // Build sheet3: 0-formula sheet exercising RK (int/div100/float), Real, Bool, Error,
        // inline string, SST, hidden row/col, row height, col width, merge, and very_hidden state.
        let mut sheet3 = Vec::new();
        push_biff12_record(&mut sheet3, 0x0081, &[]);
        // BrtColInfo: col 2..=3 width=15.0 hidden=true
        let mut col_info = vec![0u8; 18];
        col_info[0..4].copy_from_slice(&2u32.to_le_bytes());
        col_info[4..8].copy_from_slice(&3u32.to_le_bytes());
        col_info[8..12].copy_from_slice(&(15u32 * 256).to_le_bytes());
        col_info[16] = 1; // hidden
        push_biff12_record(&mut sheet3, 0x003c, &col_info);
        push_biff12_record(&mut sheet3, 0x0091, &[]);
        push_row_hdr(&mut sheet3, 1, true, Some(24.0));
        // (1,0): RK float-100 = 1.5
        push_rk_cell(&mut sheet3, 0, 0, native::rk(1.5).unwrap());
        // (1,1): Real f64
        let mut real_cell = Vec::with_capacity(16);
        real_cell.extend_from_slice(&1u32.to_le_bytes());
        real_cell.extend_from_slice(&0u32.to_le_bytes());
        real_cell.extend_from_slice(&3.14159265f64.to_le_bytes());
        push_biff12_record(&mut sheet3, 0x0005, &real_cell);
        // (1,2): Bool true
        let mut bool_cell = Vec::with_capacity(9);
        bool_cell.extend_from_slice(&2u32.to_le_bytes());
        bool_cell.extend_from_slice(&0u32.to_le_bytes());
        bool_cell.push(1);
        push_biff12_record(&mut sheet3, 0x0004, &bool_cell);
        // (1,3): Error #DIV/0! (0x07)
        let mut err_cell = Vec::with_capacity(9);
        err_cell.extend_from_slice(&3u32.to_le_bytes());
        err_cell.extend_from_slice(&0u32.to_le_bytes());
        err_cell.push(0x07);
        push_biff12_record(&mut sheet3, 0x0003, &err_cell);
        // (1,4): Inline string
        let mut str_cell = Vec::new();
        str_cell.extend_from_slice(&4u32.to_le_bytes());
        str_cell.extend_from_slice(&0u32.to_le_bytes());
        push_wide(&mut str_cell, "内联文本");
        push_biff12_record(&mut sheet3, 0x0006, &str_cell);
        // (1,5): SST index 0
        let mut sst_cell = Vec::with_capacity(12);
        sst_cell.extend_from_slice(&5u32.to_le_bytes());
        sst_cell.extend_from_slice(&0u32.to_le_bytes());
        sst_cell.extend_from_slice(&0u32.to_le_bytes());
        push_biff12_record(&mut sheet3, 0x0007, &sst_cell);
        // (1,6): BrtCellRString (0x003e) inline rich string with style_ref=1 and flags=1 + 1 dummy run
        let mut rstr_cell = Vec::new();
        rstr_cell.extend_from_slice(&6u32.to_le_bytes());
        rstr_cell.extend_from_slice(&1u32.to_le_bytes());
        rstr_cell.push(0x01); // fRichStr
        push_wide(&mut rstr_cell, "内联富文本");
        rstr_cell.extend_from_slice(&1u32.to_le_bytes()); // cRun = 1
        rstr_cell.extend_from_slice(&[0u8; 8]); // 1 StrRun (ich + ifnt)
        push_biff12_record(&mut sheet3, 0x003e, &rstr_cell);
        push_biff12_record(&mut sheet3, 0x0092, &[]);
        // BrtMergeCell: (1,0)..=(2,1)
        let mut merge = Vec::with_capacity(16);
        merge.extend_from_slice(&1u32.to_le_bytes());
        merge.extend_from_slice(&2u32.to_le_bytes());
        merge.extend_from_slice(&0u32.to_le_bytes());
        merge.extend_from_slice(&1u32.to_le_bytes());
        push_biff12_record(&mut sheet3, 0x00b0, &merge);
        push_biff12_record(&mut sheet3, 0x0082, &[]);

        // Clone real.xlsb and inject sheet2/sheet3 into workbook.bin.rels + workbook.bin
        let mut src_zip = zip::ZipArchive::new(std::fs::File::open(&fixture).unwrap()).unwrap();
        let mut rels = String::new();
        src_zip
            .by_name("xl/_rels/workbook.bin.rels")
            .unwrap()
            .read_to_string(&mut rels)
            .unwrap();
        let extra_rels = concat!(
            r#"<Relationship Id="rId98" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.bin"/>"#,
            r#"<Relationship Id="rId99" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet3.bin"/>"#,
        );
        let new_rels = rels.replace("</Relationships>", &format!("{extra_rels}</Relationships>"));

        let mut wb_bin = Vec::new();
        src_zip
            .by_name("xl/workbook.bin")
            .unwrap()
            .read_to_end(&mut wb_bin)
            .unwrap();
        // Insert two BrtBundleSh (0x009c) records right before BrtEndBundleShs (0x0090 = [0x90, 0x01, 0x00]).
        let end_shs_pos = wb_bin
            .windows(3)
            .position(|w| w == [0x90, 0x01, 0x00])
            .expect("BrtEndBundleShs in real.xlsb");
        let mut extra_shs = Vec::new();
        for (state, tab_id, rid, name) in [
            (0u32, 2u32, "rId98", "SparseZeroFormula"),
            (2u32, 3u32, "rId99", "TypedVeryHidden"),
        ] {
            let mut b = Vec::new();
            b.extend_from_slice(&state.to_le_bytes());
            b.extend_from_slice(&tab_id.to_le_bytes());
            push_wide(&mut b, rid);
            push_wide(&mut b, name);
            push_biff12_record(&mut extra_shs, 0x009c, &b);
        }
        wb_bin.splice(end_shs_pos..end_shs_pos, extra_shs);

        let mut out_zip = zip::ZipWriter::new(std::fs::File::create(&multi_path).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for i in 0..src_zip.len() {
            let f = src_zip.by_index(i).unwrap();
            let fname = f.name().unwrap().into_owned();
            match fname.as_str() {
                "xl/_rels/workbook.bin.rels" => {
                    out_zip.start_file(&fname, f.options()).unwrap();
                    out_zip.write_all(new_rels.as_bytes()).unwrap();
                }
                "xl/workbook.bin" => {
                    out_zip.start_file(&fname, f.options()).unwrap();
                    out_zip.write_all(&wb_bin).unwrap();
                }
                _ => out_zip.raw_copy_file(f).unwrap(),
            }
        }
        out_zip.start_file("xl/worksheets/sheet2.bin", opts).unwrap();
        out_zip.write_all(&sheet2).unwrap();
        out_zip.start_file("xl/worksheets/sheet3.bin", opts).unwrap();
        out_zip.write_all(&sheet3).unwrap();
        out_zip.finish().unwrap();

        let (orig, _) = load_xlsb(&fixture, false, None).unwrap();
        let (wb, diag) = load_xlsb(&multi_path, false, None).unwrap();
        assert!(
            diag.problems.iter().all(|p| p.what == "XLSB 兼容导入"),
            "unexpected diagnostics: {:?}",
            diag.problems
        );
        assert_eq!(wb.sheets.len(), 3);
        assert!(wb.xlsb_baseline.is_some());
        assert_eq!(
            wb.xlsb_baseline.as_ref().unwrap().digest,
            wb.xlsb_source.unwrap()
        );

        // Sheet 0 matches real.xlsb values, formulas, merges, and styles.
        assert_eq!(wb.sheets[0].name, orig.sheets[0].name);
        assert_eq!(wb.sheets[0].len(), orig.sheets[0].len());
        for (pos, cell) in orig.sheets[0].iter() {
            assert_eq!(
                wb.sheets[0].get(pos.row, pos.col).as_deref(),
                Some(&*cell),
                "sheet0 mismatch at ({}, {})",
                pos.row,
                pos.col
            );
        }
        assert_eq!(wb.sheets[0].merges.as_slice(), orig.sheets[0].merges.as_slice());

        // Sheet 1: sparse far-corner sheet loaded with 0 formulas and exact 2 cells.
        let s1 = &wb.sheets[1];
        assert_eq!(s1.name, "SparseZeroFormula");
        assert!(!s1.hidden && !s1.very_hidden);
        assert_eq!(s1.len(), 2);
        assert_eq!(s1.value(0, 0), Value::Number(123.0));
        assert_eq!(s1.value(500_000, 10_000), Value::Number(45.25));

        // Sheet 2: typed cells (including 0x003e BrtCellRString), geometry, merge, and very_hidden flag.
        let s2 = &wb.sheets[2];
        assert_eq!(s2.name, "TypedVeryHidden");
        assert!(s2.hidden && s2.very_hidden);
        assert_eq!(s2.len(), 7);
        assert_eq!(s2.value(1, 0), Value::Number(1.5));
        assert_eq!(s2.value(1, 1), Value::Number(3.14159265));
        assert_eq!(s2.value(1, 2), Value::Bool(true));
        assert_eq!(s2.value(1, 3), Value::Error(crate::formula::ErrKind::Div0));
        assert_eq!(s2.value(1, 4), Value::Text("内联文本".into()));
        assert!(matches!(s2.value(1, 5), Value::Text(_)));
        assert_eq!(s2.value(1, 6), Value::Text("内联富文本".into()));
        assert_ne!(s2.style_of(1, 6), 0);
        assert!(s2.hidden_rows_user.contains(&1));
        assert!(s2.hidden_cols.contains(&2) && s2.hidden_cols.contains(&3));
        assert_eq!(s2.merges.as_slice(), &[(1, 0, 2, 1)]);
        // Baseline CoW shares cell versions immediately after load.
        let base = wb.xlsb_baseline.as_ref().unwrap();
        assert_eq!(base.sheets[1].cell_version(), s1.cell_version());

        // Native save editing a numeric cell on sheet3 (which contains an untouched 0x003e cell)
        // must pass verify_staged_patches without miscounting or rejecting BrtCellRString.
        let mut wb_edit = wb.clone();
        wb_edit.sheets[2].set(
            1,
            0,
            Cell {
                value: Value::Number(9.75),
                formula: None,
            },
        );
        let staged_rstr = dir.path().join("staged_rstr.xlsb");
        native::stage(&multi_path, &staged_rstr, &wb_edit)
            .expect("native save on sheet containing BrtCellRString must succeed");
        let (reloaded_rstr, _) = load_xlsb(&staged_rstr, false, None).unwrap();
        assert_eq!(reloaded_rstr.sheets[2].value(1, 0), Value::Number(9.75));
        assert_eq!(
            reloaded_rstr.sheets[2].value(1, 6),
            Value::Text("内联富文本".into())
        );
    }
}
