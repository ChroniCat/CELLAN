//! Lossless edits to existing BIFF8 constants. Opaque streams never enter Office automation.
use super::{LoadDiag, binary::native::digest};
use crate::model::{Sheet, Value, Workbook};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    io::{Cursor, Read, Seek, SeekFrom, Write},
    ops::Range,
    path::Path,
};

pub(super) fn is_container(path: &Path) -> bool {
    matches!(crate::office_compat::format(path), Some(56 | 65521 | 65522))
        && crate::crypto::has_magic(path, &[0xD0, 0xCF, 0x11, 0xE0])
}

pub(super) fn is_original(wb: &Workbook, path: &Path) -> bool {
    wb.biff8_source.is_some() && wb.path.as_ref().is_some_and(|p| super::same_file(p, path))
}

pub(super) fn known_diagnostics(diag: &LoadDiag) -> bool {
    diag.problems.iter().all(|p| {
        !p.fatal
            || matches!(
                p.what.as_str(),
                "BIFF8 兼容导入" | "原生部件未完整建模" | "原生转换未完成"
            )
    })
}

pub(crate) fn ensure_unsigned<F: Read + Seek>(cf: &cfb::CompoundFile<F>) -> Result<()> {
    ensure!(
        !cf.exists("/_signatures") && !cf.exists("/_xmlsignatures"),
        "工作簿含整份文档数字签名，请打开原件并使用「保存并重新签名」选择本人的证书"
    );
    Ok(())
}

fn word(b: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        b.get(offset..offset + 2)
            .context("BIFF 字段截断")?
            .try_into()?,
    ))
}
fn dword(b: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        b.get(offset..offset + 4)
            .context("BIFF 字段截断")?
            .try_into()?,
    ))
}

fn record(bytes: &[u8], pos: &mut usize) -> Result<(u16, Range<usize>)> {
    let id = word(bytes, *pos)?;
    let len = usize::from(word(bytes, *pos + 2)?);
    let start = *pos + 4;
    *pos = start
        .checked_add(len)
        .filter(|p| *p <= bytes.len())
        .context("BIFF 记录截断")?;
    Ok((id, start..*pos))
}

fn workbook_stream_from_cf<F: Read + Seek>(
    mut cf: cfb::CompoundFile<F>,
) -> Result<(&'static str, Vec<u8>, bool)> {
    ensure_unsigned(&cf)?;
    ensure!(
        !cf.exists("/\u{6}DataSpaces") && !cf.exists("/EncryptedPackage"),
        "文件含访问控制或加密"
    );
    let has_vba = cf.is_storage("/_VBA_PROJECT_CUR");
    let part = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    let mut data = Vec::new();
    cf.open_stream(part)?.read_to_end(&mut data)?;
    ensure!(
        word(&data, 0)? == 0x0809 && word(&data, 4)? == 0x0600 && word(&data, 6)? == 5,
        "只支持 BIFF8 工作簿"
    );
    Ok((part, data, has_vba))
}

fn workbook_stream(path: &Path) -> Result<(&'static str, Vec<u8>, bool)> {
    if let Some(c) = crate::cfb::read_biff_container_file(path, false) {
        ensure!(
            !c.has_signatures,
            "工作簿含整份文档数字签名，请打开原件并使用「保存并重新签名」选择本人的证书"
        );
        ensure!(
            !c.has_data_spaces && !c.has_encrypted_package,
            "文件含访问控制或加密"
        );
        ensure!(
            word(&c.stream, 0)? == 0x0809
                && word(&c.stream, 4)? == 0x0600
                && word(&c.stream, 6)? == 5,
            "只支持 BIFF8 工作簿"
        );
        let part = if c.stream_name.eq_ignore_ascii_case("Workbook") {
            "/Workbook"
        } else {
            "/Book"
        };
        return Ok((part, c.stream, c.has_vba));
    }
    let file = std::fs::File::open(path)?;
    let reader = std::io::BufReader::with_capacity(64 * 1024, file);
    workbook_stream_from_cf(cfb::CompoundFile::open(reader)?)
}

fn workbook_stream_from_bytes(bytes: &[u8]) -> Result<(&'static str, Vec<u8>, bool)> {
    if let Some(c) = crate::cfb::parse_biff_container_bytes(bytes) {
        ensure!(
            !c.has_signatures,
            "工作簿含整份文档数字签名，请打开原件并使用「保存并重新签名」选择本人的证书"
        );
        ensure!(
            !c.has_data_spaces && !c.has_encrypted_package,
            "文件含访问控制或加密"
        );
        ensure!(
            word(&c.stream, 0)? == 0x0809
                && word(&c.stream, 4)? == 0x0600
                && word(&c.stream, 6)? == 5,
            "只支持 BIFF8 工作簿"
        );
        let part = if c.stream_name.eq_ignore_ascii_case("Workbook") {
            "/Workbook"
        } else {
            "/Book"
        };
        return Ok((part, c.stream, c.has_vba));
    }
    workbook_stream_from_cf(cfb::CompoundFile::open(Cursor::new(bytes))?)
}

fn load_biff_fast_for_stage(
    path: &Path,
    stream: &[u8],
    has_vba: bool,
) -> Result<Option<(Workbook, LoadDiag)>> {
    let res = crate::xls_read::load_biff_fast_stream(path, stream, has_vba, None)?;
    if !res.formulas_complete {
        return Ok(None);
    }
    let mut diag = LoadDiag::default();
    super::binary::apply_biff_missing_features(&res.missing_features, &mut diag);
    let mut wb = res.workbook;
    wb.load_incomplete = diag.has_fatal();
    Ok(Some((wb, diag)))
}

struct Layout {
    sheets: HashMap<String, usize>,
    strings: Option<Range<usize>>,
    recalc: Option<Range<usize>>,
}

/// Decode the BIFF8 8-bit form by zero-extending each code unit (not via a code page).
fn decode(bytes: &[u8], wide: bool) -> Result<String> {
    if wide {
        ensure!(bytes.len() % 2 == 0, "UTF-16 字符串不完整");
        Ok(String::from_utf16(
            &bytes
                .chunks_exact(2)
                .map(|v| u16::from_le_bytes([v[0], v[1]]))
                .collect::<Vec<_>>(),
        )?)
    } else {
        Ok(bytes.iter().map(|c| char::from(*c)).collect())
    }
}

fn globals(data: &[u8]) -> Result<Layout> {
    let mut layout = Layout {
        sheets: HashMap::new(),
        strings: None,
        recalc: None,
    };
    let mut offsets = HashSet::new();
    let mut p = 0;
    loop {
        let (id, r) = record(data, &mut p)?;
        let b = &data[r.clone()];
        match id {
            0x0a => break,
            0x002f | 0x0086 => bail!("文件含加密或写入保留设置"),
            0x0012 | 0x0013 | 0x0019 | 0x01af | 0x01bc if word(b, 0)? != 0 => {
                bail!("工作簿已受保护")
            }
            0x005b if b.len() < 6 || word(b, 0)? != 0 || word(b, 2)? != 0 => {
                bail!("文件设置了修改权限")
            }
            0x85 => {
                let offset = usize::try_from(dword(b, 0)?)?;
                ensure!(
                    offset < data.len() && offsets.insert(offset),
                    "工作表偏移错误"
                );
                if b.get(5) != Some(&0) {
                    continue;
                } // chart/macro substreams remain opaque
                let chars = usize::from(*b.get(6).context("表名不完整")?);
                let wide = *b.get(7).context("表名不完整")? & 1 != 0;
                let name = decode(
                    b.get(8..8 + chars * if wide { 2 } else { 1 })
                        .context("表名不完整")?,
                    wide,
                )?;
                ensure!(layout.sheets.insert(name, offset).is_none(), "表名重复");
            }
            0xfc => {
                ensure!(layout.strings.is_none(), "多个共享字符串表");
                layout.strings = Some(r);
            }
            0x01c1 if b.len() == 8 && word(b, 0)? == id => {
                layout.recalc = Some(r.start + 4..r.end);
            }
            _ => {}
        }
    }
    Ok(layout)
}

pub(crate) fn check_source(path: &Path) -> Result<()> {
    let (_, bytes, _) = workbook_stream(path)?;
    ensure!(
        !globals(&bytes)?.sheets.is_empty(),
        "BIFF8 原包没有普通工作表"
    );
    Ok(())
}

/// Fast-path source check reusing already-preflighted container/stream bytes
/// (avoids re-opening the `.xls` container from disk with unbuffered 512B syscalls).
pub(crate) fn check_source_bytes(raw: Option<&[u8]>, stream: &[u8], path: &Path) -> Result<()> {
    if let Some(raw_bytes) = raw {
        if let Ok(cf) = cfb::CompoundFile::open(Cursor::new(raw_bytes)) {
            ensure_unsigned(&cf)?;
            ensure!(
                !cf.exists("/\u{6}DataSpaces") && !cf.exists("/EncryptedPackage"),
                "文件含访问控制或加密"
            );
            ensure!(
                word(stream, 0)? == 0x0809
                    && word(stream, 4)? == 0x0600
                    && word(stream, 6)? == 5,
                "只支持 BIFF8 工作簿"
            );
            ensure!(
                !globals(stream)?.sheets.is_empty(),
                "BIFF8 原包没有普通工作表"
            );
            return Ok(());
        }
        let (_, bytes, _) = workbook_stream_from_bytes(raw_bytes)?;
        ensure!(
            !globals(&bytes)?.sheets.is_empty(),
            "BIFF8 原包没有普通工作表"
        );
        return Ok(());
    }
    check_source(path)
}

struct SharedText {
    value: String,
    bytes: Range<usize>,
    wide: bool,
    // A blank phonetic settings record is common in ordinary Excel input.
    // Reusing such a string is safe; changing its text in place is unnecessary.
    simple: bool,
}

/// Keep stable offsets even when a complete rich or phonetic string precedes a
/// plain entry. Continuation records may split any field; leave those untouched.
fn plain_strings(data: &[u8], range: Option<Range<usize>>) -> Result<HashMap<u32, SharedText>> {
    let mut out = HashMap::new();
    let Some(range) = range else { return Ok(out) };
    let b = &data[range.clone()];
    let mut p = 8;
    for index in 0..dword(b, 4)? {
        let Some(header) = b.get(p..p + 3) else { break };
        let chars = usize::from(word(header, 0)?);
        let flags = header[2];
        if flags & !0x0d != 0 {
            break;
        }
        let wide = flags & 1 != 0;
        p += 3;
        let runs = if flags & 8 != 0 {
            let Some(v) = b.get(p..p + 2) else { break };
            p += 2;
            usize::from(word(v, 0)?)
        } else {
            0
        };
        let ext = if flags & 4 != 0 {
            let Some(v) = b.get(p..p + 4) else { break };
            p += 4;
            usize::try_from(dword(v, 0)?)?
        } else {
            0
        };
        let end = p + chars * if wide { 2 } else { 1 };
        let ext_start = end + runs * 4;
        let Some(next) = ext_start.checked_add(ext).filter(|&v| v <= b.len()) else {
            break;
        };
        let empty_phonetic = ext == 16
            && b[ext_start..next].starts_with(&[1, 0, 12, 0])
            && b[ext_start + 8..next].iter().all(|&byte| byte == 0);
        if runs == 0 && (ext == 0 || empty_phonetic) {
            out.insert(
                index,
                SharedText {
                    value: decode(&b[p..end], wide)?,
                    bytes: range.start + p..range.start + end,
                    wide,
                    simple: flags & 0x0c == 0,
                },
            );
        }
        p = next;
    }
    Ok(out)
}

/// Shared string IDs are referenced by LABELSST. Require the complete inventory
/// to agree with the SST's cstTotal before editing a single-use character array.
/// Private streams and external objects may have extra consumers of an index.
fn known_unique_strings(path: &Path, data: &[u8], layout: &Layout) -> Result<HashSet<u32>> {
    if crate::office_compat::inspect(path).is_err() || cfb::open(path)?.exists("/ETExtData") {
        return Ok(HashSet::new());
    }
    let Some(r) = layout.strings.clone() else {
        return Ok(HashSet::new());
    };
    let mut uses = HashMap::<u32, usize>::new();
    for &start in layout.sheets.values() {
        worksheet_records(data, start, |id, r| {
            if id == 0xfd {
                ensure!(r.len() == 10, "共享字符串记录无效");
                *uses.entry(dword(data, r.start + 6)?).or_default() += 1;
            }
            Ok(())
        })?;
    }
    if uses.values().sum::<usize>() != usize::try_from(dword(data, r.start)?)? {
        return Ok(HashSet::new());
    }
    Ok(uses
        .into_iter()
        .filter_map(|(id, n)| (n == 1).then_some(id))
        .collect())
}

fn string_bytes(text: &str, wide: bool, len: usize) -> Result<Vec<u8>> {
    let units: Vec<_> = text.encode_utf16().collect();
    ensure!(units.len() <= 32767, "文本超出 Excel 上限");
    let bytes = if wide {
        units.iter().flat_map(|n| n.to_le_bytes()).collect()
    } else {
        units
            .into_iter()
            .map(u8::try_from)
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("原记录不能编码该字符")?
    };
    ensure!(bytes.len() == len, "文本超出原记录布局，需另存副本");
    Ok(bytes)
}

/// Both native binary writers preserve worksheet structure verbatim. Compare the
/// original model as well as UI dirty flags before acknowledging a scalar edit.
pub(super) fn same_sheet_metadata(before: &Sheet, after: &Sheet) -> bool {
    before.name == after.name
        && before.visibility() == after.visibility()
        && !after.has_pending_sheet_metadata()
        && before.styles == after.styles
        && before.notes == after.notes
        && before.threads == after.threads
        && before.tab_color == after.tab_color
        && before.filter == after.filter
        && before.arrays == after.arrays
        && before.row_styles == after.row_styles
        && before.col_styles == after.col_styles
        && before.row_levels == after.row_levels
        && before.col_levels == after.col_levels
        && before.outline_summary_below == after.outline_summary_below
        && before.outline_summary_right == after.outline_summary_right
        && before.outline_symbols == after.outline_symbols
        && before.sparklines == after.sparklines
        && before.textboxes == after.textboxes
        && before.display_shapes == after.display_shapes
        && before.foreign_anchors == after.foreign_anchors
        && before.rich == after.rich
        && before.hyperlinks == after.hyperlinks
        && before.merges.as_slice() == after.merges.as_slice()
        && before.freeze == after.freeze
        && before.protection == after.protection
        && before.protected_ranges == after.protected_ranges
        && before.page == after.page
        && before.tables == after.tables
        && before.dv == after.dv
        && before.rows.default_size() == after.rows.default_size()
        && before.cols.default_size() == after.cols.default_size()
        && before
            .rows
            .entries()
            .collect::<std::collections::BTreeMap<_, _>>()
            == after.rows.entries().collect()
        && before
            .cols
            .entries()
            .collect::<std::collections::BTreeMap<_, _>>()
            == after.cols.entries().collect()
        && before.hidden_cols.intervals() == after.hidden_cols.intervals()
        && before.hidden_rows.intervals() == after.hidden_rows.intervals()
        && before.hidden_rows_user.intervals() == after.hidden_rows_user.intervals()
        && before.charts.as_slice() == after.charts.as_slice()
        && before.pictures == after.pictures
        && before.cf == after.cf
        && before.scenarios == after.scenarios
        && before.scenario_settings == after.scenario_settings
        && *before.ignored_errors == *after.ignored_errors
        && before.zoom_scale == after.zoom_scale
        && before.show_gridlines == after.show_gridlines
        && before.show_headings == after.show_headings
        && before.deleted_charts == after.deleted_charts
        && before.audit_sheet_idx == after.audit_sheet_idx
        && after.spilled.is_empty()
}

#[inline]
fn views_same_input(a: &crate::store::CellView<'_>, b: &crate::store::CellView<'_>) -> bool {
    let fa = a.formula();
    let fb = b.formula();
    if fa.is_some() || fb.is_some() {
        return fa == fb;
    }
    a.value().same_stored_value(&b.value())
}

type Pos = (u32, u32);
fn changes(before: &Sheet, after: &Sheet) -> Result<HashMap<Pos, Value>> {
    ensure!(
        same_sheet_metadata(before, after) && before.len() == after.len(),
        "原包写回只接受已有单元格的数值、布尔值或文本"
    );
    let mut result = HashMap::new();
    for (pos, c) in after.iter_views() {
        let old = before.get_view(pos.row, pos.col).context("现有单元格位置改变")?;
        ensure!(c.formula() == old.formula(), "原包写回不改写公式");
        if c.formula().is_none() {
            let cv = c.value();
            let ov = old.value();
            if !cv.same_stored_value(&ov) {
                result.insert((pos.row, pos.col), cv.into_owned());
            }
        }
    }
    Ok(result)
}

fn worksheet_records(
    data: &[u8],
    start: usize,
    mut visit: impl FnMut(u16, Range<usize>) -> Result<()>,
) -> Result<()> {
    let mut p = start;
    let (tag, header) = record(data, &mut p)?;
    ensure!(
        tag == 0x0809
            && word(&data[header.clone()], 0)? == 0x600
            && word(&data[header], 2)? == 0x10,
        "工作表子流不匹配"
    );
    let mut nested = 0usize;
    loop {
        let (id, r) = record(data, &mut p)?;
        if id == 0x0809 {
            nested += 1;
        }
        if id == 0x0a {
            if nested == 0 {
                return Ok(());
            }
            nested -= 1;
            continue;
        }
        if nested == 0 {
            visit(id, r)?;
        }
    }
}

pub(super) fn stage(source: &Path, staged: &Path, wb: &Workbook) -> Result<[u8; 32]> {
    const IN_MEMORY_LIMIT: u64 = 64 * 1024 * 1024;
    let src_len = std::fs::metadata(source)?.len();
    let (part, data, has_vba) = if src_len <= IN_MEMORY_LIMIT {
        let src_bytes = std::fs::read(source)?;
        let src_digest: [u8; 32] = Sha256::digest(&src_bytes).into();
        ensure!(wb.biff8_source == Some(src_digest), "来源已被其他进程修改");
        std::fs::write(staged, &src_bytes)?;
        workbook_stream_from_bytes(&src_bytes)?
    } else {
        let mut src_f = std::fs::File::open(source)?;
        let mut dst_f = std::fs::File::create(staged)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = src_f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            dst_f.write_all(&buf[..n])?;
        }
        dst_f.flush()?;
        drop(dst_f);
        drop(src_f);
        let copied_digest: [u8; 32] = hasher.finalize().into();
        ensure!(wb.biff8_source == Some(copied_digest), "来源已被其他进程修改");
        workbook_stream(staged)?
    };

    let layout = globals(&data)?;

    let check_wb_invariants = |base: &Workbook, diag: &LoadDiag| -> Result<()> {
        ensure!(known_diagnostics(diag), "工作表数据读取不完整");
        ensure!(
            wb.sheets.len() == base.sheets.len()
                && wb.date_system == base.date_system
                && wb.precision_as_displayed == base.precision_as_displayed
                && wb.calc_manual == base.calc_manual
                && wb.calc_iterate == base.calc_iterate
                && wb.calc_max_iterations == base.calc_max_iterations
                && wb.calc_max_change == base.calc_max_change
                && !wb.names_dirty
                && wb.names == base.names
                && wb.has_vba == base.has_vba
                && wb.protection.is_none()
                && !wb.protection_dirty
                && wb.file_sharing == base.file_sharing
                && wb.encryption.is_none()
                && wb.source_encryption.is_none()
                && wb.cell_images.is_empty()
                && wb.audit.log.is_none()
                && !wb.audit.strip_on_save
                && !wb.audit.has_anomaly()
                && wb.chart_edits.is_empty()
                && wb.links == base.links
                && !wb.links_removed
                && wb.sources == base.sources
                && wb.pivot_shifts.is_empty()
                && wb.pivot_calc_fields.is_empty()
                && wb.pivots == base.pivots
                && wb.external_pivots == base.external_pivots
                && wb.pivots_removed_parts.is_empty(),
            "工作簿的保护、设置或对象已改变"
        );
        Ok(())
    };

    let collect_all_changes = |base: &Workbook| -> Result<Vec<HashMap<Pos, Value>>> {
        let mut per_sheet = Vec::with_capacity(base.sheets.len());
        for (s0, s1) in base.sheets.iter().zip(&wb.sheets) {
            per_sheet.push(changes(s0, s1)?);
        }
        Ok(per_sheet)
    };

    // 优先复用已读入内存的 Workbook 流走稀疏原生加载，避免 calamine 稠密矩阵与重复磁盘读取；
    // 若调用方工作簿由旧 calamine 路径加载导致公式格式/富文本差异，则回退 `super::load_rust` 复核（不放宽任何安全检查）。
    let (base, mut sheet_changes, used_fast_loader) =
        match load_biff_fast_for_stage(staged, &data, has_vba)? {
            Some((fast_base, fast_diag))
                if check_wb_invariants(&fast_base, &fast_diag).is_ok() =>
            {
                match collect_all_changes(&fast_base) {
                    Ok(ch) => (fast_base, ch, true),
                    Err(_) => {
                        let (fb_base, fb_diag) = super::load_rust(staged, None)?;
                        check_wb_invariants(&fb_base, &fb_diag)?;
                        let ch = collect_all_changes(&fb_base)?;
                        (fb_base, ch, false)
                    }
                }
            }
            _ => {
                let (fb_base, fb_diag) = super::load_rust(staged, None)?;
                check_wb_invariants(&fb_base, &fb_diag)?;
                let ch = collect_all_changes(&fb_base)?;
                (fb_base, ch, false)
            }
        };

    let mut edits = Vec::<(Range<usize>, Vec<u8>)>::new();
    let mut has_formulas = false;
    let mut auto_calc = !wb.calc_manual;
    let strings = plain_strings(&data, layout.strings.clone())?;
    let indices: HashMap<_, _> = strings
        .iter()
        .map(|(index, value)| (value.value.as_str(), *index))
        .collect();
    let mut new_text = Vec::new();
    let mut reused = HashSet::new();
    for ((_s0, s1), changed) in base
        .sheets
        .iter()
        .zip(&wb.sheets)
        .zip(sheet_changes.iter_mut())
    {
        let editing = !changed.is_empty();
        let Some(&start) = layout.sheets.get(&s1.name) else {
            ensure!(!editing, "只支持普通工作表");
            continue;
        };
        worksheet_records(&data, start, |id, r| {
            let b = &data[r.clone()];
            if id == 0x000d {
                // CalcMode belongs to each BIFF8 worksheet, not the globals stream.
                auto_calc &= word(b, 0)? == 1;
            }
            if id == 6 {
                has_formulas = true;
            }
            if !editing {
                return Ok(());
            }
            match id {
                0x12 | 0x13 | 0x63 | 0xdd if word(b, 0)? != 0 => bail!("工作表已受保护"),
                0x868 if b.len() < 14 || word(b, 12)? == 2 => {
                    bail!("工作表包含允许编辑的受保护区域")
                }
                _ => {}
            }
            if !matches!(id, 0x203 | 0x27e | 0xbd | 0x205 | 0x204 | 0xfd) {
                return Ok(());
            }
            let row = u32::from(word(b, 0)?);
            let col = u32::from(word(b, 2)?);
            let append_rk =
                |at, value: &Value, edits: &mut Vec<(Range<usize>, Vec<u8>)>| -> Result<()> {
                    let Value::Number(n) = value else {
                        bail!("原单元格要求数值")
                    };
                    let bits = super::binary::native::rk(*n).context("数值超出原 RK 记录精度")?;
                    edits.push((at..at + 4, bits.to_le_bytes().to_vec()));
                    Ok(())
                };
            if id == 0xbd {
                ensure!(
                    b.len() >= 12
                        && (b.len() - 6) % 6 == 0
                        && u32::from(word(b, b.len() - 2)?) == col + ((b.len() - 6) / 6) as u32 - 1,
                    "无效的连续数值记录"
                );
                for (i, at) in (4..b.len() - 2).step_by(6).enumerate() {
                    if let Some(v) = changed.remove(&(row, col + i as u32)) {
                        append_rk(r.start + at + 2, &v, &mut edits)?;
                    }
                }
                return Ok(());
            }
            let Some(value) = changed.remove(&(row, col)) else {
                return Ok(());
            };
            match (id, value) {
                (0x203, Value::Number(n)) if b.len() == 14 && n.is_finite() => {
                    edits.push((r.start + 6..r.end, n.to_le_bytes().to_vec()))
                }
                (0x27e, v) if b.len() == 10 => append_rk(r.start + 6, &v, &mut edits)?,
                (0x205, Value::Bool(v)) if b.len() == 8 && b[7] == 0 => {
                    edits.push((r.start + 6..r.start + 7, vec![v as u8]))
                }
                (0x204, Value::Text(s)) if b.len() >= 9 && b[8] & !1 == 0 => {
                    let wide = b[8] != 0;
                    ensure!(
                        usize::from(word(b, 6)?) * if wide { 2 } else { 1 } == b.len() - 9,
                        "内联文本布局无效"
                    );
                    edits.push((r.start + 9..r.end, string_bytes(&s, wide, b.len() - 9)?));
                }
                (0xfd, Value::Text(s)) if b.len() == 10 => {
                    let old = dword(b, 6)?;
                    let entry = strings.get(&old).context("原共享文本含格式或跨记录")?;
                    if let Some(target) = indices.get(s.as_ref()) {
                        reused.insert(*target);
                        edits.push((r.start + 6..r.end, target.to_le_bytes().to_vec()));
                    } else {
                        ensure!(entry.simple, "含拼音或富文本的原记录不能原位改写");
                        let bytes = string_bytes(&s, entry.wide, entry.bytes.len())?;
                        new_text.push((old, entry.bytes.clone(), bytes));
                    }
                }
                _ => bail!("不能在原记录中无损写入该类型"),
            }
            Ok(())
        })?;
        ensure!(changed.is_empty(), "找不到可写的原单元格记录");
    }
    if !new_text.is_empty() {
        let unique = known_unique_strings(staged, &data, &layout)?;
        for (id, range, bytes) in new_text {
            ensure!(
                unique.contains(&id) && !reused.contains(&id),
                "原字符串可能被其他单元格或部件共享，请另存副本"
            );
            edits.push((range, bytes));
        }
    }
    if !edits.is_empty() && has_formulas {
        ensure!(auto_calc, "手动计算工作簿不能保证缓存更新");
        let r = layout.recalc.context("缺少可验证的自动重算记录")?;
        edits.push((r, vec![0; 4]));
    }
    let mut cf = cfb::open_rw(staged)?;
    {
        let mut stream = cf.open_stream(part)?;
        for (range, bytes) in &edits {
            ensure!(range.len() == bytes.len(), "记录长度改变");
            stream.seek(SeekFrom::Start(range.start as u64))?;
            stream.write_all(bytes)?;
        }
        stream.flush()?;
    }
    cf.into_inner().sync_all()?;

    let staged_len = std::fs::metadata(staged)?.len();
    let (actual, actual_vba, final_digest) = if staged_len <= IN_MEMORY_LIMIT {
        let staged_bytes = std::fs::read(staged)?;
        let out_digest: [u8; 32] = Sha256::digest(&staged_bytes).into();
        let (_, actual, actual_vba) = workbook_stream_from_bytes(&staged_bytes)?;
        (actual, actual_vba, out_digest)
    } else {
        let (_, actual, actual_vba) = workbook_stream(staged)?;
        let out_digest = digest(staged)?;
        (actual, actual_vba, out_digest)
    };
    let mut expected = data;
    for (range, bytes) in edits {
        expected[range].copy_from_slice(&bytes);
    }
    ensure!(actual == expected, "原生记录写回核验失败");
    let (roundtrip, diag) = if used_fast_loader {
        match load_biff_fast_for_stage(staged, &actual, actual_vba)? {
            Some(pair) => pair,
            None => super::load_rust(staged, None)?,
        }
    } else {
        super::load_rust(staged, None)?
    };
    ensure!(
        known_diagnostics(&diag)
            && wb.sheets.len() == roundtrip.sheets.len()
            && wb
                .sheets
                .iter()
                .zip(&roundtrip.sheets)
                .all(|(a, b)| {
                    a.len() == b.len()
                        && a.iter_views().all(|(pos, c)| {
                            b.get_view(pos.row, pos.col)
                                .is_some_and(|v| views_same_input(&v, &c))
                        })
                }),
        "复开后单元格内容不一致"
    );
    Ok(final_digest)
}
