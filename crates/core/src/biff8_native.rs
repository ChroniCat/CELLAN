//! Lossless edits to existing BIFF8 constants. Opaque streams never enter Office automation.
use super::{
    LoadDiag,
    biff8_reloc::{RelocOptions, SheetRewrite, SstAppender, WorkbookLayout, check_relocatable_cfb},
    binary::native::digest,
};
use crate::biff8_structural::StructuralCellEdit;
use crate::model::{BiffRowOp, CellRef, Sheet, Value, Workbook};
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
) -> Result<Option<(Workbook, LoadDiag, bool)>> {
    let res = crate::xls_read::load_biff_fast_stream(path, stream, has_vba, None)?;
    if !res.formulas_complete {
        return Ok(None);
    }
    let mut diag = LoadDiag::default();
    super::binary::apply_biff_missing_features(&res.missing_features, &mut diag);
    let mut wb = res.workbook;
    wb.load_incomplete = diag.has_fatal();
    Ok(Some((wb, diag, res.text_complete && res.values_complete)))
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

struct LazyLegacySst<'a> {
    data: &'a [u8],
    sst_body_range: Option<Range<usize>>,
    loaded: std::cell::OnceCell<(HashMap<u32, SharedText>, HashMap<String, u32>)>,
}

impl<'a> LazyLegacySst<'a> {
    fn new(data: &'a [u8], layout: &WorkbookLayout) -> Self {
        let sst_body_range = layout.sst_range.as_ref().and_then(|r| {
            let len = usize::from(word(data, r.start + 2).ok()?);
            Some(r.start + 4..r.start + 4 + len)
        });
        Self {
            data,
            sst_body_range,
            loaded: std::cell::OnceCell::new(),
        }
    }

    fn get(&self) -> Result<&(HashMap<u32, SharedText>, HashMap<String, u32>)> {
        if let Some(pair) = self.loaded.get() {
            return Ok(pair);
        }
        let strings = plain_strings(self.data, self.sst_body_range.clone())?;
        let indices: HashMap<String, u32> = strings
            .iter()
            .map(|(index, value)| (value.value.clone(), *index))
            .collect();
        let _ = self.loaded.set((strings, indices));
        Ok(self.loaded.get().expect("initialized"))
    }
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
        // Only strictly plain SST entries (`runs == 0 && ext == 0`) are safe to reuse or patch
        // in-place for newly written plain `CellText` (`biff_text == None`). Entries carrying
        // `ExtRst` (including Excel's 16-byte blank phonetic header) decode with `BiffText` and
        // would fail `CellText::same_stored_value` on post-save roundtrip verification.
        if runs == 0 && ext == 0 {
            out.insert(
                index,
                SharedText {
                    value: decode(&b[p..end], wide)?,
                    bytes: range.start + p..range.start + end,
                    wide,
                    simple: true,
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
        && effective_hidden_rows(before).intervals() == effective_hidden_rows(after).intervals()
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

/// Compare effective cell styles so a newly materialized cell inheriting a row/column
/// style on Save #1 does not look like a metadata change on Save #2, while any genuine
/// cell/row/column style modification is still rejected.
fn same_effective_cell_styles(before: &Sheet, after: &Sheet) -> bool {
    if before.styles == after.styles {
        return true;
    }
    if before.row_styles != after.row_styles || before.col_styles != after.col_styles {
        return false;
    }
    before
        .styles
        .iter()
        .all(|(pos, &sid)| after.style_of(pos.row, pos.col) == sid)
        && after
            .styles
            .iter()
            .all(|(pos, &sid)| before.style_of(pos.row, pos.col) == sid)
}

/// Compare row heights allowing `before` (reloaded from disk after Save #1) to carry
/// default-height entries for newly materialized `ROW` records whose height equals the
/// worksheet's `DEFAULTROWHEIGHT (0x0225)` (e.g., Excel's 285 twips = 19.0 px != CELLAN's 18.0 px),
/// while rejecting any genuine row-height modification in `after`.
fn same_biff8_row_heights(before: &Sheet, after: &Sheet, default_row_px: Option<f32>) -> bool {
    let b: std::collections::BTreeMap<_, _> = before.rows.entries().collect();
    let a: std::collections::BTreeMap<_, _> = after.rows.entries().collect();
    if a == b {
        return true;
    }
    let Some(def_px) = default_row_px else {
        return false;
    };
    a.iter().all(|(r, &h)| b.get(r).copied() == Some(h))
        && b.iter().all(|(r, &h)| {
            a.get(r).copied() == Some(h) || (!a.contains_key(r) && (h - def_px).abs() < 0.01)
        })
}

fn worksheet_default_row_px(data: &[u8], start: usize) -> Option<f32> {
    let mut def_px = None;
    let _ = worksheet_records(data, start, |id, r| {
        if id == 0x0225 && r.len() >= 4 {
            let twips = word(data, r.start + 2)?;
            if twips != 0 && twips != 0x00FF {
                def_px = Some(crate::layout::pt_to_px(twips as f32 / 20.0));
            }
        }
        Ok(())
    });
    def_px
}

fn effective_hidden_rows(sheet: &Sheet) -> crate::layout::HiddenIndices {
    if sheet.hidden_rows.is_empty() {
        return sheet.hidden_rows_user.clone();
    }
    if sheet.hidden_rows_user.is_empty() {
        return sheet.hidden_rows.clone();
    }
    crate::layout::HiddenIndices::from_intervals(
        sheet
            .hidden_rows
            .intervals()
            .iter()
            .chain(sheet.hidden_rows_user.intervals().iter())
            .copied(),
    )
}

fn unmodeled_sheet_dirty_flags_clean(expected: &Sheet, actual: &Sheet) -> bool {
    (!actual.scenarios_dirty || expected.scenarios_dirty)
        && (!actual.outline_pr_dirty || expected.outline_pr_dirty)
        && (!actual.tab_color_dirty || expected.tab_color_dirty)
        && (!actual.protect_dirty || expected.protect_dirty)
        && (!actual.hidden_dirty || expected.hidden_dirty)
        && (!actual.view_dirty || expected.view_dirty)
}

fn same_biff8_sheet_metadata(
    before: &Sheet,
    after: &Sheet,
    default_row_px: Option<f32>,
) -> bool {
    before.name == after.name
        && before.visibility() == after.visibility()
        && unmodeled_sheet_dirty_flags_clean(before, after)
        && same_effective_cell_styles(before, after)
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
        && same_biff8_row_heights(before, after, default_row_px)
        && before
            .cols
            .entries()
            .collect::<std::collections::BTreeMap<_, _>>()
            == after.cols.entries().collect()
        && before.hidden_cols.intervals() == after.hidden_cols.intervals()
        && effective_hidden_rows(before).intervals() == effective_hidden_rows(after).intervals()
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

type Pos = (u32, u32);
fn changes(
    before: &Sheet,
    after: &Sheet,
    default_row_px: Option<f32>,
) -> Result<HashMap<Pos, Value>> {
    ensure!(
        same_biff8_sheet_metadata(before, after, default_row_px),
        "原包写回只接受常量单元格的数值、布尔值、错误值、文本或清空更改"
    );
    let mut result = HashMap::new();
    for (pos, c) in after.iter_views() {
        match before.get_view(pos.row, pos.col) {
            Some(old) => {
                ensure!(c.formula() == old.formula(), "原包写回不改写公式");
                if c.formula().is_none() {
                    let cv = c.value();
                    let ov = old.value();
                    if !cv.same_stored_value(&ov) {
                        result.insert((pos.row, pos.col), cv.into_owned());
                    }
                }
            }
            None => {
                ensure!(c.formula().is_none(), "原包写回不改写公式");
                let cv = c.value();
                if !matches!(cv.as_ref(), Value::Empty) {
                    result.insert((pos.row, pos.col), cv.into_owned());
                }
            }
        }
    }
    for (pos, old) in before.iter_views() {
        if after.get_view(pos.row, pos.col).is_none() {
            ensure!(old.formula().is_none(), "原包写回不改写公式");
            if !matches!(old.value().as_ref(), Value::Empty) {
                result.insert((pos.row, pos.col), Value::Empty);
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

fn trace_orig_row(row: u32, ops_applied: &[BiffRowOp], sheet_idx: usize) -> Option<u16> {
    let mut cur = row;
    for &op in ops_applied.iter().rev() {
        match op {
            BiffRowOp::InsertRows {
                sheet_idx: si,
                at,
                count,
            } if si == sheet_idx && count > 0 => {
                if cur < at {
                    // before inserted band
                } else if cur < at.saturating_add(count) {
                    return None;
                } else {
                    cur -= count;
                }
            }
            BiffRowOp::DeleteRows {
                sheet_idx: si,
                at,
                count,
            } if si == sheet_idx && count > 0 => {
                if cur >= at {
                    cur = cur.saturating_add(count);
                }
            }
            _ => {}
        }
    }
    u16::try_from(cur).ok()
}

fn same_biff8_structural_sheet_metadata(
    expected: &Sheet,
    actual: &Sheet,
    default_row_px: Option<f32>,
) -> bool {
    same_biff8_sheet_metadata(expected, actual, default_row_px)
}

fn structural_changes(
    expected: &Sheet,
    actual: &Sheet,
    default_row_px: Option<f32>,
    inserted_rows: &HashSet<u32>,
) -> Result<HashMap<Pos, StructuralCellEdit>> {
    ensure!(
        same_biff8_structural_sheet_metadata(expected, actual, default_row_px),
        "原包结构写回只接受整行增删及单元格内容更改"
    );
    let mut result = HashMap::new();
    for (pos, c) in actual.iter_views() {
        if inserted_rows.contains(&pos.row) {
            if let Some(formula) = c.formula() {
                result.insert(
                    (pos.row, pos.col),
                    StructuralCellEdit::Formula {
                        formula: formula.to_owned(),
                        cached: c.value().into_owned(),
                    },
                );
            } else {
                let cv = c.value();
                if !matches!(cv.as_ref(), Value::Empty) {
                    result.insert(
                        (pos.row, pos.col),
                        StructuralCellEdit::Constant(cv.into_owned()),
                    );
                }
            }
            continue;
        }
        match expected.get_view(pos.row, pos.col) {
            Some(old) => {
                ensure!(c.formula() == old.formula(), "原包结构写回不改写已有行的公式");
                if c.formula().is_none() {
                    let cv = c.value();
                    let ov = old.value();
                    if !cv.same_stored_value(&ov) {
                        result.insert(
                            (pos.row, pos.col),
                            StructuralCellEdit::Constant(cv.into_owned()),
                        );
                    }
                }
            }
            None => {
                ensure!(c.formula().is_none(), "原包结构写回仅支持在新增行写入新公式");
                let cv = c.value();
                if !matches!(cv.as_ref(), Value::Empty) {
                    result.insert(
                        (pos.row, pos.col),
                        StructuralCellEdit::Constant(cv.into_owned()),
                    );
                }
            }
        }
    }
    for (pos, old) in expected.iter_views() {
        if !inserted_rows.contains(&pos.row) && actual.get_view(pos.row, pos.col).is_none() {
            ensure!(old.formula().is_none(), "原包结构写回不改写已有行的公式");
            if !matches!(old.value().as_ref(), Value::Empty) {
                result.insert((pos.row, pos.col), StructuralCellEdit::Constant(Value::Empty));
            }
        }
    }
    Ok(result)
}

fn replay_row_ops(
    base: &Workbook,
    ops: &[BiffRowOp],
) -> Result<(Workbook, Vec<HashSet<u32>>, Vec<HashMap<Pos, u16>>)> {
    let mut expected = base.clone();
    expected.biff8_source = None;
    expected.biff8_row_ops.clear();
    let mut inserted_rows: Vec<HashSet<u32>> = vec![HashSet::new(); expected.sheets.len()];
    let mut style_origins: Vec<HashMap<Pos, u16>> = vec![HashMap::new(); expected.sheets.len()];
    for (idx, &op) in ops.iter().enumerate() {
        let (sheet_idx, s_op) = match op {
            BiffRowOp::InsertRows {
                sheet_idx,
                at,
                count,
            } => {
                ensure!(
                    sheet_idx < expected.sheets.len(),
                    "原包结构变更引用的工作表索引越界"
                );
                if count > 0 {
                    let set = &mut inserted_rows[sheet_idx];
                    let mut next = HashSet::with_capacity(set.len() + count as usize);
                    for &r in set.iter() {
                        next.insert(if r >= at { r.saturating_add(count) } else { r });
                    }
                    for k in 0..count {
                        next.insert(at.saturating_add(k));
                    }
                    *set = next;

                    let origs = &mut style_origins[sheet_idx];
                    if !origs.is_empty() {
                        let mut next_origs = HashMap::with_capacity(origs.len());
                        for (&(r, c), &orig_row) in origs.iter() {
                            let nr = if r >= at { r.saturating_add(count) } else { r };
                            next_origs.insert((nr, c), orig_row);
                        }
                        *origs = next_origs;
                    }
                }
                (
                    sheet_idx,
                    crate::structural::Structural::InsertRows { at, n: count },
                )
            }
            BiffRowOp::DeleteRows {
                sheet_idx,
                at,
                count,
            } => {
                ensure!(
                    sheet_idx < expected.sheets.len(),
                    "原包结构变更引用的工作表索引越界"
                );
                if count > 0 {
                    let del_end = at.saturating_add(count);
                    let set = &mut inserted_rows[sheet_idx];
                    let mut next = HashSet::with_capacity(set.len());
                    for &r in set.iter() {
                        if r < at {
                            next.insert(r);
                        } else if r >= del_end {
                            next.insert(r - count);
                        }
                    }
                    *set = next;

                    let origs = &mut style_origins[sheet_idx];
                    if !origs.is_empty() {
                        let mut next_origs = HashMap::with_capacity(origs.len());
                        for (&(r, c), &orig_row) in origs.iter() {
                            if r < at {
                                next_origs.insert((r, c), orig_row);
                            } else if r >= del_end {
                                next_origs.insert((r - count, c), orig_row);
                            }
                        }
                        *origs = next_origs;
                    }
                }
                (
                    sheet_idx,
                    crate::structural::Structural::DeleteRows { at, n: count },
                )
            }
        };
        crate::structural::apply_structural_wb(&mut expected, sheet_idx, &s_op);

        // Capture exact pre-batch BIFF8 template row origins for any explicit styles copied onto
        // newly inserted rows (e.g., Table calculated-column `E5` inheriting `E4`'s `XF 64`).
        if let BiffRowOp::InsertRows {
            sheet_idx,
            at,
            count,
        } = op
            && count > 0
        {
            let ins_end = at.saturating_add(count);
            let sh = &expected.sheets[sheet_idx];
            let new_styled: Vec<(CellRef, u16)> = sh
                .styles
                .iter()
                .filter(|(pos, _)| pos.row >= at && pos.row < ins_end)
                .map(|(pos, &sid)| (pos, sid))
                .collect();
            for (pos, sid) in new_styled {
                let prefer_below = sh.tables.iter().any(|t| {
                    let (r1, c1, r2, c2) = t.range;
                    let data_start = if t.header_row { r1 + 1 } else { r1 };
                    at == data_start
                        && pos.row >= r1
                        && pos.row <= r2
                        && pos.col >= c1
                        && pos.col <= c2
                });
                let candidates: [Option<u32>; 2] = if prefer_below {
                    [at.checked_add(count), at.checked_sub(1)]
                } else {
                    [at.checked_sub(1), at.checked_add(count)]
                };
                for cand_row in candidates.into_iter().flatten() {
                    if sh.styles.get(&CellRef::new(cand_row, pos.col)).copied() == Some(sid) {
                        let orig = style_origins[sheet_idx]
                            .get(&(cand_row, pos.col))
                            .copied()
                            .or_else(|| trace_orig_row(cand_row, &ops[..=idx], sheet_idx));
                        if let Some(orig_row) = orig {
                            style_origins[sheet_idx].insert((pos.row, pos.col), orig_row);
                            break;
                        }
                    }
                }
            }
        }
    }
    Ok((expected, inserted_rows, style_origins))
}

/// Deleting a link target keeps its address when the entire destination disappears.
/// Undo restores the snapshot, whereas simply replaying an insertion moves that address
/// down. Only accept internal locations that collapse back to the exact disk location
/// when the inserted rows are removed. All other hyperlink metadata is still checked.
type RestoredLinks = HashMap<String, HashMap<Pos, (String, String)>>;

fn reconcile_restored_links(
    base: &Workbook,
    expected: &mut Workbook,
    live: &Workbook,
) -> RestoredLinks {
    let mut restored = RestoredLinks::new();
    let ops = &live.biff8_row_ops;
    for (si, (replayed, actual)) in expected.sheets.iter_mut().zip(&live.sheets).enumerate() {
        if replayed.hyperlinks == actual.hyperlinks {
            continue;
        }
        for (&pos, link) in actual.hyperlinks.iter() {
            let Some(prev) = replayed.hyperlinks.get(&pos) else {
                continue;
            };
            if link.location == prev.location || link.external || !link.target.is_empty() {
                continue;
            }
            let Some(orig_row) = trace_orig_row(pos.0, ops, si) else {
                continue;
            };
            let Some(orig) = base.sheets[si]
                .hyperlinks
                .get(&(u32::from(orig_row), pos.1))
            else {
                continue;
            };
            let mut collapsed = link.location.clone();
            let mut affected = false;
            for &op in ops.iter().rev() {
                use crate::structural::Structural;
                let (sheet_idx, inverse) = match op {
                    BiffRowOp::InsertRows { sheet_idx, at, count } => {
                        (sheet_idx, Structural::DeleteRows { at, n: count })
                    }
                    BiffRowOp::DeleteRows { sheet_idx, at, count } => {
                        (sheet_idx, Structural::InsertRows { at, n: count })
                    }
                };
                let inverse = crate::transform::CoordTransform::from_structural(sheet_idx, &inverse);
                let target = &live.sheets[sheet_idx].name;
                if crate::transform::internal_link_location_affected_for_target(
                    &collapsed,
                    target,
                    si == sheet_idx,
                    &inverse,
                ) {
                    affected |= matches!(op, BiffRowOp::InsertRows { .. });
                    if let Some(next) = crate::transform::rewrite_internal_link_location_for_target(
                        &collapsed,
                        target,
                        si == sheet_idx,
                        &inverse,
                    ) {
                        collapsed = next;
                    }
                }
            }
            if affected && collapsed == orig.location {
                restored
                    .entry(actual.name.clone())
                    .or_default()
                    .insert(pos, (prev.location.clone(), link.location.clone()));
                replayed
                    .hyperlinks
                    .get_mut(&pos)
                    .unwrap()
                    .location
                    .clone_from(&link.location);
            }
        }
    }
    restored
}

/// Replace only canonical internal HLINK records verified above. A location can cross
/// a digit boundary (A10 -> A9), so re-run the ordinary stream pointer relocator.
fn patch_restored_links(data: Vec<u8>, restored: RestoredLinks) -> Result<Vec<u8>> {
    if restored.is_empty() {
        return Ok(data);
    }
    let layout = WorkbookLayout::parse(&data)?;
    let mut rewrites = vec![SheetRewrite::Unchanged; layout.substreams.len()];
    for (sheet, mut links) in restored {
        let idx = *layout
            .sheet_by_name
            .get(&sheet)
            .context("找不到超链接所在工作表")?;
        let source = &data[layout.substreams[idx].range.clone()];
        let mut out = Vec::with_capacity(source.len());
        let mut start = 0;
        worksheet_records(source, 0, |id, body| {
            if id != 0x01b8 {
                return Ok(());
            }
            let Some((pos, mut link)) = crate::xls_hyperlink::decode(&source[body.clone()]) else {
                return Ok(());
            };
            let Some((old, new)) = links.remove(&pos) else {
                return Ok(());
            };
            ensure!(
                !link.external
                    && link.target.is_empty()
                    && link.location == old
                    && crate::xls_hyperlink::encode(pos.0, pos.1, &link).as_deref()
                        == Some(&source[body.clone()]),
                "原超链接含未核验的附加数据，无法安全还原"
            );
            link.location = new;
            let replacement = crate::xls_hyperlink::encode(pos.0, pos.1, &link)
                .context("无法还原工作表内部超链接")?;
            out.extend_from_slice(&source[start..body.start - 2]);
            out.extend_from_slice(&u16::try_from(replacement.len())?.to_le_bytes());
            out.extend_from_slice(&replacement);
            start = body.end;
            Ok(())
        })?;
        ensure!(links.is_empty(), "未找到要还原的内部超链接");
        out.extend_from_slice(&source[start..]);
        rewrites[idx] = SheetRewrite::Replaced(out);
    }
    let sst = SstAppender::from_stream(&data, &layout)?;
    layout.relocate(
        &data,
        &sst,
        &rewrites,
        RelocOptions {
            reset_recalc_id: false,
        },
    )
}

fn verify_structural_roundtrip_metadata(wb: &Workbook, roundtrip: &Workbook) -> Result<()> {
    ensure!(wb.names == roundtrip.names, "复开后定义名称不一致");
    ensure!(
        wb.sheets.len() == roundtrip.sheets.len(),
        "复开后工作表数量不一致"
    );
    for (a, b) in wb.sheets.iter().zip(&roundtrip.sheets) {
        let mut drifted: Vec<&'static str> = Vec::new();
        if a.name != b.name {
            drifted.push("name");
        }
        if a.dv != b.dv {
            drifted.push("dv");
        }
        if a.hyperlinks != b.hyperlinks {
            drifted.push("hyperlinks");
        }
        if a.tables != b.tables {
            drifted.push("tables");
        }
        if a.merges.as_slice() != b.merges.as_slice() {
            drifted.push("merges");
        }
        if a.cf != b.cf {
            drifted.push("cf");
        }
        if a.filter != b.filter {
            drifted.push("filter");
        }
        if a.page != b.page {
            drifted.push("page");
        }
        if a.freeze != b.freeze {
            drifted.push("freeze");
        }
        if a.notes != b.notes {
            drifted.push("notes");
        }
        if effective_hidden_rows(a).intervals() != effective_hidden_rows(b).intervals() {
            drifted.push("effective_hidden_rows");
        }
        if a.hidden_cols.intervals() != b.hidden_cols.intervals() {
            drifted.push("hidden_cols");
        }
        ensure!(
            drifted.is_empty(),
            "复开后工作表 {} 结构元数据不一致（{}）",
            a.name,
            drifted.join(", ")
        );
    }
    Ok(())
}

/// CFB frees sectors without clearing their bytes. Wipe only the outgoing part of the
/// staged Workbook stream before resizing, including the old chain on a mini-stream move.
fn replace_workbook_stream(staged: &Path, part: &str, bytes: &[u8]) -> Result<()> {
    let mut cf = cfb::open_rw(staged)?;
    {
        let mut stream = cf.open_stream(part)?;
        let old_len = stream.len();
        let new_len = bytes.len() as u64;
        let wipe_from = if (old_len < 4096) != (new_len < 4096) {
            0
        } else {
            new_len
        };
        if wipe_from < old_len {
            stream.seek(SeekFrom::Start(wipe_from))?;
            let mut zeros = std::io::repeat(0).take(old_len - wipe_from);
            std::io::copy(&mut zeros, &mut stream)?;
            stream.flush()?;
        }
        stream.set_len(new_len)?;
        stream.rewind()?;
        stream.write_all(bytes)?;
        stream.flush()?;
    }
    cf.flush()?;
    cf.into_inner().sync_all()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn stage_structural_row_ops(
    staged: &Path,
    part: &'static str,
    data: &[u8],
    layout: &WorkbookLayout,
    wb: &Workbook,
    base: &Workbook,
    diag: &LoadDiag,
    used_fast_loader: bool,
    in_memory_limit: u64,
) -> Result<[u8; 32]> {
    layout.ensure_relocatable()?;
    {
        let mut cf = cfb::open(staged)?;
        check_relocatable_cfb(
            &mut cf,
            Some(layout.xf_locked.len()),
            Some(layout.substreams.len()),
        )?;
    }

    let check_and_collect = |candidate_base: &Workbook, candidate_diag: &LoadDiag| -> Result<(Vec<HashMap<Pos, StructuralCellEdit>>, Vec<HashMap<Pos, u16>>, RestoredLinks)> {
        ensure!(known_diagnostics(candidate_diag), "工作表数据读取不完整");
        let (mut expected_base, inserted_rows, style_origins) =
            replay_row_ops(candidate_base, &wb.biff8_row_ops)?;
        ensure!(
            wb.sheets.len() == expected_base.sheets.len()
                && wb.date_system == expected_base.date_system
                && wb.precision_as_displayed == expected_base.precision_as_displayed
                && wb.calc_manual == expected_base.calc_manual
                && wb.calc_iterate == expected_base.calc_iterate
                && wb.calc_max_iterations == expected_base.calc_max_iterations
                && wb.calc_max_change == expected_base.calc_max_change
                && wb.names == expected_base.names
                && wb.has_vba == expected_base.has_vba
                && wb.protection.is_none()
                && !wb.protection_dirty
                && wb.file_sharing == expected_base.file_sharing
                && wb.encryption.is_none()
                && wb.source_encryption.is_none()
                && wb.cell_images.is_empty()
                && wb.audit.log.is_none()
                && !wb.audit.strip_on_save
                && !wb.audit.has_anomaly()
                && wb.chart_edits.is_empty()
                && wb.links == expected_base.links
                && !wb.links_removed
                && wb.sources == expected_base.sources
                && wb.pivot_shifts == expected_base.pivot_shifts
                && wb.pivot_calc_fields.is_empty()
                && wb.pivots == expected_base.pivots
                && wb.external_pivots == expected_base.external_pivots
                && wb.pivots_removed_parts.is_empty(),
            "工作簿的保护、设置或对象已改变"
        );
        let restored = reconcile_restored_links(candidate_base, &mut expected_base, wb);
        let mut sheet_edits = Vec::with_capacity(wb.sheets.len());
        for (si, (s_exp, s_act)) in expected_base.sheets.iter().zip(&wb.sheets).enumerate() {
            let def_row_px = layout
                .sheet_by_name
                .get(&s_act.name)
                .and_then(|&idx| worksheet_default_row_px(data, layout.substreams[idx].range.start));
            sheet_edits.push(structural_changes(
                s_exp,
                s_act,
                def_row_px,
                &inserted_rows[si],
            )?);
        }
        Ok((sheet_edits, style_origins, restored))
    };

    let (sheet_edits, sheet_style_origins, restored, used_fast_loader) =
        match check_and_collect(base, diag) {
            Ok((edits, origins, restored)) => (edits, origins, restored, used_fast_loader),
            Err(primary_err) if used_fast_loader => {
                if let Ok((fb_base, fb_diag)) = super::load_rust(staged, None)
                    && let Ok((edits, origins, restored)) = check_and_collect(&fb_base, &fb_diag)
                {
                    (edits, origins, restored, false)
                } else {
                    return Err(primary_err);
                }
            }
            Err(err) => return Err(err),
        };

    let mut has_formulas = sheet_edits.iter().any(|m| {
        m.values()
            .any(|e| matches!(e, StructuralCellEdit::Formula { .. }))
    });
    let mut auto_calc = !wb.calc_manual;
    for s1 in &wb.sheets {
        if let Some(&sub_idx) = layout.sheet_by_name.get(&s1.name) {
            let start = layout.substreams[sub_idx].range.start;
            worksheet_records(data, start, |id, r| {
                if id == 0x000d {
                    auto_calc &= word(&data[r], 0)? == 1;
                } else if id == 6 {
                    has_formulas = true;
                }
                Ok(())
            })?;
        }
    }
    if has_formulas {
        ensure!(auto_calc, "手动计算工作簿不能保证缓存更新");
        ensure!(layout.recalc_field.is_some(), "缺少可验证的自动重算记录");
    }

    let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let expected = crate::biff8_structural::apply_row_ops_to_stream_with_style_origins(
        data,
        &wb.biff8_row_ops,
        &sheet_names,
        &sheet_edits,
        &sheet_style_origins,
        has_formulas,
    )?;

    let expected = patch_restored_links(expected, restored)?;
    replace_workbook_stream(staged, part, &expected)?;

    let staged_len = std::fs::metadata(staged)?.len();
    let (actual, actual_vba, final_digest) = if staged_len <= in_memory_limit {
        let staged_bytes = std::fs::read(staged)?;
        let out_digest: [u8; 32] = Sha256::digest(&staged_bytes).into();
        let (_, actual, actual_vba) = workbook_stream_from_bytes(&staged_bytes)?;
        (actual, actual_vba, out_digest)
    } else {
        let (_, actual, actual_vba) = workbook_stream(staged)?;
        let out_digest = digest(staged)?;
        (actual, actual_vba, out_digest)
    };
    ensure!(actual == expected, "原生结构记录写回核验失败");

    let (roundtrip, rt_diag, rt_complete) = if used_fast_loader {
        match load_biff_fast_for_stage(staged, &actual, actual_vba)? {
            Some(triple) => triple,
            None => {
                let (wb_rt, d_rt) = super::load_rust(staged, None)?;
                (wb_rt, d_rt, true)
            }
        }
    } else {
        let (wb_rt, d_rt) = super::load_rust(staged, None)?;
        (wb_rt, d_rt, true)
    };
    ensure!(
        rt_complete
            && known_diagnostics(&rt_diag)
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
    ensure!(
        wb.sheets
            .iter()
            .zip(&roundtrip.sheets)
            .all(|(a, b)| same_effective_cell_styles(a, b)),
        "复开后单元格样式不一致"
    );
    verify_structural_roundtrip_metadata(wb, &roundtrip)?;

    Ok(final_digest)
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

    let layout = WorkbookLayout::parse(&data)?;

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
            let def_row_px = layout
                .sheet_by_name
                .get(&s1.name)
                .and_then(|&idx| worksheet_default_row_px(&data, layout.substreams[idx].range.start));
            per_sheet.push(changes(s0, s1, def_row_px)?);
        }
        Ok(per_sheet)
    };

    // 优先复用已读入内存的 Workbook 流走稀疏原生加载，避免 calamine 稠密矩阵与重复磁盘读取；
    // 若调用方工作簿由旧 calamine 路径加载导致公式格式/富文本差异，则回退 `super::load_rust` 复核
    // （若 fast_base 已通过工作簿不变量核验，仅当 load_rust 也通过核验时才采用回退，保留真实错误）。
    let fast_loaded = load_biff_fast_for_stage(staged, &data, has_vba)?;

    // 若记录了整行结构变更（InsertRows / DeleteRows），先检查是否已撤销回原基线；
    // 若非原基线纯标量编辑，则交由 `biff8_structural` 执行全流结构重定位与写回。
    if !wb.biff8_row_ops.is_empty() {
        let scalar_matches = fast_loaded.as_ref().is_some_and(|(fb, fd, _)| {
            check_wb_invariants(fb, fd).is_ok() && collect_all_changes(fb).is_ok()
        });
        if !scalar_matches {
            if let Some((ref fast_base, ref fast_diag, fast_complete)) = fast_loaded {
                ensure!(
                    fast_complete,
                    "原文件存在未完整解析的字符格式或单元格值，无法原包结构写回，请另存副本"
                );
                return stage_structural_row_ops(
                    staged,
                    part,
                    &data,
                    &layout,
                    wb,
                    fast_base,
                    fast_diag,
                    true,
                    IN_MEMORY_LIMIT,
                );
            }
            let (fb_base, fb_diag) = super::load_rust(staged, None)?;
            if !(check_wb_invariants(&fb_base, &fb_diag).is_ok()
                && collect_all_changes(&fb_base).is_ok())
            {
                return stage_structural_row_ops(
                    staged,
                    part,
                    &data,
                    &layout,
                    wb,
                    &fb_base,
                    &fb_diag,
                    false,
                    IN_MEMORY_LIMIT,
                );
            }
        }
    }

    let (base, mut sheet_changes, used_fast_loader) = match fast_loaded {
        Some((fast_base, fast_diag, _)) if check_wb_invariants(&fast_base, &fast_diag).is_ok() => {
            match collect_all_changes(&fast_base) {
                Ok(ch) => (fast_base, ch, true),
                Err(fast_err) => {
                    if let Ok((fb_base, fb_diag)) = super::load_rust(staged, None)
                        && check_wb_invariants(&fb_base, &fb_diag).is_ok()
                        && let Ok(ch) = collect_all_changes(&fb_base)
                    {
                        (fb_base, ch, false)
                    } else {
                        return Err(fast_err);
                    }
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

    let mut reloc_checked: Option<Result<(), String>> = None;
    let mut ensure_can_relocate = || -> Result<()> {
        if reloc_checked.is_none() {
            let res = (|| -> Result<()> {
                layout.ensure_relocatable()?;
                let mut cf = cfb::open(staged)?;
                check_relocatable_cfb(
                    &mut cf,
                    Some(layout.xf_locked.len()),
                    Some(layout.substreams.len()),
                )?;
                Ok(())
            })();
            reloc_checked = Some(res.map_err(|e| format!("{e:#}")));
        }
        match reloc_checked.as_ref().unwrap() {
            Ok(()) => Ok(()),
            Err(msg) => bail!("{msg}"),
        }
    };

    let mut sst_appender = SstAppender::from_stream(&data, &layout).ok();
    let legacy_layout = LazyLegacySst::new(&data, &layout);
    let mut sheet_rewrites: Vec<SheetRewrite> = vec![SheetRewrite::Unchanged; layout.substreams.len()];
    let mut has_formulas = false;
    let mut auto_calc = !wb.calc_manual;
    let mut any_edit = false;
    let mut any_replaced = false;
    let mut legacy_new_text = Vec::new();
    let mut legacy_reused = HashSet::new();

    for ((_s0, s1), changed) in base
        .sheets
        .iter()
        .zip(&wb.sheets)
        .zip(sheet_changes.iter_mut())
    {
        let editing = !changed.is_empty();
        let Some(&sub_idx) = layout.sheet_by_name.get(&s1.name) else {
            ensure!(!editing, "只支持普通工作表");
            continue;
        };
        let info = &layout.substreams[sub_idx];
        let start = info.range.start;

        // First scan worksheet records for CalcMode / Formula presence (all sheets) and attempt
        // M0/M1a fixed-size cell patching tentatively (without mutating `sst_appender`) so any
        // sheet needing M1b row-block rewriting can switch cleanly without side effects.
        let mut sheet_protected = false;
        let mut edited_xfs = Vec::new();
        let mut tentative_patches: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut tentative_sst_interns: Vec<(usize, String)> = Vec::new();
        let mut tentative_legacy_new_text: Vec<(u32, Range<usize>, Vec<u8>)> = Vec::new();
        let mut tentative_legacy_reused: Vec<u32> = Vec::new();
        let mut remaining = if editing { changed.clone() } else { HashMap::new() };
        let mut needs_rowblock = false;
        let mut inplace_err: Option<anyhow::Error> = None;

        worksheet_records(&data, start, |id, r| {
            let b = &data[r.clone()];
            if id == 0x000d {
                // CalcMode belongs to each BIFF8 worksheet, not the globals stream.
                auto_calc &= word(b, 0)? == 1;
            }
            if id == 6 {
                has_formulas = true;
            }
            if !editing || needs_rowblock {
                return Ok(());
            }
            match id {
                0x12 | 0x13 if word(b, 0)? != 0 => {
                    sheet_protected = true;
                }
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
            if id == 0xbd {
                ensure!(
                    b.len() >= 12
                        && (b.len() - 6) % 6 == 0
                        && u32::from(word(b, b.len() - 2)?) == col + ((b.len() - 6) / 6) as u32 - 1,
                    "无效的连续数值记录"
                );
                for (i, at) in (4..b.len() - 2).step_by(6).enumerate() {
                    if let Some(v) = remaining.remove(&(row, col + i as u32)) {
                        edited_xfs.push(word(b, at)?);
                        if let Value::Number(n) = v
                            && let Some(bits) = super::binary::native::rk(n)
                        {
                            tentative_patches
                                .push((r.start - start + at + 2, bits.to_le_bytes().to_vec()));
                        } else {
                            needs_rowblock = true;
                            inplace_err = Some(anyhow::anyhow!("数值超出原 RK 记录精度"));
                            return Ok(());
                        }
                    }
                }
                return Ok(());
            }
            let Some(value) = remaining.remove(&(row, col)) else {
                return Ok(());
            };
            edited_xfs.push(word(b, 4)?);
            match (id, value) {
                (0x203, Value::Number(n)) if b.len() == 14 && n.is_finite() => {
                    tentative_patches.push((r.start - start + 6, n.to_le_bytes().to_vec()))
                }
                (0x27e, Value::Number(n)) if b.len() == 10 => {
                    if let Some(bits) = super::binary::native::rk(n) {
                        tentative_patches.push((r.start - start + 6, bits.to_le_bytes().to_vec()));
                    } else {
                        needs_rowblock = true;
                        inplace_err = Some(anyhow::anyhow!("数值超出原 RK 记录精度"));
                    }
                }
                (0x205, Value::Bool(v)) if b.len() == 8 && b[7] == 0 => {
                    tentative_patches.push((r.start - start + 6, vec![v as u8]))
                }
                (0x204, Value::Text(s)) if b.len() >= 9 && b[8] & !1 == 0 => {
                    let wide = b[8] != 0;
                    ensure!(
                        usize::from(word(b, 6)?) * if wide { 2 } else { 1 } == b.len() - 9,
                        "内联文本布局无效"
                    );
                    match string_bytes(&s, wide, b.len() - 9) {
                        Ok(bytes) => tentative_patches.push((r.start - start + 9, bytes)),
                        Err(e) => {
                            needs_rowblock = true;
                            inplace_err = Some(e);
                        }
                    }
                }
                (0xfd, Value::Text(s)) if b.len() == 10 => {
                    let old = dword(b, 6)?;
                    // 1. Reuse an existing plain SST entry with zero length change whenever possible.
                    if let Some(target) = sst_appender
                        .as_ref()
                        .and_then(|sst| sst.find_plain(s.as_ref()))
                    {
                        tentative_legacy_reused.push(target);
                        tentative_patches.push((r.start - start + 6, target.to_le_bytes().to_vec()));
                    } else if ensure_can_relocate().is_ok() && sst_appender.is_some() {
                        // 2. Append-only SST + cross-sheet relocation (M1a): old indices remain untouched!
                        tentative_sst_interns.push((r.start - start + 6, s.as_ref().to_owned()));
                    } else {
                        // 3. Fallback for containers with unverified sibling streams (e.g. unknown
                        //    vendor attachments): allow only legacy single-use same-layout in-place edit.
                        let (strings, indices) = legacy_layout.get()?;
                        let entry = strings.get(&old).context("原共享文本含格式或跨记录")?;
                        if let Some(&target) = indices.get(s.as_ref()) {
                            tentative_legacy_reused.push(target);
                            tentative_patches
                                .push((r.start - start + 6, target.to_le_bytes().to_vec()));
                        } else {
                            ensure!(entry.simple, "含拼音或富文本的原记录不能原位改写");
                            let bytes = string_bytes(&s, entry.wide, entry.bytes.len())?;
                            tentative_legacy_new_text.push((old, entry.bytes.clone(), bytes));
                        }
                    }
                }
                _ => {
                    needs_rowblock = true;
                    inplace_err = Some(anyhow::anyhow!("不能在原记录中无损写入该类型"));
                }
            }
            Ok(())
        })?;

        if !editing {
            continue;
        }
        if !remaining.is_empty() {
            needs_rowblock = true;
            if inplace_err.is_none() {
                inplace_err = Some(anyhow::anyhow!("找不到可写的原单元格记录"));
            }
        }

        if needs_rowblock {
            // M1b row-block rewrite (blank fill, MULRK/MULBLANK split, type widening/switching,
            // cell clear, new rows & brand-new 32-row blocks).
            // Require a verified relocatable container AND an indexed worksheet (`INDEX` present)
            // so unknown vendor CFB streams and non-indexed VBA templates remain strictly guarded.
            if ensure_can_relocate().is_err() || info.index.is_none() {
                return Err(
                    inplace_err.unwrap_or_else(|| anyhow::anyhow!("找不到可写的原单元格记录"))
                );
            }
            let sst = sst_appender.as_mut().context("无法构建共享字符串表")?;
            let rewritten = super::biff8_rowblock::rewrite_worksheet(
                &data[info.range.clone()],
                changed,
                Some(&layout.xf_locked),
                &mut |s| sst.intern(s),
            )?;
            sst.adjust_total_refs(rewritten.sst_ref_delta);
            sheet_rewrites[sub_idx] = SheetRewrite::Replaced(rewritten.bytes);
            any_replaced = true;
            any_edit = true;
        } else {
            if sheet_protected {
                for ixfe in edited_xfs {
                    let locked = layout
                        .xf_locked
                        .get(usize::from(ixfe))
                        .copied()
                        .unwrap_or(true);
                    ensure!(!locked, "工作表已受保护，无法修改已锁定单元格");
                }
            }
            if !tentative_sst_interns.is_empty() {
                let sst = sst_appender.as_mut().context("无法构建共享字符串表")?;
                for (rel_off, text) in tentative_sst_interns {
                    let target = sst.intern(&text)?;
                    tentative_patches.push((rel_off, target.to_le_bytes().to_vec()));
                }
            }
            legacy_reused.extend(tentative_legacy_reused);
            legacy_new_text.extend(tentative_legacy_new_text);
            if !tentative_patches.is_empty() {
                sheet_rewrites[sub_idx] = SheetRewrite::InPlacePatches(tentative_patches);
            }
            any_edit = true;
        }
    }

    let mut legacy_sst_edits = Vec::<(Range<usize>, Vec<u8>)>::new();
    if !legacy_new_text.is_empty() {
        let legacy_globals = globals(&data)?;
        let unique = known_unique_strings(staged, &data, &legacy_globals)?;
        for (id, range, bytes) in legacy_new_text {
            ensure!(
                unique.contains(&id) && !legacy_reused.contains(&id),
                "原字符串可能被其他单元格或部件共享，请另存副本"
            );
            legacy_sst_edits.push((range, bytes));
        }
    }

    let reset_recalc = any_edit && has_formulas;
    if reset_recalc {
        ensure!(auto_calc, "手动计算工作簿不能保证缓存更新");
        ensure!(layout.recalc_field.is_some(), "缺少可验证的自动重算记录");
    }

    // Repointing LABELSST can orphan text even when the new value already exists.
    // Never lose this fact merely because an opaque sibling forbids relocation.
    let has_orphaned_sst = if !legacy_reused.is_empty() && !any_replaced {
        let sst = sst_appender.as_ref()
            .context("无法核实共享文本引用，不能安全清除原文本，请另存副本")?;
        !sst.is_dirty() && layout.has_newly_orphaned_sst(&data, sst, &sheet_rewrites)?
    } else {
        false
    };
    if has_orphaned_sst {
        ensure_can_relocate().context("无法安全清除失去引用的共享文本，请另存副本")?;
    }
    let needs_reloc =
        any_replaced || sst_appender.as_ref().is_some_and(|s| s.is_dirty()) || has_orphaned_sst;
    let expected = if needs_reloc {
        ensure_can_relocate()?;
        ensure!(
            legacy_sst_edits.is_empty(),
            "重定位与旧原位 SST 补丁不可混用"
        );
        let sst = sst_appender.as_ref().context("无法构建共享字符串表")?;
        let relocated = layout.relocate(
            &data,
            sst,
            &sheet_rewrites,
            RelocOptions {
                reset_recalc_id: reset_recalc,
            },
        )?;
        replace_workbook_stream(staged, part, &relocated)?;
        relocated
    } else {
        // Pure fixed-length in-place patch: keep original CFB sector chains and exact container size!
        let mut edits = Vec::<(Range<usize>, Vec<u8>)>::new();
        for (info, rewrite) in layout.substreams.iter().zip(sheet_rewrites) {
            if let SheetRewrite::InPlacePatches(patches) = rewrite {
                for (rel_off, bytes) in patches {
                    let abs = info.range.start + rel_off;
                    edits.push((abs..abs + bytes.len(), bytes));
                }
            }
        }
        edits.extend(legacy_sst_edits);
        if reset_recalc {
            let r = layout.recalc_field.clone().context("缺少可验证的自动重算记录")?;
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
        let mut expected = data;
        for (range, bytes) in edits {
            expected[range].copy_from_slice(&bytes);
        }
        expected
    };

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
    ensure!(actual == expected, "原生记录写回核验失败");
    let (roundtrip, diag) = if used_fast_loader {
        match load_biff_fast_for_stage(staged, &actual, actual_vba)? {
            Some((wb_rt, d_rt, _)) => (wb_rt, d_rt),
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

#[cfg(test)]
mod structural_metadata_parity_tests {
    use super::*;
    use crate::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
    use crate::dv::DataValidation;
    use crate::hyperlinks::Hyperlink;
    use crate::notes::Note;
    use crate::sort_filter::Filter;
    use crate::table::Table;

    #[test]
    fn structural_roundtrip_metadata_catches_each_modeled_field_drift() {
        let base = Workbook::new_blank();
        assert!(verify_structural_roundtrip_metadata(&base, &base).is_ok());

        // Legitimate row-height normalization (not part of structural metadata parity) passes.
        let mut norm = base.clone();
        norm.sheets[0].rows.set(5, 19.0);
        assert!(verify_structural_roundtrip_metadata(&base, &norm).is_ok());

        // Defined names drift
        let mut names_drift = base.clone();
        names_drift
            .names
            .push(("TaxRate".into(), None, "Sheet1!$A$1".into()));
        assert!(
            format!(
                "{:#}",
                verify_structural_roundtrip_metadata(&base, &names_drift).unwrap_err()
            )
            .contains("定义名称")
        );

        let cases: Vec<(&str, fn(&mut Workbook))> = vec![
            ("dv", |w| {
                w.sheets[0].dv.push(DataValidation {
                    ranges: vec![(1, 0, 5, 0)],
                    ..Default::default()
                });
            }),
            ("hyperlinks", |w| {
                w.sheets[0].hyperlinks.insert(
                    (2, 0),
                    Hyperlink {
                        target: "Sheet1!A10".into(),
                        external: false,
                        ..Default::default()
                    },
                );
            }),
            ("tables", |w| {
                w.sheets[0].tables.push(Table {
                    name: "T1".into(),
                    display: "T1".into(),
                    range: (0, 0, 4, 2),
                    columns: vec!["A".into(), "B".into(), "C".into()],
                    column_ids: vec![1, 2, 3],
                    header_row: true,
                    totals_row: false,
                    style_name: "TableStyleMedium2".into(),
                    totals_fns: Vec::new(),
                    calculated_columns: Default::default(),
                    filter: None,
                });
            }),
            ("merges", |w| w.sheets[0].merges.push((0, 0, 1, 1))),
            ("cf", |w| {
                w.sheets[0].cf.dxfs.push(Dxf::default());
                w.sheets[0].cf.blocks.push(CfBlock {
                    ranges: vec![(0, 0, 2, 0)],
                    rules: vec![CfRule {
                        kind: CfKind::CellIs {
                            op: CfOp::Greater,
                            a: "10".into(),
                            b: String::new(),
                            dxf: 0,
                        },
                        stop: false,
                        priority: 1,
                    }],
                    pivot: false,
                });
            }),
            ("filter", |w| {
                w.sheets[0].filter = Some(Filter::new(0, 0, 5, 2));
            }),
            ("page", |w| {
                w.sheets[0].page.print_area = Some((0, 0, 5, 2));
            }),
            ("freeze", |w| {
                w.sheets[0].freeze = Some((1, 0));
            }),
            ("notes", |w| {
                w.sheets[0].notes.insert(
                    CellRef::new(1, 1),
                    Note {
                        r: 1,
                        c: 1,
                        author: "a".into(),
                        text: "note".into(),
                    },
                );
            }),
            ("effective_hidden_rows", |w| {
                w.sheets[0].hidden_rows_user.insert_range(3, 3);
            }),
            ("hidden_cols", |w| {
                w.sheets[0].hidden_cols.insert_range(2, 2);
            }),
        ];

        for (field, mutate) in cases {
            let mut mutated = base.clone();
            mutate(&mut mutated);
            let err = verify_structural_roundtrip_metadata(&base, &mutated)
                .expect_err(&format!("must detect drift in {field}"));
            assert!(
                format!("{err:#}").contains(field),
                "expected error mentioning `{field}`, got: {err:#}"
            );
        }
    }
}
